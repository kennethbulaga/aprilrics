# Agent Rules — Aprilrics

- **Environment:** Pop!_OS Linux (COSMIC / Wayland) with Bash.
- **Source of Truth:** Follow `BLUEPRINT.md` phase by phase. Do not skip ahead or add unrequested features.
- **Libcosmic APIs:** `libcosmic` evolves rapidly on `iced 0.14`. Before guessing widget signatures, traits, or `Application` methods, inspect `../_refs/cosmic-ext-applet-now-playing` or the local Cargo registry source.
- **Styling:** Always use `libcosmic` widgets and `cosmic-theme` semantic tokens. Never hardcode hex colors.
- **Performance:** Never poll D-Bus `Position` on a timer. Only run the 100ms lyric-sync subscription while `PlaybackStatus == Playing`.
- **Error Handling:** No `.unwrap()` or `.expect()` in runtime code paths (D-Bus, network, file I/O, LRC parsing). Handle errors gracefully and degrade to showing `Title — Artist`.
- **Verification Gate:** Before marking any phase complete, run `cargo test` and `just check` (clippy) and fix all warnings/errors.

## Gotchas
- Set `X-HostWaylandDisplay=true` in `resources/app.desktop` and reuse `X_PRIVILEGED_WAYLAND_SOCKET` in a `OnceLock`; never drop the inherited fd between calls (see `.agent/lessons.md`).
- Wrap ellipsized header `text` in `container(...).clip(true)` instead of single-line `rich_text` in `Row`; custom sliders use `cosmic::theme::iced::Slider`.
- Keep `melody_env` decoupled from `AudioFrame.beat`; gate kicks with spectral flux, `kick_mag >= mid_energy * 0.55`, and a 144 ms `MinIOI` lockout (see `.agent/lessons.md`).
