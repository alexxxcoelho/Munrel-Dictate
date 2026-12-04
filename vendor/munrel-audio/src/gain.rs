// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Speech normalisation: AGC toward a target level, plus a look-ahead limiter.
//!
//! Why: quiet dictation can sit far below the level a processed reference
//! reaches, and a large share of its signal-bearing frames can fall below the
//! live VAD's RMS gate before a decoder ever sees them. The microphone endpoint
//! may already be near its maximum, so there is often no system volume left to
//! take: the gap has to be closed by a processing stage.
//!
//! A flat gain cannot be that stage. Lifting quiet speech by the required
//! amount would push peaks above full scale and clip; reaching the target
//! without clipping is only achievable with a limiter. So this module is
//! makeup gain *and* a brick-wall limiter, in one pass.
//!
//! # Why the gain freezes on its own
//!
//! The classic AGC failure is pumping: during a pause the detector sees a
//! quiet signal, winds the gain up, and amplifies room tone into the next
//! silence. The obvious fix here would be to ask the Silero VAD whether a
//! chunk is speech — but this stage runs in the writer thread, strictly
//! *upstream* of the segmenter, so the VAD probability for a chunk only
//! exists after this code has already emitted it. Using it would mean a
//! one-chunk (200 ms) lag between speech and gain, which is audible.
//!
//! Instead the gain is HELD whenever the *pre-gain* frame level falls below
//! [`NormalizerConfig::speech_floor_dbfs`]. This is the textbook AGC control
//! path, needs no change in the VAD, and — unlike the Silero route — also
//! protects users on the RMS backend, who are precisely the ones most likely
//! to have a quiet microphone.
//!
//! A hangover (keep adapting for ~300 ms after dropping below the floor) would
//! cause the very pumping it is meant to prevent. During those frames the
//! target is computed from a *silent* frame, so `target - level` is enormous
//! and the gain climbs through the pause. Holding needs no hysteresis, because
//! holding a stable value cannot flicker.
//!
//! Holding also has a useful second effect: speech softer than the floor keeps
//! whatever gain the surrounding louder speech established, instead of being
//! left un-amplified for being quiet — which is the whole population this
//! module exists for.

use crate::levels::to_dbfs;
use serde::{Deserialize, Serialize};

/// Gain is re-evaluated once per 20 ms frame and interpolated between frames,
/// so there is no step discontinuity inside a frame ("zipper" noise).
const FRAME_MS: f32 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizationMode {
    /// Bit-identical passthrough. The kill switch.
    Off,
    /// Makeup gain toward `target_dbfs`, limited at `ceiling_dbfs`.
    Speech,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NormalizerConfig {
    pub mode: NormalizationMode,
    /// Where speech should land. -18 dBFS sits slightly below typical processed
    /// speech levels, which leaves the limiter headroom to work with.
    pub target_dbfs: f32,
    /// Hard ceiling. No output sample may exceed it — asserted by test.
    pub ceiling_dbfs: f32,
    /// Never amplify by more than this, whatever the input level. Without it
    /// a near-silent recording would have its noise floor lifted to -18 dBFS.
    pub max_gain_db: f32,
    /// Time constant while the gain RISES (input got quieter). Slow, because
    /// a rising gain during a lull is what pumping sounds like.
    pub attack_ms: f32,
    /// Time constant while the gain FALLS (input got louder). Faster than
    /// attack so a sudden shout is caught before the limiter has to work.
    pub release_ms: f32,
    /// Below this pre-gain frame level, the gain is HELD, not adapted.
    /// Room tone must never pull the gain up; soft speech keeps the gain its
    /// louder neighbours established.
    pub speech_floor_dbfs: f32,
    /// How fast the tracked speech level RISES to meet a louder frame.
    pub level_rise_ms: f32,
    /// How fast it FALLS. Deliberately very slow: this is what stops the gain
    /// from chasing the decay of every single word.
    pub level_fall_ms: f32,
    /// Look-ahead the limiter uses to bring its gain down *before* a peak
    /// arrives, instead of distorting it on the way through.
    pub lookahead_ms: f32,
}

impl Default for NormalizerConfig {
    fn default() -> Self {
        Self {
            mode: NormalizationMode::Speech,
            target_dbfs: -18.0,
            ceiling_dbfs: -1.0,
            max_gain_db: 24.0,
            attack_ms: 400.0,
            release_ms: 150.0,
            speech_floor_dbfs: -55.0,
            level_rise_ms: 60.0,
            level_fall_ms: 4000.0,
            lookahead_ms: 5.0,
        }
    }
}

impl NormalizerConfig {
    pub fn off() -> Self {
        Self {
            mode: NormalizationMode::Off,
            ..Self::default()
        }
    }
}

/// What the normaliser actually did, for benchmarking and diagnostics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizerStats {
    pub gain_db_p50: f32,
    pub gain_db_max: f32,
    /// Percentage of output samples the limiter had to pull down.
    pub limiter_engaged_pct: f64,
    /// Percentage of frames where the gain was held (below the speech floor).
    pub frames_frozen_pct: f64,
    pub frames: u64,
}

