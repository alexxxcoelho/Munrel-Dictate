// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Generic GGUF batch runtime on transcribe.cpp.
//!
//! One runtime for every GGUF family. The architecture and the capabilities
//! are read from the loaded model, once, and they decide everything after
//! that: which descriptor applies, whether word rows can be trusted, and
//! whether the whisper run extension may be attached. Nothing here branches
//! on a filename or on a name the host application gives the engine — that
//! coupling is what let one family get a VAD while another decoded silence.

#![cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]

mod streaming;
mod words;

pub use streaming::{
    StreamFinishState, TranscribeCppStreamConfig, TranscribeCppStreamError,
    TranscribeCppStreamSession, TranscribeCppStreamingTranscoder, DEFAULT_ATT_CONTEXT_RIGHT,
};

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use transcribe_cpp::{
    backend_available, Backend, CancelToken, Capabilities, Device, Error as TcError, Feature,
    Model, ModelOptions, RunExtension, RunOptions, Session, SessionOptions, Task, TimestampKind,
    Transcript, TranscriptStyle, WhisperRunOptions,
};

use crate::{
    normalize_cohere_language, spread_untimed_words, BatchTranscoder, BatchTranscoderSpec,
    DecodeWindow, SampleIndex, TimedWord, TranscoderDescriptor, TranscoderSpec, COHERE_TRANSCRIBE,
    COHERE_TRANSCRIBE_V2, SAMPLE_RATE_HZ, TRANSCRIBE_CPP_CANARY_QWEN, TRANSCRIBE_CPP_GIGAAM,
    TRANSCRIBE_CPP_GRANITE5_CTC, TRANSCRIBE_CPP_GRANITE_SPEECH, TRANSCRIBE_CPP_MOONSHINE,
    TRANSCRIBE_CPP_PARAKEET_TDT, TRANSCRIBE_CPP_QWEN3_ASR, TRANSCRIBE_CPP_VOXTRAL_MINI,
    TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO,
};

use words::{map_word_rows, run_language, run_language_exact, word_rows_are_usable};

/// `general.architecture` values this runtime knows how to serve. The strings
/// are the families, straight out of GGUF metadata — there is no closed C
/// enum; each was read from the vendored `src/arch/<family>/model.cpp`.
const ARCH_WHISPER: &str = "whisper";
/// Language Cohere decodes in when none was configured.
pub const COHERE_DEFAULT_LANGUAGE: &str = "fr";
/// Cohere Transcribe (`arch/cohere/model.cpp`: `.name = "cohere_asr"`). It is
/// a plain transcribe.cpp arch like the others, with ONE special rule: it
/// cannot detect a language, so every run needs a concrete one.
pub const ARCH_COHERE: &str = "cohere_asr";
/// Cohere Transcribe 2 (`arch/cohere_v2/model.cpp`: `.name = "cohere_v2"`).
/// Supports native automatic language detection (`language = None`) and 10 ms
/// word timestamps; explicit language hints must be one of the 14 supported
/// primary ISO-639-1 codes.
pub const ARCH_COHERE_V2: &str = "cohere_v2";
const ARCH_PARAKEET: &str = "parakeet";
const ARCH_GRANITE_SPEECH: &str = "granite_speech";
const ARCH_VOXTRAL: &str = "voxtral";
const ARCH_VOXTRAL_REALTIME: &str = "voxtral_realtime";
const ARCH_QWEN3_ASR: &str = "qwen3_asr";
const ARCH_CANARY_QWEN: &str = "canary_qwen";
const ARCH_MOONSHINE: &str = "moonshine";
const ARCH_MOONSHINE_STREAMING: &str = "moonshine_streaming";
/// `granite5_ctc::arch.name` upstream — distinct from the audio-LLM `granite_speech`.
const ARCH_GRANITE5_CTC: &str = "granite_speech5_ctc";
const ARCH_GIGAAM: &str = "gigaam";

