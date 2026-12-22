// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Audio capture: microphone, system audio, or both (meeting).
//!
//! The pure audio building blocks (ring buffer, resampler, writer, level tap,
//! gain chain, session buffer, device listing) live in `munrel-audio` and are
//! reused from there.

mod lead_in;
pub mod listener_vad;
#[cfg(target_os = "macos")]
mod macos_system_audio;
pub mod silence_trim;
mod streaming;

pub use listener_vad::ListenerVad;
pub use munrel_audio::devices::{
    list_input_devices, list_output_devices, AudioDevice, AudioSourceType,
};
pub use munrel_audio::session_buffer::SessionAudioBuffer;
pub use munrel_audio::{LevelReading, NormalizerStats};
pub use streaming::{
    RecordingArchive, RecordingArchiveLease, SilenceTrimSetup, StreamingAudioCapture,
};

/// Output sample rate of every STT backend (16 kHz mono).
pub const OUTPUT_SAMPLE_RATE: u32 = 16000;

/// Writer thread poll interval in milliseconds.
pub const WRITER_POLL_INTERVAL_MS: u64 = 50;