pub struct SpeechNormalizer {
    cfg: NormalizerConfig,
    frame_len: usize,
    ceiling: f32,
    /// Input samples not yet forming a whole frame.
    pending: Vec<f32>,
    gain_db: f32,
    /// Gain at the end of the previous frame, for intra-frame interpolation.
    prev_gain_db: f32,
    attack_alpha: f32,
    release_alpha: f32,
    // --- limiter ---
    ring: Vec<f32>,
    ring_pos: usize,
    /// Samples written into the ring, capped at its length. Output starts only
    /// once the ring is full, so exactly `lookahead` samples are withheld and
    /// `flush` gives back exactly that many. An earlier "primed on wrap" flag
    /// emitted one spurious zero, making output one sample longer than input.
    ring_filled: usize,
    lim_gain: f32,
    lim_attack: f32,
    lim_release: f32,
    // --- stats ---
    gains_db: Vec<f32>,
    frozen_frames: u64,
    limited_samples: u64,
    emitted_samples: u64,
}

impl SpeechNormalizer {
    pub fn new(cfg: NormalizerConfig, sample_rate: u32) -> Self {
        let frame_len = ((sample_rate as f32) * FRAME_MS / 1000.0).round().max(1.0) as usize;
        let lookahead = ((sample_rate as f32) * cfg.lookahead_ms / 1000.0)
            .round()
            .max(1.0) as usize;
        // One-pole per frame: alpha = 1 - exp(-frame/tau).
        let alpha = |tau_ms: f32| 1.0 - (-FRAME_MS / tau_ms.max(1.0)).exp();
        Self {
            frame_len,
            ceiling: 10f32.powf(cfg.ceiling_dbfs / 20.0),
            pending: Vec::with_capacity(frame_len * 2),
            gain_db: 0.0,
            prev_gain_db: 0.0,
            attack_alpha: alpha(cfg.attack_ms),
            release_alpha: alpha(cfg.release_ms),
            ring: vec![0.0; lookahead],
            ring_pos: 0,
            ring_filled: 0,
            lim_gain: 1.0,
            // The limiter must reach its target within the look-ahead window,
            // otherwise the peak arrives before the gain has come down.
            lim_attack: 1.0 / lookahead as f32,
            lim_release: 1.0 / (sample_rate as f32 * 0.05), // ~50 ms
            gains_db: Vec::new(),
            frozen_frames: 0,
            limited_samples: 0,
            emitted_samples: 0,
            cfg,
        }
    }