/// Decode-time knobs, in this crate's own vocabulary.
///
/// Every field maps onto transcribe.cpp's whisper run extension and is applied
/// ONLY when the loaded model's architecture accepts that extension. A family
/// that does not simply ignores them — the caller does not have to know which.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscribeCppConfig {
    /// ISO-639 hint. `None` autodetects (LID); there is no "auto" string here.
    pub language: Option<String>,
    pub initial_prompt: Option<String>,
    pub temperature: Option<f32>,
    pub temperature_inc: Option<f32>,
    /// whisper.cpp calls this `entropy_thold`; upstream OpenAI and
    /// transcribe.cpp call it the compression ratio. Same knob, same 2.4
    /// default — the rename is the only difference.
    pub compression_ratio_thold: Option<f32>,
    pub logprob_thold: Option<f32>,
    pub no_speech_thold: Option<f32>,
    /// `0` in a caller's config means "model default", which is `None` here.
    pub max_prev_context_tokens: Option<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscribeCppLoadOptions {
    /// Ask for Vulkan when the build and the machine both have it. A non-Auto
    /// backend request has NO silent CPU fallback in transcribe.cpp, so the
    /// probe happens here rather than as a caught load failure.
    pub prefer_gpu: bool,
    /// CPU threads for the ops that stay on CPU; 0 = library default.
    pub n_threads: i32,
    /// Exact device, when the user pinned one. `None` applies the backend's
    /// own policy. An explicit device REQUIRES a matching non-Auto backend
    /// request, so the backend is derived from `device.kind`.
    pub device: Option<Device>,
}

impl Default for TranscribeCppLoadOptions {
    fn default() -> Self {
        Self {
            prefer_gpu: true,
            n_threads: 0,
            device: None,
        }
    }
}

#[derive(Debug)]
pub enum TranscribeCppError {
    ModelNotFound(PathBuf),
    /// The GGUF loaded, but no descriptor covers its architecture. A hard
    /// error on purpose: the descriptor carries the decode limit and the
    /// silence-gate contract, and guessing either is how a decoder ends up
    /// silently collapsing long recordings.
    UnsupportedArchitecture {
        arch: String,
        variant: String,
    },
    AudioLengthMismatch {
        expected_samples: SampleIndex,
        actual_samples: usize,
    },
    AudioTooLong {
        audio_ms: i64,
        max_audio_ms: i64,
    },
    /// The family cannot decode in the requested language (Cohere: not one of
    /// its 14, or "auto", which it cannot detect).
    UnsupportedLanguage {
        arch: String,
        language: String,
    },
    Runtime(String),
}

impl fmt::Display for TranscribeCppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelNotFound(path) => {
                write!(formatter, "GGUF model not found: {}", path.display())
            }
            Self::UnsupportedArchitecture { arch, variant } => write!(
                formatter,
                "no descriptor covers GGUF architecture '{arch}' (variant '{variant}')"
            ),
            Self::AudioLengthMismatch {
                expected_samples,
                actual_samples,
            } => write!(
                formatter,
                "decode window contains {expected_samples} samples but received {actual_samples}"
            ),
            Self::AudioTooLong {
                audio_ms,
                max_audio_ms,
            } => write!(
                formatter,
                "audio is {audio_ms} ms but this model accepts at most {max_audio_ms} ms"
            ),
            Self::UnsupportedLanguage { arch, language } => write!(
                formatter,
                "the '{arch}' model does not support language '{language}'"
            ),
            Self::Runtime(message) => write!(formatter, "transcribe.cpp runtime error: {message}"),
        }
    }
}

impl std::error::Error for TranscribeCppError {}

/// A cross-thread cancel handle for whichever run is currently in flight on
/// the [`TranscribeCppRuntime`] it was obtained from.
///
/// Reachable WITHOUT the lock that normally guards a loaded engine for the
/// duration of a decode — a decoding thread holding that lock is exactly the
/// thread a caller needs to interrupt, so a handle that also needed the lock
/// could never be used for this. Get one via
/// [`TranscribeCppRuntime::cancel_handle`] while the lock is free (e.g. once
/// at the start of a recording loop), then call [`Self::cancel_in_flight`]
/// from any thread at any later time.
#[derive(Clone)]
pub struct CancelHandle {
    current: Arc<Mutex<CancelToken>>,
}

impl CancelHandle {
    /// Abort whichever run is installed on the runtime right now: the one in
    /// flight, or — if called between runs — the one about to start. Never a
    /// stale run that already finished: the runtime arms a brand new token
    /// before every run (see `TranscribeCppRuntime::arm_cancel_token`), so
    /// this always targets the CURRENT token, read fresh at call time.
    pub fn cancel_in_flight(&self) {
        if let Ok(current) = self.current.lock() {
            current.cancel();
        }
    }
}

