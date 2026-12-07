// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The transcribe.cpp GGUF adapter — every local speech family Munrel runs.
//!
//! The vocabulary prompt and the `stt_*` knobs are explicit inputs
//! (`set_vocabulary_prompt`, `apply_tuning`) rather than globals.
//!
//! One adapter for the whole class: Whisper, Parakeet, and the attention
//! decoders (Granite, Voxtral, Qwen3-ASR, Canary-Qwen). The loaded GGUF's
//! `general.architecture` picks the descriptor, the display name and the
//! silence-gate contract, so the adapter never branches on the family.
//!
//! Every family gets the silence gate and every family gets the tuning knobs
//! that transcribe.cpp actually honours.

use super::gate::SilenceGate;
use crate::error::LiveError;
use munrel_stt_v2::{
    BatchTranscoder, DecodeWindow, TimedWord, TranscribeCppConfig, TranscribeCppLoadOptions,
    TranscribeCppRuntime,
};
use std::path::{Path, PathBuf};

pub struct V2TranscribeCppEngine {
    pub(super) runtime: TranscribeCppRuntime,
    gate: SilenceGate,
    /// Export/display preference, not a decode setting — see [`Self::decode`].
    pub(super) timestamps_enabled: bool,
    pub(super) word_timestamps_enabled: bool,
    pub(super) vad_model_path: Option<PathBuf>,
    backend_name: String,
    /// Tail of the text already committed in the current take — see
    /// [`Self::set_text_context`].
    text_context: String,
    /// The user's vocabulary terms as an `initial_prompt` (the host passes
    /// it in).
    vocabulary_prompt: Option<String>,
}

impl V2TranscribeCppEngine {
    pub(super) fn load(model_path: PathBuf) -> Result<Self, LiveError> {
        // The one shape this runtime cannot read. Worth its own message
        // because the file is a leftover from the whisper.cpp era and the
        // user's fix is a re-download, not a setting.
        if !munrel_stt_v2::is_gguf_file(&model_path) {
            return Err(LiveError::stt(format!(
                "'{}' is a whisper.cpp .bin model. Munrel now runs every speech model through \
                 transcribe.cpp and only reads .gguf weights — re-download this model from \
                 Settings › Models.",
                model_path.display()
            )));
        }

        let (prefer_gpu, device) =
            munrel_stt_v2::resolve_transcribe_cpp_device(&munrel_stt_v2::preference());
        let runtime = TranscribeCppRuntime::load_with(
            &model_path,
            TranscribeCppConfig::default(),
            TranscribeCppLoadOptions {
                prefer_gpu,
                n_threads: 0,
                device,
            },
        )
        .map_err(|error| LiveError::stt(format!("Failed to load transcribe.cpp model: {error}")))?;

        tracing::info!(
            arch = runtime.arch(),
            variant = runtime.variant(),
            backend = runtime.backend_name(),
            word_timestamps = runtime.produces_word_timestamps(),
            max_audio_ms = runtime.max_audio_ms(),
            "Loaded GGUF through transcribe.cpp"
        );
        if runtime.max_audio_ms() > 0 && runtime.descriptor().max_decode_samples.is_none() {
            // The descriptor promises the runtime walks long input itself. A
            // GGUF that declares a ceiling contradicts that, and a
            // contradiction here means long recordings get rejected instead
            // of chunked.
            tracing::warn!(
                arch = runtime.arch(),
                max_audio_ms = runtime.max_audio_ms(),
                "GGUF declares an audio ceiling but its descriptor declares none"
            );
        }

        let gate = SilenceGate::load(engine_label(runtime.arch()));
        let backend_name = runtime.backend_name().to_owned();
        Ok(Self {
            runtime,
            gate,
            timestamps_enabled: true,
            word_timestamps_enabled: true,
            vad_model_path: None,
            backend_name,
            text_context: String::new(),
            vocabulary_prompt: None,
        })
    }

    pub(super) fn has_speech(&mut self, chunk: &[f32]) -> bool {
        self.gate.has_speech(chunk)
    }

    pub(super) fn model_path(&self) -> &Path {
        self.runtime.model_path()
    }

    /// A cross-thread handle that can abort whichever decode is currently in
    /// flight on this engine's runtime, without needing the `AppState` mutex
    /// that guards it for the whole duration of a decode. Get it once while
    /// that lock is free (e.g. at the start of a recording loop); it stays
    /// valid across every later run.
    pub(super) fn cancel_handle(&self) -> munrel_stt_v2::CancelHandle {
        self.runtime.cancel_handle()
    }

