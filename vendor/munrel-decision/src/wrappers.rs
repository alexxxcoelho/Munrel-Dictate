// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Composable wrappers around any [`DecisionProvider`]:
//! budget guard, consecutive-state dedupe, and metering (metrics + receipts).
//!
//! Typical stack for a task:
//! `MeteredProvider::new(DedupeProvider::new(BudgetedProvider::new(jev, budget)), metrics, receipts)`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::metrics::{DecisionEvent, MetricsSink, NoopMetrics};
use crate::provider::DecisionProvider;
use crate::receipt::{DecisionReceipt, NoopReceiptSink, ReceiptSink};
use crate::types::{
    questions_hash, DecisionAnswers, DecisionContext, DecisionError, DecisionQuestion,
    DecisionState,
};

// ── Budget ─────────────────────────────────────────────────────────────────

/// Hard limits on how often a task may ask the decision model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionBudget {
    /// Calls allowed over the life of the [`BudgetedProvider`] (one per task).
    pub max_calls_per_task: u32,
    /// Calls allowed in any sliding 60-second window.
    pub max_calls_per_minute: u32,
}

impl Default for DecisionBudget {
    fn default() -> Self {
        Self {
            max_calls_per_task: 50,
            max_calls_per_minute: 60,
        }
    }
}

/// Enforces a [`DecisionBudget`]. Build one per task: the per-task counter is
/// the wrapper's lifetime (or call [`reset_task`](Self::reset_task)).
/// Calls refused by the budget never reach the inner provider and never
/// count against the per-minute window.
pub struct BudgetedProvider<P> {
    inner: P,
    budget: DecisionBudget,
    state: Mutex<BudgetState>,
}

#[derive(Debug, Default)]
struct BudgetState {
    task_calls: u32,
    window: VecDeque<Instant>,
}

impl<P: DecisionProvider> BudgetedProvider<P> {
    pub fn new(inner: P, budget: DecisionBudget) -> Self {
        Self {
            inner,
            budget,
            state: Mutex::new(BudgetState::default()),
        }
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }

    pub fn budget(&self) -> DecisionBudget {
        self.budget
    }

    /// Calls made so far in this task.
    pub fn task_calls(&self) -> u32 {
        self.state.lock().unwrap().task_calls
    }

    /// Starts a new task: resets the per-task counter (the per-minute window
    /// keeps protecting the account).
    pub fn reset_task(&self) {
        self.state.lock().unwrap().task_calls = 0;
    }

    fn reserve(&self, now: Instant) -> Result<(), DecisionError> {
        let mut s = self.state.lock().unwrap();
        if s.task_calls >= self.budget.max_calls_per_task {
            return Err(DecisionError::BudgetExhausted(format!(
                "{} calls in this task, max {}",
                s.task_calls, self.budget.max_calls_per_task
            )));
        }
        let minute = Duration::from_secs(60);
        while s
            .window
            .front()
            .is_some_and(|t| now.duration_since(*t) >= minute)
        {
            s.window.pop_front();
        }
        if s.window.len() as u32 >= self.budget.max_calls_per_minute {
            return Err(DecisionError::BudgetExhausted(format!(
                "{} calls in the last minute, max {}",
                s.window.len(),
                self.budget.max_calls_per_minute
            )));
        }
        s.task_calls += 1;
        s.window.push_back(now);
        Ok(())
    }
}

#[async_trait]
impl<P: DecisionProvider> DecisionProvider for BudgetedProvider<P> {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        self.reserve(Instant::now())?;
        self.inner.decide_with(state, questions, ctx).await
    }
}

// ── Dedupe ─────────────────────────────────────────────────────────────────

/// Short-circuits a call whose state hash **and** question set are identical
/// to the previous successful call, returning the previous answers without
/// touching the inner provider. Only the last exchange is kept: a loop that
/// observes nothing new does not pay twice, a loop that alternates does.
pub struct DedupeProvider<P> {
    inner: P,
    last: Mutex<Option<(String, String, DecisionAnswers)>>,
    hits: std::sync::atomic::AtomicU64,
}

impl<P: DecisionProvider> DedupeProvider<P> {
    pub fn new(inner: P) -> Self {
        Self {
            inner,
            last: Mutex::new(None),
            hits: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }

    /// Number of calls served from the previous answer.
    pub fn hits(&self) -> u64 {
        self.hits.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn clear(&self) {
        *self.last.lock().unwrap() = None;
    }
}

#[async_trait]
impl<P: DecisionProvider> DecisionProvider for DedupeProvider<P> {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        let key = (state.hash(), questions_hash(&questions));
        if let Some((sh, qh, answers)) = self.last.lock().unwrap().as_ref() {
            if *sh == key.0 && *qh == key.1 {
                self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(answers.clone());
            }
        }
        let answers = self.inner.decide_with(state, questions, ctx).await?;
        *self.last.lock().unwrap() = Some((key.0, key.1, answers.clone()));
        Ok(answers)
    }
}

// ── Metering ───────────────────────────────────────────────────────────────

/// Measures latency, emits a [`DecisionEvent`] to the metrics sink and a
/// [`DecisionReceipt`] to the receipt sink for every call.
pub struct MeteredProvider<P> {
    inner: P,
    metrics: Arc<dyn MetricsSink>,
    receipts: Arc<dyn ReceiptSink>,
}

impl<P: DecisionProvider> MeteredProvider<P> {
    pub fn new(inner: P, metrics: Arc<dyn MetricsSink>, receipts: Arc<dyn ReceiptSink>) -> Self {
        Self {
            inner,
            metrics,
            receipts,
        }
    }

    /// Metrics only, receipts discarded.
    pub fn with_metrics(inner: P, metrics: Arc<dyn MetricsSink>) -> Self {
        Self::new(inner, metrics, Arc::new(NoopReceiptSink))
    }

    /// Receipts only, metrics discarded.
    pub fn with_receipts(inner: P, receipts: Arc<dyn ReceiptSink>) -> Self {
        Self::new(inner, Arc::new(NoopMetrics), receipts)
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }
}

#[async_trait]
impl<P: DecisionProvider> DecisionProvider for MeteredProvider<P> {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    async fn decide_with(
        &self,
        state: DecisionState,
        questions: Vec<DecisionQuestion>,
        ctx: DecisionContext,
    ) -> Result<DecisionAnswers, DecisionError> {
        let state_hash = state.hash();
        let started = Instant::now();
        let result = self.inner.decide_with(state, questions.clone(), ctx).await;
        let latency_ms = started.elapsed().as_millis() as u64;
        self.metrics.on_decision(&DecisionEvent::from_result(
            self.inner.provider_id(),
            latency_ms,
            questions.len(),
            &result,
        ));
        if let Ok(answers) = &result {
            self.receipts.store(DecisionReceipt::from_hash(
                state_hash,
                &questions,
                answers,
                latency_ms,
                self.inner.provider_id(),
            ));
        }
        result
    }
}
