// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Native-streaming adapter — Nemotron 3.5 (cache-aware) and Voxtral
//! Realtime (delay-token audio-LLM) via
//! `munrel_stt_v2::TranscribeCppStreamingTranscoder`, driven one-shot for
//! batch callers. The loaded GGUF picks the descriptor and the label.
//!
//! Consumed only by the parent `unified` module.
//!
//! The streaming transcoder only exists in `munrel-stt-v2` when a
//! transcribe.cpp backend (Vulkan or Metal) is linked. Windows and macOS
//! link one; Linux's `munrel-stt-v2` feature set today is `cohere` alone (no
//! Vulkan pairing vetted yet), so this adapter is unavailable there and
//! `load` reports that plainly instead of failing to compile.

// Only used by the non-Windows/macOS stub below (the `gguf` module imports
// its own).
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
use crate::error::LiveError;
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
use std::path::PathBuf;

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
pub use munrel_stt_v2::StreamFinishState;

/// Mirrors `munrel_stt_v2::StreamFinishState`'s shape so
/// `NativeSttSessionV2::finish_state` type-checks on platforms where
/// transcribe.cpp is not linked. Never actually constructed there —
/// `NativeSttSessionV2` is uninhabited on this cfg branch.
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StreamFinishState {
    pub real_samples_received: usize,
    pub input_received_ms: i64,
    pub audio_committed_ms: i64,
    pub buffered_ms: i64,
    pub revision: i32,
    pub upstream_finalization_guaranteed: bool,
    pub completed: bool,
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
mod gguf {
    use crate::error::LiveError;
    use crate::types::TranscriptionResult;
    use munrel_stt_v2::{
        NativeStreamingSession, NativeStreamingTranscoder, StreamFinishState,
        TranscribeCppLoadOptions, TranscribeCppStreamConfig, TranscribeCppStreamSession,
        TranscribeCppStreamingTranscoder, TranscriptEvent,
    };
    use std::path::{Path, PathBuf};

    /// The only native-streaming session is Nemotron's, so the type lives
    /// with it.
    pub enum NativeSttSessionV2 {
        Nemotron(TranscribeCppStreamSession),
    }

    impl NativeSttSessionV2 {
        pub fn push_audio(&mut self, audio: &[f32]) -> Result<Vec<TranscriptEvent>, LiveError> {
            match self {
                Self::Nemotron(session) => session.push_audio(audio).map_err(|error| {
                    LiveError::stt(format!("Nemotron V2 streaming failed: {error}"))
                }),
            }
        }

        pub fn finish(&mut self) -> Result<Vec<TranscriptEvent>, LiveError> {
            match self {
                Self::Nemotron(session) => session.finish().map_err(|error| {
                    LiveError::stt(format!("Nemotron V2 finalization failed: {error}"))
                }),
            }
        }

        pub fn transcript(&self) -> String {
            match self {
                Self::Nemotron(session) => session.transcript(),
            }
        }

        pub fn finish_state(&self) -> Option<StreamFinishState> {
            match self {
                Self::Nemotron(session) => session.finish_state(),
            }
        }
    }

    /// Nemotron wants full BCP-47 locales; the host's language setting stores
    /// bare ISO codes.
    fn normalize_nemotron_locale(language: &str) -> String {
        let language = language.trim().replace('_', "-");
        match language.to_ascii_lowercase().as_str() {
            "fr" => "fr-FR".to_owned(),
            "en" => "en-US".to_owned(),
            "de" => "de-DE".to_owned(),
            "es" => "es-ES".to_owned(),
            "it" => "it-IT".to_owned(),
            "pt" => "pt-BR".to_owned(),
            "nl" => "nl-NL".to_owned(),
            "auto" | "" => "auto".to_owned(),
            _ => language,
        }
    }

    // Kept `pub`: nothing outside the parent module names it, but narrowing
    // the visibility is a separate change.
    pub struct V2NemotronEngine {
        runtime: TranscribeCppStreamingTranscoder,
    }

    impl V2NemotronEngine {
        pub(in crate::engine) fn load(model_path: PathBuf) -> Result<Self, LiveError> {
            if !munrel_stt_v2::is_gguf_file(&model_path) {
                return Err(LiveError::stt(format!(
                    "'{}' is an ONNX Nemotron bundle. Munrel now runs streaming ASR through \
                     transcribe.cpp and only reads .gguf weights — re-download this model \
                     from Settings › Models.",
                    model_path.display()
                )));
            }
            let (prefer_gpu, device) =
                munrel_stt_v2::resolve_transcribe_cpp_device(&munrel_stt_v2::preference());
            let runtime = TranscribeCppStreamingTranscoder::load_with(
                &model_path,
                TranscribeCppStreamConfig {
                    language: Some("fr-FR".to_owned()),
                    ..Default::default()
                },
                TranscribeCppLoadOptions {
                    prefer_gpu,
                    n_threads: 0,
                    device,
                },
            )
            .map_err(|error| LiveError::stt(format!("Failed to load streaming GGUF: {error}")))?;
            tracing::info!(
                arch = runtime.arch(),
                variant = runtime.variant(),
                backend = runtime.backend_name(),
                "Loaded streaming GGUF through transcribe.cpp"
            );
            Ok(Self { runtime })
        }

        /// Static identity of the loaded decoder — the GGUF picked it, so a
        /// Voxtral Realtime file never reports the Nemotron descriptor.
        pub(in crate::engine) fn descriptor(&self) -> &'static munrel_stt_v2::TranscoderDescriptor {
            use munrel_stt_v2::NativeStreamingTranscoder as _;
            self.runtime.descriptor()
        }

        /// Analytics/log label, from the authoritative architecture string.
        pub(in crate::engine) fn engine_type(&self) -> &'static str {
            match self.runtime.arch() {
                "parakeet" => "Nemotron",
                "voxtral_realtime" => "Voxtral-Realtime",
                _ => "Streaming",
            }
        }

        pub(in crate::engine) fn start_stream(&self) -> Result<NativeSttSessionV2, LiveError> {
            self.runtime
                .start()
                .map(NativeSttSessionV2::Nemotron)
                .map_err(|error| LiveError::stt(format!("Failed to start Nemotron V2: {error}")))
        }

        pub(in crate::engine) fn transcribe(
            &self,
            audio: &[f32],
        ) -> Result<TranscriptionResult, LiveError> {
            let started = std::time::Instant::now();
            let mut session = self.start_stream()?;
            session.push_audio(audio)?;
            session.finish()?;
            Ok(crate::engine::result_from_text(
                session.transcript(),
                audio.len(),
                self.runtime.language().map(ToOwned::to_owned),
                started.elapsed().as_millis() as u64,
            ))
        }

        /// Absorb the first-run cost on a second of silence, as the batch
        /// families do: the first take then decodes on a warm model.
        pub(in crate::engine) fn warmup(&self) -> Result<(), LiveError> {
            let silence = vec![0.0_f32; munrel_stt_v2::SAMPLE_RATE_HZ as usize];
            self.transcribe(&silence).map(|_| ())
        }

        pub(in crate::engine) fn model_path(&self) -> &Path {
            self.runtime.model_path()
        }

        pub(in crate::engine) fn backend_name(&self) -> &str {
            self.runtime.backend_name()
        }

        pub(in crate::engine) fn language(&self) -> Option<String> {
            self.runtime.language().map(ToOwned::to_owned)
        }

        pub(in crate::engine) fn set_language(&mut self, language: &str) {
            let locale = normalize_nemotron_locale(language);
            self.runtime
                .set_language((locale != "auto").then_some(locale));
        }
    }
}

