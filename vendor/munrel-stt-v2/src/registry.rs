// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use std::path::Path;

use crate::{DecodeWindow, SampleIndex, TimedWord, WindowConfig, SAMPLE_RATE_HZ};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFormat {
    Ggml,
    Gguf,
    Onnx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeKind {
    WhisperCpp,
    TranscribeCpp,
    OnnxRuntime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSource {
    HuggingFace {
        repository: &'static str,
        artifact: Option<&'static str>,
        revision: &'static str,
    },
    Url(&'static str),
}

/// Whether this path is a single GGUF weights file.
///
/// The family lives INSIDE the file (`general.architecture`), so this answers
/// only "is this the transcribe.cpp container format" — the architecture is
/// read after loading, never guessed from the name.
pub fn is_gguf_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
}

/// The languages Cohere Transcribe can be told to decode in.
pub const COHERE_SUPPORTED_LANGUAGES: [&str; 14] = [
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// A Cohere Transcribe GGUF, recognised by file name (the family is read from
/// the file itself once loaded; this only routes an unlabelled path).
pub fn is_cohere_gguf_file(path: &Path) -> bool {
    is_gguf_file(path)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("cohere-transcribe"))
}

/// Kept alongside `is_cohere_gguf_file` so no caller churns: every Cohere
/// model is a GGUF now, so this simply delegates.
pub fn is_cohere_model_path(path: &Path) -> bool {
    is_cohere_gguf_file(path)
}

/// The language rule for Cohere: strict, never empty.
///
/// Cohere Transcribe has no language detection (the transcribe.cpp preamble
/// needs a concrete `<|xx|>` token), and without one the upstream silently
/// decodes as English. So `""` and `"auto"` are refused rather than mapped to
/// a default, and a locale (`fr-FR`, `pt_BR`) is cut down to its primary
/// subtag. `Err` carries the rejected language, for the caller's message.
pub fn normalize_cohere_language(language: &str) -> Result<String, String> {
    let normalized = language.trim().to_ascii_lowercase().replace('_', "-");
    if normalized.is_empty() || normalized == "auto" {
        return Err("auto".to_owned());
    }
    let primary = normalized.split('-').next().unwrap_or(normalized.as_str());
    if COHERE_SUPPORTED_LANGUAGES.contains(&primary) {
        Ok(primary.to_owned())
    } else {
        Err(primary.to_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub multilingual: bool,
    pub word_timestamps: bool,
    pub token_confidence: bool,
    pub end_of_utterance: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionProfile {
    NativeStreaming {
        chunk_samples: u32,
        lookahead_samples: u32,
        requires_explicit_finish: bool,
    },
    IncrementalBatch(WindowConfig),
    BatchOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscoderDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub source: ModelSource,
    pub format: ModelFormat,
    pub runtime: RuntimeKind,
    pub sample_rate_hz: u32,
    pub execution: ExecutionProfile,
    pub capabilities: ModelCapabilities,
    /// Longest audio, in samples, that ONE decode call may be given.
    ///
    /// `None` means the runtime walks long input itself — whisper.cpp advances
    /// over its own 30 s mel windows, so handing it ten minutes is correct.
    ///
    /// A `Some` value is a hard property of the model's encoder, and the
    /// runtimes here do not enforce it: past that length they drift and stop
    /// emitting, returning a short transcript and no error. Honoured in one
    /// place, by `crate::long_form::decode_long_form`.
    pub max_decode_samples: Option<SampleIndex>,
    /// Whether a chunk with no speech in it must be withheld from this decoder.
    ///
    /// An attention encoder-decoder has to emit something for whatever it is
    /// given, so silence makes it fall back on memorised training phrases. A
    /// CTC/TDT model emits blanks instead, and whisper.cpp has
    /// `no_speech_threshold` of its own, so neither needs the gate.
    ///
    /// Decoded in 30 s chunks with no gate, a large share of outputs on real
    /// recordings are unusable, most of them carrying a
    /// degenerate loop, and the same invented phrase recurred across unrelated
    /// recordings. Unusable outputs also had a clearly lower speech density than
    /// usable ones. Gating silent chunks removed most of the unusable outputs and
    /// loops on the same corpus. The long-form decode applies the gate.
    pub silence_gate_required: bool,
}

/// Legacy descriptor, kept for its identifier. No runtime loads it.
pub const WHISPER_LARGE_V3_TURBO: TranscoderDescriptor = TranscoderDescriptor {
    id: "whisper.cpp.large-v3-turbo",
    display_name: "Whisper large-v3-turbo",
    source: ModelSource::HuggingFace {
        repository: "ggerganov/whisper.cpp",
        artifact: Some("ggml-large-v3-turbo.bin"),
        revision: "main",
    },
    format: ModelFormat::Ggml,
    runtime: RuntimeKind::WhisperCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::IncrementalBatch(WindowConfig {
        max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
        preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
        left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
        right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
    }),
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: true,
        token_confidence: true,
        end_of_utterance: false,
    },
    max_decode_samples: None,
    // whisper.cpp applies its own no_speech_threshold per segment.
    silence_gate_required: false,
};

/// The same Whisper checkpoint, in transcribe.cpp's GGUF container.
///
/// A separate descriptor rather than a mutation of `WHISPER_LARGE_V3_TURBO`:
/// the two coexist during the migration, settings reference ids, and the A/B
/// that decides the migration needs both sides addressable at once.
pub const TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.whisper-large-v3-turbo",
    display_name: "Whisper large-v3-turbo (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/whisper-large-v3-turbo-gguf",
        artifact: Some("whisper-large-v3-turbo-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    // Identical windowing to the GGML descriptor on purpose: the two must
    // compare decoders, not window sizes.
    execution: ExecutionProfile::IncrementalBatch(WindowConfig {
        max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
        preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
        left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
        right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
    }),
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: true,
        // Not verified yet. Word-level timestamps are what `TimestampKind::Auto`
        // resolves to for whisper, and token rows — the only carrier of `p` —
        // come back only for token-level timestamps. Enable this once a run is
        // observed populating `Transcript::tokens`.
        token_confidence: false,
        end_of_utterance: false,
    },
    // whisper declares `Feature::LongForm` and could walk long audio itself,
    // but letting it was measured worse than planning the cuts ourselves: a
    // single long call hallucinated on near-silence and dropped punctuation and
    // case past 30 s, while the same audio cut by the planner did neither. So
    // the batch makes the same calls as the live path: 30 s limit, planner cuts
    // in silence.
    max_decode_samples: Some(30 * SAMPLE_RATE_HZ as SampleIndex),
    // The family has its own no_speech gate (`WhisperRunOptions::
    // no_speech_thold`), but the live path withholds chunks without speech
    // BEFORE the decoder sees them, and whisper's own gate was measured to let
    // such hallucinations through. Same gate on both paths.
    silence_gate_required: true,
};

/// Cache-aware Parakeet-family streaming model currently exercised by `parakeet-rs`.
///
/// Legacy descriptor, kept for its identifier. No runtime loads it.
pub const NEMOTRON_3_5_STREAMING: TranscoderDescriptor = TranscoderDescriptor {
    id: "nvidia.nemotron-3.5-asr-streaming-0.6b",
    display_name: "NVIDIA Nemotron 3.5 ASR Streaming 0.6B",
    source: ModelSource::HuggingFace {
        // Exact ONNX bundle consumed by parakeet-rs; upstream model is
        // nvidia/nemotron-3.5-asr-streaming-0.6b.
        repository: "altunenes/parakeet-rs",
        artifact: Some("nemotron-3.5-asr-streaming-0.6b-onnx/"),
        revision: "main",
    },
    format: ModelFormat::Onnx,
    runtime: RuntimeKind::OnnxRuntime,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::NativeStreaming {
        // The current parakeet-rs export consumes 560 ms centers and exposes 560 ms
        // right context. These values belong to the descriptor, never to the pipeline.
        chunk_samples: 8_960,
        lookahead_samples: 8_960,
        requires_explicit_finish: true,
    },
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    // Streaming: audio reaches this model through a session that consumes
    // fixed chunks, so there is no single "decode this much" call to bound.
    // Not measured for long input. A one-shot decode of a whole recording
    // returns the transcript as a single untimed word, which chunking could not
    // stitch back together anyway. Measure before offering this model for
    // long-file import.
    max_decode_samples: None,
    // Emits blanks on silence rather than inventing text.
    silence_gate_required: false,
};

/// Legacy descriptor, kept for its identifier. No runtime loads it.
pub const PARAKEET_TDT_0_6B_V3: TranscoderDescriptor = TranscoderDescriptor {
    id: "nvidia.parakeet-tdt-0.6b-v3",
    display_name: "NVIDIA Parakeet TDT 0.6B v3",
    source: ModelSource::HuggingFace {
        repository: "altunenes/parakeet-rs",
        artifact: Some("parakeet-tdt-0.6b-v3-int8/"),
        revision: "main",
    },
    format: ModelFormat::Onnx,
    runtime: RuntimeKind::OnnxRuntime,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::IncrementalBatch(WindowConfig {
        max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
        preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
        left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
        right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
    }),
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: true,
        token_confidence: false,
        end_of_utterance: false,
    },
    // No upstream source states a maximum input length for this encoder, and
    // measurement says it needs none: complete transcripts came back on clips
    // of this length. Chunking it was measurably worse, with spurious text
    // appearing at the seams, so the honest value is None. Re-measure before
    // changing this; do not infer it.
    max_decode_samples: None,
    // TDT decoding emits blanks on silence rather than inventing text.
    silence_gate_required: false,
};

/// Longest clip the offline Parakeet encoder may be handed in ONE decode.
///
/// transcribe.cpp builds a single graph for whatever it is given, and the
/// rel-pos attention in every encoder block materialises four [T, T, n_head]
/// f32 tensors (kq, matrix_bd, their sum, the softmax). With n_head = 8 and
/// T = 12.5 encoder frames per second of audio, the compute buffer peaks at
/// ~128 * T^2 bytes -- 20 kB per second SQUARED:
///
/// ```text
/// 4 min -> 1.2 GB      10 min -> 7.2 GB      51 min -> 188 GB
/// ```
///
/// The CPU backend does try to allocate that much on an hour-long clip, and
/// the process goes down with it. Whisper survives the same file because whisper.cpp
/// walks its own 30 s windows internally; the parakeet path has no such loop
/// (`transcribe_run` -> `run_one_shot_inner`, one graph for the whole clip).
///
/// Four minutes holds the peak near 1.2 GB and sits far above any dictation,
/// so the seams measured on the ONNX twin (see the field below) reach only
/// files that would otherwise crash outright.
const PARAKEET_TDT_MAX_DECODE_SAMPLES: SampleIndex = 240 * SAMPLE_RATE_HZ as SampleIndex;

/// Parakeet TDT 0.6B v3 in transcribe.cpp's GGUF container.
///
/// Measured: arch "parakeet", variant "tdt-0.6b-v3",
/// supports_streaming false, max_timestamp_kind Token, max_audio_ms 0.
/// Token-or-finer timestamps mean the runtime returns REAL word rows, so this
/// rides the rolling stabilizer like whisper — same WindowConfig on purpose.
pub const TRANSCRIBE_CPP_PARAKEET_TDT: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.parakeet-tdt-0.6b-v3",
    display_name: "NVIDIA Parakeet TDT 0.6B v3 (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/parakeet-tdt-0.6b-v3-gguf",
        artifact: Some("parakeet-tdt-0.6b-v3-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::IncrementalBatch(WindowConfig {
        max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
        preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
        left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
        right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
    }),
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: true,
        token_confidence: false,
        end_of_utterance: false,
    },
    // A MEMORY ceiling, not an accuracy one. Measured on the ONNX twin,
    // chunking TDT was worse at the seams, and the GGUF
    // declares max_audio_ms = 0, so neither the decoder nor the model asks to
    // be split. Its encoder does: attention is quadratic in the clip length
    // and one graph covers the whole clip, so the limit is set where the
    // allocation stops fitting rather than where the decoder starts to drift.
    // See PARAKEET_TDT_MAX_DECODE_SAMPLES.
    max_decode_samples: Some(PARAKEET_TDT_MAX_DECODE_SAMPLES),
    // TDT emits blanks on silence rather than inventing text.
    silence_gate_required: false,
};

