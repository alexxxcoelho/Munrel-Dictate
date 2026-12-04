// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Native streaming on transcribe.cpp's GGUF container — Nemotron 3.5
//! (cache-aware parakeet) and Voxtral Realtime (delay-token audio-LLM).
//!
//! Both the TDT batch model and Nemotron answer `arch() == "parakeet"`; the
//! GGUF loaded here is distinguished at load time by
//! `Capabilities::supports_streaming` (see `super::descriptor_for_model`).
//! Unlike a `parakeet-rs` integration, transcribe.cpp owns
//! finalization end to end — `Stream::finalize` drains the family's own
//! buffer rather than the caller padding with synthetic silence.

use std::{
    error::Error as StdError,
    fmt,
    path::{Path, PathBuf},
};

use transcribe_cpp::{
    Capabilities, CommitPolicy, Model, MoonshineStreamingOptions, ParakeetStreamOptions,
    RunOptions, Session, SessionOptions, Stream, StreamExtension, StreamOptions, Task,
    TimestampKind, VoxtralRealtimeStreamOptions,
};

use crate::{
    NativeStreamingSession, NativeStreamingTranscoder, NativeStreamingTranscoderSpec,
    TranscoderDescriptor, TranscoderSpec, TranscriptEvent, TRANSCRIBE_CPP_MOONSHINE_STREAMING,
    TRANSCRIBE_CPP_NEMOTRON_STREAMING, TRANSCRIBE_CPP_VOXTRAL_REALTIME,
};

use super::{resolve_backend, TranscribeCppLoadOptions};

/// 240 ms of right context: the chosen operating point (the first non-zero
/// trained value, and inside the host's <500 ms latency goal).
pub const DEFAULT_ATT_CONTEXT_RIGHT: i32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscribeCppStreamConfig {
    /// Locale as the model's prompt dictionary spells it ("fr-FR", "fr",
    /// "en-US"…). `None` = the dictionary's auto slot. NEVER lowercased.
    pub language: Option<String>,
    /// Encoder right context in 80 ms frames. `None` = `DEFAULT_ATT_CONTEXT_RIGHT`.
    pub att_context_right: Option<i32>,
    pub commit_policy: CommitPolicy,
    /// 0 = library default (3).
    pub stable_prefix_agreement_n: u32,
}

impl Default for TranscribeCppStreamConfig {
    fn default() -> Self {
        Self {
            language: None,
            att_context_right: None,
            commit_policy: CommitPolicy::Auto,
            stable_prefix_agreement_n: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamFinishState {
    pub real_samples_received: usize,
    pub input_received_ms: i64,
    pub audio_committed_ms: i64,
    pub buffered_ms: i64,
    pub revision: i32,
    /// True: `transcribe_stream_finalize` drains the family's own buffer.
    /// A parakeet-rs integration could only pad with synthetic silence and
    /// reported `false` here.
    pub upstream_finalization_guaranteed: bool,
    pub completed: bool,
}

#[derive(Debug)]
pub enum TranscribeCppStreamError {
    ModelNotFound(PathBuf),
    /// Loaded, but the GGUF does not declare `stt.capability.streaming`.
    NotStreaming {
        arch: String,
        variant: String,
    },
    /// Loaded and streaming, but not a family this transcoder drives.
    UnsupportedArchitecture {
        arch: String,
        variant: String,
    },
    NonFiniteSample {
        offset_in_delta: usize,
    },
    Finished,
    Runtime(String),
    /// finalize() failed; the session is terminal and cannot be retried.
    FinalizeFailed(String),
}

impl fmt::Display for TranscribeCppStreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotFound(path) => {
                write!(formatter, "GGUF model not found: {}", path.display())
            }
            Self::NotStreaming { arch, variant } => write!(
                formatter,
                "'{arch}' model '{variant}' is not a streaming model; load it through the batch runtime"
            ),
            Self::UnsupportedArchitecture { arch, variant } => write!(
                formatter,
                "no streaming transcoder covers GGUF architecture '{arch}' (variant '{variant}')"
            ),
            Self::NonFiniteSample { offset_in_delta } => {
                write!(formatter, "non-finite PCM sample at delta offset {offset_in_delta}")
            }
            Self::Finished => formatter.write_str("streaming session is already final"),
            Self::Runtime(message) => write!(formatter, "transcribe.cpp streaming error: {message}"),
            Self::FinalizeFailed(message) => {
                write!(formatter, "transcribe.cpp stream finalization failed: {message}")
            }
        }
    }
}