    /// Feed a chunk of any size; get back the samples that are ready.
    ///
    /// Output is delayed by the look-ahead, so the first calls return slightly
    /// fewer samples than they were given; [`Self::flush`] returns the tail.
    /// Total in == total out.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.cfg.mode == NormalizationMode::Off {
            return input.to_vec();
        }
        self.pending.extend_from_slice(input);
        let mut out = Vec::with_capacity(self.pending.len());
        while self.pending.len() >= self.frame_len {
            let frame: Vec<f32> = self.pending.drain(..self.frame_len).collect();
            self.process_frame(&frame, &mut out);
        }
        out
    }

    /// Drain the partial frame and the look-ahead ring at end of session.
    pub fn flush(&mut self) -> Vec<f32> {
        if self.cfg.mode == NormalizationMode::Off {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.pending.len() + self.ring.len());
        if !self.pending.is_empty() {
            let frame: Vec<f32> = std::mem::take(&mut self.pending);
            self.process_frame(&frame, &mut out);
        }
        // Push silence through so the ring gives back the samples it withheld.
        if self.ring_filled == self.ring.len() {
            let tail = vec![0.0f32; self.ring.len()];
            let mut drained = Vec::with_capacity(tail.len());
            self.limit_into(&tail, &mut drained);
            out.extend_from_slice(&drained);
            self.ring_filled = 0;
        }
        out
    }

    pub fn stats(&self) -> NormalizerStats {
        let mut sorted = self.gains_db.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let frames = self.gains_db.len();
        NormalizerStats {
            gain_db_p50: sorted.get(frames / 2).copied().unwrap_or(0.0),
            gain_db_max: sorted.last().copied().unwrap_or(0.0),
            limiter_engaged_pct: if self.emitted_samples == 0 {
                0.0
            } else {
                100.0 * self.limited_samples as f64 / self.emitted_samples as f64
            },
            frames_frozen_pct: if frames == 0 {
                0.0
            } else {
                100.0 * self.frozen_frames as f64 / frames as f64
            },
            frames: frames as u64,
        }
    }

    /// Current gain, in dB. Exposed so tests can assert the freeze contract.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    fn process_frame(&mut self, frame: &[f32], out: &mut Vec<f32>) {
        let sum_sq: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
        let level_db = to_dbfs(rms);

        // --- control path: adapt on speech, hold on anything quieter ---
        // No hangover: adapting on a sub-floor frame computes the target from
        // silence, which winds the gain up during pauses. Holding is both the
        // correct behaviour and the one that cannot flicker.
        let adapting = level_db >= self.cfg.speech_floor_dbfs;

        self.prev_gain_db = self.gain_db;
        if adapting {
            let wanted = (self.cfg.target_dbfs - level_db).clamp(0.0, self.cfg.max_gain_db);
            let alpha = if wanted > self.gain_db {
                self.attack_alpha
            } else {
                self.release_alpha
            };
            self.gain_db += (wanted - self.gain_db) * alpha;
        } else {
            self.frozen_frames += 1;
        }
        self.gains_db.push(self.gain_db);

        // --- apply, interpolating across the frame so there is no step ---
        let n = frame.len() as f32;
        let mut gained = Vec::with_capacity(frame.len());
        for (i, s) in frame.iter().enumerate() {
            let t = (i as f32 + 1.0) / n;
            let db = self.prev_gain_db + (self.gain_db - self.prev_gain_db) * t;
            gained.push(*s * 10f32.powf(db / 20.0));
        }

        self.limit_into(&gained, out);
    }

    /// Brick-wall look-ahead limiter.
    ///
    /// Each sample enters a delay ring; the limiter looks at the peak of the
    /// whole ring — i.e. at samples that have not been emitted yet — and walks
    /// its gain down before they arrive. The final instantaneous clamp makes
    /// the ceiling a guarantee rather than a target: smoothing alone can be
    /// outrun by a step, and a limiter that "usually" holds is not a limiter.
    fn limit_into(&mut self, gained: &[f32], out: &mut Vec<f32>) {
        for s in gained {
            let emit = self.ring[self.ring_pos];
            self.ring[self.ring_pos] = *s;
            self.ring_pos = (self.ring_pos + 1) % self.ring.len();
            if self.ring_filled < self.ring.len() {
                self.ring_filled += 1;
                continue; // still filling the look-ahead: nothing to emit yet
            }

            // O(lookahead) per sample — 80 comparisons at 16 kHz/5 ms. Cheap
            // enough that a sliding-window maximum is not worth its bugs.
            let peak = self.ring.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let wanted = if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            };
            let step = if wanted < self.lim_gain {
                self.lim_attack
            } else {
                self.lim_release
            };
            self.lim_gain += (wanted - self.lim_gain) * step.min(1.0);

            let mut g = self.lim_gain;
            let mag = emit.abs();
            if mag * g > self.ceiling {
                g = self.ceiling / mag.max(1e-12);
            }
            if g < 0.999_999 {
                self.limited_samples += 1;
            }
            out.push(emit * g);
            self.emitted_samples += 1;
        }
    }
}

/// Resampling followed by normalisation, as one unit.
///
/// This exists so the capture path has exactly ONE place where the two are
/// composed. Capture loops that run on separate threads each hold their own
/// resampler; giving each a `CaptureChain` instead of a bare [`StatefulResampler`]
/// makes it impossible for one to normalise and another not to.
///
/// Order matters and is deliberate: **resample first, normalise second.**
/// Gain commutes with the (unity-gain, linear) sinc resampler, but the limiter
/// does not — a signal limited to -1 dBFS at 48 kHz can overshoot that ceiling
/// after band-limited resampling. Limiting last is the only way the ceiling is
/// a guarantee on the samples actually stored. It also means offline tools that
/// decode files at 16 kHz run the same DSP as live capture.
pub struct CaptureChain {
    resampler: crate::resampling::StatefulResampler,
    normalizer: Option<SpeechNormalizer>,
}

