// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Scribe cleanup of a finished transcript.
//!
//! One `ScribeRuntime::normalize` call, the original text kept whenever the
//! guard rejects the output or inference fails, and a Scribe processing step
//! recorded on success.
//!
//! Model selection and loading: the installed Scribe models
//! ([`installed_models`]), the one for a language ([`model_for_language`]),
//! the bundled `llama-server` ([`find_server`]) and one loaded runtime at a
//! time ([`ScribeHost`]). The host can hand finalize a [`ScribeProvider`] so a
//! cold runtime is loaded for the very take that needs it.
//!
//! Not handled here: the catalog refresh and install (the host's downloads
//! screen), the cloud branch, and the iOS runtime.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use munrel_model_install::munrel_models::{ModelDescriptor, ModelKind};
use munrel_model_install::ModelService;
use munrel_scribe_runtime::{ChunkPlan, ScribeRequest, ScribeRuntime, ScribeRuntimeConfig};

/// What the host hands the session to clean finished text.
#[derive(Clone)]
pub struct ScribeCleanup {
    pub runtime: Arc<ScribeRuntime>,
    /// Runtime the async `normalize` call is driven on (the host's tokio
    /// runtime).
    pub handle: tokio::runtime::Handle,
    /// Catalog id of the loaded Scribe model, recorded on the step.
    pub model_id: String,
    /// Context terms (`[Terms: …]` line), e.g. from the active window.
    pub terms: Vec<String>,
    /// The model's language: used for the control line instead of the
    /// take's (`None` = the take's, `auto` → French).
    pub language: Option<String>,
}

impl ScribeCleanup {
    /// Whether this cleanup may clean a take spoken in `language`. An unknown
    /// language (`auto`) or a model without one accepts anything.
    pub fn serves(&self, language: &str) -> bool {
        language_matches(self.language.as_deref(), language)
    }
}

fn language_matches(model: Option<&str>, spoken: &str) -> bool {
    match (model, canonical_language(spoken).as_str()) {
        (_, "" | "auto") | (None, _) => true,
        (Some(model), spoken) => canonical_language(model) == spoken,
    }
}

/// One processing step, as stored in the entry's `processingSteps`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessingStep {
    pub mode_id: String,
    pub mode_name: String,
    pub output_text: String,
    #[serde(default)]
    pub model_id: Option<String>,
    pub applied_at: String,
    #[serde(default)]
    pub terms: Vec<String>,
    /// How long the pass took (`durationMs`), shown under its version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

pub const SCRIBE_STEP_MODE_ID: &str = "budgie-scribe";

/// A take shorter than this keeps its raw text: Scribe has next to nothing to
/// fix in a sentence or two (punctuation, a filler word), and on such short
/// inputs it can alter words or return empty output, which is then rejected.
/// Skipping also spares a cold model load for a two-second take.
pub const MIN_WORDS_FOR_CLEANUP: usize = 25;

/// Whether `text` is long enough for a Scribe pass to be worth its risk.
pub fn worth_cleaning(text: &str) -> bool {
    text.split_whitespace().count() >= MIN_WORDS_FOR_CLEANUP
}

/// Scribe has no autodetect: "auto" (or nothing) falls back to French, the default.
fn control_language(language: &str) -> &str {
    match language.trim() {
        "" | "auto" => "fr",
        other => other,
    }
}

/// The request Scribe receives for `text`: the fixed dictation control line
/// (`munrel_scribe_runtime::DICTATION_CONTROL`). The ONE place it is built:
/// the cache key of a chunk prefetched during the dictation and the key Stop
/// looks up must be the same prompt, byte for byte.
fn request_for(cleanup: &ScribeCleanup, text: &str, language: &str) -> ScribeRequest {
    munrel_scribe_runtime::dictation_request(
        text,
        control_language(language),
        cleanup.terms.clone(),
    )
}