impl StdError for TranscribeCppStreamError {}

pub struct TranscribeCppStreamingTranscoder {
    model: Model,
    descriptor: &'static TranscoderDescriptor,
    model_path: PathBuf,
    arch: String,
    variant: String,
    backend_name: String,
    capabilities: Capabilities,
    config: TranscribeCppStreamConfig,
    n_threads: i32,
}

impl TranscribeCppStreamingTranscoder {
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self, TranscribeCppStreamError> {
        Self::load_with(
            model_path,
            TranscribeCppStreamConfig::default(),
            TranscribeCppLoadOptions::default(),
        )
    }

    pub fn load_with(
        model_path: impl AsRef<Path>,
        config: TranscribeCppStreamConfig,
        options: TranscribeCppLoadOptions,
    ) -> Result<Self, TranscribeCppStreamError> {
        let model_path = model_path.as_ref().to_path_buf();
        if !model_path.is_file() {
            return Err(TranscribeCppStreamError::ModelNotFound(model_path));
        }

        let (backend, device) = resolve_backend(&options);
        let model = Model::load_with(&model_path, &super::model_options(backend, device))
            .map_err(|error| TranscribeCppStreamError::Runtime(error.to_string()))?;

        let arch = model.arch();
        let variant = model.variant();
        let backend_name = model.backend();
        let capabilities = model
            .capabilities()
            .map_err(|error| TranscribeCppStreamError::Runtime(error.to_string()))?;

        if !capabilities.supports_streaming {
            return Err(TranscribeCppStreamError::NotStreaming { arch, variant });
        }

        let descriptor = match arch.as_str() {
            super::ARCH_PARAKEET => &TRANSCRIBE_CPP_NEMOTRON_STREAMING,
            super::ARCH_VOXTRAL_REALTIME => &TRANSCRIBE_CPP_VOXTRAL_REALTIME,
            super::ARCH_MOONSHINE_STREAMING => &TRANSCRIBE_CPP_MOONSHINE_STREAMING,
            _ => return Err(TranscribeCppStreamError::UnsupportedArchitecture { arch, variant }),
        };

        // The `Model` handle is RETAINED (unlike the batch runtime, which
        // drops it): `start()` opens a fresh `Session` per stream.
        Ok(Self {
            model,
            descriptor,
            model_path,
            arch,
            variant,
            backend_name,
            capabilities,
            config,
            n_threads: options.n_threads,
        })
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    pub fn arch(&self) -> &str {
        &self.arch
    }

    pub fn variant(&self) -> &str {
        &self.variant
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    pub fn config(&self) -> &TranscribeCppStreamConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: TranscribeCppStreamConfig) {
        self.config = config;
    }

    /// Locale accepted by the loaded model, or `None` (auto) with a WARN when
    /// the model does not advertise it in `general.languages`.
    pub fn set_language(&mut self, language: Option<String>) {
        let Some(candidate) = language else {
            self.config.language = None;
            return;
        };
        let advertises = |wanted: &str| {
            self.capabilities.languages.is_empty()
                || self
                    .capabilities
                    .languages
                    .iter()
                    .any(|l| l == wanted || l.split('-').next() == Some(wanted))
        };
        if advertises(&candidate) {
            self.config.language = Some(candidate);
            return;
        }
        // A full locale against a bare-ISO family (Voxtral advertises "fr",
        // the host may normalize to "fr-FR"): retry the language part before giving
        // the hint up entirely.
        if let Some(prefix) = candidate.split('-').next().filter(|p| *p != candidate) {
            if advertises(prefix) {
                self.config.language = Some(prefix.to_owned());
                return;
            }
        }
        eprintln!("locale {candidate:?} not advertised by this model; falling back to autodetect");
        self.config.language = None;
    }

    pub fn language(&self) -> Option<&str> {
        self.config.language.as_deref()
    }

    /// Longest audio this model accepts, in ms. `0` = no practical limit.
    pub fn max_audio_ms(&self) -> i64 {
        self.capabilities.max_audio_ms
    }
}

impl TranscoderSpec for TranscribeCppStreamingTranscoder {
    fn descriptor(&self) -> &'static TranscoderDescriptor {
        self.descriptor
    }
}

impl NativeStreamingTranscoderSpec for TranscribeCppStreamingTranscoder {}

impl NativeStreamingTranscoder for TranscribeCppStreamingTranscoder {
    type Error = TranscribeCppStreamError;
    type Session = TranscribeCppStreamSession;

