// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Optional AI preset execution, Speak-to-Edit undo stack, the 5 user-chosen
//! AI connections, `AccountSummary` cache, `/go/*` web destinations, and
//! `munrel-dictate://` deep-link handling.
//!
//! Guarantees:
//! * Default preset is `local_clean` (100% local Scribe cleanup, offline).
//! * Only text (transcript / selected text) is sent to an AI provider — never
//!   voice audio.
//! * Any failure (offline, timeout, 401/402, empty balance, limit reached,
//!   empty response) keeps the locally cleaned Scribe text with a
//!   non-destructive notice. The app never silently switches from a user-owned
//!   AI connection to paid Munrel Wallet credits.
//! * On iOS, Wallet top-up / recharge links are suppressed.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use munrel_account_core::go::{
    DEFAULT_WEB_ORIGIN, GoApp, GoDestination, ReturnAction, format_credits, go_url_for_platform,
    parse_return_url,
};
use munrel_account_core::{AccountSummary, AiTransformRequest};
use munrel_live::presets::{self, AiSourceKind, BuiltPrompt, Preset, UndoEntry, UndoStack};
use munrel_live::{TransformProvider, Transformed};

use crate::core::settings::Settings;

use munrel_providers::Chosen;

use super::{cloud, get, providers, telemetry};

/// Minimum interval between automatic window-focus `AccountSummary` refreshes.
const FOCUS_REFRESH_COOLDOWN: Duration = Duration::from_secs(15);

/// Timeout for optional online AI text transformation calls.
const AI_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

static UNDO: OnceLock<Mutex<UndoStack>> = OnceLock::new();
static SUMMARY: OnceLock<Mutex<Option<AccountSummary>>> = OnceLock::new();
static LAST_SUMMARY_REFRESH: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static PENDING_SELECTION: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static SUMMARY_LISTENER: OnceLock<Mutex<Option<Box<dyn Fn(AccountSummary) + Send + Sync>>>> =
    OnceLock::new();

fn undo_slot() -> &'static Mutex<UndoStack> {
    UNDO.get_or_init(|| Mutex::new(UndoStack::default()))
}

fn summary_slot() -> &'static Mutex<Option<AccountSummary>> {
    SUMMARY.get_or_init(|| Mutex::new(None))
}

fn refresh_clock_slot() -> &'static Mutex<Option<Instant>> {
    LAST_SUMMARY_REFRESH.get_or_init(|| Mutex::new(None))
}

fn selection_slot() -> &'static Mutex<Option<String>> {
    PENDING_SELECTION.get_or_init(|| Mutex::new(None))
}

fn listener_slot() -> &'static Mutex<Option<Box<dyn Fn(AccountSummary) + Send + Sync>>> {
    SUMMARY_LISTENER.get_or_init(|| Mutex::new(None))
}

/// Register a UI listener notified whenever `AccountSummary` updates.
pub fn set_summary_listener(listener: impl Fn(AccountSummary) + Send + Sync + 'static) {
    if let Ok(mut slot) = listener_slot().lock() {
        *slot = Some(Box::new(listener));
    }
}

/// Current cached `AccountSummary`, if fetched.
pub fn cached_summary() -> Option<AccountSummary> {
    summary_slot().lock().ok().and_then(|s| s.clone())
}

/// The remaining Wallet balance, rounded, as the account rows show it.
pub fn balance_label(summary: &AccountSummary) -> String {
    crate::tr!("{} crédits", format_credits(summary.balance_credits))
}

/// Configured web origin for account and billing pages.
pub fn web_origin() -> String {
    DEFAULT_WEB_ORIGIN.to_owned()
}

/// Build a whitelisted `/go/<destination>?app=dictate` URL, suppressing
/// Wallet recharge on iOS builds.
pub fn go_url(destination: GoDestination) -> Option<String> {
    go_url_for_platform(
        &web_origin(),
        destination,
        GoApp::Dictate,
        cfg!(target_os = "ios"),
    )
}

/// Whether the Wallet top-up / recharge button may be shown on this platform.
pub fn recharge_allowed() -> bool {
    presets::can_show_wallet_topup(cfg!(target_os = "ios"))
}