/// Clean `text` (blocking: drives the async call on `cleanup.handle`; call it
/// from a worker thread, never from inside the runtime). Returns the text to
/// keep and the step, `None` when the original was retained.
pub fn clean(
    cleanup: &ScribeCleanup,
    text: &str,
    language: &str,
) -> (String, Option<ProcessingStep>) {
    if text.trim().is_empty() {
        return (text.to_owned(), None);
    }
    let request = request_for(cleanup, text, language);
    let terms = request.terms.clone();
    let runtime = Arc::clone(&cleanup.runtime);
    // How many chunks the dictation could already have filed: compare with the
    // runtime's "served from the cache" lines to see the prefetch pay off.
    let started = std::time::Instant::now();
    let cached_before = runtime.cached_chunks();
    tracing::info!(
        input_bytes = text.len(),
        prefetchable_chunks = munrel_scribe_runtime::stable_chunks(text).len(),
        cached_chunks = cached_before,
        "[Timing] Scribe pass at Stop started"
    );
    let result = cleanup
        .handle
        .block_on(async move { runtime.normalize(request).await });
    let elapsed_ms = started.elapsed().as_millis();
    match &result {
        Ok(outcome) => tracing::info!(
            input_bytes = text.len(),
            output_bytes = outcome.output.len(),
            elapsed_ms,
            accepted = !outcome.fallback,
            "[Timing] Scribe pass at Stop finished"
        ),
        Err(_) => tracing::info!(
            input_bytes = text.len(),
            elapsed_ms,
            "[Timing] Scribe pass at Stop failed"
        ),
    }
    match result {
        Ok(outcome) if outcome.fallback => {
            #[cfg(any(target_os = "ios", target_os = "android"))]
            eprintln!(
                "[munrel-scribe] output rejected: reason={:?}",
                outcome.fallback_reason
            );
            tracing::warn!(reason = ?outcome.fallback_reason, "[Scribe] output rejected; original retained");
            (text.to_owned(), None)
        }
        Ok(outcome) => {
            let step = ProcessingStep {
                mode_id: SCRIBE_STEP_MODE_ID.into(),
                mode_name: "Scribe".into(),
                output_text: outcome.output.clone(),
                model_id: Some(cleanup.model_id.clone()),
                applied_at: chrono::Utc::now().to_rfc3339(),
                terms,
                duration_ms: Some(elapsed_ms as u64),
            };
            (outcome.output, Some(step))
        }
        Err(error) => {
            #[cfg(any(target_os = "ios", target_os = "android"))]
            eprintln!("[munrel-scribe] inference error: {error}");
            tracing::warn!(%error, "[Scribe] cleanup failed; original retained");
            (text.to_owned(), None)
        }
    }
}

/// Scribe working while the user is still dictating.
///
/// Fed with the committed text after every VAD commit, it normalizes each
/// chunk that can no longer change on a background thread, which files the
/// result in the runtime's chunk cache. Stop then runs [`clean`] unchanged and
/// finds those chunks already done: only the last chunk is left to compute.
/// Nothing here can alter the final text — a chunk that does not match what
/// Stop asks for is just never looked up.
pub struct ScribePrefetch {
    /// Each chunk travels with the instant it was handed out, to measure how
    /// long it waited for the (single) Scribe worker.
    chunks: Option<Sender<(std::time::Instant, String)>>,
    plan: ChunkPlan,
    /// The cleanup resolved at the first chunk. Frozen for the take: its
    /// `[Terms: …]` line is what Stop must send too, or no key would match.
    frozen: Arc<Mutex<Option<ScribeCleanup>>>,
    cancelled: Arc<AtomicBool>,
    began: std::time::Instant,
    scheduled: usize,
    completed: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
}