/// Nemotron 3.5 streaming in transcribe.cpp's GGUF container.
pub const TRANSCRIBE_CPP_NEMOTRON_STREAMING: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.nemotron-3.5-asr-streaming-0.6b",
    display_name: "NVIDIA Nemotron 3.5 ASR Streaming 0.6B (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/nemotron-3.5-asr-streaming-0.6b-gguf",
        artifact: Some("nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::NativeStreaming {
        // The host's capture delta. transcribe.cpp buffers internally, so this is
        // the feed granularity, not a model constraint: 100 ms keeps the
        // 240 ms right context (att_context_right = 3) the operating point.
        chunk_samples: 1_600,
        lookahead_samples: 3_840, // 3 encoder frames x 80 ms
        requires_explicit_finish: true,
    },
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    max_decode_samples: None,
    silence_gate_required: false,
};

pub const COHERE_TRANSCRIBE: TranscoderDescriptor = TranscoderDescriptor {
    id: "cohere.transcribe-03-2026",
    display_name: "Cohere Transcribe",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/cohere-transcribe-03-2026-gguf",
        artifact: Some("cohere-transcribe-03-2026-Q4_K_M.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::BatchOnly,
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    // Trained on clips up to 35 s (`TRAINING_CHUNK_SECS` in parakeet-rs, read
    // from `max_audio_clip_s`), and nothing enforces it: past that length the
    // decoder silently collapses the middle of the recording. On a long
    // recording, one call can return a fraction of the words that chunked
    // decodes do, and the chunked run is also faster. The GGUF backend does have a hard ceiling
    // it rejects cleanly (400 s, from `pos_emb_max_len`), but the quality
    // collapse starts long before that, so the trained length is what governs.
    max_decode_samples: Some(30 * SAMPLE_RATE_HZ as SampleIndex),
    // Measured: without the gate, a large share of real recordings came back
    // unusable, many carrying a degenerate loop. See the field's own doc.
    silence_gate_required: true,
};

/// Cohere Transcribe 2 (2B and 450M Nano) in transcribe.cpp's GGUF container.
///
/// Unlike v1 (`cohere_asr`), Cohere Transcribe 2 supports native automatic
/// language detection and 10 ms word timestamps from its CTC + word-boundary
/// heads. Decoded in 30-second silence-gated chunks (within its 35 s trained
/// clip length) so long recordings cut at pauses and silent chunks are
/// withheld.
pub const COHERE_TRANSCRIBE_V2: TranscoderDescriptor = TranscoderDescriptor {
    id: "cohere.transcribe-2.0",
    display_name: "Cohere Transcribe 2",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/cohere-transcribe-2.0-nano-gguf",
        artifact: Some("cohere-transcribe-2.0-nano-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::IncrementalBatch(WindowConfig {
        max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
        preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
        left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
        right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
    }),
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: true,
        token_confidence: false,
        end_of_utterance: false,
    },
    max_decode_samples: Some(30 * SAMPLE_RATE_HZ as SampleIndex),
    silence_gate_required: true,
};

