// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Speech models: the account-gated catalogue and the advanced import. No
//! speech model ships with the app: the onboarding installs one (Parakeet v3
//! is the recommended row, `assets/models/default-model.json`).
//!
//! Uploading is `munrel-model-install`'s job (download, SHA-256 check, atomic
//! install, removal); this module owns the product rules: which rows may be
//! offered, when the catalogue is fetched (on startup once signed in, or on
//! demand), which model the engine loads, and what an imported file has to
//! prove before it is adopted.
//!
//! The catalogue is cached on disk so an offline start still lists what is
//! installed; a live refresh runs in the background once signed in.
//!
//! Catalogue rules: a row is offered only when it can be installed here (https
//! URL, pinned SHA-256, a family the engine loads: the same test `publish`
//! applies); the gateway's answer replaces the catalogue entirely (an empty
//! answer empties it); a row that disappears while its model is installed is
//! kept as "no longer in the catalogue" (usable, removable, never offered
//! again). No model asks for a licence acceptance before its download.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use munrel_live::models::EngineSpec;
use munrel_model_install::catalog_sync::retired_after_refresh;
use munrel_model_install::descriptor::from_catalog_row;
use munrel_model_install::munrel_download::DownloadManager;
use munrel_model_install::munrel_install::InstallationManager;
use munrel_model_install::{ModelRoots, ModelService, Platform};
use munrel_models::{ModelCapability, ModelInstallState, ModelKind};

use crate::backend::cloud::{Cloud, CloudError, RemoteModel};
use crate::core::advanced::{self, Format};
use crate::core::default_model;
use crate::core::paths;
use crate::core::settings::ImportedModel;

static SERVICE: OnceLock<ModelService> = OnceLock::new();
static CATALOG: Mutex<Vec<RemoteModel>> = Mutex::new(Vec::new());
/// Installed models whose row the gateway no longer serves.
static RETIRED: Mutex<Vec<RemoteModel>> = Mutex::new(Vec::new());
static CATALOG_FETCHED_AT: Mutex<Option<String>> = Mutex::new(None);
static REFRESHING: AtomicBool = AtomicBool::new(false);
static REFRESHED_THIS_SESSION: AtomicBool = AtomicBool::new(false);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn service() -> Option<ModelService> {
    SERVICE.get().cloned()
}

/// Build the shared `ModelService` on the app's own work root. Idempotent;
/// called once at startup, before the first window.
pub async fn init() -> Result<(), String> {
    if SERVICE.get().is_some() {
        return Ok(());
    }
    let roots = ModelRoots::new(paths::models_root());
    let work = paths::work_dir();
    let staging = work.join("staging");
    fs::create_dir_all(&staging).map_err(|e| format!("dossier des modèles : {e}"))?;
    let downloads = DownloadManager::builder()
        .work_dir(work.join("downloads"))
        .allowed_root(staging.clone())
        .build()
        .await
        .map_err(|e| format!("gestionnaire de téléchargement : {e}"))?;
    let installations = InstallationManager::builder()
        .staging_root(staging)
        .installation_root(roots.root())
        .downloads(downloads.clone())
        .build()
        .await
        .map_err(|e| format!("gestionnaire d'installation : {e}"))?;
    let service = ModelService::builder()
        .downloads(downloads)
        .installations(installations)
        .roots(roots)
        .build()
        .map_err(|e| format!("service des modèles : {e}"))?;
    let _ = SERVICE.set(service);
    load_cache();
    // A cached catalogue is published at once so installed models are known
    // to the service before any account exists.
    publish(&cached(), &retired());
    adopt_present().await;
    Ok(())
}

// ---------------------------------------------------------------- VAD

