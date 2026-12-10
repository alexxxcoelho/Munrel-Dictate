// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The public handle. Method contracts are documented here; the
//! implementation (state store, persistence, scheduler, HTTP worker,
//! finalization) lives in private submodules.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::Utc;
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::persist::{self, PersistedState, PART_FILE, STATE_VERSION};
use crate::sandbox;
use crate::scheduler;
use crate::state::{item_from_request, State, StopReason};
use crate::{
    DownloadError, DownloadErrorKind, DownloadEvent, DownloadId, DownloadItem,
    DownloadManagerConfig, DownloadPriority, DownloadProgress, DownloadRequest, DownloadStatus,
};

/// Capacity of the event broadcast channel. A subscriber that falls behind
/// loses the oldest events (it is told so by `RecvError::Lagged`) — it never
/// slows the manager down.
const EVENT_CAPACITY: usize = 1024;

/// Builder for [`DownloadManager`].
pub struct DownloadManagerBuilder {
    work_dir: Option<PathBuf>,
    config: Option<DownloadManagerConfig>,
    http_client: Option<reqwest::Client>,
    allowed_roots: Vec<PathBuf>,
}

impl DownloadManagerBuilder {
    /// The private work root (created if missing). Required.
    pub fn work_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.work_dir = Some(dir.into());
        self
    }

    /// A directory downloads are allowed to land in. Repeatable.
    ///
    /// **Applications must configure at least one.** A `DownloadRequest`
    /// carries its own destination, so a manager with no root accepts any
    /// path the caller names — see the crate documentation. With one or more
    /// roots, [`DownloadManager::queue`] refuses a destination that is not
    /// strictly inside a root (lexically, `.`/`..` components banned outright)
    /// or whose deepest existing ancestor canonicalizes outside every root,
    /// and the containment is re-checked just before the final rename.
    pub fn allowed_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.allowed_roots.push(dir.into());
        self
    }

    /// Initial configuration. A config persisted in the work directory from
    /// a previous run wins over this one (the user's last choice sticks).
    pub fn config(mut self, config: DownloadManagerConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Use a caller-built HTTP client (proxies, custom TLS). Timeouts and
    /// the user agent still come from the config.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Load persisted state, recover interrupted jobs (as `Queued`), sweep
    /// orphan job directories and start the scheduler.
    pub async fn build(self) -> Result<DownloadManager, DownloadError> {
        let work_dir = self
            .work_dir
            .ok_or_else(|| DownloadError::internal("a download manager needs a work_dir"))?;
        tokio::fs::create_dir_all(&work_dir)
            .await
            .map_err(|e| DownloadError::from_io(&e, "creating the download work directory"))?;
        let jobs_dir = persist::jobs_dir(&work_dir);
        tokio::fs::create_dir_all(&jobs_dir)
            .await
            .map_err(|e| DownloadError::from_io(&e, "creating the download jobs directory"))?;

        let persisted = persist::read_state(&work_dir).await?;
        let config = persisted
            .as_ref()
            .map(|s| s.config.clone())
            .or(self.config)
            .unwrap_or_default()
            .normalized();
        let mut items = persisted.map(|s| s.items).unwrap_or_default();

        // A persisted id that is not a usable path component cannot be
        // scheduled without letting `jobs/<id>` escape the work directory.
        items.retain(|item| match sandbox::validate_download_id(&item.id) {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(
                    download_id = %item.id,
                    error = %error,
                    "dropping a persisted download whose id is not a valid path component"
                );
                false
            }
        });
        recover_items(&mut items, &jobs_dir).await;
        let mut state = State::new(config.clone(), items);
        state.evict_history(config.history_limit);
        let surviving: Vec<DownloadItem> = state.items.values().cloned().collect();
        sweep_orphan_job_dirs(&jobs_dir, &surviving).await;

        let http = match self.http_client {
            Some(client) => client,
            // Redirects are followed by the worker, not by reqwest: its
            // automatic follower replays the request's custom headers (often
            // an `Authorization` bearer) onto whatever host the redirect
            // names. A caller-supplied client keeps its own policy, and is
            // responsible for the same guarantee.
            None => {
                #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
                let mut builder = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(config.connect_timeout);
                #[cfg(target_os = "android")]
                {
                    let dir =
                        if std::path::Path::new("/apex/com.android.conscrypt/cacerts").is_dir() {
                            "/apex/com.android.conscrypt/cacerts"
                        } else {
                            "/system/etc/security/cacerts"
                        };
                    let mut certs = Vec::new();
                    if let Ok(entries) = std::fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            if let Ok(bytes) = std::fs::read(entry.path()) {
                                if let Ok(parsed) = reqwest::Certificate::from_pem_bundle(&bytes) {
                                    certs.extend(parsed);
                                }
                            }
                        }
                    }
                    if reqwest::Client::builder()
                        .tls_certs_only(certs.clone())
                        .build()
                        .is_err()
                    {
                        certs.retain(|c| {
                            reqwest::Client::builder()
                                .tls_certs_only(std::iter::once(c.clone()))
                                .build()
                                .is_ok()
                        });
                    }
                    if !certs.is_empty() {
                        builder = builder.tls_certs_only(certs);
                    }
                }
                builder.build().map_err(|e| {
                    DownloadError::internal(format!("building the HTTP client: {e}"))
                })?
            }
        };

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let inner = Arc::new(Inner {
            work_dir,
            jobs_dir,
            allowed_roots: self.allowed_roots,
            http,
            state: Mutex::new(state),
            events,
            notify: Notify::new(),
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
            write_lock: tokio::sync::Mutex::new(()),
        });

        // Recovery is durable before anything starts moving bytes.
        inner.persist().await?;

        inner.tracker.spawn(scheduler::run(inner.clone()));
        inner.wake();

        Ok(DownloadManager { inner })
    }
}

