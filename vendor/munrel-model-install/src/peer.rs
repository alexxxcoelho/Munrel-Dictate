// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The app's model service: build, catalogue rows, download rows, install /
//! remove and queue actions. Every function returns plain data; wording and
//! layout belong to the caller.
//!
//! The app owns one work root ([`app_work_root`]): ONE
//! `downloads/state.json` (queue + `config`, the file the `downloads.config#*`
//! settings route writes), ONE `staging/installations.json`. Its queue,
//! registry and concurrency setting belong to the app; nothing is imported or
//! migrated from earlier installs.
//!
//! [`PrimaryView`], the `*_guarded` names and the `Primary*` / `OwnedByPrimary`
//! errors stay only so the callers of other settings keep compiling: the view
//! is always empty and the errors are never produced. Drop them with those
//! callers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use munrel_download::{DownloadId, DownloadItem, DownloadManager, DownloadStatus};
use munrel_install::{
    Installation, InstallationId, InstallationManager, InstallationStatus, InstalledResource,
};
use munrel_models::{CatalogRow, ModelInstallState, ModelKind};

use crate::{
    builtin, from_catalog_rows, legacy_presence, ModelError, ModelRoots, ModelService, Platform,
};

/// The app's download / staging work root: its queue, installation registry and
/// `config` (max concurrent downloads). `downloads.config#*` routes to the same
/// file.
pub fn app_work_root() -> PathBuf {
    munrel_paths::data_path("echo")
}

/// Builds the model service on `work_root/{downloads,staging}` (normally
/// [`app_work_root`]).
pub async fn build_service(work_root: &Path) -> Result<ModelService, ModelError> {
    let roots = ModelRoots::try_default()?;
    let staging = work_root.join("staging");
    let downloads = DownloadManager::builder()
        .work_dir(work_root.join("downloads"))
        .allowed_root(staging.clone())
        .build()
        .await?;
    let installations = InstallationManager::builder()
        .staging_root(staging)
        .installation_root(roots.root())
        .downloads(downloads.clone())
        .build()
        .await?;
    let service = ModelService::builder()
        .downloads(downloads)
        .installations(installations)
        .roots(roots.clone())
        .build()?;
    for descriptor in builtin::defaults(&roots) {
        service.upsert_descriptor(descriptor);
    }
    Ok(service)
}

/// Registers catalogue rows as STT descriptors and adopts what is already on disk.
pub async fn publish_stt_catalog(service: &ModelService, rows: &[CatalogRow]) -> usize {
    let roots = service.roots().clone();
    service.replace_catalog(
        ModelKind::Stt,
        from_catalog_rows(rows, &roots, Platform::current()),
    );
    let adopted = service.adopt_all_present().await;
    service.verify_installed_checksums().await;
    adopted
}

/// Publishes the voice-engine rows (`TTS_FAMILIES`) into the service and
/// adopts the engines already on disk.
pub async fn publish_tts_catalog(service: &ModelService, rows: &[CatalogRow]) -> usize {
    let roots = service.roots().clone();
    service.replace_catalog(
        ModelKind::TtsVoice,
        from_catalog_rows(rows, &roots, Platform::current()),
    );
    service.adopt_all_present().await
}

// ---------------------------------------------------------------------------
// Former primary: always empty, kept for source compatibility
// ---------------------------------------------------------------------------

/// Obsolete: a job of the former primary queue, as a second process saw it.
#[derive(Debug, Clone)]
pub struct PrimaryDownload {
    pub item: DownloadItem,
    pub part_bytes: u64,
    pub live: bool,
}

/// Obsolete: the former primary's state as a peer read it. Always empty now;
/// every query answers "nothing".
#[derive(Debug, Clone, Default)]
pub struct PrimaryView {
    pub downloads: Vec<PrimaryDownload>,
    pub installations: Vec<Installation>,
    pub installed: Vec<InstalledResource>,
}

impl PrimaryView {
    /// Always empty: no file is read (those files are now the app's own).
    pub fn read(_downloads_dir: &Path, _staging_dir: &Path) -> Self {
        Self::default()
    }

    pub fn installed(&self, _resource_id: &str) -> bool {
        false
    }

    pub fn busy(&self, _resource_id: &str) -> Option<Option<f32>> {
        None
    }

    pub fn downloading_url(&self, _urls: &[String]) -> bool {
        false
    }

    pub fn download(&self, _id: &str) -> Option<&PrimaryDownload> {
        None
    }
}

fn percent(got: u64, total: Option<u64>) -> Option<f32> {
    match total {
        Some(0) => Some(100.0),
        Some(t) => Some((got.min(t) as f64 / t as f64 * 100.0) as f32),
        None => None,
    }
}

