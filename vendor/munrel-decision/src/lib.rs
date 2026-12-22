// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! # munrel-decision
//!
//! Typed decisions. The decision model decides, it never generates:
//! a caller reduces its situation to a [`DecisionState`], asks typed
//! [`DecisionQuestion`]s (Choice / Score) and gets back probabilities,
//! confidence and an explicit abstention flag.
//!
//! - [`DecisionProvider`] — the one trait consumers program against
//!   (the agent loop, the workflow decision node, wake-word routing).
//! - [`HttpDecisionProvider`] — a decision model over HTTP, API key injected via
//!   [`HttpDecisionConfig`], timeout + cancellation, no retries.
//! - [`ManagedDecisionProvider`] — same wire contract through the managed
//!   provider's Decisions API (`POST <origin>/api/alpha/decisions`,
//!   OpenRouter) with the caller's bearer from a [`TokenSource`]; the managed
//!   allocation is metered server-side. (A former gateway lane is deleted.)
//! - [`MockDecisionProvider`] — deterministic, scripted.
//! - [`BudgetedProvider`], [`DedupeProvider`], [`MeteredProvider`] —
//!   wrappers for budget, identical-state short-circuit, metrics + receipts.
//! - [`DecisionReceipt`] — what may be persisted (hash, ids, confidences);
//!   [`DecisionMetrics`] / [`MetricsSink`] — counters.
//!
//! No Tauri, no keystore, no environment access: everything sensitive is
//! handed in by the caller and nothing raw leaves through receipts.

pub mod build;
pub mod dictation;
mod gateway;
mod metrics;
mod mock;
mod provider;
mod receipt;
mod types;
mod wire;
mod wrappers;

