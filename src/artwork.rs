// SPDX-License-Identifier: MIT

use std::path::PathBuf;
use std::time::Duration;

use cosmic::iced::Color;
use cosmic::widget::image::Handle;

const USER_AGENT: &str = concat!(
    "Aprilrics/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/kennethbulaga/aprilrics)"
);
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_ARTWORK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ArtworkResult {
    pub url: String,
    pub handle: Option<Handle>,
    /// Extracted vibrant dominant color from the album cover for ambient Dynamic Island glow.
    pub accent: Option<Color>,
}

/// Fetches album art from a `file://` URI or `http(s)://` URL, caching remote images
/// under `$XDG_CACHE_HOME/aprilrics/art/`, and extracts a balanced dominant accent color.
pub async fn fetch_artwork(url: String) -> ArtworkResult {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return ArtworkResult {
            url,
            handle: None,
            accent: None,
        };
    }

    let bytes = if let Some(path_str) = trimmed.strip_prefix("file://") {
        load_local_bytes(path_str).await
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        load_remote_bytes(trimmed).await
    } else {
        None
    };

    let Some(bytes) = bytes else {
        return ArtworkResult {
            url,
            handle: None,
            accent: None,
        };
    };

    let accent = extract_dominant_color(&bytes);
    let handle = Some(Handle::from_bytes(bytes));

    ArtworkResult {
        url,
        handle,
        accent,
    }
}

async fn load_local_bytes(raw_path: &str) -> Option<Vec<u8>> {
    let decoded = percent_decode(raw_path);
    let bytes = tokio::fs::read(&decoded).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
        return None;
    }
    Some(bytes)
}

async fn load_remote_bytes(url: &str) -> Option<Vec<u8>> {
    let cache_path = artwork_cache_path(url);

    if let Some(path) = &cache_path
        && let Ok(bytes) = tokio::fs::read(path).await
        && !bytes.is_empty()
    {
        return Some(bytes);
    }

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .ok()?;

    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }

    if let Some(len) = response.content_length()
        && usize::try_from(len).is_ok_and(|n| n > MAX_ARTWORK_BYTES)
    {
        return None;
    }

    let bytes = response.bytes().await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
        return None;
    }

    let vec = bytes.to_vec();
    if let Some(path) = cache_path {
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(path, &vec).await;
    }

    Some(vec)
}

/// Downsamples the album cover to 16×16 and computes a saturation-weighted dominant color
/// so neutral black/white backgrounds don't wash out the ambient glow.
fn extract_dominant_color(bytes: &[u8]) -> Option<Color> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let small = decoded.thumbnail_exact(16, 16).to_rgb8();

    let mut r_sum = 0.0f32;
    let mut g_sum = 0.0f32;
    let mut b_sum = 0.0f32;
    let mut weight_sum = 0.0f32;

    for pixel in small.pixels() {
        let r = f32::from(pixel[0]) / 255.0;
        let g = f32::from(pixel[1]) / 255.0;
        let b = f32::from(pixel[2]) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let sat = if max > 0.01 { (max - min) / max } else { 0.0 };
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;

        // Favor vibrant mid-luminance pixels over near-black or near-white borders.
        let luma_weight = if (0.12..=0.88).contains(&luma) {
            1.0
        } else {
            0.25
        };
        let weight = (0.15 + sat * 2.2) * luma_weight;
        r_sum += r * weight;
        g_sum += g * weight;
        b_sum += b * weight;
        weight_sum += weight;
    }

    if weight_sum <= 0.01 {
        return None;
    }

    let mut r = (r_sum / weight_sum).clamp(0.0, 1.0);
    let mut g = (g_sum / weight_sum).clamp(0.0, 1.0);
    let mut b = (b_sum / weight_sum).clamp(0.0, 1.0);

    // Lift dark album covers so their hue glows vibrantly against dark COSMIC panels.
    let max_ch = r.max(g).max(b);
    if max_ch > 0.05 && max_ch < 0.78 {
        let lift = 0.78 / max_ch;
        r = (r * lift).min(1.0);
        g = (g * lift).min(1.0);
        b = (b * lift).min(1.0);
    }

    Some(Color::from_rgb(r, g, b))
}

fn artwork_cache_path(url: &str) -> Option<PathBuf> {
    let hash = fnv1a_64(url.as_bytes());
    dirs::cache_dir().map(|dir| dir.join("aprilrics").join("art").join(format!("{hash:016x}")))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

const fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
    fn decodes_percent_encoded_file_paths() {
        assert_eq!(
            percent_decode("/home/kenzo/My%20Music/cover%231.jpg"),
            "/home/kenzo/My Music/cover#1.jpg"
        );
    }
}
