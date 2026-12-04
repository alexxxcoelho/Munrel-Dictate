// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Live level tap: a lock-free RMS / peak meter fed from an audio callback and
//! read by a slow poller (about 16 Hz).
//!
//! Why a tap and not the existing level atomic: the callback only kept the
//! RMS of its LAST buffer, scaled by 5 and clamped. That is fine for a
//! visualiser but loses short peaks between two polls and cannot tell a dead
//! microphone from a quiet one. The tap keeps the RMS of the last buffer and
//! the PEAK of every buffer since the previous read, in raw linear units
//! (`0.0..=1.0` full scale), so a consumer can compute dBFS or decide
//! "nothing but silence" with an honest threshold.
//!
//! Real-time safe: `push` is a loop over the buffer plus two atomic
//! operations, no allocation, no lock.

use std::sync::atomic::{AtomicU32, Ordering};

use serde::Serialize;

use crate::levels::to_dbfs;

/// One reading of a [`LevelTap`], linear full scale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct LevelReading {
    /// RMS of the most recent buffer.
    pub rms: f32,
    /// Largest absolute sample since the previous [`LevelTap::take`].
    pub peak: f32,
}

impl LevelReading {
    /// RMS in dBFS (floored, see [`to_dbfs`]).
    pub fn rms_dbfs(&self) -> f32 {
        to_dbfs(self.rms)
    }

    /// Peak in dBFS (floored, see [`to_dbfs`]).
    pub fn peak_dbfs(&self) -> f32 {
        to_dbfs(self.peak)
    }
}

/// Lock-free level meter. Share it as `Arc<LevelTap>`.
#[derive(Debug, Default)]
pub struct LevelTap {
    rms_bits: AtomicU32,
    peak_bits: AtomicU32,
}

impl LevelTap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Measure one callback buffer of mono samples. Non-finite samples are
    /// ignored; an empty buffer changes nothing.
    pub fn push(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        for &sample in samples {
            if !sample.is_finite() {
                continue;
            }
            sum_sq += sample * sample;
            peak = peak.max(sample.abs());
        }
        let rms = (sum_sq / samples.len() as f32).sqrt();
        let rms = if rms.is_finite() { rms } else { 0.0 };
        self.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        // Non-negative finite floats order like their bit patterns, so an
        // integer `fetch_max` is a float max.
        self.peak_bits.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }

    /// Back to silence (the capture is paused or stopped).
    pub fn reset(&self) {
        self.rms_bits.store(0, Ordering::Relaxed);
        self.peak_bits.store(0, Ordering::Relaxed);
    }

    /// Read the meter: the latest RMS, and the peak since the last `take`
    /// (which restarts the peak).
    pub fn take(&self) -> LevelReading {
        LevelReading {
            rms: f32::from_bits(self.rms_bits.load(Ordering::Relaxed)),
            peak: f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed)),
        }
    }
}

/// Payload of a level event sent to the host UI: the microphone and the system
/// audio, linear full scale, rounded so the stream stays small.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct LevelFrame {
    pub mic_rms: f32,
    pub mic_peak: f32,
    pub system_rms: f32,
    pub system_peak: f32,
    /// The take captures a microphone (false for a system-audio-only take,
    /// where a silent microphone is expected).
    pub mic_active: bool,
    /// The take captures the system audio.
    pub system_active: bool,
}

fn round4(value: f32) -> f32 {
    if value.is_finite() {
        (value.clamp(0.0, 1.0) * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}

impl LevelFrame {
    pub fn from_readings(
        mic: LevelReading,
        system: LevelReading,
        mic_active: bool,
        system_active: bool,
    ) -> Self {
        Self {
            mic_rms: round4(mic.rms),
            mic_peak: round4(mic.peak),
            system_rms: round4(system.rms),
            system_peak: round4(system.peak),
            mic_active,
            system_active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_and_peak_of_a_square_wave() {
        let tap = LevelTap::new();
        tap.push(&[0.5, -0.5, 0.5, -0.5]);
        let reading = tap.take();
        assert!((reading.rms - 0.5).abs() < 1e-6);
        assert!((reading.peak - 0.5).abs() < 1e-6);
    }

    #[test]
    fn peak_keeps_the_largest_buffer_until_taken() {
        let tap = LevelTap::new();
        tap.push(&[0.9, 0.0, 0.0, 0.0]);
        tap.push(&[0.1, 0.1, 0.1, 0.1]);
        let reading = tap.take();
        assert!((reading.peak - 0.9).abs() < 1e-6, "peak {}", reading.peak);
        // RMS is the latest buffer only.
        assert!((reading.rms - 0.1).abs() < 1e-6, "rms {}", reading.rms);
        // The peak restarts, the RMS stays.
        let next = tap.take();
        assert_eq!(next.peak, 0.0);
        assert!((next.rms - 0.1).abs() < 1e-6);
    }

    #[test]
    fn reset_and_empty_input() {
        let tap = LevelTap::new();
        tap.push(&[0.3, 0.3]);
        tap.push(&[]);
        assert!(tap.take().rms > 0.0);
        tap.push(&[0.3, 0.3]);
        tap.reset();
        assert_eq!(tap.take(), LevelReading::default());
    }

    #[test]
    fn non_finite_samples_are_ignored() {
        let tap = LevelTap::new();
        tap.push(&[f32::NAN, f32::INFINITY, 0.2, -0.2]);
        let reading = tap.take();
        assert!(reading.rms.is_finite() && reading.peak.is_finite());
        assert!((reading.peak - 0.2).abs() < 1e-6);
        tap.push(&[f32::NAN, f32::NAN]);
        assert_eq!(tap.take().rms, 0.0);
    }

    #[test]
    fn dbfs_of_half_scale_is_about_minus_six() {
        let reading = LevelReading {
            rms: 0.5,
            peak: 0.5,
        };
        assert!((reading.rms_dbfs() + 6.02).abs() < 0.05);
        assert!((reading.peak_dbfs() + 6.02).abs() < 0.05);
        assert!(LevelReading::default().peak_dbfs() < -100.0);
    }

    #[test]
    fn frame_is_rounded_and_clamped() {
        let frame = LevelFrame::from_readings(
            LevelReading {
                rms: 0.123_456,
                peak: 1.7,
            },
            LevelReading {
                rms: f32::NAN,
                peak: -0.2,
            },
            true,
            false,
        );
        assert_eq!(frame.mic_rms, 0.1235);
        assert_eq!(frame.mic_peak, 1.0);
        assert_eq!(frame.system_rms, 0.0);
        assert_eq!(frame.system_peak, 0.0);
        assert!(frame.mic_active && !frame.system_active);
    }
}
