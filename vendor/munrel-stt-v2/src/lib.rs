// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Model-agnostic building blocks for live and progressive-batch speech recognition.
//!
//! Audio remains the source of truth. Decoder hypotheses stay replaceable for as long as
//! their source audio remains inside the rolling model window; only audio that has left
//! that window becomes immutable. This crate deliberately owns no application state,
//! network client, or service dependency.

pub mod alignment;
pub mod audio;
pub mod channel_turns;
pub mod chunking;
pub mod devices;
pub mod endpoint;
pub mod langid;
pub mod long_form;
pub mod model;
pub mod quality;
pub mod registry;
pub mod session;
#[cfg(feature = "silero")]
pub mod silero;
pub mod stabilizer;
pub mod transcoders;
pub mod vad_batch;
pub mod wav;

pub use alignment::{align_words, Alignment, AlignmentConfig};
pub use audio::{AudioError, PcmTimeline};
pub use channel_turns::{ChannelFrame, ChannelTurns, ClosedTurn, TurnChannel, TurnCut, TurnPolicy};
pub use chunking::{
    find_silence_cut, plan_chunks, plan_chunks_for_samples, plan_chunks_for_samples_with,
    ChunkSpec, CutKind, OverlapPolicy, SilenceCut,
};
#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub use devices::resolve_transcribe_cpp_device;
pub use devices::{
    available_devices, preference, resolve, set_preference, ComputeDevice, DevicePreference,
};
pub use endpoint::{
    EndpointConfig, EndpointReason, EndpointSignal, EndpointTracker, EnergyVad, VadObservation,
    VoiceActivityDetector,
};
#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub use langid::LangIdDetector;
pub use langid::{outside_cohere_probability, LangIdCandidateScore, LangIdOutput};
pub use long_form::{
    blocks, chunk_budgets, chunk_window, decode_long_form, decode_long_form_reporting,
    decode_planned_chunk, join_previous_sentence, limit_is_plannable, own_words_after_seam,
    plan_chunks_within, Block, ChunkBudgets, LongFormStats, OwnedWords, Seam,
};
pub use model::{
    approximate_untimed_words, spread_untimed_words, words_to_text, DecodeWindow,
    DecodedHypothesis, SampleIndex, SampleSpan, TimedWord, TranscriptEvent, WindowConfig,
    WindowError, WindowPlanner, WordTiming, SAMPLE_RATE_HZ,
};
pub use quality::{assess, TranscriptPlausibility};
pub use registry::{
    is_cohere_gguf_file, is_cohere_model_path, is_gguf_file, normalize_cohere_language,
    BatchTranscoder, BatchTranscoderSpec, CohereTranscoder, ExecutionProfile, ModelCapabilities,
    ModelFormat, ModelRegistry, ModelSource, NativeStreamingTranscoder,
    NativeStreamingTranscoderSpec, ParakeetTranscoder, RuntimeKind, TranscoderDescriptor,
    TranscoderSpec, WhisperTranscoder, COHERE_SUPPORTED_LANGUAGES, COHERE_TRANSCRIBE,
    COHERE_TRANSCRIBE_V2, NEMOTRON_3_5_STREAMING, PARAKEET_TDT_0_6B_V3, TRANSCRIBE_CPP_CANARY_QWEN,
    TRANSCRIBE_CPP_GIGAAM, TRANSCRIBE_CPP_GRANITE5_CTC, TRANSCRIBE_CPP_GRANITE_SPEECH,
    TRANSCRIBE_CPP_MOONSHINE, TRANSCRIBE_CPP_MOONSHINE_STREAMING,
    TRANSCRIBE_CPP_NEMOTRON_STREAMING, TRANSCRIBE_CPP_PARAKEET_TDT, TRANSCRIBE_CPP_QWEN3_ASR,
    TRANSCRIBE_CPP_VOXTRAL_MINI, TRANSCRIBE_CPP_VOXTRAL_REALTIME,
    TRANSCRIBE_CPP_WHISPER_LARGE_V3_TURBO, WHISPER_LARGE_V3_TURBO,
};
pub use session::{BatchSession, IncrementalBatchSession, NativeStreamingSession, SessionError};
#[cfg(feature = "silero")]
pub use silero::{SileroVad, SileroVadError, SILERO_WINDOW_SAMPLES};
pub use stabilizer::{CommitPolicy, StabilizationConfig, Stabilizer, StabilizerError};
#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub use transcoders::{
    resolve_backend, CancelHandle, StreamFinishState, TranscribeCppConfig, TranscribeCppError,
    TranscribeCppLoadOptions, TranscribeCppRuntime, TranscribeCppStreamConfig,
    TranscribeCppStreamError, TranscribeCppStreamSession, TranscribeCppStreamingTranscoder,
    ARCH_COHERE, ARCH_COHERE_V2, COHERE_DEFAULT_LANGUAGE, DEFAULT_ATT_CONTEXT_RIGHT,
};
pub use vad_batch::{
    VadBatchConfig, VadBatchConfigError, VadBatchError, VadBatchEvent, VadBatchSegment,
    VadBatchSession, VadBatchStats,
};
pub use wav::{read_wav_mono_16khz, resample_linear, WavError};
