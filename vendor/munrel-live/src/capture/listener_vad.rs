// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The voice-activity backend the recording loops share: Silero VAD where the
//! model is available, the energy (RMS) gate otherwise.
//!
//! When the Silero model is missing, the caller decides whether to fetch it
//! (see [`crate::models`]); this module never downloads anything.

use std::path::Path;

#[cfg(not(any(target_os = "ios", target_os = "android")))]
use munrel_stt_v2::SileroVad;
use munrel_stt_v2::{EnergyVad, VadObservation, VoiceActivityDetector};

pub enum ListenerVad {
    Energy(EnergyVad),
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    Silero(Box<SileroVad>),
}

/// Default energy-gate threshold for the recording loops (`0.004` RMS).
pub const DEFAULT_VOLUME_THRESHOLD: f32 = 0.004;

impl ListenerVad {
    pub fn energy(volume_threshold: f32) -> Self {
        Self::Energy(EnergyVad {
            reference_rms: (volume_threshold / 0.55).max(f32::EPSILON),
        })
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Energy(_) => "energy-v2",
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            Self::Silero(_) => "silero-v2",
        }
    }

    /// The backend for the `live_vad_backend` setting (`"rms"` | `"silero"` |
    /// anything else = auto). Silero when its model file loads, the RMS gate
    /// otherwise — a missing model never blocks a recording.
    pub fn from_setting(setting: &str, silero_model: Option<&Path>, volume_threshold: f32) -> Self {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            let _ = (setting, silero_model);
            Self::energy(volume_threshold)
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            if setting == "rms" {
                return Self::energy(volume_threshold);
            }
            let Some(path) = silero_model.filter(|path| path.is_file()) else {
                if setting == "silero" {
                    tracing::warn!(
                        "live_vad_backend=silero but the model is not on disk; using the RMS gate"
                    );
                }
                return Self::energy(volume_threshold);
            };
            match SileroVad::load(path) {
                Ok(vad) => Self::Silero(Box::new(vad)),
                Err(error) => {
                    tracing::warn!(%error, "Silero VAD unavailable; falling back to the RMS gate for this session");
                    Self::energy(volume_threshold)
                }
            }
        }
    }
}

impl VoiceActivityDetector for ListenerVad {
    fn observe(&mut self, audio: &[f32]) -> VadObservation {
        match self {
            Self::Energy(vad) => vad.observe(audio),
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            Self::Silero(vad) => vad.observe(audio),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_setting_and_missing_model_both_give_the_energy_gate() {
        assert_eq!(
            ListenerVad::from_setting("rms", None, 0.004).backend_name(),
            "energy-v2"
        );
        assert_eq!(
            ListenerVad::from_setting("silero", None, 0.004).backend_name(),
            "energy-v2"
        );
        let missing = Path::new("/definitely/not/here/silero_vad.onnx");
        assert_eq!(
            ListenerVad::from_setting("auto", Some(missing), 0.004).backend_name(),
            "energy-v2"
        );
    }
}