pub struct TranscribeCppRuntime {
    session: Session,
    descriptor: &'static TranscoderDescriptor,
    model_path: PathBuf,
    arch: String,
    variant: String,
    backend_name: String,
    capabilities: Capabilities,
    /// Whether the whisper run extension may be attached to this model's runs.
    /// Resolved from the architecture at load, so a config knob aimed at a
    /// family that cannot use it is dropped instead of failing the run.
    accepts_whisper_run_ext: bool,
    supports_initial_prompt: bool,
    config: TranscribeCppConfig,
    /// Language THIS model settled on for the most recent decode. On
    /// autodetect it is re-decided every run, so it is recorded rather than
    /// inferred — the same reason `WhisperTranscoder` records it.
    last_language: Option<String>,
    /// Whether the most recent run actually produced word rows, as opposed to
    /// falling back on approximated positions.
    last_words_were_timed: bool,
    /// Shared with [`CancelHandle`] clones handed to callers outside this
    /// runtime's lock. Always holds the token installed on the run that is
    /// CURRENTLY in flight, or, between runs, the one about to be installed on
    /// the next one — a fresh [`CancelToken`] is armed before every run (see
    /// [`Self::arm_cancel_token`]), so a handle obtained once, before this
    /// runtime's very first run, keeps targeting whichever run is actually
    /// live and a stale cancel from a run that already finished can never
    /// reach a later one.
    cancel_current: Arc<Mutex<CancelToken>>,
}

impl TranscribeCppRuntime {
    pub fn load(model_path: impl AsRef<Path>) -> Result<Self, TranscribeCppError> {
        Self::load_with(
            model_path,
            TranscribeCppConfig::default(),
            TranscribeCppLoadOptions::default(),
        )
    }

    pub fn load_with(
        model_path: impl AsRef<Path>,
        config: TranscribeCppConfig,
        options: TranscribeCppLoadOptions,
    ) -> Result<Self, TranscribeCppError> {
        let model_path = model_path.as_ref().to_path_buf();
        if !model_path.is_file() {
            return Err(TranscribeCppError::ModelNotFound(model_path));
        }

        // A non-Auto backend request errors rather than falling back
        // (types.rs:174-175), so the probe decides up front instead of a
        // failed load deciding for us.
        let (backend, device) = resolve_backend(&options);

        let model = Model::load_with(&model_path, &model_options(backend, device))
            .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;

        let arch = model.arch();
        let variant = model.variant();
        let backend_name = model.backend();
        let capabilities = model
            .capabilities()
            .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;

        let descriptor = descriptor_for_model(&arch, &capabilities).ok_or_else(|| {
            TranscribeCppError::UnsupportedArchitecture {
                arch: arch.clone(),
                variant: variant.clone(),
            }
        })?;

        // Cohere decodes in a concrete language or not at all. An unset
        // language takes the product default (French) HERE, at load, where
        // it is visible and logged by the caller; a language that was asked
        // for and is not supported fails the load rather than decoding as
        // English.
        let mut config = config;
        if arch == ARCH_COHERE {
            let requested = config
                .language
                .as_deref()
                .map(str::trim)
                .filter(|language| !language.is_empty() && !language.eq_ignore_ascii_case("auto"));
            config.language = Some(match requested {
                Some(language) => normalize_cohere_language(language).map_err(|rejected| {
                    TranscribeCppError::UnsupportedLanguage {
                        arch: arch.clone(),
                        language: rejected,
                    }
                })?,
                None => COHERE_DEFAULT_LANGUAGE.to_owned(),
            });
        } else if arch == ARCH_COHERE_V2 {
            let requested = config
                .language
                .as_deref()
                .map(str::trim)
                .filter(|language| !language.is_empty() && !language.eq_ignore_ascii_case("auto"));
            config.language = match requested {
                Some(language) => {
                    Some(normalize_cohere_language(language).map_err(|rejected| {
                        TranscribeCppError::UnsupportedLanguage {
                            arch: arch.clone(),
                            language: rejected,
                        }
                    })?)
                }
                None => None,
            };
        }

        let accepts_whisper_run_ext = arch == ARCH_WHISPER;
        let supports_initial_prompt = model.supports(Feature::InitialPrompt);

        // The `Model` handle is dropped at the end of this scope on purpose:
        // `Session` holds an `Arc` to the native model, so it stays alive, and
        // nothing else here needs the handle.
        let session = model
            .session_with(&SessionOptions {
                n_threads: options.n_threads,
                ..SessionOptions::default()
            })
            .map_err(|error| TranscribeCppError::Runtime(error.to_string()))?;

        Ok(Self {
            session,
            descriptor,
            model_path,
            arch,
            variant,
            backend_name,
            capabilities,
            accepts_whisper_run_ext,
            supports_initial_prompt,
            config,
            last_language: None,
            last_words_were_timed: false,
            cancel_current: Arc::new(Mutex::new(CancelToken::new())),
        })
    }