/// Returns the installed Whisper Tiny language ID companion path when ready on disk.
pub fn langid_model_path() -> Option<PathBuf> {
    use munrel_model_install::builtin::{
        WHISPER_TINY_LANGID_FILE_NAME, WHISPER_TINY_LANGID_ID, WHISPER_TINY_LANGID_MIN_BYTES,
    };
    if let Some(path) = service().and_then(|s| s.installed_path(WHISPER_TINY_LANGID_ID)) {
        let ok = fs::metadata(&path)
            .map(|m| m.len() >= WHISPER_TINY_LANGID_MIN_BYTES)
            .unwrap_or(false);
        if ok {
            return Some(path);
        }
    }
    let fallback = paths::models_root()
        .join("stt")
        .join(WHISPER_TINY_LANGID_FILE_NAME);
    let ok = fs::metadata(&fallback)
        .map(|m| m.len() >= WHISPER_TINY_LANGID_MIN_BYTES)
        .unwrap_or(false);
    ok.then_some(fallback)
}

/// Ensures the built-in Whisper Tiny language ID companion model is downloaded
/// and verified in the background (non-fatal, idempotent).
pub fn ensure_langid_companion() {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    let Some(service) = service() else {
        return;
    };
    backend.spawn(async move {
        if let Err(error) = service
            .ensure_installed(munrel_model_install::builtin::WHISPER_TINY_LANGID_ID)
            .await
        {
            tracing::warn!(%error, "Whisper Tiny lang-id companion install failed (non-fatal)");
        }
    });
}

/// The Silero voice-activity detector shipped in the bundle, verified against
/// its pin (hashed once). `None` in a development build without it: the
/// engine then uses a copy in the shared models tree, or its energy gate.
/// Blocking on the first call: worker thread only.
pub fn bundled_vad() -> Option<PathBuf> {
    let spec = default_model::vad_spec().ok()?;
    let path = paths::bundled_file_path(&spec.file, paths::VAD_EXTENSIONS)?;
    match spec.verify_once(&path, &paths::verified_files_path()) {
        Ok(()) => Some(path),
        Err(error) => {
            tracing::warn!(%error, "bundled VAD refused");
            None
        }
    }
}

/// The engine to load for the next take: the adopted import wins, then the
/// chosen catalogue model, then any installed speech model (one found in the
/// shared tree, say). Nothing installed: an error that points to Modèles.
pub fn engine_spec() -> Result<EngineSpec, String> {
    let settings = crate::backend::get()
        .map(|backend| backend.settings())
        .unwrap_or_default();
    if let Some(imported) = settings.imported_model.as_ref() {
        let path = PathBuf::from(&imported.path);
        if path.is_file() {
            return Ok(EngineSpec {
                model_path: path,
                family: imported.family.clone(),
            });
        }
        return Err("Le modèle importé a disparu du disque : choisissez-en un autre.".into());
    }
    if let Some(id) = settings.model_id.as_deref() {
        let service = service().ok_or("Service des modèles indisponible.")?;
        return EngineSpec::installed(&service, id).map_err(|e| e.to_string());
    }
    let installed = rows()
        .into_iter()
        .find(|row| row.kind == "stt" && row.installed);
    match (installed, service()) {
        (Some(row), Some(service)) => {
            EngineSpec::installed(&service, &row.id).map_err(|e| e.to_string())
        }
        _ => Err("Aucun modèle de dictée : installez-en un dans Modèles.".into()),
    }
}

// ---------------------------------------------------------------- catalogue

/// The last catalogue the gateway served (from disk or memory), in the order
/// the gateway ranked it.
pub fn cached() -> Vec<RemoteModel> {
    lock(&CATALOG).clone()
}

/// Installed models the catalogue no longer serves.
pub fn retired() -> Vec<RemoteModel> {
    lock(&RETIRED).clone()
}

/// Whether a catalogue row is a Scribe model: only the family the engine
/// actually loads (`munrel-live::scribe::installed_models`).
pub fn is_scribe(row: &RemoteModel) -> bool {
    row.is_scribe()
}

/// Whether `row` can be installed and loaded here: the exact test [`publish`]
/// applies, so the page never offers a row the service would not know.
pub fn offerable(row: &RemoteModel, roots: &ModelRoots, platform: Platform) -> bool {
    row.to_catalog_row()
        .and_then(|catalog_row| from_catalog_row(&catalog_row, roots, platform))
        .is_some_and(|descriptor| {
            matches!(descriptor.kind, ModelKind::Stt | ModelKind::PostProcessing)
                // A VAD or diarizer row is a companion, not a dictation model
                // (the VAD ships in the bundle).
                && !descriptor.capabilities.contains(&ModelCapability::Companion)
        })
}

