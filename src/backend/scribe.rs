// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! « Nettoyage Scribe »: the local cleanup of every dictation, on the Scribe
//! model the user installed. One switch, no presets: the engine sends the
//! one fixed control line (`munrel_scribe_runtime::DICTATION_CONTROL`), skips
//! takes too short to be worth it, and keeps the recognised text whenever the
//! guard refuses the output or the pass fails.
//!
//! Model selection and loading are the engine's (`munrel_live::scribe`, the
//! same code the other Munrel apps use); this module only hands the take a
//! provider and stops the sidecar. Nothing here touches the network.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use munrel_live::scribe::{ScribeHost, ScribeProvider, ScribeUnavailable};

static HOST: OnceLock<ScribeHost> = OnceLock::new();

fn host() -> &'static ScribeHost {
    HOST.get_or_init(ScribeHost::new)
}

/// Whether this build can run Scribe at all (in-process on iOS/Android, or sidecar on desktop).
pub fn available() -> bool {
    cfg!(any(target_os = "ios", target_os = "android"))
        || munrel_live::scribe::find_server().is_some()
}

/// Stop the sidecar (quit, or Scribe turned off).
pub fn shutdown() {
    if let Some(host) = HOST.get() {
        host.shutdown();
    }
}

/// Why a take was not cleaned, for the log.
fn reason(unavailable: &ScribeUnavailable) -> String {
    match unavailable {
        ScribeUnavailable::NoRuntime => "no llama-server in this build".to_owned(),
        ScribeUnavailable::NoModel => "no Scribe model for this language".to_owned(),
        ScribeUnavailable::Start(message) => message.clone(),
    }
}

/// What the engine calls once the take's language is known: the cleanup for
/// it (`auto` → `fallback_language`, then French), loading the model when
/// cold. `None` keeps the recognised text.
pub fn provider(fallback_language: String) -> ScribeProvider {
    Arc::new(move |language: &str| {
        let service = crate::backend::models::service()?;
        let handle = crate::backend::get()?.handle();
        let started = std::time::Instant::now();
        match host().cleanup_for(&service, handle, language, &fallback_language) {
            Ok(cleanup) => {
                eprintln!(
                    "[munrel-scribe] provider ready: model={} lang={:?} load_ms={}",
                    cleanup.model_id,
                    cleanup.language,
                    started.elapsed().as_millis()
                );
                Some(cleanup)
            }
            Err(unavailable) => {
                let why = reason(&unavailable);
                eprintln!("[munrel-scribe] provider unavailable ({language}): {why}");
                tracing::warn!(reason = %why, "[Scribe] dictation kept raw");
                None
            }
        }
    })
}

/// Fallback language for Scribe when `auto` is chosen: the configured
/// dictation language if explicit, else the last spoken language, else `"fr"`.
pub fn fallback_language(settings: &crate::core::settings::Settings) -> String {
    for candidate in [
        settings.language.as_str(),
        settings.last_spoken_language.as_deref().unwrap_or(""),
    ] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
            return trimmed.to_owned();
        }
    }
    "fr".to_owned()
}

/// Load Scribe beside a take so Stop finds it warm (desktop only; mobile
/// avoids holding STT and Scribe in RAM at the same time).
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn warm() {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    let settings = backend.settings();
    if !settings.scribe_enabled || !backend.scribe_ready() {
        return;
    }
    let fallback = fallback_language(&settings);
    backend.spawn_blocking(move || {
        let Some(service) = crate::backend::models::service() else {
            return;
        };
        let handle = backend.handle();
        let _ = host().cleanup_for(&service, handle, &fallback, &fallback);
    });
}

