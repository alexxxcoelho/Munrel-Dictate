// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The app's runtime state: settings, session, history, the model service and
//! one tokio runtime for blocking/async work.
//!
//! Rules every module follows:
//! * the UI thread never blocks: SQLite-less file I/O is small, but model
//!   loads, HTTP and transcription run on [`Backend::spawn_blocking`] or
//!   [`Backend::spawn`], and results come back with [`ui`];
//! * settings are written through [`Backend::update_settings`] only, which
//!   sanitises and persists in one place;
//! * no network call happens outside an explicit user action: `cloud.rs`
//!   (account, catalogue), `updates.rs` (on request, or at launch once the
//!   user turned the automatic check on) and `telemetry.rs` (after opt-in).

pub mod ai;
pub mod cloud;
pub mod dictation;
pub mod history;
pub mod marketplace;
pub mod models;
pub mod pipeline;
pub mod providers;
pub mod scribe;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod shortcuts;
pub mod take_window;
pub mod telemetry;
pub mod updates;
pub mod upsell;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::core::paths;
use crate::core::settings::{Session, Settings};

pub struct Backend {
    rt: tokio::runtime::Runtime,
    settings: Mutex<Settings>,
    session: Mutex<Option<Session>>,
    /// One-shot startup messages (a corrupt settings file, no model, …).
    notes: Mutex<Vec<String>>,
    pub started_at: std::time::Instant,
}

static BACKEND: OnceLock<Backend> = OnceLock::new();

pub fn get() -> Option<&'static Backend> {
    BACKEND.get()
}

