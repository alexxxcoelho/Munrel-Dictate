// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Non-Windows stub.
//!
//! macOS exposes `kAudioDevicePropertyVolumeScalar` on the input scope, but it
//! is not settable on most USB microphones, so a half-working implementation
//! would be worse than an honest absence: the caller must be able to tell "we
//! cannot do this here" from "we tried and it did nothing".

use super::EndpointVolume;
use crate::error::AudioError;

pub fn read_default_capture() -> Result<EndpointVolume, AudioError> {
    Err(AudioError::new(
        "capture endpoint volume is only implemented on Windows",
    ))
}

pub fn set_default_capture_scalar(_scalar: f32) -> Result<EndpointVolume, AudioError> {
    Err(AudioError::new(
        "capture endpoint volume is only implemented on Windows",
    ))
}
