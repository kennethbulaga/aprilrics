// SPDX-License-Identifier: MIT

use std::f32::consts::{PI, TAU};

use cosmic::iced::widget::canvas::{self, Frame, Geometry, LineCap, LineJoin, Path, Stroke};
use cosmic::iced::{Color, Point, Rectangle, Size, mouse};

use crate::audio::{AudioFrame, BAR_COUNT};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WaveformStyle {
    #[default]
    Dotted,
    Wave,
    Ribbon,
    Bars,
}

impl WaveformStyle {
    pub const ALL: [Self; 4] = [Self::Dotted, Self::Wave, Self::Ribbon, Self::Bars];

    #[must_use]
    pub fn from_id(id: &str) -> Self {
        match id.trim().to_ascii_lowercase().as_str() {
            "wave" => Self::Wave,
            "ribbon" => Self::Ribbon,
            "bars" => Self::Bars,
            _ => Self::Dotted,
        }
    }

    #[must_use]
    pub const fn as_id(self) -> &'static str {
        match self {
            Self::Dotted => "dotted",
            Self::Wave => "wave",
            Self::Ribbon => "ribbon",
            Self::Bars => "bars",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dotted => "Dotted",
            Self::Wave => "Wave",
            Self::Ribbon => "Ribbon",
            Self::Bars => "Bars",
        }
    }

    #[must_use]
    pub fn step(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|&s| s == self).unwrap_or(0);
        let len = Self::ALL.len();
        #[allow(clippy::cast_possible_wrap)]
        let next = (idx as isize + delta).rem_euclid(len as isize);
        #[allow(clippy::cast_sign_loss)]
        Self::ALL[next as usize]
    }
}

/// GPU-accelerated vector waveform canvas rendered inside the COSMIC panel pill.
#[derive(Debug, Clone, Copy)]
pub struct WaveformCanvas {
    pub frame: AudioFrame,
    pub style: WaveformStyle,
    pub is_playing: bool,
    /// Optional dominant album color to blend softly with the COSMIC theme accent.
    pub album_tint: Option<Color>,
}

impl<Message> canvas::Program<Message, cosmic::Theme, cosmic::Renderer> for WaveformCanvas {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &cosmic::Renderer,
        theme: &cosmic::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry<cosmic::Renderer>> {
        let mut frame = Frame::new(renderer, bounds.size());
        let cosmic_theme = theme.cosmic();
        let on_bg = Color::from(cosmic_theme.on_bg_color());
        let base_accent = Color::from(cosmic_theme.accent_color());
        let accent = self.album_tint.map_or(base_accent, |tint| {
            lerp_color(base_accent, tint, 0.55, 1.0)
        });
        let alpha_scale = if self.is_playing { 1.0 } else { 0.35 };

        match self.style {
            WaveformStyle::Dotted => {
                draw_dotted(&mut frame, bounds.size(), self.frame, on_bg, alpha_scale);
            }
            WaveformStyle::Wave => {
                draw_wave(
                    &mut frame,
                    bounds.size(),
                    self.frame,
                    on_bg,
                    accent,
                    alpha_scale,
                );
            }
            WaveformStyle::Ribbon => {
                draw_ribbon(
                    &mut frame,
                    bounds.size(),
                    self.frame,
                    on_bg,
                    accent,
                    alpha_scale,
                );
            }
            WaveformStyle::Bars => {
                draw_bars(
                    &mut frame,
                    bounds.size(),
                    self.frame,
                    on_bg,
                    accent,
                    alpha_scale,
                );
            }
        }

        vec![frame.into_geometry()]
    }
}

/// Linearly interpolates the 6-band spectrum across `t in 0.0..=1.0`.
fn sample_band(bars: [f32; BAR_COUNT], t: f32) -> f32 {
    #[allow(clippy::cast_precision_loss)]
    let max_idx = (BAR_COUNT - 1) as f32;
    let pos = t.clamp(0.0, 1.0) * max_idx;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let lo = (pos.floor() as usize).min(BAR_COUNT - 1);
    let hi = (lo + 1).min(BAR_COUNT - 1);
    #[allow(clippy::cast_precision_loss)]
    let frac = pos - (lo as f32);
    bars[lo] * (1.0 - frac) + bars[hi] * frac
}

/// Symmetrical center-out band sampling: bass/beat blooms from center (`t = 0.5`)
/// and fans symmetrically outward to both wings (`t = 0.0` and `t = 1.0`).
fn sample_symmetric(bars: [f32; BAR_COUNT], t: f32) -> f32 {
    let dist_from_center = ((t - 0.5).abs() * 2.0).clamp(0.0, 1.0);
    sample_band(bars, dist_from_center)
}

