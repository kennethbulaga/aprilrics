// SPDX-License-Identifier: MIT

use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cosmic::Application;
use cosmic::cosmic_config::{self, CosmicConfigEntry};
use cosmic::iced::advanced::text::{Ellipsize, EllipsizeHeightLimit, Wrapping};
use cosmic::iced::alignment::{Horizontal, Vertical};
use cosmic::iced::platform_specific::shell::wayland::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::gradient::Linear;
use cosmic::iced::widget::{canvas, rich_text, span};
use cosmic::iced::{
    Alignment, Background, Border, Color, ContentFit, Gradient, Length, Limits, Radians, Shadow,
    Subscription, Vector, mouse, time, window::Id,
};
use cosmic::prelude::*;
use cosmic::widget::{
    self, Column, Row, button, container, icon, image, mouse_area, settings, slider, text, toggler,
};

use crate::artwork::{self, ArtworkResult};
use crate::audio::{self, AudioFrame};
use crate::config::Config;
use crate::fl;
use crate::lyrics::{self, LyricLine, LyricsOutcome, LyricsResult};
use crate::mpris::{
    self, MediaCommand, MprisEvent, PlaybackStatus, PlayerSnapshot, PositionClock, TrackMetadata,
};
use crate::waveform::{WaveformCanvas, WaveformStyle};

const LYRIC_SYNC_INTERVAL: Duration = Duration::from_millis(100);
/// Standard visual anticipation lead (ms) so lyrics become readable right on the vocal attack.
const VISUAL_LEAD_MS: u64 = 120;
const MIN_PANEL_WIDTH: u32 = 140;
const MAX_PANEL_WIDTH: u32 = 500;
const PANEL_WIDTH_STEP: u32 = 20;
const MIN_LYRIC_OFFSET_MS: i64 = -5_000;
const MAX_LYRIC_OFFSET_MS: i64 = 5_000;
const LYRIC_OFFSET_STEP_MS: i64 = 100;

const APP_LOGO_BYTES: &[u8] =
    include_bytes!("../resources/icons/hicolor/128x128/apps/dev.kennethbulaga.Aprilrics.png");

#[derive(Debug, Clone, Copy)]
struct ThreeLineWindow<'a> {
    prev: Option<(u64, &'a str)>,
    curr: &'a str,
    next: Option<(u64, &'a str)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum PopupPage {
    #[default]
    NowPlaying,
    Settings,
}

/// The application model stores app-specific state used to describe its interface and
/// drive its logic.
pub struct AppModel {
    /// Application state which is managed by the COSMIC runtime.
    core: cosmic::Core,
    /// The popup id.
    popup: Option<Id>,
    /// Active page inside the popup.
    popup_page: PopupPage,
    /// Configuration data that persists between application runs.
    config: Config,
    /// Embedded Aprilrics logo handle for idle panel and fallback display.
    logo_handle: image::Handle,
    /// Latest known MPRIS players from the session bus.
    players: Vec<PlayerSnapshot>,
    /// Optional manually pinned MPRIS player bus name (when cycling between 2+ players).
    preferred_player: Option<String>,
    /// Currently selected MPRIS player bus name.
    active_player: Option<String>,
    /// D-Bus unique owner name of the active player (for matching `Seeked` signals).
    active_owner: Option<String>,
    /// Metadata for the currently active track.
    track: Option<TrackMetadata>,
    /// Current playback state.
    playback_status: PlaybackStatus,
    /// Anti-looping playback position clock (anchored on events, frozen when paused).
    clock: PositionClock,
    /// Parsed synced lyrics for the active track.
    lyrics: Vec<LyricLine>,
    /// Current active line index in `lyrics`.
    current_lyric_index: Option<usize>,
    /// Current active phrase chunk index within the active lyric line.
    current_phrase_index: usize,
    /// Timestamp of the last full lyric line change (drives popup fade-in only).
    line_changed_at: Instant,
    /// Timestamp of the last panel phrase or line change (drives panel fade-in).
    phrase_changed_at: Instant,
    /// Temporary scrub position while the user is dragging the seek slider (committed on release).
    dragging_pos_ms: Option<u64>,
    /// Latest tick timestamp for smooth progress/karaoke interpolation.
    last_tick: Instant,
    /// Cache key of the track currently displayed (guards against stale async results).
    active_lyrics_key: Option<String>,
    /// Session cache of tracks that returned `NotFound` from LRCLIB.
    not_found_cache: HashSet<String>,
    /// Currently loaded album artwork handle.
    album_art: Option<image::Handle>,
    /// Dominant accent color extracted from the active album cover.
    album_accent: Option<Color>,
    /// URL of the currently requested/loaded album art (guards against stale results).
    active_art_url: Option<String>,
    /// Real-time 6-band DFT + beat onset frame (`~62 fps` while playing).
    audio_frame: AudioFrame,
    /// Smooth morph factor (`0.0` = lyric + compact wave, `1.0` = full-pill melody wave).
    melody_morph: f32,
    /// Last non-empty panel label (kept briefly while morphing into melody mode for clean fade-out).
    last_panel_label: String,
}

/// Messages emitted by the application and its widgets.
#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    ToggleSettingsPage,
    UpdateConfig(Config),
    AdjustPanelWidth(i32),
    AdjustLyricOffset(i64),
    ToggleShowWhenIdle(bool),
    ToggleAlbumGlow(bool),
    CycleWaveformStyle(isize),
    CyclePlayer,
    RaisePlayer,
    RaisePlayerFinished(Result<(), String>),
    MprisEvent(MprisEvent),
    PositionCalibrated(Option<(String, u64, Instant)>),
    LyricsLoaded(LyricsResult),
    ArtworkLoaded(ArtworkResult),
    AudioLevels(AudioFrame),
    Tick,
    MediaAction(MediaCommand),
    MediaCommandFinished(Result<Option<u64>, String>),
    SeekPreview(u64),
    SeekCommit,
    SeekJumpMs(u64),
    SeekFinished(Result<u64, String>),
}

