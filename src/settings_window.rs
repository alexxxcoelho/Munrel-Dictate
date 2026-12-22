// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Réglages: the separate settings window (`ui/settings-window.slint`, the
//! shared settings kit and rail of `munrel-first-run`). This module fills its
//! `SettingsData` global from the settings file and the backend, and turns its
//! callbacks into settings writes and backend calls:
//!
//! * `set-flag(key, on)` — a switch ([`set_flag`]);
//! * `pick(key, index)` — a select ([`pick`]);
//! * `action(id, arg)` — a button ([`action`]);
//! * `hotkey-start` / `hotkey-key` — the shortcut capture
//!   (`munrel_first_run::hotkey::HotkeyField`, then checked and re-armed).
//!
//! The decisions that can go wrong (model lines, sizes, languages)
//! are pure functions, tested below.

use std::cell::RefCell;
use std::sync::Mutex;

use munrel_first_run::hotkey::{self, Capture, HotkeyField};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app;
use crate::backend::history as dictations;
use crate::backend::{self, dictation, models, scribe, shortcuts};
use crate::{
    AboutState, DictionaryEntry, ModelEntry, PickerLayout, PickerOption, PickerSlot, PickerText,
    PresetAsk, RollGlyph, SettingsData, SettingsWindow, tr,
};

/// The rail's section ids, in order.
/// No « Modèles » tab: models live in Dictée, as in Munrel (« models » opens Dictée).
pub const SECTIONS: [&str; 7] = [
    "general",
    "dictation",
    "text",
    "models",
    "data",
    "account",
    "about",
];

/// Dictation language codes of Réglages › Dictée › Langue, in order.
pub const LANGUAGES: [&str; 6] = ["auto", "fr", "en", "de", "es", "it"];

/// Interface languages, in the order of `SettingsData.ui-languages`.
pub const UI_LANGUAGES: [&str; 2] = ["fr", "en"];

const SOURCE_URL: &str = "https://github.com/alexxxcoelho/Munrel-Dictate";
const COMMERCIAL_URL: &str =
    "https://github.com/alexxxcoelho/Munrel-Dictate/blob/main/COMMERCIAL.md";
const MODELS_LICENCE_URL: &str =
    "https://github.com/alexxxcoelho/Munrel-Dictate/blob/main/LICENSE-MODELS.md";
const PRIVACY_URL: &str = "https://munrel.com/privacy";

