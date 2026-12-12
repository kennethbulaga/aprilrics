<p align="center">
  <img src="resources/icons/hicolor/128x128/apps/dev.kennethbulaga.Aprilrics.png" alt="Aprilrics logo" width="96" height="96" />
</p>

<h1 align="center">Aprilrics</h1>

<p align="center">
  A COSMIC desktop panel applet written in Rust (<code>libcosmic</code>) that puts live synced lyrics, album art, and an audio-reactive waveform in your top bar for any MPRIS media player.
</p>

## Screenshots

| Popup | Panel and melody view | Settings |
| :---: | :---: | :---: |
| ![Aprilrics Dynamic Island Popup](resources/screenshots/dynamic-island-popup.png) | ![Aprilrics Melody Visualizer](resources/screenshots/melody-panel.png) | ![Aprilrics Settings](resources/screenshots/settings-popup.png) |

## What it does

- Shows album art, one line of synced lyrics, and a 60 FPS waveform inside a fixed-width panel pill so neighboring applets do not shift around. Long lines split cleanly using balanced dynamic-programming breaks (with CJK wide-char support and syllable/pause timing), and during intros or instrumental breaks the waveform expands across the pill.
- Pulls a dominant color from the current album cover for a unified glass card, album-tinted play button and slim seek bar, and a subtle beat-reactive glow on the pill, cover border, and popup. You can turn this off in settings.
- Includes four vector waveform styles (Dotted, Wave, Ribbon, and Bars) driven by an overlapping 1024-sample Hann DFT with half-wave rectified 50 to 100 Hz spectral-flux kick detection, sub-bass vocal rejection, and a 144 ms refractory lockout so vocal intros stay calm while drops punch cleanly.
- Clicking the pill opens a fixed-size popup centered under the applet with track info (click the album art or title to jump straight to the player's workspace and focus its window via COSMIC's toplevel protocol), a player switcher when more than one MPRIS player is running, three lines of karaoke-highlighted lyrics (click the previous or next line to jump there), a drag-and-release seek bar, and Previous / Play-Pause / Next buttons.
- Listens to MPRIS over D-Bus (`zbus`) for `PropertiesChanged`, `Seeked`, and `NameOwnerChanged`, calibrates playback position once after a track starts, respects LRC `[offset]` headers, and strips Enhanced LRC inline word tags. The lyric ticker and `parec` audio capture only run while audio is playing.
- Cleans common YouTube and browser noise from track titles before querying [LRCLIB](https://lrclib.net) (`/api/get` when artist, album, and duration are known, with `/api/search` as fallback), then caches `.lrc` files and album art in `$XDG_CACHE_HOME/aprilrics/`.
- Uses `cosmic-theme` tokens and saves panel width, lyric timing offset, waveform style, album glow, and idle visibility through `cosmic-config`.

## Build dependencies (Pop!_OS / Ubuntu)

```bash
sudo apt update && sudo apt install -y \
  cargo rust-clippy cmake just libexpat1-dev libfontconfig-dev \
  libfreetype-dev libxkbcommon-dev pkgconf libssl-dev
```

## Build and install

```bash
just build-release
sudo just install
```

Open COSMIC Settings, go to Desktop > Panel > Configure panel applets, and add Aprilrics.

To reload after rebuilding:

```bash
sudo just install && pkill aprilrics
```

To uninstall:

```bash
sudo just uninstall
```

## Checks

```bash
just check
cargo test
```

## License

MIT. See [LICENSE](LICENSE).