/// Bring interrupted jobs back to a schedulable state.
async fn recover_items(items: &mut [DownloadItem], jobs_dir: &Path) {
    for item in items.iter_mut() {
        if item.status.is_active() || item.status == DownloadStatus::WaitingRetry {
            tracing::info!(
                download_id = %item.id,
                from = %item.status,
                "recovering an interrupted download as queued"
            );
            item.status = DownloadStatus::Queued;
        }
        item.next_retry_at = None;
        item.progress.speed_bps = None;
        item.progress.eta_seconds = None;

        if item.status.is_terminal() {
            continue;
        }
        item.finished_at = None;
        let part = jobs_dir.join(item.id.as_str()).join(PART_FILE);
        match tokio::fs::metadata(&part).await {
            Ok(meta) if meta.is_file() => item.progress.bytes_received = meta.len(),
            _ => item.progress = DownloadProgress::default(),
        }
    }
}

/// Delete `jobs/<id>` directories that no live job claims.
async fn sweep_orphan_job_dirs(jobs_dir: &Path, items: &[DownloadItem]) {
    let live: HashSet<&str> = items
        .iter()
        .filter(|i| !i.status.is_terminal())
        .map(|i| i.id.as_str())
        .collect();
    let Ok(mut entries) = tokio::fs::read_dir(jobs_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if live.contains(name) {
            continue;
        }
        tracing::info!(download_id = %name, "sweeping an orphan download job directory");
        let _ = tokio::fs::remove_dir_all(entry.path()).await;
    }
}

/// Everything a manager owns. Workers and the scheduler hold an `Arc` of it.
pub(crate) struct Inner {
    pub(crate) work_dir: PathBuf,
    pub(crate) jobs_dir: PathBuf,
    /// Directories destinations must stay inside; empty = unbounded.
    pub(crate) allowed_roots: Vec<PathBuf>,
    pub(crate) http: reqwest::Client,
    state: Mutex<State>,
    events: broadcast::Sender<DownloadEvent>,
    pub(crate) notify: Notify,
    pub(crate) shutdown: CancellationToken,
    pub(crate) tracker: TaskTracker,
    /// Serializes writers of `state.json` (an async mutex: it *is* held
    /// across the write `.await`; the state mutex below never is).
    write_lock: tokio::sync::Mutex<()>,
}

impl Inner {
    /// Lock the job store. A poisoned mutex is recovered rather than
    /// propagated: the store is plain data, a panicking caller cannot leave
    /// it half-transitioned (transitions are single statements).
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn emit(&self, event: DownloadEvent) {
        let _ = self.events.send(event);
    }

    pub(crate) fn emit_all(&self, events: Vec<DownloadEvent>) {
        for event in events {
            self.emit(event);
        }
    }

    pub(crate) fn config(&self) -> DownloadManagerConfig {
        self.lock().config.clone()
    }

