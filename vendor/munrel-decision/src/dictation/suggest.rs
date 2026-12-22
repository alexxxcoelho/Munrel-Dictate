// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! « After every transcription, ask the decision model whether one of the user's snippets or
//! workflows should be proposed » — the whole call, over any
//! [`DecisionProvider`]. Every
//! candidate the user has is presented, the policy decides, nothing is
//! applied here.
//!
//! Candidate ids are opaque to the decision model; the caller encodes how to apply them
//! (`snippet:<id>`, `workflow:<id>`).
use std::time::Duration;

use crate::provider::DecisionProvider;
use crate::types::{DecisionContext, DecisionState, MAX_FIELD_CHARS};

use super::suggestion::{
    evaluate_suggestion, meeting_questions, rank_candidates, suggestion_questions,
    useful_candidates, PresetCandidate, PresetProposal, SuggestedOption, SuggestionOutcome,
    SuggestionPolicy, UncertainReason,
};

/// The decision model answers in well under this; the paste never waits for it anyway.
pub const SUGGEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Longest description of one candidate sent to the decision model (labels stay whole).
const MAX_DESCRIPTION_CHARS: usize = 280;
/// Longest accessibility-extracted window text sent to the decision model.
/// Kept well below [`MAX_FIELD_CHARS`] and [`MAX_STATE_BYTES`] even with UTF-8.
const MAX_WINDOW_CONTENT_CHARS: usize = 1_500;

/// What the user just dictated, and where.
#[derive(Debug, Clone, Default)]
pub struct DictationContext {
    pub text: String,
    pub front_app: Option<String>,
    pub window_title: Option<String>,
    /// Active browser tab URL, when the focused window is a browser.
    pub browser_url: Option<String>,
    /// Accessibility-extracted text visible in the active window (clipped).
    pub window_content: Option<String>,
    /// A meeting being recorded (or just ended), not a dictation: the text is
    /// what was said, and the candidate would run once the meeting is over.
    pub meeting: bool,
}

/// How a preset's app / domain rules relate to the active window context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMatch {
    /// Excluded by `exclude_apps` or `exclude_domains`.
    Excluded,
    /// Matched one or more `suggest_apps` or `suggest_domains` rules.
    Matched(Vec<String>),
    /// No explicit match or exclusion.
    Neutral,
}

/// Extract the host (without scheme, credentials, port, or path) from a URL.
pub fn extract_domain(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = match trimmed.split_once("://") {
        Some((_, rest)) => rest,
        None => trimmed,
    };
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next()?.trim_start_matches('[')
    } else {
        host_port.split(':').next()?
    };
    let host = host.trim().trim_end_matches('.');
    (!host.is_empty() && !host.contains(char::is_whitespace)).then_some(host)
}

/// Match `url` against a domain pattern (`linkedin.com` matches `linkedin.com`
/// and `www.linkedin.com`, not `notlinkedin.com`; `github.com/org` also
/// requires the URL path to start with `/org`).
pub fn matches_domain(url: &str, pattern: &str) -> bool {
    let Some(host) = extract_domain(url) else {
        return false;
    };
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let pat_no_scheme = pattern.split_once("://").map_or(pattern, |(_, r)| r);
    let (pat_host_raw, pat_path) = match pat_no_scheme.split_once('/') {
        Some((h, p)) => (h, Some(p.trim_end_matches('/'))),
        None => (pat_no_scheme, None),
    };
    let pat_host = pat_host_raw
        .split(':')
        .next()
        .unwrap_or(pat_host_raw)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if pat_host.is_empty() {
        return false;
    }
    let host_lower = host.to_ascii_lowercase();
    let host_ok = host_lower == pat_host
        || (host_lower.len() > pat_host.len()
            && host_lower.ends_with(&pat_host)
            && host_lower.as_bytes()[host_lower.len() - pat_host.len() - 1] == b'.');
    if !host_ok {
        return false;
    }
    match pat_path.filter(|p| !p.is_empty()) {
        None => true,
        Some(prefix) => {
            let after_scheme = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
            let path = after_scheme
                .split_once('/')
                .map(|(_, p)| p.split(['?', '#']).next().unwrap_or(""))
                .unwrap_or("")
                .to_ascii_lowercase();
            let prefix_lower = prefix.to_ascii_lowercase();
            path == prefix_lower || path.starts_with(&format!("{prefix_lower}/"))
        }
    }
}

