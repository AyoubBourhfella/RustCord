// RustCord addition (not from Serein); MIT OR Apache-2.0 like the rest of the crate.
//! Microphone noise suppression and acoustic echo cancellation:
//! - Stage 1 (`WebRtcFrontEnd`): WebRTC (`sonora`) 80 Hz full-band high-pass filter, optional
//!   AEC3 echo cancellation, and optional 3-band 48 kHz spectral noise suppression.
//! - Stage 2 (`NeuralStage`): level-normalized RNNoise (`nnnoiseless`) with sample-exact
//!   phase-aligned naturalness blending and neural-VAD soft gating with transient click
//!   rejection.

use crate::Frame;
use sonora::config::{
    EchoCanceller, HighPassFilter, MaxProcessingRate, NoiseSuppression, NoiseSuppressionLevel,
    Pipeline,
};
use sonora::{AudioProcessing, Config, StreamConfig};

/// 10 ms at 48 kHz: hop size shared by WebRTC APM (`sonora`) and RNNoise (`nnnoiseless`).
const HOP: usize = 480;

/// Minimum RMS (~ -55 dBFS) required before adapting the speech-level normalizer.
const MIN_SPEECH_NORM_RMS: f32 = 0.0018;
/// Target normalized RMS presented to RNNoise (~ -18.4 dBFS) for quiet microphones.
const TARGET_RNNOISE_RMS: f32 = 0.12;
/// Maximum pre-normalization drive applied to quiet microphones before RNNoise (+18 dB).
const MAX_DRIVE_GAIN: f32 = 8.0;

/// Microphone noise suppression aggressiveness when Voice Isolation is enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NoiseSuppressionMode {
    /// WebRTC 80 Hz high-pass filter + WebRTC 3-band High noise suppression (~18 dB).
    /// No neural model; keeps pure vocal timbre while reducing steady fan and room hiss.
    Balanced,
    /// Hybrid WebRTC (HPF + Moderate NS) + level-normalized RNNoise + smooth neural VAD
    /// soft-gate. Strongly removes stationary noise and transient clicks cleanly.
    #[default]
    High,
    /// Aggressive Hybrid WebRTC (HPF + High NS) + level-normalized RNNoise + tighter neural
    /// VAD soft-gate for loud mechanical keyboards, AC units, or noisy rooms.
    Maximum,
}

impl NoiseSuppressionMode {
    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Balanced => 0,
            Self::High => 1,
            Self::Maximum => 2,
        }
    }

    pub(crate) const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Balanced,
            2 => Self::Maximum,
            _ => Self::High,
        }
    }

    /// Corresponding WebRTC 3-band noise suppression level for Stage 1.
    pub(crate) const fn webrtc_ns_level(self) -> NoiseSuppressionLevel {
        match self {
            Self::Balanced => NoiseSuppressionLevel::High,
            Self::High => NoiseSuppressionLevel::Moderate,
            Self::Maximum => NoiseSuppressionLevel::High,
        }
    }
}

/// Unified WebRTC (`sonora`) audio processing front-end: full-band 80 Hz high-pass filter,
/// optional AEC3 echo cancellation, and optional 3-band 48 kHz noise suppression.
pub(crate) struct WebRtcFrontEnd {
    apm: AudioProcessing,
    aec: bool,
    ns_level: Option<NoiseSuppressionLevel>,
    scratch: [f32; HOP],
}