pub use build::{build_decision_provider, decide_or_none, DecisionRouteSpec};
pub use gateway::{ManagedDecisionConfig, ManagedDecisionProvider, StaticToken, TokenSource};
pub use metrics::{
    DecisionEvent, DecisionMetrics, MetricsSink, MetricsSnapshot, NoopMetrics, LATENCY_BUCKETS_MS,
};
pub use mock::{MockCall, MockDecisionProvider};
pub use provider::{validate_request, DecisionProvider};
pub use receipt::{
    DecisionReceipt, MemoryReceiptSink, NoopReceiptSink, ReceiptAnswer, ReceiptSink,
};
pub use tokio_util::sync::CancellationToken;
pub use types::{
    questions_hash, Candidate, ChoiceOption, DecisionAnswer, DecisionAnswers, DecisionContext,
    DecisionError, DecisionQuestion, DecisionState, Entity, TokenUsage, ABSTAIN_OPTION_ID,
    MAX_CANDIDATES, MAX_ENTITIES, MAX_FIELD_CHARS, MAX_STATE_BYTES,
};
pub use wire::{
    HttpDecisionConfig, HttpDecisionProvider, WireAnswer, WireQuestion, WireRequest, WireResponse,
    WireUsage, ABSTAIN_DESCRIPTION, DEFAULT_BASE_URL, DEFAULT_MODEL, DEFAULT_TIMEOUT,
};
pub use wrappers::{BudgetedProvider, DecisionBudget, DedupeProvider, MeteredProvider};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn state() -> DecisionState {
        DecisionState::new("route a voice command to a recipe")
            .field("utterance", "SECRET_UTTERANCE send the report")
            .candidate(Candidate {
                id: "r1".into(),
                label: "SECRET_LABEL_ONE".into(),
                summary: Some("sends".into()),
            })
            .candidate(Candidate {
                id: "r2".into(),
                label: "SECRET_LABEL_TWO".into(),
                summary: None,
            })
            .entity("app", "SECRET_APP")
    }

    fn questions() -> Vec<DecisionQuestion> {
        vec![
            DecisionQuestion::choice(
                "recipe",
                "Which recipe does the user want to run?",
                vec![
                    ChoiceOption::new("r1", "Send the weekly report"),
                    ChoiceOption::new("r2", "Open the report"),
                ],
                true,
            ),
            DecisionQuestion::score("urgency", "How urgent is the request?", 0, 2),
        ]
    }

    #[tokio::test]
    async fn budget_exhaustion_refuses_before_reaching_provider() {
        let mock = Arc::new(MockDecisionProvider::new());
        let budgeted = BudgetedProvider::new(
            mock.clone(),
            DecisionBudget {
                max_calls_per_task: 2,
                max_calls_per_minute: 100,
            },
        );
        assert!(budgeted.decide(state(), questions()).await.is_ok());
        assert!(budgeted.decide(state(), questions()).await.is_ok());
        let err = budgeted.decide(state(), questions()).await.unwrap_err();
        assert!(matches!(err, DecisionError::BudgetExhausted(_)), "{err:?}");
        assert_eq!(mock.call_count(), 2);
        budgeted.reset_task();
        assert!(budgeted.decide(state(), questions()).await.is_ok());
    }

    #[tokio::test]
    async fn per_minute_budget_is_enforced() {
        let mock = Arc::new(MockDecisionProvider::new());
        let budgeted = BudgetedProvider::new(
            mock.clone(),
            DecisionBudget {
                max_calls_per_task: 100,
                max_calls_per_minute: 1,
            },
        );
        assert!(budgeted.decide(state(), questions()).await.is_ok());
        let err = budgeted.decide(state(), questions()).await.unwrap_err();
        assert!(matches!(err, DecisionError::BudgetExhausted(m) if m.contains("last minute")));
        assert_eq!(mock.call_count(), 1);
    }

    #[tokio::test]
    async fn dedupe_short_circuits_identical_consecutive_state() {
        let mock = Arc::new(MockDecisionProvider::new().push_choice("recipe", "r2", 0.9));
        let deduped = DedupeProvider::new(mock.clone());
        let first = deduped.decide(state(), questions()).await.unwrap();
        let second = deduped.decide(state(), questions()).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(mock.call_count(), 1);
        assert_eq!(deduped.hits(), 1);

        // A different state goes through.
        let other = state().field("utterance", "something else");
        deduped.decide(other, questions()).await.unwrap();
        assert_eq!(mock.call_count(), 2);

        // Same state, different questions: also goes through.
        deduped
            .decide(state(), vec![questions().remove(0)])
            .await
            .unwrap();
        assert_eq!(mock.call_count(), 3);
    }

    #[tokio::test]
    async fn receipt_carries_hash_and_ids_but_no_raw_content() {
        let receipts = Arc::new(MemoryReceiptSink::default());
        let metrics = Arc::new(DecisionMetrics::new());
        let provider = MeteredProvider::new(
            MockDecisionProvider::new().push_abstain("recipe"),
            metrics.clone(),
            receipts.clone(),
        );
        let s = state();
        provider.decide(s.clone(), questions()).await.unwrap();

        let stored = receipts.receipts();
        assert_eq!(stored.len(), 1);
        let receipt = &stored[0];
        assert_eq!(receipt.state_hash, s.hash());
        assert_eq!(receipt.question_ids, vec!["recipe", "urgency"]);
        assert_eq!(receipt.provider_id, "mock");
        assert!(receipt.answers["recipe"].abstained);

        let json = serde_json::to_string(receipt).unwrap();
        for secret in [
            "SECRET_UTTERANCE",
            "SECRET_LABEL_ONE",
            "SECRET_LABEL_TWO",
            "SECRET_APP",
            "Which recipe",
        ] {
            assert!(!json.contains(secret), "receipt leaks `{secret}`: {json}");
        }

        let snap = metrics.snapshot();
        assert_eq!(snap.calls, 1);
        assert_eq!(snap.ok, 1);
        assert_eq!(snap.abstentions, 1);
        assert_eq!(snap.latency_buckets.iter().sum::<u64>(), 1);
    }

    #[tokio::test]
    async fn cancellation_returns_cancelled() {
        let metrics = Arc::new(DecisionMetrics::new());
        let provider = MeteredProvider::with_metrics(
            MockDecisionProvider::new().with_delay(Duration::from_secs(30)),
            metrics.clone(),
        );
        let token = CancellationToken::new();
        let ctx = DecisionContext::with_cancel(token.clone());
        let call = provider.decide_with(state(), questions(), ctx);
        let canceller = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token.cancel();
        };
        let (result, _) = tokio::join!(call, canceller);
        assert_eq!(result.unwrap_err(), DecisionError::Cancelled);
        assert_eq!(metrics.snapshot().cancelled, 1);

        // Already-cancelled token: immediate.
        let token = CancellationToken::new();
        token.cancel();
        let result = provider
            .decide_with(state(), questions(), DecisionContext::with_cancel(token))
            .await;
        assert_eq!(result.unwrap_err(), DecisionError::Cancelled);
    }

    #[tokio::test]
    async fn timeout_override_is_honoured() {
        let provider = MockDecisionProvider::new().with_delay(Duration::from_secs(30));
        let ctx = DecisionContext::default().timeout(Duration::from_millis(10));
        let err = provider
            .decide_with(state(), questions(), ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, DecisionError::Timeout(_)));
    }

    #[tokio::test]
    async fn state_limits_reject_non_reduced_state() {
        let big = DecisionState::new("x").field("transcript", "a".repeat(MAX_FIELD_CHARS + 1));
        let err = MockDecisionProvider::new()
            .decide(big, questions())
            .await
            .unwrap_err();
        assert!(matches!(err, DecisionError::StateTooLarge(_)));

        let mut many = DecisionState::new("x");
        for i in 0..=MAX_CANDIDATES {
            many.candidates.push(Candidate {
                id: format!("c{i}"),
                label: "l".into(),
                summary: None,
            });
        }
        assert!(matches!(
            many.check_limits(),
            Err(DecisionError::StateTooLarge(_))
        ));
    }

    #[test]
    fn question_validation() {
        assert!(DecisionQuestion::score("s", "p", 0, 0).validate().is_err());
        assert!(DecisionQuestion::score("s", "p", 1, 5).validate().is_ok());
        assert!(DecisionQuestion::score("s", "p", 0, 10).validate().is_err());
        assert!(DecisionQuestion::choice("c", "p", vec![], false)
            .validate()
            .is_err());
        assert!(DecisionQuestion::choice(
            "c",
            "p",
            vec![ChoiceOption::new(ABSTAIN_OPTION_ID, "x")],
            false
        )
        .validate()
        .is_err());
    }

    #[test]
    fn wire_request_matches_snapshot() {
        let provider = HttpDecisionProvider::new(HttpDecisionConfig::new("test-key")).unwrap();
        let request = provider.build_request(&state(), &questions()).unwrap();
        let actual = serde_json::to_value(&request).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/wire_request.json")).unwrap();
        assert_eq!(
            actual,
            expected,
            "request drifted from snapshot:\n{}",
            serde_json::to_string_pretty(&actual).unwrap()
        );
        assert_eq!(provider.config().model, DEFAULT_MODEL);
        assert!(!format!("{:?}", provider.config()).contains("test-key"));
    }

    #[test]
    fn jev_response_is_parsed_into_typed_answers() {
        let raw = r#"{
          "model": "jev-latest",
          "answers": {
            "recipe": { "type": "choice", "choice": "r1", "confidence": 0.82,
                        "probabilities": { "r1": 0.85, "r2": 0.1, "__abstain__": 0.05 } },
            "urgency": { "type": "score", "score": 1.3, "confidence": 0.54,
                         "legend": { "0": "a", "1": "b", "2": "c" },
                         "probabilities": { "0": 0.0, "1": 0.7, "2": 0.3 } }
          },
          "usage": { "input_tokens": 407, "output_tokens": 32 }
        }"#;
        let response: WireResponse = serde_json::from_str(raw).unwrap();
        let answers = HttpDecisionProvider::parse_response(&questions(), response).unwrap();
        assert_eq!(answers.get("recipe").unwrap().selected(), Some("r1"));
        assert!(!answers.get("recipe").unwrap().abstained());
        match answers.get("urgency").unwrap() {
            DecisionAnswer::Score {
                value,
                probabilities,
                confidence,
            } => {
                assert!((value - 1.3).abs() < 1e-9);
                assert_eq!(probabilities.get(&1), Some(&0.7));
                assert!((confidence - 0.54).abs() < 1e-9);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            answers.usage,
            Some(TokenUsage {
                input_tokens: 407,
                output_tokens: 32
            })
        );
        assert_eq!(answers.model.as_deref(), Some("jev-latest"));

        // Abstain option selected → abstained, no selection.
        let raw = r#"{"answers":{"recipe":{"type":"choice","choice":"__abstain__","confidence":0.9,"probabilities":{}},
                                  "urgency":{"type":"score","score":0.0,"confidence":1.0,"probabilities":{"0":1.0}}}}"#;
        let answers =
            HttpDecisionProvider::parse_response(&questions(), serde_json::from_str(raw).unwrap())
                .unwrap();
        assert!(answers.get("recipe").unwrap().abstained());
        assert_eq!(answers.abstentions(), 1);
    }

    #[test]
    fn receipt_expected_matching() {
        let mut expected = BTreeMap::new();
        expected.insert("recipe".to_string(), "r1".to_string());
        expected.insert("urgency".to_string(), "0".to_string());
        let answers = MockDecisionProvider::default_answers(&questions());
        let receipt = DecisionReceipt::new(&state(), &questions(), &answers, 5, "mock")
            .with_expected(expected);
        assert_eq!(receipt.matches_expected(), Some(true));
        assert_eq!(receipt.confidence, 1.0);
    }
}