/// Shared shape of the transcribe.cpp attention-decoder families (Granite,
/// Voxtral, Qwen3-ASR, Canary-Qwen). transcribe.h groups them with Cohere as
/// the "hard context cap, LLM-style decoder" class: they must emit something
/// for whatever audio they are given, so they inherit Cohere's measured
/// contract — silence gated, decoded in 30-second chunks — until a per-family
/// measurement says otherwise. 30 s is safe in both directions: every family
/// here accepts at least that much, and chunking more finely than a model
/// needs costs seams, not collapses. The runtime additionally refuses input
/// past the `max_audio_ms` the loaded GGUF declares.
macro_rules! llm_decoder_descriptor {
    ($id:literal, $display:literal, $repository:literal, $artifact:literal, $multilingual:literal) => {
        TranscoderDescriptor {
            id: $id,
            display_name: $display,
            source: ModelSource::HuggingFace {
                repository: $repository,
                artifact: Some($artifact),
                revision: "main",
            },
            format: ModelFormat::Gguf,
            runtime: RuntimeKind::TranscribeCpp,
            sample_rate_hz: SAMPLE_RATE_HZ,
            execution: ExecutionProfile::BatchOnly,
            capabilities: ModelCapabilities {
                multilingual: $multilingual,
                word_timestamps: false,
                token_confidence: false,
                end_of_utterance: false,
            },
            max_decode_samples: Some(30 * SAMPLE_RATE_HZ as SampleIndex),
            silence_gate_required: true,
        }
    };
}

