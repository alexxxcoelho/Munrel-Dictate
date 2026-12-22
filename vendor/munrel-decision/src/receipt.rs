// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Receipts: what gets persisted about a decision (A00 invariant 5 puts them
//! in `HistoryArtifact` / `history.db`; A28 forbids sensitive raw content).
//!
//! A receipt carries the **hash** of the state, never the state; question
//! ids, not prompts; option ids, not labels. As long as ids are opaque a
//! receipt contains no user content.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::types::{DecisionAnswer, DecisionAnswers, DecisionQuestion, DecisionState};

/// The persisted trace of one answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiptAnswer {
    /// Selected option id (Choice) — `None` when abstained or for a Score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// Score value (Score only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    pub confidence: f64,
    pub abstained: bool,
}

impl From<&DecisionAnswer> for ReceiptAnswer {
    fn from(a: &DecisionAnswer) -> Self {
        match a {
            DecisionAnswer::Choice {
                selected,
                confidence,
                abstained,
                ..
            } => Self {
                selected: selected.clone(),
                value: None,
                confidence: *confidence,
                abstained: *abstained,
            },
            DecisionAnswer::Score {
                value, confidence, ..
            } => Self {
                selected: None,
                value: Some(*value),
                confidence: *confidence,
                abstained: false,
            },
        }
    }
}

/// The persisted trace of one decision call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionReceipt {
    /// `DecisionState::hash()` — the state itself is never stored.
    pub state_hash: String,
    pub question_ids: Vec<String>,
    /// Keyed by question id.
    pub answers: BTreeMap<String, ReceiptAnswer>,
    /// Lowest confidence across answers (0 when there is none).
    pub confidence: f64,
    pub latency_ms: u64,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub timestamp: DateTime<Utc>,
    /// Expected answers for benchmarks (Replay Lab): question id → option id
    /// or score rendered as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<BTreeMap<String, String>>,
}

impl DecisionReceipt {
    pub fn new(
        state: &DecisionState,
        questions: &[DecisionQuestion],
        answers: &DecisionAnswers,
        latency_ms: u64,
        provider_id: &str,
    ) -> Self {
        Self::from_hash(state.hash(), questions, answers, latency_ms, provider_id)
    }

    /// Same as [`new`](Self::new) when the hash is already known.
    pub fn from_hash(
        state_hash: String,
        questions: &[DecisionQuestion],
        answers: &DecisionAnswers,
        latency_ms: u64,
        provider_id: &str,
    ) -> Self {
        let receipt_answers: BTreeMap<String, ReceiptAnswer> = answers
            .answers
            .iter()
            .map(|(id, a)| (id.clone(), ReceiptAnswer::from(a)))
            .collect();
        let confidence = receipt_answers
            .values()
            .map(|a| a.confidence)
            .fold(f64::INFINITY, f64::min);
        Self {
            state_hash,
            question_ids: questions.iter().map(|q| q.id().to_string()).collect(),
            answers: receipt_answers,
            confidence: if confidence.is_finite() {
                confidence
            } else {
                0.0
            },
            latency_ms,
            provider_id: provider_id.to_string(),
            model: answers.model.clone(),
            timestamp: Utc::now(),
            expected: None,
        }
    }

    pub fn with_expected(mut self, expected: BTreeMap<String, String>) -> Self {
        self.expected = Some(expected);
        self
    }

    /// Benchmark helper: `Some(true)` when every expected answer matches
    /// (`selected` for a Choice, rounded value for a Score), `None` when no
    /// expectation was recorded.
    pub fn matches_expected(&self) -> Option<bool> {
        let expected = self.expected.as_ref()?;
        Some(expected.iter().all(|(id, want)| {
            self.answers.get(id).is_some_and(|a| {
                a.selected.as_deref() == Some(want.as_str())
                    || a.value
                        .is_some_and(|v| format!("{}", v.round() as i64) == *want)
            })
        }))
    }
}

/// Where receipts go. The crate does not persist anything itself; The host
/// app plugs its own store in here.
pub trait ReceiptSink: Send + Sync {
    fn store(&self, receipt: DecisionReceipt);
}

/// Discards receipts.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopReceiptSink;

impl ReceiptSink for NoopReceiptSink {
    fn store(&self, _receipt: DecisionReceipt) {}
}

/// Keeps receipts in memory (tests, Replay Lab).
#[derive(Debug, Default)]
pub struct MemoryReceiptSink {
    receipts: std::sync::Mutex<Vec<DecisionReceipt>>,
}

impl MemoryReceiptSink {
    pub fn receipts(&self) -> Vec<DecisionReceipt> {
        self.receipts.lock().unwrap().clone()
    }
}

impl ReceiptSink for MemoryReceiptSink {
    fn store(&self, receipt: DecisionReceipt) {
        self.receipts.lock().unwrap().push(receipt);
    }
}