fn safe_alpha(base: Color, alpha: f32) -> Color {
    Color {
        r: base.r.clamp(0.0, 1.0),
        g: base.g.clamp(0.0, 1.0),
        b: base.b.clamp(0.0, 1.0),
        a: alpha.clamp(0.0, 1.0),
    }
}

fn lerp_color(a: Color, b: Color, t: f32, alpha: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    Color {
        r: (a.r + (b.r - a.r) * t).clamp(0.0, 1.0),
        g: (a.g + (b.g - a.g) * t).clamp(0.0, 1.0),
        b: (a.b + (b.b - a.b) * t).clamp(0.0, 1.0),
        a: alpha.clamp(0.0, 1.0),
    }
}

/// Style 1: Smooth liquid-LED dotted spectrum with mirrored vertical reflection.
/// Adapts column count to canvas width (9 cols in compact pill, up to 34 cols in full-pill melody mode).
fn draw_dotted(
    frame: &mut Frame<cosmic::Renderer>,
    size: Size,
    audio: AudioFrame,
    on_bg: Color,
    alpha_scale: f32,
) {
    const ROWS: usize = 7;
    // Row 3 is the bright center baseline; rows 0..2 rise upward, rows 4..6 are mirrored reflection.
    const ROW_THRESHOLDS: [f32; ROWS] = [0.76, 0.50, 0.24, 0.0, 0.28, 0.56, 0.82];
    const ROW_MAX_ALPHA: [f32; ROWS] = [0.62, 0.82, 0.94, 0.98, 0.46, 0.26, 0.12];

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cols = ((size.width / 4.4).round() as usize).clamp(9, 34);
    #[allow(clippy::cast_precision_loss)]
    let step_x = size.width / (cols as f32);
    #[allow(clippy::cast_precision_loss)]
    let step_y = size.height / (ROWS as f32);
    let radius = (step_x.min(step_y) * 0.36).clamp(0.75, 1.35);

    for col in 0..cols {
        #[allow(clippy::cast_precision_loss)]
        let t = (col as f32) / ((cols - 1) as f32);
        let shimmer = 0.86 + 0.14 * (t * TAU * 2.0 + audio.phase).sin();
        let level = (sample_symmetric(audio.bars, t) * shimmer).clamp(0.08, 1.0);
        #[allow(clippy::cast_precision_loss)]
        let cx = (col as f32 + 0.5) * step_x;

        for row in 0..ROWS {
            #[allow(clippy::cast_precision_loss)]
            let cy = (row as f32 + 0.5) * step_y;
            let intensity = ((level - ROW_THRESHOLDS[row]) / 0.24).clamp(0.0, 1.0);
            let alpha = ((0.05 + intensity * ROW_MAX_ALPHA[row]) * alpha_scale).clamp(0.0, 1.0);
            let color = safe_alpha(on_bg, alpha);
            frame.fill(&Path::circle(Point::new(cx, cy), radius), color);
        }
    }
}

/// Style 2: Dual-layer smooth harmonic sine wave driven directly by peak energy & beat.
fn draw_wave(
    frame: &mut Frame<cosmic::Renderer>,
    size: Size,
    audio: AudioFrame,
    on_bg: Color,
    accent: Color,
    alpha_scale: f32,
) {
    const POINTS: usize = 36;
    let mid_y = size.height * 0.5;
    let max_amp = (size.height * 0.46).max(2.0);
    let peak = audio
        .bars
        .iter()
        .copied()
        .fold(0.0f32, f32::max);
    let amp = ((peak * 0.90 + audio.beat * 0.35).clamp(0.14, 1.0)) * max_amp;

    let echo_path = Path::new(|builder| {
        for i in 0..POINTS {
            #[allow(clippy::cast_precision_loss)]
            let t = (i as f32) / ((POINTS - 1) as f32);
            let x = t * size.width;
            let taper = 0.20 + 0.80 * (t * PI).sin();
            let y_off = (t * TAU * 2.0 - audio.phase * 1.3 + 1.1).sin() * amp * 0.78 * taper;
            let pt = Point::new(x, mid_y + y_off);
            if i == 0 {
                builder.move_to(pt);
            } else {
                builder.line_to(pt);
            }
        }
    });

    let primary_path = Path::new(|builder| {
        for i in 0..POINTS {
            #[allow(clippy::cast_precision_loss)]
            let t = (i as f32) / ((POINTS - 1) as f32);
            let x = t * size.width;
            let taper = 0.25 + 0.75 * (t * PI).sin();
            let y_off = (t * TAU * 1.6 + audio.phase).sin() * amp * taper;
            let pt = Point::new(x, mid_y + y_off);
            if i == 0 {
                builder.move_to(pt);
            } else {
                builder.line_to(pt);
            }
        }
    });

    let echo_color = lerp_color(on_bg, accent, 0.55, 0.38 * alpha_scale);
    let primary_color = lerp_color(on_bg, accent, 0.25 + audio.beat * 0.60, 0.96 * alpha_scale);

    frame.stroke(
        &echo_path,
        Stroke::default()
            .with_color(echo_color)
            .with_width(1.5)
            .with_line_cap(LineCap::Round)
            .with_line_join(LineJoin::Round),
    );
    frame.stroke(
        &primary_path,
        Stroke::default()
            .with_color(primary_color)
            .with_width(2.0)
            .with_line_cap(LineCap::Round)
            .with_line_join(LineJoin::Round),
    );
}