impl AppModel {
    fn sync_active_player(&mut self, now: Instant) -> Task<cosmic::Action<Message>> {
        let pinned = self.preferred_player.as_deref().and_then(|bus| {
            self.players
                .iter()
                .find(|p| p.bus_name == bus)
                .cloned()
        });
        if pinned.is_none() {
            self.preferred_player = None;
        }

        let Some(selected) = pinned.or_else(|| {
            mpris::select_active_player(&self.players, &self.config.ignored_players).cloned()
        }) else {
            self.active_player = None;
            self.active_owner = None;
            self.track = None;
            self.playback_status = PlaybackStatus::Stopped;
            self.clock.reset();
            self.lyrics.clear();
            self.current_lyric_index = None;
            self.current_phrase_index = 0;
            self.active_lyrics_key = None;
            self.album_art = None;
            self.album_accent = None;
            self.active_art_url = None;
            self.audio_frame = AudioFrame::default();
            self.melody_morph = 0.0;
            self.last_panel_label.clear();
            self.dragging_pos_ms = None;
            return Task::none();
        };

        let player_changed = self.active_player.as_deref() != Some(selected.bus_name.as_str());
        let track_changed = self
            .track
            .as_ref()
            .is_none_or(|prev| !prev.is_same_track(&selected.metadata));
        let status_changed = self.playback_status != selected.status;

        let sample_time = selected.position_sampled_at.unwrap_or(now);
        if player_changed || track_changed {
            self.clock
                .sync(selected.position_ms.unwrap_or(0), selected.status, sample_time);
        } else if status_changed {
            self.clock
                .on_status_change(selected.status, selected.position_ms, sample_time);
        }

        if selected.status != PlaybackStatus::Playing {
            self.audio_frame = AudioFrame::default();
        }

        self.active_player = Some(selected.bus_name);
        self.active_owner = selected.unique_owner;
        self.track = Some(selected.metadata.clone());
        self.playback_status = selected.status;
        self.last_tick = now;

        let mut tasks = Vec::new();

        if player_changed || track_changed {
            self.lyrics.clear();
            self.current_lyric_index = None;
            self.current_phrase_index = 0;
            self.line_changed_at = now;
            self.phrase_changed_at = now;
            self.dragging_pos_ms = None;

            let query = lyrics::sanitize_metadata(&selected.metadata);
            let key = lyrics::cache_key(&query);
            self.active_lyrics_key = Some(key.clone());

            if !query.title.is_empty() && !self.not_found_cache.contains(&key) {
                tasks.push(Task::perform(lyrics::fetch_lyrics(key.clone(), query), |result| {
                    cosmic::Action::App(Message::LyricsLoaded(result))
                }));
            }

            if selected.status == PlaybackStatus::Playing
                && let Some(bus_name) = self.active_player.clone()
            {
                tasks.push(Task::perform(
                    mpris::calibrate_position_after_start(bus_name, key),
                    |res| cosmic::Action::App(Message::PositionCalibrated(res)),
                ));
            }
        } else if status_changed {
            self.refresh_lyric_index(now);
        }

        let next_art_url = selected.metadata.art_url.clone();
        if self.active_art_url != next_art_url {
            self.active_art_url.clone_from(&next_art_url);
            self.album_art = None;
            self.album_accent = None;

            if let Some(url) = next_art_url {
                tasks.push(Task::perform(artwork::fetch_artwork(url), |result| {
                    cosmic::Action::App(Message::ArtworkLoaded(result))
                }));
            }
        }

        Task::batch(tasks)
    }

    fn effective_position_ms(&self, now: Instant) -> u64 {
        let pos_ms = self
            .clock
            .current_position_ms(now)
            .saturating_add(VISUAL_LEAD_MS);
        let offset = self.config.lyric_offset_ms.unsigned_abs();
        if self.config.lyric_offset_ms >= 0 {
            pos_ms.saturating_add(offset)
        } else {
            pos_ms.saturating_sub(offset)
        }
    }

    fn panel_max_chars(&self) -> usize {
        let clamped_px = self
            .config
            .max_panel_width
            .clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
        let size_px = u32::from(self.core.applet.suggested_size(true).0.max(12));
        // Conservative average character width (~0.52 * font_size) so phrases fit cleanly without ellipsis.
        let avg_char_px = (size_px * 52).div_ceil(100).max(7);
        usize::try_from(clamped_px / avg_char_px)
            .unwrap_or(26)
            .clamp(16, 68)
    }

    fn refresh_lyric_index(&mut self, now: Instant) {
        self.last_tick = now;
        if self.lyrics.is_empty() {
            self.current_lyric_index = None;
            self.current_phrase_index = 0;
            return;
        }

        let adjusted_ms = self.effective_position_ms(now);
        let next_idx = lyrics::active_line_index(&self.lyrics, adjusted_ms);
        if next_idx != self.current_lyric_index {
            self.current_lyric_index = next_idx;
            self.current_phrase_index = 0;
            self.line_changed_at = now;
            self.phrase_changed_at = now;
        } else if let Some(idx) = self.current_lyric_index
            && let Some(line) = self.lyrics.get(idx)
        {
            let phrases = lyrics::split_into_phrases(&line.text, self.panel_max_chars());
            let progress = self.current_line_progress();
            // Advance phrase index monotonically within the same line so boundary jitter can never flicker.
            if let Some((phrase_idx, _)) = lyrics::select_phrase(&phrases, progress)
                && phrase_idx > self.current_phrase_index
            {
                self.current_phrase_index = phrase_idx;
                self.phrase_changed_at = now;
            }
        }

        if let Some(label) = self.panel_label() {
            self.last_panel_label = label;
        }

        // Smoothly morph between full-pill melody wave (1.0) and lyric + compact wave (0.0),
        // adapting speed to the track's live MusicVibe (Calm / Groove / Hype).
        let target_morph = if self.is_in_melody_break() { 1.0 } else { 0.0 };
        let diff = target_morph - self.melody_morph;
        if diff.abs() < 0.008 {
            self.melody_morph = target_morph;
        } else {
            self.melody_morph += diff * self.audio_frame.vibe.morph_rate();
        }
    }

