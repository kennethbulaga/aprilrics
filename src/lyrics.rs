// SPDX-License-Identifier: MIT

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::mpris::TrackMetadata;

const LRCLIB_GET_URL: &str = "https://lrclib.net/api/get";
const LRCLIB_SEARCH_URL: &str = "https://lrclib.net/api/search";
const USER_AGENT: &str = "Aprilrics/0.1.0 (https://github.com/kennethbulaga/aprilrics)";
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

const NOISE_KEYWORDS: &[&str] = &[
    "official",
    "music video",
    "lyric video",
    "lyrics",
    "lyric",
    "audio",
    "visualizer",
    "video",
    "remaster",
    "explicit",
    "clean version",
    "radio edit",
    "album version",
    "hd",
    "4k",
    "hq",
    "mv",
    "m/v",
    "ft.",
    "feat.",
    "featuring",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanQuery {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum LyricsOutcome {
    Found(Vec<LyricLine>),
    NotFound,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct LyricsResult {
    pub cache_key: String,
    pub outcome: LyricsOutcome,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibEntry {
    synced_lyrics: Option<String>,
    duration: Option<f64>,
}

/// Sanitizes raw MPRIS track metadata for LRCLIB queries.
///
/// Strips common YouTube/browser suffixes (`(Official Music Video)`, `[Lyrics]`,
/// `ft. ...`, `| ...`), cleans `" - Topic"` channel suffixes, and splits
/// `Artist - Track` when `artist` is empty.
#[must_use]
pub fn sanitize_metadata(track: &TrackMetadata) -> CleanQuery {
    let raw_title = strip_pipe_suffix(track.title.trim());
    let raw_artist = track.artist.trim();

    let (artist_part, title_part) = if raw_artist.is_empty() {
        split_artist_title(raw_title)
    } else {
        (raw_artist, raw_title)
    };

    let artist = clean_artist(artist_part);
    let title = clean_title(title_part);
    let album = collapse_whitespace(track.album.trim());
    let duration_secs = track
        .duration_ms
        .filter(|&ms| ms > 0)
        .map(|ms| (ms + 500) / 1_000);

    CleanQuery {
        title,
        artist,
        album,
        duration_secs,
    }
}

/// Deterministic, filesystem-safe cache key for `(artist, title)`.
#[must_use]
pub fn cache_key(query: &CleanQuery) -> String {
    let normalized = format!(
        "{}\0{}",
        query.artist.to_ascii_lowercase(),
        query.title.to_ascii_lowercase()
    );
    let hash = fnv1a_64(normalized.as_bytes());
    let slug_source = if query.artist.is_empty() {
        query.title.clone()
    } else {
        format!("{}-{}", query.artist, query.title)
    };
    let slug: String = slug_source
        .chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() {
                Some(c.to_ascii_lowercase())
            } else if c.is_whitespace() || c == '-' || c == '_' {
                Some('-')
            } else {
                None
            }
        })
        .take(40)
        .collect();
    let trimmed_slug = slug.trim_matches('-');
    if trimmed_slug.is_empty() {
        format!("{hash:016x}")
    } else {
        format!("{trimmed_slug}_{hash:016x}")
    }
}

/// Parses an LRC string into a sorted `Vec<LyricLine>`.
///
/// Supports `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss]`, multiple timestamps per line,
/// and the standard `[offset:±ms]` header tag.
#[must_use]
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut header_offset_ms: i64 = 0;

    for raw_line in lrc.lines() {
        let mut rest = raw_line.trim();
        let mut timestamps = Vec::new();

        while let Some(after_open) = rest.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                break;
            };
            let tag = &after_open[..close_idx];
            if let Some(time_ms) = parse_timestamp(tag) {
                timestamps.push(time_ms);
                rest = &after_open[close_idx + 1..];
            } else {
                if let Some(off_str) = tag
                    .strip_prefix("offset:")
                    .or_else(|| tag.strip_prefix("OFFSET:"))
                    && let Ok(parsed) = off_str.trim().parse::<i64>()
                {
                    header_offset_ms = parsed;
                }
                break;
            }
        }

        if timestamps.is_empty() {
            continue;
        }

        let text = rest.trim().to_owned();
        for time_ms in timestamps {
            lines.push(LyricLine {
                time_ms,
                text: text.clone(),
            });
        }
    }

    if header_offset_ms != 0 {
        let mag = header_offset_ms.unsigned_abs();
        for line in &mut lines {
            // Standard LRC spec: positive [offset:+N] shifts lyrics earlier by N ms.
            line.time_ms = if header_offset_ms > 0 {
                line.time_ms.saturating_sub(mag)
            } else {
                line.time_ms.saturating_add(mag)
            };
        }
    }

    lines.sort_by_key(|line| line.time_ms);
    lines
}

