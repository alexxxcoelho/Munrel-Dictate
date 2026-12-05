// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio resampling — stateful sinc resampler for the capture path.
//!
//! Earlier capture code used per-chunk LINEAR interpolation with no state
//! between chunks, which had two defects: no anti-aliasing filter, so 48→16 kHz
//! folded everything above 8 kHz into Whisper's useful band; and per-chunk
//! `ceil()` restarts caused a phase discontinuity at every 50 ms drain boundary
//! plus cumulative drift.
//!
//! [`StatefulResampler`] wraps `rubato`'s windowed-sinc resampler
//! (anti-aliased) and keeps its filter state across chunks: the writer
//! thread owns one instance per source for the whole session and feeds it
//! whatever chunk sizes the mic delivers.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

/// Fixed input block the inner sinc resampler consumes per `process` call.
/// Drained mic chunks (~50 ms ≈ 2 400 frames @48 kHz) are staged and cut
/// into blocks of this size; the remainder waits for the next drain.
const BLOCK_FRAMES: usize = 1024;

/// Streaming resampler: feed arbitrary-size mono chunks, get resampled
/// output; call [`Self::flush`] once at end-of-session for the tail.
pub struct StatefulResampler {
    /// None when input rate == output rate (pure passthrough).
    inner: Option<Async<f32>>,
    stage: Vec<f32>,
}

impl StatefulResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        if in_rate == out_rate {
            return Self {
                inner: None,
                stage: Vec::new(),
            };
        }
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: Some(0.95),
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let inner = Async::<f32>::new_sinc(
            out_rate as f64 / in_rate as f64,
            1.0,
            &params,
            BLOCK_FRAMES,
            1,
            FixedAsync::Input,
        )
        .expect("valid sinc resampler parameters");
        Self {
            inner: Some(inner),
            stage: Vec::new(),
        }
    }

    /// Feed a chunk; returns whatever full blocks produced. Output for the
    /// staged remainder arrives with the next chunk or at [`Self::flush`].
    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let Some(inner) = self.inner.as_mut() else {
            return samples.to_vec();
        };
        self.stage.extend_from_slice(samples);

        let mut out = Vec::new();
        while self.stage.len() >= BLOCK_FRAMES {
            let block: Vec<f32> = self.stage.drain(..BLOCK_FRAMES).collect();
            let input = InterleavedSlice::new(&block, 1, BLOCK_FRAMES)
                .expect("block holds BLOCK_FRAMES mono frames");
            match inner.process(&input, None) {
                Ok(frames) => out.extend(frames.take_data()),
                Err(e) => {
                    // A processing error would repeat every block; log once
                    // per call and drop this block rather than looping.
                    tracing::error!("Resampler process failed: {e}");
                }
            }
        }
        out
    }

    /// Drain the staged remainder (end of session). The resampler pads the
    /// last partial block internally.
    pub fn flush(&mut self) -> Vec<f32> {
        let Some(inner) = self.inner.as_mut() else {
            return Vec::new();
        };
        if self.stage.is_empty() {
            return Vec::new();
        }
        let remainder: Vec<f32> = std::mem::take(&mut self.stage);
        let input = InterleavedSlice::new(&remainder, 1, remainder.len())
            .expect("remainder holds its own length in mono frames");
        let indexing = Indexing::new().partial_len(remainder.len());
        match inner.process(&input, Some(&indexing)) {
            Ok(frames) => frames.take_data(),
            Err(e) => {
                tracing::error!("Resampler flush failed: {e}");
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn passthrough_when_rates_match() {
        let mut r = StatefulResampler::new(16_000, 16_000);
        let input = sine(440.0, 16_000, 0.1);
        let out = r.push(&input);
        assert_eq!(out, input);
        assert!(r.flush().is_empty());
    }

    #[test]
    fn downsample_48k_to_16k_length_and_sanity() {
        let mut r = StatefulResampler::new(48_000, 16_000);
        let input = sine(440.0, 48_000, 1.0);
        // Feed in irregular chunk sizes like real mic drains.
        let mut out = Vec::new();
        for chunk in input.chunks(2_347) {
            out.extend(r.push(chunk));
        }
        out.extend(r.flush());
        // ~1s at 16 kHz, modulo filter delay/padding.
        let expected = 16_000f32;
        assert!(
            (out.len() as f32 - expected).abs() < 1_600.0,
            "expected ~{expected} samples, got {}",
            out.len()
        );
        assert!(out.iter().all(|s| s.is_finite()));
        // A 440 Hz tone survives: significant energy in the output.
        let rms = (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).sqrt();
        assert!(rms > 0.2, "tone energy lost, rms={rms}");
    }

    #[test]
    fn chunk_boundaries_do_not_click() {
        // A stateless linear resampler restarts phase at every chunk boundary.
        // With state kept, a pure tone fed in tiny chunks must not contain
        // sample-to-sample jumps larger than the tone's own max slope.
        let mut r = StatefulResampler::new(48_000, 16_000);
        let input = sine(440.0, 48_000, 0.5);
        let mut out = Vec::new();
        for chunk in input.chunks(160) {
            out.extend(r.push(chunk));
        }
        out.extend(r.flush());
        // Max slope of 0.5-amplitude 440 Hz at 16 kHz ≈ 2π·440/16000·0.5 ≈ 0.086.
        let max_jump = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_jump < 0.2,
            "discontinuity between chunks: max jump {max_jump}"
        );
    }

    #[test]
    fn upsample_16k_to_24k() {
        // Generic upsampling case (no current engine consumes 24 kHz).
        let mut r = StatefulResampler::new(16_000, 24_000);
        let input = sine(300.0, 16_000, 0.5);
        let mut out = Vec::new();
        for chunk in input.chunks(800) {
            out.extend(r.push(chunk));
        }
        out.extend(r.flush());
        assert!((out.len() as i64 - 12_000).unsigned_abs() < 1_200);
    }
}