fn roots() -> ModelRoots {
    service()
        .map(|service| service.roots().clone())
        .unwrap_or_else(|| ModelRoots::new(paths::models_root()))
}

fn is_installed(id: &str) -> bool {
    service().is_some_and(|service| service.state_of(id).installation.is_installed())
}

pub fn fetched_at() -> Option<String> {
    lock(&CATALOG_FETCHED_AT).clone()
}

pub fn is_refreshing() -> bool {
    REFRESHING.load(Ordering::SeqCst)
}

/// Whether the catalogue was refreshed from the gateway during this run
/// (as opposed to loaded from the on-disk cache).
pub fn refreshed_this_session() -> bool {
    REFRESHED_THIS_SESSION.load(Ordering::SeqCst)
}

/// `GET /api/local-models` (Munrel's catalogue, speech rows), then publish the installable rows into the
/// service. Requires a signed-in account: the gateway gates the catalogue.
pub async fn refresh_catalog() -> Result<usize, String> {
    if REFRESHING.swap(true, Ordering::SeqCst) {
        return Err("Le catalogue est déjà en cours de mise à jour.".into());
    }
    let result = refresh_catalog_inner().await;
    REFRESHING.store(false, Ordering::SeqCst);
    result
}

async fn refresh_catalog_inner() -> Result<usize, String> {
    let backend = crate::backend::get().ok_or("Démarrage incomplet.")?;
    let session = backend
        .session()
        .ok_or("Connectez-vous pour télécharger les modèles du catalogue.")?;
    let cloud = Cloud::new(&backend.settings().gateway_url);
    let rows = match cloud.catalog(&session).await {
        Ok(rows) => rows,
        Err(CloudError::Unauthorized) => {
            let next = cloud
                .refresh(&session)
                .await
                .map_err(|e| e.user_message())?;
            backend
                .store_session(&next)
                .map_err(|e| format!("session : {e}"))?;
            cloud.catalog(&next).await.map_err(|e| e.user_message())?
        }
        Err(error) => return Err(error.user_message()),
    };
    let roots = roots();
    let platform = Platform::current();
    let count = rows
        .iter()
        .filter(|row| offerable(row, &roots, platform))
        .count();
    let now = chrono::Utc::now().to_rfc3339();
    // Decided before the service forgets the vanished rows.
    let retired = retired_after_refresh(
        &cached(),
        &retired(),
        &rows,
        |row| row.id.as_str(),
        is_installed,
    );
    *lock(&CATALOG) = rows.clone();
    *lock(&RETIRED) = retired.clone();
    *lock(&CATALOG_FETCHED_AT) = Some(now.clone());
    save_cache(&rows, &retired, &now);
    publish(&rows, &retired);
    adopt_present().await;
    ensure_langid_companion();
    REFRESHED_THIS_SESSION.store(true, Ordering::SeqCst);
    Ok(count)
}

/// Register the installable rows as descriptors, replacing any previous
/// catalogue of the same kind: an empty answer revokes every stale row. The
/// retired rows stay registered so their installed files keep resolving (to
/// be used or removed), but the page never offers them for download.
fn publish(rows: &[RemoteModel], retired: &[RemoteModel]) {
    let Some(service) = service() else { return };
    let roots = service.roots().clone();
    let mut stt = Vec::new();
    for row in rows.iter().chain(retired) {
        let Some(catalog_row) = row.to_catalog_row() else {
            continue;
        };
        let Some(descriptor) = from_catalog_row(&catalog_row, &roots, Platform::current()) else {
            continue;
        };
        // Speech models only: the Scribe languages are Munrel's catalogue
        // (backend/scribe.rs), registered there; replacing them here would
        // revoke them.
        if descriptor.kind == ModelKind::Stt {
            stt.push(descriptor);
        }
    }
    // Built-ins (the VAD companion) are pinned and survive the replacement.
    service.replace_catalog(ModelKind::Stt, stt);
}

