// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Input versions: a generation is applicable only to the exact inputs it
//! was produced from.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What a decision or a generation was computed from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputVersion {
    pub capture_id: String,
    pub transcript_rev: u64,
    pub context_rev: u64,
    pub preset_id: String,
    pub preset_version: u32,
    /// SHA-256 of the inputs actually sent (transcript, condensed context…).
    pub inputs_hash: String,
}

impl InputVersion {
    pub fn new(
        capture_id: impl Into<String>,
        transcript_rev: u64,
        context_rev: u64,
        preset_id: impl Into<String>,
        preset_version: u32,
        inputs: &[&str],
    ) -> Self {
        let mut hasher = Sha256::new();
        for input in inputs {
            // Length prefix: ["ab","c"] and ["a","bc"] must not collide.
            hasher.update((input.len() as u64).to_le_bytes());
            hasher.update(input.as_bytes());
        }
        Self {
            capture_id: capture_id.into(),
            transcript_rev,
            context_rev,
            preset_id: preset_id.into(),
            preset_version,
            inputs_hash: hex::encode(hasher.finalize()),
        }
    }
}

/// Text produced by a preset. Deliberately carries no confidence: the preset
/// decision's confidence says nothing about the fidelity of this text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedResult {
    pub version: InputVersion,
    pub text: String,
}

/// The capture as it stands when a result arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureState {
    pub capture_id: String,
    /// `None` while the user is still dictating.
    pub final_transcript_rev: Option<u64>,
    pub context_rev: u64,
    /// False once the context the result relied on is gone (window closed,
    /// recipient changed…).
    pub context_valid: bool,
    /// The generation was cancelled; a late answer is still rejected.
    pub cancelled: bool,
    pub preset_id: String,
    pub preset_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    OtherCapture,
    NotFinal,
    TranscriptRevision { produced: u64, current: u64 },
    ContextRevision { produced: u64, current: u64 },
    ContextInvalidated,
    PresetChanged,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum Admissibility {
    Admissible,
    Stale { reason: StaleReason },
}

/// Checked on reception and again right before applying.
pub fn check_generation(result: &GeneratedResult, now: &CaptureState) -> Admissibility {
    let v = &result.version;
    let stale = |reason| Admissibility::Stale { reason };
    if v.capture_id != now.capture_id {
        return stale(StaleReason::OtherCapture);
    }
    if now.cancelled {
        return stale(StaleReason::Cancelled);
    }
    let Some(final_rev) = now.final_transcript_rev else {
        return stale(StaleReason::NotFinal);
    };
    if v.transcript_rev != final_rev {
        return stale(StaleReason::TranscriptRevision {
            produced: v.transcript_rev,
            current: final_rev,
        });
    }
    if !now.context_valid {
        return stale(StaleReason::ContextInvalidated);
    }
    if v.context_rev != now.context_rev {
        return stale(StaleReason::ContextRevision {
            produced: v.context_rev,
            current: now.context_rev,
        });
    }
    if v.preset_id != now.preset_id || v.preset_version != now.preset_version {
        return stale(StaleReason::PresetChanged);
    }
    Admissibility::Admissible
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(transcript_rev: u64) -> GeneratedResult {
        GeneratedResult {
            version: InputVersion::new(
                "cap-1",
                transcript_rev,
                3,
                "email-formal",
                2,
                &["texte", "ctx"],
            ),
            text: "Bonjour Marc…".into(),
        }
    }

    fn state(final_rev: Option<u64>) -> CaptureState {
        CaptureState {
            capture_id: "cap-1".into(),
            final_transcript_rev: final_rev,
            context_rev: 3,
            context_valid: true,
            cancelled: false,
            preset_id: "email-formal".into(),
            preset_version: 2,
        }
    }

    #[test]
    fn matching_final_revision_is_admissible() {
        assert_eq!(
            check_generation(&result(7), &state(Some(7))),
            Admissibility::Admissible
        );
    }

    #[test]
    fn older_revision_is_rejected_even_if_preset_still_fits() {
        // "…enfin non, nous ne pouvons pas accepter" arrived after generation started.
        assert_eq!(
            check_generation(&result(6), &state(Some(7))),
            Admissibility::Stale {
                reason: StaleReason::TranscriptRevision {
                    produced: 6,
                    current: 7
                }
            }
        );
    }

    #[test]
    fn nothing_is_admissible_while_dictating() {
        assert_eq!(
            check_generation(&result(7), &state(None)),
            Admissibility::Stale {
                reason: StaleReason::NotFinal
            }
        );
    }

    #[test]
    fn late_answer_after_cancel_or_for_another_capture_is_rejected() {
        let mut s = state(Some(7));
        s.cancelled = true;
        assert_eq!(
            check_generation(&result(7), &s),
            Admissibility::Stale {
                reason: StaleReason::Cancelled
            }
        );
        let mut s = state(Some(7));
        s.capture_id = "cap-2".into();
        assert_eq!(
            check_generation(&result(7), &s),
            Admissibility::Stale {
                reason: StaleReason::OtherCapture
            }
        );
    }

    #[test]
    fn context_change_or_preset_upgrade_rejects() {
        let mut s = state(Some(7));
        s.context_rev = 4;
        assert!(matches!(
            check_generation(&result(7), &s),
            Admissibility::Stale {
                reason: StaleReason::ContextRevision { .. }
            }
        ));
        let mut s = state(Some(7));
        s.context_valid = false;
        assert_eq!(
            check_generation(&result(7), &s),
            Admissibility::Stale {
                reason: StaleReason::ContextInvalidated
            }
        );
        let mut s = state(Some(7));
        s.preset_version = 3;
        assert_eq!(
            check_generation(&result(7), &s),
            Admissibility::Stale {
                reason: StaleReason::PresetChanged
            }
        );
    }

    #[test]
    fn inputs_hash_is_boundary_sensitive() {
        let a = InputVersion::new("c", 1, 1, "p", 1, &["ab", "c"]);
        let b = InputVersion::new("c", 1, 1, "p", 1, &["a", "bc"]);
        assert_ne!(a.inputs_hash, b.inputs_hash);
    }
}
