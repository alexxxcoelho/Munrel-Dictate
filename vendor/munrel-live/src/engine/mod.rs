// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Engine adapter over the decoder-agnostic `munrel-stt-v2` runtimes.
//!
//! Errors are reported as [`LiveError`]. Configuration the adapters need is
//! passed in explicitly: [`UnifiedSttEngine::apply_tuning`] and
//! [`UnifiedSttEngine::set_vocabulary_prompt`]. The Silero path comes from
//! [`crate::models`].
//!
//! ONE adapter covers every local GGUF family: `V2TranscribeCppEngine`
//! (Whisper, Parakeet, Granite, Voxtral, Qwen3-ASR, Canary-Qwen, Cohere), picked
//! by the loaded file's `general.architecture` rather than by a registry
//! family string.
//!
//! `V2NemotronEngine` (native streaming) is the one remaining engine on a
//! different runtime (the streaming transcoder).

pub mod family;
mod gate;
mod nemotron;
pub mod slot;
// Windows links transcribe.cpp with Vulkan, macOS with Metal, iOS with the
// CPU-only backend (per-target `munrel-stt-v2` features); Linux waits on its
// Vulkan toolchain deps.
#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
mod transcribe_cpp;

use crate::engine::family::ModelFamily;
use crate::error::LiveError;
use crate::types::{TranscriptionResult, TranscriptionSegment, WordTiming};
use munrel_stt_v2::{
    is_gguf_file, CommitPolicy, DecodeWindow, SampleSpan, StabilizationConfig, TimedWord,
};
use nemotron::V2NemotronEngine;
use std::path::{Path, PathBuf};
#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
))]
use transcribe_cpp::V2TranscribeCppEngine;

// The one native-streaming session type lives with its engine; re-exported so
// `crate::engine::NativeSttSessionV2` resolves.
pub use nemotron::{NativeSttSessionV2, StreamFinishState};

#[allow(
    clippy::large_enum_variant,
    reason = "one engine per session, never moved in a hot path"
)]
pub enum UnifiedSttEngine {
    Nemotron(V2NemotronEngine),
    /// Any transcribe.cpp family (Whisper, Parakeet TDT batch, Cohere,
    /// Granite, Voxtral, Qwen3-ASR, Canary-Qwen). The GGUF's own
    /// architecture — and, for Parakeet, its streaming capability — picks
    /// the descriptor; the adapter never branches on which family it is.
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    TranscribeCpp(V2TranscribeCppEngine),
}

impl UnifiedSttEngine {
    pub fn from_model_path(model_path: PathBuf) -> Result<Self, LiveError> {
        Self::from_model_family_and_path(ModelFamily::Unknown, model_path)
    }

    pub fn from_model_family_and_path(
        family: ModelFamily,
        model_path: PathBuf,
    ) -> Result<Self, LiveError> {
        match family {
            // Whisper, Parakeet and the attention decoders are ONE engine:
            // the loaded GGUF's `general.architecture` picks the descriptor
            // and the label. There is no per-family adapter to route to; a
            // per-family split is what would let one family get a silence gate
            // while another decoded silence.
            // Cohere too: it is one more arch (`cohere_asr`) of the generic
            // runtime, with its own language rule enforced there.
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            ModelFamily::Whisper
            | ModelFamily::Parakeet
            | ModelFamily::TranscribeCpp
            | ModelFamily::Cohere => {
                V2TranscribeCppEngine::load(model_path).map(Self::TranscribeCpp)
            }
            ModelFamily::Nemotron => V2NemotronEngine::load(model_path).map(Self::Nemotron),
            #[cfg(not(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            )))]
            ModelFamily::Whisper
            | ModelFamily::Parakeet
            | ModelFamily::TranscribeCpp
            | ModelFamily::Cohere => Err(LiveError::stt(
                "This model family needs a transcribe.cpp build (Windows/macOS/iOS today)",
            )),
            ModelFamily::Unknown if model_path.is_dir() => Err(LiveError::stt(format!(
                "'{}' is an ONNX model directory. Munrel now runs every speech model through \
                 transcribe.cpp and only reads .gguf weights — re-download this model from \
                 Settings › Models.",
                model_path.display()
            ))),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            ModelFamily::Unknown if is_gguf_file(&model_path) => {
                V2TranscribeCppEngine::load(model_path).map(Self::TranscribeCpp)
            }
            // Anything else with no usable family: let the engine say why —
            // its `.bin` message names the fix (re-download as GGUF).
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            ModelFamily::Unknown => {
                V2TranscribeCppEngine::load(model_path).map(Self::TranscribeCpp)
            }
            #[cfg(not(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            )))]
            ModelFamily::Unknown => Err(LiveError::stt(
                "Local speech models need a transcribe.cpp build (Windows/macOS/iOS today)",
            )),
        }
    }

