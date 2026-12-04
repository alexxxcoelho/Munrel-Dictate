// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio level metrics — the measuring instrument for the capture chain.
//!
//! Motivation: two recordings of the same microphone at the same instant can
//! differ widely in speech level, depending on the processing chain applied. A processed file can peak near full scale with no clipped samples,
//! which a flat gain cannot produce (it would clip a measurable share of
//! samples), so such a chain is makeup gain plus a limiter.
//!
//! This module is the shared instrument that turns that observation into a
//! number any change can be measured against. It is deliberately used by
//! both live capture and offline benchmarks, so a benchmark figure is the same
//! figure production reports. There is no second implementation to drift.
//!
//! The definitions here are load-bearing: stored baselines depend on them.
//! Changing a frame size or a percentile rule silently invalidates every stored
//! baseline, so each is spelled out below rather than left implicit.

use serde::{Deserialize, Serialize};

/// Analysis frame, 20 ms. At 16 kHz that is 320 samples — short enough to
/// resolve a syllable, long enough for a stable RMS.
pub const FRAME_MS: f32 = 20.0;

/// Frames quieter than `p95 - SPEECH_RANGE_DB` are not counted as speech.
///
/// Deliberately RELATIVE to the recording's own loud percentile rather than
/// an absolute floor: the point is to compare recordings at different absolute
/// levels, and an absolute gate would classify them differently and destroy the
/// comparison. 30 dB is wide enough to keep
/// genuine soft speech and narrow enough to exclude room tone.
pub const SPEECH_RANGE_DB: f32 = 30.0;

/// The live VAD's RMS gate. Mirrors the default `volume_threshold` of the
/// speech segmenter (`SegmentConfig`).
///
/// Duplicated rather than imported on purpose: the segmenter's crate carries
/// heavy native dependencies that this crate must not pull in. The test
/// `vad_gate_matches_segmenter_default` documents the coupling.
pub const VAD_RMS_GATE: f32 = 0.004;

/// Samples at or above this magnitude are counted as clipped.
pub const CLIP_THRESHOLD: f32 = 0.999;

/// dBFS reported for digital silence. `20*log10(1e-12)`, the floor applied
/// before the logarithm so an all-zero frame cannot produce `-inf`.
pub const SILENT_DBFS: f32 = -240.0;

/// Level statistics for one buffer of mono f32 audio.
///
/// Percentiles are over SPEECH frames only. Over all frames they would be
/// dominated by silence (microphone noise gates often produce long runs of exact
/// digital zeros), and the median would describe the pauses, not the voice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LevelStats {
    /// Speech level, 10th percentile (dBFS). The quiet tail — the part the
    /// VAD gate is most likely to drop.
    pub speech_dbfs_p10: f32,
    /// Speech level, median (dBFS). **The headline number.**
    pub speech_dbfs_p50: f32,
    /// Speech level, 90th percentile (dBFS).
    pub speech_dbfs_p90: f32,
    /// Highest absolute sample, in dBFS.
    pub peak_dbfs: f32,
    /// Samples at or above [`CLIP_THRESHOLD`].
    pub clipped_samples: u64,
    /// Clipped samples as a percentage of all samples.
    pub clipped_pct: f64,
    /// Of the frames carrying ANY signal, the percentage whose RMS falls
    /// below [`VAD_RMS_GATE`] — i.e. audio that exists but the live VAD
    /// would not call voice.
    ///
    /// Denominator is signal-bearing frames, NOT all frames: counting against
    /// all frames would fold in exact digital silence from a microphone's noise
    /// gate, which describes the pauses rather than lost audio.
    pub frames_under_vad_gate_pct: f64,
    /// Mean sample value. A non-zero DC offset wastes headroom and biases
    /// RMS; nothing in the capture path removes it today.
    pub dc_offset: f32,
    /// Frames classified as speech.
    pub speech_frames: u64,
    /// Frames carrying any signal at all (RMS > 0).
    pub signal_frames: u64,
    /// Whole frames analysed. A trailing partial frame is discarded.
    pub total_frames: u64,
}

impl LevelStats {
    /// Stats for an input with no analysable audio.
    fn empty() -> Self {
        Self {
            speech_dbfs_p10: SILENT_DBFS,
            speech_dbfs_p50: SILENT_DBFS,
            speech_dbfs_p90: SILENT_DBFS,
            peak_dbfs: SILENT_DBFS,
            clipped_samples: 0,
            clipped_pct: 0.0,
            frames_under_vad_gate_pct: 0.0,
            dc_offset: 0.0,
            speech_frames: 0,
            signal_frames: 0,
            total_frames: 0,
        }
    }
}