    /// A clonable handle that can abort whichever run is in flight on this
    /// runtime, from another thread, without needing the `Mutex`/lock that
    /// normally guards the runtime for the whole duration of a decode. Obtain
    /// it once (e.g. at the start of a recording loop, while that lock is
    /// free) and keep it — it stays valid across every later run.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            current: Arc::clone(&self.cancel_current),
        }
    }

    /// Install a fresh, un-cancelled token on the native session before a run,
    /// and publish it as the current one. Fresh per run — never reused or
    /// reset — so a cancel requested after a run has already finished can
    /// never carry over and abort the NEXT run before it starts.
    fn arm_cancel_token(&mut self) {
        let fresh = CancelToken::new();
        self.session.set_cancel_token(&fresh);
        if let Ok(mut current) = self.cancel_current.lock() {
            *current = fresh;
        }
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

    pub fn config(&self) -> &TranscribeCppConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: TranscribeCppConfig) {
        self.config = config;
    }

    pub fn set_language(&mut self, language: Option<String>) {
        self.config.language = language;
    }

    /// The language of the most recent decode, as the model resolved it.
    pub fn last_language(&self) -> Option<&str> {
        self.last_language.as_deref()
    }

    /// Whether the last run produced real word rows rather than approximated ones.
    pub fn last_words_were_timed(&self) -> bool {
        self.last_words_were_timed
    }

    /// Longest audio this model accepts, in ms. `0` = no practical limit.
    pub fn max_audio_ms(&self) -> i64 {
        self.capabilities.max_audio_ms
    }

    /// Longest audio one decode may receive, in samples, as the LOADED model
    /// declares it. `None` when the model states no practical limit
    /// (`max_audio_ms == 0`). This overrides the descriptor's static value.
    pub fn max_decode_samples(&self) -> Option<SampleIndex> {
        (self.capabilities.max_audio_ms > 0).then(|| {
            (self.capabilities.max_audio_ms as SampleIndex)
                .saturating_mul(SAMPLE_RATE_HZ as SampleIndex)
                / 1_000
        })
    }

    /// Whether the loaded model can produce word-or-finer timestamps at all.
    pub fn produces_word_timestamps(&self) -> bool {
        matches!(
            self.capabilities.max_timestamp_kind,
            TimestampKind::Word | TimestampKind::Token
        )
    }

    pub fn transcribe(&mut self, mono_pcm_16khz: &[f32]) -> Result<Transcript, TranscribeCppError> {
        if mono_pcm_16khz.is_empty() {
            return Ok(Transcript::default());
        }

        // The LLM-decoder families reject over-length audio with
        // TRANSCRIBE_ERR_INPUT_TOO_LONG instead of chunking (transcribe.h:245-268);
        // this turns that into a typed error the caller can read, and it never
        // fires for whisper (max_audio_ms == 0).
        let max_audio_ms = self.capabilities.max_audio_ms;
        if max_audio_ms > 0 {
            let audio_ms = (mono_pcm_16khz.len() as i64) * 1_000 / SAMPLE_RATE_HZ as i64;
            if audio_ms > max_audio_ms {
                return Err(TranscribeCppError::AudioTooLong {
                    audio_ms,
                    max_audio_ms,
                });
            }
        }

        let options = RunOptions {
            task: Task::Transcribe,
            // AUTO is the only kind that cannot fail: the dispatcher resolves it
            // to the family's maximum (transcribe.h:215-218). Asking for Word
            // outright is a HARD run error on any family whose ceiling is lower,
            // which would turn one wrong model choice into zero transcript.
            timestamps: TimestampKind::Auto,
            // The parakeet prompt lookup is case-sensitive (see
            // `words::run_language_exact`); every other family's is not.
            language: self.run_language_for_family()?,
            family: self.whisper_run_extension(),
            transcript_style: transcript_style_for(&self.arch),
            // `pnc` / `itn` stay Default: whisper ignores non-default values and
            // only emits a WARN (see whisper.h's file doc), so wiring the host's
            // formatting knobs there would look configured and do nothing.
            ..RunOptions::default()
        };

        self.arm_cancel_token();
        // One NaN or infinite sample fails the WHOLE decode upstream (0.5.x):
        // zero them out first instead of losing the take.
        let samples = finite_samples(mono_pcm_16khz);
        let transcript = match self.session.run(&samples, &options) {
            Ok(transcript) => transcript,
            // A decode that looped or hit its generation budget still carries
            // everything it produced before stopping (repeats dropped, one
            // copy kept): the user gets that text rather than an error.
            Err(
                TcError::OutputRepetition {
                    partial: Some(partial),
                    ..
                }
                | TcError::OutputTruncated {
                    partial: Some(partial),
                    ..
                },
            ) => *partial,
            Err(error) => return Err(TranscribeCppError::Runtime(error.to_string())),
        };

        self.last_language = transcript.language.clone();

        Ok(transcript)
    }

    pub fn transcribe_text(
        &mut self,
        mono_pcm_16khz: &[f32],
    ) -> Result<String, TranscribeCppError> {
        self.transcribe(mono_pcm_16khz)
            .map(|transcript| transcript.text.trim().to_owned())
    }

    /// Absorb the first-run cost on silence rather than on the user's first
    /// sentence. transcribe.cpp exposes no warmup hook, and a cold Vulkan run
    /// pays pipeline creation and cache population inline.
    pub fn warmup(&mut self) -> Result<(), TranscribeCppError> {
        let silence = vec![0.0_f32; SAMPLE_RATE_HZ as usize];
        // Cohere refuses a run without a language, and the host has not set
        // one yet at load time: borrow the default for this decode only.
        let configured = self.config.language.clone();
        if self.arch == ARCH_COHERE && run_language(configured.as_deref()).is_none() {
            self.config.language = Some(crate::COHERE_DEFAULT_LANGUAGE.to_owned());
        }
        let warmed = self.transcribe(&silence).map(|_| ());
        self.config.language = configured;
        // Silence says nothing about what the user speaks.
        self.last_language = None;
        warmed
    }

    /// The language hint for the loaded family, one rule per family.
    ///
    /// Cohere: strict. `fr-FR` becomes `fr`, only its 14 languages pass, and
    /// "auto"/empty is refused with a typed error (never an empty hint, which
    /// upstream turns into English without a word). Parakeet: case-exact.
    /// Everyone else: lowercase, "auto" means autodetect.
    fn run_language_for_family(&self) -> Result<Option<String>, TranscribeCppError> {
        let configured = self.config.language.as_deref();
        if self.arch == ARCH_COHERE {
            return normalize_cohere_language(configured.unwrap_or_default())
                .map(Some)
                .map_err(|rejected| TranscribeCppError::UnsupportedLanguage {
                    arch: self.arch.clone(),
                    language: rejected,
                });
        }
        if self.arch == ARCH_COHERE_V2 {
            return match run_language(configured) {
                None => Ok(None),
                Some(language) => {
                    normalize_cohere_language(&language)
                        .map(Some)
                        .map_err(|rejected| TranscribeCppError::UnsupportedLanguage {
                            arch: self.arch.clone(),
                            language: rejected,
                        })
                }
            };
        }
        Ok(if self.arch == ARCH_PARAKEET {
            run_language_exact(configured)
        } else {
            run_language(configured)
        })
    }

    /// The whisper decode knobs, attached only when the loaded family accepts
    /// them. `RunExtension` is family-tagged: handing it to another family is
    /// rejected with InvalidArgument, so this gate is the family test, not a
    /// preference.
    fn whisper_run_extension(&self) -> Option<RunExtension> {
        if !self.accepts_whisper_run_ext {
            return None;
        }
        Some(RunExtension::Whisper(WhisperRunOptions {
            initial_prompt: self
                .supports_initial_prompt
                .then(|| self.config.initial_prompt.clone())
                .flatten()
                .filter(|prompt| !prompt.is_empty()),
            // Every window is decoded without textual history: overlap audio and
            // the stabilizer own continuity. The GGML path sets `no_context = true`
            // for exactly this reason, and letting the GGUF path condition on the
            // previous chunk would let one bad hypothesis poison the next.
            condition_on_prev_tokens: Some(false),
            temperature: self.config.temperature,
            temperature_inc: self.config.temperature_inc,
            compression_ratio_thold: self.config.compression_ratio_thold,
            logprob_thold: self.config.logprob_thold,
            no_speech_thold: self.config.no_speech_thold,
            max_prev_context_tokens: self.config.max_prev_context_tokens,
            // `seed` and `max_initial_timestamp` keep the family default; the
            // rest of the struct grows upstream, so spell out only what we set.
            ..WhisperRunOptions::default()
        }))
    }
}

