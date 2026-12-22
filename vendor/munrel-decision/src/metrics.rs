// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Metrics: an event per call, a sink trait with a no-op default, and an
//! in-process counter set (A27 metering plugs its own sink in).

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::types::{DecisionAnswers, DecisionError, TokenUsage};

/// Latency histogram upper bounds, in milliseconds. The last bucket is open.
pub const LATENCY_BUCKETS_MS: [u64; 7] = [50, 100, 250, 500, 1_000, 2_500, 5_000];

/// One call, as seen by the metrics layer. No content, no ids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionEvent {
    pub provider_id: String,
    pub latency_ms: u64,
    pub questions: usize,
    /// `None` on success, otherwise `DecisionError::kind()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    pub abstentions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

impl DecisionEvent {
    pub fn from_result(
        provider_id: &str,
        latency_ms: u64,
        questions: usize,
        result: &Result<DecisionAnswers, DecisionError>,
    ) -> Self {
        match result {
            Ok(answers) => Self {
                provider_id: provider_id.to_string(),
                latency_ms,
                questions,
                error_kind: None,
                abstentions: answers.abstentions(),
                usage: answers.usage,
            },
            Err(e) => Self {
                provider_id: provider_id.to_string(),
                latency_ms,
                questions,
                error_kind: Some(e.kind().to_string()),
                abstentions: 0,
                usage: None,
            },
        }
    }
}

/// Receives one event per call.
pub trait MetricsSink: Send + Sync {
    fn on_decision(&self, event: &DecisionEvent);
}

/// Discards events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetrics;

impl MetricsSink for NoopMetrics {
    fn on_decision(&self, _event: &DecisionEvent) {}
}

/// Snapshot of [`DecisionMetrics`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub calls: u64,
    pub ok: u64,
    pub errors: u64,
    pub cancelled: u64,
    pub timeouts: u64,
    pub abstentions: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// One count per bucket of [`LATENCY_BUCKETS_MS`], plus the open bucket.
    pub latency_buckets: [u64; LATENCY_BUCKETS_MS.len() + 1],
}

/// Lock-free in-process counters implementing [`MetricsSink`].
#[derive(Debug, Default)]
pub struct DecisionMetrics {
    calls: AtomicU64,
    ok: AtomicU64,
    errors: AtomicU64,
    cancelled: AtomicU64,
    timeouts: AtomicU64,
    abstentions: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    latency_buckets: [AtomicU64; LATENCY_BUCKETS_MS.len() + 1],
}

impl DecisionMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut latency_buckets = [0u64; LATENCY_BUCKETS_MS.len() + 1];
        for (i, b) in self.latency_buckets.iter().enumerate() {
            latency_buckets[i] = b.load(Ordering::Relaxed);
        }
        MetricsSnapshot {
            calls: self.calls.load(Ordering::Relaxed),
            ok: self.ok.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
            timeouts: self.timeouts.load(Ordering::Relaxed),
            abstentions: self.abstentions.load(Ordering::Relaxed),
            input_tokens: self.input_tokens.load(Ordering::Relaxed),
            output_tokens: self.output_tokens.load(Ordering::Relaxed),
            latency_buckets,
        }
    }

    pub fn bucket_index(latency_ms: u64) -> usize {
        LATENCY_BUCKETS_MS
            .iter()
            .position(|&b| latency_ms <= b)
            .unwrap_or(LATENCY_BUCKETS_MS.len())
    }
}

impl MetricsSink for DecisionMetrics {
    fn on_decision(&self, event: &DecisionEvent) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.latency_buckets[Self::bucket_index(event.latency_ms)].fetch_add(1, Ordering::Relaxed);
        match event.error_kind.as_deref() {
            None => {
                self.ok.fetch_add(1, Ordering::Relaxed);
                self.abstentions
                    .fetch_add(event.abstentions as u64, Ordering::Relaxed);
                if let Some(u) = event.usage {
                    self.input_tokens
                        .fetch_add(u.input_tokens, Ordering::Relaxed);
                    self.output_tokens
                        .fetch_add(u.output_tokens, Ordering::Relaxed);
                }
            }
            Some("cancelled") => {
                self.cancelled.fetch_add(1, Ordering::Relaxed);
            }
            Some("timeout") => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                self.timeouts.fetch_add(1, Ordering::Relaxed);
            }
            Some(_) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