thread_local! {
    /// The window (kept: closing it only hides it).
    static WINDOW: RefCell<Option<SettingsWindow>> = const { RefCell::new(None) };
    static HOTKEY_FIELD: RefCell<HotkeyField> = RefCell::new(HotkeyField::default());
    /// The ids behind the selects, in their order.
    static INPUT_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static MODEL_CHOICES: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// Réglages › Modèles status line (catalogue, last action).
static MODELS_STATUS: Mutex<String> = Mutex::new(String::new());

fn with_window(work: impl FnOnce(&SettingsWindow)) {
    WINDOW.with(|slot| {
        if let Some(window) = slot.borrow().as_ref() {
            work(window);
        }
    });
}

fn with_data(work: impl FnOnce(SettingsData<'_>)) {
    with_window(|window| work(window.global::<SettingsData>()));
}

fn strings(items: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// Opens the window on `section` (one of [`SECTIONS`]; anything else keeps
/// the current one), creating it the first time.
pub fn open(section: &str) -> Result<(), slint::PlatformError> {
    // « privacy » was a tab: it lives in Compte now.
    let section = match section {
        "privacy" => "account",
        other => other,
    };
    let exists = WINDOW.with(|slot| slot.borrow().is_some());
    if !exists {
        let window = crate::as_unified(SettingsWindow::new)?;
        munrel_first_run::window_chrome!(window, crate::WindowChrome);
        munrel_first_run::hotkey::track_right_alt(window.window());
        install(&window);
        crate::tour::wire_settings(&window);
        WINDOW.with(|slot| *slot.borrow_mut() = Some(window));
        crate::first_run::install();
        munrel_first_run::host::add_audio_view(Box::new(AudioView));
    }
    if SECTIONS.contains(&section) {
        with_data(|g| {
            g.set_section(section.into());
            g.set_subpage("".into());
        });
    }
    refresh();
    crate::models_tab::refresh();
    refresh_catalog_if_stale();
    let mut shown = Ok(());
    with_window(|window| {
        shown = window.show();
        if shown.is_ok() {
            munrel_first_run::chrome::raise(window.window());
        }
    });
    shown?;
    app::note_window_shown("settings");
    Ok(())
}

/// Pushes every value again (settings, account, models, history).
/// Closes the window (signed out: nothing of the account stays on screen).
pub fn hide() {
    with_window(|w| {
        let _ = w.hide();
    });
    app::note_window_hidden("settings");
}

pub fn refresh() {
    let exists = WINDOW.with(|slot| slot.borrow().is_some());
    if !exists {
        return;
    }
    let s = app::settings();
    let backend = backend::get();
    with_data(|g| {
        // Général
        g.set_launch_at_login(s.launch_at_login);
        g.set_show_tips(!s.tips_off);
        g.set_ui_languages(strings(vec!["Français".into(), "English".into()]));
        g.set_ui_language(ui_language_index(&crate::i18n::resolve(&s.ui_language)) as i32);
        g.set_sounds(s.sound_effects);
        g.set_hotkey(strings(hotkey::caps(&s.hotkey)));
        g.set_push_to_talk(s.activation_mode == "push_to_talk");
        // Dictée
        g.set_languages(strings(language_names()));
        g.set_language_current(language_index(&s.language) as i32);
        g.set_normalize_level(s.normalize_level);
        g.set_mute_others(s.mute_other_apps);
        g.set_auto_paste(s.auto_paste);
        g.set_auto_copy(s.auto_copy);
        g.set_restore_clipboard(s.restore_clipboard);
        // Texte
        let ready = backend.is_some_and(|b| b.scribe_ready());
        g.set_scribe_ready(ready);
        g.set_scribe_enabled(s.scribe_enabled && ready);
        // Modèles
        g.set_advanced(s.advanced_mode);
        // Données
        // Confidentialité
        g.set_telemetry_available(crate::core::analytics::is_available());
        g.set_telemetry(s.telemetry_opt_in);
        g.set_install_count(s.install_count_shown());
        // Compte
        let session = backend.and_then(|b| b.session());
        g.set_signed_in(session.is_some());
        g.set_email(session.map(|s| s.masked_email()).unwrap_or_default().into());
        g.set_marketing(s.marketing_consent_at.is_some());
        g.set_is_ios(cfg!(target_os = "ios"));
        g.set_account_recharge_allowed(backend::ai::recharge_allowed());
        if let Some(summary) = backend::ai::cached_summary() {
            apply_summary_to_global(&g, &summary);
        }
        // À propos
        g.set_auto_update_check(s.auto_update_check);
        g.set_auto_update_available(backend::updates::available());
        g.set_version(backend::APP_VERSION.into());
        g.set_update_status(update_status(&backend::updates::state()).into());
    });
    fill_about(&backend::updates::state());
    refresh_ai_settings();
    trigger_decision_models_refresh(false);
    refresh_model_choices();
    refresh_models();
    refresh_dictionary();
    refresh_history_count();
    refresh_devices();
}

/// Every second (app.rs): the models while a download runs or the section
/// shows, and whether Scribe became usable.
pub fn tick() {
    let mut visible_models = false;
    with_window(|window| {
        let g = window.global::<SettingsData>();
        visible_models = window.window().is_visible() && g.get_section() == "dictation";
        if let Some(backend) = backend::get() {
            g.set_scribe_ready(backend.scribe_ready());
        }
    });
    if visible_models || models::any_busy() {
        refresh_models();
    }
}

/// The microphone level of the take in flight (app.rs, ~20 Hz), for the meter.
pub fn set_level(level: f32) {
    with_data(|g| g.set_level(level.clamp(0.0, 1.0)));
    crate::settings_panels::set_level(level);
}

// ---------------------------------------------------------------- wiring

fn install(window: &SettingsWindow) {
    munrel_first_run::install_picker_text!(window; PickerText, PickerOption, PickerLayout, PickerSlot, RollGlyph);
    window.window().on_close_requested(|| {
        app::note_window_hidden("settings");
        slint::CloseRequestResponse::HideWindow
    });
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        window.window().on_winit_window_event(|_, event| {
            if let WindowEvent::Focused(true) = event {
                backend::ai::refresh_account_summary_if_stale();
            }
            EventResult::Propagate
        });
    }
    install_ai_presets(window);
    let g = window.global::<SettingsData>();
    g.on_set_flag(|key, on| set_flag(&key, on));
    g.on_pick(|key, index| pick(&key, index));
    g.on_action(|id, arg| action(&id, &arg));
    g.on_hotkey_start(|| {
        HOTKEY_FIELD.with(|f| f.borrow_mut().start());
        with_data(|g| g.set_hotkey_notice("".into()));
    });
    g.on_hotkey_key(|text, down| hotkey_key(&text, down));
    // The shared panels (Réglages › Dictée…): SettingsStore and ModelsData.
    crate::settings_panels::install(window);
    crate::models_tab::install(window);
    // The Rust-built texts follow the interface language.
    crate::i18n::on_change(refresh);
}

fn install_ai_presets(window: &SettingsWindow) {
    window.global::<PresetAsk>().on_answer(|index| {
        with_window(|w| crate::preset_ask::answer(w.global::<PresetAsk>(), index));
        refresh_ai_settings();
    });
}

fn set_flag(key: &str, on: bool) {
    match key {
        "launch_at_login" => app::save(|s| s.launch_at_login = on),
        "tips" => app::save(|s| s.tips_off = !on),
        "auto_update_check" => app::save(|s| s.auto_update_check = on),
        "sound_effects" => app::save(|s| s.sound_effects = on),
        "normalize_level" => app::save(|s| s.normalize_level = on),
        "mute_other_apps" => app::save(|s| s.mute_other_apps = on),
        "auto_paste" => app::save(|s| s.auto_paste = on),
        "auto_copy" => app::save(|s| s.auto_copy = on),
        "restore_clipboard" => app::save(|s| s.restore_clipboard = on),
        "advanced_mode" => app::save(|s| s.advanced_mode = on),
        "push_to_talk" => {
            app::save(|s| {
                s.activation_mode = if on { "push_to_talk" } else { "toggle" }.to_owned()
            });
            let result = shortcuts::reload();
            with_data(|g| g.set_hotkey_notice(result.err().unwrap_or_default().into()));
        }
        "scribe_enabled" => {
            let ready = backend::get().is_some_and(|b| b.scribe_ready());
            // It can always be turned off; on only once a runtime and a model exist.
            let enabled = on && ready;
            app::save(|s| s.scribe_enabled = enabled);
            with_data(|g| {
                g.set_scribe_enabled(enabled);
                g.set_scribe_ready(ready);
            });
            if !enabled {
                scribe::shutdown();
            }
        }
        "telemetry" => {
            // The choice is always kept, as in Munrel; a build without an
            // analytics key simply sends nothing.
            app::save(|s| {
                s.telemetry_opt_in = on;
                if on {
                    s.ensure_install_id();
                }
            });
            tracing::info!(enabled = on, "telemetry preference changed");
        }
        "install_count" => {
            if let Err(error) = backend::install_count::set_enabled(on) {
                tracing::warn!(%error, "install count choice not saved");
            }
        }
        "marketing" => send_marketing_consent(on),
        "speak_to_edit" => {
            app::save(|s| s.speak_to_edit_enabled = on);
            refresh_ai_settings();
        }
        "decision_enabled" if on && !signed_in() => {
            // The switch goes back to off.
            refresh_ai_settings();
            ask_sign_in("sign-in-suggestions");
        }
        "decision_enabled" => {
            let route = if on {
                munrel_providers::DecisionRoute::Managed {
                    model: String::new(),
                }
            } else {
                munrel_providers::DecisionRoute::Off
            };
            if munrel_providers::save_decision_route(backend::providers::host(), &route).is_ok() {
                backend::telemetry::decision_route_changed(route.mode_name());
            }
            if matches!(route, munrel_providers::DecisionRoute::Managed { .. }) {
                trigger_decision_models_refresh(false);
            }
            refresh_ai_settings();
            crate::main_window::refresh_status();
        }
        other => tracing::warn!(key = other, "settings: unknown switch"),
    }
}

fn pick(key: &str, index: i32) {
    let index = usize::try_from(index).unwrap_or(0);
    match key {
        "ui_language" => {
            let code = UI_LANGUAGES.get(index).copied().unwrap_or("fr");
            app::save(|s| s.ui_language = code.to_owned());
            crate::i18n::apply(code);
            refresh();
        }
        "language" => {
            let code = LANGUAGES.get(index).copied().unwrap_or("auto");
            app::save(|s| s.language = code.to_owned());
        }
        "decision_mode" => {
            let route = if index == 1 {
                let url =
                    with_data_val(|g| g.get_decision_custom_url().to_string()).unwrap_or_default();
                let model = with_data_val(|g| g.get_decision_custom_model().to_string())
                    .unwrap_or_default();
                if munrel_providers::valid_url(&url) && !model.trim().is_empty() {
                    munrel_providers::DecisionRoute::Custom {
                        base_url: url,
                        model,
                    }
                } else {
                    with_data(|g| g.set_decision_mode(1));
                    return;
                }
            } else {
                munrel_providers::DecisionRoute::Managed {
                    model: String::new(),
                }
            };
            if munrel_providers::save_decision_route(backend::providers::host(), &route).is_ok() {
                backend::telemetry::decision_route_changed(route.mode_name());
            }
            if matches!(route, munrel_providers::DecisionRoute::Managed { .. }) {
                trigger_decision_models_refresh(false);
            }
            refresh_ai_settings();
            crate::main_window::refresh_status();
        }
        "decision_model" => {
            let models = backend::providers::cached_decision_models();
            if let Some(model) = models.get(index).cloned() {
                if munrel_providers::save_decision_route(
                    backend::providers::host(),
                    &munrel_providers::DecisionRoute::Managed { model },
                )
                .is_ok()
                {
                    backend::telemetry::decision_route_changed("managed");
                }
                refresh_ai_settings();
                crate::main_window::refresh_status();
            }
        }
        "decision_option" => {
            let managed = backend::providers::cached_decision_models();
            let custom_url =
                with_data_val(|g| g.get_decision_custom_url().to_string()).unwrap_or_default();
            let custom_model =
                with_data_val(|g| g.get_decision_custom_model().to_string()).unwrap_or_default();
            if let Some(route) = munrel_providers::decision_route_for_index(
                index,
                &managed,
                &custom_url,
                &custom_model,
            ) {
                if munrel_providers::save_decision_route(backend::providers::host(), &route).is_ok()
                {
                    backend::telemetry::decision_route_changed(route.mode_name());
                }
                refresh_ai_settings();
                crate::main_window::refresh_status();
            }
        }
        "model" => {
            let choice = MODEL_CHOICES.with(|c| c.borrow().get(index).cloned());
            if let Some((id, kind)) = choice {
                match kind.as_str() {
                    "bundled" => {
                        app::save(|s| {
                            s.model_id = None;
                            s.imported_model = None;
                        });
                        dictation::warm_engine();
                    }
                    // The imported model is already the active one.
                    "imported" => {}
                    _ => select_model(id),
                }
                refresh_models();
                refresh_model_choices();
            }
        }
        "input" => {
            let id = INPUT_IDS
                .with(|ids| ids.borrow().get(index).cloned())
                .unwrap_or_default();
            let id = munrel_live::devices::clean_stored(&id);
            app::save(|s| s.input_device = Some(id).filter(|id| !id.is_empty()));
        }
        "ai_preset" => {
            let s = app::settings();
            let presets = backend::ai::all_presets(&s);
            if let Some(chosen) = presets.get(index) {
                let id = chosen.id.clone();
                let kind = chosen.kind.as_str().to_owned();
                let source = backend::ai::active_source().as_str().to_owned();
                app::save(move |st| st.ai_transform = id);
                backend::telemetry::ai_preset_selected(kind, source);
                crate::notch::refresh_preset();
                refresh_ai_settings();
                with_window(|w| {
                    crate::preset_ask::ask(w.global::<PresetAsk>(), &app::settings().ai_transform);
                });
            }
        }
        "ai_model" => crate::models_tab::pick(index),
        other => tracing::warn!(key = other, "settings: unknown select"),
    }
}

/// The rail's update line: empty while nothing was asked (the plain link).
fn update_status(state: &crate::core::updates::UpdateState) -> String {
    if *state == crate::core::updates::UpdateState::Idle {
        return String::new();
    }
    let (id, args) = state.message_parts();
    crate::i18n::text(id, &args)
}

/// A new update state (backend listener, UI thread).
pub fn set_update_status(state: &crate::core::updates::UpdateState) {
    let text = update_status(state);
    with_data(|g| g.set_update_status(text.into()));
    fill_about(state);
}

/// Réglages › À propos: the shared AboutState (« Version », « Mises à jour »),
/// as Munrel's about.rs fills it.
fn fill_about(state: &crate::core::updates::UpdateState) {
    use crate::core::updates::UpdateState;
    let checked_at = app::settings()
        .update_checked_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| {
            at.with_timezone(&chrono::Local)
                .format("%d/%m %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let distribution = match state {
        UpdateState::Unavailable => "unsupported",
        _ => about_distribution(
            munrel_updater::distribution(),
            backend::updates::available(),
        ),
    };
    let (phase, version, notes, progress) = about_phase(state);
    with_window(|window| {
        let a = window.global::<AboutState>();
        a.set_live(true);
        a.set_version(backend::APP_VERSION.into());
        a.set_build(build_label().into());
        a.set_distribution(distribution.into());
        a.set_update_state(phase.into());
        a.set_update_version(version.into());
        a.set_update_notes(notes.into());
        a.set_update_progress(progress);
        a.set_checked_at(checked_at.into());
    });
}

/// « direct » only when this build can update itself (a key, downloaded from
/// the site); a store build says the store does it; anything else is « not
/// available ».
pub fn about_distribution(
    distribution: munrel_updater::Distribution,
    self_update: bool,
) -> &'static str {
    match distribution {
        munrel_updater::Distribution::Store => "store",
        munrel_updater::Distribution::Direct if self_update => "direct",
        _ => "unsupported",
    }
}

/// AboutState's `update-state`, version, notes and progress (0..1, -1 unknown).
pub fn about_phase(
    state: &crate::core::updates::UpdateState,
) -> (&'static str, String, String, f32) {
    use crate::core::updates::UpdateState;
    match state {
        UpdateState::Idle | UpdateState::Unavailable => {
            ("idle", String::new(), String::new(), -1.0)
        }
        UpdateState::Checking => ("checking", String::new(), String::new(), -1.0),
        UpdateState::UpToDate => ("up-to-date", String::new(), String::new(), -1.0),
        UpdateState::Available { version, notes } => (
            "available",
            version.clone(),
            notes.clone().unwrap_or_default(),
            -1.0,
        ),
        UpdateState::Downloading { version, percent } => (
            "downloading",
            version.clone(),
            String::new(),
            percent.map_or(-1.0, |p| f32::from(p.min(100)) / 100.0),
        ),
        UpdateState::Ready { version, notes } => (
            "ready",
            version.clone(),
            notes.clone().unwrap_or_default(),
            -1.0,
        ),
        UpdateState::Restarting { version } => ("restarting", version.clone(), String::new(), -1.0),
        UpdateState::Failed { .. } => ("error", String::new(), String::new(), -1.0),
    }
}

/// « release · macOS arm64 », as Munrel's À propos.
fn build_label() -> String {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    format!("{profile} · {os} {arch}")
}

fn action(id: &str, arg: &str) {
    match id {
        "tips_reset" => app::save(|s| s.tips_seen.clear()),
        // The rail's link, and À propos › Mises à jour (shared ids with Munrel).
        "check_updates" | "app.check_for_update" => app::check_updates(),
        "app.install_update" => app::install_update(),
        "mic_test" => {
            let device = app::settings().input_device.unwrap_or_default();
            munrel_first_run::host::audio("mic_test", &device);
        }
        "open_url" => app::open_url(arg),
        "open_source" => app::open_url(SOURCE_URL),
        "open_commercial" => app::open_url(COMMERCIAL_URL),
        "open_privacy" => app::open_url(PRIVACY_URL),
        // Compte › « Gérer le compte » / Facturation / Portefeuille via `/go/*`.
        "manage_account" => {
            if let Some(url) = backend::ai::go_url(munrel_account_core::GoDestination::Account) {
                app::open_url(&url);
            }
        }
        "open_upgrade" => {
            if let Some(url) = backend::ai::go_url(munrel_account_core::GoDestination::Upgrade) {
                app::open_url(&url);
            }
        }
        "open_billing" => {
            if let Some(url) = backend::ai::go_url(munrel_account_core::GoDestination::Billing) {
                app::open_url(&url);
            }
        }
        "open_recharge" => {
            if let Some(url) = backend::ai::go_url(munrel_account_core::GoDestination::Recharge) {
                app::open_url(&url);
            }
        }
        "refresh_account" => backend::ai::refresh_account_summary(),
        "delete_account" => delete_account(),
        "ai_preset_hotkey_save" => save_preset_hotkey(arg),
        "ai_undo_edit" => undo_last_edit(),
        "decision_save_custom" => save_decision_custom(),
        "decision_test_custom" => test_decision_custom(),
        "decision_refresh_models" => trigger_decision_models_refresh(true),
        "open_notices" => app::open_notices(),
        "onboarding" => crate::first_run::open_from_start(),
        "model_download" => install_model(arg.to_owned()),
        "model_cancel" => cancel_model(arg.to_owned()),
        "model_remove" => remove_model(arg.to_owned()),
        "model_use" => {
            let kind = models::rows()
                .into_iter()
                .find(|r| r.id == arg)
                .map(|r| r.kind)
                .unwrap_or_default();
            if kind == "bundled" {
                app::save(|s| {
                    s.model_id = None;
                    s.imported_model = None;
                });
                dictation::warm_engine();
                refresh_models();
                refresh_model_choices();
            } else {
                select_model(arg.to_owned());
            }
        }
        "model_details" => {
            let url = models::rows()
                .into_iter()
                .find(|r| r.id == arg)
                .map(|r| r.license_url)
                .unwrap_or_default();
            app::open_url(if url.is_empty() {
                MODELS_LICENCE_URL
            } else {
                &url
            });
        }
        "catalog_refresh" => refresh_catalog(),
        "import_local" => import_local(arg.to_owned()),
        "import_url" => import_url(arg.to_owned()),
        "dictionary_add" => dictionary_add(arg),
        "dictionary_enable" => dictionary_result(munrel_history::dictionary::toggle(arg, true)),
        "dictionary_disable" => dictionary_result(munrel_history::dictionary::toggle(arg, false)),
        "dictionary_delete" => dictionary_result(munrel_history::dictionary::delete(arg)),
        "history_export" => export_history(),
        "history_clear" => clear_history(),
        "data_folder" => {
            if let Some(dir) = dictations::dir().or_else(|| Some(crate::core::paths::state_dir())) {
                reveal(&dir);
            }
        }
        "sign_out" => sign_out(),
        "sign_in" => app::sign_in(),
        other => tracing::warn!(id = other, "settings: unknown action"),
    }
}

// ---------------------------------------------------------------- shortcut

fn hotkey_key(text: &str, down: bool) {
    let result = HOTKEY_FIELD.with(|f| f.borrow_mut().key(text, down, cfg!(target_os = "macos")));
    match result {
        Capture::Chord(chord) => {
            let notice = match shortcuts::check(&chord) {
                Err(message) => message,
                Ok(()) => {
                    app::save(|s| s.hotkey = chord.clone());
                    match shortcuts::reload() {
                        Ok(()) => tr!("Raccourci enregistré."),
                        Err(message) => message,
                    }
                }
            };
            let stored = app::settings().hotkey;
            with_data(|g| {
                g.set_hotkey_capturing(false);
                g.set_hotkey(strings(hotkey::caps(&stored)));
                g.set_hotkey_notice(notice.into());
            });
        }
        Capture::Cancelled => with_data(|g| g.set_hotkey_capturing(false)),
        Capture::Rejected(reason) => {
            with_data(|g| g.set_hotkey_notice(tr!("Raccourci refusé : {}", reason).into()))
        }
        Capture::Listening => {}
    }
}

// ---------------------------------------------------------------- languages

/// Names of [`LANGUAGES`], in the interface language.
fn language_names() -> Vec<String> {
    vec![
        tr!("Détection automatique"),
        "Français".into(),
        "English".into(),
        "Deutsch".into(),
        "Español".into(),
        "Italiano".into(),
    ]
}

/// The row of a stored dictation language (unknown → « auto »).
pub fn language_index(code: &str) -> usize {
    let code = code.trim().to_ascii_lowercase();
    LANGUAGES.iter().position(|c| *c == code).unwrap_or(0)
}

/// The row of an interface language code (`fr`, `en-GB`…; anything but French → English).
pub fn ui_language_index(code: &str) -> usize {
    let short = code
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    UI_LANGUAGES.iter().position(|c| *c == short).unwrap_or(1)
}

// ---------------------------------------------------------------- devices

/// Réglages › Dictée's microphone list and test, as a view of the shared
/// onboarding glue (`munrel_first_run::host`): the same lists, labels, test
/// and notices as the onboarding's microphone step.
struct AudioView;

impl munrel_first_run::host::AudioView for AudioView {
    fn alive(&self) -> bool {
        WINDOW.with(|w| w.borrow().is_some())
    }

    fn set_devices(&self, lists: &munrel_first_run::host::DeviceLists) {
        INPUT_IDS.with(|slot| *slot.borrow_mut() = lists.input_ids.clone());
        let names = lists.input_names.clone();
        let current = lists.input_current;
        with_data(|g| {
            g.set_inputs(strings(names));
            g.set_input_current(current);
        });
    }

    fn set_mic_phase(&self, phase: &str) {
        let phase = phase.to_owned();
        with_data(|g| g.set_mic_test(phase.into()));
    }

    fn set_audio_status(&self, text: &str) {
        let text = text.to_owned();
        with_data(|g| g.set_audio_status(text.into()));
    }

    // « Niveau » moves during the microphone test too, not only while dictating.
    fn set_level(&self, level: f32) {
        set_level(level);
    }
}

/// The microphones, off the UI thread (shared glue).
fn refresh_devices() {
    crate::first_run::install();
    munrel_first_run::host::refresh_devices();
}

// ---------------------------------------------------------------- models

/// One line of Réglages › Modèles, before it becomes a `ModelEntry`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub badge: String,
    pub meta: String,
    pub primary: &'static str,
    pub primary_label: String,
    pub secondary: &'static str,
    pub secondary_label: String,
    pub busy: bool,
    pub progress: f32,
    pub progress_text: String,
    pub failed: bool,
    /// On this computer (« Sur ce Mac ») rather than in the catalogue.
    pub local: bool,
}

/// `bytes` in gigabytes, one decimal, French comma or English point.
pub fn gigabytes(bytes: u64, comma: bool) -> String {
    let value = format!("{:.1}", bytes as f64 / 1e9);
    if comma {
        value.replace('.', ",")
    } else {
        value
    }
}

fn french() -> bool {
    munrel_first_run::i18n::current() == 0
}

fn size_text(bytes: u64) -> String {
    tr!("{} Go", gigabytes(bytes, french()))
}

/// « FR, EN, DE » for a few languages, « 25 langues » for many.
pub fn languages_text(languages: &str, many: impl Fn(usize) -> String) -> String {
    let codes: Vec<String> = languages
        .split(',')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_uppercase)
        .collect();
    if codes.len() > 5 {
        many(codes.len())
    } else {
        codes.join(", ")
    }
}