/// Finds the active lyric line index for `position_ms` in O(log n) using binary search.
#[must_use]
pub fn active_line_index(lines: &[LyricLine], position_ms: u64) -> Option<usize> {
    let idx = lines.partition_point(|line| line.time_ms <= position_ms);
    idx.checked_sub(1)
}

/// Computes the effective singing span (in ms) for a lyric line.
///
/// Trusts the real LRC interval (`raw_span_ms`) so slow ballads (e.g. OPM / acoustic)
/// never rush ahead of the singer, and only caps unusually long instrumental tails
/// (`> max_tail_ms`).
#[must_use]
pub fn effective_sing_span_ms(raw_span_ms: u64, max_tail_ms: u64) -> u64 {
    let cap = max_tail_ms.max(4_000);
    if raw_span_ms <= cap {
        // Use 92% of the real LRC span so the final phrase finishes cleanly right before the next line.
        (raw_span_ms.saturating_mul(92) / 100).max(600)
    } else {
        cap
    }
}

/// Splits a long lyric line into balanced phrases that fit within `max_chars`.
///
/// Prefers natural punctuation/clause breaks (`,`, `;`, `?`, `!`, `—`) near the
/// balanced midpoint before falling back to word boundaries, avoiding orphan words.
#[must_use]
pub fn split_into_phrases(line: &str, max_chars: usize) -> Vec<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let total_chars = trimmed.chars().count();
    let max_chars = max_chars.max(8);
    if total_chars <= max_chars {
        return vec![trimmed.to_owned()];
    }

    let num_chunks = total_chars.div_ceil(max_chars);
    let balanced_target = total_chars.div_ceil(num_chunks).min(max_chars);
    let clause_min = (balanced_target * 2) / 3;

    let mut phrases = Vec::with_capacity(num_chunks);
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in trimmed.split_whitespace() {
        let word_len = word.chars().count();
        let sep_len = usize::from(!current.is_empty());

        let ends_clause = current
            .chars()
            .last()
            .is_some_and(|c| matches!(c, ',' | ';' | '!' | '?' | '—' | '–'));

        if !current.is_empty()
            && (current_len + sep_len + word_len > max_chars
                || (ends_clause && current_len >= clause_min && phrases.len() + 1 < num_chunks)
                || (current_len >= balanced_target && phrases.len() + 1 < num_chunks))
        {
            phrases.push(std::mem::take(&mut current));
            current_len = 0;
        }

        if !current.is_empty() {
            current.push(' ');
            current_len += 1;
        }
        current.push_str(word);
        current_len += word_len;
    }

    if !current.is_empty() {
        phrases.push(current);
    }

    phrases
}

/// Selects the active phrase index and text for `progress` (`0.0..=1.0`),
/// weighting each phrase's duration proportionally to its character count.
#[must_use]
pub fn select_phrase(phrases: &[String], progress: f32) -> Option<(usize, &str)> {
    if phrases.is_empty() {
        return None;
    }
    if phrases.len() == 1 {
        return Some((0, phrases[0].as_str()));
    }

    let total_weight: usize = phrases.iter().map(|p| p.chars().count().max(1)).sum();
    #[allow(clippy::cast_precision_loss)]
    let target = progress.clamp(0.0, 0.9999) * (total_weight as f32);

    let mut accum = 0.0f32;
    for (idx, phrase) in phrases.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        {
            accum += phrase.chars().count().max(1) as f32;
        }
        if target < accum {
            return Some((idx, phrase.as_str()));
        }
    }

    phrases
        .last()
        .map(|last| (phrases.len() - 1, last.as_str()))
}

