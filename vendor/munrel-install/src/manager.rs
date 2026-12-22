// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The public handle of the installation engine. Contracts are documented
//! here; staging, the plan executor, commit/rollback and persistence live in
//! private submodules.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::Utc;
use munrel_download::DownloadManager;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::persist::PersistedState;
use crate::staging::StagingLayout;
use crate::{
    commit, executor, fsutil, orchestrator, paths, persist, staging, ArtifactDownload,
    ArtifactDownloadState, InstallError, InstallStep, Installation, InstallationError,
    InstallationEvent, InstallationId, InstallationManager, InstallationProgress,
    InstallationStatus, InstallationStrategy, InstalledResource, InstallerRegistry, RequestOptions,
    ResourceDescriptor, StagingPolicy,
};

/// Capacity of the event channel. Subscribers that fall behind get a
/// `Lagged` error and resynchronize with `list()`; the manager itself never
/// blocks on a slow consumer.
const EVENT_CAPACITY: usize = 256;

pub struct InstallationManagerBuilder {
    staging_root: Option<PathBuf>,
    installation_roots: Vec<PathBuf>,
    downloads: Option<DownloadManager>,
    registry: InstallerRegistry,
    policy: StagingPolicy,
}

impl InstallationManagerBuilder {
    /// `staging/` root owned by this manager (created if missing). Required.
    pub fn staging_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.staging_root = Some(dir.into());
        self
    }

    /// A directory under which targets may be installed. At least one is
    /// required; a descriptor whose target is outside every root is refused.
    pub fn installation_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.installation_roots.push(dir.into());
        self
    }

    /// The download manager artifacts are fetched through.
    ///
    /// Omitting it builds a *downloads-free* manager: descriptors with
    /// artifacts can only be installed through
    /// [`InstallationManager::request_staged`] (the caller already holds the
    /// bytes), and [`InstallationManager::request`] refuses them. Everything
    /// else — plans, custom installers, commit, adopt, removal — works
    /// unchanged.
    pub fn downloads(mut self, downloads: DownloadManager) -> Self {
        self.downloads = Some(downloads);
        self
    }

    pub fn registry(mut self, registry: InstallerRegistry) -> Self {
        self.registry = registry;
        self
    }

    pub fn staging_policy(mut self, policy: StagingPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Load `installations.json`, re-attach to in-flight downloads, resume
    /// `WaitingForDownloads`/`Staged` installations, sweep abandoned staging
    /// and start consuming download events.
    pub async fn build(self) -> Result<InstallationManager, InstallError> {
        let staging_root = self
            .staging_root
            .ok_or_else(|| InstallError::InvalidDescriptor("staging_root is required".into()))?;
        if self.installation_roots.is_empty() {
            return Err(InstallError::InvalidDescriptor(
                "at least one installation_root is required".into(),
            ));
        }
        fsutil::create_dir_all(&staging_root).await?;
        let state = persist::load(&staging_root).await?;

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let inner = Arc::new(Inner {
            staging_root,
            installation_roots: self.installation_roots,
            downloads: self.downloads,
            registry: self.registry,
            policy: self.policy,
            state: Mutex::new(state),
            persist_lock: tokio::sync::Mutex::new(()),
            events,
            resource_locks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            generations: std::sync::atomic::AtomicU64::new(0),
            event_task: Mutex::new(None),
            shutdown: CancellationToken::new(),
        });

        orchestrator::start_event_loop(&inner);
        orchestrator::recover(&inner).await;
        let manager = InstallationManager {
            inner: inner.clone(),
        };
        if let Err(err) = manager.cleanup_staging().await {
            tracing::warn!(error = %err, "staging sweep failed at startup");
        }
        Ok(manager)
    }
}

/// One executor slot. The token exists *before* the task is spawned, so a
/// `cancel()` that lands between "the installation was announced `Staged`"
/// and "the executor task exists" still has something to cancel.
pub(crate) struct RunningTask {
    pub token: CancellationToken,
    /// `None` between the reservation and the spawn.
    pub handle: Option<tokio::task::JoinHandle<()>>,
    /// Distinguishes two successive runs of the same installation: a task
    /// only ever removes *its own* entry.
    pub generation: u64,
}

/// Shared state behind every [`InstallationManager`] clone.
pub(crate) struct Inner {
    pub staging_root: PathBuf,
    pub installation_roots: Vec<PathBuf>,
    pub downloads: Option<DownloadManager>,
    pub registry: InstallerRegistry,
    pub policy: StagingPolicy,
    state: Mutex<PersistedState>,
    persist_lock: tokio::sync::Mutex<()>,
    events: broadcast::Sender<InstallationEvent>,
    resource_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    tasks: Mutex<HashMap<InstallationId, RunningTask>>,
    /// Monotonic source of `RunningTask::generation`.
    generations: std::sync::atomic::AtomicU64,
    event_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pub shutdown: CancellationToken,
}