/// Cohere Transcribe 2 defaults to VERBATIM, which writes out every « euh »,
/// repetition and false start; dictation wants them dropped, as v1 did. Other
/// families keep `Default`: they have no style to choose.
fn transcript_style_for(arch: &str) -> TranscriptStyle {
    if arch == ARCH_COHERE_V2 {
        TranscriptStyle::Clean
    } else {
        TranscriptStyle::Default
    }
}

/// Model load options shared by every transcribe.cpp load in this crate.
///
/// `no_mmap: true` keeps the pre-0.5 behaviour (weights copied into memory):
/// a memory-mapped model file stays locked on Windows while the model is
/// loaded, which would block deleting or replacing it. Whether to map by
/// default is decided separately.
pub fn model_options(backend: Backend, device: Option<Device>) -> ModelOptions {
    ModelOptions {
        backend,
        device,
        no_mmap: true,
        ..ModelOptions::default()
    }
}

/// The samples as the decoder wants them: NaN and infinities replaced by 0.
/// Borrows when the audio is already clean (the normal case).
pub(crate) fn finite_samples(samples: &[f32]) -> std::borrow::Cow<'_, [f32]> {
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

/// The descriptor that governs a loaded model.
///
/// `arch` alone is not enough for the parakeet family: BOTH the TDT batch
/// model and the Nemotron streaming model answer "parakeet". The
/// discriminator is `Capabilities::supports_streaming` (from the
/// `stt.capability.streaming` KV), NOT `variant`: arch/parakeet/model.cpp
/// documents the variant as descriptive metadata that "drives no behavior
/// decision", and it DEFAULTS to "tdt-0.6b-v2" when the GGUF omits
/// `stt.variant` — matching on it would route an unlabelled streaming model
/// into the batch contract.
fn descriptor_for_model(
    arch: &str,
    capabilities: &Capabilities,
) -> Option<&'static TranscoderDescriptor> {
    match arch {
        ARCH_WHISPER => Some(&TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO),
        ARCH_COHERE => Some(&COHERE_TRANSCRIBE),
        ARCH_COHERE_V2 => Some(&COHERE_TRANSCRIBE_V2),
        // A streaming parakeet belongs to TranscribeCppStreamingTranscoder;
        // returning None here makes the batch runtime refuse it typed rather
        // than decode it under a contract written for the offline model.
        ARCH_PARAKEET if !capabilities.supports_streaming => Some(&TRANSCRIBE_CPP_PARAKEET_TDT),
        ARCH_GRANITE_SPEECH => Some(&TRANSCRIBE_CPP_GRANITE_SPEECH),
        ARCH_VOXTRAL => Some(&TRANSCRIBE_CPP_VOXTRAL_MINI),
        ARCH_QWEN3_ASR => Some(&TRANSCRIBE_CPP_QWEN3_ASR),
        ARCH_CANARY_QWEN => Some(&TRANSCRIBE_CPP_CANARY_QWEN),
        ARCH_GRANITE5_CTC => Some(&TRANSCRIBE_CPP_GRANITE5_CTC),
        ARCH_GIGAAM => Some(&TRANSCRIBE_CPP_GIGAAM),
        // `moonshine_streaming` is deliberately absent: like voxtral_realtime
        // it belongs to the streaming transcoder.
        ARCH_MOONSHINE if !capabilities.supports_streaming => Some(&TRANSCRIBE_CPP_MOONSHINE),
        // `voxtral_realtime` and `granite_speech_nar` stay unmapped on
        // purpose: the first is streaming-only, the second is a
        // non-autoregressive variant that has not been measured. Loading one
        // fails typed with UnsupportedArchitecture instead of decoding under
        // a contract written for a different model class.
        _ => None,
    }
}