/// The meta line: what it is for, « embarqué », size, languages.
pub fn model_meta(row: &models::ModelRow, labels: &MetaLabels) -> String {
    let mut parts = vec![if row.kind == "scribe" {
        labels.cleanup.clone()
    } else {
        labels.recognition.clone()
    }];
    if row.kind == "bundled" {
        parts.push(labels.bundled.clone());
    }
    if row.size_bytes > 0 {
        parts.push((labels.size)(row.size_bytes));
    }
    let languages = languages_text(&row.languages, &labels.many_languages);
    if !languages.is_empty() {
        parts.push(languages);
    }
    parts.join(" · ")
}

/// The translated words of a meta line (kept out of [`model_meta`] so it stays pure).
pub struct MetaLabels {
    pub recognition: String,
    pub cleanup: String,
    pub bundled: String,
    pub size: Box<dyn Fn(u64) -> String>,
    pub many_languages: Box<dyn Fn(usize) -> String>,
}

fn meta_labels() -> MetaLabels {
    MetaLabels {
        recognition: tr!("Reconnaissance"),
        cleanup: tr!("Nettoyage"),
        bundled: tr!("embarqué"),
        size: Box::new(size_text),
        many_languages: Box::new(|n| tr!("{} langues", n)),
    }
}

/// What a model row shows and offers (pure).
pub fn model_view(
    row: &models::ModelRow,
    scribe_on: bool,
    labels: &MetaLabels,
    words: &ActionWords,
) -> ModelView {
    let failed = row.status.starts_with("Échec");
    let mut view = ModelView {
        id: row.id.clone(),
        name: row.name.clone(),
        meta: if failed {
            row.status.clone()
        } else {
            model_meta(row, labels)
        },
        failed,
        local: row.installed,
        ..ModelView::default()
    };
    let used = if row.kind == "scribe" {
        row.installed && scribe_on
    } else {
        row.active
    };
    if used {
        view.badge = words.used.clone();
    }
    let mut set = |primary: &'static str, label: &str| {
        view.primary = primary;
        view.primary_label = label.to_owned();
    };
    if row.busy {
        set("cancel", &words.cancel);
        view.busy = true;
        view.progress = (row.percent.clamp(0, 100) as f32) / 100.0;
        let done = row
            .size_bytes
            .saturating_mul(row.percent.clamp(0, 100) as u64)
            / 100;
        view.progress_text = (words.progress)(done, row.size_bytes);
        return view;
    }
    match (row.kind.as_str(), row.installed, row.active) {
        ("bundled", _, true) => set("details", &words.details),
        ("bundled", _, false) => set("use", &words.use_it),
        ("imported", _, _) => set("remove", &words.remove),
        ("scribe", true, _) => set("remove", &words.remove),
        (_, true, true) => set("remove", &words.remove),
        (_, true, false) => {
            set("use", &words.use_it);
            view.secondary = "remove";
            view.secondary_label = words.remove.clone();
        }
        _ => set("download", &words.download),
    }
    view
}

