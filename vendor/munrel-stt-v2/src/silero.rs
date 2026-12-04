// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Stateful Silero VAD v5 adapter.

use crate::{VadObservation, VoiceActivityDetector};
use ort::{session::Session, value::Tensor};
use std::{fmt, path::Path};

pub const SILERO_WINDOW_SAMPLES: usize = 512;
const CONTEXT_SAMPLES: usize = 64;
const STATE_ELEMENTS: usize = 2 * 128;

#[derive(Debug)]
pub struct SileroVadError(String);

impl fmt::Display for SileroVadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SileroVadError {}

/// One recurrent Silero state per input stream. Arbitrary PCM deltas are
/// buffered into the model's required 512-sample windows.
pub struct SileroVad {
    session: Session,
    state: Vec<f32>,
    context: [f32; CONTEXT_SAMPLES],
    pending: Vec<f32>,
    last_probability: f32,
}

impl SileroVad {
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self, SileroVadError> {
        let model_path = model_path.as_ref();
        if !model_path.is_file() {
            return Err(SileroVadError(format!(
                "Silero VAD model not found: {}",
                model_path.display()
            )));
        }
        let session = (|| -> Result<Session, ort::Error> {
            let environment = munrel_ort_env::environment()?;
            let mut builder = Session::builder(environment)?.with_intra_threads(1)?;
            builder.commit_from_file(model_path)
        })()
        .map_err(|error| SileroVadError(format!("failed to load Silero VAD: {error}")))?;
        Ok(Self {
            session,
            state: vec![0.0; STATE_ELEMENTS],
            context: [0.0; CONTEXT_SAMPLES],
            pending: Vec::with_capacity(SILERO_WINDOW_SAMPLES),
            last_probability: 0.0,
        })
    }

    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.pending.clear();
        self.last_probability = 0.0;
    }

    fn process_delta(&mut self, samples: &[f32]) -> f32 {
        self.pending.extend_from_slice(samples);
        let mut probabilities = Vec::new();
        while self.pending.len() >= SILERO_WINDOW_SAMPLES {
            let window = self.pending[..SILERO_WINDOW_SAMPLES].to_vec();
            self.pending.drain(..SILERO_WINDOW_SAMPLES);
            match self.run_window(&window) {
                Ok(probability) => {
                    self.last_probability = probability;
                    probabilities.push(probability);
                }
                Err(_) => probabilities.push(self.last_probability),
            }
        }
        if probabilities.is_empty() {
            self.last_probability
        } else {
            probabilities.iter().sum::<f32>() / probabilities.len() as f32
        }
    }

    fn run_window(&mut self, window: &[f32]) -> Result<f32, SileroVadError> {
        let mut input = Vec::with_capacity(CONTEXT_SAMPLES + SILERO_WINDOW_SAMPLES);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(&window[..window.len().min(SILERO_WINDOW_SAMPLES)]);
        input.resize(CONTEXT_SAMPLES + SILERO_WINDOW_SAMPLES, 0.0);
        let context_start = input.len() - CONTEXT_SAMPLES;
        self.context.copy_from_slice(&input[context_start..]);

        let input = Tensor::from_array(([1usize, input.len()], input))
            .map_err(|error| SileroVadError(format!("Silero input tensor: {error}")))?;
        let state = Tensor::from_array(([2usize, 1, 128], self.state.clone()))
            .map_err(|error| SileroVadError(format!("Silero state tensor: {error}")))?;
        let sample_rate = Tensor::from_array(((), vec![16_000_i64]))
            .map_err(|error| SileroVadError(format!("Silero sample-rate tensor: {error}")))?;
        let outputs = self
            .session
            .run(ort::inputs![
                "input" => input,
                "state" => state,
                "sr" => sample_rate,
            ])
            .map_err(|error| SileroVadError(format!("Silero inference: {error}")))?;

        let (_, probabilities) = outputs["output"]
            .try_extract_tensor::<f32>()
            .map_err(|error| SileroVadError(format!("Silero output: {error}")))?;
        let probability = *probabilities
            .first()
            .ok_or_else(|| SileroVadError("Silero returned no probability".to_owned()))?;
        let (_, next_state) = outputs["stateN"]
            .try_extract_tensor::<f32>()
            .map_err(|error| SileroVadError(format!("Silero state output: {error}")))?;
        if next_state.len() != STATE_ELEMENTS {
            return Err(SileroVadError(format!(
                "Silero returned {} state values; expected {STATE_ELEMENTS}",
                next_state.len()
            )));
        }
        self.state.copy_from_slice(next_state);
        Ok(probability.clamp(0.0, 1.0))
    }
}

impl VoiceActivityDetector for SileroVad {
    fn observe(&mut self, mono_pcm_16khz: &[f32]) -> VadObservation {
        let rms = if mono_pcm_16khz.is_empty() {
            0.0
        } else {
            (mono_pcm_16khz
                .iter()
                .map(|sample| sample * sample)
                .sum::<f32>()
                / mono_pcm_16khz.len() as f32)
                .sqrt()
        };
        VadObservation {
            speech_probability: self.process_delta(mono_pcm_16khz),
            rms,
        }
    }
}
