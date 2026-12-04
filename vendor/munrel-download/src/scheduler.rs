// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The single scheduler task.
//!
//! It owns exactly two decisions:
//!
//! 1. **When a `WaitingRetry` job comes back**: its `next_retry_at` is a
//!    timestamp, and the loop sleeps until the earliest one.
//! 2. **Which `Queued` job starts next**: highest priority first, FIFO
//!    inside a priority, while fewer than `max_concurrent` jobs hold a
//!    regular slot. A job promoted by [`crate::DownloadManager::force`] gets
//!    an extra slot instead of preempting anybody.
//!
//! Everything else (a new job, a pause, a config change, a worker finishing)
//! simply *wakes* the loop through a [`tokio::sync::Notify`]; the loop then
//! re-derives the whole picture from the store. There is no incremental
//! bookkeeping to get wrong.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;

use crate::manager::Inner;
use crate::state::JobHandle;
use crate::worker;
use crate::{DownloadEvent, DownloadId, DownloadStatus};

/// Longest nap when nothing is scheduled — the loop is event-driven, this is
/// only a safety net.
const IDLE_TICK: Duration = Duration::from_secs(60);

pub(crate) async fn run(inner: Arc<Inner>) {
    tracing::debug!("download scheduler started");
    loop {
        if inner.shutdown.is_cancelled() {
            break;
        }

        let Pass {
            to_start,
            events,
            next_wake,
        } = plan(&inner);

        if !events.is_empty() || !to_start.is_empty() {
            inner.persist_logged().await;
        }
        inner.emit_all(events);
        for (id, handle) in to_start {
            inner.emit(DownloadEvent::Started { id: id.clone() });
            let task_inner = inner.clone();
            inner
                .tracker
                .spawn(async move { worker::run(task_inner, id, handle).await });
        }

        tokio::select! {
            _ = inner.shutdown.cancelled() => break,
            _ = inner.notify.notified() => {}
            _ = tokio::time::sleep(next_wake) => {}
        }
    }
    tracing::debug!("download scheduler stopped");
}

struct Pass {
    to_start: Vec<(DownloadId, JobHandle)>,
    events: Vec<DownloadEvent>,
    next_wake: Duration,
}

/// One scheduling pass, entirely under the state lock and without a single
/// `.await`: it only decides, the caller acts.
fn plan(inner: &Inner) -> Pass {
    let mut events = Vec::new();
    let mut to_start = Vec::new();
    let mut next_wake = IDLE_TICK;

    let mut state = inner.lock();
    // Re-checked *under the lock*: the loop's own check above races with
    // `shutdown()`, which stops the handles it can see while holding this
    // same lock. Starting a job after that point would hand a fresh,
    // un-cancelled handle to a worker nobody can stop, and `shutdown()` would
    // then wait for a whole transfer.
    if inner.shutdown.is_cancelled() {
        return Pass {
            to_start: Vec::new(),
            events: Vec::new(),
            next_wake: IDLE_TICK,
        };
    }
    let now = Utc::now();

    // 1. Retries whose backoff elapsed go back to the queue.
    let due: Vec<DownloadId> = state
        .items
        .values()
        .filter(|i| i.status == DownloadStatus::WaitingRetry)
        .filter(|i| i.next_retry_at.map(|at| at <= now).unwrap_or(true))
        .map(|i| i.id.clone())
        .collect();
    for id in due {
        if state.transition(&id, DownloadStatus::Queued).is_ok() {
            events.push(DownloadEvent::Queued { id });
        }
    }

    // 2. Sleep no longer than the next pending backoff.
    for item in state.items.values() {
        if item.status != DownloadStatus::WaitingRetry {
            continue;
        }
        if let Some(at) = item.next_retry_at {
            let delay = (at - now).to_std().unwrap_or(Duration::ZERO);
            next_wake = next_wake.min(delay);
        }
    }

    // 3. Fill the free slots.
    let max_concurrent = state.config.max_concurrent;
    let mut regular_active = state.regular_active();
    let candidates: Vec<DownloadId> = state
        .ordered()
        .into_iter()
        .filter(|i| i.status == DownloadStatus::Queued)
        .map(|i| i.id)
        .collect();
    for id in candidates {
        // A job whose previous worker has not released its handle yet is not
        // startable: two workers must never share one `.part`.
        if state.handles.contains_key(&id) {
            continue;
        }
        let forced = state.forced.contains(&id);
        if !forced && regular_active >= max_concurrent {
            continue;
        }
        if state.transition(&id, DownloadStatus::Preparing).is_err() {
            continue;
        }
        if !forced {
            regular_active += 1;
        }
        let handle = JobHandle::new();
        state.handles.insert(id.clone(), handle.clone());
        to_start.push((id, handle));
    }

    Pass {
        to_start,
        events,
        next_wake,
    }
}