    pub(super) fn backend_name(&self) -> &str {
        &self.backend_name
    }

    /// Static identity of the loaded decoder — carries its declared limits.
    pub(super) fn descriptor(&self) -> &'static munrel_stt_v2::TranscoderDescriptor {
        BatchTranscoder::descriptor(&self.runtime)
    }

    /// Longest audio one decode may receive, as the LOADED GGUF declares it.
    pub(super) fn max_decode_samples(&self) -> Option<u64> {
        self.runtime.max_decode_samples()
    }

    /// Language the last decode actually ran in.
    ///
    /// This comes from `Transcript::language`, the per-run LID result — not
    /// from the configured hint. On autodetect the model re-decides every
    /// window, and a take that changes its mind rewrites words the reader
    /// already accepted, so this is recorded rather than inferred.
    pub(super) fn last_language(&self) -> Option<&str> {
        self.runtime.last_language()
    }

    pub(super) fn language(&self) -> Option<String> {
        self.runtime.config().language.clone()
    }

    /// Text already committed in this take, prepended to the next decode's
    /// prompt after the user's vocabulary. Stored for every family; only the
    /// whisper run extension actually carries a prompt to the decoder, the
    /// others drop it exactly as they already drop the vocabulary.
    pub(super) fn set_text_context(&mut self, previous_text: &str) {
        self.text_context = previous_text.to_owned();
    }

    pub(super) fn decode(
        &mut self,
        audio: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, LiveError> {
        // `word_timestamps_enabled` is deliberately NOT forwarded here.
        // transcribe.cpp is asked for `Auto` timestamps on every run, because
        // the rolling stabilizer needs word spans to settle anything at all;
        // the toggle stays what it already is for the reader — an
        // export/display preference — instead of degrading the live decode.
        let mut config = self.runtime.config().clone();
        // The committed tail (`self.text_context`) is deliberately NOT part
        // of the prompt. Feeding it back made whisper echo a sentence it had
        // never produced, so context never goes to the transcoder; name
        // consistency is handled elsewhere. The field stays for the display
        // trace.
        config.initial_prompt = compose_initial_prompt(self.vocabulary_prompt.clone(), "");
        self.runtime.set_config(config);
        self.runtime
            .transcribe_window(audio, window)
            .map_err(|error| LiveError::stt(format!("Transcription failed: {error}")))
    }

    pub(super) fn set_vocabulary_prompt(&mut self, prompt: Option<String>) {
        self.vocabulary_prompt = prompt.filter(|value| !value.trim().is_empty());
    }

    pub(super) fn apply_tuning(&mut self, app: &crate::types::SttTuning) {
        let mut config = self.runtime.config().clone();
        config.temperature = Some(app.stt_temperature.clamp(0.0, 1.0));
        config.temperature_inc = Some(app.stt_temperature_inc.max(0.0));
        // whisper.cpp's `entropy_thold` IS upstream's compression-ratio
        // threshold — same role, same 2.4 default, different name.
        config.compression_ratio_thold = Some(app.stt_entropy_thold);
        config.logprob_thold = Some(app.stt_logprob_thold);
        config.no_speech_thold = Some(app.stt_no_speech_thold);
        // 0 means "model default" in the app settings, and None is how that
        // is said here.
        config.max_prev_context_tokens = (app.stt_max_context > 0).then_some(app.stt_max_context);
        self.runtime.set_config(config);
        // Deliberately NOT forwarded, because transcribe.cpp has no
        // equivalent and pretending otherwise would show the user a knob
        // that does nothing:
        //   stt_beam_size / stt_best_of      — no beam search is exposed;
        //                                      the family runs greedy plus
        //                                      the temperature-fallback
        //                                      ladder.
        //   stt_suppress_blank
        //   stt_suppress_non_speech_tokens   — not on
        //                                      transcribe_whisper_run_ext.
        //   stt_word_thold                   — token-timestamp threshold;
        //                                      the family's own aligner
        //                                      produces the word rows, with
        //                                      no threshold knob.
        //   stt_max_len / stt_split_on_word  — segment shaping; the rolling
        //                                      path consumes words, never
        //                                      segments.
        // And `RunOptions::pnc` / `itn` stay Default: whisper ignores
        // non-default values and only logs a WARN.
        self.timestamps_enabled = app.stt_enable_timestamps;
    }

    pub(super) fn warmup(&mut self) -> Result<(), LiveError> {
        self.runtime
            .warmup()
            .map_err(|error| LiveError::stt(error.to_string()))
    }

    /// Static label for analytics and logs, derived from the authoritative
    /// architecture string, never from the registry's `family` string, which
    /// is a display hint that can drift.
    pub(super) fn engine_type(&self) -> &'static str {
        engine_label(self.runtime.arch())
    }
}