/// Create the backend once. Called before any window exists: it may set
/// environment variables (Scribe sidecar, data roots) and must not run twice.
pub fn init() -> Result<&'static Backend, String> {
    if let Some(backend) = BACKEND.get() {
        return Ok(backend);
    }
    let state_dir = paths::state_dir();
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("dossier de l'application : {e}"))?;
    std::fs::create_dir_all(paths::work_dir()).map_err(|e| format!("dossier de travail : {e}"))?;
    // The history and the session live here: owner only, from the first launch.
    if let Err(error) = crate::core::settings::secure_dir(&state_dir) {
        tracing::warn!(%error, "dossier de données non restreint au propriétaire");
    }

    let mut notes = Vec::new();
    let (mut settings, warning) = Settings::load(&paths::settings_path());
    if let Some(warning) = warning {
        notes.push(warning);
    }
    // The gateway is resolved at load (env, then build: debug → local
    // gateway), never taken from the file; sanitize() still checks it.
    settings.sanitize();
    tracing::info!(gateway = %settings.gateway_url, "gateway");
    if settings.save(&paths::settings_path()).is_err() {
        notes.push("Les réglages n'ont pas pu être enregistrés (disque plein ou droits ?).".into());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("munrel-dictate")
        .enable_all()
        .build()
        .map_err(|e| format!("runtime : {e}"))?;

    // Who is signed in: the session lives in the OS secret store. A session
    // an earlier build kept in a plain file moves there first, then the file
    // is deleted.
    let (session, account_notes) = rt.block_on(cloud::open_session(&paths::session_path()));
    notes.extend(account_notes);

    // The history: the signed-in account's Munrel history (shared with the
    // other Munrel apps of that account), else this app's own folder; the
    // file of earlier versions is brought in once.
    if let Some(session) = session.as_ref() {
        history::use_account(&session.user_id);
    }
    match history::import_legacy() {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "earlier history imported"),
        Err(error) => {
            tracing::warn!(%error, "earlier history not imported");
            notes.push("L'historique des versions précédentes n'a pas pu être repris : nouvel essai au prochain lancement.".into());
        }
    }

    // Build the model service before the first window: the Modèles page and
    // the first take both expect it to answer immediately.
    if let Err(error) = rt.block_on(models::init()) {
        notes.push(error);
    }

    // No speech model ships with the app: the onboarding installs one. Past
    // it, a run with none chosen says where to get one.
    if settings.onboarded && settings.model_id.is_none() && settings.imported_model.is_none() {
        notes.push("Aucun modèle de dictée n'est choisi : installez-en un dans Modèles.".into());
    }

    let backend = Backend {
        rt,
        settings: Mutex::new(settings),
        session: Mutex::new(session),
        notes: Mutex::new(notes),
        started_at: std::time::Instant::now(),
    };
    let backend = BACKEND.get_or_init(|| backend);
    // A version change since the last launch = an installed update (reported
    // only with telemetry on); then the daily check, only if the user turned
    // it on. Neither blocks the start.
    updates::note_launch();
    updates::check_on_launch();
    if backend.signed_in() {
        backend.spawn(async {
            loop {
                if let Err(error) = models::refresh_catalog().await {
                    tracing::debug!(%error, "startup catalogue refresh failed; keeping cached rows");
                }
                #[cfg(not(any(target_os = "ios", target_os = "android")))]
                crate::main_window::notify_model_catalog_refreshed();
                if scribe::available() {
                    scribe::refresh_catalog(|| {
                        #[cfg(not(any(target_os = "ios", target_os = "android")))]
                        crate::main_window::notify_model_catalog_refreshed();
                    });
                }
                tokio::time::sleep(std::time::Duration::from_secs(3 * 3600)).await;
            }
        });
    }
    Ok(backend)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Backend {
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.rt.spawn(future);
    }

    pub fn spawn_blocking<F>(&self, work: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.rt.spawn_blocking(work);
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// Mutate, sanitise, persist, publish. The returned value is what was
    /// written (sanitisation may have changed it).
    pub fn update_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
        let mut guard = lock(&self.settings);
        let mut next = guard.clone();
        change(&mut next);
        next.sanitize();
        next.save(&paths::settings_path())
            .map_err(|e| format!("enregistrement : {e}"))?;
        *guard = next.clone();
        Ok(next)
    }

    pub fn session(&self) -> Option<Session> {
        lock(&self.session).clone()
    }

    /// Who is signed in, as the window shows it. The tokens are already in
    /// the OS secret store (`cloud::Cloud` writes them there).
    pub fn store_session(&self, session: &Session) -> Result<(), String> {
        // First sign-in of this run: the next takes go to the account's
        // history (an account switch needs a restart).
        history::use_account(&session.user_id);
        if let Err(error) = history::import_legacy() {
            tracing::warn!(%error, "earlier history not imported");
        }
        *lock(&self.session) = Some(session.clone());
        Ok(())
    }

    /// Nobody is signed in any more (after `cloud::Cloud::sign_out`, or a
    /// session the gateway refused).
    pub fn clear_session(&self) {
        *lock(&self.session) = None;
    }

    pub fn signed_in(&self) -> bool {
        lock(&self.session).is_some()
    }

    /// Startup messages, consumed once by the window.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notes))
    }

    pub fn push_note(&self, note: impl Into<String>) {
        lock(&self.notes).push(note.into());
    }

    /// Scribe models installed, for the Settings status line.
    pub fn scribe_ready(&self) -> bool {
        scribe::available() && models::scribe_installed()
    }
}

/// Run `work` on the Slint event loop (UI thread).
pub fn ui<F: FnOnce() + Send + 'static>(work: F) {
    let _ = slint::invoke_from_event_loop(work);
}

/// Absolute path of the app root (About page, "révéler" buttons).
pub fn app_root() -> PathBuf {
    paths::app_root()
}

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const ATTRIBUTION: &str = "Powered by Munrel";

/// The progress line of an import event (pure).
pub fn import_line(event: &munrel_live::LiveEvent) -> Option<String> {
    use munrel_live::ImportEvent;
    match event {
        munrel_live::LiveEvent::Import(ImportEvent::Decoding { percent, .. }) => Some(crate::tr!(
            "Décodage du fichier · {} %",
            format!("{percent:.0}")
        )),
        munrel_live::LiveEvent::Import(ImportEvent::ChunkTranscribed { percent, .. }) => Some(
            crate::tr!("Transcription du fichier · {} %", format!("{percent:.0}")),
        ),
        munrel_live::LiveEvent::Import(ImportEvent::Canceled) => Some(crate::tr!("Annulation…")),
        _ => None,
    }
}