/// The translated words of the model actions.
pub struct ActionWords {
    pub used: String,
    pub details: String,
    pub use_it: String,
    pub remove: String,
    pub download: String,
    pub cancel: String,
    pub progress: Box<dyn Fn(u64, u64) -> String>,
}

fn action_words() -> ActionWords {
    ActionWords {
        used: tr!("Utilisé"),
        details: tr!("Détails"),
        use_it: tr!("Utiliser"),
        remove: tr!("Supprimer"),
        download: tr!("Télécharger"),
        cancel: tr!("Annuler"),
        progress: Box::new(|done, total| {
            tr!(
                "{} / {} Go",
                gigabytes(done, french()),
                gigabytes(total, french())
            )
        }),
    }
}

fn entry(view: &ModelView) -> ModelEntry {
    ModelEntry {
        id: view.id.as_str().into(),
        name: view.name.as_str().into(),
        badge: view.badge.as_str().into(),
        meta: view.meta.as_str().into(),
        primary: view.primary.into(),
        primary_label: view.primary_label.as_str().into(),
        secondary: view.secondary.into(),
        secondary_label: view.secondary_label.as_str().into(),
        busy: view.busy,
        progress: view.progress,
        progress_text: view.progress_text.as_str().into(),
        failed: view.failed,
    }
}

/// « 2,9 Go sur ce Mac »: what the installed models take.
fn disk_usage(rows: &[models::ModelRow]) -> String {
    let total: u64 = rows
        .iter()
        .filter(|r| r.installed)
        .map(|r| r.size_bytes)
        .sum();
    if total == 0 {
        return String::new();
    }
    if cfg!(target_os = "macos") {
        tr!("{} sur ce Mac", size_text(total))
    } else {
        tr!("{} sur ce PC", size_text(total))
    }
}