    /// Deliberately a no-op. Context terms are not handed to the transcoder:
    /// an `initial_prompt` makes whisper CONTINUE the prompt instead of
    /// transcribing what it hears, and Cohere/Voxtral/Qwen3 have no prompt
    /// input at all. Context terms are consumed downstream instead, by
    /// post-processing.
    pub fn set_context_terms(&mut self, _terms: Vec<String>) {}

    /// Text already committed in this take, handed to the decoder as part of
    /// its `initial_prompt` on the next decode.
    ///
    /// A live segment is cut in silence and decoded alone, so nothing tells
    /// the decoder how the previous segment ended — the same name or figure
    /// comes back spelled differently across a cut. Only transcribe.cpp's
    /// whisper family actually attaches an initial prompt to a run; every
    /// other family stores it and ignores it, exactly as it already ignores
    /// the vocabulary prompt.
    pub fn set_text_context(&mut self, previous_text: &str) {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.set_text_context(previous_text),
            _ => {}
        }
    }

    pub fn transcribe_window(
        &mut self,
        audio: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, LiveError> {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            // `decode` applies the vocabulary prompt (`set_vocabulary_prompt`)
            // before each window; calling the runtime directly would skip it.
            Self::TranscribeCpp(engine) => engine.decode(audio, window),
            Self::Nemotron(engine) => {
                let result = engine.transcribe(audio)?;
                let text = result.text.trim().to_owned();
                Ok((!text.is_empty())
                    .then(|| TimedWord::new(text, window.eligible.start, window.eligible.end))
                    .into_iter()
                    .collect())
            }
        }
    }

    pub fn transcribe(&mut self, audio: &[f32]) -> Result<TranscriptionResult, LiveError> {
        if let Self::Nemotron(engine) = self {
            return engine.transcribe(audio);
        }
        let started = std::time::Instant::now();
        let (words, stats) =
            self.transcribe_window_long_form_reporting(audio, whole_audio_window(audio.len()))?;
        let result = result_from_words(
            words,
            &stats.seams,
            self.language(),
            started.elapsed().as_millis() as u64,
        );
        // This is the whole-file entry point — file import and the simple
        // pipeline both arrive here — so it is where a collapsed decode can
        // still be noticed if a model's declared limit ever turns out to be
        // wrong. Log only: the dictation Stop path owns the user-facing
        // reporting, and a warning raised twice for one recording teaches
        // people to ignore it.
        let plausibility = munrel_stt_v2::assess(&result.text, audio.len());
        if let Some(suspicion) = plausibility.describe() {
            tracing::warn!(
                engine = self.engine_type(),
                words = plausibility.words,
                audio_seconds = plausibility.audio_seconds,
                "{suspicion}"
            );
        }
        Ok(result)
    }

    pub fn transcribe_batch(&mut self, audio: &[f32]) -> Result<TranscriptionResult, LiveError> {
        self.transcribe(audio)
    }

    pub fn transcribe_stop_tail(
        &mut self,
        audio: &[f32],
    ) -> Result<TranscriptionResult, LiveError> {
        self.transcribe(audio)
    }

    /// A cross-thread handle able to abort whichever decode is currently in
    /// flight on this engine, for engines whose runtime supports cooperative
    /// cancellation (today: every transcribe.cpp GGUF family — Whisper,
    /// Parakeet, Granite, Voxtral, Qwen3-ASR, Canary-Qwen). `None` for the
    /// others (Cohere, Nemotron): cancelling them is simply a no-op there, and
    /// an aborted preview is treated exactly like any other failed one.
    ///
    /// Get this ONCE, while the engine's lock is free (e.g. at the start of a
    /// recording loop) — the handle stays valid and lock-free for
    /// the rest of the take, which is what makes it usable to interrupt a
    /// decode that is holding that very lock.
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    pub fn cancel_handle(&self) -> Option<munrel_stt_v2::CancelHandle> {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => Some(engine.cancel_handle()),
            _ => None,
        }
    }

    pub fn model_path(&self) -> &Path {
        match self {
            Self::Nemotron(engine) => engine.model_path(),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.model_path(),
        }
    }

    pub fn warmup(&mut self) {
        let warmed = match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.warmup(),
            Self::Nemotron(engine) => engine.warmup(),
        };
        if let Err(error) = warmed {
            tracing::warn!(%error, engine = self.engine_type(), "STT warmup failed");
        }
    }

    pub fn engine_type(&self) -> &'static str {
        match self {
            Self::Nemotron(engine) => engine.engine_type(),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.engine_type(),
        }
    }

    /// Every batch decoder now renders through the VAD tier: replaceable
    /// previews for display, committed segments cut where the batch planner
    /// cuts a file (`VadBatchSession`). The rolling word-level
    /// stabilizer used to be the path of the families with word timestamps
    /// (whisper), but its final text depended on wall-clock pacing — under
    /// load, windows were skipped and commits changed — and it had no batch
    /// equivalent to compare against. Only a natively streaming runtime keeps
    /// its own path.
    pub fn uses_vad_batch_previews(&self) -> bool {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(_) => true,
            _ => false,
        }
    }

    /// Language the last decode actually ran in, when the runtime reports one.
    ///
    /// On the `auto` setting whisper re-decides per decode; a take that changes
    /// its mind rewrites words the reader has already accepted, which is
    /// indistinguishable from a stabilizer bug unless this is recorded.
    pub fn last_decoded_language(&self) -> Option<&str> {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.last_language(),
            _ => None,
        }
    }

    pub fn runtime_generation(&self) -> &'static str {
        "v2-direct"
    }

    /// Static identity of the loaded decoder — carries its declared limits.
    pub fn descriptor(&self) -> &'static munrel_stt_v2::TranscoderDescriptor {
        match self {
            Self::Nemotron(engine) => engine.descriptor(),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.descriptor(),
        }
    }

    /// Longest audio one decode call may receive.
    ///
    /// The descriptor states the MEASURED limit; a loaded GGUF may declare a
    /// HARDER one of its own (`Capabilities::max_audio_ms`). Take the
    /// stricter of the two, so a model that would reject over-length input
    /// with `TRANSCRIBE_ERR_INPUT_TOO_LONG` gets chunked instead of failing
    /// the take.
    pub fn max_decode_samples(&self) -> Option<u64> {
        let declared = self.descriptor().max_decode_samples;
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        let runtime_limit = match self {
            Self::TranscribeCpp(engine) => engine.max_decode_samples(),
            _ => None,
        };
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        let runtime_limit = None;
        match (declared, runtime_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether this chunk is worth decoding, for engines whose descriptor asks
    /// for a silence gate. Engines that do not ask always answer `true`, so
    /// the caller never has to know which is which.
    fn chunk_has_speech(&mut self, chunk: &[f32]) -> bool {
        match self {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.has_speech(chunk),
            _ => true,
        }
    }

    /// Decode a window, splitting it when the model cannot take it whole.
    ///
    /// This is the one place long input is handled, so no caller can forget:
    /// live previews, the authoritative Stop decode and file import all reach
    /// their runtime through it. Models that walk long input themselves
    /// declare no limit and pass straight through.
    pub fn transcribe_window_long_form(
        &mut self,
        audio: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, LiveError> {
        self.transcribe_window_long_form_reporting(audio, window)
            .map(|(words, _)| words)
    }

    /// [`Self::transcribe_window_long_form`], plus where the planner cut:
    /// the seams let a caller rebuild the planner's blocks from the words.
    pub fn transcribe_window_long_form_reporting(
        &mut self,
        audio: &[f32],
        window: DecodeWindow,
    ) -> Result<(Vec<TimedWord>, munrel_stt_v2::LongFormStats), LiveError> {
        let limit = self.max_decode_samples();
        // Splitting long audio creates chunks that can contain no speech at
        // all — a pause between two sentences of a dictation is enough. A
        // decoder that must emit something for whatever it is handed will fill
        // those with memorised phrases, so the descriptor says which models
        // need the chunk withheld instead.
        let gate = self.descriptor().silence_gate_required;
        let mut skipped = 0_usize;
        let (words, stats) = munrel_stt_v2::decode_long_form_reporting(
            audio,
            window,
            munrel_stt_v2::SAMPLE_RATE_HZ,
            limit,
            |chunk, chunk_window| {
                if gate && !self.chunk_has_speech(chunk) {
                    skipped += 1;
                    return Ok(Vec::new());
                }
                self.transcribe_window(chunk, chunk_window)
            },
        )?;
        if skipped > 0 {
            tracing::debug!(
                engine = self.engine_type(),
                skipped,
                "Silence gate withheld chunks from the decoder"
            );
        }
        if stats.chunks > 1 {
            // Where the cuts fell, so an odd word near a boundary can be
            // attributed instead of guessed at from word positions.
            tracing::info!(
                chunks = stats.chunks,
                words_dropped_at_boundaries = stats.words_dropped_at_boundaries,
                seams_ms = ?stats
                    .seams
                    .iter()
                    .map(|seam| {
                        let ms = |samples: u64| samples * 1_000 / munrel_stt_v2::SAMPLE_RATE_HZ as u64;
                        (ms(seam.at), seam.kind, ms(seam.pause_samples))
                    })
                    .collect::<Vec<_>>(),
                "Long-form decode split the recording"
            );
        }
        Ok((words, stats))
    }

    pub fn batch_window_config(&self) -> munrel_stt_v2::WindowConfig {
        munrel_stt_v2::WindowConfig::default()
    }

    /// How a live hypothesis becomes settled text. The same for every model,
    /// deliberately.
    ///
    /// An eviction-based policy, which settles a word only once its audio has
    /// left the rolling window, would leave nothing displayable for the first
    /// thirty seconds of a take with a 30-second window. Hence agreement-based
    /// settling here.
    ///
    /// Agreement between two consecutive decodes is what settles a word here,
    /// which needs no timestamps and so suits the untimed decoder as well as
    /// the timed ones. It costs nothing in accuracy: Stop rebuilds the saved
    /// transcript from a fresh decode of the whole recording, so an early
    /// display commitment can never reach the text that is kept.
    pub fn batch_stabilization_config(&self) -> StabilizationConfig {
        Self::stabilization_for_live_display()
    }

    /// The policy itself, reachable without a loaded model so it can be tested.
    fn stabilization_for_live_display() -> StabilizationConfig {
        StabilizationConfig {
            commit_policy: CommitPolicy::LocalAgreement {
                required_hypotheses: 2,
                // A word must be a second behind the head before it settles,
                // so the decoder's unstable right edge is never displayed as
                // final.
                min_word_age_samples: munrel_stt_v2::SAMPLE_RATE_HZ as u64,
            },
            ..StabilizationConfig::default()
        }
    }

    pub fn target_sample_rate(&self) -> u32 {
        16_000
    }

    pub fn backend_name(&self) -> &str {
        match self {
            Self::Nemotron(engine) => engine.backend_name(),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.backend_name(),
        }
    }

    /// True when the loaded engine runs Cohere ASR v1 (`cohere_asr`), which
    /// requires a concrete per-call language and has no native `"auto"`
    /// detection. Cohere Transcribe 2 (`cohere_v2`) handles `"auto"` natively
    /// and does not need the external language-ID switcher.
    pub fn is_cohere(&self) -> bool {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            return engine.runtime.arch() == munrel_stt_v2::ARCH_COHERE;
        }
        false
    }

    pub fn set_language(&mut self, language: &str) {
        match self {
            Self::Nemotron(engine) => engine.set_language(language),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => {
                // Cohere cannot autodetect: its language must be a concrete
                // one of its 14. A refused value is logged loudly and the
                // previous language is kept — a silent downgrade would give
                // transcripts in the wrong language with no visible warning.
                if engine.runtime.arch() == munrel_stt_v2::ARCH_COHERE {
                    match munrel_stt_v2::normalize_cohere_language(language) {
                        Ok(normalized) => engine.runtime.set_language(Some(normalized)),
                        Err(rejected) => tracing::error!(
                            requested = %language,
                            %rejected,
                            "Cohere language was rejected — keeping previous language"
                        ),
                    }
                    return;
                }
                // Cohere Transcribe 2 supports native autodetect (`None`) and
                // its 14 primary ISO-639-1 codes (`fr-FR` -> `fr`). An
                // unsupported explicit language falls back to native auto so a
                // run does not fail with `UnsupportedLanguage`.
                if engine.runtime.arch() == munrel_stt_v2::ARCH_COHERE_V2 {
                    let trimmed = language.trim();
                    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
                        engine.runtime.set_language(None);
                    } else {
                        match munrel_stt_v2::normalize_cohere_language(trimmed) {
                            Ok(normalized) => engine.runtime.set_language(Some(normalized)),
                            Err(rejected) => {
                                tracing::warn!(
                                    requested = %language,
                                    %rejected,
                                    "Cohere 2 language unsupported — falling back to autodetect"
                                );
                                engine.runtime.set_language(None);
                            }
                        }
                    }
                    return;
                }
                // "auto" (and empty) mean autodetect, which the runtime
                // spells `None` — there is no "auto" string on that side.
                let hint = Some(language)
                    .filter(|value| !value.is_empty() && *value != "auto")
                    .map(ToOwned::to_owned);
                engine.runtime.set_language(hint);
            }
        }
    }

    pub fn language(&self) -> Option<String> {
        match self {
            Self::Nemotron(engine) => engine.language(),
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.language(),
        }
    }

    pub fn set_enable_timestamps(&mut self, enabled: bool) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            engine.timestamps_enabled = enabled;
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        let _ = enabled;
    }

    pub fn timestamps_enabled(&self) -> bool {
        match self {
            Self::Nemotron(_) => false,
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            ))]
            Self::TranscribeCpp(engine) => engine.timestamps_enabled,
        }
    }

    pub fn set_word_timestamps(&mut self, enabled: bool) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            engine.word_timestamps_enabled = enabled;
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        let _ = enabled;
    }

    pub fn word_timestamps_enabled(&self) -> bool {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        {
            matches!(self, Self::TranscribeCpp(engine) if engine.word_timestamps_enabled)
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        {
            false
        }
    }

    /// The `stt_*` tuning knobs. Every GGUF family loads through one engine,
    /// so the knobs reach every family.
    pub fn apply_tuning(&mut self, tuning: &crate::types::SttTuning) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            engine.apply_tuning(tuning);
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        let _ = tuning;
    }

    /// The user's vocabulary terms, handed to whisper-family decodes as the
    /// `initial_prompt`. Other families ignore it.
    pub fn set_vocabulary_prompt(&mut self, prompt: Option<String>) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            engine.set_vocabulary_prompt(prompt);
            return;
        }
        let _ = prompt;
    }

    pub fn set_vad_model_path(&mut self, path: Option<PathBuf>) {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        if let Self::TranscribeCpp(engine) = self {
            engine.vad_model_path = path;
            return;
        }
        let _ = path;
    }

    pub fn is_vad_enabled(&self) -> bool {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        {
            matches!(self, Self::TranscribeCpp(engine) if engine.vad_model_path.as_ref().is_some_and(|path| path.is_file()))
        }
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        {
            false
        }
    }

    pub fn is_native_streaming(&self) -> bool {
        matches!(self, Self::Nemotron(_))
    }

    pub fn start_native_stream(&self) -> Result<NativeSttSessionV2, LiveError> {
        match self {
            Self::Nemotron(engine) => engine.start_stream(),
            _ => Err(LiveError::stt(
                "The active STT model is not native streaming",
            )),
        }
    }
}