pub const TRANSCRIBE_CPP_GRANITE_SPEECH: TranscoderDescriptor = llm_decoder_descriptor!(
    "transcribe.cpp.granite-speech-4.1",
    "IBM Granite Speech 4.1",
    "handy-computer/granite-speech-4.1-2b-gguf",
    "granite-speech-4.1-2b-Q4_K_M.gguf",
    true
);

pub const TRANSCRIBE_CPP_VOXTRAL_MINI: TranscoderDescriptor = llm_decoder_descriptor!(
    "transcribe.cpp.voxtral-mini",
    "Mistral Voxtral Mini",
    "handy-computer/Voxtral-Mini-3B-2507-gguf",
    "Voxtral-Mini-3B-2507-Q4_K_M.gguf",
    true
);

pub const TRANSCRIBE_CPP_QWEN3_ASR: TranscoderDescriptor = llm_decoder_descriptor!(
    "transcribe.cpp.qwen3-asr",
    "Qwen3 ASR",
    "handy-computer/Qwen3-ASR-1.7B-gguf",
    "Qwen3-ASR-1.7B-Q4_K_M.gguf",
    true
);

// English only: nvidia/canary-qwen-2.5b ships no other language.
pub const TRANSCRIBE_CPP_CANARY_QWEN: TranscoderDescriptor = llm_decoder_descriptor!(
    "transcribe.cpp.canary-qwen-2.5b",
    "NVIDIA Canary-Qwen 2.5B",
    "handy-computer/canary-qwen-2.5b-gguf",
    "canary-qwen-2.5b-Q4_K_M.gguf",
    false
);

