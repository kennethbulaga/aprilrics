// SPDX-License-Identifier: MIT

use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::process::Stdio;
use std::time::Duration;

use cosmic::iced::futures::SinkExt;
use cosmic::iced::futures::channel::mpsc;
use cosmic::iced::{Subscription, stream::channel};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub const BAR_COUNT: usize = 6;
pub const IDLE_BARS: [f32; BAR_COUNT] = [0.16, 0.26, 0.36, 0.30, 0.22, 0.14];

/// 16 kHz mono s16le with overlapping STFT:
/// - Hop size: 256 samples = 16 ms (~62 fps ultra-low latency)
/// - Analysis window: 1024 samples = 64 ms (Δf = 15.6 Hz — cleanly isolates 50–100 Hz kick drums)
const SAMPLE_RATE: f32 = 16_000.0;
const HOP_SAMPLES: usize = 256;
const HOP_BYTES: usize = HOP_SAMPLES * 2;
const WINDOW_SIZE: usize = 1024;
const BEAT_HISTORY_FRAMES: usize = 45; // ~0.72 s rolling average
const BEAT_THRESHOLD_MULT: f32 = 1.32;
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// 3 dedicated kick-drum probe frequencies in the 50–100 Hz band.
const KICK_FREQS_HZ: [f32; 3] = [55.0, 75.0, 98.0];

/// 6 musical spectrum center frequencies (bass/beat-weighted layout).
const BAND_FREQS_HZ: [f32; BAR_COUNT] = [60.0, 110.0, 220.0, 480.0, 1_100.0, 2_800.0];

/// Live music mood/energy classification derived from beat density and dynamics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MusicVibe {
    /// Ballads, acoustic, sad, or ambient passages (silky slow lyric fades).
    Calm,
    /// Pop, R&B, lo-fi, or steady mid-tempo groove (balanced transitions).
    #[default]
    Groove,
    /// Party, EDM, rock drops, or high-energy beats (snappy, punchy transitions).
    Hype,
}

impl MusicVibe {
    /// Adaptive lyric fade duration (ms) — fast enough to be immediately legible on the beat.
    #[must_use]
    pub const fn lyric_fade_ms(self) -> f32 {
        match self {
            Self::Calm => 260.0,
            Self::Groove => 200.0,
            Self::Hype => 150.0,
        }
    }

    /// Adaptive melody-to-lyric morph speed factor per frame.
    #[must_use]
    pub const fn morph_rate(self) -> f32 {
        match self {
            Self::Calm => 0.20,
            Self::Groove => 0.26,
            Self::Hype => 0.32,
        }
    }
}

/// Real-time audio analysis frame emitted at ~62 fps while playing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioFrame {
    pub bars: [f32; BAR_COUNT],
    /// Beat onset energy (`0.0..=1.0`) triggered when 50–100 Hz kick energy spikes above rolling average.
    pub beat: f32,
    /// Continuous phase (`0.0..TAU`) advancing faster on beats for fluid wave animation.
    pub phase: f32,
    /// Adaptive music vibe derived from rolling beat density and energy.
    pub vibe: MusicVibe,
}

impl Default for AudioFrame {
    fn default() -> Self {
        Self {
            bars: IDLE_BARS,
            beat: 0.0,
            phase: 0.0,
            vibe: MusicVibe::Groove,
        }
    }
}

/// Streams low-latency real-time overlapping-window DFT + 50–100 Hz kick onset frames
/// from the `PipeWire` / `PulseAudio` default output monitor (`@DEFAULT_MONITOR@`).
///
/// Only include this subscription while `PlaybackStatus == Playing`; dropping
/// the subscription terminates `parec` immediately via `kill_on_drop(true)`.
pub fn subscription() -> Subscription<AudioFrame> {
    Subscription::run(audio_level_stream)
}

fn audio_level_stream() -> impl cosmic::iced::futures::Stream<Item = AudioFrame> {
    channel(4, |mut output: mpsc::Sender<AudioFrame>| async move {
        loop {
            if output.is_closed() {
                break;
            }

            if run_parec_loop(&mut output).await.is_err() {
                if output.is_closed() {
                    break;
                }
                tokio::time::sleep(RETRY_DELAY).await;
            } else {
                break;
            }
        }
    })
}