/// Models already in the shared tree (downloaded by another Munrel app, or
/// before this registry existed) count as installed: never downloaded twice.
async fn adopt_present() {
    let Some(service) = service() else { return };
    let adopted = service.adopt_all_present().await;
    if adopted > 0 {
        tracing::info!(adopted, "adopted models already in the shared tree");
    }
    service.verify_installed_checksums().await;
}

// ---------------------------------------------------------------- cache

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedCatalog {
    fetched_at: String,
    models: Vec<RemoteModel>,
    /// Installed rows the catalogue stopped serving (older caches: none).
    #[serde(default)]
    retired: Vec<RemoteModel>,
}

fn load_cache() {
    let Ok(bytes) = fs::read(paths::catalog_cache_path()) else {
        return;
    };
    let Ok(cache) = serde_json::from_slice::<CachedCatalog>(&bytes) else {
        tracing::warn!("catalog-cache.json illisible; ignoré");
        return;
    };
    *lock(&CATALOG) = cache.models;
    *lock(&RETIRED) = cache.retired;
    *lock(&CATALOG_FETCHED_AT) = Some(cache.fetched_at);
}

fn save_cache(rows: &[RemoteModel], retired: &[RemoteModel], fetched_at: &str) {
    let cache = CachedCatalog {
        fetched_at: fetched_at.to_owned(),
        models: rows.to_vec(),
        retired: retired.to_vec(),
    };
    match serde_json::to_vec(&cache) {
        Ok(bytes) => {
            if let Err(error) =
                crate::core::settings::write_private(&paths::catalog_cache_path(), &bytes)
            {
                tracing::warn!(%error, "catalog-cache.json non écrit");
            }
        }
        Err(error) => tracing::warn!(%error, "catalog-cache.json non sérialisé"),
    }
}

// ---------------------------------------------------------------- rows

/// One row of the Modèles page.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub id: String,
    pub name: String,
    /// `stt` | `scribe` | `imported`
    pub kind: String,
    pub family: String,
    pub size_bytes: u64,
    /// Licence of the weights, shown before any download.
    pub license: String,
    pub license_url: String,
    pub languages: String,
    pub description: String,
    pub installed: bool,
    pub update_available: bool,
    pub active: bool,
    pub busy: bool,
    /// 0..100; 0 when unknown.
    pub percent: i32,
    /// Catalogue ratings, 0–100; `None` = not rated (no bar).
    pub speed: Option<u8>,
    pub accuracy: Option<u8>,
    pub can_remove: bool,
    pub status: String,
}

/// Everything the Modèles page shows: the import first,
/// the catalogue rows that can be installed here, and the installed models the
/// catalogue no longer serves.
pub fn rows() -> Vec<ModelRow> {
    let settings = crate::backend::get()
        .map(|backend| backend.settings())
        .unwrap_or_default();
    let mut rows = Vec::new();

    if let Some(imported) = settings.imported_model.as_ref() {
        rows.push(ModelRow {
            id: "imported".into(),
            name: imported.name.clone(),
            kind: "imported".into(),
            family: imported.family.clone().unwrap_or_else(|| "GGUF".into()),
            size_bytes: imported.size_bytes,
            license: "À vérifier".into(),
            license_url: String::new(),
            languages: String::new(),
            description: format!(
                "Importé depuis {}. La licence de ce fichier est celle de son auteur.",
                imported.source
            ),
            installed: true,
            update_available: false,
            active: true,
            busy: false,
            percent: 100,
            speed: None,
            accuracy: None,
            can_remove: true,
            status: "Utilisé".into(),
        });
    }

    let roots = roots();
    let platform = Platform::current();
    // Scribe rows are listed by backend/scribe.rs (Munrel's catalogue).
    for remote in cached()
        .iter()
        .filter(|row| !is_scribe(row) && offerable(row, &roots, platform))
    {
        rows.push(catalogue_row(remote, false, settings.model_id.as_deref()));
    }
    for remote in retired().into_iter().filter(|row| !is_scribe(row)) {
        let row = catalogue_row(&remote, true, settings.model_id.as_deref());
        // Removed since the last refresh: nothing left to show.
        if row.installed {
            rows.push(row);
        }
    }
    rows
}

