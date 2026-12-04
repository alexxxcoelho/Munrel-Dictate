// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Crate error: audio, speech-to-text and I/O failures, plus session-level
//! states.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveError {
    /// Microphone / system-audio capture failed (device, stream, writer).
    Audio(String),
    /// Model load or decode failed.
    Stt(String),
    /// File system / decoding of an imported file.
    Io(String),
    /// A session is already recording, or the request does not fit its state.
    State(String),
    /// The caller cancelled the work.
    Canceled,
}

impl LiveError {
    pub fn audio(message: impl Into<String>) -> Self {
        Self::Audio(message.into())
    }
    pub fn stt(message: impl Into<String>) -> Self {
        Self::Stt(message.into())
    }
    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(message.into())
    }
    pub fn state(message: impl Into<String>) -> Self {
        Self::State(message.into())
    }
}

impl fmt::Display for LiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio(m) => write!(f, "audio: {m}"),
            Self::Stt(m) => write!(f, "speech-to-text: {m}"),
            Self::Io(m) => write!(f, "io: {m}"),
            Self::State(m) => f.write_str(m),
            Self::Canceled => f.write_str("canceled"),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<munrel_audio::AudioError> for LiveError {
    fn from(error: munrel_audio::AudioError) -> Self {
        Self::Audio(error.0)
    }
}

impl From<std::io::Error> for LiveError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