/// All available presets (`local_clean` + user-installed/custom presets).
pub fn all_presets(_settings: &Settings) -> Vec<Preset> {
    // Only local Scribe cleanup is built in; AI presets come from the
    // Marketplace or the user's own list.
    let mut all = vec![Preset::local_clean()];
    all.extend(
        munrel_first_run::presets::listed()
            .into_iter()
            .map(|p| Preset {
                id: p.id,
                kind: presets::PresetKind::Custom,
                title: p.name,
                instruction: p.prompt,
                target_language: None,
            }),
    );
    all
}

/// Currently active preset (falls back safely to `local_clean`).
pub fn active_preset(settings: &Settings) -> Preset {
    preset_by_id(settings, &settings.ai_transform)
}

/// An id no preset has any more falls back to the local cleanup.
pub fn preset_by_id(settings: &Settings, id: &str) -> Preset {
    all_presets(settings)
        .into_iter()
        .find(|p| p.id == id.trim())
        .unwrap_or_else(Preset::local_clean)
}

/// The kind of connection the model in use goes through (notices, telemetry).
pub fn active_source() -> AiSourceKind {
    match munrel_providers::snapshot(providers::host()) {
        Ok(snap) if snap.mode == munrel_providers::MANAGED => AiSourceKind::MunrelAccount,
        Ok(snap) if snap.provider == munrel_providers::OPENAI => AiSourceKind::ChatGptOAuth,
        Ok(snap) if snap.provider == munrel_providers::ZAI => AiSourceKind::ZaiApi,
        Ok(snap) if snap.provider == munrel_providers::LOCAL => AiSourceKind::LocalHttp,
        _ => AiSourceKind::PersonalApiKey,
    }
}

/// Clear service label shown on screen so the user always knows where text goes.
pub fn active_service_label(settings: &Settings) -> String {
    let preset = active_preset(settings);
    if !preset.uses_ai() && !settings.speak_to_edit_enabled {
        return crate::tr!("Scribe local (hors ligne)");
    }
    let Ok(snap) = munrel_providers::snapshot(providers::host()) else {
        return crate::tr!("Aucun modèle choisi");
    };
    if snap.mode == munrel_providers::MANAGED {
        return if signed_in() {
            crate::tr!("IA managée Munrel")
        } else {
            crate::tr!("Aucun modèle choisi")
        };
    }
    snap.choices
        .iter()
        .find(|c| c.value == snap.value)
        .map_or_else(|| crate::tr!("Aucun modèle choisi"), |c| c.label.clone())
}

/// What the active preset lacks to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// Munrel's managed AI is chosen and nobody is signed in.
    SignIn,
    /// No AI model is chosen.
    Model,
}

/// What the active preset lacks to run, `None` when it is ready or local.
pub fn missing(settings: &Settings) -> Option<Missing> {
    if !active_preset(settings).uses_ai() {
        return None;
    }
    let snap = munrel_providers::snapshot(providers::host()).ok()?;
    if snap.mode == munrel_providers::MANAGED {
        return (!signed_in()).then_some(Missing::SignIn);
    }
    (!snap.choices.iter().any(|c| c.value == snap.value)).then_some(Missing::Model)
}

fn signed_in() -> bool {
    get().is_some_and(|b| b.signed_in())
}

/// Said instead of calling Munrel's managed AI without an account.
pub fn sign_in_notice() -> String {
    crate::tr!(
        "L’IA managée Munrel demande un compte. Sans compte, utilisez votre propre IA dans Réglages › Modèles."
    )
}

/// Cycle to the next preset (quick switcher shortcut) and return the new one.
pub fn cycle_preset() -> Option<Preset> {
    let backend = get()?;
    let current = backend.settings();
    let list = all_presets(&current);
    if list.is_empty() {
        return None;
    }
    let idx = list
        .iter()
        .position(|p| p.id == current.ai_transform)
        .unwrap_or(0);
    select_preset(&list[(idx + 1) % list.len()].id)
}