    fn descriptor(&self) -> &'static TranscoderDescriptor {
        self.descriptor
    }

    fn start(&self) -> Result<Self::Session, Self::Error> {
        let mut session = Box::new(
            self.model
                .session_with(&SessionOptions {
                    n_threads: self.n_threads,
                    ..SessionOptions::default()
                })
                .map_err(|error| TranscribeCppStreamError::Runtime(error.to_string()))?,
        );
        let run = RunOptions {
            task: Task::Transcribe,
            // No timestamps: this family has no word rows on the stream
            // surface and the descriptor declares word_timestamps false.
            timestamps: TimestampKind::None,
            // Verbatim, never lowercased — see words::run_language_exact.
            language: self.config.language.clone(),
            ..RunOptions::default()
        };
        // The extension is family-tagged: handing one family's knobs to
        // another is rejected with InvalidArgument, so this match is the
        // family test — load() already refused any arch not listed here.
        let family = match self.arch.as_str() {
            super::ARCH_PARAKEET => Some(StreamExtension::ParakeetStream(ParakeetStreamOptions {
                att_context_right: Some(
                    self.config
                        .att_context_right
                        .unwrap_or(DEFAULT_ATT_CONTEXT_RIGHT),
                ),
            })),
            // Voxtral's latency lives in its delay tokens; the defaults ARE
            // the shipped operating point, so nothing is overridden.
            super::ARCH_VOXTRAL_REALTIME => Some(StreamExtension::VoxtralRealtime(
                VoxtralRealtimeStreamOptions::default(),
            )),
            // No latency knob at inference time: the defaults are the
            // family's operating point (80 ms feed, ~240 ms right-context).
            super::ARCH_MOONSHINE_STREAMING => Some(StreamExtension::MoonshineStreaming(
                MoonshineStreamingOptions::default(),
            )),
            _ => None,
        };
        let stream_options = StreamOptions {
            commit_policy: self.config.commit_policy,
            stable_prefix_agreement_n: self.config.stable_prefix_agreement_n,
            family,
        };
        // SAFETY: `session` is boxed and moved into the returned struct, so
        // its address does not change for the struct's lifetime. The `&mut`
        // derived here is the ONLY one that ever exists while the stream is
        // alive, and field declaration order guarantees the `Stream` is
        // dropped before the `Session` it borrows.
        let session_ptr: *mut Session = &mut *session;
        let stream = unsafe { &mut *session_ptr }
            .stream(&run, &stream_options)
            .map_err(|error| TranscribeCppStreamError::Runtime(error.to_string()))?;
        let stream: Stream<'static> = unsafe { std::mem::transmute(stream) };
        Ok(TranscribeCppStreamSession {
            stream: Some(stream),
            session,
            published_committed: String::new(),
            published_tentative: String::new(),
            last_full: String::new(),
            received_samples: 0,
            finish_state: None,
            terminal: false,
        })
    }
}

/// A live Nemotron stream — the self-referential part.
///
/// Declaration order **is** the drop order; do not reorder.
pub struct TranscribeCppStreamSession {
    /// Dropped FIRST (declaration order). `Stream::drop` calls
    /// `transcribe_stream_reset` and releases the model's compute lease; it
    /// must run while `session` is still alive.
    stream: Option<Stream<'static>>,
    /// Boxed so its address is stable: `stream` holds a raw-derived
    /// `&'static mut` into it. NOTHING may hand out `&mut Session` while
    /// `stream` is `Some`. Never read directly — it exists to keep the
    /// session alive (and dropped in the right order) for `stream`'s borrow.
    #[allow(dead_code)]
    session: Box<Session>,
    published_committed: String,
    published_tentative: String,
    last_full: String,
    received_samples: usize,
    finish_state: Option<StreamFinishState>,
    terminal: bool,
}

impl TranscribeCppStreamSession {
    pub fn received_samples(&self) -> usize {
        self.received_samples
    }

    /// The current raw hypothesis. Survives `finish()`, so a one-shot caller
    /// can read it after finishing.
    pub fn transcript(&self) -> String {
        self.last_full.clone()
    }

    pub fn finish_state(&self) -> Option<StreamFinishState> {
        self.finish_state
    }

