// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Typed signals before the decision model: only certain incompatibilities exclude, habits
//! only reorder, and a factual conflict is tied to one role of one context
//! revision.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::suggestion::PresetCandidate;

/// The role a person plays in a capture. A recipient and a mentioned person
/// never contradict each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactRole {
    Recipient,
    Mentioned,
    QuotedAuthor,
    ConversationMember,
    Invitee,
}

/// Something read from the interface (To: field, conversation name…).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub role: FactRole,
    pub value: String,
    pub context_rev: u64,
}

/// What a suggestion would present as fact ("Reply to Michel").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedClaim {
    pub role: FactRole,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub role: FactRole,
    pub observed: Vec<String>,
    pub claimed: String,
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A claim conflicts only with *current* observations of the *same* role
/// that it matches none of.
pub fn conflicts(
    observations: &[Observation],
    claims: &[PresentedClaim],
    context_rev: u64,
) -> Vec<Conflict> {
    claims
        .iter()
        .filter_map(|claim| {
            let observed: Vec<&Observation> = observations
                .iter()
                .filter(|o| o.role == claim.role && o.context_rev == context_rev)
                .collect();
            if observed.is_empty()
                || observed
                    .iter()
                    .any(|o| norm(&o.value) == norm(&claim.value))
            {
                return None;
            }
            Some(Conflict {
                role: claim.role,
                observed: observed.iter().map(|o| o.value.clone()).collect(),
                claimed: claim.value.clone(),
            })
        })
        .collect()
}

/// Result of the deterministic compatibility check of one preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compat {
    Compatible,
    /// Certain incompatibility (language, missing capability…).
    Incompatible,
    /// Missing metadata, unknown app, uncertain language: never eliminates.
    Unknown,
}

/// Keeps every candidate that is not certainly incompatible and does not
/// depend on a blocked role, puts habits first, then applies the budget.
/// `blocked_roles` = roles in conflict or with an unresolved identity: they
/// block personalisation built on them, not a punctuation fix.
pub fn preselect(
    candidates: Vec<(PresetCandidate, Vec<FactRole>)>,
    compat: &HashMap<String, Compat>,
    preferred: &[String],
    blocked_roles: &[FactRole],
    budget: usize,
) -> Vec<PresetCandidate> {
    let mut kept: Vec<PresetCandidate> = candidates
        .into_iter()
        .filter(|(c, _)| {
            compat.get(&c.id).copied().unwrap_or(Compat::Unknown) != Compat::Incompatible
        })
        .filter(|(_, depends_on)| !depends_on.iter().any(|r| blocked_roles.contains(r)))
        .map(|(c, _)| c)
        .collect();
    kept.sort_by_key(|c| !preferred.contains(&c.id));
    kept.truncate(budget);
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(role: FactRole, value: &str, rev: u64) -> Observation {
        Observation {
            role,
            value: value.into(),
            context_rev: rev,
        }
    }

    fn claim(role: FactRole, value: &str) -> PresentedClaim {
        PresentedClaim {
            role,
            value: value.into(),
        }
    }

    fn cand(id: &str) -> PresetCandidate {
        PresetCandidate {
            id: id.into(),
            label: id.into(),
            transformation: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn recipient_marc_and_mentioned_michel_do_not_conflict() {
        let o = [obs(FactRole::Recipient, "Marc", 1)];
        assert!(conflicts(&o, &[claim(FactRole::Mentioned, "Michel")], 1).is_empty());
        assert!(conflicts(&o, &[claim(FactRole::Recipient, "  marc ")], 1).is_empty());
    }

    #[test]
    fn presenting_michel_as_recipient_conflicts_with_observed_marc() {
        let o = [obs(FactRole::Recipient, "Marc", 1)];
        let c = conflicts(&o, &[claim(FactRole::Recipient, "Michel")], 1);
        assert_eq!(
            c,
            vec![Conflict {
                role: FactRole::Recipient,
                observed: vec!["Marc".into()],
                claimed: "Michel".into()
            }]
        );
    }

    #[test]
    fn outdated_observation_is_not_evidence() {
        let o = [obs(FactRole::Recipient, "Marc", 1)];
        assert!(conflicts(&o, &[claim(FactRole::Recipient, "Michel")], 2).is_empty());
    }

    #[test]
    fn unknown_metadata_never_eliminates_and_habits_do_not_veto() {
        let compat = HashMap::from([
            ("fr-only".to_string(), Compat::Incompatible),
            ("tagged".to_string(), Compat::Compatible),
        ]);
        let kept = preselect(
            vec![
                (cand("fr-only"), vec![]),
                (cand("untagged"), vec![]),
                (cand("tagged"), vec![]),
            ],
            &compat,
            &["tagged".to_string()],
            &[],
            3,
        );
        let ids: Vec<_> = kept.iter().map(|c| c.id.as_str()).collect();
        // Preferred first, the non-preferred untagged preset survives.
        assert_eq!(ids, ["tagged", "untagged"]);
    }

    #[test]
    fn blocked_identity_stops_personalisation_but_not_punctuation() {
        let kept = preselect(
            vec![
                (cand("personal-tone"), vec![FactRole::Recipient]),
                (cand("punctuation"), vec![]),
            ],
            &HashMap::new(),
            &[],
            &[FactRole::Recipient],
            3,
        );
        assert_eq!(
            kept.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["punctuation"]
        );
    }
}
