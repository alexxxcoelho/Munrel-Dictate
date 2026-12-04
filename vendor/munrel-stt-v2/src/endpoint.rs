// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::{SampleIndex, SampleSpan, SAMPLE_RATE_HZ};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VadObservation {
    pub speech_probability: f32,
    pub rms: f32,
}

pub trait VoiceActivityDetector {
    fn observe(&mut self, mono_pcm_16khz: &[f32]) -> VadObservation;
}

/// Dependency-free baseline detector for contract tests and diagnostics.
/// Production neural VADs implement the same observation-only trait.
#[derive(Clone, Copy, Debug)]
pub struct EnergyVad {
    pub reference_rms: f32,
}

impl VoiceActivityDetector for EnergyVad {
    fn observe(&mut self, mono_pcm_16khz: &[f32]) -> VadObservation {
        if mono_pcm_16khz.is_empty() || self.reference_rms <= 0.0 {
            return VadObservation {
                speech_probability: 0.0,
                rms: 0.0,
            };
        }
        let rms = (mono_pcm_16khz
            .iter()
            .map(|sample| sample * sample)
            .sum::<f32>()
            / mono_pcm_16khz.len() as f32)
            .sqrt();
        VadObservation {
            speech_probability: (rms / self.reference_rms).clamp(0.0, 1.0),
            rms,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EndpointConfig {
    pub speech_onset_probability: f32,
    /// Lower than onset: hysteresis prevents tiny within-word energy gaps from closing speech.
    pub speech_continue_probability: f32,
    pub pre_roll_samples: SampleIndex,
    pub post_roll_samples: SampleIndex,
    pub silence_to_endpoint_samples: SampleIndex,
    /// Minimum retained utterance before silence may finalize it.
    pub min_segment_samples: SampleIndex,
    /// Hard maximum duration of one open utterance. Continuous speech is cut
    /// at the first frame boundary reaching this limit.
    pub max_segment_samples: SampleIndex,
    /// Energy is only a fallback boundary after `max_segment_samples`; it
    /// never gates normal speech onset or continuation.
    pub soft_max_rms: f32,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            speech_onset_probability: 0.55,
            speech_continue_probability: 0.35,
            pre_roll_samples: SAMPLE_RATE_HZ as u64 / 4,
            post_roll_samples: SAMPLE_RATE_HZ as u64 * 2 / 5,
            silence_to_endpoint_samples: SAMPLE_RATE_HZ as u64 * 3 / 5,
            min_segment_samples: SAMPLE_RATE_HZ as u64 * 3,
            max_segment_samples: SAMPLE_RATE_HZ as u64 * 30,
            soft_max_rms: 0.004,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointReason {
    Silence,
    MaximumDuration,
    ExplicitStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointSignal {
    pub retained_audio: SampleSpan,
    /// Samples whose VAD probability crossed the active speech threshold.
    pub speech_samples: SampleIndex,
    pub at_sample: SampleIndex,
    pub reason: EndpointReason,
}

/// Produces padded speech boundaries while never owning or mutating the PCM timeline.
pub struct EndpointTracker<V> {
    vad: V,
    config: EndpointConfig,
    speech_start: Option<SampleIndex>,
    last_speech_end: SampleIndex,
    speech_samples: SampleIndex,
}

impl<V> EndpointTracker<V> {
    pub fn new(vad: V, config: EndpointConfig) -> Self {
        assert!(
            config.speech_continue_probability <= config.speech_onset_probability,
            "continue threshold must not exceed onset threshold"
        );
        assert!(
            config.max_segment_samples >= config.min_segment_samples,
            "maximum segment duration must not be below its minimum"
        );
        Self {
            vad,
            config,
            speech_start: None,
            last_speech_end: 0,
            speech_samples: 0,
        }
    }
}

impl<V: VoiceActivityDetector> EndpointTracker<V> {
    /// Exact audio currently belonging to the open utterance.
    ///
    /// A batch decoder may repeatedly decode this span for a replaceable live
    /// preview. Nothing in the span is permanent until `observe` returns an
    /// endpoint or `finish` flushes it at Stop.
    pub fn active_retained_audio(&self, available_end: SampleIndex) -> Option<SampleSpan> {
        self.speech_start
            .map(|speech_start| SampleSpan::new(speech_start, available_end))
    }

    /// True from the onset frame of an utterance until its endpoint closes
    /// it — a caller can diff this across calls to detect speech RESUMING,
    /// without waiting for the segment to close.
    pub fn is_speech_active(&self) -> bool {
        self.speech_start.is_some()
    }

    /// The caller appends this exact frame to `PcmTimeline` before observation.
    pub fn observe(&mut self, frame: SampleSpan, mono_pcm: &[f32]) -> Option<EndpointSignal> {
        if frame.len() != mono_pcm.len() as u64 {
            return None;
        }
        let observation = self.vad.observe(mono_pcm);
        let probability = observation.speech_probability;
        let threshold = if self.speech_start.is_some() {
            self.config.speech_continue_probability
        } else {
            self.config.speech_onset_probability
        };
        if probability >= threshold {
            let speech_start = *self
                .speech_start
                .get_or_insert(frame.start.saturating_sub(self.config.pre_roll_samples));
            self.last_speech_end = frame.end;
            self.speech_samples = self.speech_samples.saturating_add(frame.len());
            if frame.end.saturating_sub(speech_start) >= self.config.max_segment_samples {
                self.speech_start = None;
                let speech_samples = std::mem::take(&mut self.speech_samples);
                return Some(EndpointSignal {
                    retained_audio: SampleSpan::new(speech_start, frame.end),
                    speech_samples,
                    at_sample: frame.end,
                    reason: EndpointReason::MaximumDuration,
                });
            }
            return None;
        }

        let speech_start = self.speech_start?;
        let retained_duration = frame.end.saturating_sub(speech_start);
        let full_silence_observed = frame.end.saturating_sub(self.last_speech_end)
            >= self.config.silence_to_endpoint_samples;
        let soft_max_reached = retained_duration >= self.config.max_segment_samples
            && observation.rms <= self.config.soft_max_rms;
        if !full_silence_observed && !soft_max_reached {
            return None;
        }
        let endpoint_at = self
            .last_speech_end
            .saturating_add(self.config.post_roll_samples)
            .min(frame.end);
        if endpoint_at.saturating_sub(speech_start) < self.config.min_segment_samples {
            return None;
        }
        self.speech_start = None;
        let speech_samples = std::mem::take(&mut self.speech_samples);
        Some(EndpointSignal {
            retained_audio: SampleSpan::new(speech_start, endpoint_at),
            speech_samples,
            at_sample: endpoint_at,
            reason: EndpointReason::Silence,
        })
    }

    /// Stop bypasses the silence duration and flushes the open speech region immediately.
    pub fn finish(&mut self, available_end: SampleIndex) -> Option<EndpointSignal> {
        self.speech_start.take().map(|speech_start| {
            let speech_samples = std::mem::take(&mut self.speech_samples);
            let retained_end = self
                .last_speech_end
                .saturating_add(self.config.post_roll_samples)
                .min(available_end)
                .max(speech_start);
            EndpointSignal {
                retained_audio: SampleSpan::new(speech_start, retained_end),
                speech_samples,
                at_sample: available_end,
                reason: EndpointReason::ExplicitStop,
            }
        })
    }
}