/// Make the preset `id` the active one (the notch list, the switcher) and
/// return it; `None` when it no longer exists or cannot be saved.
pub fn select_preset(id: &str) -> Option<Preset> {
    let backend = get()?;
    let next = all_presets(&backend.settings())
        .into_iter()
        .find(|p| p.id == id)?;
    let next_id = next.id.clone();
    let next_kind = next.kind.as_str().to_owned();
    let source = active_source().as_str().to_owned();
    if backend
        .update_settings(|s| s.ai_transform = next_id)
        .is_ok()
    {
        telemetry::ai_preset_selected(next_kind, source);
        return Some(next);
    }
    None
}

/// Store selected text captured prior to dictation for Speak-to-Edit.
pub fn set_pending_selection(selected: Option<String>) {
    if let Ok(mut slot) = selection_slot().lock() {
        *slot = selected
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
}

/// Consume any pending selection captured for Speak-to-Edit when enabled.
pub fn take_selection_for_edit(settings: &Settings) -> Option<String> {
    if !settings.speak_to_edit_enabled {
        return None;
    }
    selection_slot().lock().ok().and_then(|mut s| s.take())
}

/// Most recent Speak-to-Edit undo entry (non-destructive peek).
pub fn last_undo_entry() -> Option<UndoEntry> {
    undo_slot().lock().ok().and_then(|s| s.peek().cloned())
}

/// Pop the latest Speak-to-Edit undo entry so the caller can restore
/// `entry.previous_text`.
pub fn pop_undo_entry() -> Option<UndoEntry> {
    undo_slot().lock().ok().and_then(|mut s| s.pop())
}

/// Store an undo entry (used by Speak-to-Edit and unit tests).
pub fn push_undo_entry(entry: UndoEntry) {
    if let Ok(mut slot) = undo_slot().lock() {
        slot.push(entry);
    }
}

/// Refresh `AccountSummary` asynchronously (e.g., on deep-link return).
pub fn refresh_account_summary() {
    let Some(backend) = get() else { return };
    if !backend.signed_in() {
        return;
    }
    if let Ok(mut clock) = refresh_clock_slot().lock() {
        *clock = Some(Instant::now());
    }
    let gateway = backend.settings().gateway_url;
    backend.spawn(async move {
        let cloud = cloud::Cloud::new(&gateway);
        match cloud.fetch_account_summary().await {
            Ok(summary) => store_summary(summary),
            Err(error) => {
                tracing::debug!(error = %error.user_message(), "account summary refresh failed");
            }
        }
    });
}

/// Debounced refresh triggered when a window regains focus.
pub fn refresh_account_summary_if_stale() {
    let stale = refresh_clock_slot()
        .lock()
        .ok()
        .and_then(|s| *s)
        .is_none_or(|at| at.elapsed() >= FOCUS_REFRESH_COOLDOWN);
    if stale {
        refresh_account_summary();
    }
}

fn store_summary(summary: AccountSummary) {
    if let Ok(mut slot) = summary_slot().lock() {
        *slot = Some(summary.clone());
    }
    if let Ok(slot) = listener_slot().lock()
        && let Some(listener) = slot.as_ref()
    {
        listener(summary);
    }
}

fn apply_balance_update(balance_credits: Option<f64>, usage_percent: Option<f64>) {
    if balance_credits.is_none() && usage_percent.is_none() {
        return;
    }
    let updated = {
        let Ok(mut slot) = summary_slot().lock() else {
            return;
        };
        let mut current = slot.clone().unwrap_or_default();
        if let Some(bal) = balance_credits {
            current.balance_credits = bal;
        }
        if usage_percent.is_some() {
            current.usage_percent = usage_percent;
        }
        *slot = Some(current.clone());
        current
    };
    if let Ok(slot) = listener_slot().lock()
        && let Some(listener) = slot.as_ref()
    {
        listener(updated);
    }
}

/// Handle a `munrel-dictate://` deep-link URL. Returns `true` when recognized.
pub fn handle_deep_link(url: &str) -> bool {
    match parse_return_url(url) {
        Some(ReturnAction::RefreshAccount { .. }) => {
            refresh_account_summary();
            true
        }
        // The ChatGPT sign-in returns to a local port, never through a link.
        Some(ReturnAction::OAuthCallback { .. }) | None => false,
    }
}

/// Build the `TransformProvider` handed to `munrel_live::PostProcess`.
/// Returns `None` for the default `local_clean` preset when there is no
/// Speak-to-Edit selection and no preset can be suggested during the take:
/// zero network activity and zero overhead.
pub fn transform_provider(
    handle: tokio::runtime::Handle,
    settings: Settings,
    selected_text: Option<String>,
    on_notice: impl Fn(String) + Send + Sync + 'static,
) -> Option<TransformProvider> {
    let preset = active_preset(&settings);
    let edit_selection = presets::is_speak_to_edit(selected_text.as_deref()).map(str::to_owned);
    if !preset.uses_ai() && edit_selection.is_none() && !super::dictation::may_suggest_preset() {
        return None;
    }
    let on_notice = std::sync::Arc::new(on_notice);
    Some(std::sync::Arc::new(move |local_text: &str| {
        let started = Instant::now();
        let mut preset = if let Some(live_id) = super::dictation::accepted_live_preset() {
            preset_by_id(&settings, &live_id)
        } else {
            preset.clone()
        };
        if !preset.uses_ai() && edit_selection.is_none() {
            return None;
        }
        if preset.kind == presets::PresetKind::Custom {
            let clipboard = if preset.instruction.contains("{{clipboard}}") {
                munrel_live::delivery::clipboard_text()
            } else {
                String::new()
            };
            let runtime = munrel_first_run::presets::Runtime {
                text: local_text,
                selected_text: selected_text.as_deref().unwrap_or_default(),
                clipboard: &clipboard,
            };
            if let Some(prompt) = munrel_first_run::presets::prompt(&preset.id, runtime) {
                preset.instruction = prompt;
            }
        }
        if settings.transcription_context_enabled {
            append_window_reference(
                &mut preset.instruction,
                super::take_window::reference().as_deref(),
            );
        }
        // The model is read per take: a change applies at once.
        let chosen = handle
            .block_on(munrel_providers::resolve_chosen(providers::host()))
            .map_err(|e| {
                tracing::debug!(error = %e, "no usable AI model");
                crate::tr!("Aucun modèle utilisable : choisissez-en un dans Réglages › Modèles")
            });
        // No request without an account: the local text is delivered.
        if matches!(chosen, Ok(Chosen::Managed(_))) && !signed_in() {
            on_notice(sign_in_notice());
            return None;
        }
        let (source, model_id) = match &chosen {
            Ok(Chosen::Managed(model)) => (AiSourceKind::MunrelAccount, model.clone()),
            Ok(Chosen::Own(route)) => {
                let source = if route.responses {
                    AiSourceKind::ChatGptOAuth
                } else if presets::is_loopback_url(&route.base_url) {
                    AiSourceKind::LocalHttp
                } else {
                    AiSourceKind::PersonalApiKey
                };
                (source, Some(route.model_id.clone()))
            }
            Err(_) => (AiSourceKind::PersonalApiKey, None),
        };
        let outcome = presets::apply_with_fallback(
            &preset,
            source,
            model_id.as_deref(),
            local_text,
            edit_selection.as_deref(),
            started.elapsed().as_millis() as u64,
            |prompt| handle.block_on(call_model(&settings, &preset, chosen, prompt)),
        );
        telemetry::ai_transform_completed(
            preset.kind.as_str().to_owned(),
            source.as_str().to_owned(),
            outcome.used_fallback,
            edit_selection.is_some(),
        );
        if let Some(entry) = outcome.undo_entry {
            push_undo_entry(entry);
        }
        if let Some(notice) = outcome.notice {
            on_notice(notice);
        }
        if outcome.used_fallback {
            return None;
        }
        outcome.step.map(|step| Transformed {
            mode_id: step.mode_id,
            mode_name: step.mode_name,
            output: outcome.delivered_text,
        })
    }))
}

/// Path to the persistent diagnostic log file (never contains transcript text).
pub fn log_path() -> std::path::PathBuf {
    crate::core::paths::state_dir().join("dictate.log")
}

const LOG_MAX_BYTES: usize = 256 * 1024;
const LOG_KEEP_BYTES: usize = 128 * 1024;

fn format_preset_log_line(
    ts: &str,
    preset_id: &str,
    model: &str,
    ok: bool,
    took_ms: u64,
    detail: Option<&str>,
) -> String {
    let status = if ok { "ok" } else { "error" };
    match detail.map(str::trim).filter(|s| !s.is_empty()) {
        Some(msg) => {
            let single = msg.split_whitespace().collect::<Vec<_>>().join(" ");
            format!(
                "{ts} [preset:{preset_id}] model={model} status={status} took_ms={took_ms} detail={single}"
            )
        }
        None => {
            format!("{ts} [preset:{preset_id}] model={model} status={status} took_ms={took_ms}")
        }
    }
}

fn format_decision_log_line(
    ts: &str,
    stage: &str,
    model: &str,
    ok: bool,
    took_ms: u64,
    detail: Option<&str>,
) -> String {
    let status = if ok { "ok" } else { "error" };
    match detail.map(str::trim).filter(|s| !s.is_empty()) {
        Some(msg) => {
            let single = msg.split_whitespace().collect::<Vec<_>>().join(" ");
            format!(
                "{ts} [decision:{stage}] model={model} status={status} took_ms={took_ms} detail={single}"
            )
        }
        None => format!("{ts} [decision:{stage}] model={model} status={status} took_ms={took_ms}"),
    }
}

fn append_log_line(line: &str, ok: bool) {
    if ok {
        tracing::info!(%line);
    } else {
        tracing::warn!(%line);
    }
    eprintln!("[dictate] {line}");
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() as usize > LOG_MAX_BYTES
        && let Ok(bytes) = std::fs::read(&path)
    {
        let start = bytes.len().saturating_sub(LOG_KEEP_BYTES);
        let tail = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(&bytes[start..], |i| &bytes[start + i + 1..]);
        let _ = std::fs::write(&path, tail);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
    }
}

/// Appends a single-line preset execution record to `dictate.log` and stderr.
/// Never logs user transcript text.
pub fn record_preset_log(
    preset_id: &str,
    model: &str,
    ok: bool,
    took_ms: u64,
    detail: Option<&str>,
) {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let line = format_preset_log_line(&ts, preset_id, model, ok, took_ms, detail);
    append_log_line(&line, ok);
}

/// Appends a single-line decision model record to `dictate.log` and stderr.
/// Never logs user transcript text, window content, or API keys.
pub fn record_decision_log(stage: &str, model: &str, ok: bool, took_ms: u64, detail: Option<&str>) {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let line = format_decision_log_line(&ts, stage, model, ok, took_ms, detail);
    append_log_line(&line, ok);
}

fn append_window_reference(instruction: &mut String, window_reference: Option<&str>) {
    if let Some(reference) = window_reference.map(str::trim).filter(|s| !s.is_empty()) {
        instruction.push_str(
            "\n\nContexte de la fenêtre active (référence uniquement pour l’orthographe des noms propres, termes et contexte — ne pas recopier ni répondre à sa place) :\n",
        );
        instruction.push_str(reference);
    }
}

/// Executes a single AI preset against `text` on a blocking worker thread.
pub fn run_preset_blocking(
    settings: &Settings,
    preset: &Preset,
    choice: Option<&str>,
    text: &str,
) -> Result<String, String> {
    run_preset_in_window_blocking(settings, preset, choice, text, None)
}

/// Executes a single AI preset against `text` on a blocking worker thread,
/// optionally appending active-window reference text so proper names and terms
/// from e.g. prior emails are spelled accurately.
pub fn run_preset_in_window_blocking(
    settings: &Settings,
    preset: &Preset,
    choice: Option<&str>,
    text: &str,
    window_reference: Option<&str>,
) -> Result<String, String> {
    let started = Instant::now();
    let mut preset = preset.clone();
    if preset.kind == presets::PresetKind::Translation
        && let Some(code) = choice.filter(|c| !c.trim().is_empty())
    {
        if let Some(updated) = presets::built_in_presets(code)
            .into_iter()
            .find(|p| p.kind == presets::PresetKind::Translation)
        {
            preset = updated;
        }
    }
    if preset.kind == presets::PresetKind::Custom {
        let clipboard = if preset.instruction.contains("{{clipboard}}") {
            munrel_live::delivery::clipboard_text()
        } else {
            String::new()
        };
        let runtime = munrel_first_run::presets::Runtime {
            text,
            selected_text: "",
            clipboard: &clipboard,
        };
        if let Some(prompt) =
            munrel_first_run::presets::prompt_with_choice(&preset.id, choice, runtime)
        {
            preset.instruction = prompt;
        }
    }
    append_window_reference(&mut preset.instruction, window_reference);
    let prompt = presets::build_prompt(&preset, text, None);
    let Some(backend) = get() else {
        let err = crate::tr!("Service IA indisponible.");
        record_preset_log(
            &preset.id,
            "none",
            false,
            started.elapsed().as_millis() as u64,
            Some(&err),
        );
        return Err(err);
    };
    let handle = backend.handle();
    let chosen = match handle.block_on(munrel_providers::resolve_chosen(providers::host())) {
        Ok(chosen) => chosen,
        Err(e) => {
            tracing::debug!(error = %e, "no usable AI model");
            let err =
                crate::tr!("Aucun modèle utilisable : choisissez-en un dans Réglages › Modèles");
            record_preset_log(
                &preset.id,
                "none",
                false,
                started.elapsed().as_millis() as u64,
                Some(&format!("{err} ({e})")),
            );
            return Err(err);
        }
    };
    if matches!(chosen, Chosen::Managed(_)) && !signed_in() {
        let err = sign_in_notice();
        record_preset_log(
            &preset.id,
            "managed",
            false,
            started.elapsed().as_millis() as u64,
            Some("signed out"),
        );
        return Err(err);
    }
    let model_label = match &chosen {
        Chosen::Managed(model) => format!("managed:{}", model.as_deref().unwrap_or("default")),
        Chosen::Own(route) => format!("own:{}", route.model_id),
    };
    let source = match &chosen {
        Chosen::Managed(_) => AiSourceKind::MunrelAccount,
        Chosen::Own(route) => {
            if route.responses {
                AiSourceKind::ChatGptOAuth
            } else if presets::is_loopback_url(&route.base_url) {
                AiSourceKind::LocalHttp
            } else {
                AiSourceKind::PersonalApiKey
            }
        }
    };
    let result = handle
        .block_on(call_model(settings, &preset, Ok(chosen), &prompt))
        .and_then(|out| {
            let trimmed = out.trim().to_owned();
            if trimmed.is_empty() {
                Err(crate::tr!("Le modèle n’a renvoyé aucun texte."))
            } else {
                Ok(trimmed)
            }
        });
    let took_ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(_) => record_preset_log(&preset.id, &model_label, true, took_ms, None),
        Err(err) => record_preset_log(&preset.id, &model_label, false, took_ms, Some(err)),
    }
    telemetry::ai_transform_completed(
        preset.kind.as_str().to_owned(),
        source.as_str().to_owned(),
        result.is_err(),
        false,
    );
    result
}