// ---------------------------------------------------------------------------
// Model rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum RowState {
    Installed,
    /// Installed on disk, but the catalog now announces a different SHA-256.
    UpdateAvailable,
    Available,
    /// Installing; percent when known. `by_primary` is always false (kept for
    /// the callers' patterns).
    Busy {
        percent: Option<f32>,
        by_primary: bool,
    },
    Failed {
        error: Option<String>,
    },
    /// No descriptor could be built (no download URL, unknown family).
    Unavailable,
}

/// One catalogue model as a settings / onboarding row shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub id: String,
    /// Catalogue title, else the artifact name.
    pub name: String,
    pub family: Option<String>,
    /// ISO codes, `auto` removed.
    pub languages: Vec<String>,
    pub size_bytes: u64,
    pub size_formatted: Option<String>,
    pub recommended: bool,
    pub state: RowState,
    /// Installed (by this app, or found on disk): the caller
    /// still protects the active model.
    pub removable: bool,
    /// 0-100 from the catalogue (Open ASR Leaderboard): how fast / how accurate.
    /// `None` = not rated: show nothing, never an empty bar.
    pub speed: Option<u8>,
    pub accuracy: Option<u8>,
}

impl ModelRow {
    pub fn is_installed(&self) -> bool {
        matches!(self.state, RowState::Installed | RowState::UpdateAvailable)
    }
}

fn row_of(service: Option<&ModelService>, row: &CatalogRow) -> ModelRow {
    let descriptor = service.and_then(|s| s.descriptor(&row.id));
    let ours = service.map(|s| s.state_of(&row.id));
    let ours_installed = ours.as_ref().is_some_and(|s| s.is_installed());
    let present = descriptor.as_ref().is_some_and(legacy_presence);
    let has_update = service.is_some_and(|s| s.has_update(&row.id));

    let state = match ours.as_ref() {
        Some(s) if s.installation.is_busy() => {
            let from_step = match &s.installation {
                ModelInstallState::Installation {
                    progress: Some(p), ..
                } => p.percent,
                _ => None,
            };
            RowState::Busy {
                percent: s.download.as_ref().and_then(|d| d.percent()).or(from_step),
                by_primary: false,
            }
        }
        _ if (ours_installed || present) && has_update => RowState::UpdateAvailable,
        _ if ours_installed || present => RowState::Installed,
        _ => match ours.as_ref().map(|s| &s.installation) {
            Some(ModelInstallState::Installation {
                status: InstallationStatus::Failed,
                ..
            }) => RowState::Failed {
                error: ours.as_ref().and_then(|s| s.error.clone()),
            },
            _ if descriptor.is_none() => RowState::Unavailable,
            _ => RowState::Available,
        },
    };
    let languages = row
        .languages
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|code| code != "auto")
        .collect();
    // Files found on disk but not yet in the registry are adopted by `remove`
    // first, so they are removable too.
    let removable =
        matches!(state, RowState::Installed | RowState::UpdateAvailable) && descriptor.is_some();
    ModelRow {
        id: row.id.clone(),
        name: row
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| row.name.clone()),
        family: row.family.clone(),
        languages,
        size_bytes: row.size_bytes,
        size_formatted: row.size_formatted.clone().filter(|s| !s.trim().is_empty()),
        recommended: row.recommended.unwrap_or(false),
        state,
        removable,
        speed: row.speed,
        accuracy: row.accuracy,
    }
}

/// Rows of the catalogue entries `selectable` keeps (deduplicated by id), installed
/// first. With no catalogue at all, the installed
/// resources under `stt_dir` (offline first launch). `_primary` is ignored.
pub fn model_rows(
    service: Option<&ModelService>,
    _primary: &PrimaryView,
    catalog: &[CatalogRow],
    selectable: impl Fn(&CatalogRow) -> bool,
    stt_dir: &Path,
) -> Vec<ModelRow> {
    let mut seen = HashSet::new();
    let mut rows: Vec<ModelRow> = catalog
        .iter()
        .filter(|r| selectable(r))
        .filter(|r| seen.insert(r.id.clone()))
        .map(|r| row_of(service, r))
        .collect();
    if rows.is_empty() {
        let installed = service
            .map(|s| s.installations().list_installed())
            .unwrap_or_default();
        rows = installed
            .iter()
            .filter(|r| r.target.path.starts_with(stt_dir))
            .map(|r| ModelRow {
                id: r.resource_id.clone(),
                name: r.display_name.clone(),
                family: None,
                languages: Vec::new(),
                size_bytes: std::fs::metadata(&r.target.path)
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| m.len())
                    .unwrap_or(0),
                size_formatted: None,
                recommended: false,
                state: RowState::Installed,
                // Without the catalogue there is no descriptor to remove it by.
                removable: false,
                speed: None,
                accuracy: None,
            })
            .collect();
    }
    rows.sort_by_key(|r| !r.is_installed());
    rows
}

