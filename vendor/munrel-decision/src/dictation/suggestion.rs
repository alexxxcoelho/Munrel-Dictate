// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Preset suggestion: one decision-model call, questions built from already-known
//! candidates (questions of one request are independent — a question cannot
//! refer to another's answer), then the code decides.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{
    ChoiceOption, DecisionAnswer, DecisionAnswers, DecisionError, DecisionQuestion,
};

pub const BEST_QUESTION_ID: &str = "best";
pub const YES_OPTION_ID: &str = "yes";
pub const NO_OPTION_ID: &str = "no";

/// A preset admitted by preselection, described for the decision model (mapped from a
/// `ToolCard` by the caller).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetCandidate {
    pub id: String,
    pub label: String,
    /// What the transformation does to the text, in one sentence.
    pub transformation: String,
    #[serde(default)]
    pub good_when: Vec<String>,
    #[serde(default)]
    pub bad_when: Vec<String>,
    #[serde(default)]
    pub suggest_apps: Vec<String>,
    #[serde(default)]
    pub suggest_domains: Vec<String>,
    #[serde(default)]
    pub exclude_apps: Vec<String>,
    #[serde(default)]
    pub exclude_domains: Vec<String>,
}

fn utility_question_id(candidate_id: &str) -> String {
    format!("useful:{candidate_id}")
}

/// Relative ranking (`best`) + one absolute-utility question per candidate.
pub fn suggestion_questions(candidates: &[PresetCandidate]) -> Vec<DecisionQuestion> {
    questions(
        candidates,
        "Which transformation best fits what the user is writing?",
        "Would this transformation clearly improve the text the user dictated",
        "Yes, the text would be clearly better",
        "No, the text is already fine for this purpose or it would not help",
    )
}

/// The same questions about a meeting: what to run once it is over.
pub fn meeting_questions(candidates: &[PresetCandidate]) -> Vec<DecisionQuestion> {
    questions(
        candidates,
        "Which of these would be most useful to run once this meeting is over?",
        "Would running this after the meeting clearly help the user",
        "Yes, this meeting calls for it",
        "No, nothing said in this meeting calls for it",
    )
}

fn questions(
    candidates: &[PresetCandidate],
    best: &str,
    useful: &str,
    yes: &str,
    no: &str,
) -> Vec<DecisionQuestion> {
    let options = candidates
        .iter()
        .map(|c| ChoiceOption::new(&c.id, describe(c)))
        .collect();
    let mut questions = vec![DecisionQuestion::choice(
        BEST_QUESTION_ID,
        best,
        options,
        true,
    )];
    for c in candidates {
        questions.push(DecisionQuestion::choice(
            utility_question_id(&c.id),
            format!("{useful}: {}?", describe(c)),
            vec![
                ChoiceOption::new(YES_OPTION_ID, yes),
                ChoiceOption::new(NO_OPTION_ID, no),
            ],
            true,
        ));
    }
    questions
}

fn describe(c: &PresetCandidate) -> String {
    let mut s = format!("{} — {}", c.label, c.transformation);
    if !c.suggest_apps.is_empty() {
        s.push_str(&format!(" Apps: {}.", c.suggest_apps.join(", ")));
    }
    if !c.suggest_domains.is_empty() {
        s.push_str(&format!(" Domains: {}.", c.suggest_domains.join(", ")));
    }
    if !c.good_when.is_empty() {
        s.push_str(&format!(" Good when: {}.", c.good_when.join("; ")));
    }
    if !c.bad_when.is_empty() {
        s.push_str(&format!(" Not when: {}.", c.bad_when.join("; ")));
    }
    s
}

/// Explicit thresholds, tuned on real dictations (no hidden constant in the rule).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SuggestionPolicy {
    /// Minimum `confidence` of the `best` Choice (concentration of the
    /// distribution — not a probability of improvement).
    pub min_choice_confidence: f64,
    /// Minimum probability of `yes` on the winner's utility question.
    pub min_utility: f64,
    /// Minimum probability of `no` to conclude "nothing to improve".
    pub min_no_benefit: f64,
}