/// Which engine adapters a build actually links.
///
/// Taken as a value rather than read from `cfg` at every use so the
/// per-platform truth table is testable on any host, and no surface has to
/// restate the rule on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineSupport {
    /// transcribe.cpp is linked: the GGUF families (Whisper, Parakeet, and the
    /// attention decoders — Granite, Voxtral, Qwen3-ASR, Canary-Qwen).
    pub transcribe_cpp: bool,
    /// The ONNX stack is linked: `ort` + silero (the silence gate) and the
    /// native-streaming transcoder (Nemotron), which needs a Vulkan/Metal
    /// backend.
    pub onnx_stack: bool,
}

impl EngineSupport {
    /// What THIS build links, from the same `cfg`s
    /// [`UnifiedSttEngine::from_model_family_and_path`] dispatches on.
    pub const fn current() -> Self {
        Self {
            transcribe_cpp: cfg!(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            )),
            onnx_stack: cfg!(any(target_os = "windows", target_os = "macos")),
        }
    }

    /// The mobile build: transcribe.cpp (Metal, static) WITHOUT the ort/silero
    /// subtree, since `ort` ships no iOS binaries.
    pub const MOBILE: Self = Self {
        transcribe_cpp: true,
        onnx_stack: false,
    };

    /// Windows/macOS: everything.
    pub const FULL: Self = Self {
        transcribe_cpp: true,
        onnx_stack: true,
    };

    /// Linux today: no transcribe.cpp backend vetted yet.
    pub const NONE: Self = Self {
        transcribe_cpp: false,
        onnx_stack: false,
    };
}