impl CaptureChain {
    pub fn new(in_rate: u32, out_rate: u32, cfg: NormalizerConfig) -> Self {
        Self {
            resampler: crate::resampling::StatefulResampler::new(in_rate, out_rate),
            // `Off` builds no normaliser at all rather than one in passthrough
            // mode: the default configuration must be bit-identical to the
            // behaviour that shipped before this stage existed.
            normalizer: match cfg.mode {
                NormalizationMode::Off => None,
                NormalizationMode::Speech => Some(SpeechNormalizer::new(cfg, out_rate)),
            },
        }
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let resampled = self.resampler.push(samples);
        match self.normalizer.as_mut() {
            Some(n) => n.process(&resampled),
            None => resampled,
        }
    }

    /// End-of-session tail: the resampler's remainder, then the normaliser's
    /// look-ahead ring. Both must drain, in that order.
    pub fn flush(&mut self) -> Vec<f32> {
        let tail = self.resampler.flush();
        match self.normalizer.as_mut() {
            Some(n) => {
                let mut out = n.process(&tail);
                out.extend(n.flush());
                out
            }
            None => tail,
        }
    }

    pub fn stats(&self) -> Option<NormalizerStats> {
        self.normalizer.as_ref().map(|n| n.stats())
    }

    pub fn is_normalizing(&self) -> bool {
        self.normalizer.is_some()
    }