/// Fetches synced lyrics from local cache or LRCLIB (`/api/get` with `/api/search` fallback).
pub async fn fetch_lyrics(key: String, query: CleanQuery) -> LyricsResult {
    if query.title.is_empty() {
        return LyricsResult {
            cache_key: key,
            outcome: LyricsOutcome::NotFound,
        };
    }

    if let Some(cached_lrc) = read_cached_lrc(&key).await {
        let parsed = parse_lrc(&cached_lrc);
        if !parsed.is_empty() {
            return LyricsResult {
                cache_key: key,
                outcome: LyricsOutcome::Found(parsed),
            };
        }
    }

    let client = match reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            return LyricsResult {
                cache_key: key,
                outcome: LyricsOutcome::Error(format!("HTTP client init failed: {err}")),
            };
        }
    };

    match fetch_from_lrclib(&client, &query).await {
        Ok(Some(raw_lrc)) => {
            let parsed = parse_lrc(&raw_lrc);
            if parsed.is_empty() {
                LyricsResult {
                    cache_key: key,
                    outcome: LyricsOutcome::NotFound,
                }
            } else {
                write_cached_lrc(&key, &raw_lrc).await;
                LyricsResult {
                    cache_key: key,
                    outcome: LyricsOutcome::Found(parsed),
                }
            }
        }
        Ok(None) => LyricsResult {
            cache_key: key,
            outcome: LyricsOutcome::NotFound,
        },
        Err(err) => LyricsResult {
            cache_key: key,
            outcome: LyricsOutcome::Error(err),
        },
    }
}

async fn fetch_from_lrclib(
    client: &reqwest::Client,
    query: &CleanQuery,
) -> Result<Option<String>, String> {
    if !query.artist.is_empty()
        && let Some(lrc) = query_lrclib_get(client, query).await?
    {
        return Ok(Some(lrc));
    }

    query_lrclib_search(client, query).await
}

async fn query_lrclib_get(
    client: &reqwest::Client,
    query: &CleanQuery,
) -> Result<Option<String>, String> {
    let mut params: Vec<(&str, String)> = vec![
        ("track_name", query.title.clone()),
        ("artist_name", query.artist.clone()),
    ];
    if !query.album.is_empty() {
        params.push(("album_name", query.album.clone()));
    }
    if let Some(duration) = query.duration_secs {
        params.push(("duration", duration.to_string()));
    }

    let response = client
        .get(LRCLIB_GET_URL)
        .query(&params)
        .send()
        .await
        .map_err(|err| format!("LRCLIB /api/get request failed: {err}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("LRCLIB /api/get returned HTTP {}", response.status()));
    }

    let entry: LrclibEntry = response
        .json()
        .await
        .map_err(|err| format!("LRCLIB /api/get JSON parse failed: {err}"))?;

    Ok(entry.synced_lyrics.filter(|s| !s.trim().is_empty()))
}

async fn query_lrclib_search(
    client: &reqwest::Client,
    query: &CleanQuery,
) -> Result<Option<String>, String> {
    let params: Vec<(&str, String)> = if query.artist.is_empty() {
        vec![("q", query.title.clone())]
    } else {
        vec![
            ("track_name", query.title.clone()),
            ("artist_name", query.artist.clone()),
        ]
    };

    let response = client
        .get(LRCLIB_SEARCH_URL)
        .query(&params)
        .send()
        .await
        .map_err(|err| format!("LRCLIB /api/search request failed: {err}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "LRCLIB /api/search returned HTTP {}",
            response.status()
        ));
    }

    let entries: Vec<LrclibEntry> = response
        .json()
        .await
        .map_err(|err| format!("LRCLIB /api/search JSON parse failed: {err}"))?;

    Ok(pick_best_search_match(entries, query.duration_secs))
}