impl ScribePrefetch {
    /// `None` when nothing could clean the take (no cleanup, no provider).
    /// `language` is the take's configured language (`auto` = unknown yet);
    /// the cleanup's own model language still wins, as in finalize.
    pub fn start(
        scribe: Option<ScribeCleanup>,
        provider: Option<ScribeProvider>,
        language: &str,
    ) -> Option<Self> {
        if scribe.is_none() && provider.is_none() {
            return None;
        }
        let (sender, receiver) = mpsc::channel::<(std::time::Instant, String)>();
        let frozen = Arc::new(Mutex::new(scribe));
        let cancelled = Arc::new(AtomicBool::new(false));
        let completed = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicUsize::new(0));
        let worker = (
            Arc::clone(&frozen),
            Arc::clone(&cancelled),
            language.to_owned(),
            Arc::clone(&completed),
            Arc::clone(&failed),
        );
        let spawned = std::thread::Builder::new().name("scribe-prefetch".into()).spawn(move || {
            let (frozen, cancelled, language, completed, failed) = worker;
            while let Ok((scheduled_at, chunk)) = receiver.recv() {
                if cancelled.load(Ordering::SeqCst) {
                    break;
                }
                // Resolved here, not on the decode thread: a cold model load
                // takes seconds and the speech-to-text must not wait for it.
                let cleanup = {
                    let mut slot = frozen.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.is_none() {
                        *slot = provider.as_ref().and_then(|provider| provider(&language));
                    }
                    slot.clone()
                };
                let Some(cleanup) = cleanup else {
                    // No Scribe for this take: nothing to prefetch, now or later.
                    break;
                };
                let language = cleanup.language.as_deref().unwrap_or(&language);
                let request = request_for(&cleanup, &chunk, language);
                let runtime = Arc::clone(&cleanup.runtime);
                let started = std::time::Instant::now();
                // Waiting here (queue_wait_ms) means the prefetch is slower
                // than the speech: chunks pile up and Stop may find them unfinished.
                let queue_wait_ms = started.duration_since(scheduled_at).as_millis();
                match cleanup.handle.block_on(async move { runtime.prefetch(request).await }) {
                    Ok(()) => {
                        completed.fetch_add(1, Ordering::SeqCst);
                        tracing::info!(
                            input_bytes = chunk.len(),
                            queue_wait_ms,
                            elapsed_ms = started.elapsed().as_millis(),
                            "[Timing] chunk prefetched during the dictation"
                        );
                    }
                    Err(error) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!(%error, queue_wait_ms, "[Scribe] prefetch failed; Stop will compute the chunk");
                    }
                }
            }
        });
        if let Err(error) = spawned {
            tracing::warn!(%error, "[Scribe] prefetch thread could not start");
            return None;
        }
        Some(Self {
            chunks: Some(sender),
            plan: ChunkPlan::new(),
            frozen,
            cancelled,
            began: std::time::Instant::now(),
            scheduled: 0,
            completed,
            failed,
        })
    }

    /// The final rendering of the committed text, minus its last block (whose
    /// closing punctuation the seam logic may still change). Schedules every
    /// chunk that became stable since the last call. Cheap; never blocks.
    pub fn observe(&mut self, committed: &str) {
        let Some(chunks) = self.chunks.as_ref() else {
            return;
        };
        for chunk in self.plan.next_chunks(committed) {
            tracing::info!(
                input_bytes = chunk.len(),
                committed_bytes = committed.len(),
                take_ms = self.began.elapsed().as_millis(),
                "[Timing] chunk stable, handed to the prefetch"
            );
            self.scheduled += 1;
            if chunks.send((std::time::Instant::now(), chunk)).is_err() {
                self.chunks = None;
                return;
            }
        }
    }

    /// Stop: schedule nothing more, drop what is queued (the chunk already
    /// computing finishes — Stop's own request waits behind it, then hits the
    /// cache) and hand back the cleanup the take froze, if one was resolved.
    pub fn finish(mut self) -> Option<ScribeCleanup> {
        self.close();
        let completed = self.completed.load(Ordering::SeqCst);
        let failed = self.failed.load(Ordering::SeqCst);
        tracing::info!(
            scheduled = self.scheduled,
            completed,
            failed,
            // Still queued or computing when Stop arrived.
            pending = self.scheduled.saturating_sub(completed + failed),
            take_ms = self.began.elapsed().as_millis(),
            "[Timing] prefetch closed at Stop"
        );
        self.frozen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn close(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.chunks = None;
    }
}

