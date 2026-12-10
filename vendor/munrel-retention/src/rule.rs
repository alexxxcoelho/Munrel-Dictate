// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Rules and their evaluation (pure: no I/O).
//!
//! A rule = an item type + conditions + an action. Rules are ordered; the
//! first enabled rule whose type and conditions match an item decides for it.
//! An item no rule matches is kept.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a rule applies to. Stored as its [`ItemKind::id`]; add a variant (and
/// a sweep [`crate::Source`]) to cover another kind of data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A dictation (and an assistant voice message).
    Dictation,
    /// A meeting / interview (several voices, or recorded as a meeting).
    Meeting,
    /// An imported audio file.
    Import,
    /// A screen-capture frame image. Applied through the host's existing
    /// frame-retention setting, see [`screenshot_retention_days`].
    RememberScreenshot,
    /// The text read from a screen-capture frame. Applied by the host, see
    /// [`text_retention_hours`]; the app, window, address and time of the frame
    /// stay.
    RememberText,
}

impl ItemKind {
    pub const ALL: [ItemKind; 5] = [
        Self::Dictation,
        Self::Meeting,
        Self::Import,
        Self::RememberScreenshot,
        Self::RememberText,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Dictation => "dictation",
            Self::Meeting => "meeting",
            Self::Import => "import",
            Self::RememberScreenshot => "remember_screenshot",
            Self::RememberText => "remember_text",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    /// Recordings carry a duration and a size; screenshots carry neither
    /// condition here (their rule is a plain delay).
    pub fn has_conditions(self) -> bool {
        !matches!(self, Self::RememberScreenshot | Self::RememberText)
    }
}

/// Conditions of a rule; `None` = no constraint. Bounds: minimum inclusive,
/// maximum exclusive (« moins de 15 s » = `max_duration_ms: Some(15_000)`).
/// An item without the measured value (no duration known) fails a
/// condition that needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conditions {
    pub min_duration_ms: Option<u64>,
    pub max_duration_ms: Option<u64>,
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
}

impl Conditions {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn matches(&self, item: &ItemFacts) -> bool {
        within(item.duration_ms, self.min_duration_ms, self.max_duration_ms)
            && within(item.size_bytes, self.min_size_bytes, self.max_size_bytes)
    }
}

fn within(value: Option<u64>, min: Option<u64>, max: Option<u64>) -> bool {
    if min.is_none() && max.is_none() {
        return true;
    }
    let Some(v) = value else { return false };
    min.is_none_or(|m| v >= m) && max.is_none_or(|m| v < m)
}

/// What happens to a matching item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Action {
    /// Never saved (admission refuses it); an existing one goes at the next sweep.
    DontRecord,
    /// Deleted once older than `secs`.
    DeleteAfter { secs: u64 },
    /// Kept (stops the rules below from applying).
    Keep,
}

impl Action {
    pub fn id(self) -> &'static str {
        match self {
            Self::DontRecord => "dont_record",
            Self::DeleteAfter { .. } => "delete_after",
            Self::Keep => "keep",
        }
    }

    pub fn delay_secs(self) -> u64 {
        match self {
            Self::DeleteAfter { secs } => secs,
            _ => 0,
        }
    }

    pub fn from_parts(id: &str, delay_secs: u64) -> Option<Self> {
        match id {
            "dont_record" => Some(Self::DontRecord),
            "delete_after" => Some(Self::DeleteAfter { secs: delay_secs }),
            "keep" => Some(Self::Keep),
            _ => None,
        }
    }
}

/// One stored rule. `position` orders them (lowest first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub position: i64,
    pub enabled: bool,
    pub kind: ItemKind,
    pub conditions: Conditions,
    pub action: Action,
}

/// A rule before it is stored (no id / position yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDraft {
    pub enabled: bool,
    pub kind: ItemKind,
    pub conditions: Conditions,
    pub action: Action,
}

impl Rule {
    pub fn draft(&self) -> RuleDraft {
        RuleDraft {
            enabled: self.enabled,
            kind: self.kind,
            conditions: self.conditions.clone(),
            action: self.action,
        }
    }

    pub fn matches(&self, item: &ItemFacts) -> bool {
        self.enabled && self.kind == item.kind && self.conditions.matches(item)
    }
}

/// What the rules see of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemFacts {
    pub kind: ItemKind,
    pub duration_ms: Option<u64>,
    pub size_bytes: Option<u64>,
}

/// An item a sweep source lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub facts: ItemFacts,
    /// Short human label for the journal (title, file name).
    pub label: String,
}

/// The first matching rule, if any.
pub fn first_match<'a>(rules: &'a [Rule], item: &ItemFacts) -> Option<&'a Rule> {
    let mut sorted: Vec<&Rule> = rules.iter().collect();
    sorted.sort_by_key(|r| (r.position, r.id));
    sorted.into_iter().find(|r| r.matches(item))
}