#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
pub use gguf::NativeSttSessionV2;
#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
pub(crate) use gguf::V2NemotronEngine;

/// Linux stub: `munrel-stt-v2` does not export the streaming transcoder
/// under this platform's feature set, so every load fails typed instead of
/// the module failing to compile. `NativeSttSessionV2` is uninhabited here —
/// `V2NemotronEngine::start_stream` never succeeds, so no value of this type
/// can exist — which lets callers name the type without a real streaming
/// session type existing on this platform.
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
pub enum NativeSttSessionV2 {}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
impl NativeSttSessionV2 {
    pub fn push_audio(
        &mut self,
        _audio: &[f32],
    ) -> Result<Vec<munrel_stt_v2::TranscriptEvent>, LiveError> {
        match *self {}
    }

    pub fn finish(&mut self) -> Result<Vec<munrel_stt_v2::TranscriptEvent>, LiveError> {
        match *self {}
    }

    pub fn transcript(&self) -> String {
        match *self {}
    }

    pub fn finish_state(&self) -> Option<StreamFinishState> {
        match *self {}
    }
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
pub struct V2NemotronEngine;

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
impl V2NemotronEngine {
    pub(in crate::engine) fn load(model_path: PathBuf) -> Result<Self, LiveError> {
        Err(LiveError::stt(format!(
            "Nemotron needs transcribe.cpp, which this build does not link: {}",
            model_path.display()
        )))
    }

    pub(in crate::engine) fn start_stream(&self) -> Result<NativeSttSessionV2, LiveError> {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn transcribe(
        &self,
        _audio: &[f32],
    ) -> Result<crate::types::TranscriptionResult, LiveError> {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn warmup(&self) -> Result<(), LiveError> {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn model_path(&self) -> &std::path::Path {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn descriptor(&self) -> &'static munrel_stt_v2::TranscoderDescriptor {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn engine_type(&self) -> &'static str {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn backend_name(&self) -> &str {
        unreachable!("V2NemotronEngine cannot be constructed on this platform")
    }

    pub(in crate::engine) fn language(&self) -> Option<String> {
        None
    }

    pub(in crate::engine) fn set_language(&mut self, _language: &str) {}
}