fn matches_app(front_app: &str, pattern: &str) -> bool {
    let pat = pattern.trim().to_ascii_lowercase();
    let app = front_app.trim().to_ascii_lowercase();
    !pat.is_empty() && !app.is_empty() && app.contains(&pat)
}

/// Evaluate a candidate's app / domain rules against `ctx`.
pub fn match_candidate_context(
    ctx: &DictationContext,
    candidate: &PresetCandidate,
) -> ContextMatch {
    let app = ctx.front_app.as_deref().map(str::trim).unwrap_or("");
    let url = ctx.browser_url.as_deref().map(str::trim).unwrap_or("");

    if !app.is_empty() && candidate.exclude_apps.iter().any(|p| matches_app(app, p)) {
        return ContextMatch::Excluded;
    }
    if !url.is_empty()
        && candidate
            .exclude_domains
            .iter()
            .any(|p| matches_domain(url, p))
    {
        return ContextMatch::Excluded;
    }

    let mut reasons = Vec::new();
    if !app.is_empty() {
        for p in &candidate.suggest_apps {
            if matches_app(app, p) {
                reasons.push(format!("app:{p}"));
                break;
            }
        }
    }
    if !url.is_empty() {
        for p in &candidate.suggest_domains {
            if matches_domain(url, p) {
                reasons.push(format!("domain:{p}"));
                break;
            }
        }
    }
    if reasons.is_empty() {
        ContextMatch::Neutral
    } else {
        ContextMatch::Matched(reasons)
    }
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The reduced state the decision model reads: the dictation (its start and end when it is
/// long) and the app / web page it went to.
pub fn suggestion_state(ctx: &DictationContext) -> DecisionState {
    suggestion_state_with_matches(ctx, &[])
}

fn suggestion_state_with_matches(
    ctx: &DictationContext,
    candidates: &[PresetCandidate],
) -> DecisionState {
    let chars: Vec<char> = ctx.text.trim().chars().collect();
    let utterance = if chars.len() <= MAX_FIELD_CHARS {
        chars.iter().collect()
    } else {
        let half = MAX_FIELD_CHARS / 2 - 3;
        format!(
            "{} […] {}",
            chars[..half].iter().collect::<String>(),
            chars[chars.len() - half..].iter().collect::<String>()
        )
    };
    let purpose = if ctx.meeting {
        "The user is in a meeting and the text is what has been said. Decide whether one of their workflows or snippets should be proposed to run once the meeting is over."
    } else {
        "The user just dictated a text. Decide whether one of their snippets (text transformations) or workflows should be proposed for it. front_app, browser_domain, browser_url, window_title and window_content say where the text is being written and what is visible in the active window (e-mail composer, messaging, code, social network…): one made for that app or domain is a strong candidate."
    };
    let mut state = DecisionState::new(purpose).field("utterance", utterance);
    if let Some(app) = ctx
        .front_app
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state = state.field("front_app", clip(app, 200));
    }
    if let Some(url) = ctx
        .browser_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(domain) = extract_domain(url) {
            state = state.field("browser_domain", clip(domain, 160));
        }
        state = state.field("browser_url", clip(url, 300));
    }
    if let Some(title) = ctx
        .window_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state = state.field("window_title", clip(title, 300));
    }
    if let Some(content) = ctx
        .window_content
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state = state.field("window_content", clip(content, MAX_WINDOW_CONTENT_CHARS));
    }
    let matched: Vec<String> = candidates
        .iter()
        .filter_map(|c| match match_candidate_context(ctx, c) {
            ContextMatch::Matched(reasons) => Some(format!("{} ({})", c.label, reasons.join(", "))),
            _ => None,
        })
        .collect();
    if !matched.is_empty() {
        state = state.field("context_matches", clip(&matched.join("; "), 400));
    }
    state
}

