<p align="center">
  <img src="resources/icons/hicolor/128x128/apps/dev.kennethbulaga.Aprilrics.png" alt="Aprilrics logo" width="96" height="96" />
</p>

<h1 align="center">Aprilrics</h1>

<p align="center">
  A lightweight, native <strong>COSMIC™ desktop panel applet</strong> written in Rust (<code>libcosmic</code>) inspired by Dynamic Island.<br/>
  Displays real-time synced lyrics, album artwork, and an audio-reactive waveform directly in your COSMIC panel for any MPRIS-compatible media player.
</p>

## Screenshots

| Expanded Dynamic Island Popup | Full-Pill Melody Visualizer |
| :---: | :---: |
| ![Aprilrics Dynamic Island Popup](resources/screenshots/dynamic-island-popup.png) | ![Aprilrics Melody Visualizer](resources/screenshots/melody-panel.png) |

## Features

- **Dynamic Island Panel Pill:** Displays `[Album Art] [1-line synced lyric] [Live 60 FPS waveform]` at a fixed width so neighboring panel applets never shift. Long lyric lines split cleanly at clause/word boundaries into timed phrases, and during intros or melody breaks the waveform smoothly morphs across the full pill width.
- **4 Selectable GPU Vector Waveforms:** Choose between **Dotted** (mirrored LED matrix), **Wave** (dual-layer harmonic sine), **Ribbon** (fluid filled silhouette), and **Bars** (rounded equalizer with peak caps) — powered by a low-latency overlapping 1024-sample Hann DFT with 50–100 Hz kick-drum onset detection and soft solo-piano sensitivity.
- **Dynamic Island Expanded Popup:** Fixed-size rounded card centered directly under the applet with album art, track/artist header, multi-player switcher (when 2+ players are open), 3-line karaoke-highlighted synced lyrics (click previous/next lines to seek), drag-and-release seek slider, and `Previous / Play-Pause / Next` controls.
- **Adaptive Music Vibe & Album Ambient Glow:** Automatically adapts lyric fade timing and morph speed to live energy (**Calm / Groove / Hype**) and softly tints the popup and waveform from the active album cover (toggleable in Settings).
- **Zero Idle CPU:** Event-driven `zbus` MPRIS listener (`PropertiesChanged`, `Seeked`, `NameOwnerChanged`) with anti-looping `Instant` timestamp interpolation. The lyric ticker and `parec` audio monitor run **only** while media is actively playing.
- **LRCLIB + Local Cache:** Sanitizes YouTube/browser titles automatically, queries [LRCLIB](https://lrclib.net) (`/api/get` with `/api/search` fallback), and caches `.lrc` files and album art under `$XDG_CACHE_HOME/aprilrics/`.
- **Native COSMIC Theme & Config:** Built with `libcosmic` and `cosmic-theme` semantic tokens; persists panel width, lyric timing offset, waveform style, album glow, and idle visibility via `cosmic-config`.

## Build Dependencies (Pop!_OS / Ubuntu)

```bash
sudo apt update && sudo apt install -y \
  cargo rust-clippy cmake just libexpat1-dev libfontconfig-dev \
  libfreetype-dev libxkbcommon-dev pkgconf libssl-dev
```

## Build & Install

```bash
just build-release
sudo just install
```

Then open **COSMIC Settings → Desktop → Panel → Configure panel applets** and add **Aprilrics** to your panel.

To reload after an update:

```bash
sudo just install && pkill aprilrics
```

To uninstall:

```bash
sudo just uninstall
```

## Development Checks

```bash
just check
cargo test
```

## License

MIT — see [LICENSE](LICENSE).