async fn run_parec_loop(output: &mut mpsc::Sender<AudioFrame>) -> Result<(), ()> {
    let mut child = Command::new("parec")
        .args([
            "--device=@DEFAULT_MONITOR@",
            "--format=s16le",
            "--rate=16000",
            "--channels=1",
            "--latency-msec=16",
            "--process-time-msec=16",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ())?;

    let Some(mut stdout) = child.stdout.take() else {
        return Err(());
    };

    let mut buf = [0u8; HOP_BYTES];
    let mut samples = [0i16; HOP_SAMPLES];
    let mut analyzer = BandAnalyzer::new();

    loop {
        if output.is_closed() {
            return Ok(());
        }

        if stdout.read_exact(&mut buf).await.is_err() {
            return Err(());
        }

        for (i, chunk) in buf.chunks_exact(2).enumerate() {
            samples[i] = i16::from_le_bytes([chunk[0], chunk[1]]);
        }

        let frame = analyzer.process(&samples);
        if output.send(frame).await.is_err() {
            return Ok(());
        }
    }
}

/// Overlapping 1024-sample Hann-windowed Goertzel analyzer with a dedicated
/// 50–100 Hz kick-drum onset detector (`E_kick > 1.32 * E_avg`) and CAVA-style autosens.
#[derive(Debug, Clone)]
pub struct BandAnalyzer {
    ring: [f32; WINDOW_SIZE],
    ring_pos: usize,
    hann_window: [f32; WINDOW_SIZE],
    kick_coeffs: [f32; 3],
    band_coeffs: [f32; BAR_COUNT],
    kick_history: VecDeque<f32>,
    band_peaks: [f32; BAR_COUNT],
    prev_mid_energy: f32,
    beat_env: f32,
    /// Soft melodic note-onset envelope for solo piano / acoustic intros with no kick drum.
    melody_env: f32,
    /// Slow rolling vibe energy (`0.0..=1.0`) across ~3 seconds of playback.
    vibe_energy: f32,
    phase: f32,
    smoothed: [f32; BAR_COUNT],
    velocities: [f32; BAR_COUNT],
}

impl Default for BandAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl BandAnalyzer {
    #[must_use]
    pub fn new() -> Self {
        let mut kick_coeffs = [0.0f32; 3];
        for (slot, &freq) in kick_coeffs.iter_mut().zip(&KICK_FREQS_HZ) {
            *slot = 2.0 * (TAU * freq / SAMPLE_RATE).cos();
        }

        let mut band_coeffs = [0.0f32; BAR_COUNT];
        for (slot, &freq) in band_coeffs.iter_mut().zip(&BAND_FREQS_HZ) {
            *slot = 2.0 * (TAU * freq / SAMPLE_RATE).cos();
        }

        let mut hann_window = [0.0f32; WINDOW_SIZE];
        #[allow(clippy::cast_precision_loss)]
        let denom = (WINDOW_SIZE - 1) as f32;
        for (i, slot) in hann_window.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let t = (i as f32) / denom;
            *slot = 0.5 * (1.0 - (TAU * t).cos());
        }

        Self {
            ring: [0.0; WINDOW_SIZE],
            ring_pos: 0,
            hann_window,
            kick_coeffs,
            band_coeffs,
            kick_history: VecDeque::with_capacity(BEAT_HISTORY_FRAMES + 1),
            band_peaks: [0.008; BAR_COUNT],
            prev_mid_energy: 0.0,
            beat_env: 0.0,
            melody_env: 0.0,
            vibe_energy: 0.35,
            phase: 0.0,
            smoothed: IDLE_BARS,
            velocities: [0.0; BAR_COUNT],
        }
    }

    pub fn process(&mut self, samples: &[i16]) -> AudioFrame {
        if samples.is_empty() {
            return AudioFrame {
                bars: self.smoothed,
                beat: self.beat_env,
                phase: self.phase,
                vibe: classify_vibe(self.vibe_energy),
            };
        }

        // Push fresh hop samples into the 1024-sample overlapping ring buffer.
        for &raw in samples {
            self.ring[self.ring_pos] = f32::from(raw) / 32_768.0;
            self.ring_pos = (self.ring_pos + 1) % WINDOW_SIZE;
        }

        // Linearize oldest -> newest and apply Hann window.
        let mut windowed = [0.0f32; WINDOW_SIZE];
        let tail_len = WINDOW_SIZE - self.ring_pos;
        for (i, slot) in windowed.iter_mut().enumerate().take(tail_len) {
            *slot = self.ring[self.ring_pos + i] * self.hann_window[i];
        }
        for i in 0..self.ring_pos {
            windowed[tail_len + i] = self.ring[i] * self.hann_window[tail_len + i];
        }

        #[allow(clippy::cast_precision_loss)]
        let norm = 2.0 / (WINDOW_SIZE as f32);

        // 1. Dedicated 50–100 Hz kick-drum band energy for beat onset detection.
        let mut kick_energy = 0.0f32;
        for &coeff in &self.kick_coeffs {
            let mag = goertzel_mag(&windowed, coeff) * norm;
            kick_energy += mag * mag;
        }

        #[allow(clippy::cast_precision_loss)]
        let avg_kick = if self.kick_history.is_empty() {
            kick_energy
        } else {
            self.kick_history.iter().sum::<f32>() / (self.kick_history.len() as f32)
        };

        let is_beat = kick_energy > 0.000_05 && kick_energy > avg_kick * BEAT_THRESHOLD_MULT;
        if is_beat {
            let ratio = ((kick_energy / avg_kick.max(0.000_01)) - 1.0).clamp(0.30, 1.4);
            let target_beat = (0.50 + ratio * 0.45).clamp(0.60, 1.0);
            self.beat_env += 0.55 * (target_beat - self.beat_env);
        } else {
            // Silky exponential decay (~0.90 per 16ms frame = smooth 60fps falloff).
            self.beat_env *= 0.90;
        }

        if self.kick_history.len() >= BEAT_HISTORY_FRAMES {
            self.kick_history.pop_front();
        }
        self.kick_history.push_back(kick_energy);

        // 2. Per-band Goertzel magnitudes with responsive autosens (sensitive down to soft solo piano)
        //    plus melodic note-onset detection when no kick drum is present.
        let mut raw_mags = [0.0f32; BAR_COUNT];
        for (i, slot) in raw_mags.iter_mut().enumerate() {
            *slot = goertzel_mag(&windowed, self.band_coeffs[i]) * norm;
        }

        let mid_energy = (raw_mags[2] + raw_mags[3] + raw_mags[4]) / 3.0;
        let mid_flux = (mid_energy - self.prev_mid_energy).max(0.0);
        self.prev_mid_energy = mid_energy;

        if mid_flux > 0.001_5 {
            let target_melody = (mid_flux / mid_energy.max(0.004)).clamp(0.25, 0.60);
            self.melody_env = self.melody_env.max(target_melody);
        } else {
            self.melody_env *= 0.92;
        }

        let band_weights: [f32; BAR_COUNT] = [1.0, 0.96, 0.92, 0.88, 0.84, 0.78];
        let beat_coupling: [f32; BAR_COUNT] = [0.48, 0.42, 0.34, 0.28, 0.24, 0.20];
        let melody_coupling: [f32; BAR_COUNT] = [0.34, 0.38, 0.42, 0.38, 0.30, 0.22];

        for i in 0..BAR_COUNT {
            let mag = raw_mags[i];
            // Fast-adapting autosens with a low floor (0.004) so quiet piano/acoustic intros
            // still animate gracefully while digital silence stays flat.
            self.band_peaks[i] = (self.band_peaks[i] * 0.985).max(mag).max(0.004);
            let normalized = (mag / self.band_peaks[i]).clamp(0.0, 1.0);

            let pulse = (self.beat_env * beat_coupling[i])
                .max(self.melody_env * melody_coupling[i]);
            let target = (normalized.powf(0.72) * band_weights[i] + pulse).clamp(0.08, 1.0);

            // Critically-damped spring filter: eliminates 1-frame snapping for buttery 60fps flow.
            let stiffness = if target > self.smoothed[i] { 0.34 } else { 0.16 };
            let damping = 0.62;
            self.velocities[i] =
                self.velocities[i] * damping + (target - self.smoothed[i]) * stiffness;
            self.smoothed[i] = (self.smoothed[i] + self.velocities[i]).clamp(0.08, 1.0);
        }

        // Smooth rolling energy over ~2.5s to classify Calm / Groove / Hype without jitter.
        let avg_bar = self.smoothed.iter().sum::<f32>() / 6.0;
        let instant_energy = (avg_bar * 0.50 + self.beat_env * 0.65).clamp(0.0, 1.0);
        self.vibe_energy += 0.025 * (instant_energy - self.vibe_energy);
        let vibe = classify_vibe(self.vibe_energy);

        // Adapt wave flow speed to the current MusicVibe.
        let base_phase_step = match vibe {
            MusicVibe::Calm => 0.06,
            MusicVibe::Groove => 0.12,
            MusicVibe::Hype => 0.19,
        };
        self.phase = (self.phase + base_phase_step + self.beat_env * 0.28 + self.melody_env * 0.08)
            % TAU;

        AudioFrame {
            bars: self.smoothed,
            beat: self.beat_env.max(self.melody_env * 0.45),
            phase: self.phase,
            vibe,
        }
    }
}