/// The live state of one catalogue model in the service.
struct LiveState {
    installed: bool,
    busy: bool,
    percent: i32,
    error: Option<String>,
}

fn live_state(id: &str) -> LiveState {
    let Some(service) = service() else {
        return LiveState {
            installed: false,
            busy: false,
            percent: 0,
            error: None,
        };
    };
    let state = service.state_of(id);
    // While the bytes arrive the installation has no percent of its own: the
    // download summary carries it (the bar stayed at 0 without this).
    let (busy, percent) = match &state.installation {
        ModelInstallState::Installation { progress, .. } => (
            state.installation.is_busy(),
            state
                .download
                .as_ref()
                .and_then(|d| d.percent())
                .map(f64::from)
                .or_else(|| progress.as_ref().and_then(|p| p.percent).map(|p| p as f64))
                .unwrap_or(0.0),
        ),
        _ => (false, 0.0),
    };
    LiveState {
        installed: state.installation.is_installed(),
        busy,
        percent: percent.round() as i32,
        error: state.error.clone(),
    }
}

fn catalogue_row(remote: &RemoteModel, retired: bool, chosen: Option<&str>) -> ModelRow {
    let scribe = is_scribe(remote);
    let state = live_state(&remote.id);
    let update_available = state.installed && service().is_some_and(|s| s.has_update(&remote.id));
    let active = !scribe && state.installed && chosen == Some(remote.id.as_str());
    let (licence, licence_url) = effective_licence(remote);
    ModelRow {
        id: remote.id.clone(),
        name: remote.display_name(),
        kind: if scribe {
            "scribe".into()
        } else {
            "stt".into()
        },
        family: remote.family.clone().unwrap_or_default(),
        size_bytes: remote.size_bytes,
        license: licence.unwrap_or_default(),
        license_url: licence_url,
        languages: remote.language_list().join(", "),
        description: remote.description.clone().unwrap_or_default(),
        installed: state.installed,
        update_available,
        active,
        busy: state.busy,
        percent: state.percent,
        speed: remote.speed,
        accuracy: remote.accuracy,
        can_remove: state.installed,
        status: row_status(&state, active, scribe, retired),
    }
}

/// The status line of a catalogue row (pure, for tests).
fn row_status(state: &LiveState, active: bool, scribe: bool, retired: bool) -> String {
    if let Some(error) = &state.error {
        return format!("Échec : {error}");
    }
    match (state.installed, active, retired) {
        (true, true, true) => "Utilisé · plus au catalogue".to_owned(),
        (true, false, true) => "Plus au catalogue".to_owned(),
        (true, true, false) => "Utilisé".to_owned(),
        (true, false, false) => "Installé".to_owned(),
        _ if state.busy => format!("Téléchargement… {}%", state.percent),
        _ if scribe => "Pour le nettoyage Scribe".to_owned(),
        _ => "Non installé".to_owned(),
    }
}

// ---------------------------------------------------------------- licences

/// The licence identifier and the URL of its text, when the row names them
/// (shown only, never asked: no model waits for an acceptance).
fn effective_licence(row: &RemoteModel) -> (Option<String>, String) {
    let licence = row
        .license
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned);
    let url = row
        .license_url
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    (licence, url.to_owned())
}

/// Whether the last install of this model ended in an error.
pub fn install_failed(id: &str) -> bool {
    let state = live_state(id);
    state.error.is_some() && !state.busy && !state.installed
}

/// Whether any catalogue row is downloading or installing (the UI polls).
pub fn any_busy() -> bool {
    let Some(service) = service() else {
        return false;
    };
    cached()
        .iter()
        .any(|row| service.state_of(&row.id).installation.is_busy())
}