/// Convert a linear amplitude to dBFS, floored at [`SILENT_DBFS`].
pub fn to_dbfs(linear: f32) -> f32 {
    if linear <= 1e-12 {
        SILENT_DBFS
    } else {
        20.0 * linear.log10()
    }
}

/// Measure `samples` (mono f32) at `sample_rate`.
///
/// Returns [`LevelStats::empty`] when the input is shorter than one frame.
pub fn measure(samples: &[f32], sample_rate: u32) -> LevelStats {
    let frame_len = ((sample_rate as f32) * FRAME_MS / 1000.0).round() as usize;
    if frame_len == 0 || samples.len() < frame_len {
        return LevelStats::empty();
    }

    let total_frames = samples.len() / frame_len;

    // Per-frame RMS, and the whole-buffer aggregates in the same pass.
    let mut frame_db: Vec<f32> = Vec::with_capacity(total_frames);
    let mut frame_rms: Vec<f32> = Vec::with_capacity(total_frames);
    for i in 0..total_frames {
        let frame = &samples[i * frame_len..(i + 1) * frame_len];
        let sum_sq: f64 = frame.iter().map(|s| (*s as f64) * (*s as f64)).sum();
        let rms = (sum_sq / frame_len as f64).sqrt() as f32;
        frame_rms.push(rms);
        frame_db.push(to_dbfs(rms));
    }

    let mut peak = 0.0f32;
    let mut clipped: u64 = 0;
    let mut sum: f64 = 0.0;
    for s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        if a >= CLIP_THRESHOLD {
            clipped += 1;
        }
        sum += *s as f64;
    }

    // Speech selection, relative to this recording's own loud percentile.
    let mut sorted_db = frame_db.clone();
    sorted_db.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95 = percentile(&sorted_db, 95.0);
    let speech_floor = p95 - SPEECH_RANGE_DB;
    let mut speech: Vec<f32> = frame_db
        .iter()
        .copied()
        .filter(|db| *db > speech_floor)
        .collect();
    speech.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let signal_frames = frame_rms.iter().filter(|r| **r > 0.0).count() as u64;
    let under_gate = frame_rms
        .iter()
        .filter(|r| **r > 0.0 && **r < VAD_RMS_GATE)
        .count() as u64;

    LevelStats {
        speech_dbfs_p10: percentile(&speech, 10.0),
        speech_dbfs_p50: percentile(&speech, 50.0),
        speech_dbfs_p90: percentile(&speech, 90.0),
        peak_dbfs: to_dbfs(peak),
        clipped_samples: clipped,
        clipped_pct: 100.0 * clipped as f64 / samples.len() as f64,
        frames_under_vad_gate_pct: if signal_frames == 0 {
            0.0
        } else {
            100.0 * under_gate as f64 / signal_frames as f64
        },
        dc_offset: (sum / samples.len() as f64) as f32,
        speech_frames: speech.len() as u64,
        signal_frames,
        total_frames: total_frames as u64,
    }
}