    pub(crate) fn snapshot(&self, id: &DownloadId) -> Option<DownloadItem> {
        self.lock().items.get(id).cloned()
    }

    /// `jobs/<id>`, re-validating the id as a single path component so a
    /// tampered `state.json` can never point the job directory elsewhere.
    pub(crate) fn job_dir(&self, id: &DownloadId) -> Result<PathBuf, DownloadError> {
        sandbox::job_dir_for(&self.jobs_dir, id)
    }

    pub(crate) fn part_path(&self, id: &DownloadId) -> Result<PathBuf, DownloadError> {
        Ok(self.job_dir(id)?.join(PART_FILE))
    }

    pub(crate) async fn remove_job_dir(&self, id: &DownloadId) {
        let dir = match self.job_dir(id) {
            Ok(dir) => dir,
            Err(error) => {
                tracing::error!(download_id = %id, error = %error, "refusing to remove a job directory outside jobs/");
                return;
            }
        };
        if let Err(err) = tokio::fs::remove_dir_all(&dir).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!(download_id = %id, error = %err, "could not remove the job directory");
            }
        }
    }

    /// Wake the scheduler.
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
    }

    /// Write the whole state atomically.
    pub(crate) async fn persist(&self) -> Result<(), DownloadError> {
        let _guard = self.write_lock.lock().await;
        let snapshot = {
            let state = self.lock();
            PersistedState {
                version: STATE_VERSION,
                config: state.config.clone(),
                items: state
                    .ordered()
                    .into_iter()
                    .map(|mut item| {
                        item.status = persist::persisted_status(item.status);
                        item
                    })
                    .collect(),
            }
        };
        persist::write_state(&self.work_dir, &snapshot).await
    }

    /// Trim the history to `history_limit`, deleting whatever the evicted
    /// jobs left behind and telling subscribers.
    pub(crate) async fn evict_history(&self) {
        let evicted = {
            let mut state = self.lock();
            let limit = state.config.history_limit;
            state.evict_history(limit)
        };
        for id in evicted {
            self.remove_job_dir(&id).await;
            self.emit(DownloadEvent::Removed { id });
        }
    }

    /// Persist, logging (not propagating) a failure — for the paths where a
    /// write error must not change the outcome of the transfer itself.
    pub(crate) async fn persist_logged(&self) {
        if let Err(err) = self.persist().await {
            tracing::warn!(error = %err, "could not persist the download state");
        }
    }
}

/// Clone-able handle to one manager instance (all clones share state).
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
}

impl DownloadManager {
    pub fn builder() -> DownloadManagerBuilder {
        DownloadManagerBuilder {
            work_dir: None,
            config: None,
            http_client: None,
            allowed_roots: Vec::new(),
        }
    }

    /// The directories destinations are bounded to, as configured through
    /// [`DownloadManagerBuilder::allowed_root`].
    ///
    /// An **empty** slice means the manager accepts any destination path a
    /// caller names. Anything that exposes `queue` to code it does not fully
    /// control (a Tauri command, an IPC bridge) must refuse to do so while
    /// this is empty.
    pub fn allowed_roots(&self) -> &[PathBuf] {
        &self.inner.allowed_roots
    }

    /// Enqueue a request and return its id.
    ///
    /// Technical de-duplication: when a *non-terminal* job already has the
    /// same source URL and destination, that job's id is returned and the
    /// new request is dropped. A terminal job with the same key does not
    /// block a new one.
    ///
    /// Errors: `DestinationConflict` when the destination is an existing
    /// directory, or when it falls outside the manager's
    /// [`allowed_roots`](DownloadManager::allowed_roots); `Internal` for an
    /// invalid URL, an id that is not a single path component, or a reused
    /// explicit id.
    pub async fn queue(&self, request: DownloadRequest) -> Result<DownloadId, DownloadError> {
        if let Some(id) = &request.id {
            sandbox::validate_download_id(id)?;
        }
        sandbox::ensure_destination_allowed(&request.destination, &self.inner.allowed_roots)?;

        let url = reqwest::Url::parse(&request.source.url).map_err(|e| {
            DownloadError::internal(format!("invalid url {:?}: {e}", request.source.url))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::internal(format!(
                "unsupported url scheme {:?}",
                url.scheme()
            )));
        }

        let file_name = request
            .destination
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| {
                DownloadError::new(
                    DownloadErrorKind::DestinationConflict,
                    format!(
                        "destination {:?} has no file name",
                        request.destination.display()
                    ),
                )
            })?;

