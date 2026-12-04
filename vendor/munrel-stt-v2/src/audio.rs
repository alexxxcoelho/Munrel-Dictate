// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::{SampleIndex, SampleSpan, SAMPLE_RATE_HZ};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioError {
    NonFiniteSample {
        offset: usize,
    },
    OutOfBounds {
        requested: SampleSpan,
        available_end: SampleIndex,
    },
}

impl fmt::Display for AudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteSample { offset } => {
                write!(formatter, "non-finite PCM sample at {offset}")
            }
            Self::OutOfBounds {
                requested,
                available_end,
            } => write!(
                formatter,
                "requested {}..{}, but timeline ends at {available_end}",
                requested.start, requested.end
            ),
        }
    }
}

impl std::error::Error for AudioError {}

/// Exact append-only mono f32/16 kHz recording timeline.
///
/// VAD and endpoint detection only observe this storage; they cannot trim it.
#[derive(Clone, Debug, Default)]
pub struct PcmTimeline {
    samples: Vec<f32>,
}

impl PcmTimeline {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, samples: &[f32]) -> Result<SampleSpan, AudioError> {
        if let Some(offset) = samples.iter().position(|sample| !sample.is_finite()) {
            return Err(AudioError::NonFiniteSample { offset });
        }
        let start = self.end_sample();
        self.samples.extend_from_slice(samples);
        Ok(SampleSpan::new(start, self.end_sample()))
    }

    pub fn end_sample(&self) -> SampleIndex {
        self.samples.len() as SampleIndex
    }

    pub fn sample_rate_hz(&self) -> u32 {
        SAMPLE_RATE_HZ
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn samples(&self, span: SampleSpan) -> Result<&[f32], AudioError> {
        if span.end > self.end_sample() {
            return Err(AudioError::OutOfBounds {
                requested: span,
                available_end: self.end_sample(),
            });
        }
        Ok(&self.samples[span.start as usize..span.end as usize])
    }

    pub fn all(&self) -> &[f32] {
        &self.samples
    }
}
