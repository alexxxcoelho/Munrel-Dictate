// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! In-memory job store and per-job runtime handles.
//!
//! Two kinds of state live side by side and are deliberately kept apart:
//!
//! * [`DownloadItem`] — the *serializable* truth about a job. It is what
//!   `state.json` holds, what [`crate::DownloadManager::list`] returns and
//!   what events carry.
//! * [`JobHandle`] — the *runtime* truth: a cancellation token and a stop
//!   reason, valid only while a worker task owns the job. Handles are dropped
//!   the moment the worker finishes and are never persisted.
//!
//! Every status change goes through [`State::transition`], which enforces
//! [`DownloadStatus::can_transition_to`]. An illegal transition is an
//! `Internal` error — the store never changes state silently.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use crate::config::DownloadManagerConfig;
use crate::error::DownloadError;
use crate::types::{DownloadId, DownloadItem, DownloadProgress, DownloadRequest, DownloadStatus};

/// Why a running worker has been asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The caller paused the job: keep the `.part`.
    Pause,
    /// The caller cancelled the job: delete the `.part`.
    Cancel,
    /// The manager is shutting down: keep everything, change no status.
    Shutdown,
}

impl StopReason {
    const RUNNING: u8 = 0;

    fn code(self) -> u8 {
        match self {
            Self::Pause => 1,
            Self::Cancel => 2,
            Self::Shutdown => 3,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Pause),
            2 => Some(Self::Cancel),
            3 => Some(Self::Shutdown),
            _ => None,
        }
    }
}

/// Runtime control of one running job. Cloneable: the scheduler keeps one
/// copy in the store, the worker task keeps another.
#[derive(Debug, Clone)]
pub(crate) struct JobHandle {
    token: CancellationToken,
    reason: Arc<AtomicU8>,
}

impl JobHandle {
    pub(crate) fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            reason: Arc::new(AtomicU8::new(StopReason::RUNNING)),
        }
    }

    /// Awaited by the worker to interrupt an in-flight chunk read.
    pub(crate) fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Ask the worker to stop. The first reason wins (a cancel during a
    /// shutdown stays a cancel only if it arrived first).
    pub(crate) fn stop(&self, reason: StopReason) {
        let _ = self.reason.compare_exchange(
            StopReason::RUNNING,
            reason.code(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        self.token.cancel();
    }

    /// `None` while the worker may keep running.
    pub(crate) fn reason(&self) -> Option<StopReason> {
        StopReason::from_code(self.reason.load(Ordering::SeqCst))
    }
}

impl Default for JobHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// The whole mutable state of a manager, guarded by a plain `std::sync::Mutex`.
/// Nothing here ever awaits: callers lock, mutate, collect the events to emit,
/// unlock, *then* await (persistence, event fan-out).
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) config: DownloadManagerConfig,
    pub(crate) items: HashMap<DownloadId, DownloadItem>,
    pub(crate) handles: HashMap<DownloadId, JobHandle>,
    /// Jobs that [`crate::DownloadManager::force`] granted an extra scheduler
    /// slot. Cleared when the job stops holding one.
    pub(crate) forced: HashSet<DownloadId>,
}

impl State {
    pub(crate) fn new(config: DownloadManagerConfig, items: Vec<DownloadItem>) -> Self {
        Self {
            config,
            items: items.into_iter().map(|i| (i.id.clone(), i)).collect(),
            handles: HashMap::new(),
            forced: HashSet::new(),
        }
    }

    pub(crate) fn item(&self, id: &DownloadId) -> Result<&DownloadItem, DownloadError> {
        self.items
            .get(id)
            .ok_or_else(|| DownloadError::not_found(id))
    }

    pub(crate) fn item_mut(&mut self, id: &DownloadId) -> Result<&mut DownloadItem, DownloadError> {
        self.items
            .get_mut(id)
            .ok_or_else(|| DownloadError::not_found(id))
    }

    pub(crate) fn status(&self, id: &DownloadId) -> Option<DownloadStatus> {
        self.items.get(id).map(|i| i.status)
    }

    /// The single mutation point for [`DownloadItem::status`]. Returns the
    /// previous status.
    pub(crate) fn transition(
        &mut self,
        id: &DownloadId,
        next: DownloadStatus,
    ) -> Result<DownloadStatus, DownloadError> {
        let item = self
            .items
            .get_mut(id)
            .ok_or_else(|| DownloadError::not_found(id))?;
        let prev = item.status;
        if !prev.can_transition_to(next) {
            return Err(DownloadError::illegal_transition(id, prev, next));
        }
        item.status = next;
        let now = Utc::now();
        match next {
            DownloadStatus::Preparing if item.started_at.is_none() => {
                item.started_at = Some(now);
            }
            DownloadStatus::Queued => {
                item.finished_at = None;
                item.next_retry_at = None;
                item.progress.speed_bps = None;
                item.progress.eta_seconds = None;
            }
            DownloadStatus::Paused => {
                item.progress.speed_bps = None;
                item.progress.eta_seconds = None;
            }
            DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled => {
                item.finished_at = Some(now);
                item.next_retry_at = None;
                item.progress.speed_bps = None;
                item.progress.eta_seconds = None;
            }
            _ => {}
        }
        tracing::info!(download_id = %id, from = %prev, to = %next, "download status changed");
        Ok(prev)
    }

    /// How many jobs currently hold a *regular* scheduler slot (jobs started
    /// through `force` hold an extra slot and do not count).
    pub(crate) fn regular_active(&self) -> usize {
        self.items
            .values()
            .filter(|i| i.status.is_active() && !self.forced.contains(&i.id))
            .count()
    }