/// Backend/device resolution for EVERY transcribe.cpp load — the batch
/// runtime, the streaming transcoder, Cohere, and the Sortformer diarizer
/// (hence `pub`). A non-Auto backend request has NO silent CPU fallback in
/// transcribe.cpp (types.rs:174-175), so the probe happens here rather than
/// as a caught load failure. Vulkan first (Windows/Linux builds), Metal
/// second (Apple builds) — each is only ever available in the build that
/// linked it, so the order never picks a wrong device.
///
/// Call sites that reimplement this get it wrong in the same way twice over:
/// they read the backend off `options.device`, which is `None` in the default
/// Automatic mode, and fall back to a hardcoded Vulkan that no Apple build
/// can serve.
pub fn resolve_backend(options: &TranscribeCppLoadOptions) -> (Backend, Option<Device>) {
    if let Some(device) = &options.device {
        let backend = match device.kind.as_str() {
            "vulkan" => Some(Backend::Vulkan),
            "metal" => Some(Backend::Metal),
            "cuda" => Some(Backend::Cuda),
            "rocm" => Some(Backend::Rocm),
            _ => None,
        };
        if let Some(backend) = backend {
            return (backend, Some(device.clone()));
        }
        eprintln!(
            "transcribe.cpp: pinned device has no backend request; falling back to the automatic policy"
        );
    }
    let prefer_gpu = options.prefer_gpu && gpu_usable_on_this_target();
    if prefer_gpu && backend_available(Backend::Vulkan) {
        (Backend::Vulkan, None)
    } else if prefer_gpu && backend_available(Backend::Metal) {
        (Backend::Metal, None)
    } else {
        (Backend::Cpu, None)
    }
}