impl Inner {
    /// A poisoned lock is recovered rather than propagated: the state is a
    /// plain data structure, and losing the whole manager because one task
    /// panicked while holding it would be worse than continuing.
    pub(crate) fn state(&self) -> MutexGuard<'_, PersistedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tasks(&self) -> MutexGuard<'_, HashMap<InstallationId, RunningTask>> {
        self.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn emit(&self, event: InstallationEvent) {
        // A closed channel (no subscriber) is normal, not an error.
        let _ = self.events.send(event);
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<InstallationEvent> {
        self.events.subscribe()
    }

    pub(crate) async fn persist(&self) {
        let _guard = self.persist_lock.lock().await;
        let snapshot = self.state().clone();
        if let Err(err) = persist::save(&self.staging_root, &snapshot).await {
            tracing::error!(error = %err, "could not persist installations.json");
        }
    }

    pub(crate) fn installation(&self, id: &InstallationId) -> Option<Installation> {
        self.state().installation(id).cloned()
    }

    pub(crate) fn layout(&self, id: &InstallationId) -> Result<StagingLayout, InstallError> {
        staging::layout(&self.staging_root, id)
    }

    /// Per-resource serialization point: commit and `remove_resource` of the
    /// same resource never overlap.
    pub(crate) fn resource_lock(&self, resource_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .resource_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locks
            .entry(resource_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Apply a status transition: timestamps, error, events, persistence.
    pub(crate) async fn set_status(
        &self,
        id: &InstallationId,
        next: InstallationStatus,
        error: Option<InstallationError>,
    ) {
        let mut events: Vec<InstallationEvent> = Vec::new();
        {
            let mut state = self.state();
            let Some(installation) = state.installation_mut(id) else {
                return;
            };
            // A terminal status is an answer already given. `Failed` is the
            // one that legitimately re-enters the pipeline (`retry`); nothing
            // ever moves out of `Installed` or `Cancelled`, and a late writer
            // racing a `cancel()` must not stamp `Staged` over it.
            if installation.status.is_terminal()
                && installation.status != next
                && !installation.status.can_transition_to(next)
            {
                tracing::warn!(
                    installation_id = %id,
                    from = %installation.status,
                    to = %next,
                    "refusing to move an installation out of a terminal status"
                );
                return;
            }
            if installation.status != next && !installation.status.can_transition_to(next) {
                tracing::debug!(
                    installation_id = %id,
                    from = %installation.status,
                    to = %next,
                    "recovery transition outside the nominal state machine"
                );
            }
            installation.status = next;
            if matches!(next, InstallationStatus::Installing) && installation.started_at.is_none() {
                installation.started_at = Some(Utc::now());
            }
            if next.is_terminal() {
                installation.finished_at = Some(Utc::now());
                installation.progress = None;
            } else {
                installation.finished_at = None;
            }
            if error.is_some() {
                installation.error = error;
            } else if next != InstallationStatus::Failed {
                installation.error = None;
            }
            let resource_id = installation.descriptor.resource_id.clone();
            events.push(InstallationEvent::StatusChanged {
                id: id.clone(),
                resource_id: resource_id.clone(),
                status: next,
                progress: installation.progress.clone(),
            });
            match next {
                InstallationStatus::Installed => events.push(InstallationEvent::Installed {
                    id: id.clone(),
                    resource_id,
                    target: installation.descriptor.target.path.clone(),
                }),
                InstallationStatus::Failed => {
                    if let Some(err) = installation.error.clone() {
                        events.push(InstallationEvent::Failed {
                            id: id.clone(),
                            resource_id,
                            error: err,
                        });
                    }
                }
                InstallationStatus::Cancelled => events.push(InstallationEvent::Cancelled {
                    id: id.clone(),
                    resource_id,
                }),
                _ => {}
            }
        }
        // Durable *before* announced: a subscriber that reacts to `Failed`
        // with a `retry()` must never act on a status the disk does not have
        // yet.
        self.persist().await;
        for event in events {
            self.emit(event);
        }
    }

    /// In-memory progress update + event. Progress is deliberately *not*
    /// persisted on every tick (it is derivable and would hammer the disk);
    /// status transitions are.
    pub(crate) fn set_progress(&self, id: &InstallationId, progress: InstallationProgress) {
        let event = {
            let mut state = self.state();
            let Some(installation) = state.installation_mut(id) else {
                return;
            };
            installation.progress = Some(progress.clone());
            InstallationEvent::StatusChanged {
                id: id.clone(),
                resource_id: installation.descriptor.resource_id.clone(),
                status: installation.status,
                progress: Some(progress),
            }
        };
        self.emit(event);
    }

    pub(crate) fn set_artifact_state(
        &self,
        id: &InstallationId,
        artifact_id: &str,
        next: ArtifactDownloadState,
    ) {
        let mut state = self.state();
        let Some(installation) = state.installation_mut(id) else {
            return;
        };
        if let Some(entry) = installation
            .downloads
            .iter_mut()
            .find(|d| d.artifact_id == artifact_id)
        {
            entry.state = next;
        } else {
            installation.downloads.push(ArtifactDownload {
                artifact_id: artifact_id.to_string(),
                download_id: None,
                state: next,
            });
        }
    }

    /// Atomically move a download-waiting installation to `Staged`. Returns
    /// `true` to exactly one caller, which is then the one responsible for
    /// starting the executor — the request path and the download-event loop
    /// can both reach the same conclusion at the same moment.
    pub(crate) fn claim_staged(&self, id: &InstallationId) -> bool {
        let mut state = self.state();
        let Some(installation) = state.installation_mut(id) else {
            return false;
        };
        if matches!(
            installation.status,
            InstallationStatus::Planning | InstallationStatus::WaitingForDownloads
        ) {
            installation.status = InstallationStatus::Staged;
            true
        } else {
            false
        }
    }

    /// Same idea for the failure path: only one caller gets to fail an
    /// installation because of its downloads.
    pub(crate) fn claim_terminal_from_downloads(&self, id: &InstallationId) -> bool {
        let mut state = self.state();
        let Some(installation) = state.installation_mut(id) else {
            return false;
        };
        if matches!(
            installation.status,
            InstallationStatus::Planning | InstallationStatus::WaitingForDownloads
        ) {
            installation.status = InstallationStatus::Failed;
            true
        } else {
            false
        }
    }

    /// Atomically claim the `Installing` transition. Returns `true` only to
    /// the caller that actually moved the installation there — a `cancel()`
    /// that already stamped `Cancelled` makes it `false`, which is what stops
    /// an executor from installing a resource the user gave up on.
    pub(crate) fn claim_installing(&self, id: &InstallationId) -> bool {
        let mut state = self.state();
        let Some(installation) = state.installation_mut(id) else {
            return false;
        };
        if matches!(
            installation.status,
            InstallationStatus::Staged
                | InstallationStatus::Installing
                | InstallationStatus::Validating
        ) {
            installation.status = InstallationStatus::Installing;
            true
        } else {
            false
        }
    }

    /// Register the installed resource (replacing any previous entry).
    pub(crate) fn record_installed(&self, resource: InstalledResource) {
        let mut state = self.state();
        state
            .installed
            .retain(|r| r.resource_id != resource.resource_id);
        state.installed.push(resource);
    }

    /// Take the executor slot of `id` *before* anything is announced.
    ///
    /// This is the whole fix for the "cancel lost between `Staged` and the
    /// spawn" race: `set_status(Staged)` persists and fsyncs, which is ages
    /// in scheduler terms, and a `cancel()` landing in that window used to
    /// find no task, stamp `Cancelled`, and watch the executor install
    /// anyway. With the reservation taken first, that `cancel()` cancels a
    /// token the executor is about to observe.
    ///
    /// `IllegalState` when a run is already reserved for this installation
    /// (two executors must never share one staging directory) or when the
    /// manager is shutting down.
    pub(crate) fn reserve_executor(
        &self,
        id: &InstallationId,
    ) -> Result<(CancellationToken, u64), InstallError> {
        // Read the status *before* taking the task lock: no path in this
        // crate ever holds `tasks` while reaching for `state`.
        let status = self
            .state()
            .installation(id)
            .map_or(InstallationStatus::Cancelled, |i| i.status);
        if self.shutdown.is_cancelled() {
            return Err(InstallError::IllegalState(id.clone(), status));
        }
        let mut tasks = self.tasks();
        if tasks.contains_key(id) {
            return Err(InstallError::IllegalState(id.clone(), status));
        }
        let token = self.shutdown.child_token();
        let generation = self
            .generations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tasks.insert(
            id.clone(),
            RunningTask {
                token: token.clone(),
                handle: None,
                generation,
            },
        );
        Ok((token, generation))
    }

    /// Give back a reservation nobody is going to use.
    pub(crate) fn release_reservation(&self, id: &InstallationId, generation: u64) {
        let mut tasks = self.tasks();
        if tasks.get(id).is_some_and(|t| t.generation == generation) {
            tasks.remove(id);
        }
    }

    /// Start the executor on a slot taken by [`Self::reserve_executor`].
    pub(crate) fn spawn_reserved(
        self: &Arc<Self>,
        id: InstallationId,
        token: CancellationToken,
        generation: u64,
    ) {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let inner = self.clone();
        let task_id = id.clone();
        let handle = tokio::spawn(async move {
            // Wait until the handle is attached, so `cancel()` can never miss it.
            let _ = ready_rx.await;
            // The reservation may have been taken back by a `cancel()` that
            // landed before the spawn: that run is not ours to perform.
            let ours = inner
                .tasks()
                .get(&task_id)
                .is_some_and(|t| t.generation == generation);
            if ours {
                executor::run(inner.clone(), task_id.clone(), token).await;
            }
            // Only ever remove *our own* entry: a later run of the same
            // installation owns the slot now.
            let mut tasks = inner.tasks();
            if tasks
                .get(&task_id)
                .is_some_and(|t| t.generation == generation)
            {
                tasks.remove(&task_id);
            }
        });
        {
            let mut tasks = self.tasks();
            match tasks.get_mut(&id) {
                Some(task) if task.generation == generation => task.handle = Some(handle),
                // Cancelled between the reservation and here: the task will
                // notice and return without running anything.
                _ => {}
            }
        }
        let _ = ready_tx.send(());
    }

    /// Wait for the executor of `id` to release its slot, without cancelling
    /// it.
    ///
    /// A `retry()` is typically called straight from the `Failed` event,
    /// which the executor emits *before* its task returns: the slot is still
    /// taken for a few microseconds. Waiting is bounded — the caller has
    /// already established that the installation reached a terminal status,
    /// so the task is on its way out.
    pub(crate) async fn join_executor(&self, id: &InstallationId) {
        let handle = self.tasks().get_mut(id).and_then(|task| task.handle.take());
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    fn take_task(&self, id: &InstallationId) -> Option<RunningTask> {
        self.tasks().remove(id)
    }

    /// Cancel the executor of `id` (if any) and wait for it to stop.
    pub(crate) async fn stop_executor(&self, id: &InstallationId) {
        if let Some(task) = self.take_task(id) {
            task.token.cancel();
            if let Some(handle) = task.handle {
                let _ = handle.await;
            }
        }
    }

    pub(crate) fn set_event_task(&self, handle: tokio::task::JoinHandle<()>) {
        let mut slot = self.event_task.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(handle);
    }

    async fn shutdown(&self) {
        self.shutdown.cancel();
        let tasks: Vec<RunningTask> = self.tasks().drain().map(|(_, t)| t).collect();
        for task in tasks {
            task.token.cancel();
            if let Some(handle) = task.handle {
                let _ = handle.await;
            }
        }
        let event_task = {
            let mut slot = self.event_task.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        if let Some(handle) = event_task {
            let _ = handle.await;
        }
        self.persist().await;
    }
}

impl InstallationManager {
    pub fn builder() -> InstallationManagerBuilder {
        InstallationManagerBuilder {
            staging_root: None,
            installation_roots: Vec::new(),
            downloads: None,
            registry: InstallerRegistry::new(),
            policy: StagingPolicy::default(),
        }
    }

    /// Request an installation. Queues every artifact on the download
    /// manager (metadata `{ installationId, artifactId, resourceId,
    /// displayName }`), then proceeds automatically when the required ones
    /// are ready.
    ///
    /// One non-terminal installation per `resource_id`: a second request
    /// returns the existing id. A resource already in the installed registry
    /// is refused with `AlreadyInstalled` unless `reinstall` is set.
    pub async fn request(
        &self,
        descriptor: ResourceDescriptor,
    ) -> Result<InstallationId, InstallError> {
        self.request_with(descriptor, RequestOptions::default())
            .await
    }

    pub async fn request_with(
        &self,
        descriptor: ResourceDescriptor,
        options: RequestOptions,
    ) -> Result<InstallationId, InstallError> {
        let inner = &self.inner;
        validate_descriptor(inner, &descriptor)?;
        // A read-only look, purely so the caller gets `AlreadyInstalled`
        // rather than a complaint about the descriptor. `admit` re-checks the
        // same thing atomically — it, not this, is the authority.
        if let Some(existing) = precheck(inner, &descriptor, options)? {
            return Ok(existing);
        }
        if !descriptor.artifacts.is_empty() && inner.downloads.is_none() {
            return Err(InstallError::InvalidDescriptor(format!(
                "resource '{}' has {} artifact(s) but this manager was built without a download \
                 manager; use request_staged() to install from bytes you already hold",
                descriptor.resource_id,
                descriptor.artifacts.len()
            )));
        }

        let no_artifacts = descriptor.artifacts.is_empty();
        let id = match admit(inner, descriptor, options).await? {
            Admission::Existing(id) => return Ok(id),
            Admission::Created(id) => id,
        };
        if no_artifacts {
            stage_and_run(inner, &id).await;
            return Ok(id);
        }
        inner
            .set_status(&id, InstallationStatus::WaitingForDownloads, None)
            .await;
        orchestrator::queue_downloads(inner, &id, None).await?;
        orchestrator::advance(inner, &id).await;
        Ok(id)
    }

    /// Install a resource whose artifacts the caller already holds on disk,
    /// bypassing the download layer entirely.
    ///
    /// Each `(artifact_id, source_path)` pair is copied into
    /// `staging/<id>/artifacts/<file_name>` and marked `Ready`; every
    /// *required* artifact of the descriptor must be present in the list.
    /// The installation then proceeds exactly like a downloaded one
    /// (`Staged` → `Installing` → commit).
    ///
    /// This is the crate's test seam — it is what makes the executor,
    /// commit, rollback and validation testable without a network — and it
    /// is equally usable in production by callers that received the bytes
    /// through another channel (a bundled resource, an imported file, a
    /// sync from another machine).
    #[doc(hidden)]
    pub async fn request_staged(
        &self,
        descriptor: ResourceDescriptor,
        artifacts: Vec<(String, PathBuf)>,
    ) -> Result<InstallationId, InstallError> {
        let inner = &self.inner;
        validate_descriptor(inner, &descriptor)?;
        for (artifact_id, _) in &artifacts {
            if descriptor.artifact(artifact_id).is_none() {
                return Err(InstallError::InvalidDescriptor(format!(
                    "unknown artifact '{artifact_id}'"
                )));
            }
        }
        for required in descriptor.required_artifact_ids() {
            if !artifacts.iter().any(|(id, _)| id == required) {
                return Err(InstallError::InvalidDescriptor(format!(
                    "required artifact '{required}' was not supplied"
                )));
            }
        }
        let id = match admit(inner, descriptor, RequestOptions { reinstall: true }).await? {
            Admission::Existing(id) => return Ok(id),
            Admission::Created(id) => id,
        };
        let layout = inner.layout(&id)?;
        let Some(installation) = inner.installation(&id) else {
            return Err(InstallError::NotFound(id));
        };
        for (artifact_id, source) in artifacts {
            let Some(artifact) = installation.descriptor.artifact(&artifact_id) else {
                continue;
            };
            let destination = staging::artifact_path(&layout, &artifact.file_name)?;
            fsutil::copy_path(&source, &destination).await?;
            inner.set_artifact_state(&id, &artifact_id, ArtifactDownloadState::Ready);
        }
        stage_and_run(inner, &id).await;
        Ok(id)
    }

    pub fn get(&self, id: &InstallationId) -> Option<Installation> {
        self.inner.installation(id)
    }

    /// Every known installation, non-terminal first (by request time), then
    /// terminal newest first.
    pub fn list(&self) -> Vec<Installation> {
        let mut all: Vec<Installation> = self.inner.state().installations.clone();
        all.sort_by(
            |a, b| match (a.status.is_terminal(), b.status.is_terminal()) {
                (false, true) => std::cmp::Ordering::Less,
                (true, false) => std::cmp::Ordering::Greater,
                (false, false) => a.requested_at.cmp(&b.requested_at),
                (true, true) => b
                    .finished_at
                    .unwrap_or(b.requested_at)
                    .cmp(&a.finished_at.unwrap_or(a.requested_at)),
            },
        );
        all
    }

    /// The non-terminal installation of a resource, if any.
    pub fn active_for(&self, resource_id: &str) -> Option<Installation> {
        self.inner
            .state()
            .installations
            .iter()
            .find(|i| i.descriptor.resource_id == resource_id && !i.status.is_terminal())
            .cloned()
    }

    pub fn installed(&self, resource_id: &str) -> Option<InstalledResource> {
        self.inner.state().installed_resource(resource_id).cloned()
    }

    pub fn list_installed(&self) -> Vec<InstalledResource> {
        let mut all = self.inner.state().installed.clone();
        all.sort_by(|a, b| a.resource_id.cmp(&b.resource_id));
        all
    }

    /// Register an already-present target as installed without downloading
    /// anything: runs only the descriptor's structural steps (`VerifyFile` /
    /// `VerifyDirectory`, or nothing for a custom strategy) against the
    /// final target, for resources that were installed outside the engine.
    ///
    /// Errors with `NotInstalled` when the target does not exist.
    pub async fn adopt(
        &self,
        descriptor: ResourceDescriptor,
    ) -> Result<InstalledResource, InstallError> {
        let inner = &self.inner;
        validate_descriptor(inner, &descriptor)?;
        let target = &descriptor.target;
        if !staging::kind_matches(&target.path, target.kind).await {
            return Err(InstallError::NotInstalled(descriptor.resource_id.clone()));
        }
        if let InstallationStrategy::Plan { plan } = &descriptor.strategy {
            for (index, step) in plan.steps.iter().enumerate() {
                executor::run_adoption_step(index, step, target).await?;
            }
        }
        let installation_id = InstallationId::new();
        let installed = InstalledResource {
            resource_id: descriptor.resource_id.clone(),
            display_name: descriptor.display_name.clone(),
            target: descriptor.target.clone(),
            installed_at: Utc::now(),
            installation_id: installation_id.clone(),
            metadata: descriptor.metadata.clone(),
            artifact_checksums: descriptor.declared_checksums(),
        };
        inner.record_installed(installed.clone());
        inner.persist().await;
        tracing::info!(
            resource_id = %installed.resource_id,
            installation_id = %installation_id,
            target = %installed.target.path.display(),
            "adopted an existing target"
        );
        inner.emit(InstallationEvent::Installed {
            id: installation_id,
            resource_id: installed.resource_id.clone(),
            target: installed.target.path.clone(),
        });
        Ok(installed)
    }

    /// For a legacy single-file installed resource with no recorded checksums,
    /// hash the file on disk and persist the digest under `artifact_id`.
    /// Returns `Ok(true)` if a checksum was recorded, `Ok(false)` otherwise.
    pub async fn backfill_installed_checksum(
        &self,
        resource_id: &str,
        artifact_id: &str,
    ) -> Result<bool, InstallError> {
        let Some(installed) = self.installed(resource_id) else {
            return Ok(false);
        };
        if !installed.artifact_checksums.is_empty()
            || installed.target.kind != crate::InstallTargetKind::File
        {
            return Ok(false);
        }
        let digest = fsutil::sha256_file(&installed.target.path).await?;
        let updated = {
            let mut state = self.inner.state();
            if let Some(entry) = state
                .installed
                .iter_mut()
                .find(|r| r.resource_id == resource_id)
            {
                if entry.artifact_checksums.is_empty() {
                    entry
                        .artifact_checksums
                        .insert(artifact_id.to_owned(), digest);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if updated {
            self.inner.persist().await;
        }
        Ok(updated)
    }

    /// `Failed → Staged` when every required artifact is still present and
    /// valid in staging (size/checksum re-checked), otherwise
    /// `Failed → WaitingForDownloads` re-queuing only the missing ones.
    pub async fn retry(&self, id: &InstallationId) -> Result<(), InstallError> {
        let inner = &self.inner;
        let installation = inner
            .installation(id)
            .ok_or_else(|| InstallError::NotFound(id.clone()))?;
        if installation.status != InstallationStatus::Failed {
            return Err(InstallError::IllegalState(id.clone(), installation.status));
        }
        // The failed run's executor announced `Failed` before its task
        // returned; let it release the slot rather than refusing the retry.
        inner.join_executor(id).await;
        let layout = inner.layout(&installation.id)?;
        staging::create(&layout).await?;

        let mut missing: Vec<String> = Vec::new();
        for artifact in &installation.descriptor.artifacts {
            let path = staging::artifact_path(&layout, &artifact.file_name)?;
            // Exact size, not a minimum: an artifact is the file the
            // descriptor declares, not "at least" it.
            let valid =
                fsutil::verify_artifact(&path, artifact.expected_size, artifact.checksum.as_ref())
                    .await
                    .is_ok();
            if valid {
                inner.set_artifact_state(id, &artifact.id, ArtifactDownloadState::Ready);
            } else if artifact.required {
                missing.push(artifact.id.clone());
                inner.set_artifact_state(id, &artifact.id, ArtifactDownloadState::Pending);
            }
        }

        if missing.is_empty() {
            tracing::info!(installation_id = %id, resource_id = %installation.resource_id(), "retrying from staging");
            // The executor slot is taken before `Staged` is announced, so a
            // `cancel()` racing this retry cancels a live token instead of
            // finding nothing to stop.
            let (token, generation) = inner.reserve_executor(id)?;
            inner.set_status(id, InstallationStatus::Staged, None).await;
            inner.spawn_reserved(id.clone(), token, generation);
            return Ok(());
        }
        if inner.downloads.is_none() {
            return Err(InstallError::InvalidDescriptor(format!(
                "artifacts {missing:?} are missing from staging and this manager has no download manager"
            )));
        }
        tracing::info!(installation_id = %id, artifacts = ?missing, "re-queuing the missing downloads");
        inner
            .set_status(id, InstallationStatus::WaitingForDownloads, None)
            .await;
        orchestrator::queue_downloads(inner, id, Some(&missing)).await?;
        orchestrator::advance(inner, id).await;
        Ok(())
    }

    /// Cancel pending downloads, stop the executor at the next step boundary,
    /// roll back any partial commit and delete `staging/<id>`.
    pub async fn cancel(&self, id: &InstallationId) -> Result<(), InstallError> {
        let inner = &self.inner;
        let installation = inner
            .installation(id)
            .ok_or_else(|| InstallError::NotFound(id.clone()))?;
        if installation.status.is_terminal() {
            return Err(InstallError::IllegalState(id.clone(), installation.status));
        }
        orchestrator::cancel_downloads(inner, &installation).await;
        inner.stop_executor(id).await;
        // The executor may have committed while we were asking it to stop.
        // An installed resource is on disk under its final name: stamping
        // `Cancelled` on it would make the registry lie.
        if inner
            .installation(id)
            .is_some_and(|i| i.status == InstallationStatus::Installed)
        {
            tracing::info!(
                installation_id = %id,
                "the installation completed while it was being cancelled"
            );
            return Err(InstallError::IllegalState(
                id.clone(),
                InstallationStatus::Installed,
            ));
        }
        if let Ok(layout) = inner.layout(id) {
            if let Err(err) = staging::remove(&layout).await {
                tracing::warn!(installation_id = %id, error = %err, "could not remove staging on cancel");
            }
        }
        if !inner
            .installation(id)
            .is_some_and(|i| i.status == InstallationStatus::Cancelled)
        {
            inner
                .set_status(id, InstallationStatus::Cancelled, None)
                .await;
        }
        tracing::info!(installation_id = %id, resource_id = %installation.resource_id(), "installation cancelled");
        Ok(())
    }

    /// Cancel any non-terminal installation of the resource, then delete its
    /// target and registry entry. Serialized with commit through a
    /// per-resource lock so a delete never races a commit.
    pub async fn remove_resource(&self, resource_id: &str) -> Result<(), InstallError> {
        let inner = &self.inner;
        // A `cancel()` that fails here means the installation reached a
        // terminal status on its own (typically `Installed`, having committed
        // while we asked it to stop). Either way there is nothing left to
        // cancel and the target below is what has to go.
        while let Some(active) = self.active_for(resource_id) {
            if let Err(err) = self.cancel(&active.id).await {
                tracing::debug!(
                    resource_id,
                    installation_id = %active.id,
                    error = %err,
                    "nothing left to cancel before removing the resource"
                );
                break;
            }
        }
        let lock = inner.resource_lock(resource_id);
        let _guard = lock.lock().await;

        let installed = inner
            .state()
            .installed_resource(resource_id)
            .cloned()
            .ok_or_else(|| InstallError::NotInstalled(resource_id.to_string()))?;

        // `installations.json` is data on disk: an edited (or corrupted)
        // entry must never turn `remove_resource` into "delete this arbitrary
        // path". A registry entry that no longer names something inside an
        // installation root is dropped rather than acted on.
        if let Err(err) =
            commit::ensure_target_allowed(&installed.target.path, &inner.installation_roots)
        {
            tracing::error!(
                resource_id,
                path = %installed.target.path.display(),
                error = %err,
                "refusing to delete a registered target outside every installation root; \
                 dropping the registry entry"
            );
            {
                let mut state = inner.state();
                state.installed.retain(|r| r.resource_id != resource_id);
            }
            inner.persist().await;
            return Err(err);
        }

        let mut handled = false;
        if let Some(installer) = custom_installer_of(inner, &installed) {
            handled = installer.remove(&installed).await?;
        }
        if !handled {
            fsutil::remove_path(&installed.target.path).await?;
        }
        {
            let mut state = inner.state();
            state.installed.retain(|r| r.resource_id != resource_id);
        }
        inner.persist().await;
        tracing::info!(resource_id, custom = handled, "resource removed");
        inner.emit(InstallationEvent::ResourceRemoved {
            resource_id: resource_id.to_string(),
        });
        Ok(())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<InstallationEvent> {
        self.inner.subscribe()
    }

    /// Sweep staging directories of terminal installations older than the
    /// policy's threshold, and orphan directories with no installation.
    /// Returns how many were removed.
    pub async fn cleanup_staging(&self) -> Result<usize, InstallError> {
        let inner = &self.inner;
        let cutoff = Utc::now()
            - chrono::Duration::try_seconds(inner.policy.abandoned_after_seconds as i64)
                .unwrap_or_else(chrono::Duration::zero);
        let known: HashMap<String, Installation> = inner
            .state()
            .installations
            .iter()
            .map(|i| (i.id.0.clone(), i.clone()))
            .collect();

        let mut removed = 0usize;
        for entry in fsutil::read_dir_names(&inner.staging_root).await? {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == persist::STATE_FILE
                || name.starts_with('.')
                || name.starts_with(persist::STATE_FILE)
            {
                continue;
            }
            if !tokio::fs::metadata(&entry).await.is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let sweep = match known.get(name) {
                None => true,
                Some(installation) => {
                    installation.status.is_terminal()
                        && installation
                            .finished_at
                            .unwrap_or(installation.requested_at)
                            < cutoff
                }
            };
            if sweep {
                tracing::info!(directory = %entry.display(), "sweeping abandoned staging directory");
                fsutil::remove_path(&entry).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub fn staging_root(&self) -> &Path {
        &self.inner.staging_root
    }

    /// The download manager artifacts are fetched through, when the manager
    /// was built with one (see [`InstallationManagerBuilder::downloads`]).
    pub fn downloads(&self) -> Option<&DownloadManager> {
        self.inner.downloads.as_ref()
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

/// The custom installer that produced an installed resource, if its
/// installation record is still known and used a `Custom` strategy.
fn custom_installer_of(
    inner: &Inner,
    installed: &InstalledResource,
) -> Option<Arc<dyn crate::ResourceInstaller>> {
    let name = {
        let state = inner.state();
        let installation = state.installation(&installed.installation_id)?;
        match &installation.descriptor.strategy {
            InstallationStrategy::Custom { installer, .. } => installer.clone(),
            InstallationStrategy::Plan { .. } => return None,
        }
    };
    inner.registry.installer(&name).ok()
}

/// `Ok(Some(id))`: an installation already covers the request. A read-only
/// pre-check, kept only to order the errors a caller sees; the authoritative
/// decision is [`admit`]'s, which takes it in the same critical section as
/// the insert.
fn precheck(
    inner: &Inner,
    descriptor: &ResourceDescriptor,
    options: RequestOptions,
) -> Result<Option<InstallationId>, InstallError> {
    let state = inner.state();
    if let Some(existing) = state
        .installations
        .iter()
        .find(|i| i.descriptor.resource_id == descriptor.resource_id && !i.status.is_terminal())
    {
        return Ok(Some(existing.id.clone()));
    }
    if !options.reinstall && state.installed_resource(&descriptor.resource_id).is_some() {
        return Err(InstallError::AlreadyInstalled(
            descriptor.resource_id.clone(),
        ));
    }
    Ok(None)
}

/// What [`admit`] decided.
enum Admission {
    /// An installation already covers the request; nothing was created.
    Existing(InstallationId),
    Created(InstallationId),
}

/// Announce `Staged` and start the executor, taking the executor slot first.
///
/// The reservation happens *before* the status is announced (which persists
/// and fsyncs): a `cancel()` landing in that window then cancels a token the
/// executor is guaranteed to observe, instead of finding no task, marking the
/// installation `Cancelled`, and watching it install anyway.
async fn stage_and_run(inner: &Arc<Inner>, id: &InstallationId) {
    let (token, generation) = match inner.reserve_executor(id) {
        Ok(reserved) => reserved,
        Err(err) => {
            // Never leave the record parked in `Planning` with no terminal
            // status and no event: a lost slot is a failure the caller can
            // `retry` (the staged artifacts are kept).
            tracing::warn!(installation_id = %id, error = %err, "no executor slot available");
            let error = InstallationError {
                stage: InstallationStatus::Planning,
                message: format!("no executor slot available: {err}"),
                retryable_from_staging: true,
            };
            inner
                .set_status(id, InstallationStatus::Failed, Some(error))
                .await;
            return;
        }
    };
    inner.set_status(id, InstallationStatus::Staged, None).await;
    inner.spawn_reserved(id.clone(), token, generation);
}

/// Admit a request: decide *and* create the installation record under a
/// single state lock, then create its staging directories.
///
/// Deciding and inserting have to be one critical section. Two concurrent
/// `request()` calls for the same resource used to both find "no active
/// installation", both create one, and install the same resource twice into
/// the same target.
async fn admit(
    inner: &Arc<Inner>,
    descriptor: ResourceDescriptor,
    options: RequestOptions,
) -> Result<Admission, InstallError> {
    let resource_id = descriptor.resource_id.clone();
    let id = InstallationId::new();

    {
        let mut state = inner.state();
        if let Some(existing) = state
            .installations
            .iter()
            .find(|i| i.descriptor.resource_id == resource_id && !i.status.is_terminal())
        {
            return Ok(Admission::Existing(existing.id.clone()));
        }
        if !options.reinstall && state.installed_resource(&resource_id).is_some() {
            return Err(InstallError::AlreadyInstalled(resource_id));
        }
        let downloads = descriptor
            .artifacts
            .iter()
            .map(|a| ArtifactDownload {
                artifact_id: a.id.clone(),
                download_id: None,
                state: ArtifactDownloadState::Pending,
            })
            .collect();
        state.installations.push(Installation {
            id: id.clone(),
            descriptor,
            status: InstallationStatus::Planning,
            progress: None,
            downloads,
            error: None,
            requested_at: Utc::now(),
            started_at: None,
            finished_at: None,
        });
    }

    // Staging is created after the record exists, so the slot is already
    // claimed; a failure here rolls the record back rather than leaving a
    // ghost installation nobody can drive.
    let created = async {
        let layout = inner.layout(&id)?;
        staging::create(&layout).await
    }
    .await;
    if let Err(err) = created {
        let mut state = inner.state();
        state.installations.retain(|i| i.id != id);
        return Err(err);
    }

    inner.persist().await;
    tracing::info!(installation_id = %id, resource_id = %resource_id, "installation requested");
    inner.emit(InstallationEvent::Requested {
        id: id.clone(),
        resource_id: resource_id.clone(),
    });
    inner.emit(InstallationEvent::StatusChanged {
        id: id.clone(),
        resource_id,
        status: InstallationStatus::Planning,
        progress: None,
    });
    Ok(Admission::Created(id))
}

/// Everything that can be checked before a single byte moves.
pub(crate) fn validate_descriptor(
    inner: &Inner,
    descriptor: &ResourceDescriptor,
) -> Result<(), InstallError> {
    let invalid = |message: String| Err(InstallError::InvalidDescriptor(message));
    if descriptor.resource_id.trim().is_empty() {
        return invalid("resource_id is empty".into());
    }

    let mut seen: Vec<&str> = Vec::new();
    for artifact in &descriptor.artifacts {
        if artifact.id.trim().is_empty() {
            return invalid("an artifact has an empty id".into());
        }
        if seen.contains(&artifact.id.as_str()) {
            return invalid(format!("duplicate artifact id '{}'", artifact.id));
        }
        seen.push(&artifact.id);
        if artifact.url.trim().is_empty() {
            return invalid(format!("artifact '{}' has no url", artifact.id));
        }
        let probe = paths::resolve_within(Path::new("/staging/artifacts"), &artifact.file_name)
            .map_err(|_| {
                InstallError::InvalidDescriptor(format!(
                    "artifact '{}': file_name '{}' escapes the staging directory",
                    artifact.id, artifact.file_name
                ))
            })?;
        if probe == Path::new("/staging/artifacts") {
            return invalid(format!("artifact '{}' has an empty file_name", artifact.id));
        }
    }

    staging::target_basename(&descriptor.target)?;
    // Lexical containment *and* the symlink guard: the deepest ancestor of
    // the target that already exists must still canonicalize inside a root,
    // so a symlinked model directory cannot host an install.
    if !paths::is_within_any_canonical(&descriptor.target.path, &inner.installation_roots) {
        return invalid(format!(
            "target '{}' is outside every installation root",
            descriptor.target.path.display()
        ));
    }

    match &descriptor.strategy {
        InstallationStrategy::Custom { installer, .. } => {
            if !inner.registry.has_installer(installer) {
                return Err(InstallError::UnknownInstaller(installer.clone()));
            }
        }
        InstallationStrategy::Plan { plan } => {
            for step in &plan.steps {
                validate_step(inner, descriptor, step)?;
            }
        }
    }
    Ok(())
}

fn validate_step(
    inner: &Inner,
    descriptor: &ResourceDescriptor,
    step: &InstallStep,
) -> Result<(), InstallError> {
    if let InstallStep::Validate { validator, .. } = step {
        if !inner.registry.has_validator(validator) {
            return Err(InstallError::UnknownValidator(validator.clone()));
        }
    }
    for reference in executor::step_path_refs(step) {
        executor::validate_path_ref(descriptor, reference)?;
    }
    Ok(())
}

#[cfg(test)]
mod checksum_tests {
    use super::*;
    use crate::{ArtifactDescriptor, Checksum, InstallPlan, InstallTarget, PathRef};

    #[tokio::test]
    async fn adopt_persists_declared_checksums_across_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let root = tmp.path().join("models");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("m.gguf");
        let content = b"hello";
        std::fs::write(&file, content).unwrap();
        // sha256("hello")
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let checksum = Checksum::sha256(&digest.to_uppercase()).unwrap();

        let descriptor = ResourceDescriptor {
            resource_id: "res-1".into(),
            display_name: "Model 1".into(),
            artifacts: vec![ArtifactDescriptor::new(
                "model",
                "https://example.com/m.gguf",
                "m.gguf",
            )
            .with_checksum(checksum.clone())],
            target: InstallTarget::file(&file),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![InstallStep::VerifyFile {
                    path: PathRef::target_root(),
                    min_size: Some(content.len() as u64),
                    checksum: Some(checksum),
                }]),
            },
            metadata: serde_json::Value::Null,
        };

        let mgr = InstallationManager::builder()
            .staging_root(&staging)
            .installation_root(&root)
            .build()
            .await
            .unwrap();
        let adopted = mgr.adopt(descriptor).await.unwrap();
        assert_eq!(
            adopted.artifact_checksums.get("model").map(String::as_str),
            Some(digest)
        );

        let reloaded = InstallationManager::builder()
            .staging_root(&staging)
            .installation_root(&root)
            .build()
            .await
            .unwrap();
        let persisted = reloaded.installed("res-1").unwrap();
        assert_eq!(
            persisted
                .artifact_checksums
                .get("model")
                .map(String::as_str),
            Some(digest)
        );
    }

    #[tokio::test]
    async fn backfill_records_actual_digest_once_and_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let root = tmp.path().join("models");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("legacy.gguf");
        std::fs::write(&file, b"hello").unwrap();
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

        let mgr = InstallationManager::builder()
            .staging_root(&staging)
            .installation_root(&root)
            .build()
            .await
            .unwrap();
        mgr.inner.record_installed(InstalledResource {
            resource_id: "legacy-1".into(),
            display_name: "Legacy".into(),
            target: InstallTarget::file(&file),
            installed_at: Utc::now(),
            installation_id: InstallationId::new(),
            metadata: serde_json::Value::Null,
            artifact_checksums: Default::default(),
        });
        mgr.inner.persist().await;

        assert!(mgr
            .backfill_installed_checksum("legacy-1", "model")
            .await
            .unwrap());
        assert!(!mgr
            .backfill_installed_checksum("legacy-1", "model")
            .await
            .unwrap());

        let reloaded = InstallationManager::builder()
            .staging_root(&staging)
            .installation_root(&root)
            .build()
            .await
            .unwrap();
        assert_eq!(
            reloaded
                .installed("legacy-1")
                .unwrap()
                .artifact_checksums
                .get("model")
                .map(String::as_str),
            Some(digest)
        );
    }
}
