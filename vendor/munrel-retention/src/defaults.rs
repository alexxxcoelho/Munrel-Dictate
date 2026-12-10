// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The rules a new store starts with.

use crate::rule::{Action, Conditions, ItemKind, RuleDraft};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

fn rule(kind: ItemKind, max_duration_secs: Option<u64>, action: Action) -> RuleDraft {
    RuleDraft {
        enabled: true,
        kind,
        conditions: Conditions {
            max_duration_ms: max_duration_secs.map(|s| s * 1000),
            ..Conditions::default()
        },
        action,
    }
}

/// In order:
/// 1. meetings: 3 months (before the duration rules, so a short meeting is kept);
/// 2. dictation under 15 s: 1 hour;
/// 3. under 1 min: 1 day;
/// 4. under 5 min: 1 week;
/// 5. every other dictation: 1 month;
/// 6. Screen-capture frames: 1 week;
/// 7. the text read from them: 1 day.
///
/// Imports match no default rule: they are kept.
pub fn default_rules() -> Vec<RuleDraft> {
    vec![
        rule(
            ItemKind::Meeting,
            None,
            Action::DeleteAfter { secs: 90 * DAY },
        ),
        rule(
            ItemKind::Dictation,
            Some(15),
            Action::DeleteAfter { secs: HOUR },
        ),
        rule(
            ItemKind::Dictation,
            Some(60),
            Action::DeleteAfter { secs: DAY },
        ),
        rule(
            ItemKind::Dictation,
            Some(5 * 60),
            Action::DeleteAfter { secs: 7 * DAY },
        ),
        rule(
            ItemKind::Dictation,
            None,
            Action::DeleteAfter { secs: 30 * DAY },
        ),
        rule(
            ItemKind::RememberScreenshot,
            None,
            Action::DeleteAfter { secs: 7 * DAY },
        ),
        remember_text_rule(),
    ]
}

/// Also added once to a store seeded before the kind existed.
pub(crate) fn remember_text_rule() -> RuleDraft {
    rule(
        ItemKind::RememberText,
        None,
        Action::DeleteAfter { secs: DAY },
    )
}
