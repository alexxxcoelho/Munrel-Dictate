// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Deterministic provider for tests and the Replay Lab.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use crate::provider::{validate_request, DecisionProvider};
use crate::types::{
    DecisionAnswer, DecisionAnswers, DecisionContext, DecisionError, DecisionQuestion,
    DecisionState,
};

/// What the mock saw on one call: hashes and ids only, never the state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockCall {
    pub state_hash: String,
    pub question_ids: Vec<String>,
}

/// Scripted, deterministic [`DecisionProvider`].
///
/// Scripted results are consumed in order; once the script is exhausted the
/// mock answers deterministically: first option (probability 1.0,
/// confidence 1.0) for a Choice, `min` for a Score. An optional delay makes
/// cancellation and timeout paths testable.
#[derive(Default)]
pub struct MockDecisionProvider {
    script: Mutex<VecDeque<Result<DecisionAnswers, DecisionError>>>,
    calls: Mutex<Vec<MockCall>>,
    call_count: AtomicUsize,
    delay: Option<Duration>,
}

impl MockDecisionProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a result to return on the next call.
    pub fn push(self, result: Result<DecisionAnswers, DecisionError>) -> Self {
        self.script.lock().unwrap().push_back(result);
        self
    }

    /// Queues a simple Choice selection: `{question_id: selected}`.
    pub fn push_choice(self, question_id: &str, selected: &str, confidence: f64) -> Self {
        let mut answers = BTreeMap::new();
        let mut probabilities = BTreeMap::new();
        probabilities.insert(selected.to_string(), 1.0);
        answers.insert(
            question_id.to_string(),
            DecisionAnswer::Choice {
                selected: Some(selected.to_string()),
                probabilities,
                confidence,
                abstained: false,
            },
        );
        self.push(Ok(DecisionAnswers {
            answers,
            model: Some("mock".into()),
            usage: None,
        }))
    }

    /// Queues an abstention for `question_id`.
    pub fn push_abstain(self, question_id: &str) -> Self {
        let mut answers = BTreeMap::new();
        answers.insert(
            question_id.to_string(),
            DecisionAnswer::Choice {
                selected: None,
                probabilities: BTreeMap::new(),
                confidence: 0.0,
                abstained: true,
            },
        );
        self.push(Ok(DecisionAnswers {
            answers,
            model: Some("mock".into()),
            usage: None,
        }))
    }

    /// Sleeps this long on every call (cancellable).
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    pub fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    pub fn calls(&self) -> Vec<MockCall> {
        self.calls.lock().unwrap().clone()
    }

    /// The deterministic fallback answer for `questions`.
    pub fn default_answers(questions: &[DecisionQuestion]) -> DecisionAnswers {
        let mut answers = BTreeMap::new();
        for q in questions {
            let a = match q {
                DecisionQuestion::Choice { options, .. } => {
                    let first = options.first().map(|o| o.id.clone());
                    let mut probabilities = BTreeMap::new();
                    if let Some(id) = &first {
                        probabilities.insert(id.clone(), 1.0);
                    }
                    DecisionAnswer::Choice {
                        selected: first,
                        probabilities,
                        confidence: 1.0,
                        abstained: false,
                    }
                }
                DecisionQuestion::Score { min, .. } => {
                    let mut probabilities = BTreeMap::new();
                    probabilities.insert(*min, 1.0);
                    DecisionAnswer::Score {
                        value: f64::from(*min),
                        probabilities,
                        confidence: 1.0,
                    }
                }
            };
            answers.insert(q.id().to_string(), a);
        }
        DecisionAnswers {
            answers,
            model: Some("mock".into()),
            usage: None,
        }
    }
}

#[async_trait]
impl DecisionProvider for MockDecisionProvider {
    fn provider_id(&self) -> &str {
        "mock"
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        validate_request(&state, &questions)?;
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().unwrap().push(MockCall {
            state_hash: state.hash(),
            question_ids: questions.iter().map(|q| q.id().to_string()).collect(),
        });
        if ctx.cancel.is_cancelled() {
            return Err(DecisionError::Cancelled);
        }
        if let Some(delay) = self.delay {
            let wait = ctx.timeout.map_or(delay, |t| t.min(delay));
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(DecisionError::Cancelled),
                _ = tokio::time::sleep(wait) => {
                    if ctx.timeout.is_some_and(|t| t < delay) {
                        return Err(DecisionError::Timeout(wait));
                    }
                }
            }
        }
        let scripted = self.script.lock().unwrap().pop_front();
        match scripted {
            Some(result) => result,
            None => Ok(Self::default_answers(&questions)),
        }
    }
}