impl Drop for ScribePrefetch {
    fn drop(&mut self) {
        self.close();
    }
}

/// Resolves the cleanup for a finished take, given its language (`auto` when
/// unknown). Called on the decode thread at finalize time: it may block
/// (cold load). `None` = no cleanup for this take.
pub type ScribeProvider = Arc<dyn Fn(&str) -> Option<ScribeCleanup> + Send + Sync>;

/// One installed Scribe language model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScribeModel {
    pub id: String,
    pub path: PathBuf,
    /// Canonical language (`fr`, `en`…) from the catalog metadata.
    pub language: Option<String>,
}

/// `fr-CH` / `fr_CH` / `FR` → `fr`.
pub fn canonical_language(language: &str) -> String {
    language
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// First catalog language of a descriptor.
pub fn descriptor_language(descriptor: &ModelDescriptor) -> Option<String> {
    descriptor
        .resource
        .metadata
        .get("languages")?
        .as_array()?
        .first()?
        .as_str()
        .map(canonical_language)
}

/// Every Scribe model whose GGUF is on disk, sorted by id: the registry's
/// descriptors, then the files found in the post-processing model folder
/// (`<lang>/*.gguf`) that the registry does not list.
pub fn installed_models(service: &ModelService) -> Vec<ScribeModel> {
    let mut out: Vec<ScribeModel> = service
        .registry()
        .list(ModelKind::PostProcessing)
        .into_iter()
        .filter(|d| d.family.as_deref() == Some("BudgieScribe"))
        .filter_map(|d| {
            let path = service.installed_path(&d.id).filter(|p| p.is_file())?;
            let language = descriptor_language(&d);
            Some(ScribeModel {
                id: d.id,
                path,
                language,
            })
        })
        .collect();
    for model in models_on_disk(&service.roots().family_dir(ModelKind::PostProcessing)) {
        if !out.iter().any(|m| m.path == model.path) {
            out.push(model);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// `<dir>/<lang>/<file>.gguf` (one language per folder).
pub fn models_on_disk(dir: &Path) -> Vec<ScribeModel> {
    let Ok(languages) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for language in languages.flatten() {
        let folder = language.path();
        if !folder.is_dir() {
            continue;
        }
        let code = canonical_language(&language.file_name().to_string_lossy());
        let Ok(files) = std::fs::read_dir(&folder) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let gguf = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
            if gguf && path.is_file() {
                let id = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                out.push(ScribeModel {
                    id,
                    path,
                    language: Some(code.clone()),
                });
            }
        }
    }
    out
}

/// The installed model for `language` (exact language only; `auto`/empty
/// falls back to `fallback`, then French).
pub fn model_for_language<'a>(
    models: &'a [ScribeModel],
    language: &str,
    fallback: &str,
) -> Option<&'a ScribeModel> {
    let wanted = match canonical_language(language).as_str() {
        "" | "auto" => match canonical_language(fallback).as_str() {
            "" | "auto" => "fr".to_owned(),
            other => other.to_owned(),
        },
        other => other.to_owned(),
    };
    models
        .iter()
        .find(|m| m.language.as_deref() == Some(wanted.as_str()))
}

/// The `llama-server` Scribe runs on, in order: the `MUNREL_SCRIBE_SERVER`
/// environment variable (an absolute path to the binary; development builds
/// and hosts that keep the runtime elsewhere set it), then `scribe-runtime/`
/// beside the executable, then `Resources/scribe-runtime/` of the app bundle
/// (macOS). `None` when the host ships no runtime: Scribe is then
/// unavailable and the caller keeps the recogniser text.
pub fn find_server() -> Option<PathBuf> {
    let env = std::env::var_os(SERVER_ENV).map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    server_candidates(env, exe_dir.as_deref())
        .into_iter()
        .find(|p| p.is_file())
}

/// Environment variable naming the `llama-server` binary explicitly.
pub const SERVER_ENV: &str = "MUNREL_SCRIBE_SERVER";

/// Where [`find_server`] looks, in order (pure, for tests).
pub fn server_candidates(env: Option<PathBuf>, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let name = if cfg!(target_os = "windows") {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let mut candidates = Vec::new();
    candidates.extend(env.filter(|path| path.is_absolute()));
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("scribe-runtime").join(name));
        candidates.push(dir.join("../Resources/scribe-runtime").join(name));
    }
    candidates
}