        if let Ok(meta) = tokio::fs::metadata(&request.destination).await {
            if meta.is_dir() {
                return Err(DownloadError::new(
                    DownloadErrorKind::DestinationConflict,
                    format!(
                        "destination {} is an existing directory",
                        request.destination.display()
                    ),
                ));
            }
        }

        enum Outcome {
            Existing(DownloadId),
            Created(DownloadId),
        }

        let outcome = {
            let mut state = self.inner.lock();
            let duplicate = state.items.values().find(|i| {
                !i.status.is_terminal()
                    && i.source.url == request.source.url
                    && i.destination == request.destination
            });
            if let Some(item) = duplicate {
                Outcome::Existing(item.id.clone())
            } else if let Some(other) = state
                .items
                .values()
                .find(|i| !i.status.is_terminal() && i.destination == request.destination)
            {
                return Err(DownloadError::new(
                    DownloadErrorKind::DestinationConflict,
                    format!(
                        "download {} already targets {}",
                        other.id,
                        request.destination.display()
                    ),
                ));
            } else {
                let id = request.id.clone().unwrap_or_default();
                if state.items.contains_key(&id) {
                    return Err(DownloadError::internal(format!(
                        "download id {id} is already in use"
                    )));
                }
                let item = item_from_request(id.clone(), request, file_name);
                state.items.insert(id.clone(), item);
                Outcome::Created(id)
            }
        };