/// « Nettoyer » on a dictation kept raw: the same clean-up as a take, on
/// `text` (blocking: a worker thread). Fails with a clear message if Scribe
/// cannot start or rejects the output.
pub fn clean_text(text: &str, language: &str) -> Result<String, String> {
    let service =
        crate::backend::models::service().ok_or_else(|| crate::tr!("Modèles indisponibles."))?;
    let handle = crate::backend::get()
        .ok_or_else(|| crate::tr!("Démarrage incomplet."))?
        .handle();
    let fallback = crate::backend::get()
        .map(|b| fallback_language(&b.settings()))
        .unwrap_or_else(|| "fr".to_owned());
    eprintln!(
        "[munrel-scribe] clean_text start: lang={language} fallback={fallback} bytes={}",
        text.len()
    );
    // On mobile, free the resident speech model (~1.5-2 GB) before loading
    // Scribe so the two models never sit in RAM together (avoids OOM / Jetsam).
    #[cfg(any(target_os = "ios", target_os = "android"))]
    crate::backend::dictation::engine_slot().unload();
    let load_started = std::time::Instant::now();
    let cleanup = host()
        .cleanup_for(&service, handle, language, &fallback)
        .map_err(|unavailable| {
            let why = reason(&unavailable);
            eprintln!("[munrel-scribe] cleanup_for failed: {why}");
            match unavailable {
                ScribeUnavailable::NoModel => {
                    crate::tr!("Installez un modèle Scribe dans Réglages › Texte › Modèles Scribe.")
                }
                ScribeUnavailable::NoRuntime => {
                    crate::tr!("Scribe n’est pas inclus dans cette version.")
                }
                ScribeUnavailable::Start(message) => {
                    crate::tr!("Scribe n’a pas démarré : {}", message)
                }
            }
        })?;
    eprintln!(
        "[munrel-scribe] runtime ready: model={} load_ms={}",
        cleanup.model_id,
        load_started.elapsed().as_millis()
    );
    let effective_language = cleanup.language.as_deref().unwrap_or_else(|| {
        if language.trim().is_empty() || language.eq_ignore_ascii_case("auto") {
            fallback.as_str()
        } else {
            language
        }
    });
    let infer_started = std::time::Instant::now();
    let (cleaned, step) = munrel_live::scribe::clean(&cleanup, text, effective_language);
    let infer_ms = infer_started.elapsed().as_millis();
    eprintln!(
        "[munrel-scribe] clean_text finished: infer_ms={infer_ms} accepted={} changed={} out_bytes={}",
        step.is_some(),
        cleaned != text,
        cleaned.len()
    );
    if step.is_none() {
        return Err(crate::tr!(
            "Scribe n’a pas pu nettoyer ce texte (sortie rejetée ou erreur moteur)."
        ));
    }
    Ok(cleaned)
}

// ---------------------------------------------------------------- catalogue

// The Scribe languages come from the same request as Munrel's
// (`/api/local-models?family=BudgieScribe`, see `Cloud::scribe_catalog`) and
// are registered and installed by the same library code
// (`munrel_model_install::scribe` / `peer`), so both apps show and install
// the same rows into the shared model tree.

static ROWS: Mutex<Vec<munrel_models::CatalogRow>> = Mutex::new(Vec::new());
static FETCHING: AtomicBool = AtomicBool::new(false);
/// A fetch ran to its end (the page leaves « Vérification… »).
static ATTEMPTED: AtomicBool = AtomicBool::new(false);
/// The last fetch failed: why (shown while no row is known).
static FETCH_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cache_path() -> std::path::PathBuf {
    crate::core::paths::state_dir().join("scribe-catalog.json")
}

pub fn attempted() -> bool {
    ATTEMPTED.load(Ordering::SeqCst)
}

pub fn fetch_error() -> Option<String> {
    lock(&FETCH_ERROR).clone()
}

/// Cache first (offline start), then the gateway; registers the rows in the
/// model service. `done` runs on the worker once it is over.
pub fn refresh_catalog(done: impl FnOnce() + Send + 'static) {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    if FETCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    backend.spawn(async move {
        fetch_and_publish().await;
        FETCHING.store(false, Ordering::SeqCst);
        ATTEMPTED.store(true, Ordering::SeqCst);
        done();
    });
}

async fn fetch_and_publish() {
    use munrel_model_install::scribe as catalog;
    let Some(service) = crate::backend::models::service() else {
        *lock(&FETCH_ERROR) = Some(crate::tr!(
            "Service des modèles indisponible : les langues ne peuvent pas être chargées."
        ));
        return;
    };
    if lock(&ROWS).is_empty() {
        let cached = std::fs::read(cache_path()).ok().and_then(|bytes| {
            serde_json::from_slice::<Vec<munrel_models::CatalogRow>>(&bytes).ok()
        });
        if let Some(rows) = cached {
            catalog::publish_catalog(&service, &rows).await;
            *lock(&ROWS) = rows;
        }
    }
    let Some(backend) = crate::backend::get() else {
        return;
    };
    if backend.session().is_none() {
        *lock(&FETCH_ERROR) = Some(crate::tr!(
            "Connectez-vous pour télécharger les modèles du catalogue."
        ));
        return;
    }
    let cloud = crate::backend::cloud::Cloud::new(&backend.settings().gateway_url);
    match cloud.scribe_catalog().await {
        Ok(rows) => {
            // Only the rows the Scribe conversion accepts (Munrel's filter).
            let rows: Vec<_> = rows
                .into_iter()
                .filter(|row| catalog::from_catalog_row(row, service.roots()).is_some())
                .collect();
            if let Ok(bytes) = serde_json::to_vec(&rows)
                && let Err(error) = crate::core::settings::write_private(&cache_path(), &bytes)
            {
                tracing::warn!(%error, "scribe-catalog.json not written");
            }
            catalog::publish_catalog(&service, &rows).await;
            *lock(&ROWS) = rows;
            *lock(&FETCH_ERROR) = None;
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            crate::main_window::notify_model_catalog_refreshed();
        }
        Err(error) => {
            tracing::warn!(error = %error.user_message(), "Scribe catalogue not fetched");
            *lock(&FETCH_ERROR) = Some(crate::tr!(
                "Catalogue des langues Scribe indisponible : {}",
                error.user_message()
            ));
        }
    }
}