async fn call_model(
    settings: &Settings,
    preset: &Preset,
    chosen: Result<Chosen, String>,
    prompt: &BuiltPrompt,
) -> Result<String, String> {
    match chosen? {
        Chosen::Own(route) => {
            munrel_providers::turn::complete(
                &route,
                &prompt.system_prompt,
                &prompt.user_prompt,
                AI_REQUEST_TIMEOUT,
            )
            .await
        }
        Chosen::Managed(model) => {
            let cloud = cloud::Cloud::new(&settings.gateway_url);
            let request = AiTransformRequest {
                text: prompt.user_prompt.clone(),
                system_prompt: prompt.system_prompt.clone(),
                preset_id: preset.id.clone(),
                model,
                target_language: preset.target_language.clone(),
            };
            let resp = cloud
                .ai_transform(&request)
                .await
                .map_err(|e| e.user_message())?;
            apply_balance_update(resp.balance_credits, resp.usage_percent);
            Ok(resp.text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_preset_log_line_collapses_newlines_and_omits_empty_detail() {
        assert_eq!(
            format_preset_log_line(
                "2026-12-22 00:10:00",
                "summary",
                "managed:default",
                true,
                420,
                None
            ),
            "2026-12-22 00:10:00 [preset:summary] model=managed:default status=ok took_ms=420"
        );
        assert_eq!(
            format_preset_log_line(
                "2026-12-22 00:10:00",
                "email",
                "own:gpt-5",
                false,
                950,
                Some("HTTP 401\n  bad key")
            ),
            "2026-12-22 00:10:00 [preset:email] model=own:gpt-5 status=error took_ms=950 detail=HTTP 401 bad key"
        );
    }

    #[test]
    fn format_decision_log_line_collapses_newlines_and_omits_empty_detail() {
        assert_eq!(
            format_decision_log_line(
                "2026-12-22 01:40:00",
                "skip",
                "off",
                true,
                0,
                Some("route=off")
            ),
            "2026-12-22 01:40:00 [decision:skip] model=off status=ok took_ms=0 detail=route=off"
        );
        assert_eq!(
            format_decision_log_line(
                "2026-12-22 01:40:00",
                "done",
                "managed:decider",
                true,
                310,
                None
            ),
            "2026-12-22 01:40:00 [decision:done] model=managed:decider status=ok took_ms=310"
        );
        assert_eq!(
            format_decision_log_line(
                "2026-12-22 01:40:00",
                "error",
                "custom:x",
                false,
                120,
                Some("timeout\n  retry")
            ),
            "2026-12-22 01:40:00 [decision:error] model=custom:x status=error took_ms=120 detail=timeout retry"
        );
    }

    #[test]
    fn balance_label_shows_the_rounded_balance_only() {
        let summary = AccountSummary {
            offer_name: "Workspace Pro".into(),
            balance_credits: 6277.9829,
            usage_percent: Some(8.0),
            ..AccountSummary::default()
        };
        assert_eq!(balance_label(&summary), "6\u{00A0}278 crédits");
    }

    #[test]
    fn local_clean_default_runs_a_transform_only_when_a_preset_may_be_suggested() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let settings = Settings::default();
        let provider = transform_provider(rt.handle().clone(), settings, None, |_| {});
        assert_eq!(
            provider.is_some(),
            crate::backend::dictation::may_suggest_preset()
        );
    }

    #[test]
    fn selection_is_only_consumed_when_speak_to_edit_is_enabled() {
        let mut settings = Settings::default();
        set_pending_selection(Some("Hello world".into()));
        assert_eq!(take_selection_for_edit(&settings), None);

        settings.speak_to_edit_enabled = true;
        assert_eq!(
            take_selection_for_edit(&settings).as_deref(),
            Some("Hello world")
        );
        assert_eq!(take_selection_for_edit(&settings), None);
    }

    #[test]
    fn go_url_suppresses_recharge_only_on_ios() {
        assert!(
            go_url_for_platform(
                DEFAULT_WEB_ORIGIN,
                GoDestination::Recharge,
                GoApp::Dictate,
                true
            )
            .is_none()
        );
        assert_eq!(
            go_url_for_platform(
                DEFAULT_WEB_ORIGIN,
                GoDestination::Recharge,
                GoApp::Dictate,
                false
            )
            .as_deref(),
            Some("https://munrel.com/go/recharge?app=dictate")
        );
    }

    #[test]
    fn web_origin_always_points_to_munrel_dot_com() {
        assert_eq!(web_origin(), "https://munrel.com");
        assert_eq!(
            go_url(GoDestination::Upgrade).as_deref(),
            Some("https://munrel.com/go/upgrade?app=dictate")
        );
        assert_eq!(
            go_url(GoDestination::Billing).as_deref(),
            Some("https://munrel.com/go/billing?app=dictate")
        );
        assert_eq!(
            go_url(GoDestination::Account).as_deref(),
            Some("https://munrel.com/go/account?app=dictate")
        );
    }
}
