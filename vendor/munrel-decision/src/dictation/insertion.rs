// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Where Munrel inserted its text, and whether it may replace it. The
//! current paste path (clipboard + simulated ⌘V) cannot locate what it
//! inserted: that is represented explicitly, never filled with a guessed
//! range.

use serde::{Deserialize, Serialize};

use super::version::{Admissibility, StaleReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRange {
    pub start: usize,
    pub len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UntrackedReason {
    /// Clipboard + simulated paste: no range known.
    SimulatedPaste,
    /// No adapter for this app.
    NoAdapter,
    /// The adapter could not confirm the range after inserting.
    RangeNotConfirmed,
}

/// Captured by an adapter that verified the insertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedInsertion {
    pub adapter: String,
    pub app: String,
    pub window_id: String,
    pub field_id: String,
    pub range: TextRange,
    pub expected: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "tracking")]
pub enum InsertionRef {
    Untracked { reason: UntrackedReason },
    Tracked(TrackedInsertion),
}

/// Read by the same adapter at apply time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSnapshot {
    pub app: String,
    pub window_id: String,
    pub field_id: String,
    /// Text currently at the recorded range, if the field can still be read.
    pub text_at_range: Option<String>,
    /// The adapter can write this exact range (not just the focused field).
    pub range_writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "plan")]
pub enum ApplyPlan {
    Replace {
        range: TextRange,
    },
    PreviewAndCopy {
        reason: String,
    },
    /// The result belongs to stale inputs: not shown, not applied.
    Discard {
        reason: StaleReason,
    },
}

/// Decided right before applying (also for undoing a replacement: pass the
/// replacement as `expected`, so a later user edit is never undone).
pub fn plan_application(
    insertion: &InsertionRef,
    now: Option<&FieldSnapshot>,
    admissibility: &Admissibility,
) -> ApplyPlan {
    if let Admissibility::Stale { reason } = admissibility {
        return ApplyPlan::Discard {
            reason: reason.clone(),
        };
    }
    let preview = |reason: &str| ApplyPlan::PreviewAndCopy {
        reason: reason.into(),
    };
    let tracked = match insertion {
        InsertionRef::Untracked { .. } => return preview("insertion_not_tracked"),
        InsertionRef::Tracked(t) => t,
    };
    let Some(now) = now else {
        return preview("field_unreadable");
    };
    if now.app != tracked.app
        || now.window_id != tracked.window_id
        || now.field_id != tracked.field_id
    {
        return preview("target_changed");
    }
    if now.text_at_range.as_deref() != Some(tracked.expected.as_str()) {
        return preview("text_edited");
    }
    if !now.range_writable {
        return preview("range_not_writable");
    }
    ApplyPlan::Replace {
        range: tracked.range,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked() -> InsertionRef {
        InsertionRef::Tracked(TrackedInsertion {
            adapter: "ax-mail".into(),
            app: "Mail".into(),
            window_id: "w1".into(),
            field_id: "body".into(),
            range: TextRange { start: 10, len: 5 },
            expected: "salut".into(),
        })
    }

    fn snap(text: Option<&str>, writable: bool) -> FieldSnapshot {
        FieldSnapshot {
            app: "Mail".into(),
            window_id: "w1".into(),
            field_id: "body".into(),
            text_at_range: text.map(str::to_string),
            range_writable: writable,
        }
    }

    const OK: Admissibility = Admissibility::Admissible;

    #[test]
    fn untracked_insertion_falls_back_to_preview_and_copy() {
        let r = InsertionRef::Untracked {
            reason: UntrackedReason::SimulatedPaste,
        };
        assert_eq!(
            plan_application(&r, Some(&snap(Some("salut"), true)), &OK),
            ApplyPlan::PreviewAndCopy {
                reason: "insertion_not_tracked".into()
            }
        );
    }

    #[test]
    fn verified_tracked_insertion_can_be_replaced() {
        assert_eq!(
            plan_application(&tracked(), Some(&snap(Some("salut"), true)), &OK),
            ApplyPlan::Replace {
                range: TextRange { start: 10, len: 5 }
            }
        );
    }

    #[test]
    fn edited_text_moved_focus_or_readonly_range_never_replace() {
        assert!(matches!(
            plan_application(&tracked(), Some(&snap(Some("salut!"), true)), &OK),
            ApplyPlan::PreviewAndCopy { .. }
        ));
        assert!(matches!(
            plan_application(&tracked(), Some(&snap(Some("salut"), false)), &OK),
            ApplyPlan::PreviewAndCopy { .. }
        ));
        assert!(matches!(
            plan_application(&tracked(), None, &OK),
            ApplyPlan::PreviewAndCopy { .. }
        ));
        let mut other = snap(Some("salut"), true);
        other.field_id = "subject".into();
        assert!(matches!(
            plan_application(&tracked(), Some(&other), &OK),
            ApplyPlan::PreviewAndCopy { .. }
        ));
    }

    #[test]
    fn stale_result_is_discarded_not_previewed() {
        let stale = Admissibility::Stale {
            reason: StaleReason::NotFinal,
        };
        assert_eq!(
            plan_application(&tracked(), Some(&snap(Some("salut"), true)), &stale),
            ApplyPlan::Discard {
                reason: StaleReason::NotFinal
            }
        );
    }
}
