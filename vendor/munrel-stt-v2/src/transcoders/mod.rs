// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
mod transcribe_cpp;

#[cfg(any(
    feature = "transcribe-cpp-vulkan",
    feature = "transcribe-cpp-metal",
    feature = "transcribe-cpp-metal-static",
    feature = "transcribe-cpp-cpu"
))]
pub use transcribe_cpp::{
    resolve_backend, CancelHandle, StreamFinishState, TranscribeCppConfig, TranscribeCppError,
    TranscribeCppLoadOptions, TranscribeCppRuntime, TranscribeCppStreamConfig,
    TranscribeCppStreamError, TranscribeCppStreamSession, TranscribeCppStreamingTranscoder,
    ARCH_COHERE, ARCH_COHERE_V2, COHERE_DEFAULT_LANGUAGE, DEFAULT_ATT_CONTEXT_RIGHT,
};