    /// Smooth cubic ease-out progress (`0.0..=1.0`) with vibe-adapted duration
    /// (`480 ms` Calm / `340 ms` Groove / `210 ms` Hype).
    fn fade_alpha_since(&self, since: Instant) -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let elapsed_ms = self
            .last_tick
            .saturating_duration_since(since)
            .as_millis() as f32;
        let duration_ms = self.audio_frame.vibe.lyric_fade_ms();
        let t = (elapsed_ms / duration_ms).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        0.22 + 0.78 * eased
    }

    fn active_album_tint(&self) -> Option<Color> {
        if self.config.album_glow {
            self.album_accent
        } else {
            None
        }
    }

    /// Popup full-line fade-in alpha (only triggers when the full lyric line changes).
    fn popup_lyric_fade_alpha(&self) -> f32 {
        self.fade_alpha_since(self.line_changed_at)
    }

    /// Panel 1-line phrase fade-in alpha (triggers on both line changes and phrase switches).
    fn panel_lyric_fade_alpha(&self) -> f32 {
        self.fade_alpha_since(self.phrase_changed_at)
    }

    /// Progress fraction (`0.0..=1.0`) through the currently active lyric line,
    /// adapted to natural singing cadence so long instrumental tails never delay phrase switches.
    fn current_line_progress(&self) -> f32 {
        let Some(idx) = self.current_lyric_index else {
            return 0.0;
        };
        let Some(curr) = self.lyrics.get(idx) else {
            return 0.0;
        };
        let pos_ms = self.effective_position_ms(self.last_tick);
        let next_ms = self.lyrics.get(idx + 1).map_or_else(
            || {
                self.track
                    .as_ref()
                    .and_then(|t| t.duration_ms)
                    .filter(|&d| d > curr.time_ms)
                    .unwrap_or_else(|| curr.time_ms.saturating_add(4_000))
            },
            |next| next.time_ms,
        );
        let raw_span_ms = next_ms.saturating_sub(curr.time_ms).max(400);
        // Cap long unannotated instrumental tails at the line's estimated singing duration
        // so phrases finish naturally before a guitar solo or beat drop.
        let est_sing_ms = lyrics::estimated_sing_duration_ms(&curr.text);
        let tail_cap_ms = if raw_span_ms >= est_sing_ms.saturating_add(4_500) {
            est_sing_ms
        } else {
            10_000
        };
        let span_ms = lyrics::effective_sing_span_ms(raw_span_ms, tail_cap_ms);
        let into_ms = pos_ms.saturating_sub(curr.time_ms);
        #[allow(clippy::cast_precision_loss)]
        {
            (into_ms as f32 / span_ms as f32).clamp(0.0, 1.0)
        }
    }

    /// Returns `true` when the active track has synced lyrics and is currently
    /// in an intro, explicit blank break, or long unannotated instrumental gap.
    fn is_in_melody_break(&self) -> bool {
        if self.lyrics.is_empty() {
            return false;
        }
        let Some(idx) = self.current_lyric_index else {
            return true;
        };
        let Some(line) = self.lyrics.get(idx) else {
            return true;
        };
        if line.text.trim().is_empty() {
            return true;
        }

        // Detect unannotated instrumental breaks (e.g., 10s+ solo with no empty LRC line).
        let pos_ms = self.effective_position_ms(self.last_tick);
        let next_ms = self.lyrics.get(idx + 1).map_or_else(
            || {
                self.track
                    .as_ref()
                    .and_then(|t| t.duration_ms)
                    .filter(|&d| d > line.time_ms)
                    .unwrap_or_else(|| line.time_ms.saturating_add(4_000))
            },
            |next| next.time_ms,
        );
        let raw_span_ms = next_ms.saturating_sub(line.time_ms);
        let est_sing_ms = lyrics::estimated_sing_duration_ms(&line.text);
        if raw_span_ms >= est_sing_ms.saturating_add(4_500) {
            let into_ms = pos_ms.saturating_sub(line.time_ms);
            return into_ms >= est_sing_ms.saturating_add(800);
        }
        false
    }

    fn estimated_panel_pill_width(&self) -> i32 {
        let size = self.core.applet.suggested_size(true);
        let padding = self.core.applet.suggested_padding(true);
        if self.track.is_none() || (self.panel_label().is_none() && !self.is_in_melody_break()) {
            return i32::from(size.0) + i32::from(padding.0) * 2;
        }
        let fixed_w = i32::try_from(
            self.config
                .max_panel_width
                .clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH),
        )
        .unwrap_or(220);
        let waveform_w = 38;
        i32::from(size.0) + fixed_w + waveform_w + i32::from(padding.0) * 4
    }

    fn panel_label(&self) -> Option<String> {
        if !self.lyrics.is_empty() {
            if let Some(idx) = self.current_lyric_index
                && let Some(line) = self.lyrics.get(idx)
            {
                let phrases = lyrics::split_into_phrases(&line.text, self.panel_max_chars());
                let clamped_idx = self
                    .current_phrase_index
                    .min(phrases.len().saturating_sub(1));
                if let Some(phrase) = phrases.get(clamped_idx) {
                    let trimmed = phrase.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
            return None;
        }

        let track = self.track.as_ref()?;
        let label = track.display_label();
        if label.is_empty() { None } else { Some(label) }
    }

    fn save_config(&self) {
        if let Ok(context) = cosmic_config::Config::new(Self::APP_ID, Config::VERSION)
            && let Err(err) = self.config.write_entry(&context)
        {
            eprintln!("aprilrics config save failed: {err}");
        }
    }

    /// Returns `(previous, current, next)` lyric lines with timestamps for click-to-seek.
    fn three_line_window_with_times(&self) -> ThreeLineWindow<'_> {
        if self.lyrics.is_empty() {
            return ThreeLineWindow {
                prev: None,
                curr: "",
                next: None,
            };
        }

        if let Some(idx) = self.current_lyric_index {
            let prev = idx
                .checked_sub(1)
                .and_then(|i| self.lyrics.get(i))
                .map(|l| (l.time_ms, l.text.trim()))
                .filter(|(_, t)| !t.is_empty());
            let curr = self.lyrics.get(idx).map_or("", |l| l.text.trim());
            let next = self
                .lyrics
                .get(idx + 1)
                .map(|l| (l.time_ms, l.text.trim()))
                .filter(|(_, t)| !t.is_empty());
            ThreeLineWindow { prev, curr, next }
        } else {
            let next = self
                .lyrics
                .first()
                .map(|l| (l.time_ms, l.text.trim()))
                .filter(|(_, t)| !t.is_empty());
            ThreeLineWindow {
                prev: None,
                curr: "♪",
                next,
            }
        }
    }

    /// Renders the GPU-accelerated vector waveform canvas at the given width and height.
    fn view_waveform_canvas(&self, width: f32, height: f32) -> Element<'_, Message> {
        let is_playing = self.playback_status == PlaybackStatus::Playing;
        let style = WaveformStyle::from_id(&self.config.waveform_style);
        let frame = if is_playing {
            self.audio_frame
        } else {
            AudioFrame::default()
        };

        canvas(WaveformCanvas {
            frame,
            style,
            is_playing,
            album_tint: self.active_album_tint(),
        })
        .width(Length::Fixed(width))
        .height(Length::Fixed(height.max(16.0)))
        .into()
    }

    fn view_progress_bar(&self, track: &TrackMetadata) -> Element<'_, Message> {
        let pos_ms = self
            .dragging_pos_ms
            .unwrap_or_else(|| self.clock.current_position_ms(self.last_tick));
        let duration_ms = track.duration_ms.unwrap_or(0);
        let elapsed_str = format_mm_ss(pos_ms);
        let remaining_str = if duration_ms > 0 {
            format!("-{}", format_mm_ss(duration_ms.saturating_sub(pos_ms)))
        } else {
            "--:--".to_owned()
        };

        #[allow(clippy::cast_precision_loss)]
        let max_secs = (duration_ms as f64 / 1_000.0).max(1.0);
        #[allow(clippy::cast_precision_loss)]
        let cur_secs = (pos_ms as f64 / 1_000.0).clamp(0.0, max_secs);

        let album_tint = self.active_album_tint();
        let seek_slider = slider(0.0..=max_secs, cur_secs, |secs| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let target_ms = (secs.max(0.0) * 1_000.0).round() as u64;
            Message::SeekPreview(target_ms)
        })
        .on_release(Message::SeekCommit)
        .step(1.0)
        .width(Length::Fill)
        .class(progress_slider_class(album_tint));

        Row::new()
            .width(Length::Fill)
            .spacing(8)
            .align_y(Vertical::Center)
            .push(
                text(elapsed_str)
                    .size(11)
                    .class(cosmic::theme::Text::Custom(dimmed_text_style)),
            )
            .push(seek_slider)
            .push(
                text(remaining_str)
                    .size(11)
                    .class(cosmic::theme::Text::Custom(dimmed_text_style)),
            )
            .into()
    }

    #[allow(clippy::too_many_lines)]
    fn view_now_playing_popup(&self) -> Element<'_, Message> {
        let Some(track) = &self.track else {
            let header = Row::new()
                .width(Length::Fill)
                .push(text("").width(Length::Fill))
                .push(
                    button::icon(icon::from_name("preferences-system-symbolic"))
                        .on_press(Message::ToggleSettingsPage),
                );
            return Column::new()
                .padding(14)
                .spacing(10)
                .align_x(Alignment::Center)
                .push(header)
                .push(
                    image(self.logo_handle.clone())
                        .width(Length::Fixed(40.0))
                        .height(Length::Fixed(40.0))
                        .content_fit(ContentFit::Contain),
                )
                .push(text::body(fl!("no-media-playing")))
                .into();
        };

        // --- TOP HEADER: [28x28 Art + Title/Artist (click to focus player)] [Player Switch] [Settings Gear] ---
        let artwork_raw: Element<'_, Message> = if let Some(handle) = &self.album_art {
            image(handle.clone())
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(28.0))
                .content_fit(ContentFit::Cover)
                .into()
        } else {
            image(self.logo_handle.clone())
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(28.0))
                .content_fit(ContentFit::Contain)
                .into()
        };
        let artwork_widget: Element<'_, Message> = container(artwork_raw)
            .padding(1)
            .class(cosmic::theme::Container::Custom(Box::new(|theme| {
                let on_bg = Color::from(theme.cosmic().on_bg_color());
                container::Style {
                    border: Border {
                        color: Color { a: 0.16, ..on_bg },
                        width: 1.0,
                        radius: 6.0.into(),
                    },
                    shadow: Shadow {
                        color: Color::from_rgba(0.0, 0.0, 0.0, 0.28),
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 4.0,
                    },
                    ..Default::default()
                }
            })))
            .into();

        let title = if track.title.trim().is_empty() {
            fl!("unknown-track")
        } else {
            track.title.clone()
        };
        let subtitle = if track.artist.trim().is_empty() {
            track.album.trim().to_owned()
        } else {
            track.artist.trim().to_owned()
        };

        let active_theme = cosmic::theme::active();
        let title_color = Color::from(active_theme.cosmic().on_bg_color());
        let mut sub_color = title_color;
        sub_color.a *= 0.60;

        let title_widget = text(title)
            .size(13)
            .width(Length::Fill)
            .wrapping(Wrapping::None)
            .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
            .class(cosmic::theme::Text::Color(title_color));

        let header_text: Element<'_, Message> = if subtitle.is_empty() {
            container(title_widget)
                .width(Length::Fill)
                .clip(true)
                .into()
        } else {
            let sub_widget = text(subtitle)
                .size(11)
                .width(Length::Fill)
                .wrapping(Wrapping::None)
                .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                .class(cosmic::theme::Text::Color(sub_color));
            container(
                Column::new()
                    .width(Length::Fill)
                    .spacing(1)
                    .push(title_widget)
                    .push(sub_widget),
            )
            .width(Length::Fill)
            .clip(true)
            .into()
        };

        let track_identity = mouse_area(
            Row::new()
                .width(Length::Fill)
                .spacing(8)
                .align_y(Vertical::Center)
                .push(artwork_widget)
                .push(header_text),
        )
        .on_press(Message::RaisePlayer)
        .interaction(mouse::Interaction::Pointer);

        let mut top_bar = Row::new()
            .width(Length::Fill)
            .spacing(6)
            .align_y(Vertical::Center)
            .push(track_identity);

        if self.players.len() > 1 {
            top_bar = top_bar.push(
                button::icon(icon::from_name("view-list-symbolic"))
                    .icon_size(15)
                    .class(utility_icon_button_class())
                    .on_press(Message::CyclePlayer),
            );
        }

        top_bar = top_bar.push(
            button::icon(icon::from_name("preferences-system-symbolic"))
                .icon_size(15)
                .class(utility_icon_button_class())
                .on_press(Message::ToggleSettingsPage),
        );

        // --- CENTERPIECE: Fixed-Height 3-Line Karaoke Synced Lyrics Stage (click prev/next to seek) ---
        let lyrics_inner: Element<'_, Message> = if self.lyrics.is_empty() {
            self.view_waveform_canvas(200.0, 28.0)
        } else {
            let ThreeLineWindow {
                prev: prev_opt,
                curr: curr_line,
                next: next_opt,
            } = self.three_line_window_with_times();
            let is_melody = curr_line.is_empty() || curr_line == "♪";
            let fade_alpha = self.popup_lyric_fade_alpha();

            let prev_widget: Element<'_, Message> = if let Some((ts, line)) = prev_opt {
                mouse_area(
                    text(line)
                        .size(12)
                        .width(Length::Fill)
                        .align_x(Horizontal::Center)
                        .wrapping(Wrapping::None)
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                        .class(cosmic::theme::Text::Custom(muted_lyric_style)),
                )
                .on_press(Message::SeekJumpMs(ts))
                .into()
            } else {
                text("").size(12).width(Length::Fill).into()
            };

            let next_widget: Element<'_, Message> = if let Some((ts, line)) = next_opt {
                mouse_area(
                    text(line)
                        .size(12)
                        .width(Length::Fill)
                        .align_x(Horizontal::Center)
                        .wrapping(Wrapping::None)
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                        .class(cosmic::theme::Text::Custom(muted_lyric_style)),
                )
                .on_press(Message::SeekJumpMs(ts))
                .into()
            } else {
                text("").size(12).width(Length::Fill).into()
            };

            let current_widget: Element<'_, Message> = if is_melody {
                container(self.view_waveform_canvas(170.0, 24.0))
                    .width(Length::Fill)
                    .align_x(Horizontal::Center)
                    .into()
            } else {
                let progress = self.current_line_progress();
                let (sung, upcoming) = split_karaoke_progress(curr_line, progress);
                let has_sung = !sung.is_empty();

                let mut sung_color = title_color;
                sung_color.a *= fade_alpha;
                let mut upcoming_color = title_color;
                upcoming_color.a *= 0.40 * fade_alpha;

                if self.playback_status == PlaybackStatus::Playing && has_sung {
                    rich_text::<(), Message, cosmic::Theme, cosmic::Renderer>([
                        span(sung).color(sung_color),
                        span(upcoming).color(upcoming_color),
                    ])
                    .size(18)
                    .width(Length::Fill)
                    .align_x(Horizontal::Center)
                    .wrapping(Wrapping::WordOrGlyph)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(2)))
                    .into()
                } else {
                    text(curr_line)
                        .size(18)
                        .width(Length::Fill)
                        .align_x(Horizontal::Center)
                        .wrapping(Wrapping::WordOrGlyph)
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(2)))
                        .class(cosmic::theme::Text::Color(sung_color))
                        .into()
                }
            };

            Column::new()
                .width(Length::Fill)
                .spacing(6)
                .align_x(Alignment::Center)
                .push(prev_widget)
                .push(current_widget)
                .push(next_widget)
                .into()
        };

        let lyrics_block = container(lyrics_inner)
            .width(Length::Fill)
            .height(Length::Fixed(96.0))
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center);

        // --- BOTTOM: Progress Bar + Transport Controls + Quick Waveform Switch ---
        let play_pause_icon = if self.playback_status == PlaybackStatus::Playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        };

        let play_beat = if self.playback_status == PlaybackStatus::Playing {
            self.audio_frame.beat.clamp(0.0, 1.0).powf(1.3)
        } else {
            0.0
        };
        let play_tint = self.active_album_tint();

        let play_btn_wrapped = container(
            button::icon(icon::from_name(play_pause_icon))
                .icon_size(20)
                .padding(8)
                .class(play_button_class(play_tint))
                .on_press(Message::MediaAction(MediaCommand::PlayPause)),
        )
        .padding(2)
        .class(cosmic::theme::Container::Custom(Box::new(move |theme| {
            let base = play_tint.unwrap_or_else(|| Color::from(theme.cosmic().accent_color()));
            let halo_alpha = (play_beat * 0.62).clamp(0.0, 0.72);
            container::Style {
                background: Some(Background::Color(Color {
                    a: (play_beat * 0.18).clamp(0.0, 0.22),
                    ..base
                })),
                border: Border {
                    color: Color {
                        a: halo_alpha,
                        ..base
                    },
                    width: 1.5,
                    radius: 999.0.into(),
                },
                ..Default::default()
            }
        })));

        let controls = Row::new()
            .width(Length::Fill)
            .align_y(Vertical::Center)
            .push(text("").width(Length::Fill))
            .push(
                Row::new()
                    .spacing(18)
                    .align_y(Vertical::Center)
                    .push(
                        button::icon(icon::from_name("media-skip-backward-symbolic"))
                            .icon_size(18)
                            .on_press(Message::MediaAction(MediaCommand::Previous)),
                    )
                    .push(play_btn_wrapped)
                    .push(
                        button::icon(icon::from_name("media-skip-forward-symbolic"))
                            .icon_size(18)
                            .on_press(Message::MediaAction(MediaCommand::Next)),
                    ),
            )
            .push(
                container(
                    button::icon(icon::from_name("audio-x-generic-symbolic"))
                        .icon_size(15)
                        .class(utility_icon_button_class())
                        .on_press(Message::CycleWaveformStyle(1)),
                )
                .width(Length::Fill)
                .align_x(Horizontal::Right),
            );

        let body = Column::new()
            .width(Length::Fill)
            .spacing(10)
            .align_x(Alignment::Center)
            .push(top_bar)
            .push(lyrics_block)
            .push(self.view_progress_bar(track))
            .push(controls);

        let album_tint = self.active_album_tint();
        container(body)
            .padding([14, 18])
            .width(Length::Fixed(376.0))
            .height(Length::Fixed(260.0))
            .class(cosmic::theme::Container::Custom(Box::new(move |theme| {
                let cosmic = theme.cosmic();
                let base_bg = Color::from(cosmic.bg_component_color());
                let on_bg = Color::from(cosmic.on_bg_color());
                // Calm album-tinted glass body; localized specular rim + border carry the beat punch.
                let tinted_mid = album_tint
                    .map_or(base_bg, |tint| blend_rgb(base_bg, tint, 0.17 + play_beat * 0.03));
                let top_sheen = blend_rgb(tinted_mid, on_bg, 0.07 + play_beat * 0.07);
                let bot_depth = blend_rgb(
                    album_tint.map_or(base_bg, |tint| blend_rgb(base_bg, tint, 0.06)),
                    Color::BLACK,
                    0.22,
                );
                let grad = Gradient::Linear(
                    Linear::new(Radians(std::f32::consts::PI))
                        .add_stop(0.0, top_sheen)
                        .add_stop(0.28, tinted_mid)
                        .add_stop(1.0, bot_depth),
                );
                let border_color = if let Some(tint) = album_tint {
                    Color {
                        a: (0.24 + play_beat * 0.44).clamp(0.0, 0.72),
                        ..tint
                    }
                } else {
                    let mut c = Color::from(cosmic.accent_color());
                    c.a = (0.14 + play_beat * 0.36).clamp(0.0, 0.52);
                    c
                };
                let shadow_color = album_tint.map_or_else(
                    || Color::from_rgba(0.0, 0.0, 0.0, 0.42),
                    |tint| Color {
                        a: (0.16 + play_beat * 0.26).clamp(0.0, 0.46),
                        ..tint
                    },
                );
                container::Style {
                    background: Some(Background::Gradient(grad)),
                    border: Border {
                        color: border_color,
                        width: 1.0,
                        radius: 22.0.into(),
                    },
                    shadow: Shadow {
                        color: shadow_color,
                        offset: Vector::new(0.0, 6.0),
                        blur_radius: 18.0 + play_beat * 6.0,
                    },
                    ..Default::default()
                }
            })))
            .into()
    }

    fn view_settings_popup(&self) -> Element<'_, Message> {
        let header = Row::new()
            .width(Length::Fill)
            .spacing(8)
            .align_y(Vertical::Center)
            .push(
                button::icon(icon::from_name("go-previous-symbolic"))
                    .on_press(Message::ToggleSettingsPage),
            )
            .push(text::title4(fl!("settings")));

        let width_controls = Row::new()
            .spacing(6)
            .align_y(Vertical::Center)
            .push(
                button::icon(icon::from_name("list-remove-symbolic")).on_press(
                    Message::AdjustPanelWidth(-i32::try_from(PANEL_WIDTH_STEP).unwrap_or(20)),
                ),
            )
            .push(text::body(format!("{} px", self.config.max_panel_width)))
            .push(
                button::icon(icon::from_name("list-add-symbolic")).on_press(
                    Message::AdjustPanelWidth(i32::try_from(PANEL_WIDTH_STEP).unwrap_or(20)),
                ),
            );

        let offset_controls = Row::new()
            .spacing(6)
            .align_y(Vertical::Center)
            .push(
                button::icon(icon::from_name("list-remove-symbolic"))
                    .on_press(Message::AdjustLyricOffset(-LYRIC_OFFSET_STEP_MS)),
            )
            .push(text::body(format!("{:+} ms", self.config.lyric_offset_ms)))
            .push(
                button::icon(icon::from_name("list-add-symbolic"))
                    .on_press(Message::AdjustLyricOffset(LYRIC_OFFSET_STEP_MS)),
            );

        let current_style = WaveformStyle::from_id(&self.config.waveform_style);
        let waveform_controls = Row::new()
            .spacing(6)
            .align_y(Vertical::Center)
            .push(
                button::icon(icon::from_name("go-previous-symbolic"))
                    .on_press(Message::CycleWaveformStyle(-1)),
            )
            .push(text::body(current_style.label()))
            .push(
                button::icon(icon::from_name("go-next-symbolic"))
                    .on_press(Message::CycleWaveformStyle(1)),
            );

        let list = widget::list_column()
            .add(settings::item(fl!("waveform-style"), waveform_controls))
            .add(settings::item(fl!("panel-width"), width_controls))
            .add(settings::item(fl!("lyric-offset"), offset_controls))
            .add(settings::item(
                fl!("album-glow"),
                toggler(self.config.album_glow).on_toggle(Message::ToggleAlbumGlow),
            ))
            .add(settings::item(
                fl!("show-when-idle"),
                toggler(self.config.show_when_idle).on_toggle(Message::ToggleShowWhenIdle),
            ));

        Column::new()
            .padding(14)
            .spacing(12)
            .push(header)
            .push(list)
            .into()
    }
}

