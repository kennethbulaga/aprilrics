// SPDX-License-Identifier: MIT

use std::collections::HashMap;
use std::time::{Duration, Instant};

use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::futures::{SinkExt, StreamExt};
use cosmic::iced::{Subscription, stream::channel};
use zbus::fdo::DBusProxy;
use zbus::message::Type as MessageType;
use zbus::names::BusName;
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

const DEDICATED_PLAYERS: &[&str] = &[
    "spotify",
    "spotifyd",
    "ncspot",
    "rhythmbox",
    "lollypop",
    "amberol",
    "gapless",
    "elisa",
    "clementine",
    "strawberry",
    "audacious",
    "mpv",
    "vlc",
    "cmus",
    "tidal",
    "feishin",
    "supersonic",
    "harmonoid",
    "cider",
    "deadbeef",
];

const BROWSER_PLAYERS: &[&str] = &[
    "chromium",
    "chrome",
    "brave",
    "firefox",
    "mozilla",
    "zen",
    "vivaldi",
    "edge",
    "opera",
    "librewolf",
    "plasma-browser-integration",
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl PlaybackStatus {
    #[must_use]
    pub fn from_mpris(raw: &str) -> Self {
        match raw {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }

    const fn priority_rank(self) -> u8 {
        match self {
            Self::Playing => 3,
            Self::Paused => 2,
            Self::Stopped => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TrackMetadata {
    pub track_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: Option<String>,
    pub duration_ms: Option<u64>,
}

impl TrackMetadata {
    #[must_use]
    pub fn display_label(&self) -> String {
        let title = self.title.trim();
        let artist = self.artist.trim();
        match (title.is_empty(), artist.is_empty()) {
            (false, false) => format!("{title} — {artist}"),
            (false, true) => title.to_owned(),
            (true, false) => artist.to_owned(),
            (true, true) => String::new(),
        }
    }

    #[must_use]
    pub fn is_same_track(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.track_id, &other.track_id)
            && !a.is_empty()
            && !b.is_empty()
        {
            return a == b && self.title == other.title && self.artist == other.artist;
        }
        self.title == other.title && self.artist == other.artist && self.album == other.album
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerSnapshot {
    pub bus_name: String,
    pub unique_owner: Option<String>,
    pub status: PlaybackStatus,
    pub metadata: TrackMetadata,
    /// Position in milliseconds, fetched only on track change, play/pause transition, or discovery.
    pub position_ms: Option<u64>,
    /// Exact `Instant` when `position_ms` was sampled from D-Bus (eliminates scan/channel latency).
    pub position_sampled_at: Option<Instant>,
}

/// Anti-looping timestamp interpolation clock.
///
/// Anchors to `(anchor_pos_ms, Instant::now())` when `Playing` and freezes
/// immediately on `Paused`/`Stopped` without ever polling D-Bus `Position`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PositionClock {
    anchor_pos_ms: u64,
    anchor_instant: Option<Instant>,
}

impl PositionClock {
    pub fn sync(&mut self, pos_ms: u64, status: PlaybackStatus, now: Instant) {
        self.anchor_pos_ms = pos_ms;
        self.anchor_instant = (status == PlaybackStatus::Playing).then_some(now);
    }

    pub fn on_status_change(
        &mut self,
        new_status: PlaybackStatus,
        fresh_pos_ms: Option<u64>,
        now: Instant,
    ) {
        match new_status {
            PlaybackStatus::Playing => {
                self.anchor_pos_ms = fresh_pos_ms.unwrap_or(self.anchor_pos_ms);
                self.anchor_instant = Some(now);
            }
            PlaybackStatus::Paused | PlaybackStatus::Stopped => {
                self.anchor_pos_ms =
                    fresh_pos_ms.unwrap_or_else(|| self.current_position_ms(now));
                self.anchor_instant = None;
            }
        }
    }

    pub fn on_seek(&mut self, pos_ms: u64, status: PlaybackStatus, now: Instant) {
        self.sync(pos_ms, status, now);
    }

    pub fn reset(&mut self) {
        self.anchor_pos_ms = 0;
        self.anchor_instant = None;
    }

    #[must_use]
    pub fn current_position_ms(&self, now: Instant) -> u64 {
        let Some(anchor) = self.anchor_instant else {
            return self.anchor_pos_ms;
        };
        let elapsed_ms = u64::try_from(now.saturating_duration_since(anchor).as_millis())
            .unwrap_or(u64::MAX);
        self.anchor_pos_ms.saturating_add(elapsed_ms)
    }
}

#[derive(Debug, Clone)]
pub enum MprisEvent {
    PlayersUpdated(Vec<PlayerSnapshot>),
    Seeked {
        sender_owner: String,
        position_ms: u64,
    },
}

/// Selects the highest-priority active player:
/// 1. Excludes any player matching `ignored_players` (case-insensitive substring).
/// 2. Prefers `Playing` > `Paused` > `Stopped`.
/// 3. Prefers dedicated desktop music apps over browsers.
/// 4. Prefers players with non-empty track title.
#[must_use]
pub fn select_active_player<'a>(
    players: &'a [PlayerSnapshot],
    ignored_players: &[String],
) -> Option<&'a PlayerSnapshot> {
    players
        .iter()
        .filter(|player| !is_ignored(&player.bus_name, ignored_players))
        .max_by(|a, b| player_sort_key(a).cmp(&player_sort_key(b)))
}

fn is_ignored(bus_name: &str, ignored_players: &[String]) -> bool {
    let lower_bus = bus_name.to_ascii_lowercase();
    ignored_players.iter().any(|pattern| {
        let trimmed = pattern.trim();
        !trimmed.is_empty() && lower_bus.contains(&trimmed.to_ascii_lowercase())
    })
}

fn player_app_rank(bus_name: &str) -> u8 {
    let lower = bus_name.to_ascii_lowercase();
    if DEDICATED_PLAYERS.iter().any(|name| lower.contains(name)) {
        2
    } else {
        u8::from(!BROWSER_PLAYERS.iter().any(|name| lower.contains(name)))
    }
}

fn player_sort_key(player: &PlayerSnapshot) -> (u8, u8, u8, &str) {
    let has_title = u8::from(!player.metadata.title.trim().is_empty());
    (
        player.status.priority_rank(),
        player_app_rank(&player.bus_name),
        has_title,
        player.bus_name.as_str(),
    )
}

#[zbus::proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2",
    assume_defaults = true
)]
trait MprisPlayer {
    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

    #[zbus(property)]
    fn position(&self) -> zbus::Result<i64>;

    fn play_pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> zbus::Result<()>;
    fn seek(&self, offset: i64) -> zbus::Result<()>;
}

pub fn subscription() -> Subscription<MprisEvent> {
    Subscription::run(mpris_stream)
}

/// Sends an MPRIS transport command and returns a fresh post-command position (in ms)
/// so track restarts (e.g. clicking `Previous` to jump back to 0:00) re-sync lyrics immediately
/// even when the player omits a D-Bus `Seeked` signal.
pub async fn send_command(bus_name: String, command: MediaCommand) -> Result<Option<u64>, String> {
    let conn = Connection::session()
        .await
        .map_err(|err| format!("session D-Bus connection failed: {err}"))?;
    let dest = BusName::try_from(bus_name.as_str())
        .map_err(|err| format!("invalid MPRIS bus name '{bus_name}': {err}"))?;
    let proxy = MprisPlayerProxy::builder(&conn)
        .destination(dest)
        .map_err(|err| format!("failed to target MPRIS player '{bus_name}': {err}"))?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build MPRIS proxy for '{bus_name}': {err}"))?;

    let result = match command {
        MediaCommand::PlayPause => proxy.play_pause().await,
        MediaCommand::Next => proxy.next().await,
        MediaCommand::Previous => proxy.previous().await,
    };

    result.map_err(|err| format!("MPRIS command {command:?} failed on '{bus_name}': {err}"))?;

    // Give the player a brief moment to apply the command, then read fresh Position once.
    tokio::time::sleep(Duration::from_millis(120)).await;
    Ok(proxy.position().await.ok().map(micros_to_ms))
}

/// One-shot post-track-start position calibration (1.2 s after track change)
/// to correct initial Spotify/browser audio buffering drift without polling on a timer.
pub async fn calibrate_position_after_start(
    bus_name: String,
    track_key: String,
) -> Option<(String, u64, Instant)> {
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let conn = Connection::session().await.ok()?;
    let dest = BusName::try_from(bus_name.as_str()).ok()?;
    let proxy = MprisPlayerProxy::builder(&conn)
        .destination(dest)
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    let pos_ms = proxy.position().await.ok().map(micros_to_ms)?;
    Some((track_key, pos_ms, Instant::now()))
}

/// Seeks the active player to `target_ms` via MPRIS `SetPosition` (falling back to relative `Seek`).
pub async fn seek_to_position(
    bus_name: String,
    track_id: Option<String>,
    target_ms: u64,
    current_ms: u64,
) -> Result<u64, String> {
    let conn = Connection::session()
        .await
        .map_err(|err| format!("session D-Bus connection failed: {err}"))?;
    let dest = BusName::try_from(bus_name.as_str())
        .map_err(|err| format!("invalid MPRIS bus name '{bus_name}': {err}"))?;
    let proxy = MprisPlayerProxy::builder(&conn)
        .destination(dest)
        .map_err(|err| format!("failed to target MPRIS player '{bus_name}': {err}"))?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed to build MPRIS proxy for '{bus_name}': {err}"))?;

    let goal_micros = i64::try_from(target_ms.saturating_mul(1_000)).unwrap_or(i64::MAX);
    if let Some(ref tid) = track_id
        && let Ok(path) = ObjectPath::try_from(tid.as_str())
        && proxy.set_position(path, goal_micros).await.is_ok()
    {
        return Ok(target_ms);
    }

    let now_micros = i64::try_from(current_ms.saturating_mul(1_000)).unwrap_or(i64::MAX);
    let delta_micros = goal_micros.saturating_sub(now_micros);
    proxy
        .seek(delta_micros)
        .await
        .map_err(|err| format!("MPRIS Seek failed on '{bus_name}': {err}"))?;
    Ok(target_ms)
}

fn mpris_stream() -> impl cosmic::iced::futures::Stream<Item = MprisEvent> {
    channel(16, |mut output: mpsc::Sender<MprisEvent>| async move {
        loop {
            if output.is_closed() {
                break;
            }

            if let Err(err) = run_session_monitor(&mut output).await {
                eprintln!("aprilrics MPRIS monitor disconnected: {err}");
            }

            if output.is_closed() {
                break;
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedPlayer {
    status: PlaybackStatus,
    metadata: TrackMetadata,
}

async fn run_session_monitor(output: &mut mpsc::Sender<MprisEvent>) -> Result<(), String> {
    let conn = Connection::session()
        .await
        .map_err(|err| format!("unable to connect to session D-Bus: {err}"))?;
    let dbus = DBusProxy::new(&conn)
        .await
        .map_err(|err| format!("unable to create DBus proxy: {err}"))?;

    register_match_rules(&dbus).await?;

    let mut stream = MessageStream::from(&conn);
    let mut cache: HashMap<String, CachedPlayer> = HashMap::new();

    let initial = scan_players(&conn, &dbus, &mut cache).await;
    if output.send(MprisEvent::PlayersUpdated(initial)).await.is_err() {
        return Ok(());
    }

    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            continue;
        };

        let header = msg.header();
        if header.message_type() != MessageType::Signal {
            continue;
        }

        let iface = header.interface().map(zbus::names::InterfaceName::as_str);
        let member = header.member().map(zbus::names::MemberName::as_str);

        match (iface, member) {
            (Some(MPRIS_PLAYER_IFACE), Some("Seeked")) => {
                if let Ok(pos_us) = msg.body().deserialize::<i64>()
                    && let Some(sender) = header.sender()
                {
                    let pos_ms = micros_to_ms(pos_us);
                    if output
                        .send(MprisEvent::Seeked {
                            sender_owner: sender.as_str().to_owned(),
                            position_ms: pos_ms,
                        })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
            (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged"))
                if is_relevant_properties_signal(&msg) =>
            {
                let players = scan_players(&conn, &dbus, &mut cache).await;
                if output.send(MprisEvent::PlayersUpdated(players)).await.is_err() {
                    return Ok(());
                }
            }
            (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
                if let Ok((name, _, _)) = msg.body().deserialize::<(String, String, String)>()
                    && name.starts_with(MPRIS_PREFIX)
                {
                    let players = scan_players(&conn, &dbus, &mut cache).await;
                    if output.send(MprisEvent::PlayersUpdated(players)).await.is_err() {
                        return Ok(());
                    }
                }
            }
            _ => {}
        }
    }

    Err("D-Bus message stream ended".to_owned())
}

async fn register_match_rules(dbus: &DBusProxy<'_>) -> Result<(), String> {
    let props_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .and_then(|b| b.member("PropertiesChanged"))
        .and_then(|b| b.path(MPRIS_PATH))
        .map(zbus::match_rule::Builder::build)
        .map_err(|err| format!("failed to build PropertiesChanged rule: {err}"))?;

    let seeked_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(MPRIS_PLAYER_IFACE)
        .and_then(|b| b.member("Seeked"))
        .and_then(|b| b.path(MPRIS_PATH))
        .map(zbus::match_rule::Builder::build)
        .map_err(|err| format!("failed to build Seeked rule: {err}"))?;

    let owner_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.interface("org.freedesktop.DBus"))
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.path("/org/freedesktop/DBus"))
        .map(zbus::match_rule::Builder::build)
        .map_err(|err| format!("failed to build NameOwnerChanged rule: {err}"))?;

    dbus.add_match_rule(props_rule)
        .await
        .map_err(|err| format!("failed to subscribe to PropertiesChanged: {err}"))?;
    dbus.add_match_rule(seeked_rule)
        .await
        .map_err(|err| format!("failed to subscribe to Seeked: {err}"))?;
    dbus.add_match_rule(owner_rule)
        .await
        .map_err(|err| format!("failed to subscribe to NameOwnerChanged: {err}"))?;

    Ok(())
}

fn is_relevant_properties_signal(msg: &zbus::Message) -> bool {
    let Ok((iface, changed, invalidated)) = msg
        .body()
        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
    else {
        return false;
    };

    if iface != MPRIS_PLAYER_IFACE {
        return false;
    }

    changed.contains_key("Metadata")
        || changed.contains_key("PlaybackStatus")
        || invalidated
            .iter()
            .any(|prop| prop == "Metadata" || prop == "PlaybackStatus")
}

async fn scan_players(
    conn: &Connection,
    dbus: &DBusProxy<'_>,
    cache: &mut HashMap<String, CachedPlayer>,
) -> Vec<PlayerSnapshot> {
    let Ok(names) = dbus.list_names().await else {
        return Vec::new();
    };

    let mut mpris_names: Vec<String> = names
        .into_iter()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name.starts_with(MPRIS_PREFIX))
        .collect();
    mpris_names.sort();

    // Drop players that disappeared from the bus.
    cache.retain(|bus_name, _| mpris_names.iter().any(|active| active == bus_name));

    let mut snapshots = Vec::with_capacity(mpris_names.len());
    for bus_name in mpris_names {
        if let Some(snapshot) = read_player_snapshot(conn, dbus, &bus_name, cache).await {
            snapshots.push(snapshot);
        }
    }

    snapshots
}

async fn read_player_snapshot(
    conn: &Connection,
    dbus: &DBusProxy<'_>,
    bus_name: &str,
    cache: &mut HashMap<String, CachedPlayer>,
) -> Option<PlayerSnapshot> {
    let dest = BusName::try_from(bus_name).ok()?;
    let unique_owner = dbus
        .get_name_owner(dest.clone())
        .await
        .ok()
        .map(|owner| owner.as_str().to_owned());

    let proxy = MprisPlayerProxy::builder(conn)
        .destination(dest)
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;

    let status_raw = proxy.playback_status().await.ok()?;
    let status = PlaybackStatus::from_mpris(&status_raw);
    let raw_metadata = proxy.metadata().await.unwrap_or_default();
    let metadata = parse_metadata(&raw_metadata);

    let needs_position = match cache.get(bus_name) {
        None => true,
        Some(prev) => prev.status != status || !prev.metadata.is_same_track(&metadata),
    };

    let (position_ms, position_sampled_at) = if needs_position {
        match proxy.position().await.ok().map(micros_to_ms) {
            Some(ms) => (Some(ms), Some(Instant::now())),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    cache.insert(
        bus_name.to_owned(),
        CachedPlayer {
            status,
            metadata: metadata.clone(),
        },
    );

    Some(PlayerSnapshot {
        bus_name: bus_name.to_owned(),
        unique_owner,
        status,
        metadata,
        position_ms,
        position_sampled_at,
    })
}

fn parse_metadata(map: &HashMap<String, OwnedValue>) -> TrackMetadata {
    let track_id = map.get("mpris:trackid").and_then(value_to_string);
    let title = map
        .get("xesam:title")
        .and_then(value_to_string)
        .unwrap_or_default();
    let artist = map
        .get("xesam:artist")
        .and_then(value_to_artist_string)
        .unwrap_or_default();
    let album = map
        .get("xesam:album")
        .and_then(value_to_string)
        .unwrap_or_default();
    let art_url = map
        .get("mpris:artUrl")
        .and_then(value_to_string)
        .filter(|url| !url.trim().is_empty());
    let duration_ms = map.get("mpris:length").and_then(value_to_duration_ms);

    TrackMetadata {
        track_id,
        title,
        artist,
        album,
        art_url,
        duration_ms,
    }
}

fn value_to_string(val: &OwnedValue) -> Option<String> {
    match &**val {
        Value::Str(s) => Some(s.as_str().to_owned()),
        Value::ObjectPath(p) => Some(p.as_str().to_owned()),
        _ => None,
    }
}

fn value_to_artist_string(val: &OwnedValue) -> Option<String> {
    match &**val {
        Value::Array(arr) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::Str(s) if !s.trim().is_empty() => Some(s.as_str().trim()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        }
        Value::Str(s) => Some(s.as_str().to_owned()),
        _ => None,
    }
}

fn value_to_duration_ms(val: &OwnedValue) -> Option<u64> {
    match &**val {
        Value::I64(us) => Some(micros_to_ms(*us)),
        Value::U64(us) => Some(us / 1_000),
        _ => None,
    }
}

fn micros_to_ms(us: i64) -> u64 {
    if us <= 0 {
        0
    } else {
        u64::try_from(us / 1_000).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_player(bus_name: &str, status: PlaybackStatus, title: &str) -> PlayerSnapshot {
        PlayerSnapshot {
            bus_name: bus_name.to_owned(),
            unique_owner: Some(":1.100".to_owned()),
            status,
            metadata: TrackMetadata {
                title: title.to_owned(),
                artist: "Artist".to_owned(),
                ..Default::default()
            },
            position_ms: Some(0),
            position_sampled_at: None,
        }
    }

    #[test]
    fn prefers_playing_over_paused() {
        let players = vec![
            sample_player("org.mpris.MediaPlayer2.spotify", PlaybackStatus::Paused, "A"),
            sample_player(
                "org.mpris.MediaPlayer2.chromium.instance1",
                PlaybackStatus::Playing,
                "B",
            ),
        ];

        let selected = select_active_player(&players, &[]);
        assert_eq!(
            selected.map(|p| p.bus_name.as_str()),
            Some("org.mpris.MediaPlayer2.chromium.instance1")
        );
    }

    #[test]
    fn prefers_desktop_music_app_over_browser_when_both_playing() {
        let players = vec![
            sample_player(
                "org.mpris.MediaPlayer2.brave.instance1",
                PlaybackStatus::Playing,
                "Browser Song",
            ),
            sample_player(
                "org.mpris.MediaPlayer2.spotify",
                PlaybackStatus::Playing,
                "Spotify Song",
            ),
        ];

        let selected = select_active_player(&players, &[]);
        assert_eq!(
            selected.map(|p| p.bus_name.as_str()),
            Some("org.mpris.MediaPlayer2.spotify")
        );
    }

    #[test]
    fn respects_ignored_players() {
        let players = vec![
            sample_player("org.mpris.MediaPlayer2.spotify", PlaybackStatus::Playing, "A"),
            sample_player("org.mpris.MediaPlayer2.firefox", PlaybackStatus::Playing, "B"),
        ];

        let selected = select_active_player(&players, &["Spotify".to_owned()]);
        assert_eq!(
            selected.map(|p| p.bus_name.as_str()),
            Some("org.mpris.MediaPlayer2.firefox")
        );
    }

    #[test]
    fn clock_interpolates_while_playing_and_freezes_when_paused() {
        let t0 = Instant::now();
        let mut clock = PositionClock::default();

        clock.sync(10_000, PlaybackStatus::Playing, t0);
        let t1 = t0 + Duration::from_millis(2_500);
        assert_eq!(clock.current_position_ms(t1), 12_500);

        // Freeze immediately on pause without fresh position.
        clock.on_status_change(PlaybackStatus::Paused, None, t1);
        let t2 = t1 + Duration::from_secs(30);
        assert_eq!(clock.current_position_ms(t2), 12_500);

        // Resume playing from frozen anchor.
        clock.on_status_change(PlaybackStatus::Playing, None, t2);
        let t3 = t2 + Duration::from_millis(1_000);
        assert_eq!(clock.current_position_ms(t3), 13_500);

        // Seek overrides anchor immediately.
        clock.on_seek(45_000, PlaybackStatus::Playing, t3);
        let t4 = t3 + Duration::from_millis(500);
        assert_eq!(clock.current_position_ms(t4), 45_500);
    }

    #[test]
    fn formats_display_label_cleanly() {
        let both = TrackMetadata {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            ..Default::default()
        };
        assert_eq!(both.display_label(), "Midnight City — M83");

        let title_only = TrackMetadata {
            title: "Lo-Fi Stream".to_owned(),
            ..Default::default()
        };
        assert_eq!(title_only.display_label(), "Lo-Fi Stream");
    }
}