/// Can a build with `support` load a model of that family?
pub fn family_runs_with(family: ModelFamily, support: EngineSupport) -> bool {
    match family {
        // Cohere is a transcribe.cpp arch too (`cohere_asr`); the ort tree
        // only ever fed its silence gate, which mobile stubs fail-open.
        ModelFamily::Whisper
        | ModelFamily::Parakeet
        | ModelFamily::TranscribeCpp
        | ModelFamily::Cohere => support.transcribe_cpp,
        ModelFamily::Nemotron => support.onnx_stack,
        // An unrecognised `family` string is not a refusal: the loader sniffs
        // the file (`is_gguf_file`) and picks an engine. Reporting it as
        // unusable would hide a model this build can very likely run.
        ModelFamily::Unknown => true,
    }
}

/// Can THIS build load a model of that family?
///
/// The catalog reports this per row so no surface has to restate the rule in
/// its own language and drift from it.
pub fn family_is_runnable(family: ModelFamily) -> bool {
    family_runs_with(family, EngineSupport::current())
}

fn whole_audio_window(samples: usize) -> DecodeWindow {
    let span = SampleSpan::new(0, samples as u64);
    DecodeWindow {
        audio: span,
        context: SampleSpan::new(0, 0),
        eligible: span,
        unstable_tail: SampleSpan::new(samples as u64, samples as u64),
    }
}