/// Splits a lyric line cleanly at a word boundary for progressive karaoke highlighting.
fn split_karaoke_progress(line: &str, progress: f32) -> (String, String) {
    let total_chars = line.chars().count();
    if total_chars == 0 || progress <= 0.02 {
        return (String::new(), line.to_owned());
    }
    if progress >= 0.98 {
        return (line.to_owned(), String::new());
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let target_chars = ((total_chars as f32) * progress).round() as usize;

    let mut split_byte = line.len();
    for (seen, (byte_idx, ch)) in line.char_indices().enumerate() {
        if seen >= target_chars && ch.is_whitespace() {
            split_byte = byte_idx;
            break;
        }
    }

    let (left, right) = line.split_at(split_byte);
    (left.to_owned(), right.to_owned())
}

fn blend_rgb(base: Color, tint: Color, amount: f32) -> Color {
    let t = amount.clamp(0.0, 1.0);
    Color {
        r: (base.r + (tint.r - base.r) * t).clamp(0.0, 1.0),
        g: (base.g + (tint.g - base.g) * t).clamp(0.0, 1.0),
        b: (base.b + (tint.b - base.b) * t).clamp(0.0, 1.0),
        a: base.a.clamp(0.0, 1.0),
    }
}

fn format_mm_ss(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

fn dimmed_text_style(theme: &cosmic::Theme) -> cosmic::iced::widget::text::Style {
    let mut color = Color::from(theme.cosmic().on_bg_color());
    color.a *= 0.6;
    cosmic::iced::widget::text::Style {
        color: Some(color),
        ..Default::default()
    }
}

fn muted_lyric_style(theme: &cosmic::Theme) -> cosmic::iced::widget::text::Style {
    let mut color = Color::from(theme.cosmic().on_bg_color());
    color.a *= 0.42;
    cosmic::iced::widget::text::Style {
        color: Some(color),
        ..Default::default()
    }
}

/// Unified primary Play/Pause button: crisp `on_bg` gently kissed by `album_tint` when Album Glow
/// is active (avoiding system-accent clashes), falling back to `Button::Suggested` when off.
fn play_button_class(album_tint: Option<Color>) -> cosmic::theme::Button {
    let Some(tint) = album_tint else {
        return cosmic::theme::Button::Suggested;
    };

    let make_style = move |theme: &cosmic::Theme, tint_mix: f32, bg_alpha: f32| {
        let cosmic = theme.cosmic();
        let on_bg = Color::from(cosmic.on_bg_color());
        let bg_ink = Color::from(cosmic.bg_component_color());
        let fill = blend_rgb(on_bg, tint, tint_mix);
        let mut style = button::Style::new();
        style.background = Some(Background::Color(Color {
            a: bg_alpha,
            ..fill
        }));
        style.icon_color = Some(bg_ink);
        style.text_color = Some(bg_ink);
        style.border_radius = 999.0.into();
        style
    };

    cosmic::theme::Button::Custom {
        active: Box::new(move |_focused, theme| make_style(theme, 0.14, 0.96)),
        hovered: Box::new(move |_focused, theme| make_style(theme, 0.06, 1.0)),
        pressed: Box::new(move |_focused, theme| make_style(theme, 0.22, 0.88)),
        disabled: Box::new(move |theme| make_style(theme, 0.14, 0.40)),
    }
}

/// Subtle utility icon button (settings, player switch, waveform toggle): sits quietly at 58%
/// opacity and brightens cleanly on hover so title and lyrics own the visual hierarchy.
fn utility_icon_button_class() -> cosmic::theme::Button {
    let make_style = |theme: &cosmic::Theme, icon_alpha: f32, hover_bg: f32| {
        let on_bg = Color::from(theme.cosmic().on_bg_color());
        let mut style = button::Style::new();
        style.background = (hover_bg > 0.0).then_some(Background::Color(Color {
            a: hover_bg,
            ..on_bg
        }));
        style.icon_color = Some(Color {
            a: icon_alpha,
            ..on_bg
        });
        style.text_color = Some(Color {
            a: icon_alpha,
            ..on_bg
        });
        style.border_radius = 999.0.into();
        style
    };

    cosmic::theme::Button::Custom {
        active: Box::new(move |_focused, theme| make_style(theme, 0.58, 0.0)),
        hovered: Box::new(move |_focused, theme| make_style(theme, 0.95, 0.10)),
        pressed: Box::new(move |_focused, theme| make_style(theme, 1.0, 0.16)),
        disabled: Box::new(move |theme| make_style(theme, 0.30, 0.0)),
    }
}

/// Slim, glass-integrated media seek slider that matches the card's color story instead of
/// competing with the Play/Pause button.
fn progress_slider_class(album_tint: Option<Color>) -> cosmic::theme::iced::Slider {
    let build = move |theme: &cosmic::Theme, handle_px: u16, fill_alpha: f32| {
        let cosmic = theme.cosmic();
        let on_bg = Color::from(cosmic.on_bg_color());
        let active_col = album_tint.map_or_else(
            || Color::from(cosmic.accent.base),
            |tint| Color {
                a: fill_alpha,
                ..blend_rgb(on_bg, tint, 0.16)
            },
        );
        let inactive_col = Color { a: 0.18, ..on_bg };
        slider::Style {
            rail: cosmic::iced::widget::slider::Rail {
                backgrounds: (
                    Background::Color(active_col),
                    Background::Color(inactive_col),
                ),
                border: Border {
                    radius: 999.0.into(),
                    color: Color::TRANSPARENT,
                    width: 0.0,
                },
                width: 3.5,
            },
            handle: cosmic::iced::widget::slider::Handle {
                shape: cosmic::iced::widget::slider::HandleShape::Rectangle {
                    height: handle_px,
                    width: handle_px,
                    border_radius: 999.0.into(),
                },
                border_color: Color::TRANSPARENT,
                border_width: 0.0,
                background: Background::Color(active_col),
            },
            breakpoint: cosmic::iced::widget::slider::Breakpoint { color: on_bg },
        }
    };

    cosmic::theme::iced::Slider::Custom {
        active: Rc::new(move |theme| build(theme, 10, 0.86)),
        hovered: Rc::new(move |theme| build(theme, 13, 0.98)),
        dragging: Rc::new(move |theme| build(theme, 14, 1.0)),
    }
}

/// Create a COSMIC application from the app model
impl cosmic::Application for AppModel {
    /// The async executor that will be used to run your application's commands.
    type Executor = cosmic::executor::Default;

    /// Data that your application receives to its init method.
    type Flags = ();

    /// Messages which the application and its widgets will emit.
    type Message = Message;

    /// Unique identifier in RDNN (reverse domain name notation) format.
    const APP_ID: &'static str = "dev.kennethbulaga.Aprilrics";

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    /// Initializes the application with any given flags and startup commands.
    fn init(
        core: cosmic::Core,
        _flags: Self::Flags,
    ) -> (Self, Task<cosmic::Action<Self::Message>>) {
        let now = Instant::now();
        let app = AppModel {
            core,
            popup: None,
            popup_page: PopupPage::NowPlaying,
            config: cosmic_config::Config::new(Self::APP_ID, Config::VERSION)
                .map(|context| match Config::get_entry(&context) {
                    Ok(config) => config,
                    Err((_errors, config)) => config,
                })
                .unwrap_or_default(),
            logo_handle: image::Handle::from_bytes(APP_LOGO_BYTES),
            players: Vec::new(),
            preferred_player: None,
            active_player: None,
            active_owner: None,
            track: None,
            playback_status: PlaybackStatus::Stopped,
            clock: PositionClock::default(),
            lyrics: Vec::new(),
            current_lyric_index: None,
            current_phrase_index: 0,
            line_changed_at: now,
            phrase_changed_at: now,
            dragging_pos_ms: None,
            last_tick: now,
            active_lyrics_key: None,
            not_found_cache: HashSet::new(),
            album_art: None,
            album_accent: None,
            active_art_url: None,
            audio_frame: AudioFrame::default(),
            melody_morph: 0.0,
            last_panel_label: String::new(),
        };

        (app, Task::none())
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    /// Draws the panel applet button:
    /// - Idle: Aprilrics logo (or hidden if `show_when_idle == false`)
    /// - Active: `[Album Photo] [Fixed-width 1-line synced lyric] [Audio-reactive wavy bars]`
    #[allow(clippy::too_many_lines)]
    fn view(&self) -> Element<'_, Self::Message> {
        let size = self.core.applet.suggested_size(true);
        let padding = self.core.applet.suggested_padding(true);
        let art_px = f32::from(size.0);

        let in_melody = self.is_in_melody_break();
        let panel_text = self.panel_label();

        if panel_text.is_none() && !in_melody {
            if !self.config.show_when_idle {
                return self.core.applet.autosize_window(text("")).into();
            }

            let icon_size = self.core.applet.suggested_size(false);
            let idle_icon = image(self.logo_handle.clone())
                .width(Length::Fixed(f32::from(icon_size.0)))
                .height(Length::Fixed(f32::from(icon_size.1)))
                .content_fit(ContentFit::Contain);

            let idle_button = self
                .core
                .applet
                .button_from_element(idle_icon, false)
                .on_press(Message::TogglePopup);

            return self.core.applet.autosize_window(idle_button).into();
        }

        let is_paused = self.playback_status != PlaybackStatus::Playing;
        let fade_alpha = self.panel_lyric_fade_alpha();
        let beat = if is_paused {
            0.0
        } else {
            self.audio_frame.beat.clamp(0.0, 1.0).powf(1.3)
        };
        let album_tint = self.active_album_tint();

        // Physical beat-synced album cover bounce inside a FIXED box (zero layout shift!).
        let art_box_px = art_px + 2.0;
        let dyn_art_px = ((art_px - 2.5) + beat * 3.5).clamp(10.0, art_px + 1.0);

        let leading_img: Element<'_, Self::Message> = if let Some(handle) = &self.album_art {
            image(handle.clone())
                .width(Length::Fixed(dyn_art_px))
                .height(Length::Fixed(dyn_art_px))
                .content_fit(ContentFit::Cover)
                .into()
        } else {
            image(self.logo_handle.clone())
                .width(Length::Fixed(dyn_art_px))
                .height(Length::Fixed(dyn_art_px))
                .content_fit(ContentFit::Contain)
                .into()
        };

        let leading: Element<'_, Self::Message> = container(leading_img)
            .width(Length::Fixed(art_box_px))
            .height(Length::Fixed(art_box_px))
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .class(cosmic::theme::Container::Custom(Box::new(move |theme| {
                let glow = album_tint
                    .unwrap_or_else(|| Color::from(theme.cosmic().accent_color()));
                let ring_alpha = if is_paused {
                    0.0
                } else {
                    (0.18 + beat * 0.80).clamp(0.0, 0.98)
                };
                container::Style {
                    border: Border {
                        color: Color {
                            a: ring_alpha,
                            ..glow
                        },
                        width: 1.5,
                        radius: 5.0.into(),
                    },
                    shadow: Shadow {
                        color: Color {
                            a: if is_paused {
                                0.0
                            } else {
                                (0.20 + beat * 0.45).clamp(0.0, 0.65)
                            },
                            ..glow
                        },
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 5.0 + beat * 4.0,
                    },
                    ..Default::default()
                }
            })))
            .into();

        let fixed_width = f32::from(
            u16::try_from(
                self.config
                    .max_panel_width
                    .clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH),
            )
            .unwrap_or(220),
        );

        let pad_f = f32::from(padding.0);
        let compact_wave_w = 38.0_f32;
        let full_wave_w = fixed_width + compact_wave_w + pad_f;
        let morph = self.melody_morph.clamp(0.0, 1.0);
        let wave_h = art_px.max(16.0) - 2.0;

        let inner_row = if morph >= 0.99 {
            // Fully morphed into full-pill melody visualizer.
            let full_wave = self.view_waveform_canvas(full_wave_w, wave_h);
            Row::new()
                .spacing(padding.0)
                .padding([0, padding.0])
                .align_y(Vertical::Center)
                .push(leading)
                .push(full_wave)
        } else {
            // Smooth Dynamic Island morph: as lyrics appear, waveform shrinks smoothly
            // from `full_wave_w` -> `38 px` while lyric width expands `0 -> fixed_width`,
            // keeping total pill width 100% constant (zero layout shift!).
            let wave_w = compact_wave_w + (full_wave_w - compact_wave_w) * morph;
            let text_w = (full_wave_w - wave_w - pad_f).max(0.0);
            let display_text = panel_text.unwrap_or_else(|| self.last_panel_label.clone());

            let active_theme = cosmic::theme::active();
            let base_text = Color::from(active_theme.cosmic().on_bg_color());
            let glow_target = album_tint
                .unwrap_or_else(|| Color::from(active_theme.cosmic().accent_color()));
            let mut label_color = blend_rgb(base_text, glow_target, beat * 0.22);
            let visibility = (1.0 - morph).clamp(0.0, 1.0);
            label_color.a = ((if is_paused { 0.55 } else { fade_alpha }) * visibility).clamp(0.0, 1.0);

            let waveform = self.view_waveform_canvas(wave_w, wave_h);

            if text_w < 6.0 {
                Row::new()
                    .spacing(padding.0)
                    .padding([0, padding.0])
                    .align_y(Vertical::Center)
                    .push(leading)
                    .push(self.view_waveform_canvas(full_wave_w, wave_h))
            } else {
                let label_widget = text(display_text)
                    .size(size.0.saturating_sub(1))
                    .width(Length::Fixed(text_w))
                    .wrapping(Wrapping::None)
                    .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                    .class(cosmic::theme::Text::Color(label_color));

                Row::new()
                    .spacing(padding.0)
                    .padding([0, padding.0])
                    .align_y(Vertical::Center)
                    .push(leading)
                    .push(label_widget)
                    .push(waveform)
            }
        };

        // Tactile 3-stop vertical glass pill (top specular highlight -> album-tinted core -> deep bottom).
        let content = container(inner_row).class(cosmic::theme::Container::Custom(Box::new(
            move |theme| {
                let cosmic = theme.cosmic();
                let glow = album_tint
                    .unwrap_or_else(|| Color::from(cosmic.accent_color()));
                let on_bg = Color::from(cosmic.on_bg_color());
                let top_highlight = blend_rgb(glow, on_bg, 0.35);
                let top_alpha = if is_paused {
                    0.0
                } else {
                    (0.14 + beat * 0.26).clamp(0.0, 0.42)
                };
                let mid_alpha = if is_paused {
                    0.0
                } else {
                    (0.06 + beat * 0.20).clamp(0.0, 0.26)
                };
                let bot_alpha = if is_paused {
                    0.0
                } else {
                    (0.02 + beat * 0.08).clamp(0.0, 0.12)
                };
                let border_alpha = if is_paused {
                    0.0
                } else {
                    (0.14 + beat * 0.66).clamp(0.0, 0.80)
                };
                let grad = Gradient::Linear(
                    Linear::new(Radians(std::f32::consts::PI))
                        .add_stop(0.0, Color { a: top_alpha, ..top_highlight })
                        .add_stop(0.35, Color { a: mid_alpha, ..glow })
                        .add_stop(1.0, Color { a: bot_alpha, ..Color::BLACK }),
                );
                container::Style {
                    background: Some(Background::Gradient(grad)),
                    border: Border {
                        color: Color {
                            a: border_alpha,
                            ..glow
                        },
                        width: 1.5,
                        radius: 12.0.into(),
                    },
                    shadow: Shadow {
                        color: Color {
                            a: if is_paused {
                                0.0
                            } else {
                                (0.08 + beat * 0.32).clamp(0.0, 0.42)
                            },
                            ..glow
                        },
                        offset: Vector::new(0.0, 1.0),
                        blur_radius: 6.0 + beat * 6.0,
                    },
                    ..Default::default()
                }
            },
        )));

        let panel_button = button::custom(content)
            .width(Length::Shrink)
            .height(Length::Shrink)
            .class(cosmic::theme::Button::AppletIcon)
            .on_press(Message::TogglePopup);

        self.core.applet.autosize_window(panel_button).into()
    }

    /// Draws the expanded Dynamic Island popup (split controls + 3-line lyrics, or settings).
    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        let content = match self.popup_page {
            PopupPage::NowPlaying => self.view_now_playing_popup(),
            PopupPage::Settings => self.view_settings_popup(),
        };

        self.core.applet.popup_container(content).into()
    }

    /// Registers persistent MPRIS D-Bus subscription, config watcher, and conditional
    /// active-only subscriptions (100ms lyric/progress ticker + real audio-reactive monitor).
    fn subscription(&self) -> Subscription<Self::Message> {
        let mut subs = vec![
            mpris::subscription().map(Message::MprisEvent),
            self.core()
                .watch_config::<Config>(Self::APP_ID)
                .map(|update| Message::UpdateConfig(update.config)),
        ];

        if self.playback_status == PlaybackStatus::Playing {
            if !self.lyrics.is_empty() || self.popup.is_some() {
                subs.push(time::every(LYRIC_SYNC_INTERVAL).map(|_| Message::Tick));
            }
            subs.push(audio::subscription().map(Message::AudioLevels));
        }

        Subscription::batch(subs)
    }

    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Self::Message) -> Task<cosmic::Action<Self::Message>> {
        match message {
            Message::UpdateConfig(config) => {
                self.config = config;
                let now = Instant::now();
                let task = self.sync_active_player(now);
                self.refresh_lyric_index(now);
                return task;
            }
            Message::AdjustPanelWidth(delta) => {
                let next = self
                    .config
                    .max_panel_width
                    .saturating_add_signed(delta)
                    .clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
                if next != self.config.max_panel_width {
                    self.config.max_panel_width = next;
                    self.save_config();
                }
            }
            Message::AdjustLyricOffset(delta) => {
                let next = self
                    .config
                    .lyric_offset_ms
                    .saturating_add(delta)
                    .clamp(MIN_LYRIC_OFFSET_MS, MAX_LYRIC_OFFSET_MS);
                if next != self.config.lyric_offset_ms {
                    self.config.lyric_offset_ms = next;
                    self.save_config();
                    self.refresh_lyric_index(Instant::now());
                }
            }
            Message::ToggleShowWhenIdle(show) => {
                if self.config.show_when_idle != show {
                    self.config.show_when_idle = show;
                    self.save_config();
                }
            }
            Message::ToggleAlbumGlow(enabled) => {
                if self.config.album_glow != enabled {
                    self.config.album_glow = enabled;
                    self.save_config();
                }
            }
            Message::CycleWaveformStyle(delta) => {
                let next = WaveformStyle::from_id(&self.config.waveform_style).step(delta);
                next.as_id().clone_into(&mut self.config.waveform_style);
                self.save_config();
            }
            Message::CyclePlayer => {
                if self.players.len() > 1 {
                    let cur_idx = self
                        .active_player
                        .as_deref()
                        .and_then(|cur| self.players.iter().position(|p| p.bus_name == cur))
                        .unwrap_or(0);
                    let next_idx = (cur_idx + 1) % self.players.len();
                    self.preferred_player = Some(self.players[next_idx].bus_name.clone());
                    return self.sync_active_player(Instant::now());
                }
            }
            Message::ToggleSettingsPage => {
                self.popup_page = match self.popup_page {
                    PopupPage::NowPlaying => PopupPage::Settings,
                    PopupPage::Settings => PopupPage::NowPlaying,
                };
            }
            Message::MprisEvent(event) => {
                let now = Instant::now();
                match event {
                    MprisEvent::PlayersUpdated(players) => {
                        self.players = players;
                        return self.sync_active_player(now);
                    }
                    MprisEvent::Seeked {
                        sender_owner,
                        position_ms,
                    } => {
                        if self.active_owner.as_deref() == Some(sender_owner.as_str()) {
                            self.clock.on_seek(position_ms, self.playback_status, now);
                            self.current_phrase_index = 0;
                            self.refresh_lyric_index(now);
                        }
                    }
                }
            }
            Message::PositionCalibrated(Some((track_key, pos_ms, sampled_at))) => {
                if self.active_lyrics_key.as_deref() == Some(track_key.as_str())
                    && self.playback_status == PlaybackStatus::Playing
                    && self.dragging_pos_ms.is_none()
                {
                    self.clock.sync(pos_ms, self.playback_status, sampled_at);
                    self.refresh_lyric_index(Instant::now());
                }
            }
            Message::LyricsLoaded(result) => {
                if self.active_lyrics_key.as_deref() != Some(result.cache_key.as_str()) {
                    return Task::none();
                }

                match result.outcome {
                    LyricsOutcome::Found(lines) => {
                        self.lyrics = lines;
                        self.refresh_lyric_index(Instant::now());
                    }
                    LyricsOutcome::NotFound => {
                        self.not_found_cache.insert(result.cache_key);
                        self.lyrics.clear();
                        self.current_lyric_index = None;
                    }
                    LyricsOutcome::Error(err) => {
                        eprintln!("aprilrics lyrics fetch error: {err}");
                        self.lyrics.clear();
                        self.current_lyric_index = None;
                    }
                }
            }
            Message::ArtworkLoaded(result) => {
                if self.active_art_url.as_deref() == Some(result.url.as_str()) {
                    self.album_art = result.handle;
                    self.album_accent = result.accent;
                }
            }
            Message::AudioLevels(frame) => {
                self.audio_frame = frame;
                if self.playback_status == PlaybackStatus::Playing {
                    self.refresh_lyric_index(Instant::now());
                }
            }
            Message::Tick => {
                self.refresh_lyric_index(Instant::now());
            }
            Message::MediaAction(command) => {
                if let Some(bus_name) = self.active_player.clone() {
                    return Task::perform(
                        mpris::send_command(bus_name, command),
                        |res| cosmic::Action::App(Message::MediaCommandFinished(res)),
                    );
                }
            }
            Message::RaisePlayer => {
                let mut tasks = Vec::new();
                if let Some(bus_name) = self.active_player.clone() {
                    tasks.push(Task::perform(mpris::raise_player(bus_name), |res| {
                        cosmic::Action::App(Message::RaisePlayerFinished(res))
                    }));
                }
                if let Some(p) = self.popup.take() {
                    self.popup_page = PopupPage::NowPlaying;
                    tasks.push(destroy_popup(p));
                }
                if !tasks.is_empty() {
                    return Task::batch(tasks);
                }
            }
            Message::RaisePlayerFinished(Err(err)) => {
                eprintln!("aprilrics raise player error: {err}");
            }
            Message::MediaCommandFinished(Err(err)) => {
                eprintln!("aprilrics media command error: {err}");
            }
            Message::MediaCommandFinished(Ok(Some(pos_ms))) => {
                let now = Instant::now();
                self.clock.sync(pos_ms, self.playback_status, now);
                self.current_phrase_index = 0;
                self.refresh_lyric_index(now);
            }
            Message::RaisePlayerFinished(Ok(()))
            | Message::PositionCalibrated(None)
            | Message::MediaCommandFinished(Ok(None))
            | Message::SeekFinished(Ok(_)) => {}
            Message::SeekPreview(target_ms) => {
                self.dragging_pos_ms = Some(target_ms);
            }
            Message::SeekCommit => {
                if let Some(target_ms) = self.dragging_pos_ms.take() {
                    let now = Instant::now();
                    let current_ms = self.clock.current_position_ms(now);
                    self.clock.on_seek(target_ms, self.playback_status, now);
                    self.current_phrase_index = 0;
                    self.refresh_lyric_index(now);
                    if let Some(bus_name) = self.active_player.clone() {
                        let track_id = self.track.as_ref().and_then(|t| t.track_id.clone());
                        return Task::perform(
                            mpris::seek_to_position(bus_name, track_id, target_ms, current_ms),
                            |res| cosmic::Action::App(Message::SeekFinished(res)),
                        );
                    }
                }
            }
            Message::SeekJumpMs(target_ms) => {
                self.dragging_pos_ms = None;
                let now = Instant::now();
                let current_ms = self.clock.current_position_ms(now);
                self.clock.on_seek(target_ms, self.playback_status, now);
                self.current_phrase_index = 0;
                self.refresh_lyric_index(now);
                if let Some(bus_name) = self.active_player.clone() {
                    let track_id = self.track.as_ref().and_then(|t| t.track_id.clone());
                    return Task::perform(
                        mpris::seek_to_position(bus_name, track_id, target_ms, current_ms),
                        |res| cosmic::Action::App(Message::SeekFinished(res)),
                    );
                }
            }
            Message::SeekFinished(Err(err)) => {
                eprintln!("aprilrics seek error: {err}");
            }
            Message::TogglePopup => {
                return if let Some(p) = self.popup.take() {
                    self.popup_page = PopupPage::NowPlaying;
                    destroy_popup(p)
                } else {
                    let Some(main_window_id) = self.core.main_window_id() else {
                        return Task::none();
                    };
                    let new_id = Id::unique();
                    self.popup.replace(new_id);
                    let mut popup_settings = self.core.applet.get_popup_settings(
                        main_window_id,
                        new_id,
                        None,
                        None,
                        None,
                    );
                    popup_settings.positioner.anchor_rect.width =
                        self.estimated_panel_pill_width();
                    popup_settings.positioner.size_limits = Limits::NONE
                        .max_width(384.0)
                        .min_width(376.0)
                        .min_height(260.0)
                        .max_height(272.0);
                    get_popup(popup_settings)
                };
            }
            Message::PopupClosed(id) => {
                if self.popup.as_ref() == Some(&id) {
                    self.popup = None;
                    self.popup_page = PopupPage::NowPlaying;
                }
            }
        }
        Task::none()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}