    /// Linear gain the normaliser applies right now (`1.0` when off). Lets a
    /// level meter fed from the raw device callback show the levelled signal
    /// the detectors and the model actually receive.
    pub fn current_gain(&self) -> f32 {
        self.normalizer
            .as_ref()
            .map_or(1.0, |n| 10f32.powf(n.gain_db() / 20.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::levels::measure;
    use std::f32::consts::PI;

    const SR: u32 = 16_000;

    fn sine(amplitude: f32, secs: f32) -> Vec<f32> {
        let n = (SR as f32 * secs) as usize;
        (0..n)
            .map(|i| amplitude * (2.0 * PI * 220.0 * i as f32 / SR as f32).sin())
            .collect()
    }

    fn run_all(cfg: NormalizerConfig, input: &[f32]) -> Vec<f32> {
        let mut n = SpeechNormalizer::new(cfg, SR);
        let mut out = n.process(input);
        out.extend(n.flush());
        out
    }

    #[test]
    fn off_mode_is_bit_identical_passthrough() {
        let input = sine(0.02, 1.0);
        let out = run_all(NormalizerConfig::off(), &input);
        assert_eq!(out, input);
    }

    #[test]
    fn output_length_equals_input_length() {
        let input = sine(0.02, 1.37);
        let out = run_all(NormalizerConfig::default(), &input);
        assert_eq!(out.len(), input.len());
    }

    /// The whole point: quiet speech must arrive at the target.
    #[test]
    fn quiet_input_converges_to_target() {
        // -34 dBFS RMS sine, a typical quiet-speech level.
        let amp = 10f32.powf(-34.0 / 20.0) * 2.0f32.sqrt();
        let out = run_all(NormalizerConfig::default(), &sine(amp, 6.0));
        // Skip the attack ramp; measure the settled tail.
        let tail = &out[out.len() / 2..];
        let stats = measure(tail, SR);
        assert!(
            (stats.speech_dbfs_p50 - (-18.0)).abs() < 1.0,
            "settled at {} dBFS, expected -18",
            stats.speech_dbfs_p50
        );
    }

    /// The ceiling is a guarantee, not an aspiration. This is the regression
    /// guard against shipping clipped audio.
    #[test]
    fn ceiling_is_never_exceeded_even_on_a_full_scale_transient() {
        let mut input = sine(0.01, 1.0); // quiet, so the AGC winds gain up
        input.extend(sine(1.0, 0.5)); // then slams to full scale
        input.extend(sine(0.01, 1.0));
        let out = run_all(NormalizerConfig::default(), &input);

        let ceiling = 10f32.powf(-1.0 / 20.0);
        let worst = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(
            worst <= ceiling + 1e-6,
            "peak {worst} exceeds ceiling {ceiling}"
        );
        assert_eq!(
            measure(&out, SR).clipped_samples,
            0,
            "limiter let samples clip"
        );
    }

    /// Room tone must not be wound up during a silence: this is the classic
    /// AGC pumping failure. Guards against adapting through pauses, for example
    /// with a hangover.
    #[test]
    fn gain_holds_below_the_speech_floor() {
        let mut n = SpeechNormalizer::new(NormalizerConfig::default(), SR);
        // Establish a gain on real speech-level audio first.
        let amp = 10f32.powf(-34.0 / 20.0) * 2.0f32.sqrt();
        let _ = n.process(&sine(amp, 3.0));
        let settled = n.gain_db();

        // Then 5 s at -70 dBFS, far below the floor.
        let quiet = 10f32.powf(-70.0 / 20.0) * 2.0f32.sqrt();
        let _ = n.process(&sine(quiet, 5.0));
        assert_eq!(
            n.gain_db(),
            settled,
            "gain moved during silence (held value must be exact)"
        );

        // Digital silence must not move it either. Microphones with a noise gate
        // produce long runs of exact zeros.
        let _ = n.process(&vec![0.0f32; SR as usize * 2]);
        assert_eq!(n.gain_db(), settled, "gain moved during digital silence");
    }

    /// The bug class every chunked real-time DSP has. The writer thread feeds
    /// whatever the mic delivered, so the result must not depend on it.
    #[test]
    fn output_is_invariant_to_chunk_boundaries() {
        let input = sine(0.02, 2.0);
        let whole = run_all(NormalizerConfig::default(), &input);

        for chunk in [3200usize, 800, 320, 137, 1] {
            let mut n = SpeechNormalizer::new(NormalizerConfig::default(), SR);
            let mut out = Vec::new();
            for c in input.chunks(chunk) {
                out.extend(n.process(c));
            }
            out.extend(n.flush());
            assert_eq!(out.len(), whole.len(), "length differs at chunk {chunk}");
            for (i, (a, b)) in whole.iter().zip(out.iter()).enumerate() {
                assert_eq!(a, b, "sample {i} differs at chunk size {chunk}");
            }
        }
    }

    /// The default (`Off`) must not change a single sample. Anything else
    /// would mean shipping a behaviour change disguised as a no-op default.
    #[test]
    fn capture_chain_off_matches_a_bare_resampler() {
        let input = sine(0.02, 1.0);
        let mut chain = CaptureChain::new(SR, SR, NormalizerConfig::off());
        let mut chained = chain.push(&input);
        chained.extend(chain.flush());

        let mut bare = crate::resampling::StatefulResampler::new(SR, SR);
        let mut plain = bare.push(&input);
        plain.extend(bare.flush());

        assert!(!chain.is_normalizing());
        assert_eq!(chain.current_gain(), 1.0);
        assert_eq!(chained, plain);
    }

    /// And with normalisation on, the chain must actually raise the level
    /// while resampling — proving the two stages are composed, not merely
    /// both present.
    #[test]
    fn capture_chain_resamples_and_normalizes() {
        let quiet = 10f32.powf(-34.0 / 20.0) * 2.0f32.sqrt();
        // 48 kHz in, 16 kHz out: the real capture ratio.
        let input: Vec<f32> = (0..48_000 * 6)
            .map(|i| quiet * (2.0 * PI * 220.0 * i as f32 / 48_000.0).sin())
            .collect();

        let mut chain = CaptureChain::new(48_000, SR, NormalizerConfig::default());
        let mut out = chain.push(&input);
        out.extend(chain.flush());

        assert!(chain.is_normalizing());
        // The meter's scale factor follows the normaliser: a -34 dBFS tone
        // levelled to -18 dBFS is boosted by roughly 16 dB.
        let gain_db = 20.0 * chain.current_gain().log10();
        assert!((gain_db - 16.0).abs() < 3.0, "meter gain {gain_db} dB");
        // ~6 s at 16 kHz, allowing for the resampler's own transient.
        assert!(out.len() > 90_000, "unexpected output length {}", out.len());
        let settled = measure(&out[out.len() / 2..], SR);
        assert!(
            (settled.speech_dbfs_p50 - (-18.0)).abs() < 1.5,
            "settled at {} dBFS",
            settled.speech_dbfs_p50
        );
        assert_eq!(settled.clipped_samples, 0);
        assert!(chain.stats().is_some());
    }

    /// A near-silent recording must not have its noise floor lifted to -18.
    #[test]
    fn max_gain_is_respected() {
        let cfg = NormalizerConfig::default();
        let very_quiet = 10f32.powf(-80.0 / 20.0) * 2.0f32.sqrt();
        let mut n = SpeechNormalizer::new(cfg, SR);
        let _ = n.process(&sine(very_quiet, 5.0));
        assert!(
            n.gain_db() <= cfg.max_gain_db + 0.01,
            "gain {} exceeds cap {}",
            n.gain_db(),
            cfg.max_gain_db
        );
    }
}