        match outcome {
            Outcome::Existing(id) => {
                tracing::debug!(download_id = %id, "queue() de-duplicated onto an existing job");
                Ok(id)
            }
            Outcome::Created(id) => {
                tracing::info!(download_id = %id, "download queued");
                self.inner.persist().await?;
                self.inner.emit(DownloadEvent::Queued { id: id.clone() });
                self.inner.wake();
                Ok(id)
            }
        }
    }

    pub fn get(&self, id: &DownloadId) -> Option<DownloadItem> {
        self.inner.snapshot(id)
    }

    /// Every known job: pending ones in scheduling order (priority, then
    /// queue time), then terminal ones newest first.
    pub fn list(&self) -> Vec<DownloadItem> {
        self.inner.lock().ordered()
    }

    /// `Queued | Downloading | Preparing | WaitingRetry → Paused`. A running
    /// transfer stops at the next chunk; its `.part` is kept.
    ///
    /// The status flips immediately while the worker only notices at its next
    /// chunk boundary, so for that short window the job no longer counts as
    /// active and the scheduler may start one job beyond `max_concurrent`.
    /// That is deliberate: making `pause` wait for the worker would make it
    /// block for a whole `read_timeout` on a stalled transfer, and one extra
    /// in-flight job for a few milliseconds costs nothing.
    pub async fn pause(&self, id: &DownloadId) -> Result<(), DownloadError> {
        let handle = {
            let mut state = self.inner.lock();
            state.transition(id, DownloadStatus::Paused)?;
            state.forced.remove(id);
            state.handles.get(id).cloned()
        };
        if let Some(handle) = handle {
            handle.stop(StopReason::Pause);
        }
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::Paused { id: id.clone() });
        self.inner.wake();
        Ok(())
    }

    /// `Paused → Queued`. The transfer resumes with a `Range` request when
    /// the server supports it, otherwise restarts from zero.
    pub async fn resume(&self, id: &DownloadId) -> Result<(), DownloadError> {
        {
            let mut state = self.inner.lock();
            state.transition(id, DownloadStatus::Queued)?;
        }
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::Resumed { id: id.clone() });
        self.inner.wake();
        Ok(())
    }

    /// Any non-terminal status but `Finalizing` `→ Cancelled`; the `.part` is
    /// deleted. A job already moving its verified bytes onto the destination
    /// is refused (`Internal`): the file is about to exist, and a `Cancelled`
    /// job whose destination holds the file would be a lie.
    ///
    /// When the job is running, the `Cancelled` event is emitted by the
    /// worker *after* it released and deleted the `.part`, so a subscriber
    /// that sees the event can rely on the work directory being clean.
    pub async fn cancel(&self, id: &DownloadId) -> Result<(), DownloadError> {
        let handle = {
            let mut state = self.inner.lock();
            let current = state.item(id)?.status;
            if current.is_terminal() {
                return Err(DownloadError::illegal_transition(
                    id,
                    current,
                    DownloadStatus::Cancelled,
                ));
            }
            state.transition(id, DownloadStatus::Cancelled)?;
            state.forced.remove(id);
            state.handles.get(id).cloned()
        };
        self.inner.persist().await?;
        match handle {
            Some(handle) => handle.stop(StopReason::Cancel),
            None => {
                self.inner.remove_job_dir(id).await;
                self.inner.emit(DownloadEvent::Cancelled { id: id.clone() });
            }
        }
        self.inner.wake();
        Ok(())
    }

    /// `Failed | Cancelled → Queued`, resetting the automatic retry counter.
    pub async fn retry(&self, id: &DownloadId) -> Result<(), DownloadError> {
        {
            let mut state = self.inner.lock();
            state.transition(id, DownloadStatus::Queued)?;
            let item = state.item_mut(id)?;
            item.retry_count = 0;
            item.last_error = None;
        }
        // A cancelled job has no `.part` left; a failed one may, and keeps it.
        let bytes = match tokio::fs::metadata(self.inner.part_path(id)?).await {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => 0,
        };
        {
            let mut state = self.inner.lock();
            if let Ok(item) = state.item_mut(id) {
                item.progress.bytes_received = bytes;
            }
        }
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::Queued { id: id.clone() });
        self.inner.wake();
        Ok(())
    }

    /// Re-rank a pending job. Has no effect on a running one (it keeps its
    /// slot) besides being recorded.
    pub async fn set_priority(
        &self,
        id: &DownloadId,
        priority: DownloadPriority,
    ) -> Result<(), DownloadError> {
        {
            let mut state = self.inner.lock();
            state.item_mut(id)?.priority = priority;
        }
        self.inner.persist().await?;
        self.inner.wake();
        Ok(())
    }

    /// Promote a `Queued | Paused | WaitingRetry` job to `Urgent` and start
    /// it immediately, even if that means one slot more than
    /// `max_concurrent`. Never preempts a running job.
    pub async fn force(&self, id: &DownloadId) -> Result<(), DownloadError> {
        {
            let mut state = self.inner.lock();
            let current = state.item(id)?.status;
            if !matches!(
                current,
                DownloadStatus::Queued | DownloadStatus::Paused | DownloadStatus::WaitingRetry
            ) {
                return Err(DownloadError::illegal_transition(
                    id,
                    current,
                    DownloadStatus::Queued,
                ));
            }
            if current != DownloadStatus::Queued {
                state.transition(id, DownloadStatus::Queued)?;
            }
            state.item_mut(id)?.priority = DownloadPriority::Urgent;
            state.forced.insert(id.clone());
        }
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::Queued { id: id.clone() });
        self.inner.wake();
        Ok(())
    }

    pub fn config(&self) -> DownloadManagerConfig {
        self.inner.config()
    }

    /// Replace the configuration (normalized), persist it, apply
    /// `max_concurrent` hot and emit `ConfigChanged`.
    pub async fn update_config(&self, config: DownloadManagerConfig) -> Result<(), DownloadError> {
        let config = config.normalized();
        {
            let mut state = self.inner.lock();
            state.config = config.clone();
        }
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::ConfigChanged { config });
        self.inner.wake();
        Ok(())
    }

    /// Forget a terminal job (history entry). Refused for pending jobs.
    pub async fn remove(&self, id: &DownloadId) -> Result<(), DownloadError> {
        {
            let mut state = self.inner.lock();
            let item = state.item(id)?;
            if !item.status.is_terminal() {
                return Err(DownloadError::internal(format!(
                    "download {id} is {} and cannot be removed from the history",
                    item.status
                )));
            }
            state.items.remove(id);
            state.forced.remove(id);
        }
        self.inner.remove_job_dir(id).await;
        self.inner.persist().await?;
        self.inner.emit(DownloadEvent::Removed { id: id.clone() });
        Ok(())
    }

    /// Forget every terminal job; returns how many were removed.
    pub async fn clear_finished(&self) -> usize {
        let removed: Vec<DownloadId> = {
            let mut state = self.inner.lock();
            let doomed: Vec<DownloadId> = state
                .items
                .values()
                .filter(|i| i.status.is_terminal())
                .map(|i| i.id.clone())
                .collect();
            for id in &doomed {
                state.items.remove(id);
                state.forced.remove(id);
            }
            doomed
        };
        for id in &removed {
            self.inner.remove_job_dir(id).await;
        }
        self.inner.persist_logged().await;
        for id in &removed {
            self.inner.emit(DownloadEvent::Removed { id: id.clone() });
        }
        removed.len()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.inner.events.subscribe()
    }

    /// Stop the scheduler and every worker, persist the final state.
    /// Running jobs are persisted as `Queued` so the next start resumes them.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        {
            let state = self.inner.lock();
            for handle in state.handles.values() {
                handle.stop(StopReason::Shutdown);
            }
        }
        self.inner.wake();
        self.inner.tracker.close();
        self.inner.tracker.wait().await;
        self.inner.persist_logged().await;
        tracing::info!("download manager stopped");
    }
}