fn models_status_line() -> String {
    let current = MODELS_STATUS.lock().map(|s| s.clone()).unwrap_or_default();
    if !current.is_empty() {
        return current;
    }
    if models::is_refreshing() {
        tr!("Mise à jour du catalogue…")
    } else if let Some(at) = models::fetched_at() {
        tr!(
            "{} modèle(s) approuvé(s) · catalogue du {}",
            models::cached().len(),
            app::short_date(&at)
        )
    } else {
        tr!("Catalogue jamais chargé.")
    }
}

fn refresh_models() {
    let rows = models::rows();
    let scribe_on = app::settings().scribe_enabled;
    let labels = meta_labels();
    let words = action_words();
    let views: Vec<ModelView> = rows
        .iter()
        .map(|row| model_view(row, scribe_on, &labels, &words))
        .collect();
    let local: Vec<ModelEntry> = views.iter().filter(|v| v.local).map(entry).collect();
    let catalog: Vec<ModelEntry> = views.iter().filter(|v| !v.local).map(entry).collect();
    let usage = disk_usage(&rows);
    let status = models_status_line();
    with_data(|g| {
        g.set_local_models(ModelRc::new(VecModel::from(local)));
        g.set_catalog_models(ModelRc::new(VecModel::from(catalog)));
        g.set_disk_usage(usage.into());
        g.set_models_status(status.into());
        g.set_models_refreshing(models::is_refreshing());
    });
}

/// Réglages › Dictée › Modèle vocal: the installed speech models.
fn refresh_model_choices() {
    let rows: Vec<models::ModelRow> = models::rows()
        .into_iter()
        .filter(|r| r.installed && r.kind != "scribe")
        .collect();
    let current = rows.iter().position(|r| r.active).unwrap_or(0) as i32;
    let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    MODEL_CHOICES.with(|c| {
        *c.borrow_mut() = rows
            .iter()
            .map(|r| (r.id.clone(), r.kind.clone()))
            .collect()
    });
    with_data(|g| {
        g.set_model_names(strings(names));
        g.set_model_current(current);
    });
}

fn set_models_status(status: String) {
    *MODELS_STATUS.lock().unwrap_or_else(|p| p.into_inner()) = status;
    refresh_models();
}

fn refresh_catalog_if_stale() {
    if !models::refreshed_this_session() && !models::is_refreshing() {
        refresh_catalog();
    }
}

pub(crate) fn refresh_catalog() {
    let Some(backend) = backend::get() else {
        return;
    };
    set_models_status(tr!("Mise à jour du catalogue…"));
    with_data(|g| g.set_models_refreshing(true));
    backend.spawn(async move {
        let result = models::refresh_catalog().await;
        backend::ui(move || {
            with_data(|g| g.set_models_refreshing(false));
            match result {
                Ok(count) => {
                    with_data(|g| g.set_import_error("".into()));
                    set_models_status(tr!("{} modèle(s) approuvé(s).", count));
                }
                Err(error) => set_models_status(error),
            }
            crate::settings_panels::refresh_models();
        });
    });
}

fn install_model(id: String) {
    let Some(backend) = backend::get() else {
        return;
    };
    set_models_status(tr!("Installation…"));
    backend.spawn(async move {
        let result = models::install(&id).await;
        backend::ui(move || match result {
            Ok(()) => set_models_status(tr!("Téléchargement lancé.")),
            Err(error) => set_models_status(error),
        });
    });
}

fn cancel_model(id: String) {
    let Some(backend) = backend::get() else {
        return;
    };
    backend.spawn(async move {
        let result = models::cancel(&id).await;
        backend::ui(move || match result {
            Ok(()) => refresh_models(),
            Err(error) => set_models_status(error),
        });
    });
}

fn remove_model(id: String) {
    let Some(backend) = backend::get() else {
        return;
    };
    let imported = app::settings().imported_model;
    let is_imported = imported
        .as_ref()
        .is_some_and(|i| i.name == id || id == "imported");
    if is_imported {
        if let Some(imported) = imported {
            backend.spawn_blocking(move || {
                let path = std::path::PathBuf::from(&imported.path);
                // Only a copy the import made is deleted, never the user's file.
                if path.starts_with(crate::core::paths::models_root()) {
                    let _ = std::fs::remove_file(&path);
                }
            });
        }
        app::save(|s| s.imported_model = None);
        refresh_models();
        refresh_model_choices();
        return;
    }
    backend.spawn(async move {
        let result = models::remove(&id).await;
        backend::ui(move || {
            if let Err(error) = result {
                set_models_status(error);
            }
            if app::settings().model_id.as_deref() == Some(id.as_str()) {
                app::save(|s| s.model_id = None);
            }
            refresh_models();
            refresh_model_choices();
        });
    });
}

fn select_model(id: String) {
    app::save(|s| {
        s.model_id = Some(id.clone());
        s.imported_model = None;
    });
    dictation::warm_engine();
    set_models_status(tr!("Modèle actif pour la prochaine dictée."));
    refresh_model_choices();
}

fn import_done(result: Result<crate::core::settings::ImportedModel, String>) {
    with_data(|g| g.set_importing(false));
    match result {
        Ok(imported) => {
            app::save(|s| {
                s.imported_model = Some(imported.clone());
                s.model_id = None;
            });
            dictation::warm_engine();
            with_data(|g| g.set_import_error("".into()));
            set_models_status(tr!("Modèle importé et actif."));
            refresh_model_choices();
        }
        Err(error) => with_data(|g| g.set_import_error(error.into())),
    }
}

fn import_local(path: String) {
    let Some(backend) = backend::get() else {
        return;
    };
    with_data(|g| {
        g.set_importing(true);
        g.set_import_error("".into());
    });
    backend.spawn_blocking(move || {
        let result = models::import_local(&std::path::PathBuf::from(path.trim()), None);
        backend::ui(move || import_done(result));
    });
}

fn import_url(url: String) {
    let Some(backend) = backend::get() else {
        return;
    };
    with_data(|g| {
        g.set_importing(true);
        g.set_import_error("".into());
    });
    backend.spawn(async move {
        let result = models::import_hugging_face(url.trim()).await;
        backend::ui(move || import_done(result));
    });
}

// ---------------------------------------------------------------- dictionary

fn refresh_dictionary() {
    let rows = munrel_history::dictionary::list().unwrap_or_default();
    let entries: Vec<DictionaryEntry> = rows
        .iter()
        .map(|r| DictionaryEntry {
            id: r.id.as_str().into(),
            source: r.source_pattern.as_str().into(),
            replacement: r.replacement.as_str().into(),
            enabled: r.is_enabled,
        })
        .collect();
    with_data(|g| g.set_dictionary(ModelRc::new(VecModel::from(entries))));
}

/// A dictionary error code, in words.
fn dictionary_error(code: &str) -> String {
    match code {
        "empty_source" => tr!("Saisissez le mot entendu."),
        "duplicate" | "duplicate_source" => tr!("Ce mot est déjà dans le dictionnaire."),
        other => tr!("Dictionnaire non enregistré : {}", other),
    }
}

fn dictionary_result<T>(result: munrel_history::Result<T>) {
    let error = result
        .err()
        .map(|e| dictionary_error(&e.0))
        .unwrap_or_default();
    with_data(|g| g.set_dictionary_error(error.into()));
    refresh_dictionary();
}

fn dictionary_add(arg: &str) {
    let (source, replacement) = arg.split_once('\n').unwrap_or((arg, ""));
    let draft = munrel_history::dictionary::Draft {
        source_pattern: source.trim().to_owned(),
        replacement: replacement.trim().to_owned(),
        case_sensitive: false,
        whole_word: true,
        scope: "global".into(),
        scope_value: String::new(),
    };
    dictionary_result(munrel_history::dictionary::add(&draft));
}

// ---------------------------------------------------------------- history

/// The ids and dates of the history (newest first), off the UI thread.
fn history_entries() -> Vec<(String, String)> {
    dictations::list("")
        .into_iter()
        .map(|row| (row.id, row.created_at))
        .collect()
}