// ---------------------------------------------------------------------------
// Download rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The app's queue (every row now).
    Own,
    /// Obsolete: the former primary's queue. Never produced; kept for the callers' patterns.
    Primary,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadRow {
    pub id: DownloadId,
    /// Always [`Owner::Own`].
    pub owner: Owner,
    pub name: String,
    pub status: DownloadStatus,
    pub bytes_received: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub error: Option<String>,
}

/// What the details view of a download shows ([`download_details`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DownloadDetails {
    pub source_url: String,
    pub destination: PathBuf,
    pub file_name: String,
    /// Automatic retries so far.
    pub retries: u32,
    /// Kind of the last failure (`Network`, `Http`, `Checksum`…), with its HTTP
    /// status when there was one.
    pub error_kind: Option<String>,
    pub http_status: Option<u16>,
    /// RFC 3339.
    pub queued_at: String,
    pub finished_at: Option<String>,
}

impl DownloadRow {
    pub fn percent(&self) -> Option<f32> {
        if self.status == DownloadStatus::Completed {
            return Some(100.0);
        }
        percent(self.bytes_received, self.total_bytes)
    }

    fn from_item(item: &DownloadItem) -> Self {
        Self {
            id: item.id.clone(),
            owner: Owner::Own,
            name: item
                .display_name
                .clone()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| item.file_name.clone()),
            status: item.status,
            bytes_received: item.progress.bytes_received,
            total_bytes: item.progress.total_bytes.or(item.expected_size),
            speed_bps: item.progress.speed_bps,
            eta_seconds: item.progress.eta_seconds,
            error: item.last_error.as_ref().map(|e| e.message.clone()),
        }
    }
}

impl DownloadDetails {
    fn from_item(item: &DownloadItem) -> Self {
        Self {
            source_url: item.source.url.clone(),
            destination: item.destination.clone(),
            file_name: item.file_name.clone(),
            retries: item.retry_count,
            error_kind: item.last_error.as_ref().map(|e| format!("{:?}", e.kind)),
            http_status: item.last_error.as_ref().and_then(|e| e.http_status),
            queued_at: item.queued_at.to_rfc3339(),
            finished_at: item.finished_at.map(|t| t.to_rfc3339()),
        }
    }
}

/// The details of one job of the queue; `None` when it is gone.
pub fn download_details(service: &ModelService, id: &DownloadId) -> Option<DownloadDetails> {
    service
        .downloads()
        .get(id)
        .as_ref()
        .map(DownloadDetails::from_item)
}