/// Bookkeeping shared by the scheduler and the workers: what a job's runtime
/// handle should become once the worker is done with it.
pub(crate) fn release_handle(inner: &Inner, id: &DownloadId) {
    let mut state = inner.lock();
    state.handles.remove(id);
    state.forced.remove(id);
}

/// How many past failures one job keeps. A job that fails forever must not
/// grow `state.json` without bound; the newest ones are the ones that explain
/// anything.
pub(crate) const ERROR_HISTORY_LIMIT: usize = 20;

/// Record a failure on the item (history + `last_error`) without changing
/// its status.
pub(crate) fn record_error(state: &mut State, id: &DownloadId, error: &DownloadError) {
    if let Ok(item) = state.item_mut(id) {
        item.last_error = Some(error.clone());
        item.error_history.push(crate::DownloadErrorRecord {
            at: Utc::now(),
            error: error.clone(),
        });
        let overflow = item.error_history.len().saturating_sub(ERROR_HISTORY_LIMIT);
        if overflow > 0 {
            item.error_history.drain(..overflow);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DownloadItem;

    fn finished(id: &str, secs: i64) -> DownloadItem {
        let mut item = item_from_request(
            DownloadId::from(id),
            DownloadRequest::new("http://x/y", PathBuf::from("/tmp/y")),
            "y".into(),
        );
        item.status = DownloadStatus::Completed;
        item.finished_at = Some(Utc::now() + chrono::Duration::seconds(secs));
        item
    }

    /// A job that keeps failing must not grow `state.json` for ever.
    #[test]
    fn the_error_history_keeps_only_the_most_recent_failures() {
        let mut item = finished("looping", 0);
        item.status = DownloadStatus::Downloading;
        let id = item.id.clone();
        let mut state = State::new(DownloadManagerConfig::default(), vec![item]);
        for attempt in 0..(ERROR_HISTORY_LIMIT * 3) {
            record_error(
                &mut state,
                &id,
                &DownloadError::internal(format!("attempt {attempt}")),
            );
        }
        let history = &state.item(&id).expect("item").error_history;
        assert_eq!(history.len(), ERROR_HISTORY_LIMIT);
        assert_eq!(
            history[0].error.message,
            format!("attempt {}", ERROR_HISTORY_LIMIT * 2),
            "the oldest failures are the ones dropped"
        );
    }

    #[tokio::test]
    async fn recovery_requeues_interrupted_jobs_and_keeps_existing_parts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jobs = crate::persist::jobs_dir(dir.path());
        let mut with_part = finished("with-part", 0);
        with_part.status = DownloadStatus::Downloading;
        with_part.progress.bytes_received = 999;
        with_part.finished_at = None;
        let mut without = finished("without", 0);
        without.status = DownloadStatus::WaitingRetry;
        without.progress.bytes_received = 42;
        without.finished_at = None;
        without.next_retry_at = Some(Utc::now());

        tokio::fs::create_dir_all(jobs.join("with-part"))
            .await
            .expect("mkdir");
        tokio::fs::write(jobs.join("with-part").join(PART_FILE), b"1234")
            .await
            .expect("part");

        let mut items = vec![with_part, without];
        recover_items(&mut items, &jobs).await;
        assert_eq!(items[0].status, DownloadStatus::Queued);
        assert_eq!(items[0].progress.bytes_received, 4);
        assert_eq!(items[1].status, DownloadStatus::Queued);
        assert_eq!(items[1].progress.bytes_received, 0);
        assert_eq!(items[1].next_retry_at, None);
    }
}