/// Why a take cannot be cleaned (the recogniser text is kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScribeUnavailable {
    /// This build ships no `llama-server` ([`find_server`]).
    NoRuntime,
    /// No Scribe model is installed for the take's language.
    NoModel,
    /// The runtime did not start (the engine's message).
    Start(String),
}

/// One loaded Scribe runtime at a time.
/// Loads are serialized: a second caller waits for the load in flight and
/// reuses it.
pub struct ScribeHost {
    slot: Mutex<Option<(String, Arc<ScribeRuntime>)>>,
}

impl Default for ScribeHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ScribeHost {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    /// The running runtime for `model`, loading it (and retiring another
    /// language) if needed. Blocking, seconds on a cold load: worker thread
    /// only, never inside an async task.
    pub fn runtime(
        &self,
        server: &Path,
        model: &ScribeModel,
    ) -> Result<Arc<ScribeRuntime>, String> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((id, runtime)) = slot.as_ref() {
            if *id == model.id && runtime.is_running() {
                return Ok(Arc::clone(runtime));
            }
        }
        if let Some((_, old)) = slot.take() {
            old.shutdown();
        }
        let started = std::time::Instant::now();
        let runtime = ScribeRuntime::load(ScribeRuntimeConfig::new(server, &model.path))
            .map_err(|e| e.to_string())?;
        tracing::info!(model_id = %model.id, load_ms = started.elapsed().as_millis(), "[Scribe] runtime loaded");
        // Still holding the slot: a take that asks now waits for a warm model.
        let warming = std::time::Instant::now();
        match runtime.warm_up(model.language.as_deref().unwrap_or("fr")) {
            Ok(()) => tracing::info!(
                warm_ms = warming.elapsed().as_millis(),
                "[Scribe] runtime warmed up"
            ),
            Err(error) => {
                tracing::warn!(%error, "[Scribe] warm-up failed; the first pass will be slower")
            }
        }
        let runtime = Arc::new(runtime);
        *slot = Some((model.id.clone(), Arc::clone(&runtime)));
        Ok(runtime)
    }

    /// The runtime already running for `model_id`, without loading.
    pub fn running(&self, model_id: &str) -> Option<Arc<ScribeRuntime>> {
        let slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|(id, rt)| id == model_id && rt.is_running())
            .map(|(_, rt)| Arc::clone(rt))
    }

    /// Id of the model whose runtime is running now (the active model).
    /// Never waits: `None` while a load holds the slot.
    pub fn loaded(&self) -> Option<String> {
        let slot = match self.slot.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        slot.as_ref()
            .filter(|(_, rt)| rt.is_running())
            .map(|(id, _)| id.clone())
    }

    /// The cleanup for a take in `language` (`auto` → `fallback`, then
    /// French): finds the runtime and the installed model, loads it when
    /// cold. Both Munrel apps clean their dictations through this. Blocking:
    /// worker threads only.
    pub fn cleanup_for(
        &self,
        service: &ModelService,
        handle: tokio::runtime::Handle,
        language: &str,
        fallback: &str,
    ) -> Result<ScribeCleanup, ScribeUnavailable> {
        let server = if cfg!(any(target_os = "ios", target_os = "android")) {
            PathBuf::new()
        } else {
            find_server().ok_or(ScribeUnavailable::NoRuntime)?
        };
        let models = installed_models(service);
        let model = model_for_language(&models, language, fallback)
            .cloned()
            .ok_or(ScribeUnavailable::NoModel)?;
        let runtime = self
            .runtime(&server, &model)
            .map_err(ScribeUnavailable::Start)?;
        Ok(ScribeCleanup {
            runtime,
            handle,
            model_id: model.id.clone(),
            terms: Vec::new(),
            language: model.language.clone(),
        })
    }

    /// Stop the loaded runtime (setting turned off, app quitting).
    pub fn shutdown(&self) {
        if let Some((_, runtime)) = self.slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            runtime.shutdown();
        }
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn model(id: &str, language: &str) -> ScribeModel {
        ScribeModel {
            id: id.into(),
            path: PathBuf::from(id),
            language: Some(language.into()),
        }
    }

    #[test]
    fn the_exact_language_wins_and_auto_falls_back() {
        let models = vec![model("scribe-en", "en"), model("scribe-fr", "fr")];
        assert_eq!(
            model_for_language(&models, "en-US", "fr").map(|m| m.id.as_str()),
            Some("scribe-en")
        );
        assert_eq!(
            model_for_language(&models, "auto", "auto").map(|m| m.id.as_str()),
            Some("scribe-fr")
        );
        assert_eq!(
            model_for_language(&models, "", "en").map(|m| m.id.as_str()),
            Some("scribe-en")
        );
        assert_eq!(model_for_language(&models, "de", "fr"), None);
    }

    #[test]
    fn a_cleanup_serves_only_its_own_language() {
        assert!(language_matches(Some("fr"), "fr-CH"));
        assert!(!language_matches(Some("fr"), "en"));
        assert!(!language_matches(Some("fr"), "de"));
        // Nothing known about the take, or about the model: keep it.
        assert!(language_matches(Some("fr"), "auto"));
        assert!(language_matches(None, "en"));
    }

    #[test]
    fn a_short_take_is_not_worth_a_scribe_pass() {
        let words = |n: usize| vec!["mot"; n].join(" ");
        assert!(!worth_cleaning(""));
        assert!(!worth_cleaning("Bonjour."));
        assert!(!worth_cleaning(&words(MIN_WORDS_FOR_CLEANUP - 1)));
        assert!(worth_cleaning(&words(MIN_WORDS_FOR_CLEANUP)));
        // Whitespace, not characters, makes a word.
        assert!(!worth_cleaning(&format!("  {}  \n", words(3))));
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn the_runtime_is_looked_up_only_where_this_app_ships_it() {
        let exe = PathBuf::from(if cfg!(windows) {
            r"C:\app\bin"
        } else {
            "/app/bin"
        });
        let env = PathBuf::from(if cfg!(windows) {
            r"C:\rt\llama-server.exe"
        } else {
            "/rt/llama-server"
        });
        let candidates = server_candidates(Some(env.clone()), Some(&exe));
        assert_eq!(candidates[0], env, "the explicit variable wins");
        assert_eq!(candidates.len(), 3);
        assert!(
            candidates[1].starts_with(&exe)
                && candidates[1].to_string_lossy().contains("scribe-runtime")
        );
        assert!(candidates[2].to_string_lossy().contains("Resources"));
        // Nothing outside the app's own folders (no other product's install).
        for candidate in &candidates[1..] {
            assert!(candidate.starts_with(&exe), "{}", candidate.display());
        }
    }

    #[test]
    fn a_relative_variable_is_ignored() {
        let candidates = server_candidates(Some(PathBuf::from("llama-server")), None);
        assert!(candidates.is_empty());
    }
}