/// One `TranscriptionSegment` per planner block (`seams` from the long-form
/// decode), so post-processing can group whole blocks instead of cutting
/// the text blind; one segment for the whole take when nothing was split.
fn result_from_words(
    words: Vec<TimedWord>,
    seams: &[munrel_stt_v2::Seam],
    language: Option<String>,
    elapsed: u64,
) -> TranscriptionResult {
    let text = munrel_stt_v2::words_to_text(&words);
    let segments = munrel_stt_v2::blocks(&words, seams)
        .into_iter()
        .filter(|block| !block.words.is_empty())
        .map(|block| TranscriptionSegment {
            text: munrel_stt_v2::words_to_text(block.words),
            start_ms: samples_to_ms(block.words.first().unwrap().span.start),
            end_ms: samples_to_ms(block.words.last().unwrap().span.end),
            speaker_id: 0,
            words: Some(
                block
                    .words
                    .iter()
                    .map(|word| WordTiming {
                        text: word.text.clone(),
                        start_ms: samples_to_ms(word.span.start),
                        end_ms: samples_to_ms(word.span.end),
                    })
                    .collect(),
            ),
        })
        .collect();
    TranscriptionResult {
        text,
        detected_language: language,
        processing_time_ms: elapsed,
        segments,
    }
}