/// Whether any Scribe (post-processing) model is installed.
pub fn scribe_installed() -> bool {
    let Some(service) = service() else {
        return false;
    };
    !munrel_live::scribe::installed_models(&service).is_empty()
}

// ---------------------------------------------------------------- actions

/// Download and install a catalogue model. Refused for a row that is not
/// offered (anymore); no licence to accept first.
pub async fn install(id: &str) -> Result<(), String> {
    let service = service().ok_or("Service des modèles indisponible.")?;
    cached()
        .into_iter()
        .find(|row| row.id == id && offerable(row, service.roots(), Platform::current()))
        .ok_or("Ce modèle n'est pas proposé au catalogue.")?;
    service
        .install_model(id)
        .await
        .map_err(|e| model_error(&e.to_string()))?;
    ensure_langid_companion();
    Ok(())
}

/// Re-download and replace an installed catalogue model with the latest version.
pub async fn update(id: &str) -> Result<(), String> {
    let service = service().ok_or("Service des modèles indisponible.")?;
    cached()
        .into_iter()
        .find(|row| row.id == id && offerable(row, service.roots(), Platform::current()))
        .ok_or("Ce modèle n'est pas proposé au catalogue.")?;
    service
        .install_model_with(id, true)
        .await
        .map_err(|e| model_error(&e.to_string()))?;
    ensure_langid_companion();
    Ok(())
}