    /// Drop the oldest terminal jobs beyond `limit`, returning their ids.
    /// Pending jobs are never evicted, whatever the limit.
    pub(crate) fn evict_history(&mut self, limit: usize) -> Vec<DownloadId> {
        let mut finished: Vec<(DownloadId, chrono::DateTime<Utc>)> = self
            .items
            .values()
            .filter(|i| i.status.is_terminal())
            .map(|i| (i.id.clone(), i.finished_at.unwrap_or(i.queued_at)))
            .collect();
        if finished.len() <= limit {
            return Vec::new();
        }
        finished.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let doomed: Vec<DownloadId> = finished.into_iter().skip(limit).map(|(id, _)| id).collect();
        for id in &doomed {
            self.items.remove(id);
            self.forced.remove(id);
            tracing::debug!(download_id = %id, "evicting a download from the history");
        }
        doomed
    }

    /// Jobs in scheduling order, then history newest first.
    pub(crate) fn ordered(&self) -> Vec<DownloadItem> {
        let (mut pending, mut history): (Vec<DownloadItem>, Vec<DownloadItem>) = self
            .items
            .values()
            .cloned()
            .partition(|i| !i.status.is_terminal());
        pending.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.queued_at.cmp(&b.queued_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        history.sort_by(|a, b| {
            let a_at = a.finished_at.unwrap_or(a.queued_at);
            let b_at = b.finished_at.unwrap_or(b.queued_at);
            b_at.cmp(&a_at).then_with(|| b.id.cmp(&a.id))
        });
        pending.append(&mut history);
        pending
    }
}

/// Build the persistable item for a fresh request.
pub(crate) fn item_from_request(
    id: DownloadId,
    request: DownloadRequest,
    file_name: String,
) -> DownloadItem {
    DownloadItem {
        id,
        source: request.source,
        destination: request.destination,
        display_name: request.display_name,
        file_name,
        expected_size: request.expected_size,
        checksum: request.checksum,
        priority: request.priority,
        metadata: request.metadata,
        existing_file: request.existing_file,
        status: DownloadStatus::Queued,
        progress: DownloadProgress::default(),
        resume_supported: None,
        retry_count: 0,
        next_retry_at: None,
        last_error: None,
        error_history: Vec::new(),
        queued_at: Utc::now(),
        started_at: None,
        finished_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn item(status: DownloadStatus) -> DownloadItem {
        let mut it = item_from_request(
            DownloadId::from("job"),
            DownloadRequest::new("http://x/y", PathBuf::from("/tmp/y")),
            "y".into(),
        );
        it.status = status;
        it
    }

    #[test]
    fn illegal_transitions_are_internal_errors_and_change_nothing() {
        let mut state = State::new(
            DownloadManagerConfig::default(),
            vec![item(DownloadStatus::Queued)],
        );
        let id = DownloadId::from("job");
        let err = state
            .transition(&id, DownloadStatus::Completed)
            .expect_err("queued cannot complete directly");
        assert_eq!(err.kind, crate::DownloadErrorKind::Internal);
        assert_eq!(state.status(&id), Some(DownloadStatus::Queued));
    }

    #[test]
    fn transition_to_terminal_stamps_finished_at() {
        let mut state = State::new(
            DownloadManagerConfig::default(),
            vec![item(DownloadStatus::Downloading)],
        );
        let id = DownloadId::from("job");
        state
            .transition(&id, DownloadStatus::Failed)
            .expect("legal");
        assert!(state.item(&id).expect("item").finished_at.is_some());
    }

    #[test]
    fn history_eviction_keeps_the_newest_terminal_jobs_and_spares_pending_ones() {
        let mut pending = item(DownloadStatus::Queued);
        pending.id = DownloadId::from("pending");
        let mut old = item(DownloadStatus::Completed);
        old.id = DownloadId::from("old");
        old.finished_at = Some(Utc::now() - chrono::Duration::seconds(60));
        let mut recent = item(DownloadStatus::Failed);
        recent.id = DownloadId::from("recent");
        recent.finished_at = Some(Utc::now());

        let mut state = State::new(DownloadManagerConfig::default(), vec![pending, old, recent]);
        let evicted = state.evict_history(1);
        assert_eq!(evicted, vec![DownloadId::from("old")]);
        assert!(state.items.contains_key(&DownloadId::from("pending")));
        assert!(state.items.contains_key(&DownloadId::from("recent")));
        assert!(state.evict_history(1).is_empty());
    }

    #[test]
    fn ordering_is_priority_then_queue_time_then_history() {
        use crate::DownloadPriority;
        let mut low = item(DownloadStatus::Queued);
        low.id = DownloadId::from("low");
        low.priority = DownloadPriority::Low;
        let mut high = item(DownloadStatus::Queued);
        high.id = DownloadId::from("high");
        high.priority = DownloadPriority::High;
        high.queued_at = low.queued_at + chrono::Duration::seconds(10);
        let mut done = item(DownloadStatus::Completed);
        done.id = DownloadId::from("done");
        let state = State::new(DownloadManagerConfig::default(), vec![low, high, done]);
        let ids: Vec<String> = state.ordered().into_iter().map(|i| i.id.0).collect();
        assert_eq!(ids, vec!["high", "low", "done"]);
    }

    #[test]
    fn a_handle_keeps_the_first_stop_reason() {
        let handle = JobHandle::new();
        assert_eq!(handle.reason(), None);
        handle.stop(StopReason::Pause);
        handle.stop(StopReason::Cancel);
        assert_eq!(handle.reason(), Some(StopReason::Pause));
        assert!(handle.token().is_cancelled());
    }
}