/// The app's download queue. `_primary` is ignored.
pub fn download_rows(service: Option<&ModelService>, _primary: &PrimaryView) -> Vec<DownloadRow> {
    service
        .map(|s| {
            s.downloads()
                .list()
                .iter()
                .map(DownloadRow::from_item)
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Started,
    AlreadyInstalled,
    AlreadyRunning,
    /// Files were already on disk (installed earlier by another installer, or legacy):
    /// adopted, nothing downloaded.
    Adopted,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PeerError {
    #[error("unknown model '{0}'")]
    UnknownModel(String),
    /// Never produced any more (no primary app).
    #[error("the primary app is already downloading '{0}'")]
    PrimaryBusy(String),
    /// Never produced any more (no primary app).
    #[error("'{0}' is installed by the primary app")]
    OwnedByPrimary(String),
    #[error("'{0}' is not installed")]
    NotInstalled(String),
    /// Never produced any more (no primary app).
    #[error("download '{0}' belongs to the primary app")]
    PrimaryDownload(String),
    #[error("download '{0}' does not exist")]
    UnknownDownload(String),
    #[error("{0}")]
    Failed(String),
}

impl From<ModelError> for PeerError {
    fn from(e: ModelError) -> Self {
        Self::Failed(e.to_string())
    }
}

impl From<munrel_download::DownloadError> for PeerError {
    fn from(e: munrel_download::DownloadError) -> Self {
        Self::Failed(e.to_string())
    }
}

/// Installs `model_id` (files already on disk are adopted instead, unless the
/// catalog now announces a different checksum).
pub async fn install(service: &ModelService, model_id: &str) -> Result<InstallOutcome, PeerError> {
    let descriptor = service
        .descriptor(model_id)
        .ok_or_else(|| PeerError::UnknownModel(model_id.into()))?;
    let state = service.state_of(model_id);
    if state.installation.is_busy() {
        return Ok(InstallOutcome::AlreadyRunning);
    }
    if state.is_installed() {
        if service.has_update(model_id) {
            service.install_model_with(model_id, true).await?;
            return Ok(InstallOutcome::Started);
        }
        return Ok(InstallOutcome::AlreadyInstalled);
    }
    if legacy_presence(&descriptor) {
        service.adopt_all_present().await;
        if service.state_of(model_id).is_installed() {
            return Ok(InstallOutcome::Adopted);
        }
    }
    service.install_model(model_id).await?;
    Ok(InstallOutcome::Started)
}

/// Re-downloads and replaces `model_id` using the current catalog descriptor.
pub async fn update(service: &ModelService, model_id: &str) -> Result<InstallOutcome, PeerError> {
    service
        .descriptor(model_id)
        .ok_or_else(|| PeerError::UnknownModel(model_id.into()))?;
    if service.state_of(model_id).installation.is_busy() {
        return Ok(InstallOutcome::AlreadyRunning);
    }
    service.install_model_with(model_id, true).await?;
    Ok(InstallOutcome::Started)
}

/// Removes an installed model, whoever installed it (files found on disk are
/// adopted first so the registry can remove them). The caller protects the
/// active model.
pub async fn remove(service: &ModelService, model_id: &str) -> Result<(), PeerError> {
    let descriptor = service
        .descriptor(model_id)
        .ok_or_else(|| PeerError::UnknownModel(model_id.into()))?;
    if !service.state_of(model_id).is_installed() && legacy_presence(&descriptor) {
        service.adopt_all_present().await;
    }
    if !service.state_of(model_id).is_installed() {
        return Err(PeerError::NotInstalled(descriptor.display_name));
    }
    service.remove_model(model_id).await?;
    Ok(())
}

/// Obsolete name of [`install`] (`_primary` ignored).
pub async fn install_guarded(
    service: &ModelService,
    _primary: &PrimaryView,
    model_id: &str,
) -> Result<InstallOutcome, PeerError> {
    install(service, model_id).await
}

/// Obsolete name of [`remove`] (`_primary` ignored).
pub async fn remove_guarded(
    service: &ModelService,
    _primary: &PrimaryView,
    model_id: &str,
) -> Result<(), PeerError> {
    remove(service, model_id).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    Pause,
    Resume,
    Force,
    Cancel,
    Retry,
    Remove,
}

/// One queue action. A model job belongs to an installation: cancel / retry
/// act on the installation (staged artifacts let a retry skip what already
/// landed).
pub async fn download_action(
    service: &ModelService,
    id: &str,
    action: DownloadAction,
) -> Result<(), PeerError> {
    let dl = DownloadId::from(id);
    let manager = service.downloads();
    let item = manager
        .get(&dl)
        .ok_or_else(|| PeerError::UnknownDownload(id.into()))?;
    let installation = item
        .metadata
        .get("installationId")
        .and_then(|v| v.as_str())
        .map(|s| InstallationId(s.to_string()));
    match action {
        DownloadAction::Pause => manager.pause(&dl).await?,
        DownloadAction::Resume => manager.resume(&dl).await?,
        DownloadAction::Force => manager.force(&dl).await?,
        DownloadAction::Remove => manager.remove(&dl).await?,
        DownloadAction::Cancel => match installation {
            Some(inst) => service.cancel_installation(&inst).await?,
            None => manager.cancel(&dl).await?,
        },
        DownloadAction::Retry => {
            let retried = match installation {
                Some(inst) => service.retry_installation(&inst).await.is_ok(),
                None => false,
            };
            if !retried {
                manager.retry(&dl).await?;
            }
        }
    }
    Ok(())
}

/// Where reveal points for a job (completed jobs only). `_primary` and
/// `_owner` are ignored (one queue).
pub fn reveal_target(
    service: &ModelService,
    _primary: &PrimaryView,
    _owner: Owner,
    id: &str,
) -> Result<PathBuf, PeerError> {
    let item = service
        .downloads()
        .get(&DownloadId::from(id))
        .ok_or_else(|| PeerError::UnknownDownload(id.into()))?;
    crate::download_reveal_target(&item)
        .map(Path::to_path_buf)
        .map_err(PeerError::Failed)
}

/// Tells real installations from adoptions in a [`crate::ModelEvent`]
/// stream: a model counts as just installed only when this process saw it
/// busy (downloading / installing) before it turned installed. A catalogue
/// refresh followed by the adoption of files already on disk goes straight
/// from not-installed to installed and is not news.
#[derive(Debug, Default)]
pub struct InstallWatch {
    busy: HashSet<String>,
}

impl InstallWatch {
    /// Feeds one state; true when it completes an installation seen running.
    pub fn just_installed(&mut self, model_id: &str, state: &munrel_models::ModelState) -> bool {
        if state.installation.is_busy() {
            self.busy.insert(model_id.to_owned());
            return false;
        }
        if state.is_installed() {
            return self.busy.remove(model_id);
        }
        // A failure ends the run; any other state (a transient "not
        // installed" between the installation's end and the registry write,
        // a cancellation) keeps it pending.
        if matches!(
            state.installation,
            ModelInstallState::Installation {
                status: InstallationStatus::Failed,
                ..
            }
        ) {
            self.busy.remove(model_id);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_former_primary_view_is_always_empty() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("state.json"), r#"{"version":1,"items":[]}"#).unwrap();
        let view = PrimaryView::read(&downloads, &dir.path().join("staging"));
        assert!(view.downloads.is_empty());
        assert!(!view.installed("x"));
        assert!(view.busy("x").is_none());
        assert!(!view.downloading_url(&["https://example.com/a".into()]));
        assert!(download_rows(None, &view).is_empty());
    }

    #[test]
    fn percent_handles_unknown_and_zero_totals() {
        assert_eq!(percent(5, None), None);
        assert_eq!(percent(5, Some(0)), Some(100.0));
        assert_eq!(percent(50, Some(100)), Some(50.0));
        assert_eq!(percent(500, Some(100)), Some(100.0));
    }

    #[test]
    fn pending_updates_filters_deduplicates_and_totals() {
        let row = |id: &str,
                   name: &str,
                   state: RowState,
                   size_bytes: u64,
                   size_formatted: Option<&str>| ModelRow {
            id: id.into(),
            name: name.into(),
            family: None,
            languages: Vec::new(),
            size_bytes,
            size_formatted: size_formatted.map(str::to_owned),
            recommended: false,
            state,
            removable: false,
            speed: None,
            accuracy: None,
        };
        let scribe = vec![
            row(
                "s1",
                "Scribe FR",
                RowState::UpdateAvailable,
                396_704_576,
                Some("378.3 MB"),
            ),
            row("s2", "Scribe EN", RowState::Installed, 396_704_576, None),
        ];
        let stt = vec![
            row("s1", "Duplicate", RowState::UpdateAvailable, 100, None),
            row(
                "m1",
                "Speech Model",
                RowState::UpdateAvailable,
                396_704_576,
                None,
            ),
            row("m2", "Available", RowState::Available, 1000, None),
        ];
        let updates = pending_updates(&scribe, &stt);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].id, "s1");
        assert_eq!(updates[0].kind, "scribe");
        assert_eq!(updates[0].size_label, "378.3 MB");
        assert_eq!(updates[1].id, "m1");
        assert_eq!(updates[1].kind, "stt");
        assert_eq!(updates[1].size_label, "378.3 MB");
        assert_eq!(format_total_size(&updates), "756.7 MB");
        assert_eq!(format_total_size(&[]), "");
    }
}

/// An installed model whose catalog SHA-256 changed, ready to be offered in
/// the proactive update dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    pub id: String,
    pub name: String,
    /// `"scribe"` or `"stt"`.
    pub kind: &'static str,
    pub size_bytes: u64,
    pub size_label: String,
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Collects all rows with [`RowState::UpdateAvailable`] (Scribe first, then
/// STT), deduplicated by id.
pub fn pending_updates(scribe_rows: &[ModelRow], stt_rows: &[ModelRow]) -> Vec<PendingUpdate> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (kind, rows) in [("scribe", scribe_rows), ("stt", stt_rows)] {
        for row in rows {
            if row.state != RowState::UpdateAvailable || !seen.insert(row.id.clone()) {
                continue;
            }
            let size_label = row
                .size_formatted
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if row.size_bytes > 0 {
                        human_size(row.size_bytes)
                    } else {
                        String::new()
                    }
                });
            out.push(PendingUpdate {
                id: row.id.clone(),
                name: row.name.clone(),
                kind,
                size_bytes: row.size_bytes,
                size_label,
            });
        }
    }
    out
}

/// Formats the combined download size of `items` (empty when 0).
pub fn format_total_size(items: &[PendingUpdate]) -> String {
    let total: u64 = items.iter().map(|i| i.size_bytes).sum();
    if total == 0 {
        String::new()
    } else {
        human_size(total)
    }
}