// English only: the base/tiny checkpoints have no language tokens, and the
// other languages ship as separate per-language GGUFs. The decoder stops at
// its position cap (194 tokens, ~48 s) instead of rejecting long input, so the
// 30-second chunking of the shared contract is also what keeps it from
// silently truncating.
pub const TRANSCRIBE_CPP_MOONSHINE: TranscoderDescriptor = llm_decoder_descriptor!(
    "transcribe.cpp.moonshine-base",
    "Moonshine Base",
    "handy-computer/moonshine-base-gguf",
    "moonshine-base-Q8_0.gguf",
    false
);

/// IBM Granite Speech 5.0 470M TurboCTC in transcribe.cpp's GGUF container.
///
/// Not an audio-LLM: a Conformer encoder with a self-conditioned CTC head,
/// decoded greedily and non-autoregressively.
/// No text decoder means no loop to guard and nothing to hallucinate on
/// silence — a frame with no speech emits blanks — which is why this family
/// asks for no silence gate. English only, no timestamps (upstream withdrew
/// the CTC-derived word ends: every word measured exactly one 80 ms frame).
pub const TRANSCRIBE_CPP_GRANITE5_CTC: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.granite-speech-5.0-470m-turboctc",
    display_name: "IBM Granite Speech 5.0 TurboCTC (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/granite-speech-5.0-470m-turboctc-gguf",
        artifact: Some("granite-speech-5.0-470m-turboctc-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::BatchOnly,
    capabilities: ModelCapabilities {
        multilingual: false,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    // Not yet verified on long audio. Same encoder class as Parakeet TDT
    // (Conformer, quadratic attention), so the same memory-cliff reasoning applies until a run on
    // long audio says otherwise; the runtime still refuses input past any
    // `max_audio_ms` the GGUF declares.
    max_decode_samples: Some(PARAKEET_TDT_MAX_DECODE_SAMPLES),
    silence_gate_required: false,
};

/// GigaAM Multilingual v2 (e2e RNN-T) in transcribe.cpp's GGUF container.
///
/// A transducer: it emits blanks on silence, so no silence gate. The engine
/// windows long audio itself (`plan_windows`, `max_audio_ms = 0`), so no chunk
/// limit either. It returns token rows and no word rows, hence batch only.
pub const TRANSCRIBE_CPP_GIGAAM: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.gigaam-multilingual-v2",
    display_name: "GigaAM Multilingual v2 (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/gigaam-multilingual-v2-e2e-rnnt-gguf",
        artifact: Some("gigaam-multilingual-v2-e2e-rnnt-Q4_K_M.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::BatchOnly,
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    max_decode_samples: None,
    silence_gate_required: false,
};

/// Voxtral Mini 4B Realtime in transcribe.cpp's GGUF container.
///
/// A streaming audio-LLM: text is committed through delay tokens the family
/// manages itself, so there is no encoder right-context knob here — the
/// stream extension's defaults are the shipped operating point.
pub const TRANSCRIBE_CPP_VOXTRAL_REALTIME: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.voxtral-mini-4b-realtime",
    display_name: "Mistral Voxtral Realtime (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/Voxtral-Mini-4B-Realtime-2602-gguf",
        artifact: Some("Voxtral-Mini-4B-Realtime-2602-Q4_K_M.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::NativeStreaming {
        // The host's capture delta; transcribe.cpp buffers internally.
        chunk_samples: 1_600,
        // The family's latency lives in its delay tokens, not in a fixed
        // audio lookahead — zero here means "no additional caller-side wait".
        lookahead_samples: 0,
        requires_explicit_finish: true,
    },
    capabilities: ModelCapabilities {
        multilingual: true,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    max_decode_samples: None,
    silence_gate_required: false,
};

/// Moonshine v2 Streaming (small) in transcribe.cpp's GGUF container.
///
/// Sliding-window streaming encoder with an incremental cross-KV, so each
/// frame is encoded once. About 240 ms of cumulative encoder right-context;
/// the family recommends an 80 ms feed cadence and has no latency knob at
/// inference time. English only, no timestamps.
pub const TRANSCRIBE_CPP_MOONSHINE_STREAMING: TranscoderDescriptor = TranscoderDescriptor {
    id: "transcribe.cpp.moonshine-streaming-small",
    display_name: "Moonshine Streaming Small (GGUF)",
    source: ModelSource::HuggingFace {
        repository: "handy-computer/moonshine-streaming-small-gguf",
        artifact: Some("moonshine-streaming-small-Q8_0.gguf"),
        revision: "main",
    },
    format: ModelFormat::Gguf,
    runtime: RuntimeKind::TranscribeCpp,
    sample_rate_hz: SAMPLE_RATE_HZ,
    execution: ExecutionProfile::NativeStreaming {
        // The family's recommended feed cadence: 80 ms at 16 kHz.
        chunk_samples: 1_280,
        // ~240 ms cumulative encoder right-context.
        lookahead_samples: 3_840,
        requires_explicit_finish: true,
    },
    capabilities: ModelCapabilities {
        multilingual: false,
        word_timestamps: false,
        token_confidence: false,
        end_of_utterance: false,
    },
    max_decode_samples: None,
    // Same autoregressive decoder as the batch family, but the gate only runs
    // where the long-form decode splits audio, and this model declares no
    // decode limit: asking for it would promise a gate that never runs.
    // Declare a limit together with the gate if a silence run shows the need.
    silence_gate_required: false,
};

const BUILT_INS: [TranscoderDescriptor; 17] = [
    WHISPER_LARGE_V3_TURBO,
    TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO,
    PARAKEET_TDT_0_6B_V3,
    NEMOTRON_3_5_STREAMING,
    COHERE_TRANSCRIBE,
    COHERE_TRANSCRIBE_V2,
    TRANSCRIBE_CPP_GRANITE_SPEECH,
    TRANSCRIBE_CPP_VOXTRAL_MINI,
    TRANSCRIBE_CPP_QWEN3_ASR,
    TRANSCRIBE_CPP_CANARY_QWEN,
    TRANSCRIBE_CPP_GRANITE5_CTC,
    TRANSCRIBE_CPP_GIGAAM,
    TRANSCRIBE_CPP_PARAKEET_TDT,
    TRANSCRIBE_CPP_NEMOTRON_STREAMING,
    TRANSCRIBE_CPP_VOXTRAL_REALTIME,
    TRANSCRIBE_CPP_MOONSHINE,
    TRANSCRIBE_CPP_MOONSHINE_STREAMING,
];

#[derive(Clone, Copy, Debug, Default)]
pub struct ModelRegistry;

impl ModelRegistry {
    pub fn built_in() -> &'static [TranscoderDescriptor] {
        &BUILT_INS
    }

    pub fn get(id: &str) -> Option<&'static TranscoderDescriptor> {
        BUILT_INS.iter().find(|descriptor| descriptor.id == id)
    }
}

