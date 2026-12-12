// SPDX-License-Identifier: MIT

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::mpris::TrackMetadata;

const LRCLIB_GET_URL: &str = "https://lrclib.net/api/get";
const LRCLIB_SEARCH_URL: &str = "https://lrclib.net/api/search";
const USER_AGENT: &str = concat!(
    "Aprilrics/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/kennethbulaga/aprilrics)"
);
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

        let text = strip_inline_lrc_tags(rest.trim());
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

/// Visual column width of a single Unicode character (East Asian Wide / Emoji = 2,
/// combining/zero-width = 0, Latin/standard = 1).
#[must_use]
pub fn char_display_width(c: char) -> usize {
    match c {
        '\u{0300}'..='\u{036F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}' => 0,
        '\u{1100}'..='\u{115F}'
        | '\u{2E80}'..='\u{A4CF}'
        | '\u{AC00}'..='\u{D7A3}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FE10}'..='\u{FE6F}'
        | '\u{FF00}'..='\u{FF60}'
        | '\u{FFE0}'..='\u{FFE6}'
        | '\u{1F300}'..='\u{1FAFF}'
        | '\u{20000}'..='\u{3FFFD}' => 2,
        _ => 1,
    }
}

/// Visual column width of a string, accounting for wide CJK/Kana/Hangul/Emoji glyphs.
#[must_use]
pub fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Estimates the vocal duration weight of a lyric phrase using syllable counts
/// (vowel clusters + CJK/Kana/Hangul glyphs) plus punctuation breath pauses.
#[must_use]
pub fn phrase_vocal_weight(phrase: &str) -> f32 {
    let mut weight = 0.0f32;
    for word in phrase.split_whitespace() {
        let mut word_syllables = 0u32;
        let mut prev_vowel = false;
        let mut latin_letters = 0u32;
        let mut ends_with_e = false;

        for c in word.chars() {
            if matches!(
                c,
                '\u{2E80}'..='\u{A4CF}' | '\u{AC00}'..='\u{D7A3}' | '\u{F900}'..='\u{FAFF}'
            ) {
                weight += 1.15;
                prev_vowel = false;
            } else if c.is_ascii_alphabetic() {
                latin_letters += 1;
                let lower = c.to_ascii_lowercase();
                let is_vowel = matches!(lower, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
                if is_vowel && !prev_vowel {
                    word_syllables += 1;
                }
                prev_vowel = is_vowel;
                ends_with_e = lower == 'e';
            } else {
                prev_vowel = false;
                if matches!(c, ',' | ';' | '—' | '–' | '、' | '，') {
                    weight += 0.85;
                } else if matches!(c, '.' | '!' | '?' | '。' | '！' | '？') {
                    weight += 1.25;
                }
            }
        }

        if latin_letters > 0 {
            if ends_with_e && word_syllables > 1 {
                word_syllables -= 1;
            }
            #[allow(clippy::cast_precision_loss)]
            {
                weight += word_syllables.max(1) as f32;
            }
        }
    }

    weight.max(1.0)
}

/// Estimates natural singing duration (ms) for a lyric line based on its vocal weight.
/// Used to detect unannotated instrumental breaks (e.g., guitar solos with no blank LRC line).
#[must_use]
pub fn estimated_sing_duration_ms(line: &str) -> u64 {
    let weight = phrase_vocal_weight(line);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ms = (weight * 380.0).clamp(2_200.0, 8_500.0) as u64;
    ms
}

/// Splits a long lyric line into balanced phrases that fit within `max_cols` display columns
/// using Knuth-Plass-style dynamic programming.
///
/// Minimizes length raggedness while rewarding punctuation/conjunction boundaries and
/// penalizing dangling articles/pronouns/prepositions (Netflix/BBC subtitle rules),
/// and gracefully handles space-free CJK/Kana/Hangul lines.
#[must_use]
pub fn split_into_phrases(line: &str, max_cols: usize) -> Vec<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let max_cols = max_cols.max(8);
    let total_width = display_width(trimmed);
    if total_width <= max_cols {
        return vec![trimmed.to_owned()];
    }

    // Tokenize into words, breaking oversized space-free tokens (e.g. CJK) into char tokens.
    let mut tokens: Vec<(String, usize, bool)> = Vec::new();
    for (word_idx, word) in trimmed.split_whitespace().enumerate() {
        let w = display_width(word);
        if w <= max_cols {
            tokens.push((word.to_owned(), w, word_idx > 0));
        } else {
            for (char_idx, ch) in word.chars().enumerate() {
                let mut s = String::new();
                s.push(ch);
                tokens.push((s, char_display_width(ch).max(1), word_idx > 0 && char_idx == 0));
            }
        }
    }

    let n = tokens.len();
    if n <= 1 {
        return vec![trimmed.to_owned()];
    }

    let num_chunks = total_width.div_ceil(max_cols);
    #[allow(clippy::cast_precision_loss)]
    let target = (total_width as f32) / (num_chunks as f32);
    let min_orphan_cols = (max_cols / 3).max(6);

    let mut dp = vec![f32::INFINITY; n + 1];
    let mut prev = vec![0usize; n + 1];
    dp[0] = 0.0;

    for i in 1..=n {
        let mut chunk_w = 0usize;
        for j in (0..i).rev() {
            let sep = usize::from(j < i - 1 && tokens[j + 1].2);
            chunk_w += tokens[j].1 + sep;

            if chunk_w > max_cols && j < i - 1 {
                break;
            }
            if !dp[j].is_finite() {
                continue;
            }

            #[allow(clippy::cast_precision_loss)]
            let diff = (chunk_w as f32) - target;
            let mut cost = dp[j] + diff * diff + 18.0;

            if i < n {
                cost += boundary_linguistic_cost(&tokens[i - 1].0, &tokens[i].0);
            } else if chunk_w < min_orphan_cols {
                cost += 24.0;
            }

            if cost < dp[i] {
                dp[i] = cost;
                prev[i] = j;
            }
        }
    }

    let mut ranges = Vec::with_capacity(num_chunks);
    let mut end = n;
    while end > 0 {
        let start = prev[end];
        ranges.push((start, end));
        end = start;
    }
    ranges.reverse();

    ranges
        .into_iter()
        .map(|(start, end)| {
            let mut phrase = String::new();
            for (offset, (tok, _, needs_space)) in tokens[start..end].iter().enumerate() {
                if offset > 0 && *needs_space {
                    phrase.push(' ');
                }
                phrase.push_str(tok);
            }
            phrase
        })
        .collect()
}