fn trimmed(candidates: &[PresetCandidate]) -> Vec<PresetCandidate> {
    candidates
        .iter()
        .map(|c| PresetCandidate {
            transformation: clip(&c.transformation, MAX_DESCRIPTION_CHARS),
            good_when: c.good_when.iter().take(4).map(|s| clip(s, 120)).collect(),
            bad_when: c.bad_when.iter().take(4).map(|s| clip(s, 120)).collect(),
            suggest_apps: c.suggest_apps.iter().take(8).map(|s| clip(s, 40)).collect(),
            suggest_domains: c
                .suggest_domains
                .iter()
                .take(8)
                .map(|s| clip(s, 60))
                .collect(),
            exclude_apps: c.exclude_apps.iter().take(6).map(|s| clip(s, 40)).collect(),
            exclude_domains: c
                .exclude_domains
                .iter()
                .take(6)
                .map(|s| clip(s, 60))
                .collect(),
            ..c.clone()
        })
        .collect()
}

/// Build a deterministic proposal when one or more non-excluded candidates
/// explicitly match the active app or browser domain.
pub fn context_matched_proposal(
    ctx: &DictationContext,
    candidates: &[PresetCandidate],
    ranking: &[String],
) -> Option<PresetProposal> {
    if ctx.meeting || ctx.text.trim().is_empty() {
        return None;
    }
    let mut matched: Vec<&PresetCandidate> = candidates
        .iter()
        .filter(|c| matches!(match_candidate_context(ctx, c), ContextMatch::Matched(_)))
        .collect();
    if matched.is_empty() {
        return None;
    }
    if !ranking.is_empty() {
        matched.sort_by_key(|c| {
            ranking
                .iter()
                .position(|id| id == &c.id)
                .unwrap_or(usize::MAX)
        });
    }
    let choices: Vec<SuggestedOption> = matched
        .iter()
        .take(3)
        .map(|c| SuggestedOption {
            id: c.id.clone(),
            label: c.label.clone(),
            transformation: c.transformation.clone(),
        })
        .collect();
    let top = choices.first()?;
    let final_ranking = if ranking.is_empty() {
        matched.iter().map(|c| c.id.clone()).collect()
    } else {
        ranking.to_vec()
    };
    Some(PresetProposal {
        outcome: "match".into(),
        propose: true,
        preset_id: Some(top.id.clone()),
        preset_label: Some(top.label.clone()),
        preset_transformation: Some(top.transformation.clone()),
        choices,
        ranking: final_ranking,
    })
}

/// One decision-model call over every eligible candidate, then the policy. Never an error: an
/// empty text or no candidate is `no_benefit`, a failed call is `failed`.
pub async fn suggest_for_dictation(
    provider: &dyn DecisionProvider,
    ctx: &DictationContext,
    candidates: &[PresetCandidate],
    policy: &SuggestionPolicy,
) -> PresetProposal {
    if ctx.text.trim().is_empty() || candidates.is_empty() {
        return PresetProposal {
            outcome: "no_benefit".into(),
            ..PresetProposal::failed()
        };
    }
    let eligible: Vec<PresetCandidate> = candidates
        .iter()
        .filter(|c| match_candidate_context(ctx, c) != ContextMatch::Excluded)
        .cloned()
        .collect();
    if eligible.is_empty() {
        return PresetProposal {
            outcome: "no_benefit".into(),
            ..PresetProposal::failed()
        };
    }
    let candidates = trimmed(&eligible);
    let matched_only: Vec<PresetCandidate> = candidates
        .iter()
        .filter(|c| {
            !ctx.meeting && matches!(match_candidate_context(ctx, c), ContextMatch::Matched(_))
        })
        .cloned()
        .collect();
    if matched_only.len() == 1 {
        if let Some(proposal) = context_matched_proposal(ctx, &matched_only, &[]) {
            return proposal;
        }
    }
    let questions = if ctx.meeting {
        meeting_questions(&candidates)
    } else {
        suggestion_questions(&candidates)
    };
    let answers = provider
        .decide_with(
            suggestion_state_with_matches(ctx, &candidates),
            questions,
            DecisionContext::default().timeout(SUGGEST_TIMEOUT),
        )
        .await;
    let outcome = evaluate_suggestion(&candidates, answers.as_ref(), policy);
    let ranking = answers
        .as_ref()
        .map(|a| rank_candidates(&candidates, a))
        .unwrap_or_default();
    let useful_ids = answers
        .as_ref()
        .map(|a| useful_candidates(&candidates, a, policy))
        .unwrap_or_default();
    let choices: Vec<SuggestedOption> = useful_ids
        .iter()
        .filter_map(|id| {
            candidates
                .iter()
                .find(|c| &c.id == id)
                .map(|c| SuggestedOption {
                    id: c.id.clone(),
                    label: c.label.clone(),
                    transformation: c.transformation.clone(),
                })
        })
        .collect();
    let mut proposal = proposal_of(&outcome, &candidates, ranking);
    if !proposal.propose
        && matches!(
            outcome,
            SuggestionOutcome::Uncertain {
                reason: UncertainReason::ChoiceLowConfidence
            }
        )
        && choices.len() >= 2
    {
        proposal.outcome = "match".into();
        proposal.propose = true;
        proposal.preset_id = Some(choices[0].id.clone());
        proposal.preset_label = Some(choices[0].label.clone());
        proposal.preset_transformation = Some(choices[0].transformation.clone());
    }
    if proposal.propose {
        if !choices.is_empty() {
            proposal.choices = choices;
        } else if let (Some(id), Some(label), Some(transformation)) = (
            proposal.preset_id.clone(),
            proposal.preset_label.clone(),
            proposal.preset_transformation.clone(),
        ) {
            proposal.choices = vec![SuggestedOption {
                id,
                label,
                transformation,
            }];
        }
    }
    if !proposal.propose && !matched_only.is_empty() {
        if let Some(fallback) = context_matched_proposal(ctx, &matched_only, &proposal.ranking) {
            return fallback;
        }
    }
    proposal
}