fn refresh_history_count() {
    let count = dictations::list("").len() as i32;
    with_data(|g| g.set_history_count(count));
}

fn clear_history() {
    let Some(backend) = backend::get() else {
        return;
    };
    backend.spawn_blocking(|| {
        let mut failed = None;
        // The list holds at most 1 000 rows: go round until it is empty.
        for _ in 0..1_000 {
            let ids: Vec<String> = history_entries().into_iter().map(|(id, _)| id).collect();
            if ids.is_empty() {
                break;
            }
            for id in &ids {
                if let Err(error) = dictations::delete(id) {
                    failed = Some(error);
                }
            }
            if failed.is_some() {
                break;
            }
        }
        backend::ui(move || {
            let status = match failed {
                Some(error) => tr!("Effacement incomplet : {}", error),
                None => tr!("Historique effacé."),
            };
            with_data(|g| g.set_data_status(status.into()));
            refresh_history_count();
        });
    });
}

/// The history as one Markdown document (pure).
pub fn history_markdown(title: &str, rows: &[(String, String)]) -> String {
    let mut out = format!("# {title}\n");
    for (when, text) in rows {
        out.push_str(&format!("\n## {when}\n\n{}\n", text.trim()));
    }
    out
}

fn export_history() {
    let Some(backend) = backend::get() else {
        return;
    };
    backend.spawn_blocking(|| {
        let rows: Vec<(String, String)> = dictations::list("")
            .into_iter()
            .map(|row| {
                let when = chrono::DateTime::parse_from_rfc3339(&row.created_at)
                    .map(|at| {
                        at.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or(row.created_at);
                (when, row.text)
            })
            .collect();
        let document = history_markdown("Munrel Dictate", &rows);
        let written = munrel_history::export::write_file(
            &munrel_history::export::downloads_dir(),
            "Munrel Dictate",
            "md",
            document.as_bytes(),
        );
        backend::ui(move || {
            let status = match written {
                Ok(path) => {
                    reveal(&path);
                    tr!("Exporté : {}", path.display())
                }
                Err(error) => tr!("Export impossible : {}", error),
            };
            with_data(|g| g.set_data_status(status.into()));
        });
    });
}

// ---------------------------------------------------------------- account

fn sign_out() {
    let Some(backend) = backend::get() else {
        return;
    };
    let cloud = backend::cloud::Cloud::new(&backend.settings().gateway_url);
    with_data(|g| g.set_account_busy(true));
    backend.spawn(async move {
        let result = cloud.sign_out().await;
        backend::cloud::forget_cached_decision_credential().await;
        backend::ui(move || {
            with_data(|g| g.set_account_busy(false));
            match result {
                Ok(()) => {
                    app::account_left();
                }
                Err(error) => with_data(|g| g.set_account_message(error.user_message().into())),
            }
        });
    });
}

fn delete_account() {
    let Some(backend) = backend::get() else {
        return;
    };
    let cloud = backend::cloud::Cloud::new(&backend.settings().gateway_url);
    with_data(|g| {
        g.set_account_busy(true);
        g.set_account_message("".into());
    });
    backend.spawn(async move {
        let result = cloud.delete_account().await;
        backend::cloud::forget_cached_decision_credential().await;
        backend::ui(move || {
            with_data(|g| g.set_account_busy(false));
            match result {
                Ok(()) => {
                    app::account_left();
                }
                Err(error) => with_data(|g| g.set_account_message(error.user_message().into())),
            }
        });
    });
}

/// An RFC 3339 date in the interface language (`17 janvier 2027`), local time.
fn long_date(iso: &str) -> Option<String> {
    use chrono::Datelike;
    let months = [
        tr!("janvier"),
        tr!("février"),
        tr!("mars"),
        tr!("avril"),
        tr!("mai"),
        tr!("juin"),
        tr!("juillet"),
        tr!("août"),
        tr!("septembre"),
        tr!("octobre"),
        tr!("novembre"),
        tr!("décembre"),
    ];
    let date = chrono::DateTime::parse_from_rfc3339(iso)
        .ok()?
        .with_timezone(&chrono::Local);
    Some(tr!(
        "{0} {1} {2}",
        date.day(),
        months[date.month0() as usize],
        date.year()
    ))
}

/// Update AccountSummary fields in the Settings window.
pub fn set_account_summary(summary: &munrel_account_core::AccountSummary) {
    let summary = summary.clone();
    with_data(|g| apply_summary_to_global(&g, &summary));
}

fn apply_summary_to_global(g: &SettingsData<'_>, summary: &munrel_account_core::AccountSummary) {
    let plan = if summary.offer_name.trim().is_empty() {
        match summary.offer_id.as_str() {
            "free" => "Munrel Free".to_owned(),
            "core" => "Munrel Core".to_owned(),
            "cloud_dev" => "Munrel Dev".to_owned(),
            "cloud_power" => "Munrel Power".to_owned(),
            "ai_starter" => "Munrel AI Starter".to_owned(),
            "ai_pro" => "Munrel AI Pro".to_owned(),
            "ai_max" => "Munrel AI Max".to_owned(),
            _ if summary.includes_managed_ai => "Munrel AI".to_owned(),
            _ => tr!("Portefeuille Munrel"),
        }
    } else {
        summary.offer_name.clone()
    };
    g.set_account_plan_label(plan.into());
    g.set_account_credits_label(backend::ai::balance_label(summary).into());
    g.set_account_reset_label(
        summary
            .renews_at
            .as_deref()
            .and_then(long_date)
            .unwrap_or_default()
            .into(),
    );
    let usage = summary
        .usage_percent
        .filter(|v| v.is_finite())
        .map(|v| format!("{:.0} %", v.clamp(0.0, 100.0)))
        .unwrap_or_default();
    g.set_account_usage_label(usage.into());
    g.set_account_ai_included(summary.includes_managed_ai);
    g.set_account_banner(summary.status_banner.clone().unwrap_or_default().into());
    g.set_account_recharge_allowed(backend::ai::recharge_allowed());
}

fn set_ai_status(text: String) {
    with_data(|g| g.set_ai_status(text.into()));
}

fn save_preset_hotkey(raw: &str) {
    let trimmed = raw.trim();
    match shortcuts::check_preset_hotkey(trimmed) {
        Ok(()) => {
            let chord = trimmed.to_owned();
            app::save(move |s| s.ai_transform_hotkey = chord);
            let reload = shortcuts::reload();
            set_ai_status(
                reload
                    .err()
                    .unwrap_or_else(|| tr!("Raccourci de preset enregistré.")),
            );
        }
        Err(error) => set_ai_status(error),
    }
    refresh_ai_settings();
}

fn undo_last_edit() {
    if let Some(entry) = backend::ai::pop_undo_entry() {
        app::copy_to_clipboard(entry.previous_text);
        set_ai_status(tr!("Texte précédent restauré dans le presse-papiers."));
    }
    refresh_ai_settings();
}

pub(crate) fn refresh_ai_settings() {
    let s = app::settings();
    let presets = backend::ai::all_presets(&s);
    let preset_names: Vec<String> = presets.iter().map(|p| p.title.clone()).collect();
    let preset_current = presets
        .iter()
        .position(|p| p.id == s.ai_transform)
        .unwrap_or(0) as i32;
    let service_label = backend::ai::active_service_label(&s);
    let can_undo = backend::ai::last_undo_entry().is_some();

    with_window(|w| {
        w.global::<crate::AiModelsData>()
            .set_signed_out(!signed_in())
    });
    with_data(|g| {
        g.set_ai_preset_names(strings(preset_names));
        g.set_ai_preset_current(preset_current);
        g.set_ai_service_label(service_label.into());
        g.set_ai_preset_hotkey(s.ai_transform_hotkey.into());
        g.set_speak_to_edit(s.speak_to_edit_enabled);
        g.set_can_undo_edit(can_undo);
        g.set_is_ios(cfg!(target_os = "ios"));
        g.set_account_recharge_allowed(backend::ai::recharge_allowed());
        let route = backend::providers::decision_route();
        let managed = backend::providers::cached_decision_models();
        let details = backend::providers::cached_decision_details();
        let free_word = crate::tr!("Gratuit");
        let managed_labels = backend::providers::cached_decision_model_labels(&free_word);
        let custom_url_cur =
            if let munrel_providers::DecisionRoute::Custom { base_url, .. } = &route {
                base_url.clone()
            } else {
                g.get_decision_custom_url().to_string()
            };
        let custom_model_cur = if let munrel_providers::DecisionRoute::Custom { model, .. } = &route
        {
            model.clone()
        } else {
            g.get_decision_custom_model().to_string()
        };
        let mut picker_items: Vec<crate::PickerOption> = Vec::new();
        picker_items.push(crate::PickerOption {
            id: "off".into(),
            label: crate::tr!("Désactivé").into(),
            description: crate::tr!("Ne pas utiliser de modèle de décision").into(),
            ..Default::default()
        });
        let managed_group = crate::tr!("Munrel Managed AI");
        if managed.is_empty() {
            picker_items.push(crate::PickerOption {
                id: "managed:default".into(),
                label: crate::tr!("Modèle par défaut").into(),
                description: crate::tr!("Choisi automatiquement par Munrel").into(),
                group: managed_group.clone().into(),
                ..Default::default()
            });
        } else {
            for id in &managed {
                let name = munrel_providers::decision_model_name(id, &details);
                let meta = details.iter().find(|m| m.id == *id);
                let is_free = meta
                    .map(munrel_providers::is_decision_model_free)
                    .unwrap_or_else(|| id.ends_with(":free"));
                let credits = meta.and_then(munrel_providers::decision_model_credits_label);
                let mut badges: Vec<SharedString> = Vec::new();
                if is_free {
                    badges.push(free_word.clone().into());
                } else if let Some(c) = &credits {
                    badges.push(c.as_str().into());
                }
                let description = if is_free {
                    format!("{id} · {free_word}")
                } else if let Some(c) = &credits {
                    format!("{id} · {c}")
                } else {
                    id.clone()
                };
                picker_items.push(crate::PickerOption {
                    id: id.as_str().into(),
                    label: name.into(),
                    description: description.into(),
                    badges: ModelRc::new(VecModel::from(badges)),
                    group: managed_group.clone().into(),
                    ..Default::default()
                });
            }
        }
        if munrel_providers::valid_url(custom_url_cur.trim()) && !custom_model_cur.trim().is_empty()
        {
            picker_items.push(crate::PickerOption {
                id: "custom".into(),
                label: custom_model_cur.trim().into(),
                description: custom_url_cur.trim().into(),
                group: crate::tr!("Point d’accès personnalisé").into(),
                ..Default::default()
            });
        }
        let picker_index = munrel_providers::decision_active_index(
            &route,
            &managed,
            &custom_url_cur,
            &custom_model_cur,
        ) as i32;
        let summary_label = match &route {
            munrel_providers::DecisionRoute::Off => crate::tr!("Désactivé"),
            munrel_providers::DecisionRoute::Managed { model } => {
                let name = if model.trim().is_empty() {
                    crate::tr!("Modèle par défaut")
                } else {
                    munrel_providers::decision_model_name(model.trim(), &details)
                };
                format!("Munrel · {name}")
            }
            munrel_providers::DecisionRoute::Custom { model, .. } => {
                format!("{} · {}", crate::tr!("Personnalisé"), model.trim())
            }
        };
        g.set_decision_enabled(route.is_enabled());
        g.set_decision_mode(
            if matches!(route, munrel_providers::DecisionRoute::Custom { .. }) {
                1
            } else {
                0
            },
        );
        let cur_model = route.model().unwrap_or_default().to_owned();
        let cur_idx = managed.iter().position(|id| id == &cur_model).unwrap_or(0) as i32;
        g.set_decision_managed_models(strings(managed_labels));
        g.set_decision_managed_current(cur_idx);
        g.set_decision_picker_items(ModelRc::new(VecModel::from(picker_items)));
        g.set_decision_picker_index(picker_index);
        g.set_decision_picker_revision(g.get_decision_picker_revision() + 1);
        g.set_decision_summary_label(summary_label.into());
        if let munrel_providers::DecisionRoute::Custom { base_url, model } = &route {
            if g.get_decision_custom_url().is_empty() {
                g.set_decision_custom_url(base_url.as_str().into());
            }
            if g.get_decision_custom_model().is_empty() {
                g.set_decision_custom_model(model.as_str().into());
            }
        }
        g.set_decision_has_custom_key(munrel_providers::has_custom_decision_key(
            backend::providers::host(),
        ));
    });
}

fn signed_in() -> bool {
    backend::get().is_some_and(|b| b.signed_in())
}

/// The « Connexion requise » dialog: `sign-in-ai` | `sign-in-suggestions`.
pub fn ask_sign_in(dialog: &str) {
    with_window(|w| {
        w.global::<crate::SettingsNav>()
            .invoke_open_modal(dialog.into(), -1)
    });
}

fn with_data_val<R>(f: impl FnOnce(&SettingsData<'_>) -> R) -> Option<R> {
    WINDOW.with(|w| {
        w.borrow()
            .as_ref()
            .map(|win| f(&win.global::<SettingsData>()))
    })
}

static DECISION_LOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn trigger_decision_models_refresh(force: bool) {
    if !force && !backend::providers::cached_decision_models().is_empty() {
        return;
    }
    let Some(backend) = backend::get() else {
        return;
    };
    if backend.session().is_none() {
        return;
    }
    if DECISION_LOADING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    with_data(|g| g.set_decision_testing(true));
    backend.spawn(async move {
        let result = backend::providers::refresh_decision_models().await;
        backend::ui(move || {
            DECISION_LOADING.store(false, std::sync::atomic::Ordering::SeqCst);
            with_data(|g| {
                g.set_decision_testing(false);
                if let Err(err) = result {
                    g.set_decision_status(err.into());
                } else if g.get_decision_status() == "" {
                    g.set_decision_status(SharedString::new());
                }
            });
            refresh_ai_settings();
            crate::main_window::refresh_status();
        });
    });
}

fn save_decision_custom() {
    let url = with_data_val(|g| g.get_decision_custom_url().to_string()).unwrap_or_default();
    let model = with_data_val(|g| g.get_decision_custom_model().to_string()).unwrap_or_default();
    let key = with_data_val(|g| g.get_decision_custom_key().to_string()).unwrap_or_default();
    match munrel_providers::save_custom_decision(
        backend::providers::host(),
        &url,
        &model,
        (!key.trim().is_empty()).then_some(key.as_str()),
    ) {
        Ok(()) => {
            backend::telemetry::decision_route_changed("custom");
            with_data(|g| {
                g.set_decision_custom_key(SharedString::new());
                g.set_decision_status(crate::tr!("Point d’accès personnalisé enregistré.").into());
            });
            refresh_ai_settings();
            crate::main_window::refresh_status();
        }
        Err(err) => {
            let msg = match err.code {
                "url_invalid" => {
                    crate::tr!("URL invalide : elle doit commencer par http:// ou https://.")
                }
                "model_missing" => crate::tr!("Identifiant de modèle requis."),
                _ => err.detail,
            };
            with_data(|g| g.set_decision_status(msg.into()));
        }
    }
}

fn test_decision_custom() {
    let url = with_data_val(|g| g.get_decision_custom_url().to_string()).unwrap_or_default();
    let model = with_data_val(|g| g.get_decision_custom_model().to_string()).unwrap_or_default();
    let typed_key = with_data_val(|g| g.get_decision_custom_key().to_string()).unwrap_or_default();
    let Some(backend) = backend::get() else {
        return;
    };
    with_data(|g| {
        g.set_decision_testing(true);
        g.set_decision_status(crate::tr!("Test en cours…").into());
    });
    backend.spawn(async move {
        let key = if !typed_key.trim().is_empty() {
            typed_key
        } else {
            munrel_providers::load_custom_decision_key(backend::providers::host())
                .unwrap_or_default()
        };
        let result = munrel_providers::test_decision_endpoint(&url, &model, &key).await;
        backend::ui(move || {
            let msg = match result {
                Ok(()) => crate::tr!("Connexion réussie."),
                Err(munrel_providers::DecisionTestError::InvalidUrl) => {
                    crate::tr!("URL invalide : elle doit commencer par http:// ou https://.")
                }
                Err(munrel_providers::DecisionTestError::MissingModel) => {
                    crate::tr!("Identifiant de modèle requis.")
                }
                Err(munrel_providers::DecisionTestError::Unauthorized) => {
                    crate::tr!("Clé API refusée (401/403).")
                }
                Err(munrel_providers::DecisionTestError::PaymentRequired) => {
                    crate::tr!("Crédits insuffisants sur ce point d’accès (402).")
                }
                Err(munrel_providers::DecisionTestError::Timeout) => {
                    crate::tr!("Délai d’attente dépassé.")
                }
                Err(munrel_providers::DecisionTestError::Http { status, message }) => {
                    if message.is_empty() {
                        crate::tr!("Le serveur a répondu HTTP {}.", status)
                    } else {
                        crate::tr!("Erreur HTTP {} : {}", status, message)
                    }
                }
                Err(munrel_providers::DecisionTestError::Network(detail)) => {
                    crate::tr!("Erreur réseau : {}", detail)
                }
            };
            with_data(|g| {
                g.set_decision_testing(false);
                g.set_decision_status(msg.into());
            });
        });
    });
}

/// The rows of « Modèle d’IA » (src/models_tab.rs).
pub fn set_model_choices(labels: Vec<String>, current: i32) {
    with_data(|g| {
        g.set_ai_model_names(strings(labels));
        g.set_ai_model_current(current);
    });
}

/// The separate marketing consent of the signed-in account, to the server.
fn send_marketing_consent(consent: bool) {
    let Some(backend) = backend::get() else {
        return;
    };
    let cloud = backend::cloud::Cloud::new(&backend.settings().gateway_url);
    backend.spawn(async move {
        let result = cloud.set_marketing_consent(consent).await;
        backend::ui(move || match result {
            Ok(()) => {
                app::save(|s| {
                    s.marketing_consent_at = consent.then(|| chrono::Utc::now().to_rfc3339());
                });
                with_data(|g| g.set_account_message("".into()));
            }
            Err(error) => {
                with_data(|g| {
                    g.set_marketing(!consent);
                    g.set_account_message(
                        tr!(
                            "Le consentement n’a pas pu être envoyé : {}",
                            error.user_message()
                        )
                        .into(),
                    );
                });
            }
        });
    });
}

// ---------------------------------------------------------------- files

/// Shows a file or folder in the system file manager.
fn reveal(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(not(any(unix, target_os = "windows")))]
    let spawned: std::io::Result<std::process::Child> =
        Err(std::io::Error::other("no file manager"));
    if let Err(error) = spawned {
        tracing::warn!(%error, path = %path.display(), "could not open the folder");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, installed: bool, active: bool) -> models::ModelRow {
        models::ModelRow {
            id: "m".into(),
            name: "Model".into(),
            kind: kind.into(),
            family: "GGUF".into(),
            size_bytes: 600_000_000,
            license: "CC-BY-4.0".into(),
            license_url: String::new(),
            languages: "fr, en".into(),
            description: String::new(),
            installed,
            update_available: false,
            active,
            busy: false,
            percent: 0,
            speed: None,
            accuracy: None,
            can_remove: installed,
            status: String::new(),
        }
    }

    fn labels() -> MetaLabels {
        MetaLabels {
            recognition: "Reconnaissance".into(),
            cleanup: "Nettoyage".into(),
            bundled: "embarqué".into(),
            size: Box::new(|b| format!("{} Go", gigabytes(b, true))),
            many_languages: Box::new(|n| format!("{n} langues")),
        }
    }

    fn words() -> ActionWords {
        ActionWords {
            used: "Utilisé".into(),
            details: "Détails".into(),
            use_it: "Utiliser".into(),
            remove: "Supprimer".into(),
            download: "Télécharger".into(),
            cancel: "Annuler".into(),
            progress: Box::new(|d, t| {
                format!("{} / {} Go", gigabytes(d, true), gigabytes(t, true))
            }),
        }
    }

    #[test]
    fn sizes_read_in_gigabytes() {
        assert_eq!(gigabytes(600_000_000, true), "0,6");
        assert_eq!(gigabytes(1_600_000_000, false), "1.6");
    }

    #[test]
    fn many_languages_are_counted() {
        let many = |n: usize| format!("{n} langues");
        assert_eq!(languages_text("fr, en,de", many), "FR, EN, DE");
        assert_eq!(languages_text("a,b,c,d,e,f,g", many), "7 langues");
        assert_eq!(languages_text("", many), "");
    }

    #[test]
    fn the_bundled_model_line_reads_as_designed() {
        let view = model_view(&row("bundled", true, true), false, &labels(), &words());
        assert_eq!(view.meta, "Reconnaissance · embarqué · 0,6 Go · FR, EN");
        assert_eq!(view.badge, "Utilisé");
        assert_eq!(
            (view.primary, view.primary_label.as_str()),
            ("details", "Détails")
        );
        assert!(view.local);
    }

    #[test]
    fn actions_follow_the_state() {
        let idle = model_view(&row("stt", true, false), false, &labels(), &words());
        assert_eq!((idle.primary, idle.secondary), ("use", "remove"));
        assert!(idle.badge.is_empty());
        let catalogue = model_view(&row("stt", false, false), false, &labels(), &words());
        assert_eq!(catalogue.primary, "download");
        assert!(!catalogue.local);
        let scribe = model_view(&row("scribe", true, false), true, &labels(), &words());
        assert_eq!(
            (scribe.primary, scribe.badge.as_str()),
            ("remove", "Utilisé")
        );
        assert!(scribe.meta.starts_with("Nettoyage"));
    }

    #[test]
    fn a_download_shows_its_progress() {
        let mut busy = row("stt", false, false);
        busy.busy = true;
        busy.percent = 50;
        busy.size_bytes = 1_600_000_000;
        let view = model_view(&busy, false, &labels(), &words());
        assert_eq!(view.primary, "cancel");
        assert_eq!(view.progress_text, "0,8 / 1,6 Go");
        assert!((view.progress - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn a_failed_download_shows_its_error() {
        let mut failed = row("stt", false, false);
        failed.status = "Échec : réseau".into();
        let view = model_view(&failed, false, &labels(), &words());
        assert!(view.failed);
        assert_eq!(view.meta, "Échec : réseau");
    }

    #[test]
    fn languages_and_interface_languages() {
        assert_eq!(language_index("fr"), 1);
        assert_eq!(language_index("xx"), 0);
        assert_eq!(ui_language_index("fr-CH"), 0);
        assert_eq!(ui_language_index("de"), 1);
    }

    #[test]
    fn the_export_is_one_markdown_document() {
        let rows = vec![("2026-12-03 14:30".to_owned(), " Bonjour. ".to_owned())];
        assert_eq!(
            history_markdown("Munrel Dictate", &rows),
            "# Munrel Dictate\n\n## 2026-12-03 14:30\n\nBonjour.\n"
        );
    }

    #[test]
    fn about_page_reads_the_update_state_like_munrel() {
        use crate::core::updates::UpdateState;
        use munrel_updater::Distribution;
        assert_eq!(about_distribution(Distribution::Direct, true), "direct");
        assert_eq!(
            about_distribution(Distribution::Direct, false),
            "unsupported"
        );
        assert_eq!(about_distribution(Distribution::Store, false), "store");
        let available = UpdateState::Available {
            version: "1.2.0".into(),
            notes: Some("Notes".into()),
        };
        assert_eq!(
            about_phase(&available),
            ("available", "1.2.0".into(), "Notes".into(), -1.0)
        );
        let ready = UpdateState::Ready {
            version: "1.2.0".into(),
            notes: None,
        };
        assert_eq!(about_phase(&ready).0, "ready");
        let downloading = UpdateState::Downloading {
            version: "1.2.0".into(),
            percent: Some(50),
        };
        assert_eq!(about_phase(&downloading).3, 0.5);
        assert_eq!(
            about_phase(&UpdateState::Failed {
                code: "update_network".into()
            })
            .0,
            "error"
        );
    }

    #[test]
    fn privacy_url_points_to_munrel_dot_com() {
        assert_eq!(PRIVACY_URL, "https://munrel.com/privacy");
    }
}