/// Linguistic break cost between `left_word` (end of phrase) and `right_word` (start of next).
fn boundary_linguistic_cost(left_word: &str, right_word: &str) -> f32 {
    let mut cost = 0.0f32;

    if left_word.chars().last().is_some_and(|c| {
        matches!(
            c,
            ',' | ';' | '!' | '?' | '—' | '–' | '.' | ':' | '、' | '。' | '，' | '！' | '？'
        )
    }) {
        cost -= 32.0;
    }

    let right_clean = right_word
        .trim_start_matches(['"', '\'', '(', '[', '“', '‘'])
        .to_ascii_lowercase();
    if matches!(
        right_clean.as_str(),
        "and"
            | "but"
            | "or"
            | "so"
            | "yet"
            | "because"
            | "'cause"
            | "cause"
            | "when"
            | "while"
            | "where"
            | "if"
            | "though"
            | "until"
            | "before"
            | "after"
            | "with"
            | "without"
            | "from"
            | "into"
    ) {
        cost -= 14.0;
    }

    let left_clean = left_word
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .to_ascii_lowercase();
    if matches!(
        left_clean.as_str(),
        "the"
            | "a"
            | "an"
            | "my"
            | "your"
            | "his"
            | "her"
            | "our"
            | "their"
            | "this"
            | "that"
            | "these"
            | "those"
            | "i"
            | "i'm"
            | "we"
            | "you"
            | "he"
            | "she"
            | "they"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "for"
            | "by"
            | "don't"
            | "can't"
            | "won't"
            | "didn't"
            | "is"
            | "are"
            | "was"
            | "were"
            | "have"
            | "has"
            | "had"
    ) {
        cost += 28.0;
    }

    cost
}