fn result_from_text(
    text: String,
    samples: usize,
    language: Option<String>,
    elapsed: u64,
) -> TranscriptionResult {
    let text = text.trim().to_owned();
    let segments = (!text.is_empty())
        .then(|| TranscriptionSegment {
            text: text.clone(),
            start_ms: 0,
            end_ms: samples_to_ms(samples as u64),
            speaker_id: 0,
            words: None,
        })
        .into_iter()
        .collect();
    TranscriptionResult {
        text,
        detected_language: language,
        processing_time_ms: elapsed,
        segments,
    }
}

fn samples_to_ms(samples: u64) -> i64 {
    (samples.saturating_mul(1_000) / 16_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the policy that decides when a live word stops being revisable.
    ///
    /// Window eviction would settle a word only once its audio has left the
    /// rolling window, leaving nothing displayable for the first thirty seconds
    /// of a take with a 30-second window. A silent revert to that policy would
    /// be a visible regression, so this test pins the agreement-based policy.
    #[test]
    fn a_live_word_settles_on_agreement_and_not_on_leaving_the_window() {
        let config = UnifiedSttEngine::stabilization_for_live_display();

        match config.commit_policy {
            CommitPolicy::LocalAgreement {
                required_hypotheses,
                min_word_age_samples,
            } => {
                assert_eq!(required_hypotheses, 2, "two decodes must agree");
                assert_eq!(
                    min_word_age_samples,
                    munrel_stt_v2::SAMPLE_RATE_HZ as u64,
                    "a word settles only once it is a second behind the head"
                );
            }
            other => panic!("live display must not depend on window eviction: {other:?}"),
        }
    }
}

#[cfg(test)]
mod runnable_tests {
    use super::*;

    const EVERY_FAMILY: [ModelFamily; 6] = [
        ModelFamily::Whisper,
        ModelFamily::Parakeet,
        ModelFamily::Nemotron,
        ModelFamily::Cohere,
        ModelFamily::TranscribeCpp,
        ModelFamily::Unknown,
    ];

    /// The mobile truth table, asserted on whatever host runs the suite, so it
    /// can be checked without a device.
    #[test]
    fn mobile_runs_the_gguf_families_but_not_the_onnx_ones() {
        let m = EngineSupport::MOBILE;
        assert!(family_runs_with(ModelFamily::Whisper, m));
        assert!(family_runs_with(ModelFamily::Parakeet, m));
        assert!(family_runs_with(ModelFamily::TranscribeCpp, m));
        assert!(family_runs_with(ModelFamily::Cohere, m));
        assert!(!family_runs_with(ModelFamily::Nemotron, m));
    }

    #[test]
    fn a_full_desktop_build_runs_every_family() {
        for family in EVERY_FAMILY {
            assert!(
                family_runs_with(family, EngineSupport::FULL),
                "{family:?} must be runnable on a full build"
            );
        }
    }

    /// Linux links no transcribe.cpp backend yet: every engine family is out,
    /// and only the sniff-the-file fallback survives.
    #[test]
    fn a_build_with_no_backend_refuses_every_declared_family() {
        for family in EVERY_FAMILY {
            let expected = family == ModelFamily::Unknown;
            assert_eq!(
                family_runs_with(family, EngineSupport::NONE),
                expected,
                "{family:?}"
            );
        }
    }

    /// An unknown family must never be filtered out: the loader sniffs the
    /// file and usually succeeds, so refusing it would hide a working model.
    #[test]
    fn an_unknown_family_is_never_refused() {
        for support in [
            EngineSupport::FULL,
            EngineSupport::MOBILE,
            EngineSupport::NONE,
        ] {
            assert!(family_runs_with(ModelFamily::Unknown, support));
        }
    }

    /// `current()` must agree with the constant that describes this platform,
    /// so the two never drift.
    #[test]
    fn current_matches_the_platform_constant() {
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))]
        assert_eq!(EngineSupport::current(), EngineSupport::FULL);
        #[cfg(not(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        )))]
        assert_eq!(EngineSupport::current(), EngineSupport::NONE);
    }
}