pub async fn cancel(id: &str) -> Result<(), String> {
    let service = service().ok_or("Service des modèles indisponible.")?;
    let state = service.state_of(id);
    match state.installation_id {
        Some(installation) => service
            .cancel_installation(&installation)
            .await
            .map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

pub async fn remove(id: &str) -> Result<(), String> {
    let service = service().ok_or("Service des modèles indisponible.")?;
    service.remove_model(id).await.map_err(|e| e.to_string())?;
    // A retired model removed from disk is forgotten for good.
    let mut retired = lock(&RETIRED);
    if retired.iter().any(|row| row.id == id) {
        retired.retain(|row| row.id != id);
        let retired = retired.clone();
        if let Some(at) = fetched_at() {
            save_cache(&cached(), &retired, &at);
        }
    }
    Ok(())
}

fn model_error(message: &str) -> String {
    if message.contains("checksum") || message.contains("Checksum") {
        "Le fichier téléchargé ne correspond pas à son empreinte : téléchargement refusé."
            .to_owned()
    } else {
        format!("Installation impossible : {message}")
    }
}

// ---------------------------------------------------------------- advanced import

/// Adopt a local file: validate it, copy it into the models tree, prove it
/// loads with the real engine, then hand back the record to persist.
///
/// Blocking (the compatibility load compiles Metal shaders on first use):
/// call from a worker thread.
pub fn import_local(source: &Path, family_hint: Option<String>) -> Result<ImportedModel, String> {
    let format = advanced::validate_model_file(source).map_err(|e| e.to_string())?;
    adopt(source, format, family_hint, false)
}

/// Download a Hugging Face direct link into staging, then adopt it.
pub async fn import_hugging_face(url: &str) -> Result<ImportedModel, String> {
    let normalized = advanced::normalize_hugging_face_url(url).map_err(|e| e.to_string())?;
    let name = advanced::file_name_from_url(&normalized).ok_or("Nom de fichier inutilisable.")?;
    let staging = paths::work_dir().join("imports");
    fs::create_dir_all(&staging).map_err(|e| format!("dossier d'import : {e}"))?;
    let staged = staging.join(&name);
    download_to(&normalized, &staged).await?;
    let candidate = staged.clone();
    let result = tokio::task::spawn_blocking(move || {
        let staged = candidate;
        let format = advanced::validate_model_file(&staged).map_err(|e| e.to_string())?;
        adopt(&staged, format, None, true)
    })
    .await
    .map_err(|e| format!("import interrompu : {e}"))?;
    // The staging copy is no longer needed once adopted (the file was copied).
    let _ = fs::remove_file(&staged);
    result
}

/// Copy (or move) a validated file into `models/stt`, hash it, and load it
/// once to prove the engine accepts it. A file the engine rejects is removed
/// again: nothing is adopted on faith.
fn adopt(
    source: &Path,
    format: Format,
    family_hint: Option<String>,
    from_staging: bool,
) -> Result<ImportedModel, String> {
    let file_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(paths::single_component)
        .ok_or("Nom de fichier inutilisable.")?;
    let dir = ModelRoots::new(paths::models_root()).family_dir(ModelKind::Stt);
    fs::create_dir_all(&dir).map_err(|e| format!("dossier des modèles : {e}"))?;
    let destination = unique_destination(&dir, &file_name, source)?;

    if from_staging || destination.as_path() != source {
        // copy to a `.partial` name first so a crash never leaves a file the
        // installer would treat as a complete model.
        let partial = destination.with_extension("partial");
        let _ = fs::remove_file(&partial);
        fs::copy(source, &partial).map_err(|e| format!("copie impossible : {e}"))?;
        fs::rename(&partial, &destination).map_err(|e| format!("installation impossible : {e}"))?;
    }

    let sha256 =
        default_model::sha256_file(&destination).map_err(|e| format!("empreinte : {e}"))?;
    let family = match format {
        Format::Ggml => Some("WhisperCPP".to_owned()),
        // GGUF: the loader reads `general.architecture` from the file.
        Format::Gguf => family_hint,
    };
    let spec = EngineSpec {
        model_path: destination.clone(),
        family: family.clone(),
    };
    if let Err(error) = spec.load() {
        let _ = fs::remove_file(&destination);
        return Err(format!("Ce modèle ne peut pas être chargé : {error}"));
    }
    let size_bytes = fs::metadata(&destination)
        .map(|meta| meta.len())
        .unwrap_or(0);
    Ok(ImportedModel {
        path: destination.to_string_lossy().into_owned(),
        name: file_name,
        family,
        sha256,
        size_bytes,
        source: if from_staging {
            "Hugging Face".to_owned()
        } else {
            source.to_string_lossy().into_owned()
        },
    })
}

/// Never overwrite another model: reuse an identical file, else suffix the
/// stem.
fn unique_destination(dir: &Path, file_name: &str, source: &Path) -> Result<PathBuf, String> {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return Ok(candidate);
    }
    let same = match (
        default_model::sha256_file(&candidate),
        default_model::sha256_file(source),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return Ok(candidate);
    }
    let path = Path::new(file_name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("model");
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("gguf");
    for attempt in 0..1000u32 {
        let candidate = dir.join(format!("{stem}-{attempt}.{extension}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("Trop de fichiers portent ce nom.".into())
}

async fn download_to(url: &str, destination: &Path) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60 * 30))
        .user_agent(concat!("munrel-dictate/", env!("CARGO_PKG_VERSION")));
    #[cfg(target_os = "android")]
    let mut builder = builder;
    #[cfg(target_os = "android")]
    {
        let dir = if std::path::Path::new("/apex/com.android.conscrypt/cacerts").is_dir() {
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
    let client = builder.build().map_err(|e| format!("client HTTP : {e}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("téléchargement : {e}"))?;
    if !response.status().is_success() {
        return Err(format!("le serveur a répondu {}", response.status()));
    }
    if let Some(length) = response.content_length()
        && length > advanced::MAX_IMPORT_BYTES
    {
        return Err("Ce fichier dépasse la taille maximale acceptée.".into());
    }
    let partial = destination.with_extension("partial");
    let mut file = tokio::fs::File::create(&partial)
        .await
        .map_err(|e| format!("écriture : {e}"))?;
    let mut stream = response;
    let mut written: u64 = 0;
    loop {
        let chunk = match stream.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(format!("téléchargement interrompu : {error}"));
            }
        };
        written += chunk.len() as u64;
        if written > advanced::MAX_IMPORT_BYTES {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err("Ce fichier dépasse la taille maximale acceptée.".into());
        }
        if let Err(error) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(format!("écriture : {error}"));
        }
    }
    file.flush().await.map_err(|e| format!("écriture : {e}"))?;
    drop(file);
    tokio::fs::rename(&partial, destination)
        .await
        .map_err(|e| format!("installation : {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(id: &str, family: &str, licence: Option<&str>, url: Option<&str>) -> RemoteModel {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("{id}.gguf"),
            "family": family,
            "url": format!("https://example.com/{id}.gguf"),
            "sha256": "a".repeat(64),
            "sizeBytes": "1000",
            "license": licence,
            "licenseUrl": url,
            "languages": "fr",
        }))
        .unwrap()
    }

    fn state(installed: bool, busy: bool) -> LiveState {
        LiveState {
            installed,
            busy,
            percent: 40,
            error: None,
        }
    }

    #[test]
    fn only_the_scribe_family_the_engine_loads_is_scribe() {
        assert!(is_scribe(&remote("s", "BudgieScribe", None, None)));
        assert!(
            !is_scribe(&remote("s", "Scribe", None, None)),
            "the engine ignores this family"
        );
        assert!(!is_scribe(&remote("w", "WhisperCPP", None, None)));
    }

    #[test]
    fn a_row_publish_would_skip_is_never_offered() {
        let dir = tempfile::tempdir().unwrap();
        let roots = ModelRoots::new(dir.path());
        let platform = Platform::current();
        assert!(offerable(
            &remote("w", "WhisperCPP", Some("MIT"), None),
            &roots,
            platform
        ));
        let mut no_digest = remote("w", "WhisperCPP", None, None);
        no_digest.sha256 = Some("abc".into());
        assert!(!offerable(&no_digest, &roots, platform), "unverifiable");
        let mut http = remote("w", "WhisperCPP", None, None);
        http.url = Some("http://example.com/w.gguf".into());
        assert!(!offerable(&http, &roots, platform));
        assert!(
            !offerable(&remote("l", "llm", None, None), &roots, platform),
            "LLM weights load nowhere here"
        );
        assert!(
            !offerable(&remote("v", "Silero", Some("MIT"), None), &roots, platform),
            "a companion, shipped in the bundle"
        );
        assert!(!offerable(
            &remote("x", "NoSuchFamily", None, None),
            &roots,
            platform
        ));
    }

    #[test]
    fn retired_and_installed_rows_say_so() {
        assert_eq!(
            row_status(&state(true, false), false, false, true),
            "Plus au catalogue"
        );
        assert_eq!(
            row_status(&state(true, false), true, false, true),
            "Utilisé · plus au catalogue"
        );
        assert_eq!(
            row_status(&state(true, false), true, false, false),
            "Utilisé"
        );
        assert_eq!(
            row_status(&state(true, false), false, true, false),
            "Installé"
        );
        assert_eq!(
            row_status(&state(false, true), false, false, false),
            "Téléchargement… 40%"
        );
        assert_eq!(
            row_status(&state(false, false), false, true, false),
            "Pour le nettoyage Scribe"
        );
        let failed = LiveState {
            error: Some("réseau".into()),
            ..state(false, false)
        };
        assert_eq!(row_status(&failed, false, false, false), "Échec : réseau");
    }

    #[test]
    fn a_destination_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.gguf");
        std::fs::write(&source, b"first").unwrap();
        let existing = dir.path().join("model.gguf");
        std::fs::write(&existing, b"other").unwrap();

        let chosen = unique_destination(dir.path(), "model.gguf", &source).unwrap();
        assert_eq!(chosen, dir.path().join("model-0.gguf"));
        assert_ne!(chosen, existing);
    }

    #[test]
    fn an_identical_file_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.gguf");
        std::fs::write(&source, b"same bytes").unwrap();
        let existing = dir.path().join("model.gguf");
        std::fs::write(&existing, b"same bytes").unwrap();
        let chosen = unique_destination(dir.path(), "model.gguf", &source).unwrap();
        assert_eq!(chosen, existing);
    }

    #[test]
    fn the_import_validators_refuse_a_missing_file_before_copying() {
        let dir = tempfile::tempdir().unwrap();
        let error = import_local(&dir.path().join("absent.gguf"), None).unwrap_err();
        assert!(error.contains("introuvable"), "{error}");
    }
}