/// Selects the active phrase index and text for `progress` (`0.0..=1.0`),
/// weighting each phrase's duration proportionally to its estimated syllable + pause weight.
#[must_use]
pub fn select_phrase(phrases: &[String], progress: f32) -> Option<(usize, &str)> {
    if phrases.is_empty() {
        return None;
    }
    if phrases.len() == 1 {
        return Some((0, phrases[0].as_str()));
    }

    let total_weight: f32 = phrases.iter().map(|p| phrase_vocal_weight(p)).sum();
    let target = progress.clamp(0.0, 0.9999) * total_weight;

    let mut accum = 0.0f32;
    for (idx, phrase) in phrases.iter().enumerate() {
        accum += phrase_vocal_weight(phrase);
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

fn can_use_lrclib_get(query: &CleanQuery) -> bool {
    !query.artist.is_empty()
        && !query.album.is_empty()
        && query.duration_secs.is_some_and(|d| d > 0)
}

async fn fetch_from_lrclib(
    client: &reqwest::Client,
    query: &CleanQuery,
) -> Result<Option<String>, String> {
    if can_use_lrclib_get(query)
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

    if matches!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::BAD_REQUEST
    ) {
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

    if matches!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::BAD_REQUEST
    ) {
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

/// Strips Enhanced LRC inline word-level timestamps (`<mm:ss.xx>` / `<mm:ss.xxx>`)
/// while preserving normal `<...>` text that isn't a timestamp.
fn strip_inline_lrc_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open_idx) = rest.find('<') {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 1..];
        if let Some(close_idx) = after_open.find('>')
            && parse_timestamp(&after_open[..close_idx]).is_some()
        {
            rest = &after_open[close_idx + 1..];
            continue;
        }
        out.push('<');
        rest = after_open;
    }
    out.push_str(rest);
    collapse_whitespace(&out)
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

    #[test]
    fn dp_avoids_dangling_articles_and_splits_cjk_by_display_width() {
        // Should break before "in" rather than stranding "the" at the end of phrase 1.
        let line = "She was standing right there in the pouring rain";
        let phrases = split_into_phrases(line, 30);
        assert_eq!(phrases.len(), 2);
        assert!(
            !phrases[0].ends_with(" the") && !phrases[0].ends_with(" in"),
            "expected DP to avoid dangling article/preposition, got {:?}",
            phrases
        );

        // Space-free Japanese lyric (12 wide chars = 24 cols) split for 16-col panel.
        let jp = "夜に駆ける僕らの物語だよ";
        let jp_phrases = split_into_phrases(jp, 16);
        assert_eq!(jp_phrases.len(), 2);
        assert!(jp_phrases.iter().all(|p| display_width(p) <= 16));
        assert_eq!(jp_phrases.concat(), jp);
    }

    #[test]
    fn strips_enhanced_lrc_word_timestamps() {
        let lrc = "[00:12.00] <00:12.00>Waiting <00:12.40>in <00:12.60>a <00:12.80>car";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Waiting in a car");
    }

    #[test]
    fn syllable_and_pause_weighting_favors_spoken_cadence() {
        let short_fast = "strengths"; // 9 chars, 1 syllable
        let pause_heavy = "oh, yeah, oh"; // 12 chars, 3 syllables + 2 pauses
        assert!(
            phrase_vocal_weight(pause_heavy) > phrase_vocal_weight(short_fast) * 2.5,
            "expected pause-heavy phrase ({}) to weigh much more than 1-syllable word ({})",
            phrase_vocal_weight(pause_heavy),
            phrase_vocal_weight(short_fast)
        );
    }

    #[test]
    fn lrclib_get_requires_artist_album_and_positive_duration() {
        let complete = CleanQuery {
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            album: "Hurry Up, We're Dreaming".to_owned(),
            duration_secs: Some(243),
        };
        assert!(can_use_lrclib_get(&complete));

        assert!(!can_use_lrclib_get(&CleanQuery {
            album: String::new(),
            ..complete.clone()
        }));
        assert!(!can_use_lrclib_get(&CleanQuery {
            duration_secs: None,
            ..complete.clone()
        }));
        assert!(!can_use_lrclib_get(&CleanQuery {
            duration_secs: Some(0),
            ..complete
        }));
    }
}