pub trait NativeStreamingTranscoder {
    type Error;
    type Session: crate::NativeStreamingSession<Error = Self::Error>;

    fn descriptor(&self) -> &'static TranscoderDescriptor;
    fn start(&self) -> Result<Self::Session, Self::Error>;
}

pub trait BatchTranscoder {
    type Error;

    fn descriptor(&self) -> &'static TranscoderDescriptor;
    fn transcribe_window(
        &mut self,
        mono_pcm_16khz: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, Self::Error>;

    /// Text context handed to the decoder ahead of the NEXT
    /// `transcribe_window` call: the tail of previously committed text, for
    /// decoders that honour an `initial_prompt` to keep spelling and
    /// terminology consistent across segment cuts. A no-op default — today
    /// only the whisper family (via transcribe.cpp's whisper run extension)
    /// actually attaches this to a decode; every other family ignores it.
    fn set_text_context(&mut self, _previous_text: &str) {}
}

/// Static identity/configuration shared by a transcoder class and its future runtime.
pub trait TranscoderSpec {
    fn descriptor(&self) -> &'static TranscoderDescriptor;
}

/// Compile-time routing marker for overlap-driven or whole-buffer models.
pub trait BatchTranscoderSpec: TranscoderSpec {}

/// Compile-time routing marker for genuinely cache-aware streaming models.
pub trait NativeStreamingTranscoderSpec: TranscoderSpec {}

/// Descriptor-only class: no runtime loads the legacy GGML container anymore.
/// The id survives in `WHISPER_LARGE_V3_TURBO` for identifier compatibility.
#[derive(Clone, Copy, Debug, Default)]
pub struct WhisperTranscoder;

impl TranscoderSpec for WhisperTranscoder {
    fn descriptor(&self) -> &'static TranscoderDescriptor {
        &WHISPER_LARGE_V3_TURBO
    }
}