/// The `initial_prompt` for one decode: the user's vocabulary terms, then
/// the tail of the text already committed in this take.
///
/// Kept apart from [`V2TranscribeCppEngine::decode`] so the composition is
/// testable without a loaded model. Either half may be missing, and an empty
/// prompt is `None` rather than an empty string: transcribe.cpp treats an
/// empty prompt as "no prompt", but sending one anyway would show up in the
/// run options as a configured-but-inert value.
fn compose_initial_prompt(vocabulary: Option<String>, text_context: &str) -> Option<String> {
    let vocabulary = vocabulary.unwrap_or_default();
    let vocabulary = vocabulary.trim();
    let context = text_context.trim();
    match (vocabulary.is_empty(), context.is_empty()) {
        (true, true) => None,
        (false, true) => Some(vocabulary.to_owned()),
        (true, false) => Some(context.to_owned()),
        (false, false) => Some(format!("{vocabulary}\n{context}")),
    }
}

fn engine_label(arch: &str) -> &'static str {
    match arch {
        "whisper" => "Whisper",
        "parakeet" => "Parakeet",
        "granite_speech" => "Granite",
        "voxtral" => "Voxtral",
        "qwen3_asr" => "Qwen3-ASR",
        "canary_qwen" => "Canary-Qwen",
        munrel_stt_v2::ARCH_COHERE => "Cohere",
        munrel_stt_v2::ARCH_COHERE_V2 => "Cohere 2",
        other => {
            tracing::debug!(arch = other, "unlabelled transcribe.cpp architecture");
            "TranscribeCpp"
        }
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::compose_initial_prompt;

    /// Both halves present: vocabulary first (it is the user's standing
    /// preference), then the take's own tail, separated by a newline.
    #[test]
    fn vocabulary_and_context_are_joined_in_that_order() {
        let prompt = compose_initial_prompt(
            Some("Munrel, Tauri".to_owned()),
            "Le rendez-vous est confirmé pour jeudi.",
        )
        .expect("both halves present");

        assert_eq!(
            prompt,
            "Munrel, Tauri\nLe rendez-vous est confirmé pour jeudi."
        );
    }

    /// Either half alone travels unchanged — no stray separator.
    #[test]
    fn a_single_half_carries_no_separator() {
        assert_eq!(
            compose_initial_prompt(Some("Munrel".to_owned()), "   "),
            Some("Munrel".to_owned())
        );
        assert_eq!(
            compose_initial_prompt(None, "Marie Dupont"),
            Some("Marie Dupont".to_owned())
        );
    }

    /// Nothing to say is `None`, never `Some("")`: an empty prompt would read
    /// as configured in the run options while doing nothing.
    #[test]
    fn nothing_to_prompt_with_is_none() {
        assert_eq!(compose_initial_prompt(None, ""), None);
        assert_eq!(compose_initial_prompt(Some("  ".to_owned()), "\n"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::engine_label;

    /// Whisper and Parakeet are labels of the ONE transcribe.cpp engine, not
    /// adapters of their own. The label still has to name them, because
    /// analytics and the transcript records read it.
    #[test]
    fn every_known_architecture_keeps_its_display_name() {
        assert_eq!(engine_label("whisper"), "Whisper");
        assert_eq!(engine_label("parakeet"), "Parakeet");
        assert_eq!(engine_label("granite_speech"), "Granite");
        assert_eq!(engine_label("voxtral"), "Voxtral");
        assert_eq!(engine_label("qwen3_asr"), "Qwen3-ASR");
        assert_eq!(engine_label("canary_qwen"), "Canary-Qwen");
        assert_eq!(engine_label("cohere_asr"), "Cohere");
        assert_eq!(engine_label("cohere_v2"), "Cohere 2");
    }

    #[test]
    fn an_unknown_architecture_falls_back_rather_than_panicking() {
        assert_eq!(engine_label("something_new"), "TranscribeCpp");
        assert_eq!(engine_label(""), "TranscribeCpp");
    }
}