impl SuggestionPolicy {
    /// Starting point before measuring on real dictations: conservative, a
    /// silent Munrel beats an annoying one.
    pub const V1: Self = Self {
        min_choice_confidence: 0.6,
        min_utility: 0.75,
        min_no_benefit: 0.7,
    };
}

impl Default for SuggestionPolicy {
    fn default() -> Self {
        Self::V1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncertainReason {
    /// The decision model abstained on `best` without a clear "no" everywhere.
    ChoiceAbstained,
    ChoiceLowConfidence,
    /// The winner's utility is neither clearly yes nor clearly no.
    UtilityUnclear,
    /// The winner is not useful but another candidate is: never promote it.
    CandidateDisagreement,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum SuggestionOutcome {
    Match {
        preset_id: String,
        choice_confidence: f64,
        utility: f64,
    },
    /// Normal end: nothing to propose, no generation, no escalation.
    NoBenefit,
    Uncertain {
        reason: UncertainReason,
    },
    /// Transport / timeout / malformed answer: the paste is never delayed.
    Failed {
        kind: String,
    },
}

impl SuggestionOutcome {
    /// Only an uncertain *judgment* may justify a slower model; "nothing to
    /// improve" and failures never do.
    pub fn may_escalate(&self) -> bool {
        matches!(
            self,
            Self::Uncertain {
                reason: UncertainReason::ChoiceLowConfidence | UncertainReason::UtilityUnclear
            }
        )
    }
}

/// The failure kind a routine hands to the decision, read as text. The
/// graph passes `failed: "{{judge.failed}}"`: the null of a judgment that DID
/// answer renders empty through the expression engine, but as the string
/// `"null"` wherever the value itself is stringified — taken at face value,
/// that made every decision `failed`. Absent, blank or `"null"` means no
/// failure; anything else is the kind (`timeout`, `no_provider`…).
pub fn failure_kind(raw: Option<&str>) -> Option<&str> {
    let kind = raw?.trim();
    (!kind.is_empty() && !kind.eq_ignore_ascii_case("null")).then_some(kind)
}

/// A single suggested preset option when one or more candidates are proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedOption {
    pub id: String,
    pub label: String,
    pub transformation: String,
}

/// A preset suggestion as a surface shows it (the capture result, the
/// Capture inspector): the outcome's name, whether to propose, and the
/// proposed preset — `None` everywhere unless something is proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetProposal {
    /// `match` | `no_benefit` | `uncertain` | `failed` ([`SuggestionOutcome`]'s tag).
    pub outcome: String,
    pub propose: bool,
    pub preset_id: Option<String>,
    pub preset_label: Option<String>,
    pub preset_transformation: Option<String>,
    /// One or more high-utility candidates (ranked, capped at 3) to offer the
    /// user when proposing presets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<SuggestedOption>,
    /// Every candidate id, most recommended first — filled whatever the
    /// outcome (the menu's « Suggest… » sorts by it). Empty when the decision model did not
    /// answer.
    #[serde(default)]
    pub ranking: Vec<String>,
}

impl PresetProposal {
    /// Nothing could be decided (no Smart Decisions, the routine did not
    /// run): no proposal, never an error.
    pub fn failed() -> Self {
        Self {
            outcome: "failed".into(),
            propose: false,
            preset_id: None,
            preset_label: None,
            preset_transformation: None,
            choices: Vec::new(),
            ranking: Vec::new(),
        }
    }

