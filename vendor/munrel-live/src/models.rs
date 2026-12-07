// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Where the speech models are, and how an installed model becomes an engine.
//!
//! Where the speech models are, and how an installed model becomes an engine.
//!
//! Downloading a missing model is not done here: installing models is
//! `munrel-model-install`'s job (`ModelService::ensure_installed_at`), and the
//! host calls it from its own downloads screen.

use std::path::PathBuf;

use munrel_model_install::builtin::{
    SILERO_VAD_FILE_NAME, SILERO_VAD_MIN_BYTES, WHISPER_TINY_LANGID_FILE_NAME,
    WHISPER_TINY_LANGID_MIN_BYTES,
};
use munrel_model_install::munrel_models::ModelKind;
use munrel_model_install::{ModelRoots, ModelService};

use crate::engine::family::ModelFamily;
use crate::engine::UnifiedSttEngine;
use crate::error::LiveError;

/// `~/.munrel/models/stt/silero_vad.onnx`, when the file is complete.
pub fn silero_vad_model_path() -> Option<PathBuf> {
    complete(stt_dir().join(SILERO_VAD_FILE_NAME), SILERO_VAD_MIN_BYTES)
}

/// `~/.munrel/models/stt/whisper-tiny-Q8_0.gguf`, when the file is complete.
pub fn langid_model_path() -> Option<PathBuf> {
    complete(
        stt_dir().join(WHISPER_TINY_LANGID_FILE_NAME),
        WHISPER_TINY_LANGID_MIN_BYTES,
    )
}

fn stt_dir() -> PathBuf {
    ModelRoots::default().family_dir(ModelKind::Stt)
}

fn complete(path: PathBuf, min_bytes: u64) -> Option<PathBuf> {
    let len = std::fs::metadata(&path).ok()?.len();
    (len >= min_bytes).then_some(path)
}

/// Which speech model to load, and how.
#[derive(Debug, Clone)]
pub struct EngineSpec {
    pub model_path: PathBuf,
    /// The catalog `family` string (`WhisperCPP`, `Parakeet`, `Nemotron`, …);
    /// `None` lets the loader sniff the file.
    pub family: Option<String>,
}

impl EngineSpec {
    /// The installed model `model_id`, as the CLI resolves it.
    pub fn installed(service: &ModelService, model_id: &str) -> Result<Self, LiveError> {
        let descriptor = service
            .descriptor(model_id)
            .ok_or_else(|| LiveError::stt(format!("unknown model '{model_id}'")))?;
        let model_path = service
            .installed_path(model_id)
            .ok_or_else(|| LiveError::stt(format!("model '{model_id}' is not installed")))?;
        Ok(Self {
            model_path,
            family: descriptor.family.clone(),
        })
    }

    /// Load the engine. Blocking and slow (seconds: Metal shader compile on
    /// first load) — never call it on the UI thread.
    pub fn load(&self) -> Result<UnifiedSttEngine, LiveError> {
        let family = ModelFamily::from_family_str(self.family.as_deref().unwrap_or(""));
        UnifiedSttEngine::from_model_family_and_path(family, self.model_path.clone())
    }
}