fn pick_best_search_match(
    entries: Vec<LrclibEntry>,
    target_duration_secs: Option<u64>,
) -> Option<String> {
    let synced: Vec<LrclibEntry> = entries
        .into_iter()
        .filter(|entry| {
            entry
                .synced_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        })
        .collect();

    if synced.is_empty() {
        return None;
    }

    if let Some(target) = target_duration_secs {
        #[allow(clippy::cast_precision_loss)]
        let target_f = target as f64;
        if let Some(best) = synced.iter().min_by(|a, b| {
            let da = a.duration.map_or(f64::MAX, |d| (d - target_f).abs());
            let db = b.duration.map_or(f64::MAX, |d| (d - target_f).abs());
            da.total_cmp(&db)
        }) {
            return best.synced_lyrics.clone();
        }
    }

    synced.into_iter().next().and_then(|e| e.synced_lyrics)
}

fn cache_file_path(key: &str) -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("aprilrics").join(format!("{key}.lrc")))
}

async fn read_cached_lrc(key: &str) -> Option<String> {
    let path = cache_file_path(key)?;
    tokio::fs::read_to_string(path).await.ok()
}

async fn write_cached_lrc(key: &str, content: &str) {
    let Some(path) = cache_file_path(key) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let _ = tokio::fs::write(path, content).await;
}

fn strip_pipe_suffix(input: &str) -> &str {
    input.split('|').next().map_or(input, str::trim)
}

fn split_artist_title(input: &str) -> (&str, &str) {
    for sep in [" - ", " — ", " – "] {
        if let Some((left, right)) = input.split_once(sep) {
            let left = left.trim();
            let right = right.trim();
            if !left.is_empty() && !right.is_empty() {
                return (left, right);
            }
        }
    }
    ("", input)
}

fn clean_artist(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_suffix(" - Topic")
        .or_else(|| raw.trim().strip_suffix(" - topic"))
        .unwrap_or(raw.trim());
    collapse_whitespace(stripped)
}

fn clean_title(raw: &str) -> String {
    let without_brackets = strip_noise_brackets(raw);
    let without_feat = strip_trailing_feat(&without_brackets);
    collapse_whitespace(without_feat.trim_end_matches(['-', '–', '—', ' ']))
}

fn strip_noise_brackets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let open = chars[i];
        let close = match open {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };

        if let Some(expected_close) = close
            && let Some(end_offset) = chars[i + 1..].iter().position(|&c| c == expected_close)
        {
            let inner: String = chars[i + 1..=i + end_offset].iter().collect();
            if is_noise_segment(&inner) {
                i += end_offset + 2;
                continue;
            }
        }

        out.push(open);
        i += 1;
    }

    out
}

fn is_noise_segment(segment: &str) -> bool {
    let lower = segment.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    NOISE_KEYWORDS.iter().any(|kw| {
        if kw.len() <= 3 && !kw.contains('.') && !kw.contains('/') {
            // Short tags like "hd", "4k", "hq", "mv" must match as whole words.
            lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == *kw)
        } else {
            lower.contains(kw)
        }
    })
}