    /// Read the output of `dictation.suggestion.decide`: the outcome tag,
    /// `propose` and `preset_*` (empty strings when nothing is proposed). A
    /// proposal needs `propose` on a `match` naming a preset; anything
    /// unreadable is [`Self::failed`].
    pub fn from_decision(output: &serde_json::Value) -> Self {
        let text = |key: &str| {
            output
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let outcome = match text("outcome").as_deref() {
            Some(outcome @ ("match" | "no_benefit" | "uncertain" | "failed")) => {
                outcome.to_string()
            }
            _ => return Self::failed(),
        };
        let ranking: Vec<String> = output
            .get("ranking")
            .and_then(serde_json::Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let preset_id = text("preset_id");
        let propose = outcome == "match"
            && output.get("propose").and_then(serde_json::Value::as_bool) == Some(true)
            && preset_id.is_some();
        if !propose {
            return Self {
                outcome,
                ranking,
                ..Self::failed()
            };
        }
        Self {
            outcome,
            propose,
            preset_id,
            preset_label: text("preset_label"),
            preset_transformation: text("preset_transformation"),
            choices: Vec::new(),
            ranking,
        }
    }
}

/// The candidates' ids from the most to the least recommended: the share the decision model
/// gives each in the relative `best` question first, the probability that
/// its own transformation would clearly improve the text second. Ties keep
/// the preselection order. A candidate the decision model did not weigh counts as zero, so a
/// partial answer still yields every id.
pub fn rank_candidates(candidates: &[PresetCandidate], answers: &DecisionAnswers) -> Vec<String> {
    let best = match answers.get(BEST_QUESTION_ID) {
        Some(DecisionAnswer::Choice { probabilities, .. }) => Some(probabilities),
        _ => None,
    };
    let mut scored: Vec<(&str, f64, f64)> = candidates
        .iter()
        .map(|c| {
            let relative = best.map_or(0.0, |p| prob(p, &c.id));
            let useful =
                yes_no(answers.get(&utility_question_id(&c.id))).map_or(0.0, |(yes, _)| yes);
            (c.id.as_str(), relative, useful)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.total_cmp(&a.2)));
    scored
        .into_iter()
        .map(|(id, _, _)| id.to_string())
        .collect()
}

/// Returns up to 3 candidate ids whose own `useful:<id>` yes probability meets
/// `policy.min_utility`, ordered by [`rank_candidates`].
pub fn useful_candidates(
    candidates: &[PresetCandidate],
    answers: &DecisionAnswers,
    policy: &SuggestionPolicy,
) -> Vec<String> {
    let ranked = rank_candidates(candidates, answers);
    ranked
        .into_iter()
        .filter(|id| {
            yes_no(answers.get(&utility_question_id(id)))
                .is_some_and(|(yes, _)| yes >= policy.min_utility)
        })
        .take(3)
        .collect()
}

fn yes_no(answer: Option<&DecisionAnswer>) -> Option<(f64, f64)> {
    match answer? {
        DecisionAnswer::Choice { probabilities, .. } => Some((
            prob(probabilities, YES_OPTION_ID),
            prob(probabilities, NO_OPTION_ID),
        )),
        DecisionAnswer::Score { .. } => None,
    }
}

fn prob(p: &BTreeMap<String, f64>, id: &str) -> f64 {
    p.get(id).copied().unwrap_or(0.0)
}

pub fn evaluate_suggestion(
    candidates: &[PresetCandidate],
    answers: Result<&DecisionAnswers, &DecisionError>,
    policy: &SuggestionPolicy,
) -> SuggestionOutcome {
    let answers = match answers {
        Ok(a) => a,
        Err(e) => {
            return SuggestionOutcome::Failed {
                kind: e.kind().to_string(),
            }
        }
    };
    if candidates.is_empty() {
        return SuggestionOutcome::NoBenefit;
    }
    let malformed = || SuggestionOutcome::Failed {
        kind: "malformed_answer".into(),
    };
    let mut utilities = Vec::with_capacity(candidates.len());
    for c in candidates {
        match yes_no(answers.get(&utility_question_id(&c.id))) {
            Some(yn) => utilities.push((c.id.as_str(), yn)),
            None => return malformed(),
        }
    }
    let useful = |id: &str| {
        utilities
            .iter()
            .any(|(cid, (yes, _))| *cid == id && *yes >= policy.min_utility)
    };
    let any_useful = utilities
        .iter()
        .any(|(_, (yes, _))| *yes >= policy.min_utility);
    let all_clear_no = utilities
        .iter()
        .all(|(_, (_, no))| *no >= policy.min_no_benefit);

    let Some(best) = answers.get(BEST_QUESTION_ID) else {
        return malformed();
    };
    let DecisionAnswer::Choice {
        selected,
        confidence,
        ..
    } = best
    else {
        return malformed();
    };
    let Some(winner) = selected.as_deref() else {
        return if all_clear_no {
            SuggestionOutcome::NoBenefit
        } else {
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::ChoiceAbstained,
            }
        };
    };
    let Some(&(_, (yes, no))) = utilities.iter().find(|(id, _)| *id == winner) else {
        return malformed();
    };

    if useful(winner) {
        if *confidence >= policy.min_choice_confidence {
            return SuggestionOutcome::Match {
                preset_id: winner.to_string(),
                choice_confidence: *confidence,
                utility: yes,
            };
        }
        return SuggestionOutcome::Uncertain {
            reason: UncertainReason::ChoiceLowConfidence,
        };
    }
    if any_useful {
        return SuggestionOutcome::Uncertain {
            reason: UncertainReason::CandidateDisagreement,
        };
    }
    if no >= policy.min_no_benefit {
        return SuggestionOutcome::NoBenefit;
    }
    SuggestionOutcome::Uncertain {
        reason: UncertainReason::UtilityUnclear,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: SuggestionPolicy = SuggestionPolicy {
        min_choice_confidence: 0.6,
        min_utility: 0.7,
        min_no_benefit: 0.7,
    };

    fn cand(id: &str) -> PresetCandidate {
        PresetCandidate {
            id: id.into(),
            label: format!("Preset {id}"),
            transformation: "rewrites the text".into(),
            good_when: vec!["replying to an email".into()],
            bad_when: vec!["chatting with friends".into()],
            ..Default::default()
        }
    }

    fn choice(selected: Option<&str>, confidence: f64, probs: &[(&str, f64)]) -> DecisionAnswer {
        DecisionAnswer::Choice {
            selected: selected.map(str::to_string),
            probabilities: probs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            confidence,
            abstained: selected.is_none(),
        }
    }

    fn answers(best: DecisionAnswer, utilities: &[(&str, f64)]) -> DecisionAnswers {
        let mut a = DecisionAnswers::default();
        a.answers.insert(BEST_QUESTION_ID.into(), best);
        for (id, yes) in utilities {
            a.answers.insert(
                utility_question_id(id),
                choice(
                    Some(if *yes >= 0.5 {
                        YES_OPTION_ID
                    } else {
                        NO_OPTION_ID
                    }),
                    0.9,
                    &[(YES_OPTION_ID, *yes), (NO_OPTION_ID, 1.0 - yes)],
                ),
            );
        }
        a
    }

    #[test]
    fn questions_are_self_contained_per_candidate() {
        let qs = suggestion_questions(&[cand("a"), cand("b")]);
        assert_eq!(qs.len(), 3);
        assert_eq!(qs[0].id(), BEST_QUESTION_ID);
        assert_eq!(qs[1].id(), "useful:a");
        // The utility question names its candidate instead of "the chosen one".
        let DecisionQuestion::Choice { prompt, .. } = &qs[2] else {
            panic!()
        };
        assert!(prompt.contains("Preset b"));
        assert!(prompt.contains("Not when: chatting with friends"));
        for q in &qs {
            q.validate().unwrap();
        }
    }

    #[test]
    fn winner_useful_and_confident_is_a_match() {
        let a = answers(
            choice(Some("a"), 0.8, &[("a", 0.8)]),
            &[("a", 0.9), ("b", 0.2)],
        );
        assert_eq!(
            evaluate_suggestion(&[cand("a"), cand("b")], Ok(&a), &POLICY),
            SuggestionOutcome::Match {
                preset_id: "a".into(),
                choice_confidence: 0.8,
                utility: 0.9
            }
        );
    }

    #[test]
    fn winner_not_useful_is_never_proposed_even_if_another_is() {
        // max(utilities) would wrongly validate A here.
        let a = answers(
            choice(Some("a"), 0.9, &[("a", 0.9)]),
            &[("a", 0.3), ("b", 0.95)],
        );
        let out = evaluate_suggestion(&[cand("a"), cand("b")], Ok(&a), &POLICY);
        assert_eq!(
            out,
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::CandidateDisagreement
            }
        );
        assert!(!out.may_escalate());
    }

    #[test]
    fn no_benefit_ends_without_escalation() {
        let a = answers(
            choice(Some("a"), 0.9, &[("a", 0.9)]),
            &[("a", 0.1), ("b", 0.2)],
        );
        let out = evaluate_suggestion(&[cand("a"), cand("b")], Ok(&a), &POLICY);
        assert_eq!(out, SuggestionOutcome::NoBenefit);
        assert!(!out.may_escalate());
    }

    #[test]
    fn abstention_with_clear_no_everywhere_is_no_benefit() {
        let a = answers(choice(None, 0.2, &[]), &[("a", 0.1)]);
        assert_eq!(
            evaluate_suggestion(&[cand("a")], Ok(&a), &POLICY),
            SuggestionOutcome::NoBenefit
        );
    }

    #[test]
    fn low_choice_confidence_or_unclear_utility_is_uncertain_and_may_escalate() {
        let a = answers(choice(Some("a"), 0.4, &[("a", 0.4)]), &[("a", 0.9)]);
        let out = evaluate_suggestion(&[cand("a")], Ok(&a), &POLICY);
        assert_eq!(
            out,
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::ChoiceLowConfidence
            }
        );
        assert!(out.may_escalate());
        let a = answers(choice(Some("a"), 0.9, &[("a", 0.9)]), &[("a", 0.5)]);
        assert_eq!(
            evaluate_suggestion(&[cand("a")], Ok(&a), &POLICY),
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::UtilityUnclear
            }
        );
    }