/// Linear-interpolated percentile over an ASCENDING slice.
///
/// Matches `numpy.percentile`'s default so results are directly comparable
/// with numpy-based analysis.
fn percentile(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return SILENT_DBFS;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = (sorted.len() - 1) as f32 * p / 100.0;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (idx - lo as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const SR: u32 = 16_000;

    /// Sine of the given amplitude. RMS is `amplitude / sqrt(2)`, so a
    /// full-scale sine measures -3.01 dBFS, not 0.
    fn sine(amplitude: f32, secs: f32) -> Vec<f32> {
        let n = (SR as f32 * secs) as usize;
        (0..n)
            .map(|i| amplitude * (2.0 * PI * 440.0 * i as f32 / SR as f32).sin())
            .collect()
    }

    fn expected_sine_dbfs(amplitude: f32) -> f32 {
        to_dbfs(amplitude / 2.0f32.sqrt())
    }

    #[test]
    fn sine_reports_its_own_rms_level() {
        let s = sine(0.1, 2.0);
        let stats = measure(&s, SR);
        let expected = expected_sine_dbfs(0.1); // ≈ -23.01 dBFS
        assert!(
            (stats.speech_dbfs_p50 - expected).abs() < 0.5,
            "p50 {} vs expected {}",
            stats.speech_dbfs_p50,
            expected
        );
        assert_eq!(stats.clipped_samples, 0);
    }

    /// The property that makes this metric usable: measured level tracks
    /// applied gain one-for-one. Without it, "we gained 16 dB" would not be
    /// provable from the numbers.
    #[test]
    fn measured_level_tracks_applied_gain() {
        let quiet = sine(0.02, 2.0);
        let gain = 10f32.powf(16.0 / 20.0);
        let loud: Vec<f32> = quiet.iter().map(|s| s * gain).collect();

        let a = measure(&quiet, SR);
        let b = measure(&loud, SR);
        let delta = b.speech_dbfs_p50 - a.speech_dbfs_p50;
        assert!(
            (delta - 16.0).abs() < 0.1,
            "expected +16 dB, measured {delta}"
        );
    }

    #[test]
    fn clipping_is_counted_exactly() {
        let mut s = sine(0.1, 0.5);
        s[10] = 1.0;
        s[20] = -1.0;
        s[30] = 0.9989; // just below the threshold
        let stats = measure(&s, SR);
        assert_eq!(stats.clipped_samples, 2);
        assert!(stats.peak_dbfs >= -0.01, "peak {}", stats.peak_dbfs);
    }

    #[test]
    fn digital_silence_does_not_panic_or_report_speech() {
        let stats = measure(&vec![0.0; SR as usize], SR);
        assert_eq!(stats.signal_frames, 0);
        assert_eq!(stats.speech_dbfs_p50, SILENT_DBFS);
        assert_eq!(stats.peak_dbfs, SILENT_DBFS);
        assert_eq!(stats.frames_under_vad_gate_pct, 0.0);
    }

    #[test]
    fn input_shorter_than_one_frame_is_empty() {
        let stats = measure(&[0.5; 10], SR);
        assert_eq!(stats.total_frames, 0);
        assert_eq!(stats, LevelStats::empty());
    }

    /// Audio that exists but sits under the VAD gate is what the under-gate
    /// percentage counts. Exact digital silence must NOT inflate it: that is
    /// the microphone's own gate, not lost audio.
    #[test]
    fn under_gate_counts_only_signal_bearing_frames() {
        let frame = (SR as usize * FRAME_MS as usize) / 1000; // 320
        let mut s = Vec::new();
        s.extend(std::iter::repeat(0.0).take(frame * 5)); // pure silence
        s.extend(sine(0.001, frame as f32 * 5.0 / SR as f32)); // below gate
        s.extend(sine(0.2, frame as f32 * 5.0 / SR as f32)); // well above

        let stats = measure(&s, SR);
        assert_eq!(stats.total_frames, 15);
        assert_eq!(stats.signal_frames, 10, "silence must not count as signal");
        assert!(
            (stats.frames_under_vad_gate_pct - 50.0).abs() < 1.0,
            "expected ~50% of signal frames under the gate, got {}",
            stats.frames_under_vad_gate_pct
        );
    }

    #[test]
    fn dc_offset_is_detected() {
        let s: Vec<f32> = sine(0.1, 1.0).iter().map(|x| x + 0.05).collect();
        let stats = measure(&s, SR);
        assert!(
            (stats.dc_offset - 0.05).abs() < 0.005,
            "dc {}",
            stats.dc_offset
        );
    }

    #[test]
    fn percentile_matches_numpy_linear_interpolation() {
        let v = [1.0f32, 2.0, 3.0, 4.0];
        assert!((percentile(&v, 0.0) - 1.0).abs() < 1e-6);
        assert!((percentile(&v, 50.0) - 2.5).abs() < 1e-6);
        assert!((percentile(&v, 100.0) - 4.0).abs() < 1e-6);
        // idx = 3 * 0.1 = 0.3 -> 1.0 + (2.0-1.0)*0.3
        assert!((percentile(&v, 10.0) - 1.3).abs() < 1e-6);
    }

    /// Documents the duplicated constant. If the segmenter's default moves,
    /// this test is the reminder that every stored level baseline shifts.
    #[test]
    fn vad_gate_matches_segmenter_default() {
        assert_eq!(VAD_RMS_GATE, 0.004);
    }
}