/// The iOS *simulator* links the very same Metal backend as the iPhone, and
/// `backend_available(Metal)` says yes — but its GPU (`MTLSimDevice`, no
/// simdgroup matmul, no shared buffers) cannot back ggml's tensors:
/// `ggml_metal_buffer_set_tensor` → `newBufferWithLength:` →
/// `_xpc_api_misuse`, SIGTRAP, whole app gone, as soon as a model larger
/// than Whisper Base is loaded (observed with Cohere). CPU is the
/// only backend that works there; the phone keeps Metal. `target_abi = "sim"`
/// is exactly the `aarch64-apple-ios-sim` triple.
const fn gpu_usable_on_this_target() -> bool {
    !cfg!(all(target_os = "ios", target_abi = "sim"))
}

impl TranscoderSpec for TranscribeCppRuntime {
    fn descriptor(&self) -> &'static TranscoderDescriptor {
        self.descriptor
    }
}

impl BatchTranscoderSpec for TranscribeCppRuntime {}

impl BatchTranscoder for TranscribeCppRuntime {
    type Error = TranscribeCppError;

    fn descriptor(&self) -> &'static TranscoderDescriptor {
        self.descriptor
    }

    fn transcribe_window(
        &mut self,
        mono_pcm_16khz: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, Self::Error> {
        if mono_pcm_16khz.len() as SampleIndex != window.audio.len() {
            return Err(TranscribeCppError::AudioLengthMismatch {
                expected_samples: window.audio.len(),
                actual_samples: mono_pcm_16khz.len(),
            });
        }
        let transcript = self.transcribe(mono_pcm_16khz)?;
        let timed = word_rows_are_usable(transcript.timestamp_kind, &transcript.words);
        self.last_words_were_timed = timed;
        if timed {
            // Return EVERY decoded word, sanitized. The rolling path filters
            // nothing here: the stabilizer owns eligibility, exactly as
            // transcoders/whisper.rs::collect_words does.
            Ok(map_word_rows(&transcript.words, &transcript.tokens, window))
        } else {
            // No usable alignment: fall back on proportional positions over
            // the whole window, the same projection the untimed Cohere path
            // uses. Nothing is filtered here: the long-form seam logic owns
            // eligibility, and needs the words heard in the repeated prefix.
            let text = transcript.text.trim();
            if text.is_empty() {
                return Ok(Vec::new());
            }
            Ok(spread_untimed_words(text, window))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host loads this on a blocking thread and stores it behind an async mutex.
    #[test]
    fn the_runtime_can_move_between_threads() {
        fn assert_send<T: Send>() {}
        assert_send::<TranscribeCppRuntime>();
    }

    /// Mirrors `TranscribeCppRuntime::arm_cancel_token`'s swap without a real
    /// model (loading one needs a GGUF file): a cancel aimed at a run that has
    /// already finished must never carry over and abort the run that
    /// replaces it, but the SAME handle must still reach whichever run is
    /// actually current.
    #[test]
    fn a_cancel_before_the_next_run_is_armed_does_not_carry_over() {
        let current = Arc::new(Mutex::new(CancelToken::new()));
        let handle = CancelHandle {
            current: Arc::clone(&current),
        };

        // A caller cancels between runs (or before the very first one).
        handle.cancel_in_flight();
        assert!(current.lock().unwrap().is_cancelled());

        // The runtime arms a FRESH, un-cancelled token for the next run —
        // exactly what `arm_cancel_token` does before every `session.run`.
        let next_run_token = CancelToken::new();
        *current.lock().unwrap() = next_run_token.clone();

        assert!(
            !next_run_token.is_cancelled(),
            "a stale cancel must never reach the next run's token"
        );

        // But the handle still reaches whichever token is current: cancelling
        // again DOES abort the run that is actually installed now.
        handle.cancel_in_flight();
        assert!(next_run_token.is_cancelled());
    }

    fn caps_with(supports_streaming: bool) -> Capabilities {
        Capabilities {
            native_sample_rate: SAMPLE_RATE_HZ as i32,
            languages: Vec::new(),
            translate_target_languages: Vec::new(),
            max_timestamp_kind: TimestampKind::Token,
            supports_language_detect: false,
            supports_translate: false,
            supports_streaming,
            supports_spec_decode: false,
            max_audio_ms: 0,
        }
    }

    /// Both the TDT batch model and the Nemotron streaming model answer
    /// `arch() == "parakeet"`; only `supports_streaming` may split them.
    #[test]
    fn descriptor_for_model_routes_parakeet_by_streaming_capability() {
        assert_eq!(
            descriptor_for_model(ARCH_PARAKEET, &caps_with(false)).map(|d| d.id),
            Some(TRANSCRIBE_CPP_PARAKEET_TDT.id)
        );
        assert!(descriptor_for_model(ARCH_PARAKEET, &caps_with(true)).is_none());
    }

    #[test]
    fn finite_samples_borrows_clean_audio_and_zeroes_bad_samples() {
        let clean = [0.1_f32, -0.2, 0.0];
        assert!(matches!(
            finite_samples(&clean),
            std::borrow::Cow::Borrowed(_)
        ));
        let dirty = [0.5_f32, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.5];
        assert_eq!(&*finite_samples(&dirty), &[0.5, 0.0, 0.0, 0.0, -0.5]);
    }

    #[test]
    fn cohere_routes_to_its_own_descriptor_not_a_generic_one() {
        assert_eq!(
            descriptor_for_model(ARCH_COHERE, &caps_with(false)).map(|d| d.id),
            Some(COHERE_TRANSCRIBE.id)
        );
    }

    #[test]
    fn only_cohere_v2_asks_for_the_clean_style() {
        assert_eq!(transcript_style_for(ARCH_COHERE_V2), TranscriptStyle::Clean);
        assert_eq!(transcript_style_for(ARCH_COHERE), TranscriptStyle::Default);
        assert_eq!(transcript_style_for(ARCH_WHISPER), TranscriptStyle::Default);
    }

    #[test]
    fn gigaam_routes_to_its_own_descriptor() {
        assert_eq!(
            descriptor_for_model(ARCH_GIGAAM, &caps_with(false)).map(|d| d.id),
            Some(TRANSCRIBE_CPP_GIGAAM.id)
        );
    }

    #[test]
    fn cohere_v2_routes_to_its_own_descriptor() {
        assert_eq!(
            descriptor_for_model(ARCH_COHERE_V2, &caps_with(false)).map(|d| d.id),
            Some(COHERE_TRANSCRIBE_V2.id)
        );
    }
}