    #[test]
    fn provider_error_or_missing_answer_is_failed() {
        let out = evaluate_suggestion(
            &[cand("a")],
            Err(&DecisionError::Timeout(std::time::Duration::from_millis(
                800,
            ))),
            &POLICY,
        );
        assert!(matches!(out, SuggestionOutcome::Failed { .. }));
        assert!(!out.may_escalate());
        let a = answers(choice(Some("a"), 0.9, &[]), &[]);
        assert_eq!(
            evaluate_suggestion(&[cand("a")], Ok(&a), &POLICY),
            SuggestionOutcome::Failed {
                kind: "malformed_answer".into()
            }
        );
    }

    #[test]
    fn an_interpolated_null_is_no_failure() {
        // `failed: "{{judge.failed}}"` after the decision model answered.
        assert_eq!(failure_kind(Some("null")), None);
        assert_eq!(failure_kind(Some(" NULL ")), None);
        assert_eq!(failure_kind(Some("")), None);
        assert_eq!(failure_kind(Some("  ")), None);
        assert_eq!(failure_kind(None), None);
        assert_eq!(failure_kind(Some("timeout")), Some("timeout"));
        assert_eq!(failure_kind(Some(" no_provider ")), Some("no_provider"));
    }

    #[test]
    fn a_proposal_is_read_off_a_match_naming_its_preset() {
        let decided = serde_json::json!({
            "outcome": "match", "preset_id": "email-formal", "choice_confidence": 0.9, "utility": 0.8,
            "may_escalate": false, "propose": true,
            "preset_label": "Email formel", "preset_transformation": "Rewrites it as a formal email."
        });
        assert_eq!(
            PresetProposal::from_decision(&decided),
            PresetProposal {
                outcome: "match".into(),
                propose: true,
                preset_id: Some("email-formal".into()),
                preset_label: Some("Email formel".into()),
                preset_transformation: Some("Rewrites it as a formal email.".into()),
                choices: Vec::new(),
                ranking: Vec::new(),
            }
        );
    }