/// The cleanup-language rows (installed first), as Munrel builds them.
pub fn rows() -> Vec<munrel_model_install::peer::ModelRow> {
    let service = crate::backend::models::service();
    let catalog_rows = lock(&ROWS).clone();
    munrel_model_install::scribe::peer_rows(
        service.as_ref(),
        &munrel_model_install::peer::PrimaryView::default(),
        &catalog_rows,
    )
}

/// Whether any Scribe language model is currently downloading or installing.
pub fn any_busy() -> bool {
    rows()
        .iter()
        .any(|row| matches!(row.state, munrel_model_install::peer::RowState::Busy { .. }))
}

/// Download a language (Munrel's `peer::install`). The message to show.
pub async fn install_language(id: &str) -> String {
    use munrel_model_install::peer::{self, InstallOutcome};
    let Some(service) = crate::backend::models::service() else {
        return crate::tr!("Le service des modèles démarre, réessayez dans un instant.");
    };
    let name = service
        .descriptor(id)
        .map(|d| d.display_name)
        .unwrap_or_else(|| id.to_owned());
    match peer::install(&service, id).await {
        Ok(InstallOutcome::Started) => crate::tr!("Téléchargement de {} lancé.", name),
        Ok(InstallOutcome::AlreadyInstalled) => crate::tr!("{} est déjà installé.", name),
        Ok(InstallOutcome::AlreadyRunning) => {
            crate::tr!("{} est déjà en cours de téléchargement.", name)
        }
        Ok(InstallOutcome::Adopted) => crate::tr!("{} est déjà sur le disque.", name),
        Err(error) => {
            tracing::warn!(%id, %error, "Scribe language not installed");
            crate::tr!("{} n’a pas pu être installé : {}", name, error)
        }
    }
}

/// Update an installed language (stops the runtime first so the GGUF can be replaced).
pub async fn update_language(id: &str) -> String {
    use munrel_model_install::peer::{self, InstallOutcome};
    let Some(service) = crate::backend::models::service() else {
        return crate::tr!("Le service des modèles démarre, réessayez dans un instant.");
    };
    let name = service
        .descriptor(id)
        .map(|d| d.display_name)
        .unwrap_or_else(|| id.to_owned());
    shutdown();
    match peer::update(&service, id).await {
        Ok(InstallOutcome::Started) => crate::tr!("Mise à jour de {} lancée.", name),
        Ok(InstallOutcome::AlreadyRunning) => {
            crate::tr!("{} est déjà en cours de téléchargement.", name)
        }
        Ok(InstallOutcome::AlreadyInstalled) => crate::tr!("{} est déjà installé.", name),
        Ok(InstallOutcome::Adopted) => crate::tr!("{} est déjà sur le disque.", name),
        Err(error) => {
            tracing::warn!(%id, %error, "Scribe language not updated");
            crate::tr!("{} n’a pas pu être mis à jour : {}", name, error)
        }
    }
}

/// Start downloading a language; `Err` says why it could not start.
pub async fn start_install(id: &str) -> Result<(), String> {
    let Some(service) = crate::backend::models::service() else {
        return Err(crate::tr!(
            "Le service des modèles démarre, réessayez dans un instant."
        ));
    };
    let name = service
        .descriptor(id)
        .map(|d| d.display_name)
        .unwrap_or_else(|| id.to_owned());
    match munrel_model_install::peer::install(&service, id).await {
        Ok(_) => Ok(()),
        Err(error) => {
            tracing::warn!(%id, %error, "Scribe language not installed");
            Err(crate::tr!("{} n’a pas pu être installé : {}", name, error))
        }
    }
}

/// Delete a language (the runtime is stopped first). The message to show.
pub async fn remove_language(id: &str) -> String {
    let Some(service) = crate::backend::models::service() else {
        return crate::tr!("Le service des modèles démarre, réessayez dans un instant.");
    };
    let name = service
        .descriptor(id)
        .map(|d| d.display_name)
        .unwrap_or_else(|| id.to_owned());
    shutdown();
    match munrel_model_install::peer::remove(&service, id).await {
        Ok(()) => crate::tr!("{} supprimé", name),
        Err(error) => {
            tracing::warn!(%id, %error, "Scribe language not removed");
            crate::tr!("{} n’a pas pu être supprimé : {}", name, error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_reads_in_the_log() {
        assert!(reason(&ScribeUnavailable::NoRuntime).contains("llama-server"));
        assert!(reason(&ScribeUnavailable::NoModel).contains("model"));
        assert_eq!(reason(&ScribeUnavailable::Start("boom".into())), "boom");
    }
}