/// Style 4: Smooth filled dual-layer spectrum ribbon with glowing crest and reflection.
fn draw_ribbon(
    frame: &mut Frame<cosmic::Renderer>,
    size: Size,
    audio: AudioFrame,
    on_bg: Color,
    accent: Color,
    alpha_scale: f32,
) {
    const POINTS: usize = 30;
    let baseline = size.height * 0.60;
    let top_max = (baseline - 1.0).max(2.0);
    let bot_max = (size.height - baseline - 1.0).max(1.5);

    let mut top_pts = [Point::ORIGIN; POINTS];
    let mut bot_pts = [Point::ORIGIN; POINTS];

    for i in 0..POINTS {
        #[allow(clippy::cast_precision_loss)]
        let t = (i as f32) / ((POINTS - 1) as f32);
        let x = t * size.width;
        let taper = 0.25 + 0.75 * (t * PI).sin();
        let energy = (sample_symmetric(audio.bars, t) + audio.beat * 0.22).clamp(0.10, 1.0);
        let h_top = (energy * taper * top_max).clamp(0.8, top_max);
        let h_bot = (energy * taper * bot_max).clamp(0.5, bot_max);
        top_pts[i] = Point::new(x, baseline - h_top);
        bot_pts[i] = Point::new(x, baseline + h_bot);
    }

    let top_fill = Path::new(|b| {
        b.move_to(Point::new(0.0, baseline));
        for &pt in &top_pts {
            b.line_to(pt);
        }
        b.line_to(Point::new(size.width, baseline));
        b.close();
    });

    let crest_line = Path::new(|b| {
        for (i, &pt) in top_pts.iter().enumerate() {
            if i == 0 {
                b.move_to(pt);
            } else {
                b.line_to(pt);
            }
        }
    });

    let refl_fill = Path::new(|b| {
        b.move_to(Point::new(0.0, baseline));
        for &pt in &bot_pts {
            b.line_to(pt);
        }
        b.line_to(Point::new(size.width, baseline));
        b.close();
    });

    let body_color = lerp_color(on_bg, accent, 0.50, 0.45 * alpha_scale);
    let crest_color = lerp_color(on_bg, accent, 0.30 + audio.beat * 0.50, 0.95 * alpha_scale);
    let refl_color = lerp_color(on_bg, accent, 0.40, 0.22 * alpha_scale);

    frame.fill(&top_fill, body_color);
    frame.fill(&refl_fill, refl_color);
    frame.stroke(
        &crest_line,
        Stroke::default()
            .with_color(crest_color)
            .with_width(1.3)
            .with_line_cap(LineCap::Round)
            .with_line_join(LineJoin::Round),
    );
}

/// Style 5: Rounded pill equalizer bars with floating peak-cap dots.
fn draw_bars(
    frame: &mut Frame<cosmic::Renderer>,
    size: Size,
    audio: AudioFrame,
    on_bg: Color,
    accent: Color,
    alpha_scale: f32,
) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bars = ((size.width / 5.4).round() as usize).clamp(7, 26);
    #[allow(clippy::cast_precision_loss)]
    let step_x = size.width / (bars as f32);
    let bottom_y = size.height - 2.0;
    let max_h = (size.height - 5.0).max(4.0);

    for i in 0..bars {
        #[allow(clippy::cast_precision_loss)]
        let t = (i as f32) / ((bars - 1) as f32);
        let level = sample_symmetric(audio.bars, t).clamp(0.10, 1.0);
        let h = (level * max_h).clamp(2.0, max_h);
        #[allow(clippy::cast_precision_loss)]
        let x = (i as f32 + 0.5) * step_x;
        let top_y = bottom_y - h;

        let color = lerp_color(on_bg, accent, (level - 0.35) * 1.4, 0.88 * alpha_scale);
        let bar_path = Path::line(Point::new(x, bottom_y), Point::new(x, top_y));
        frame.stroke(
            &bar_path,
            Stroke::default()
                .with_color(color)
                .with_width(2.2)
                .with_line_cap(LineCap::Round),
        );

        // Crisp floating peak dot above each bar.
        let cap_y = (top_y - 2.2).max(1.2);
        let cap_color = safe_alpha(on_bg, 0.92 * alpha_scale);
        frame.fill(&Path::circle(Point::new(x, cap_y), 1.0), cap_color);
    }
}