fn strip_trailing_feat(input: &str) -> &str {
    let lower = input.to_ascii_lowercase();
    for marker in [" feat. ", " ft. ", " featuring ", " feat ", " ft "] {
        if let Some(idx) = lower.find(marker) {
            return input[..idx].trim_end();
        }
    }
    input
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_timestamp(tag: &str) -> Option<u64> {
    let (mins_str, secs_part) = tag.trim().split_once(':')?;
    let mins: u64 = mins_str.parse().ok()?;

    let (secs_str, frac_ms) = if let Some((s, frac)) = secs_part.split_once('.') {
        let frac_digits: String = frac.chars().take(3).collect();
        if frac_digits.is_empty() || !frac_digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let raw_frac: u64 = frac_digits.parse().ok()?;
        let scaled = match frac_digits.len() {
            1 => raw_frac * 100,
            2 => raw_frac * 10,
            _ => raw_frac,
        };
        (s, scaled)
    } else {
        (secs_part, 0)
    };

    let secs: u64 = secs_str.parse().ok()?;
    Some(
        mins.saturating_mul(60_000)
            .saturating_add(secs.saturating_mul(1_000))
            .saturating_add(frac_ms),
    )
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_millisecond_lrc_timestamps() {
        let lrc = "\
[ar:M83]
[ti:Midnight City]
[00:12.50] Waiting in a car
[00:15.125] Waiting for a ride in the dark
[00:10] Intro line
";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            LyricLine {
                time_ms: 10_000,
                text: "Intro line".to_owned()
            }
        );
        assert_eq!(
            lines[1],
            LyricLine {
                time_ms: 12_500,
                text: "Waiting in a car".to_owned()
            }
        );
        assert_eq!(
            lines[2],
            LyricLine {
                time_ms: 15_125,
                text: "Waiting for a ride in the dark".to_owned()
            }
        );
    }

    #[test]
    fn parses_multi_timestamp_lines() {
        let lrc = "[00:30.00][01:15.50] Chorus line";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].time_ms, 30_000);
        assert_eq!(lines[1].time_ms, 75_500);
        assert_eq!(lines[0].text, "Chorus line");
        assert_eq!(lines[1].text, "Chorus line");
    }

    #[test]
    fn binary_search_finds_active_line() {
        let lines = parse_lrc(
            "\
[00:05.00] First
[00:10.00] Second
[00:20.00] Third
",
        );

        assert_eq!(active_line_index(&lines, 0), None);
        assert_eq!(active_line_index(&lines, 4_999), None);
        assert_eq!(active_line_index(&lines, 5_000), Some(0));
        assert_eq!(active_line_index(&lines, 9_999), Some(0));
        assert_eq!(active_line_index(&lines, 10_000), Some(1));
        assert_eq!(active_line_index(&lines, 99_000), Some(2));
    }

    #[test]
    fn sanitizes_youtube_title_noise_and_splits_missing_artist() {
        let track = TrackMetadata {
            title: "Rockstar - Parting Time (Official Music Video) [HD] ft. Guest | Live"
                .to_owned(),
            artist: String::new(),
            duration_ms: Some(245_600),
            ..Default::default()
        };

        let query = sanitize_metadata(&track);
        assert_eq!(query.artist, "Rockstar");
        assert_eq!(query.title, "Parting Time");
        assert_eq!(query.duration_secs, Some(246));
    }

    #[test]
    fn cleans_topic_suffix_and_preserves_meaningful_parens() {
        let track = TrackMetadata {
            title: "Hello (Adele Cover) [Official Audio]".to_owned(),
            artist: "Someone - Topic".to_owned(),
            ..Default::default()
        };

        let query = sanitize_metadata(&track);
        assert_eq!(query.artist, "Someone");
        assert_eq!(query.title, "Hello (Adele Cover)");
    }

    #[test]
    fn cache_key_is_deterministic_and_case_insensitive() {
        let q1 = CleanQuery {
            title: "Parting Time".to_owned(),
            artist: "Rockstar".to_owned(),
            album: String::new(),
            duration_secs: None,
        };
        let q2 = CleanQuery {
            title: "parting time".to_owned(),
            artist: "ROCKSTAR".to_owned(),
            album: String::new(),
            duration_secs: None,
        };
        assert_eq!(cache_key(&q1), cache_key(&q2));
    }

    #[test]
    fn splits_long_lyric_into_balanced_word_boundary_phrases() {
        let line = "And how you held me in your arms in the pouring rain";
        let phrases = split_into_phrases(line, 28);
        assert_eq!(phrases.len(), 2);
        assert!(phrases.iter().all(|p| p.chars().count() <= 28));
        assert_eq!(phrases.join(" "), line);

        let first = select_phrase(&phrases, 0.10);
        let second = select_phrase(&phrases, 0.75);
        assert_eq!(first.map(|(i, _)| i), Some(0));
        assert_eq!(second.map(|(i, _)| i), Some(1));
    }

    #[test]
    fn prefers_clause_break_and_caps_instrumental_tail_span() {
        let line = "Go on, do what you want, I will be fine tonight";
        let phrases = split_into_phrases(line, 28);
        assert_eq!(phrases.len(), 2);
        assert!(phrases[0].ends_with(','));

        // Slow 7s ballad line trusts the real LRC duration (never rushes at 85ms/char).
        assert_eq!(effective_sing_span_ms(7_000, 9_500), 6_440);
        // Only huge instrumental tails (> max_tail_ms) are capped.
        assert_eq!(effective_sing_span_ms(18_000, 9_500), 9_500);
    }
}
