// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! munrel-audio — the audio core of Munrel, free of any Tauri dependency.
//!
//! Pure audio building blocks that any Munrel application can reuse.
//!
//! - [`buffer`] — lock-free SPSC chunk channel (audio callback → writer thread)
//! - [`session_buffer`] — append-only in-memory PCM buffer for a live session
//! - [`resampling`] — stateful anti-aliased sinc resampler ([`StatefulResampler`])
//! - [`devices`] — input/output device enumeration (cpal + CoreAudio on macOS)
//! - [`writer`] — disk-backed streaming WAV writer with segment rotation
//! - [`tap`] — lock-free live RMS / peak meter fed from the capture callback
//! - [`mute_others`] — silence the other apps during a take and restore them
//!   exactly, crash included
//! - [`levels`] — speech-level / clipping / VAD-gate metrics, shared by the
//!   capture path and offline benchmarks so one figure means the same thing in both
//!
//! Pipelines bound to a host framework (capture orchestration, storage,
//! history) stay in the host applications, which consume these modules.

pub mod buffer;
pub mod devices;
pub mod endpoint_volume;
pub mod error;
pub mod gain;
pub mod levels;
pub mod mute_others;
pub mod resampling;
pub mod session_buffer;
pub mod tap;
pub mod writer;

pub use buffer::{
    create_chunk_channel, create_chunk_channel_with_capacity, ChunkConsumer, ChunkProducer,
};
pub use devices::{
    list_input_devices, list_output_devices, system_loopback_caveat_device_name, AudioDevice,
    AudioSourceType,
};
pub use error::AudioError;
pub use gain::{NormalizationMode, NormalizerConfig, NormalizerStats, SpeechNormalizer};
pub use levels::{measure, LevelStats};
pub use resampling::StatefulResampler;
pub use session_buffer::SessionAudioBuffer;
pub use tap::{LevelFrame, LevelReading, LevelTap};
pub use writer::{cleanup_temp_files, StreamingAudioWriter};