    #[test]
    fn ranking_sorts_by_the_relative_share_then_by_utility() {
        let candidates = [cand("a"), cand("b"), cand("c")];
        let a = answers(
            choice(Some("b"), 0.8, &[("a", 0.1), ("b", 0.6), ("c", 0.3)]),
            &[("a", 0.9), ("b", 0.2), ("c", 0.4)],
        );
        assert_eq!(rank_candidates(&candidates, &a), ["b", "c", "a"]);
        // Equal shares: the more useful one first, then the preselection order.
        let tie = answers(
            choice(None, 0.0, &[("a", 0.3), ("b", 0.3), ("c", 0.3)]),
            &[("a", 0.1), ("b", 0.8), ("c", 0.8)],
        );
        assert_eq!(rank_candidates(&candidates, &tie), ["b", "c", "a"]);
        // The decision model weighed nothing: every id still comes back, in order.
        assert_eq!(
            rank_candidates(&candidates, &DecisionAnswers::default()),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn the_ranking_survives_a_decision_without_proposal() {
        let nothing = serde_json::json!({
            "outcome": "uncertain", "propose": false, "ranking": ["b", "a"]
        });
        assert_eq!(PresetProposal::from_decision(&nothing).ranking, ["b", "a"]);
        let matched = serde_json::json!({
            "outcome": "match", "propose": true, "preset_id": "b", "ranking": ["b", "a"]
        });
        assert_eq!(PresetProposal::from_decision(&matched).ranking, ["b", "a"]);
    }

    #[test]
    fn no_proposal_leaves_the_preset_empty() {
        let nothing = serde_json::json!({
            "outcome": "no_benefit", "may_escalate": false, "propose": false,
            "preset_id": "", "preset_label": "", "preset_transformation": ""
        });
        let read = PresetProposal::from_decision(&nothing);
        assert_eq!(
            read,
            PresetProposal {
                outcome: "no_benefit".into(),
                ..PresetProposal::failed()
            }
        );
        assert_eq!(read.preset_id, None);

        let uncertain = serde_json::json!({ "outcome": "uncertain", "reason": "utility_unclear", "propose": false });
        assert_eq!(
            PresetProposal::from_decision(&uncertain).outcome,
            "uncertain"
        );

        // A match without `propose`, or without a preset, is never proposed.
        let half = serde_json::json!({ "outcome": "match", "propose": false, "preset_id": "a" });
        assert!(!PresetProposal::from_decision(&half).propose);
        let nameless = serde_json::json!({ "outcome": "match", "propose": true, "preset_id": "" });
        assert!(!PresetProposal::from_decision(&nameless).propose);
    }

    #[test]
    fn an_unreadable_decision_is_failed() {
        for output in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({ "outcome": "maybe" }),
        ] {
            assert_eq!(
                PresetProposal::from_decision(&output),
                PresetProposal::failed(),
                "{output}"
            );
        }
        let json = serde_json::to_value(PresetProposal::failed()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "outcome": "failed", "propose": false,
                "preset_id": null, "preset_label": null, "preset_transformation": null,
                "ranking": []
            })
        );
    }

    #[test]
    fn the_outcome_tags_are_the_ones_a_proposal_reads() {
        // `from_decision` matches on these names: they must stay the tags.
        let tags: Vec<String> = [
            SuggestionOutcome::Match {
                preset_id: "a".into(),
                choice_confidence: 0.9,
                utility: 0.9,
            },
            SuggestionOutcome::NoBenefit,
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::UtilityUnclear,
            },
            SuggestionOutcome::Failed {
                kind: "timeout".into(),
            },
        ]
        .iter()
        .map(|o| {
            serde_json::to_value(o).unwrap()["outcome"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(tags, ["match", "no_benefit", "uncertain", "failed"]);
    }
}