/// Why an item goes (or would go) at a sweep at `now`; `None` = it stays.
pub fn expiry(rules: &[Rule], item: &Item, now: DateTime<Utc>) -> Option<i64> {
    let rule = first_match(rules, &item.facts)?;
    let age = (now - item.created_at).num_seconds().max(0) as u64;
    match rule.action {
        Action::DontRecord => Some(rule.id),
        Action::DeleteAfter { secs } if age >= secs => Some(rule.id),
        _ => None,
    }
}

/// The day count the frame rule asks of the host's existing frame-retention
/// setting (1..=3650): the first enabled
/// `RememberScreenshot` rule. `Keep` = 3650 (the setting's « toujours »);
/// `DontRecord` is not expressible there (`None`). No rule = `None`.
pub fn screenshot_retention_days(rules: &[Rule]) -> Option<u32> {
    let facts = ItemFacts {
        kind: ItemKind::RememberScreenshot,
        duration_ms: None,
        size_bytes: None,
    };
    let rule = first_match(rules, &facts)?;
    match rule.action {
        Action::DeleteAfter { secs } => Some(secs.div_ceil(86_400).clamp(1, 3650) as u32),
        Action::Keep => Some(3650),
        Action::DontRecord => None,
    }
}

/// Hours the host keeps the text of a screen-capture frame, 0 = always: the
/// first enabled `RememberText` rule, or always without one.
pub fn text_retention_hours(rules: &[Rule]) -> u32 {
    let facts = ItemFacts {
        kind: ItemKind::RememberText,
        duration_ms: None,
        size_bytes: None,
    };
    match first_match(rules, &facts).map(|r| r.action) {
        Some(Action::DeleteAfter { secs }) => secs.div_ceil(3600).clamp(1, 24 * 3650) as u32,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::default_rules;

    fn rules() -> Vec<Rule> {
        default_rules()
            .into_iter()
            .enumerate()
            .map(|(i, d)| Rule {
                id: i as i64 + 1,
                position: i as i64,
                enabled: d.enabled,
                kind: d.kind,
                conditions: d.conditions,
                action: d.action,
            })
            .collect()
    }

    fn dictation(secs: u64) -> ItemFacts {
        ItemFacts {
            kind: ItemKind::Dictation,
            duration_ms: Some(secs * 1000),
            size_bytes: None,
        }
    }

    #[test]
    fn defaults_by_duration() {
        let rules = rules();
        assert_eq!(
            first_match(&rules, &dictation(3)).unwrap().action,
            Action::DeleteAfter { secs: 3600 }
        );
        assert_eq!(
            first_match(&rules, &dictation(15)).unwrap().action,
            Action::DeleteAfter { secs: 86_400 }
        );
        assert_eq!(
            first_match(&rules, &dictation(60)).unwrap().action,
            Action::DeleteAfter { secs: 7 * 86_400 }
        );
        assert_eq!(
            first_match(&rules, &dictation(301)).unwrap().action,
            Action::DeleteAfter { secs: 30 * 86_400 }
        );
        let meeting = ItemFacts {
            kind: ItemKind::Meeting,
            duration_ms: Some(5_000),
            size_bytes: None,
        };
        assert_eq!(
            first_match(&rules, &meeting).unwrap().action,
            Action::DeleteAfter { secs: 90 * 86_400 }
        );
        let import = ItemFacts {
            kind: ItemKind::Import,
            duration_ms: Some(5_000),
            size_bytes: None,
        };
        assert!(first_match(&rules, &import).is_none());
        assert_eq!(screenshot_retention_days(&rules), Some(7));
        assert_eq!(text_retention_hours(&rules), 24);
        assert_eq!(text_retention_hours(&[]), 0);
    }

    #[test]
    fn unknown_duration_fails_a_duration_condition() {
        let rules = rules();
        let facts = ItemFacts {
            kind: ItemKind::Dictation,
            duration_ms: None,
            size_bytes: None,
        };
        // Skips the three bounded rules, lands on « le reste ».
        assert_eq!(
            first_match(&rules, &facts).unwrap().action,
            Action::DeleteAfter { secs: 30 * 86_400 }
        );
    }

    #[test]
    fn expiry_waits_for_the_delay() {
        let rules = rules();
        let now = Utc::now();
        let item = |age_secs: i64, secs: u64| Item {
            id: "x".into(),
            created_at: now - chrono::Duration::seconds(age_secs),
            facts: dictation(secs),
            label: String::new(),
        };
        assert!(expiry(&rules, &item(10, 30), now).is_none());
        assert!(expiry(&rules, &item(3601, 30), now).is_none());
        assert!(expiry(&rules, &item(86_401, 30), now).is_some());
        // Under 15 s: goes after 1 hour.
        assert!(expiry(&rules, &item(0, 2), now).is_none());
        assert!(expiry(&rules, &item(3601, 2), now).is_some());
    }

    #[test]
    fn disabled_rules_are_skipped() {
        let mut rules = rules();
        rules[1].enabled = false; // < 15 s
        assert_eq!(
            first_match(&rules, &dictation(3)).unwrap().action,
            Action::DeleteAfter { secs: 86_400 }
        );
    }
}