impl BatchTranscoderSpec for WhisperTranscoder {}

/// Descriptor-only class for the native streaming path.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParakeetTranscoder;

impl TranscoderSpec for ParakeetTranscoder {
    fn descriptor(&self) -> &'static TranscoderDescriptor {
        &NEMOTRON_3_5_STREAMING
    }
}

impl NativeStreamingTranscoderSpec for ParakeetTranscoder {}

/// Descriptor-only class for Cohere's offline batch path.
#[derive(Clone, Copy, Debug, Default)]
pub struct CohereTranscoder;

impl TranscoderSpec for CohereTranscoder {
    fn descriptor(&self) -> &'static TranscoderDescriptor {
        &COHERE_TRANSCRIBE
    }
}

impl BatchTranscoderSpec for CohereTranscoder {}

#[cfg(test)]
mod silence_gate_contract {
    use super::*;

    /// The gate is not a preference, it is a measured property of Cohere's
    /// decoder. Flipping this to `false` reinstates a failure that made many
    /// real recordings unusable, so it must break a test, not pass review
    /// unnoticed. See the field's documentation for the measurement.
    #[test]
    fn cohere_requires_the_silence_gate() {
        assert!(
            COHERE_TRANSCRIBE.silence_gate_required,
            "Cohere hallucinates memorised phrases on silent chunks; the gate is required"
        );
    }

    /// These do not need it, and gating them would only risk dropping quiet
    /// speech for no gain: the TDT/streaming/CTC models emit blanks on
    /// silence. The legacy GGML whisper keeps whisper.cpp's own
    /// no_speech_threshold; its GGUF twin is NOT in this list any more —
    /// that threshold was measured insufficient: hallucinations on silence
    /// still occurred without the gate.
    #[test]
    fn blank_emitting_models_do_not_gate() {
        for descriptor in [
            WHISPER_LARGE_V3_TURBO,
            PARAKEET_TDT_0_6B_V3,
            NEMOTRON_3_5_STREAMING,
            TRANSCRIBE_CPP_PARAKEET_TDT,
            TRANSCRIBE_CPP_NEMOTRON_STREAMING,
            TRANSCRIBE_CPP_GRANITE5_CTC,
            TRANSCRIBE_CPP_GIGAAM,
        ] {
            assert!(
                !descriptor.silence_gate_required,
                "{} should not be silence-gated",
                descriptor.id
            );
        }
    }

