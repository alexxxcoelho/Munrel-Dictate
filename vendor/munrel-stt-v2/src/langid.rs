// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Spoken language identification (observation-only) over transcribe.cpp's
//! `LANGID` role (`whisper-tiny` or dedicated `LANGID` GGUF models).
//!
//! Scoring runs unrestricted across all model labels so restricting to a
//! transcription engine's supported set never inflates top-candidate scores. The
//! probability mass outside Cohere's supported set is computed explicitly from
//! the full distribution.

use crate::normalize_cohere_language;

/// One ranked language candidate returned by the language ID model.
#[derive(Debug, Clone, PartialEq)]
pub struct LangIdCandidateScore {
    pub code: String,
    pub name: String,
    pub probability: f32,
    pub logit: f32,
}

/// Full result of one unrestricted language identification pass.
#[derive(Debug, Clone, PartialEq)]
pub struct LangIdOutput {
    /// Ranked descending by probability across all model labels.
    pub candidates: Vec<LangIdCandidateScore>,
    /// Probability mass assigned to languages outside Cohere's supported set.
    pub outside_cohere_prob: f32,
    /// Inference latency in milliseconds.
    pub compute_ms: u64,
}

/// Computes the unrestricted probability mass outside Cohere's supported
/// languages (`1.0 - sum(p in COHERE_SUPPORTED_LANGUAGES)`).
pub fn outside_cohere_probability(candidates: &[LangIdCandidateScore]) -> f32 {
    let cohere_mass: f32 = candidates
        .iter()
        .filter(|candidate| normalize_cohere_language(&candidate.code).is_ok())
        .map(|candidate| candidate.probability.max(0.0))
        .sum();
    (1.0 - cohere_mass).clamp(0.0, 1.0)
}

#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
mod runtime {
    use std::path::Path;
    use std::time::Instant;

    use transcribe_cpp::{LangIdInfo, LangIdOptions, LangIdSession, Model, ModelOptions};

    use super::{outside_cohere_probability, LangIdCandidateScore, LangIdOutput};
    use crate::{
        preference, resolve_backend, resolve_transcribe_cpp_device, TranscribeCppError,
        TranscribeCppLoadOptions, SAMPLE_RATE_HZ,
    };

    /// Loaded `LANGID` model session for 16 kHz mono float32 audio.
    pub struct LangIdDetector {
        session: LangIdSession,
        info: LangIdInfo,
        backend_name: String,
    }

    impl LangIdDetector {
        /// Loads a GGUF language identification model using the shared compute
        /// device policy.
        pub fn load(model_path: impl AsRef<Path>) -> Result<Self, TranscribeCppError> {
            let model_path = model_path.as_ref();
            if !model_path.is_file() {
                return Err(TranscribeCppError::ModelNotFound(model_path.to_path_buf()));
            }
            let (prefer_gpu, device) = resolve_transcribe_cpp_device(&preference());
            let (backend, device) = resolve_backend(&TranscribeCppLoadOptions {
                prefer_gpu,
                n_threads: 0,
                device,
            });
            let model = Model::load_with(
                model_path,
                &ModelOptions {
                    backend,
                    device,
                    no_mmap: true,
                    ..ModelOptions::default()
                },
            )
            .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;
            let backend_name = model.backend();
            let info = model
                .langid_info()
                .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;
            let session = model
                .langid_session()
                .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;
            Ok(Self {
                session,
                info,
                backend_name,
            })
        }

        pub fn backend_name(&self) -> &str {
            &self.backend_name
        }

        pub fn info(&self) -> LangIdInfo {
            self.info
        }

        /// Minimum required audio duration in samples at 16 kHz.
        pub fn min_samples(&self) -> usize {
            let ms = self.info.min_audio_ms.max(500) as usize;
            ms * SAMPLE_RATE_HZ as usize / 1000
        }

        /// Maximum scored window in samples at 16 kHz.
        pub fn max_samples(&self) -> usize {
            let ms = if self.info.max_audio_ms > 0 {
                self.info.max_audio_ms as usize
            } else {
                30_000
            };
            ms * SAMPLE_RATE_HZ as usize / 1000
        }

        /// Runs unrestricted language identification over 16 kHz mono PCM.
        /// If `mono_pcm_16khz` exceeds `max_audio_ms`, only the most recent tail
        /// is scored.
        pub fn identify(
            &mut self,
            mono_pcm_16khz: &[f32],
        ) -> Result<LangIdOutput, TranscribeCppError> {
            let min = self.min_samples();
            if mono_pcm_16khz.len() < min {
                return Err(TranscribeCppError::Runtime(format!(
                    "audio too short for langid: {} samples (need at least {min})",
                    mono_pcm_16khz.len()
                )));
            }
            let max = self.max_samples();
            let window = if mono_pcm_16khz.len() > max {
                &mono_pcm_16khz[mono_pcm_16khz.len() - max..]
            } else {
                mono_pcm_16khz
            };
            let clean = finite_samples(window);
            let started = Instant::now();
            let result = self
                .session
                .run(&clean, &LangIdOptions { allowed: None })
                .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;
            let compute_ms = started.elapsed().as_millis() as u64;
            let candidates: Vec<LangIdCandidateScore> = result
                .candidates
                .into_iter()
                .map(|candidate| LangIdCandidateScore {
                    code: candidate.code,
                    name: candidate.name,
                    probability: candidate.p,
                    logit: candidate.logit,
                })
                .collect();
            let outside_cohere_prob = outside_cohere_probability(&candidates);
            Ok(LangIdOutput {
                candidates,
                outside_cohere_prob,
                compute_ms,
            })
        }
    }

    fn finite_samples(samples: &[f32]) -> std::borrow::Cow<'_, [f32]> {
        if samples.iter().all(|sample| sample.is_finite()) {
            return std::borrow::Cow::Borrowed(samples);
        }
        std::borrow::Cow::Owned(
            samples
                .iter()
                .map(|sample| if sample.is_finite() { *sample } else { 0.0 })
                .collect(),
        )
    }
}

#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub use runtime::LangIdDetector;

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(code: &str, probability: f32) -> LangIdCandidateScore {
        LangIdCandidateScore {
            code: code.to_string(),
            name: code.to_string(),
            probability,
            logit: 0.0,
        }
    }

    #[test]
    fn outside_cohere_probability_sums_non_cohere_mass() {
        let candidates = vec![
            cand("fr", 0.70),
            cand("en", 0.15),
            cand("ru", 0.10),
            cand("uk", 0.05),
        ];
        let outside = outside_cohere_probability(&candidates);
        assert!((outside - 0.15).abs() < 1e-5, "got {outside}");
    }

    #[test]
    fn outside_cohere_probability_is_high_when_speech_is_outside_cohere() {
        let candidates = vec![cand("ru", 0.82), cand("uk", 0.12), cand("pl", 0.06)];
        let outside = outside_cohere_probability(&candidates);
        assert!((outside - 0.94).abs() < 1e-5, "got {outside}");
    }

    #[test]
    fn outside_cohere_probability_clamps_floating_point_drift() {
        assert_eq!(outside_cohere_probability(&[cand("fr", 1.0001)]), 0.0);
        assert_eq!(outside_cohere_probability(&[]), 1.0);
    }
}
