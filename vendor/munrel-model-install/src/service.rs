// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! [`ModelService`] — the one handle an app holds for everything model-shaped.
//!
//! It owns no state machine of its own. Downloads belong to
//! `munrel-download`, installation belongs to `munrel-install`, and loading
//! belongs to the app's runtime. What this service adds is (1) a registry of
//! descriptors so a model id can be turned into a resource, (2) the
//! *projection* of those three truths into the single [`ModelState`] a UI row
//! renders, and (3) companions: the VAD, the diarizer and the CoreML encoder
//! that must follow a model onto disk without ever being offered as choices.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use munrel_download::{DownloadId, DownloadItem, DownloadManager, DownloadStatus};
use munrel_install::{
    Installation, InstallationEvent, InstallationId, InstallationManager, InstallationStatus,
    InstalledResource, RequestOptions,
};
use munrel_models::{
    DownloadSummary, ModelDescriptor, ModelInstallState, ModelKind, ModelState, RuntimeStatus,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::error::ModelError;
use crate::legacy::legacy_presence;
use crate::roots::ModelRoots;

/// Capacity of the model event channel. Generous: a catalog refresh
/// re-projects every row at once.
const EVENT_CAPACITY: usize = 1024;

/// What the service broadcasts. One variant on purpose: every change — a byte
/// downloaded, a step completed, a runtime load — is expressed as the new
/// state of a model, so a consumer never has to fold events itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelEvent {
    StateChanged { model_id: String, state: ModelState },
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

struct RegistryEntry {
    descriptor: ModelDescriptor,
    /// Registered by hand (`upsert`) rather than by a catalog refresh, so a
    /// refresh of its kind must not evict it. This is what keeps the built-in
    /// VAD alive across an STT catalog reload.
    pinned: bool,
}

/// Descriptors by model id.
#[derive(Default)]
pub struct ModelRegistry {
    entries: RwLock<HashMap<String, RegistryEntry>>,
}

impl ModelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace every catalog-sourced descriptor of one kind. Descriptors
    /// added with [`Self::upsert`] survive — including when the catalog ships
    /// a row with the same id.
    ///
    /// A catalog row that names a pinned id *updates* it (the row is the
    /// fresher description of the same model) but does not un-pin it. Losing
    /// the pin used to be silent and delayed: the entry survived that refresh
    /// and disappeared at the next one, whenever the catalog came back empty
    /// — an offline start, a gateway hiccup — taking the built-in VAD or
    /// diarizer with it.
    pub fn replace_catalog(&self, kind: ModelKind, descriptors: Vec<ModelDescriptor>) {
        let mut entries = self.write();
        entries.retain(|_, entry| entry.pinned || entry.descriptor.kind != kind);
        for descriptor in descriptors {
            let pinned = entries.get(&descriptor.id).is_some_and(|e| e.pinned);
            entries.insert(descriptor.id.clone(), RegistryEntry { descriptor, pinned });
        }
    }

    /// Add or replace one descriptor and protect it from catalog refreshes.
    pub fn upsert(&self, descriptor: ModelDescriptor) {
        self.write().insert(
            descriptor.id.clone(),
            RegistryEntry {
                descriptor,
                pinned: true,
            },
        );
    }

    pub fn get(&self, id: &str) -> Option<ModelDescriptor> {
        self.read().get(id).map(|e| e.descriptor.clone())
    }

    pub fn list(&self, kind: ModelKind) -> Vec<ModelDescriptor> {
        let mut out: Vec<ModelDescriptor> = self
            .read()
            .values()
            .filter(|e| e.descriptor.kind == kind)
            .map(|e| e.descriptor.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn all(&self) -> Vec<ModelDescriptor> {
        let mut out: Vec<ModelDescriptor> =
            self.read().values().map(|e| e.descriptor.clone()).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The descriptor the installation layer knows under this resource id.
    pub fn by_resource_id(&self, resource_id: &str) -> Option<ModelDescriptor> {
        self.read()
            .values()
            .find(|e| e.descriptor.resource.resource_id == resource_id)
            .map(|e| e.descriptor.clone())
    }

    /// Every descriptor installing to this exact path, ordered by id. More
    /// than one is legitimate: a `Diarization` catalog row and the built-in
    /// diarizer are two ids for one file on disk.
    pub fn by_target(&self, path: &Path) -> Vec<ModelDescriptor> {
        let mut out: Vec<ModelDescriptor> = self
            .read()
            .values()
            .filter(|e| e.descriptor.resource.target.path == path)
            .map(|e| e.descriptor.clone())
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Whether this descriptor was registered by hand rather than by a catalog
    /// refresh — i.e. whether it is a built-in fallback.
    pub fn is_pinned(&self, id: &str) -> bool {
        self.read().get(id).is_some_and(|e| e.pinned)
    }

    /// Model ids whose state depends on this resource: the resource's own
    /// descriptor, plus every model listing it as a companion.
    fn dependents_of(&self, resource_id: &str) -> Vec<String> {
        self.read()
            .values()
            .filter(|e| {
                e.descriptor.resource.resource_id == resource_id
                    || e.descriptor.id == resource_id
                    || e.descriptor
                        .companion_ids
                        .iter()
                        .any(|id| id == resource_id)
            })
            .map(|e| e.descriptor.id.clone())
            .collect()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, RegistryEntry>> {
        // A poisoned registry is still a perfectly readable map: a panic in a
        // reader must not take model listing down with it.
        self.entries.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, RegistryEntry>> {
        self.entries.write().unwrap_or_else(|e| e.into_inner())
    }
}

// ---------------------------------------------------------------------------
// The pure projection
// ---------------------------------------------------------------------------

/// Whether an installed resource is still on disk.
fn still_on_disk(resource: &InstalledResource, descriptor: Option<&ModelDescriptor>) -> bool {
    let root = &resource.target.path;
    if !root.exists() {
        return false;
    }
    let Some(descriptor) = descriptor.filter(|d| d.resource.target.path == *root) else {
        return true;
    };
    planned_target_files(descriptor)
        .iter()
        .all(|relative| root.join(relative).exists())
}

/// Target-relative paths a plan leaves behind: every `Move`/`Copy` into the
/// target, minus anything a later step moves away or deletes.
fn planned_target_files(descriptor: &ModelDescriptor) -> Vec<String> {
    use munrel_install::{InstallStep, InstallationStrategy, PathRef};
    let InstallationStrategy::Plan { plan } = &descriptor.resource.strategy else {
        return Vec::new();
    };
    let mut files: Vec<String> = Vec::new();
    for step in &plan.steps {
        match step {
            InstallStep::Move { from, to } | InstallStep::Copy { from, to } => {
                if matches!(step, InstallStep::Move { .. }) {
                    if let PathRef::Target { path } = from {
                        files.retain(|file| file != path);
                    }
                }
                if let PathRef::Target { path } = to {
                    if !path.is_empty() && !files.contains(path) {
                        files.push(path.clone());
                    }
                }
            }
            InstallStep::Delete {
                path: PathRef::Target { path },
            } => {
                files.retain(|file| file != path);
            }
            _ => {}
        }
    }
    files
}

/// Fold the installed registry, the current installation and the download
/// queue into one [`ModelState`].
///
/// Deliberately a free function over plain data: this is the logic worth
/// testing, and it must be testable without a download manager, an
/// installation manager or a filesystem.
pub fn project_state(
    model_id: &str,
    installed: Option<&InstalledResource>,
    installation: Option<&Installation>,
    downloads: &[DownloadItem],
    runtime: RuntimeStatus,
    target_exists: bool,
) -> ModelState {
    let active = installation.filter(|i| !i.status.is_terminal());

    let install_state = if let Some(active) = active {
        ModelInstallState::Installation {
            status: active.status,
            progress: active.progress.clone(),
        }
    } else if installed.is_some() {
        // The registry says installed; the disk has the last word. A target
        // deleted behind our back used to render as a working model until the
        // engine failed to load it.
        if target_exists {
            ModelInstallState::Installed
        } else {
            ModelInstallState::Corrupted
        }
    } else if let Some(failed) = installation.filter(|i| i.status == InstallationStatus::Failed) {
        ModelInstallState::Installation {
            status: failed.status,
            progress: failed.progress.clone(),
        }
    } else {
        ModelInstallState::NotInstalled
    };

    let download = active.and_then(|installation| summarize_downloads(&installation.id, downloads));

    ModelState {
        model_id: model_id.to_string(),
        download,
        installation: install_state,
        runtime,
        installation_id: installation.map(|i| i.id.clone()),
        error: installation
            .and_then(|i| i.error.as_ref())
            .map(|e| e.message.clone()),
    }
}

/// Collapse every download job of one installation into a single bar.
fn summarize_downloads(
    installation_id: &InstallationId,
    downloads: &[DownloadItem],
) -> Option<DownloadSummary> {
    let items: Vec<&DownloadItem> = downloads
        .iter()
        .filter(|item| belongs_to(item, installation_id))
        .collect();
    if items.is_empty() {
        return None;
    }

    let bytes_received = items.iter().map(|i| i.progress.bytes_received).sum();
    // Partial totals are worse than none: a bar computed against half the
    // artifacts jumps backwards the moment the other half announces its size.
    let total_bytes = items
        .iter()
        .map(|i| i.progress.total_bytes.or(i.expected_size))
        .try_fold(0u64, |acc, total| total.map(|t| acc + t));
    let speed_bps = items.iter().filter_map(|i| i.progress.speed_bps).max();
    let eta_seconds = items.iter().filter_map(|i| i.progress.eta_seconds).max();

    let status = if items.iter().any(|i| i.status.is_active()) {
        DownloadStatus::Downloading
    } else if let Some(pending) = items.iter().find(|i| !i.status.is_terminal()) {
        pending.status
    } else if items.iter().any(|i| i.status == DownloadStatus::Failed) {
        DownloadStatus::Failed
    } else if items.iter().any(|i| i.status == DownloadStatus::Cancelled) {
        DownloadStatus::Cancelled
    } else {
        DownloadStatus::Completed
    };

    Some(DownloadSummary {
        status,
        bytes_received,
        total_bytes,
        speed_bps,
        eta_seconds,
    })
}

fn belongs_to(item: &DownloadItem, installation_id: &InstallationId) -> bool {
    item.metadata
        .get("installationId")
        .and_then(|value| value.as_str())
        == Some(installation_id.as_str())
}

// ---------------------------------------------------------------------------
// ModelService
// ---------------------------------------------------------------------------

struct ServiceInner {
    downloads: DownloadManager,
    installations: InstallationManager,
    roots: ModelRoots,
    registry: ModelRegistry,
    runtime: RwLock<HashMap<String, RuntimeStatus>>,
    /// Models whose on-disk file failed adoption due to a checksum mismatch.
    outdated_unadopted: RwLock<std::collections::HashSet<String>>,
    events: broadcast::Sender<ModelEvent>,
}

/// Clone-able handle. Register it as Tauri managed state and hand clones to
/// background tasks freely.
#[derive(Clone)]
pub struct ModelService {
    inner: Arc<ServiceInner>,
}

#[derive(Default)]
pub struct ModelServiceBuilder {
    downloads: Option<DownloadManager>,
    installations: Option<InstallationManager>,
    roots: Option<ModelRoots>,
}

impl ModelServiceBuilder {
    pub fn downloads(mut self, downloads: DownloadManager) -> Self {
        self.downloads = Some(downloads);
        self
    }

    pub fn installations(mut self, installations: InstallationManager) -> Self {
        self.installations = Some(installations);
        self
    }

    /// Defaults to `~/.munrel/models`.
    pub fn roots(mut self, roots: ModelRoots) -> Self {
        self.roots = Some(roots);
        self
    }

    /// Assemble the service and start re-projecting model states from the two
    /// managers' event streams.
    ///
    /// Call it from inside a Tokio runtime: without one, the projection task
    /// is skipped and states are only recomputed on demand.
    pub fn build(self) -> Result<ModelService, ModelError> {
        let downloads = self
            .downloads
            .ok_or(ModelError::MissingDependency("a DownloadManager"))?;
        let installations = self
            .installations
            .ok_or(ModelError::MissingDependency("an InstallationManager"))?;
        let (events, _) = broadcast::channel(EVENT_CAPACITY);

        let service = ModelService {
            inner: Arc::new(ServiceInner {
                downloads,
                installations,
                roots: self.roots.unwrap_or_default(),
                registry: ModelRegistry::new(),
                runtime: RwLock::new(HashMap::new()),
                outdated_unadopted: RwLock::new(std::collections::HashSet::new()),
                events,
            }),
        };
        service.spawn_projection();
        Ok(service)
    }
}

impl ModelService {
    pub fn builder() -> ModelServiceBuilder {
        ModelServiceBuilder::default()
    }

    pub fn registry(&self) -> &ModelRegistry {
        &self.inner.registry
    }

    pub fn downloads(&self) -> &DownloadManager {
        &self.inner.downloads
    }

    pub fn installations(&self) -> &InstallationManager {
        &self.inner.installations
    }

    pub fn roots(&self) -> &ModelRoots {
        &self.inner.roots
    }

    /// Replace the descriptors of one kind after a catalog refresh, then
    /// re-project every affected row.
    pub fn replace_catalog(&self, kind: ModelKind, descriptors: Vec<ModelDescriptor>) {
        self.inner.registry.replace_catalog(kind, descriptors);
        self.reproject_all();
    }

    /// Register (or update) one descriptor — built-ins and
    /// anything else that is not a catalog row.
    pub fn upsert_descriptor(&self, descriptor: ModelDescriptor) {
        let model_id = descriptor.id.clone();
        self.inner.registry.upsert(descriptor);
        self.emit_state(&model_id);
    }

    pub fn descriptor(&self, model_id: &str) -> Option<ModelDescriptor> {
        self.inner.registry.get(model_id)
    }

    // -- lifecycle ---------------------------------------------------------

    /// Request the model, then its companions.
    ///
    /// Companions are requested *after* the model — in a detached task, with
    /// their failures logged and swallowed. A missing CoreML encoder makes
    /// Whisper slower, not broken; failing the whole install over it would turn
    /// an optional file into a hard error.
    pub async fn install_model(&self, model_id: &str) -> Result<InstallationId, ModelError> {
        self.install_model_with(model_id, false).await
    }

    pub async fn install_model_with(
        &self,
        model_id: &str,
        reinstall: bool,
    ) -> Result<InstallationId, ModelError> {
        let descriptor = self
            .inner
            .registry
            .get(model_id)
            .ok_or_else(|| ModelError::UnknownModel(model_id.to_string()))?;
        // A registry entry whose files are gone is not "already installed":
        // downloading it again is the only way out, so it must not be refused.
        let reinstall = reinstall
            || matches!(
                self.state_of(model_id).installation,
                ModelInstallState::Corrupted
            );
        self.inner
            .outdated_unadopted
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(model_id);
        let installation_id = self
            .inner
            .installations
            .request_with(descriptor.resource.clone(), RequestOptions { reinstall })
            .await?;
        self.spawn_companions(&descriptor);
        self.emit_state(model_id);
        Ok(installation_id)
    }

    /// Delete the model's target. Companions are shared between models and
    /// are deliberately left alone.
    pub async fn remove_model(&self, model_id: &str) -> Result<(), ModelError> {
        let resource_id = self.resource_id_of(model_id);
        self.inner
            .outdated_unadopted
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(model_id);
        self.inner
            .installations
            .remove_resource(&resource_id)
            .await?;
        self.emit_state(model_id);
        Ok(())
    }

    pub async fn retry_installation(
        &self,
        installation_id: &InstallationId,
    ) -> Result<(), ModelError> {
        self.inner.installations.retry(installation_id).await?;
        Ok(())
    }

    pub async fn cancel_installation(
        &self,
        installation_id: &InstallationId,
    ) -> Result<(), ModelError> {
        self.inner.installations.cancel(installation_id).await?;
        Ok(())
    }

    // -- state -------------------------------------------------------------

    pub fn state_of(&self, model_id: &str) -> ModelState {
        let descriptor = self.inner.registry.get(model_id);
        let resource_id = descriptor
            .as_ref()
            .map(|d| d.resource.resource_id.clone())
            .unwrap_or_else(|| model_id.to_string());

        // Two ids can name one file on disk (a `Diarization` catalog row and
        // the built-in diarizer): a model installed under the other id is
        // installed, full stop.
        let installed = self
            .inner
            .installations
            .installed(&resource_id)
            .or_else(|| {
                descriptor
                    .as_ref()
                    .and_then(|d| self.installed_by_target(&d.resource.target.path))
            });
        // `list()` yields non-terminal installations first, then terminal ones
        // newest first — so the first match is the one worth reporting.
        let installation = self
            .inner
            .installations
            .list()
            .into_iter()
            .find(|installation| installation.resource_id() == resource_id);
        let target_exists = installed
            .as_ref()
            .map(|resource| still_on_disk(resource, descriptor.as_ref()))
            .unwrap_or(false);

        project_state(
            model_id,
            installed.as_ref(),
            installation.as_ref(),
            &self.inner.downloads.list(),
            self.runtime_status(model_id),
            target_exists,
        )
    }

    pub fn states(&self) -> Vec<ModelState> {
        self.inner
            .registry
            .all()
            .into_iter()
            .map(|descriptor| self.state_of(&descriptor.id))
            .collect()
    }

    /// Where the runtime should load this model from: the installed target,
    /// plus the descriptor's `runtime.entry` for nested bundles.
    pub fn installed_path(&self, model_id: &str) -> Option<PathBuf> {
        let descriptor = self.inner.registry.get(model_id);
        let resource_id = descriptor
            .as_ref()
            .map(|d| d.resource.resource_id.clone())
            .unwrap_or_else(|| model_id.to_string());
        let installed = self.inner.installations.installed(&resource_id)?;
        Some(match descriptor.and_then(|d| d.runtime.entry) {
            Some(entry) => installed.target.path.join(entry),
            None => installed.target.path,
        })
    }

    /// The installed resource occupying this exact path, whatever id it was
    /// installed under.
    pub fn installed_by_target(&self, path: &Path) -> Option<InstalledResource> {
        self.inner
            .installations
            .list_installed()
            .into_iter()
            .find(|resource| resource.target.path == path)
    }

    pub fn set_runtime_status(&self, model_id: &str, status: RuntimeStatus) {
        {
            let mut runtime = self
                .inner
                .runtime
                .write()
                .unwrap_or_else(|e| e.into_inner());
            runtime.insert(model_id.to_string(), status);
        }
        self.emit_state(model_id);
    }

    pub fn runtime_status(&self, model_id: &str) -> RuntimeStatus {
        self.inner
            .runtime
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(model_id)
            .copied()
            .unwrap_or_default()
    }

    // -- adoption ----------------------------------------------------------

    /// Register an already-present target as installed — but only when the
    /// legacy presence check passes. Adoption is not a "trust whatever is on
    /// disk" switch.
    pub async fn adopt_existing(
        &self,
        descriptor: &ModelDescriptor,
    ) -> Result<Option<InstalledResource>, ModelError> {
        if !legacy_presence(descriptor) {
            return Ok(None);
        }
        let adopted = self
            .inner
            .installations
            .adopt(descriptor.resource.clone())
            .await?;
        self.emit_state(&descriptor.id);
        Ok(Some(adopted))
    }

    /// True when the installed copy of `model_id` does not match the
    /// descriptor's currently declared SHA-256 checksum(s).
    pub fn has_update(&self, model_id: &str) -> bool {
        if self
            .inner
            .outdated_unadopted
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(model_id)
        {
            return true;
        }
        let Some(descriptor) = self.inner.registry.get(model_id) else {
            return false;
        };
        let Some(installed) = self
            .inner
            .installations
            .installed(&descriptor.resource.resource_id)
            .or_else(|| self.installed_by_target(&descriptor.resource.target.path))
        else {
            return false;
        };
        if installed.artifact_checksums.is_empty() {
            return false;
        }
        descriptor
            .resource
            .declared_checksums()
            .iter()
            .any(|(artifact_id, expected)| {
                installed
                    .artifact_checksums
                    .get(artifact_id)
                    .is_some_and(|actual| !actual.eq_ignore_ascii_case(expected))
            })
    }

    /// For legacy single-file installed models whose record lacks stored
    /// checksums, hash the file on disk once and persist its digest so
    /// [`Self::has_update`] can compare it against the catalog.
    pub async fn verify_installed_checksums(&self) -> usize {
        let mut updated = 0;
        for descriptor in self.inner.registry.all() {
            if descriptor.resource.target.kind != munrel_install::InstallTargetKind::File
                || descriptor.resource.artifacts.len() != 1
                || descriptor.resource.artifacts[0].checksum.is_none()
            {
                continue;
            }
            let Some(installed) = self
                .inner
                .installations
                .installed(&descriptor.resource.resource_id)
            else {
                continue;
            };
            if !installed.artifact_checksums.is_empty() || !installed.target.path.is_file() {
                continue;
            }
            match self
                .inner
                .installations
                .backfill_installed_checksum(
                    &installed.resource_id,
                    &descriptor.resource.artifacts[0].id,
                )
                .await
            {
                Ok(true) => {
                    updated += 1;
                    self.emit_state(&descriptor.id);
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    model = %descriptor.id,
                    %error,
                    "could not verify checksum of an installed model"
                ),
            }
        }
        updated
    }

    /// Adopt every registered model whose files are already on disk and that
    /// the installed registry does not know yet. Idempotent: a second call
    /// adopts nothing. Failures are logged, never propagated — one
    /// unadoptable model must not abort adopting the others.
    pub async fn adopt_all_present(&self) -> usize {
        let mut adopted = 0;
        for descriptor in self.inner.registry.all() {
            if self
                .inner
                .installations
                .installed(&descriptor.resource.resource_id)
                .is_some()
            {
                continue;
            }
            match self.adopt_existing(&descriptor).await {
                Ok(Some(_)) => {
                    self.inner
                        .outdated_unadopted
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&descriptor.id);
                    adopted += 1;
                }
                Ok(None) => {}
                Err(error) => {
                    if error.to_string().contains("sha256") {
                        self.inner
                            .outdated_unadopted
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(descriptor.id.clone());
                        self.emit_state(&descriptor.id);
                    }
                    tracing::warn!(
                        model = %descriptor.id,
                        %error,
                        "could not adopt an existing model installation"
                    );
                }
            }
        }
        adopted
    }

    // -- companions --------------------------------------------------------

    /// Return the installed target of a resource, installing it and waiting
    /// if necessary. This is what an engine calls for its VAD or diarizer.
    /// Re-run the descriptor's verification steps even for files already on
    /// disk. Repair a corrupt/missing companion through the same transactional
    /// installer, and wait for its terminal result, not just queue admission.
    pub async fn ensure_verified(&self, id: &str) -> Result<PathBuf, ModelError> {
        let descriptor = self
            .descriptor(id)
            .ok_or_else(|| ModelError::UnknownModel(id.to_string()))?;
        if descriptor.resource.target.path.exists() {
            if let Ok(installed) = self
                .inner
                .installations
                .adopt(descriptor.resource.clone())
                .await
            {
                return Ok(installed.target.path);
            }
        }
        let mut events = self.inner.installations.subscribe();
        let resource = descriptor.resource;
        let (mut installation_id, joined_existing) =
            match self.inner.installations.active_for(&resource.resource_id) {
                Some(active) => (active.id, true),
                None => (
                    self.inner
                        .installations
                        .request_with(resource.clone(), RequestOptions { reinstall: true })
                        .await?,
                    false,
                ),
            };
        let mut must_verify_joined_result = joined_existing;
        loop {
            if let Some(outcome) = self.terminal_outcome(&installation_id) {
                let path = outcome?;
                if !must_verify_joined_result {
                    return Ok(path);
                }
                // The active installation may have been admitted from an
                // older catalog descriptor before this caller snapshotted a
                // new checksum. Never treat its terminal event as proof for
                // the current descriptor.
                if let Ok(installed) = self.inner.installations.adopt(resource.clone()).await {
                    return Ok(installed.target.path);
                }
                // One bounded repair using the snapshot above. Its own install
                // plan verifies size/checksum, so no second post-check or retry
                // loop is needed.
                installation_id = self
                    .inner
                    .installations
                    .request_with(resource.clone(), RequestOptions { reinstall: true })
                    .await?;
                must_verify_joined_result = false;
            }
            // Poll as well: subscribing before admission covers fast completion;
            // the timer also covers a missed/lagged event without hanging setup.
            tokio::select! {
                event = events.recv() => if matches!(event, Err(broadcast::error::RecvError::Closed)) {
                    return Err(ModelError::EventStreamClosed);
                },
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {},
            }
        }
    }

    pub async fn ensure_installed(&self, id: &str) -> Result<PathBuf, ModelError> {
        let descriptor = self
            .inner
            .registry
            .get(id)
            .or_else(|| self.inner.registry.by_resource_id(id));
        let resource_id = descriptor
            .as_ref()
            .map(|d| d.resource.resource_id.clone())
            .unwrap_or_else(|| id.to_string());

        if let Some(path) = self.existing_target(&resource_id, descriptor.as_ref()) {
            return Ok(path);
        }

        // Subscribe BEFORE requesting: an installation that reuses staged
        // artifacts can finish before the first `recv()`.
        let mut events = self.inner.installations.subscribe();

        let installation_id = match self.inner.installations.active_for(&resource_id) {
            Some(active) => active.id,
            None => {
                let descriptor =
                    descriptor.ok_or_else(|| ModelError::UnknownModel(id.to_string()))?;
                self.inner
                    .installations
                    .request(descriptor.resource.clone())
                    .await?
            }
        };

        loop {
            match events.recv().await {
                Ok(InstallationEvent::Installed {
                    id: done, target, ..
                }) if done == installation_id => return Ok(target),
                Ok(InstallationEvent::Failed {
                    id: done, error, ..
                }) if done == installation_id => {
                    return Err(ModelError::InstallationFailed(error.message))
                }
                Ok(InstallationEvent::Cancelled { id: done, .. }) if done == installation_id => {
                    return Err(ModelError::InstallationCancelled)
                }
                Ok(_) => continue,
                // Dropped events may have included ours: fall back to polling
                // the installation itself before waiting again.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(resolved) = self.terminal_outcome(&installation_id) {
                        return resolved;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(ModelError::EventStreamClosed)
                }
            }
        }
    }

    /// Same as [`Self::ensure_installed`], but addressed by the file the
    /// runtime is about to open rather than by a model id.
    ///
    /// Companions are catalog rows now, so their ids are whatever the gateway
    /// carries — a runtime cannot name them. What it CAN name is the path it
    /// loads from, and the descriptors are the map from that path back to a
    /// resource. When several claim it, the catalog row wins over a pinned
    /// built-in: the built-in exists to keep the app working offline, not to
    /// override what the gateway publishes.
    pub async fn ensure_installed_at(&self, target: &Path) -> Result<PathBuf, ModelError> {
        if let Some(resource) = self.installed_by_target(target) {
            if resource.target.path.exists() {
                return Ok(resource.target.path);
            }
        }
        let candidates = self.inner.registry.by_target(target);
        let chosen = candidates
            .iter()
            .find(|descriptor| !self.inner.registry.is_pinned(&descriptor.id))
            .or_else(|| candidates.first())
            .ok_or_else(|| ModelError::UnknownModel(target.display().to_string()))?;
        self.ensure_installed(&chosen.id.clone()).await
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ModelEvent> {
        self.inner.events.subscribe()
    }

    // -- internals ---------------------------------------------------------

    fn resource_id_of(&self, model_id: &str) -> String {
        self.inner
            .registry
            .get(model_id)
            .map(|d| d.resource.resource_id)
            .unwrap_or_else(|| model_id.to_string())
    }

    /// An installed target for this resource — or for any other registry
    /// entry that installs to the same path, which is how a `Diarization`
    /// catalog row and the built-in diarizer satisfy each other.
    fn existing_target(
        &self,
        resource_id: &str,
        descriptor: Option<&ModelDescriptor>,
    ) -> Option<PathBuf> {
        if let Some(resource) = self.inner.installations.installed(resource_id) {
            if resource.target.path.exists() {
                return Some(resource.target.path);
            }
        }
        let path = descriptor?.resource.target.path.clone();
        let other = self.installed_by_target(&path)?;
        other.target.path.exists().then_some(other.target.path)
    }

    fn terminal_outcome(
        &self,
        installation_id: &InstallationId,
    ) -> Option<Result<PathBuf, ModelError>> {
        let installation = self.inner.installations.get(installation_id)?;
        match installation.status {
            InstallationStatus::Installed => Some(Ok(installation.descriptor.target.path.clone())),
            InstallationStatus::Failed => Some(Err(ModelError::InstallationFailed(
                installation
                    .error
                    .map(|e| e.message)
                    .unwrap_or_else(|| "installation failed".to_string()),
            ))),
            InstallationStatus::Cancelled => Some(Err(ModelError::InstallationCancelled)),
            _ => None,
        }
    }

    fn spawn_companions(&self, descriptor: &ModelDescriptor) {
        if descriptor.companion_ids.is_empty() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let service = self.clone();
        let model_id = descriptor.id.clone();
        let companions = descriptor.companion_ids.clone();
        tokio::spawn(async move {
            for companion in companions {
                if let Err(error) = service.ensure_installed(&companion).await {
                    tracing::warn!(
                        model = %model_id,
                        companion = %companion,
                        %error,
                        "companion installation failed (non-fatal)"
                    );
                }
            }
        });
    }

    fn emit_state(&self, model_id: &str) {
        let state = self.state_of(model_id);
        // `send` fails only when nobody is listening — a normal state.
        let _ = self.inner.events.send(ModelEvent::StateChanged {
            model_id: model_id.to_string(),
            state,
        });
    }

    fn reproject_resource(&self, resource_id: &str) {
        for model_id in self.inner.registry.dependents_of(resource_id) {
            self.emit_state(&model_id);
        }
    }

    fn reproject_download(&self, download_id: &DownloadId) {
        let Some(item) = self.inner.downloads.get(download_id) else {
            return;
        };
        let Some(installation_id) = item
            .metadata
            .get("installationId")
            .and_then(|value| value.as_str())
        else {
            return;
        };
        if let Some(installation) = self
            .inner
            .installations
            .get(&InstallationId::from(installation_id))
        {
            self.reproject_resource(installation.resource_id());
        }
    }

    fn reproject_all(&self) {
        for descriptor in self.inner.registry.all() {
            self.emit_state(&descriptor.id);
        }
    }

    /// Consume both managers' event streams and re-project the models they
    /// affect. Subscriptions are taken inside the task so building a service
    /// never blocks on the managers.
    fn spawn_projection(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let service = self.clone();
        tokio::spawn(async move {
            let mut downloads = service.inner.downloads.subscribe();
            let mut installations = service.inner.installations.subscribe();
            loop {
                tokio::select! {
                    event = installations.recv() => match event {
                        Ok(event) => service.reproject_resource(event.resource_id()),
                        Err(broadcast::error::RecvError::Lagged(_)) => service.reproject_all(),
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    event = downloads.recv() => match event {
                        Ok(event) => {
                            if let Some(id) = event.download_id() {
                                service.reproject_download(id);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => service.reproject_all(),
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use munrel_download::{
        DownloadId, DownloadPriority, DownloadProgress, DownloadSource, ExistingFilePolicy,
    };
    use munrel_install::{
        ArtifactDownload, ArtifactDownloadState, InstallTarget, InstallationError,
        InstallationProgress, ResourceDescriptor,
    };

    fn now() -> chrono::DateTime<Utc> {
        Utc::now()
    }

    fn resource(id: &str) -> ResourceDescriptor {
        ResourceDescriptor {
            resource_id: id.to_string(),
            display_name: id.to_string(),
            artifacts: Vec::new(),
            target: InstallTarget::file(format!("/models/stt/{id}.bin")),
            strategy: munrel_install::InstallationStrategy::Plan {
                plan: munrel_install::InstallPlan::default(),
            },
            metadata: serde_json::Value::Null,
        }
    }

    fn installation(id: &str, resource_id: &str, status: InstallationStatus) -> Installation {
        Installation {
            id: InstallationId::from(id),
            descriptor: resource(resource_id),
            status,
            progress: Some(InstallationProgress {
                step_index: 0,
                step_count: 2,
                step_label: "Moving".into(),
                percent: None,
            }),
            downloads: vec![ArtifactDownload {
                artifact_id: "model".into(),
                download_id: Some(DownloadId::from("d1")),
                state: ArtifactDownloadState::Downloading,
            }],
            error: None,
            requested_at: now(),
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn a_partial_pocket_bundle_is_not_installed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut row = crate::tests_support::row(
            "pocket-lang:fr",
            "fr",
            "PocketTTS",
            "https://example.com/repo",
        );
        row.context = Some(
            r#"[{"url":"https://a/model.safetensors","name":"model.safetensors"},{"url":"https://a/v","name":"voices/v.safetensors"}]"#
                .into(),
        );
        let descriptor = crate::descriptor::from_catalog_row(
            &row,
            &crate::ModelRoots::new(temp.path()),
            crate::Platform::Linux,
        )
        .expect("descriptor");
        let dir = descriptor.resource.target.path.clone();
        let resource = InstalledResource {
            target: descriptor.resource.target.clone(),
            ..installed(&descriptor.resource.resource_id)
        };

        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("voice.safetensors"), b"x").expect("voice");
        assert!(!still_on_disk(&resource, Some(&descriptor)));

        for file in planned_target_files(&descriptor) {
            let target = dir.join(file);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, b"x").expect("engine file");
        }
        assert!(still_on_disk(&resource, Some(&descriptor)));
    }

    fn installed(resource_id: &str) -> InstalledResource {
        InstalledResource {
            resource_id: resource_id.to_string(),
            display_name: resource_id.to_string(),
            target: InstallTarget::file(format!("/models/stt/{resource_id}.bin")),
            installed_at: now(),
            installation_id: InstallationId::from("done"),
            metadata: serde_json::Value::Null,
            artifact_checksums: Default::default(),
        }
    }

    fn download(
        id: &str,
        installation_id: &str,
        received: u64,
        total: Option<u64>,
    ) -> DownloadItem {
        DownloadItem {
            id: DownloadId::from(id),
            source: DownloadSource::new("http://x/f"),
            destination: "/staging/f".into(),
            display_name: None,
            file_name: "f".into(),
            expected_size: total,
            checksum: None,
            priority: DownloadPriority::Normal,
            metadata: serde_json::json!({ "installationId": installation_id }),
            existing_file: ExistingFilePolicy::ReuseIfValid,
            status: DownloadStatus::Downloading,
            progress: DownloadProgress {
                bytes_received: received,
                total_bytes: total,
                speed_bps: Some(received),
                eta_seconds: Some(10),
            },
            resume_supported: None,
            retry_count: 0,
            next_retry_at: None,
            last_error: None,
            error_history: Vec::new(),
            queued_at: now(),
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn an_unknown_model_projects_as_not_installed() {
        let state = project_state("m", None, None, &[], RuntimeStatus::Unloaded, false);
        assert_eq!(state.installation, ModelInstallState::NotInstalled);
        assert!(state.download.is_none());
        assert!(state.installation_id.is_none());
    }

    #[test]
    fn a_registered_resource_whose_target_vanished_is_corrupted() {
        let resource = installed("m");
        let present = project_state("m", Some(&resource), None, &[], RuntimeStatus::Loaded, true);
        assert_eq!(present.installation, ModelInstallState::Installed);
        assert_eq!(present.runtime, RuntimeStatus::Loaded);

        let gone = project_state(
            "m",
            Some(&resource),
            None,
            &[],
            RuntimeStatus::Unloaded,
            false,
        );
        assert_eq!(gone.installation, ModelInstallState::Corrupted);
    }

    #[test]
    fn an_active_installation_wins_over_the_installed_registry() {
        let resource = installed("m");
        let running = installation("i1", "m", InstallationStatus::Installing);
        let state = project_state(
            "m",
            Some(&resource),
            Some(&running),
            &[],
            RuntimeStatus::Unloaded,
            true,
        );
        assert!(matches!(
            state.installation,
            ModelInstallState::Installation {
                status: InstallationStatus::Installing,
                progress: Some(_)
            }
        ));
        assert_eq!(state.installation_id, Some(InstallationId::from("i1")));
    }

    #[test]
    fn downloads_of_one_installation_collapse_into_a_single_bar() {
        let running = installation("i1", "m", InstallationStatus::WaitingForDownloads);
        let downloads = vec![
            download("d1", "i1", 100, Some(400)),
            download("d2", "i1", 50, Some(600)),
            // Another installation's job must not pollute the bar.
            download("d3", "other", 999, Some(999)),
        ];
        let state = project_state(
            "m",
            None,
            Some(&running),
            &downloads,
            RuntimeStatus::Unloaded,
            false,
        );
        let summary = state.download.expect("a download summary");
        assert_eq!(summary.bytes_received, 150);
        assert_eq!(summary.total_bytes, Some(1000));
        assert_eq!(summary.speed_bps, Some(100));
        assert_eq!(summary.eta_seconds, Some(10));
        assert_eq!(summary.status, DownloadStatus::Downloading);
        assert_eq!(summary.percent(), Some(15.0));
    }

    #[test]
    fn an_unknown_total_on_any_job_leaves_the_bar_indeterminate() {
        let running = installation("i1", "m", InstallationStatus::WaitingForDownloads);
        let downloads = vec![
            download("d1", "i1", 100, Some(400)),
            download("d2", "i1", 50, None),
        ];
        let state = project_state(
            "m",
            None,
            Some(&running),
            &downloads,
            RuntimeStatus::Unloaded,
            false,
        );
        let summary = state.download.expect("a download summary");
        assert_eq!(summary.bytes_received, 150);
        assert_eq!(summary.total_bytes, None);
        assert_eq!(summary.percent(), None);
    }

    #[test]
    fn a_failed_installation_is_reported_with_its_error() {
        let mut failed = installation("i1", "m", InstallationStatus::Failed);
        failed.error = Some(InstallationError {
            stage: InstallationStatus::Installing,
            message: "checksum mismatch".into(),
            retryable_from_staging: false,
        });
        let state = project_state("m", None, Some(&failed), &[], RuntimeStatus::Error, false);
        assert!(matches!(
            state.installation,
            ModelInstallState::Installation {
                status: InstallationStatus::Failed,
                ..
            }
        ));
        assert_eq!(state.error.as_deref(), Some("checksum mismatch"));
        // A terminal installation has no live download bar.
        assert!(state.download.is_none());
    }

    #[test]
    fn a_completed_installation_of_an_installed_model_reports_installed() {
        let resource = installed("m");
        let done = installation("i1", "m", InstallationStatus::Installed);
        let state = project_state(
            "m",
            Some(&resource),
            Some(&done),
            &[],
            RuntimeStatus::Active,
            true,
        );
        assert_eq!(state.installation, ModelInstallState::Installed);
        assert_eq!(state.runtime, RuntimeStatus::Active);
    }

    #[test]
    fn a_catalog_refresh_evicts_catalog_rows_but_keeps_built_ins() {
        let roots = ModelRoots::new("/models");
        let registry = ModelRegistry::new();
        registry.upsert(crate::builtin::silero_vad(&roots));
        registry.replace_catalog(
            ModelKind::Stt,
            vec![crate::builtin::sortformer_diarizer(&roots)],
        );
        assert!(registry.get(crate::builtin::SILERO_VAD_ID).is_some());
        assert!(registry
            .get(crate::builtin::SORTFORMER_DIARIZER_ID)
            .is_some());

        // A second refresh drops the previous catalog rows only.
        registry.replace_catalog(ModelKind::Stt, Vec::new());
        assert!(registry.get(crate::builtin::SILERO_VAD_ID).is_some());
        assert!(registry
            .get(crate::builtin::SORTFORMER_DIARIZER_ID)
            .is_none());
    }

    /// A catalog that happens to ship a row for a pinned id must refresh the
    /// descriptor without un-pinning it: the next empty refresh (offline
    /// start, gateway hiccup) would otherwise take the built-in with it.
    #[test]
    fn a_catalog_row_that_shadows_a_pinned_descriptor_leaves_it_pinned() {
        let roots = ModelRoots::new("/models");
        let registry = ModelRegistry::new();
        registry.upsert(crate::builtin::silero_vad(&roots));

        let mut from_catalog = crate::builtin::silero_vad(&roots);
        from_catalog.display_name = "Silero VAD (from the catalog)".into();
        registry.replace_catalog(from_catalog.kind, vec![from_catalog.clone()]);

        let after = registry
            .get(crate::builtin::SILERO_VAD_ID)
            .expect("the pinned descriptor is still registered");
        assert_eq!(
            after.display_name, from_catalog.display_name,
            "the catalog row wins on the fields it carries"
        );

        // …and the pin survived, so an empty refresh does not evict it.
        registry.replace_catalog(from_catalog.kind, Vec::new());
        assert!(
            registry.get(crate::builtin::SILERO_VAD_ID).is_some(),
            "a catalog refresh un-pinned a descriptor that was upserted by hand"
        );
    }

    #[test]
    fn dependents_of_a_companion_include_the_models_that_list_it() {
        let roots = ModelRoots::new("/models");
        let registry = ModelRegistry::new();
        registry.upsert(crate::builtin::silero_vad(&roots));
        let model = crate::descriptor::from_catalog_row(
            &crate::tests_support::row(
                "whisper",
                "ggml-base.bin",
                "WhisperCPP",
                "https://h/ggml-base.bin",
            ),
            &roots,
            crate::roots::Platform::Linux,
        )
        .expect("descriptor");
        registry.replace_catalog(ModelKind::Stt, vec![model]);

        let mut dependents = registry.dependents_of(crate::builtin::SILERO_VAD_ID);
        dependents.sort();
        assert_eq!(
            dependents,
            vec!["silero-vad".to_string(), "whisper".to_string()]
        );
    }
}