    /// One `Partial` when the snapshot moved, nothing otherwise, so a feed
    /// that decodes nothing new produces no event.
    ///
    /// transcribe.cpp reports the split: `committed` is the append-only prefix
    /// and `tentative` the volatile suffix, and both reach the caller as they are.
    fn partial_if_changed(&mut self) -> Option<TranscriptEvent> {
        let text = self.stream.as_ref()?.text();
        self.last_full = text.full.clone();
        if text.committed == self.published_committed && text.tentative == self.published_tentative
        {
            return None;
        }
        self.published_committed.clone_from(&text.committed);
        self.published_tentative.clone_from(&text.tentative);
        Some(TranscriptEvent::Partial {
            committed_text: text.committed,
            provisional_text: text.tentative,
        })
    }
}

impl NativeStreamingSession for TranscribeCppStreamSession {
    type Error = TranscribeCppStreamError;

    fn push_audio(
        &mut self,
        mono_pcm_16khz_delta: &[f32],
    ) -> Result<Vec<TranscriptEvent>, Self::Error> {
        if self.terminal {
            return Err(TranscribeCppStreamError::Finished);
        }
        if let Some(offset_in_delta) = mono_pcm_16khz_delta
            .iter()
            .position(|sample| !sample.is_finite())
        {
            return Err(TranscribeCppStreamError::NonFiniteSample { offset_in_delta });
        }
        if mono_pcm_16khz_delta.is_empty() {
            return Ok(Vec::new());
        }

        self.stream
            .as_mut()
            .expect("stream present while the session is not terminal")
            .feed(mono_pcm_16khz_delta)
            .map_err(|error| TranscribeCppStreamError::Runtime(error.to_string()))?;
        self.received_samples = self
            .received_samples
            .saturating_add(mono_pcm_16khz_delta.len());
        Ok(self.partial_if_changed().into_iter().collect())
    }

    fn finish(&mut self) -> Result<Vec<TranscriptEvent>, Self::Error> {
        if self.terminal {
            return Err(TranscribeCppStreamError::Finished);
        }
        // Seal before the first native call, so a failure cannot be retried.
        self.terminal = true;

        let mut stream = self
            .stream
            .take()
            .ok_or(TranscribeCppStreamError::Finished)?;
        let update = stream.finalize();
        let text = stream.text();
        drop(stream);

        self.finish_state = Some(match &update {
            Ok(update) => StreamFinishState {
                real_samples_received: self.received_samples,
                input_received_ms: update.input_received_ms,
                audio_committed_ms: update.audio_committed_ms,
                buffered_ms: update.buffered_ms,
                revision: update.revision,
                upstream_finalization_guaranteed: true,
                completed: update.is_final,
            },
            Err(_) => StreamFinishState {
                real_samples_received: self.received_samples,
                input_received_ms: 0,
                audio_committed_ms: 0,
                buffered_ms: 0,
                revision: 0,
                upstream_finalization_guaranteed: true,
                completed: false,
            },
        });
        self.last_full = text.full.clone();

        update.map_err(|error| TranscribeCppStreamError::FinalizeFailed(error.to_string()))?;

        let mut events = Vec::with_capacity(2);
        if text.committed != self.published_committed || text.tentative != self.published_tentative
        {
            self.published_committed.clone_from(&text.committed);
            self.published_tentative.clone_from(&text.tentative);
            events.push(TranscriptEvent::Partial {
                committed_text: text.committed.clone(),
                provisional_text: text.tentative.clone(),
            });
        }

        let trimmed_full = text.full.trim();
        let final_text = if trimmed_full.is_empty() {
            text.committed.trim().to_owned()
        } else {
            trimmed_full.to_owned()
        };
        // This family produces no word rows on the stream surface; the empty
        // vector matches TRANSCRIBE_CPP_NEMOTRON_STREAMING.capabilities.word_timestamps.
        events.push(TranscriptEvent::Final {
            words: Vec::new(),
            text: final_text,
        });
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host loads this on a blocking thread and stores it behind an async mutex.
    #[test]
    fn the_transcoder_and_session_can_move_between_threads() {
        fn assert_send<T: Send>() {}
        assert_send::<TranscribeCppStreamingTranscoder>();
        assert_send::<TranscribeCppStreamSession>();
    }

    #[test]
    fn an_unset_att_context_right_materializes_the_default_operating_point() {
        let config = TranscribeCppStreamConfig::default();
        assert_eq!(
            config
                .att_context_right
                .unwrap_or(DEFAULT_ATT_CONTEXT_RIGHT),
            DEFAULT_ATT_CONTEXT_RIGHT
        );
    }
}