impl WebRtcFrontEnd {
    pub fn new(aec: bool, ns_level: Option<NoiseSuppressionLevel>) -> Self {
        let config = Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_render: false,
                multi_channel_capture: false,
                ..Pipeline::default()
            },
            // Always strip DC offset, 50/60 Hz mains hum, and desk/plosives rumble below ~80 Hz.
            high_pass_filter: Some(HighPassFilter {
                apply_in_full_band: true,
            }),
            echo_canceller: aec.then(EchoCanceller::default),
            noise_suppression: ns_level.map(|level| NoiseSuppression {
                level,
                analyze_linear_aec_output_when_available: aec,
            }),
            ..Config::default()
        };
        let mono = StreamConfig::new(48_000, 1);
        Self {
            apm: AudioProcessing::builder()
                .config(config)
                .capture_config(mono)
                .render_config(mono)
                .build(),
            aec,
            ns_level,
            scratch: [0.0; HOP],
        }
    }

    pub fn matches(&self, aec: bool, ns_level: Option<NoiseSuppressionLevel>) -> bool {
        self.aec == aec && self.ns_level == ns_level
    }

    /// Feeds 20 ms of speaker playback as the echo canceller's far-end reference.
    pub fn played(&mut self, frame: &Frame) {
        if !self.aec {
            return;
        }
        for hop in frame.chunks_exact(HOP) {
            let _ = self.apm.process_render_f32(&[hop], &mut [&mut self.scratch]);
        }
    }

    /// Processes 20 ms of microphone capture in place (two 10 ms hops).
    pub fn capture(&mut self, frame: &mut Frame) {
        for hop in frame.chunks_exact_mut(HOP) {
            for (dst, &src) in self.scratch.iter_mut().zip(hop.iter()) {
                *dst = if src.is_finite() {
                    src.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
            let _ = self.apm.process_capture_f32(&[&self.scratch], &mut [hop]);
            for sample in hop.iter_mut() {
                *sample = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
        }
    }
}

struct ModeParams {
    open_thresh: f32,
    sustain_thresh: f32,
    hold_hops: u8,
    dry_mix_max: f32,
    floor_gain: f32,
    onset_sustain_ratio: f32,
}

impl ModeParams {
    const fn for_mode(mode: NoiseSuppressionMode) -> Self {
        match mode {
            // Balanced does not normally invoke NeuralStage, but provide High defaults safely.
            NoiseSuppressionMode::Balanced | NoiseSuppressionMode::High => Self {
                open_thresh: 0.45,
                sustain_thresh: 0.25,
                hold_hops: 24, // 240 ms hold
                dry_mix_max: 0.12,
                floor_gain: 0.003,
                onset_sustain_ratio: 0.25,
            },
            NoiseSuppressionMode::Maximum => Self {
                open_thresh: 0.58,
                sustain_thresh: 0.35,
                hold_hops: 18, // 180 ms hold
                dry_mix_max: 0.05,
                floor_gain: 0.001,
                onset_sustain_ratio: 0.30,
            },
        }
    }
}

/// Level-normalized RNNoise post-stage with sample-exact phase-aligned naturalness blend
/// and neural-VAD smooth soft gating with transient click rejection.
pub(crate) struct NeuralStage {
    denoiser: Box<nnnoiseless::DenoiseState<'static>>,
    rn_in: [f32; HOP],
    rn_out: [f32; HOP],
    /// Previous clean input hop, sample-exact aligned with RNNoise's 480-sample overlap-add delay.
    prev_dry: [f32; HOP],
    speech_rms: f32,
    drive_gain: f32,
    hold_remaining: u8,
    consec_speech_hops: u8,
    onset_peak_rms: f32,
    gate_gain: f32,
    dry_mix: f32,
}

impl Default for NeuralStage {
    fn default() -> Self {
        Self::new()
    }
}

impl NeuralStage {
    pub fn new() -> Self {
        Self {
            denoiser: nnnoiseless::DenoiseState::new(),
            rn_in: [0.0; HOP],
            rn_out: [0.0; HOP],
            prev_dry: [0.0; HOP],
            speech_rms: 0.08,
            drive_gain: 1.0,
            hold_remaining: 0,
            consec_speech_hops: 0,
            onset_peak_rms: 0.0,
            gate_gain: 0.0,
            dry_mix: 0.0,
        }
    }

    /// Processes a 20 ms frame in place. Returns `true` if speech was active in either 10 ms hop.
    pub fn process(&mut self, frame: &mut Frame, mode: NoiseSuppressionMode) -> bool {
        let params = ModeParams::for_mode(mode);
        let mut speech_active = false;

        for hop in frame.chunks_exact_mut(HOP) {
            let energy: f32 = hop
                .iter()
                .filter(|s| s.is_finite())
                .map(|s| s * s)
                .sum();
            let hop_rms = (energy / HOP as f32).sqrt();

            let in_scale = self.drive_gain * 32_768.0;
            let inv_scale = 1.0 / in_scale;
            for (dst, &src) in self.rn_in.iter_mut().zip(hop.iter()) {
                *dst = if src.is_finite() {
                    (src * in_scale).clamp(-32_767.0, 32_767.0)
                } else {
                    0.0
                };
            }

            let vad_prob = self.denoiser.process_frame(&mut self.rn_out, &self.rn_in);

            // Track natural speaking level when RNNoise is confident this hop is speech,
            // smoothly lifting quiet microphones into RNNoise's optimal operating range.
            if vad_prob > 0.65 && hop_rms > MIN_SPEECH_NORM_RMS {
                self.speech_rms += 0.05 * (hop_rms - self.speech_rms);
            }
            let target_drive = (TARGET_RNNOISE_RMS / self.speech_rms.max(1e-5))
                .clamp(1.0, MAX_DRIVE_GAIN);
            self.drive_gain += 0.08 * (target_drive - self.drive_gain);

            // Three consecutive 10 ms hops (30 ms) of both energy above noise floor and neural
            // VAD above threshold are required to open from silence, rejecting sharp energy
            // collapses (>10.5-12 dB) caused by impulsive clicks and WebRTC filter ringing.
            let onset_speech = hop_rms > MIN_SPEECH_NORM_RMS && vad_prob >= params.open_thresh;
            if self.hold_remaining > 0 {
                if vad_prob >= params.sustain_thresh {
                    self.hold_remaining = params.hold_hops;
                } else {
                    self.hold_remaining -= 1;
                }
                self.onset_peak_rms = 0.0;
            } else if onset_speech {
                if self.consec_speech_hops == 0 {
                    self.onset_peak_rms = hop_rms;
                    self.consec_speech_hops = 1;
                } else if hop_rms < self.onset_peak_rms * params.onset_sustain_ratio {
                    // Sharp energy collapse inside the 30 ms onset window indicates an impulsive
                    // click/thump + filter ringing tail rather than sustained speech. Restart onset
                    // tracking at the lower level in case soft speech immediately follows.
                    self.onset_peak_rms = hop_rms;
                    self.consec_speech_hops = 1;
                } else {
                    self.onset_peak_rms = self.onset_peak_rms.max(hop_rms);
                    self.consec_speech_hops = self.consec_speech_hops.saturating_add(1);
                    if self.consec_speech_hops >= 3 {
                        self.hold_remaining = params.hold_hops;
                        self.onset_peak_rms = 0.0;
                    }
                }
            } else {
                self.consec_speech_hops = 0;
                self.onset_peak_rms = 0.0;
            }

            if self.hold_remaining > 0 {
                speech_active = true;
            }

            let target_gate = if self.hold_remaining > 0 { 1.0 } else { 0.0 };
            let target_dry = if self.hold_remaining > 0 && vad_prob > 0.65 {
                params.dry_mix_max
            } else {
                0.0
            };

            for ((&rn, prev), dst) in self
                .rn_out
                .iter()
                .zip(self.prev_dry.iter_mut())
                .zip(hop.iter_mut())
            {
                let cur_in = *dst;
                let dry = *prev;
                *prev = if cur_in.is_finite() {
                    cur_in.clamp(-1.0, 1.0)
                } else {
                    0.0
                };

                if target_gate > self.gate_gain {
                    self.gate_gain += 0.0052 * (target_gate - self.gate_gain);
                } else {
                    self.gate_gain += 0.00035 * (target_gate - self.gate_gain);
                    if target_gate == 0.0 && self.gate_gain < params.floor_gain * 0.5 {
                        self.gate_gain = 0.0;
                    }
                }
                self.dry_mix += 0.002 * (target_dry - self.dry_mix);

                let rn_sample = if rn.is_finite() { rn * inv_scale } else { 0.0 };
                let blended = rn_sample * (1.0 - self.dry_mix) + dry * self.dry_mix;
                let out = (blended * self.gate_gain).clamp(-1.0, 1.0);
                *dst = if out.is_finite() { out } else { 0.0 };
            }
        }

        speech_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms_db(samples: &[f32]) -> f64 {
        let energy: f64 = samples
            .iter()
            .filter(|s| s.is_finite())
            .map(|s| f64::from(*s).powi(2))
            .sum();
        10.0 * (energy / samples.len().max(1) as f64).max(1e-20).log10()
    }

    fn make_noise(len: usize, amplitude: f32, seed_init: u64) -> Vec<f32> {
        let mut seed = seed_init;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let unit = (seed >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0;
                unit * amplitude
            })
            .collect()
    }

    fn make_speech_like(len: usize, amplitude: f32) -> Vec<f32> {
        // Voiced harmonic complex (160 Hz fundamental + speech formants) with natural
        // 4 Hz syllable modulation, similar to human vowel production.
        let mut out = Vec::with_capacity(len);
        for n in 0..len {
            let t = n as f32 / 48_000.0;
            let f0 = 160.0 + 25.0 * (2.0 * std::f32::consts::PI * 1.5 * t).sin();
            let phase = 2.0 * std::f32::consts::PI * f0 * t;
            let harmonics = 0.55 * phase.sin()
                + 0.45 * (2.0 * phase).sin()
                + 0.35 * (3.0 * phase).sin()
                + 0.25 * (4.0 * phase).sin()
                + 0.18 * (6.0 * phase).sin()
                + 0.10 * (9.0 * phase).sin();
            let env = 0.45 + 0.55 * (2.0 * std::f32::consts::PI * 3.0 * t).sin().abs();
            out.push(harmonics * env * amplitude);
        }
        out
    }

    fn run_pipeline(input: &[f32], mode: NoiseSuppressionMode) -> (Vec<f32>, bool) {
        let mut frontend = WebRtcFrontEnd::new(false, Some(mode.webrtc_ns_level()));
        let mut neural = matches!(
            mode,
            NoiseSuppressionMode::High | NoiseSuppressionMode::Maximum
        )
        .then(NeuralStage::new);
        let mut out = Vec::with_capacity(input.len());
        let mut any_speech = false;
        for chunk in input.chunks_exact(960) {
            let mut frame: Frame = chunk.try_into().unwrap();
            frontend.capture(&mut frame);
            if let Some(n) = &mut neural {
                any_speech |= n.process(&mut frame, mode);
            }
            out.extend_from_slice(&frame);
        }
        (out, any_speech)
    }

    #[test]
    fn hpf_attenuates_mains_hum_and_rumble() {
        let total = 48_000 * 2;
        let hum: Vec<f32> = (0..total)
            .map(|n| {
                0.05 + 0.15 * (2.0 * std::f32::consts::PI * 60.0 * n as f32 / 48_000.0).sin()
            })
            .collect();
        let tail = 48_000..total;
        let in_db = rms_db(&hum[tail.clone()]);
        for mode in [
            NoiseSuppressionMode::Balanced,
            NoiseSuppressionMode::High,
            NoiseSuppressionMode::Maximum,
        ] {
            let (out, _) = run_pipeline(&hum, mode);
            let drop = in_db - rms_db(&out[tail.clone()]);
            assert!(
                drop > 20.0,
                "{mode:?} only attenuated 60 Hz hum + DC by {drop:.1} dB"
            );
        }
    }

    #[test]
    fn stationary_noise_attenuated_strongly_in_all_modes() {
        // -30 dBFS steady broadband noise (RMS ~ 0.0316 -> uniform peak ~ 0.0548).
        let total = 48_000 * 3;
        let noise = make_noise(total, 0.055, 0xCAFE_BABE_1234_5678);
        let tail = 48_000 * 2..total;
        let in_db = rms_db(&noise[tail.clone()]);

        for (mode, min_drop) in [
            (NoiseSuppressionMode::Balanced, 12.0),
            (NoiseSuppressionMode::High, 30.0),
            (NoiseSuppressionMode::Maximum, 35.0),
        ] {
            let (out, _) = run_pipeline(&noise, mode);
            let drop = in_db - rms_db(&out[tail.clone()]);
            assert!(
                drop > min_drop,
                "{mode:?} only attenuated stationary noise by {drop:.1} dB (expected > {min_drop:.1} dB)"
            );
        }
    }

    #[test]
    fn quiet_noise_does_not_bypass_rnnoise() {
        // -60 dBFS noise: raw nnnoiseless previously bypassed filtering here due to `e < 0.04`.
        let total = 48_000 * 2;
        let quiet_noise = make_noise(total, 0.0017, 0x9988_7766_5544_3322);
        let tail = 48_000..total;
        for mode in [NoiseSuppressionMode::High, NoiseSuppressionMode::Maximum] {
            let (out, _) = run_pipeline(&quiet_noise, mode);
            let out_db = rms_db(&out[tail.clone()]);
            assert!(
                out_db < -80.0,
                "{mode:?} leaked quiet noise at {out_db:.1} dBFS (expected < -80.0 dBFS)"
            );
        }
    }

    #[test]
    fn impulsive_keyboard_clicks_are_suppressed() {
        let total = 48_000 * 2;
        let mut signal = make_noise(total, 0.001, 0x1122_3344_5566_7788);
        // Inject 10 ms high-amplitude broadband clicks every 400 ms after 0.5 s.
        let click = make_noise(480, 0.45, 0xDEAD_BEEF_CAFE_F00D);
        for k in 0..3 {
            let start = 24_000 + k * 19_200;
            signal[start..start + 480].copy_from_slice(&click);
        }
        let window = 24_000..total;
        let in_db = rms_db(&signal[window.clone()]);
        for mode in [NoiseSuppressionMode::High, NoiseSuppressionMode::Maximum] {
            let (out, _) = run_pipeline(&signal, mode);
            let out_db = rms_db(&out[window.clone()]);
            let drop = in_db - out_db;
            assert!(
                drop > 20.0,
                "{mode:?} let keyboard clicks through (drop only {drop:.1} dB, out {out_db:.1} dBFS)"
            );
        }
    }

    #[test]
    fn voiced_speech_preserved_at_normal_and_quiet_mic_levels() {
        let total = 48_000 * 3;
        let eval = 48_000..total;
        for (label, amp) in [("normal (-20 dBFS)", 0.14), ("quiet (-42 dBFS)", 0.012)] {
            let speech = make_speech_like(total, amp);
            let in_db = rms_db(&speech[eval.clone()]);
            for mode in [
                NoiseSuppressionMode::Balanced,
                NoiseSuppressionMode::High,
                NoiseSuppressionMode::Maximum,
            ] {
                let (out, _) = run_pipeline(&speech, mode);
                assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
                let out_db = rms_db(&out[eval.clone()]);
                let loss = in_db - out_db;
                assert!(
                    loss < 6.0,
                    "{mode:?} crushed {label} speech by {loss:.1} dB (in {in_db:.1}, out {out_db:.1})"
                );
            }
        }
    }
}
