// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Crate-local error type. Host applications convert it into their own error
//! enum with a `From` impl.

use std::fmt;

/// An audio failure with a human-readable message.
#[derive(Debug, Clone)]
pub struct AudioError(pub String);

impl AudioError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for AudioError {}
