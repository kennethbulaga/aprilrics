// SPDX-License-Identifier: MIT

use cosmic::cosmic_config::{self, cosmic_config_derive::CosmicConfigEntry, CosmicConfigEntry};

#[derive(Debug, Clone, CosmicConfigEntry, Eq, PartialEq)]
#[version = 1]
pub struct Config {
    pub max_panel_width: u32,
    pub show_when_idle: bool,
    pub lyric_offset_ms: i64,
    pub ignored_players: Vec<String>,
    pub waveform_style: String,
    pub album_glow: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_panel_width: 220,
            show_when_idle: true,
            lyric_offset_ms: 0,
            ignored_players: Vec::new(),
            waveform_style: "dotted".to_owned(),
            album_glow: true,
        }
    }
}