/// The surface's view of an outcome.
pub fn proposal_of(
    outcome: &SuggestionOutcome,
    candidates: &[PresetCandidate],
    ranking: Vec<String>,
) -> PresetProposal {
    let tag = match outcome {
        SuggestionOutcome::Match { .. } => "match",
        SuggestionOutcome::NoBenefit => "no_benefit",
        SuggestionOutcome::Uncertain { .. } => "uncertain",
        SuggestionOutcome::Failed { .. } => "failed",
    };
    match outcome {
        SuggestionOutcome::Match { preset_id, .. } => {
            let chosen = candidates.iter().find(|c| &c.id == preset_id);
            let choices = chosen
                .map(|c| {
                    vec![SuggestedOption {
                        id: c.id.clone(),
                        label: c.label.clone(),
                        transformation: c.transformation.clone(),
                    }]
                })
                .unwrap_or_default();
            PresetProposal {
                outcome: tag.into(),
                propose: chosen.is_some(),
                preset_id: chosen.map(|c| c.id.clone()),
                preset_label: chosen.map(|c| c.label.clone()),
                preset_transformation: chosen.map(|c| c.transformation.clone()),
                choices,
                ranking,
            }
        }
        _ => PresetProposal {
            outcome: tag.into(),
            ranking,
            ..PresetProposal::failed()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockDecisionProvider;

    fn cand(id: &str) -> PresetCandidate {
        PresetCandidate {
            id: id.into(),
            label: id.into(),
            transformation: "x".repeat(1000),
            ..Default::default()
        }
    }

    #[test]
    fn a_long_dictation_keeps_its_start_and_end_within_the_limit() {
        let ctx = DictationContext {
            text: "a".repeat(5000) + "FIN",
            ..Default::default()
        };
        let state = suggestion_state(&ctx);
        assert!(state.check_limits().is_ok());
        assert!(state.fields["utterance"].ends_with("FIN"));
    }

    #[test]
    fn descriptions_are_clipped() {
        let t = trimmed(&[cand("snippet:a")]);
        assert!(t[0].transformation.chars().count() <= MAX_DESCRIPTION_CHARS);
    }

    #[tokio::test]
    async fn nothing_to_judge_is_no_benefit_without_a_call() {
        let mock = MockDecisionProvider::new();
        let empty = DictationContext {
            text: "  ".into(),
            ..Default::default()
        };
        let p =
            suggest_for_dictation(&mock, &empty, &[cand("snippet:a")], &SuggestionPolicy::V1).await;
        assert_eq!(p.outcome, "no_benefit");
        assert!(!p.propose);
        let ctx = DictationContext {
            text: "bonjour".into(),
            ..Default::default()
        };
        let p = suggest_for_dictation(&mock, &ctx, &[], &SuggestionPolicy::V1).await;
        assert_eq!(p.outcome, "no_benefit");
    }

    #[test]
    fn window_content_is_included_and_clipped_within_limits() {
        let ctx = DictationContext {
            text: "bonjour".into(),
            front_app: Some("Mail".into()),
            window_title: Some("Nouveau message".into()),
            browser_url: None,
            window_content: Some("À : alice@example.com\n".to_owned() + &"x".repeat(4_000)),
            meeting: false,
        };
        let state = suggestion_state(&ctx);
        assert!(state.check_limits().is_ok());
        let content = state
            .fields
            .get("window_content")
            .expect("window_content field present");
        assert!(content.chars().count() <= MAX_WINDOW_CONTENT_CHARS);
        assert!(content.starts_with("À : alice@example.com"));
        assert!(content.ends_with('…'));
    }

    #[test]
    fn empty_window_content_is_omitted() {
        let ctx = DictationContext {
            text: "bonjour".into(),
            window_content: Some("   \n\t ".into()),
            ..Default::default()
        };
        let state = suggestion_state(&ctx);
        assert!(!state.fields.contains_key("window_content"));
    }

    #[test]
    fn browser_url_extracts_domain_and_matches_candidates() {
        let ctx = DictationContext {
            text: "voici mon retour sur la release".into(),
            front_app: Some("Google Chrome".into()),
            window_title: Some("LinkedIn".into()),
            browser_url: Some("https://www.linkedin.com/feed/".into()),
            ..Default::default()
        };
        let linkedin = PresetCandidate {
            id: "snippet:linkedin".into(),
            label: "Post LinkedIn".into(),
            transformation: "Post LinkedIn".into(),
            suggest_domains: vec!["linkedin.com".into()],
            ..Default::default()
        };
        let email = PresetCandidate {
            id: "snippet:email".into(),
            label: "E-mail".into(),
            transformation: "E-mail".into(),
            suggest_apps: vec!["Mail".into()],
            suggest_domains: vec!["mail.google.com".into()],
            exclude_domains: vec!["linkedin.com".into()],
            ..Default::default()
        };
        assert_eq!(
            match_candidate_context(&ctx, &linkedin),
            ContextMatch::Matched(vec!["domain:linkedin.com".into()])
        );
        assert_eq!(
            match_candidate_context(&ctx, &email),
            ContextMatch::Excluded
        );
        let state = suggestion_state_with_matches(&ctx, &[linkedin, email]);
        assert_eq!(
            state.fields.get("browser_domain").map(String::as_str),
            Some("www.linkedin.com")
        );
        assert!(state
            .fields
            .get("context_matches")
            .unwrap()
            .contains("Post LinkedIn"));
        assert!(!state
            .fields
            .get("context_matches")
            .unwrap()
            .contains("E-mail"));
    }

    #[tokio::test]
    async fn all_excluded_candidates_return_no_benefit_without_calling_provider() {
        let mock = MockDecisionProvider::new();
        let ctx = DictationContext {
            text: "salut".into(),
            front_app: Some("Mail".into()),
            browser_url: Some("https://mail.google.com/mail/u/0/".into()),
            ..Default::default()
        };
        let msg = PresetCandidate {
            id: "snippet:msg".into(),
            label: "Message".into(),
            transformation: "Message".into(),
            exclude_apps: vec!["Mail".into()],
            exclude_domains: vec!["mail.google.com".into()],
            ..Default::default()
        };
        let p = suggest_for_dictation(&mock, &ctx, &[msg], &SuggestionPolicy::V1).await;
        assert_eq!(p.outcome, "no_benefit");
        assert!(!p.propose);
    }

    #[tokio::test]
    async fn multiple_useful_candidates_propose_all_choices_even_when_best_splits() {
        use crate::types::DecisionAnswer;
        use std::collections::BTreeMap;

        let mut answers = BTreeMap::new();
        let mut best_probs = BTreeMap::new();
        best_probs.insert("snippet:a".into(), 0.52);
        best_probs.insert("snippet:b".into(), 0.48);
        answers.insert(
            "best".into(),
            DecisionAnswer::Choice {
                selected: Some("snippet:a".into()),
                probabilities: best_probs,
                confidence: 0.52,
                abstained: false,
            },
        );
        for id in ["snippet:a", "snippet:b"] {
            let mut yn = BTreeMap::new();
            yn.insert("yes".into(), 0.85);
            yn.insert("no".into(), 0.15);
            answers.insert(
                format!("useful:{id}"),
                DecisionAnswer::Choice {
                    selected: Some("yes".into()),
                    probabilities: yn,
                    confidence: 0.85,
                    abstained: false,
                },
            );
        }
        let mock = MockDecisionProvider::new().push(Ok(crate::types::DecisionAnswers {
            answers,
            ..Default::default()
        }));
        let ctx = DictationContext {
            text: "bonjour".into(),
            ..Default::default()
        };
        let p = suggest_for_dictation(
            &mock,
            &ctx,
            &[cand("snippet:a"), cand("snippet:b")],
            &SuggestionPolicy::V1,
        )
        .await;
        assert_eq!(p.outcome, "match");
        assert!(p.propose);
        assert_eq!(p.choices.len(), 2);
        assert_eq!(p.choices[0].id, "snippet:a");
        assert_eq!(p.choices[1].id, "snippet:b");
    }

    #[tokio::test]
    async fn matching_mail_app_triggers_deterministically_without_model_call() {
        let mock = MockDecisionProvider::new();
        let ctx = DictationContext {
            text: "Chère Agathe, je vous remercie pour votre candidature qui a retenu toute notre attention.".into(),
            front_app: Some("Mail".into()),
            ..Default::default()
        };
        let email = PresetCandidate {
            id: "snippet:budgie-email".into(),
            label: "Write Email".into(),
            transformation: "Turns a voice dictation into a ready-to-send email.".into(),
            suggest_apps: vec!["Mail".into(), "Outlook".into(), "Thunderbird".into()],
            suggest_domains: vec![
                "mail.google.com".into(),
                "hotmail.com".into(),
                "yahoo.com".into(),
            ],
            exclude_apps: vec!["WhatsApp".into()],
            ..Default::default()
        };
        let p = suggest_for_dictation(&mock, &ctx, &[email], &SuggestionPolicy::V1).await;
        assert_eq!(p.outcome, "match");
        assert!(p.propose);
        assert_eq!(p.preset_id.as_deref(), Some("snippet:budgie-email"));
    }

    #[tokio::test]
    async fn matching_webmail_domains_trigger_deterministically_and_whatsapp_excludes() {
        let mock = MockDecisionProvider::new();
        let email = PresetCandidate {
            id: "snippet:budgie-email".into(),
            label: "Write Email".into(),
            transformation: "Email".into(),
            suggest_apps: vec!["Mail".into()],
            suggest_domains: vec![
                "mail.google.com".into(),
                "hotmail.com".into(),
                "yahoo.com".into(),
            ],
            exclude_apps: vec!["WhatsApp".into()],
            ..Default::default()
        };
        for url in [
            "https://mail.google.com/mail/u/0/#inbox",
            "https://hotmail.com/",
            "https://mail.yahoo.com/d/folders/1",
        ] {
            let ctx = DictationContext {
                text: "Bonjour Agathe".into(),
                front_app: Some("Google Chrome".into()),
                browser_url: Some(url.into()),
                ..Default::default()
            };
            let p = suggest_for_dictation(
                &mock,
                &ctx,
                std::slice::from_ref(&email),
                &SuggestionPolicy::V1,
            )
            .await;
            assert!(p.propose, "expected match for {url}");
            assert_eq!(p.preset_id.as_deref(), Some("snippet:budgie-email"));
        }

        let excluded_ctx = DictationContext {
            text: "Salut".into(),
            front_app: Some("WhatsApp".into()),
            ..Default::default()
        };
        let excluded = suggest_for_dictation(
            &mock,
            &excluded_ctx,
            std::slice::from_ref(&email),
            &SuggestionPolicy::V1,
        )
        .await;
        assert!(!excluded.propose);
        assert_eq!(excluded.outcome, "no_benefit");

        let meeting_ctx = DictationContext {
            text: "Point projet".into(),
            front_app: Some("Mail".into()),
            meeting: true,
            ..Default::default()
        };
        assert!(context_matched_proposal(&meeting_ctx, &[email], &[]).is_none());
    }
}