fn classify_vibe(energy: f32) -> MusicVibe {
    if energy < 0.30 {
        MusicVibe::Calm
    } else if energy > 0.58 {
        MusicVibe::Hype
    } else {
        MusicVibe::Groove
    }
}

fn goertzel_mag(windowed: &[f32; WINDOW_SIZE], coeff: f32) -> f32 {
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for &x in windowed {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_tone(freq_hz: f32, amp: f32, num_samples: usize) -> Vec<i16> {
        (0..num_samples)
            .map(|i| {
                #[allow(clippy::cast_precision_loss)]
                let t = (i as f32) / SAMPLE_RATE;
                #[allow(clippy::cast_possible_truncation)]
                let s = ((TAU * freq_hz * t).sin() * amp) as i16;
                s
            })
            .collect()
    }

    #[test]
    fn silence_decays_to_minimum_bar_height() {
        let mut analyzer = BandAnalyzer::new();
        let silence = [0i16; HOP_SAMPLES];
        let mut frame = AudioFrame::default();
        for _ in 0..40 {
            frame = analyzer.process(&silence);
        }
        for bar in frame.bars {
            assert!(bar <= 0.13, "expected quiet bar <= 0.13, got {bar}");
        }
    }

    #[test]
    fn kick_drum_triggers_stronger_beat_than_vocals() {
        // 1. Test 75 Hz kick drum onset after quiet baseline.
        let mut kick_analyzer = BandAnalyzer::new();
        for _ in 0..10 {
            let _ = kick_analyzer.process(&[0i16; HOP_SAMPLES]);
        }
        let kick = synth_tone(75.0, 22_000.0, WINDOW_SIZE);
        let kick_frame = kick_analyzer.process(&kick);

        // 2. Test 1100 Hz vocal tone onset after quiet baseline.
        let mut vocal_analyzer = BandAnalyzer::new();
        for _ in 0..10 {
            let _ = vocal_analyzer.process(&[0i16; HOP_SAMPLES]);
        }
        let vocal = synth_tone(1_100.0, 22_000.0, WINDOW_SIZE);
        let vocal_frame = vocal_analyzer.process(&vocal);

        assert!(
            kick_frame.beat > 0.35,
            "expected 75 Hz kick to trigger strong beat > 0.35, got {}",
            kick_frame.beat
        );
        assert!(
            vocal_frame.beat < 0.30,
            "expected 1100 Hz vocal NOT to trigger full kick beat, got {}",
            vocal_frame.beat
        );
        assert!(
            kick_frame.bars[0] > vocal_frame.bars[0],
            "expected kick sub-bass bar ({}) > vocal sub-bass bar ({})",
            kick_frame.bars[0],
            vocal_frame.bars[0]
        );
    }

    #[test]
    fn soft_solo_piano_intro_animates_waveform() {
        let mut analyzer = BandAnalyzer::new();
        for _ in 0..20 {
            let _ = analyzer.process(&[0i16; HOP_SAMPLES]);
        }
        // Soft 480 Hz piano note (~5% full scale amplitude).
        let piano = synth_tone(480.0, 1_600.0, WINDOW_SIZE);
        let mut frame = AudioFrame::default();
        for _ in 0..4 {
            frame = analyzer.process(&piano[..HOP_SAMPLES]);
        }
        let max_bar = frame.bars.iter().copied().fold(0.0f32, f32::max);
        assert!(
            max_bar > 0.45,
            "expected soft piano intro to animate bars > 0.45, got {:?}",
            frame.bars
        );
    }
}