    /// The TDT GGUF is chunked ONLY past the point where its encoder runs out
    /// of memory, and both bounds are load-bearing.
    ///
    /// Below three minutes the seams measured on the ONNX twin would start
    /// cutting ordinary dictations, which is why no limit is declared for it.
    /// Above five the quadratic attention peak (~20 kB per second squared)
    /// passes 2 GB on its way to ~188 GB at 51 minutes.
    #[test]
    fn the_tdt_gguf_chunks_only_past_its_encoder_memory_cliff() {
        let limit = TRANSCRIBE_CPP_PARAKEET_TDT
            .max_decode_samples
            .expect("one graph per clip with quadratic attention needs a ceiling");
        let seconds = limit / SAMPLE_RATE_HZ as SampleIndex;
        assert!(
            (180..=300).contains(&seconds),
            "{seconds} s is outside the window where chunking Parakeet TDT is both harmless and necessary"
        );
    }

    /// Both the legacy `parakeet-rs` descriptors and the new GGUF ones must
    /// stay addressable at once during the migration, and the GGUF pair must
    /// actually route through transcribe.cpp.
    #[test]
    fn the_gguf_parakeet_descriptors_keep_distinct_ids() {
        assert_ne!(TRANSCRIBE_CPP_PARAKEET_TDT.id, PARAKEET_TDT_0_6B_V3.id);
        assert_ne!(
            TRANSCRIBE_CPP_NEMOTRON_STREAMING.id,
            NEMOTRON_3_5_STREAMING.id
        );
        for descriptor in [
            TRANSCRIBE_CPP_PARAKEET_TDT,
            TRANSCRIBE_CPP_NEMOTRON_STREAMING,
        ] {
            assert_eq!(descriptor.format, ModelFormat::Gguf);
            assert_eq!(descriptor.runtime, RuntimeKind::TranscribeCpp);
        }
    }

    /// A gate only ever runs where audio is split, so a model that declares no
    /// decode limit would silently never be gated. Cohere declares both; this
    /// keeps the two in step if either is ever edited alone.
    #[test]
    fn a_gated_model_also_declares_a_decode_limit() {
        for descriptor in BUILT_INS {
            if descriptor.silence_gate_required {
                assert!(
                    descriptor.max_decode_samples.is_some(),
                    "{} asks for a silence gate but is never chunked, so the gate would not run",
                    descriptor.id
                );
            }
        }
    }

    /// The GGUF whisper descriptor exists to be compared against the GGML one, so
    /// the two must differ ONLY where the container differs. A copy-paste that
    /// left the id or the window alone would make the A/B compare nothing.
    #[test]
    fn the_gguf_whisper_descriptor_differs_from_the_ggml_one_only_in_container() {
        assert_ne!(
            TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO.id,
            WHISPER_LARGE_V3_TURBO.id
        );
        assert_eq!(
            TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO.execution,
            WHISPER_LARGE_V3_TURBO.execution
        );
        assert_eq!(
            TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO
                .capabilities
                .word_timestamps,
            WHISPER_LARGE_V3_TURBO.capabilities.word_timestamps
        );
        assert_eq!(
            TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO.format,
            ModelFormat::Gguf
        );
        assert_eq!(
            TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO.runtime,
            RuntimeKind::TranscribeCpp
        );
    }

    /// `ModelRegistry::get` returns the FIRST match, so a duplicated id would
    /// silently shadow a descriptor and route a model to the wrong limits.
    #[test]
    fn every_built_in_id_is_unique() {
        for (index, descriptor) in BUILT_INS.iter().enumerate() {
            assert!(
                !BUILT_INS[..index]
                    .iter()
                    .any(|other| other.id == descriptor.id),
                "duplicate descriptor id: {}",
                descriptor.id
            );
        }
    }
}

#[cfg(test)]
mod cohere_language_tests {
    use super::*;

    #[test]
    fn app_locales_are_normalized_and_checked() {
        assert_eq!(normalize_cohere_language("fr-FR").unwrap(), "fr");
        assert_eq!(normalize_cohere_language("pt_BR").unwrap(), "pt");
        assert_eq!(normalize_cohere_language(" ZH ").unwrap(), "zh");
        assert_eq!(normalize_cohere_language("xx").unwrap_err(), "xx");
    }

    /// Cohere cannot autodetect: "auto" (and the empty string, its
    /// equivalent) must be refused rather than silently defaulted.
    #[test]
    fn auto_and_empty_are_refused_not_defaulted() {
        assert!(normalize_cohere_language("auto").is_err());
        assert!(normalize_cohere_language("").is_err());
        assert!(normalize_cohere_language("  ").is_err());
    }
}
