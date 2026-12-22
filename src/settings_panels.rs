// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The shared settings panels (`munrel-first-run/ui/settings/section-*.slint`,
//! the same files as Munrel's) inside Dictate's Réglages:
//!
//! * [`SettingsStore`] over this app's settings, keyed like Munrel's
//!   (`echo.*`) through [`DictateSettings`] — the bridge the onboarding uses;
//! * [`ModelsData`]: the « Modèle vocal » select (installed and installable
//!   models, Vitesse / Précision meters), the « Modèles vocaux » table, the
//!   audio rows (devices and tests through the shared host glue).

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use munrel_first_run::config::{OnboardingSettings, keys};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

use crate::backend::{self, models};
use crate::first_run::DictateSettings;
use crate::{
    ModelsData, PickerMetric, PickerOption, ScribeData, SettingsStore, SettingsWindow,
    SpeechModelRow,
};

thread_local! {
    /// The shortcut capture of a settings store hotkey row (one at a time).
    static SETTINGS_HOTKEY: RefCell<munrel_first_run::hotkey::HotkeyField> = RefCell::new(Default::default());
    static WINDOW: RefCell<Option<Weak<SettingsWindow>>> = const { RefCell::new(None) };
    /// Defaults the panels declare (`SettingsStore.declare`) for keys this app
    /// does not keep.
    static DEFAULTS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn with_window(work: impl FnOnce(&SettingsWindow)) {
    let window = WINDOW.with(|w| w.borrow().as_ref().and_then(Weak::upgrade));
    if let Some(window) = window {
        work(&window);
    }
}

/// Wires both globals of the settings window (once, when it is created).
pub fn install(window: &SettingsWindow) {
    WINDOW.with(|w| *w.borrow_mut() = Some(window.as_weak()));

    let store = window.global::<SettingsStore>();
    store.set_live(true);
    store.on_get(|key, _| value(&key).into());
    store.on_flag(|key, _| value(&key) == "true");
    store.on_set(|key, value| set(&key, &value));
    store.on_declare(|key, default| {
        DEFAULTS.with(|d| {
            d.borrow_mut()
                .entry(key.to_string())
                .or_insert_with(|| default.to_string());
        })
    });
    // No backend action is routed through the store in Dictate yet: every
    // action answers, as the panels expect.
    store.on_action(|id, _arg| reply(&id, "unavailable"));
    store.on_capture_keys(|_recording| {});
    store.on_hotkey_start(|| SETTINGS_HOTKEY.with(|f| f.borrow_mut().start()));
    store.on_hotkey_key(|text, down| {
        let capture =
            SETTINGS_HOTKEY.with(|f| f.borrow_mut().key(&text, down, cfg!(target_os = "macos")));
        let (state, value) = munrel_first_run::hotkey::answer(capture);
        crate::HotkeyAnswer {
            state: state.into(),
            value: value.into(),
        }
    });
    store.on_hotkey_caps(|chord| {
        let caps: Vec<slint::SharedString> = munrel_first_run::hotkey::caps(&chord)
            .into_iter()
            .map(Into::into)
            .collect();
        slint::ModelRc::new(slint::VecModel::from(caps))
    });

    let g = window.global::<ModelsData>();
    g.set_live(true);
    g.on_action(|id, arg| model_action(&id, &arg));
    munrel_first_run::host::add_audio_view(munrel_first_run::audio_view!(
        SettingsWindow,
        ModelsData,
        window
    ));
    munrel_first_run::wire_models_audio!(window.global::<ModelsData>());

    let scribe = window.global::<ScribeData>();
    scribe.set_live(true);
    scribe.on_action(|id, arg| scribe_action(&id, &arg));

    refresh_models();
    refresh_scribe();
    fill_compute_devices();
    // Downloads move on and the catalogue may change: refresh while shown.
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(800),
        || {
            let mut visible = false;
            with_window(|w| visible = w.window().is_visible());
            if visible {
                refresh_models();
                refresh_scribe();
            }
        },
    );
    POLL.with(|p| *p.borrow_mut() = Some(timer));
}

/// The microphone level of the « Niveau » row (app.rs, about 20 Hz).
pub fn set_level(level: f32) {
    with_window(|w| w.global::<ModelsData>().set_level(level.clamp(0.0, 1.0)));
}

// ---------------------------------------------------------------- compute

/// « Appareil de calcul »: `auto`, each GPU ggml sees (value = its index),
/// `cpu` — the same list and labels as Munrel (munrel_live::compute). Probed
/// off the UI thread.
fn fill_compute_devices() {
    let Some(backend) = backend::get() else {
        return;
    };
    backend.spawn_blocking(|| {
        let devices = munrel_live::compute::list_devices();
        backend::ui(move || {
            let auto = match devices.iter().find(|d| d.is_auto_choice) {
                Some(d) => crate::tr!("Automatique ({})", d.name),
                None => crate::tr!("Automatique"),
            };
            let mut values = vec!["auto".to_owned()];
            let mut names = vec![auto];
            for device in &devices {
                values.push(device.index.to_string());
                let gb = device
                    .total_mb
                    .filter(|mb| *mb > 0)
                    .map(|mb| (mb as f64 / 1024.0).round() as u64);
                let kind = if device.integrated {
                    crate::tr!(" (intégré)")
                } else {
                    String::new()
                };
                let memory = match gb {
                    None => String::new(),
                    Some(gb) if device.integrated => crate::tr!(" · {} Go partagés", gb),
                    Some(gb) => crate::tr!(" · {} Go", gb),
                };
                names.push(format!("{}{kind}{memory}", device.name));
            }
            values.push("cpu".to_owned());
            names.push(crate::tr!("CPU seulement"));
            with_window(|w| {
                let g = w.global::<ModelsData>();
                g.set_compute_values(strings(values));
                g.set_compute_names(strings(names));
            });
        });
    });
}

// ---------------------------------------------------------------- store

fn value(key: &str) -> String {
    DictateSettings
        .get(key)
        .or_else(|| DEFAULTS.with(|d| d.borrow().get(key).cloned()))
        .unwrap_or_default()
}

/// Write one `echo.*` setting as the panels do (also the main window's
/// status bar menus), with its side effects.
pub(crate) fn set(key: &str, value: &str) {
    let result = if key == keys::HOTKEY {
        DictateSettings.set_checked(key, value)
    } else {
        DictateSettings.set(key, value)
    };
    if let Err(error) = result {
        tracing::warn!(%key, %error, "setting not written");
    }
    if key == keys::ACTIVE_MODEL {
        backend::dictation::warm_engine();
        refresh_models();
    }
    if key == "echo.bubble_type" {
        crate::notch::apply_indicator();
    }
    if key == "echo.scribe_enabled" {
        if value == "true" {
            install_preferred_language();
        } else {
            backend::scribe::shutdown();
            SCRIBE_STATUS.with(|s| s.borrow_mut().clear());
        }
        refresh_scribe();
    }
    with_window(|w| {
        let store = w.global::<SettingsStore>();
        store.set_revision(store.get_revision() + 1);
    });
    // The main window's status bar and the menu bar popover follow at once.
    crate::main_window::refresh_status();
    crate::popover::refresh();
}

/// A setting changed elsewhere (the menu bar, the status bar): the shared
/// panels read their keys again and the model / Scribe tables follow.
pub fn reread() {
    with_window(|w| {
        let store = w.global::<SettingsStore>();
        store.set_revision(store.get_revision() + 1);
    });
    refresh_models();
    refresh_scribe();
}

fn reply(id: &str, verdict: &str) {
    with_window(|w| {
        let store = w.global::<SettingsStore>();
        store.set_reply_id(id.into());
        store.set_reply(verdict.into());
        store.set_reply_serial(store.get_reply_serial() + 1);
    });
}

// ---------------------------------------------------------------- models

fn model_action(id: &str, arg: &str) {
    let Some(backend) = backend::get() else {
        return;
    };
    let model = arg.to_owned();
    match id {
        "install_model" => backend.spawn(async move {
            let result = models::install(&model).await;
            backend::ui(move || {
                if let Err(error) = result {
                    set_status(error);
                }
                refresh_models();
            });
        }),
        "update_model" => backend.spawn(async move {
            let result = models::update(&model).await;
            backend::ui(move || {
                if let Err(error) = result {
                    set_status(error);
                }
                refresh_models();
            });
        }),
        "remove_model" => backend.spawn(async move {
            let result = models::remove(&model).await;
            backend::ui(move || {
                if let Err(error) = result {
                    set_status(error);
                }
                refresh_models();
            });
        }),
        other => tracing::debug!(id = other, "model action not used by Dictate"),
    }
}

fn set_status(text: String) {
    with_window(|w| w.global::<ModelsData>().set_status(text.into()));
}

/// A catalogue 0-100 rating as 0-5 bars (a rated model shows at least one);
/// 0 = not rated, no bar.
fn meter(value: Option<u8>) -> i32 {
    value.map_or(0, |v| ((f32::from(v) / 20.0).round() as i32).clamp(1, 5))
}

/// The « Langue » column: up to two codes, else « n langues ».
fn languages_label(languages: &str) -> String {
    let codes: Vec<String> = languages
        .split(',')
        .map(|c| c.trim().to_uppercase())
        .filter(|c| !c.is_empty())
        .collect();
    match codes.len() {
        0 => String::new(),
        1 | 2 => codes.join(", "),
        n => crate::tr!("{} langues", n),
    }
}

fn size_label(bytes: u64) -> String {
    if bytes == 0 {
        String::new()
    } else {
        format!("{:.1} GB", bytes as f64 / 1e9)
    }
}

fn strings(items: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// Everything `ModelsData` shows in Réglages › Dictée.
pub fn refresh_models() {
    let rows: Vec<models::ModelRow> = models::rows()
        .into_iter()
        .filter(|r| r.kind == "stt" || r.kind == "imported")
        .collect();
    let table: Vec<SpeechModelRow> = rows
        .iter()
        .filter(|r| r.kind == "stt")
        .map(|r| SpeechModelRow {
            id: r.id.as_str().into(),
            name: r.name.as_str().into(),
            languages: languages_label(&r.languages).into(),
            size: size_label(r.size_bytes).into(),
            speed: meter(r.speed),
            accuracy: meter(r.accuracy),
            state: if r.busy {
                "busy"
            } else if r.status.starts_with("Échec") {
                "failed"
            } else if r.installed && r.update_available {
                "update_available"
            } else if r.installed {
                "installed"
            } else {
                "available"
            }
            .into(),
            percent: r.percent,
            removable: r.installed && !r.active && r.can_remove,
        })
        .collect();
    let options: Vec<PickerOption> = rows
        .iter()
        .map(|r| {
            let languages = languages_label(&r.languages);
            let size = size_label(r.size_bytes);
            let description = [languages, size.clone()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let badges: Vec<SharedString> = if r.installed {
                vec![crate::tr!("Installé").into()]
            } else if r.busy {
                vec![format!("{} %", r.percent).into()]
            } else if size.is_empty() {
                Vec::new()
            } else {
                vec![size.into()]
            };
            let mut metrics = Vec::new();
            if r.speed.is_some() {
                metrics.push(PickerMetric {
                    label: crate::tr!("Vitesse").into(),
                    value: meter(r.speed),
                });
            }
            if r.accuracy.is_some() {
                metrics.push(PickerMetric {
                    label: crate::tr!("Précision").into(),
                    value: meter(r.accuracy),
                });
            }
            PickerOption {
                id: r.id.as_str().into(),
                icon: SharedString::new(),
                label: r.name.as_str().into(),
                description: if description.is_empty() {
                    r.name.as_str().into()
                } else {
                    description.into()
                },
                badges: ModelRc::new(VecModel::from(badges)),
                metrics: ModelRc::new(VecModel::from(metrics)),
                group: r.family.as_str().into(),
            }
        })
        .collect();
    let pending = rows
        .iter()
        .find(|r| r.busy)
        .map(|r| format!("{} · {} %", r.name, r.percent))
        .unwrap_or_default();
    with_window(|w| {
        let g = w.global::<ModelsData>();
        g.set_rows(ModelRc::new(VecModel::from(table)));
        g.set_select_ids(strings(rows.iter().map(|r| r.id.clone()).collect()));
        g.set_select_labels(strings(rows.iter().map(|r| r.name.clone()).collect()));
        g.set_select_installed(ModelRc::new(VecModel::from(
            rows.iter().map(|r| r.installed).collect::<Vec<_>>(),
        )));
        g.set_select_items(ModelRc::new(VecModel::from(options)));
        g.set_select_pending(pending.into());
        g.set_installed_ids(strings(
            rows.iter()
                .filter(|r| r.installed)
                .map(|r| r.id.clone())
                .collect(),
        ));
        g.set_installed_names(strings(
            rows.iter()
                .filter(|r| r.installed)
                .map(|r| r.name.clone())
                .collect(),
        ));
        // A status the install wrote stays until the next action; else the
        // catalogue's state.
        let signed_in = backend::get().is_some_and(|b| b.signed_in());
        if g.get_status().is_empty() && rows.is_empty() && !signed_in {
            g.set_status(
                crate::tr!("Connectez-vous pour télécharger les modèles du catalogue.").into(),
            );
        }
    });
}

// ---------------------------------------------------------------- Scribe

// Réglages › Texte (the shared Scribe blocks), as Munrel's backend/scribe.rs:
// the rows of Munrel's catalogue (backend::scribe), the runtime state, and
// the actions install_language · remove_language · retry · refresh.

thread_local! {
    /// The last action's outcome (« Téléchargement de … lancé. »), kept until the next one.
    static SCRIBE_STATUS: RefCell<String> = const { RefCell::new(String::new()) };
}

fn scribe_action(id: &str, arg: &str) {
    let Some(backend) = backend::get() else {
        return;
    };
    let model = arg.to_owned();
    match id {
        "install_language" => backend.spawn(async move {
            let message = backend::scribe::install_language(&model).await;
            backend::ui(move || set_scribe_status(message));
        }),
        "update_language" => backend.spawn(async move {
            let message = backend::scribe::update_language(&model).await;
            backend::ui(move || set_scribe_status(message));
        }),
        "remove_language" => backend.spawn(async move {
            let message = backend::scribe::remove_language(&model).await;
            backend::ui(move || set_scribe_status(message));
        }),
        "retry" | "refresh" => {
            set_scribe_status(String::new());
            backend::scribe::refresh_catalog(|| backend::ui(refresh_scribe));
        }
        other => tracing::debug!(id = other, "Scribe action not used by Dictate"),
    }
}

fn set_scribe_status(text: String) {
    SCRIBE_STATUS.with(|s| *s.borrow_mut() = text);
    refresh_scribe();
}

/// Scribe turned on with no language installed: install the preferred one
/// (the dictation language, else French, else the first), as Munrel.
fn install_preferred_language() {
    let Some(backend) = backend::get() else {
        return;
    };
    let rows = backend::scribe::rows();
    if rows.iter().any(|r| {
        r.is_installed() || matches!(r.state, munrel_model_install::peer::RowState::Busy { .. })
    }) {
        return;
    }
    let Some(service) = models::service() else {
        return;
    };
    let language = crate::app::settings().language;
    let descriptors: Vec<_> = rows
        .iter()
        .filter_map(|r| service.descriptor(&r.id))
        .collect();
    let Some(id) =
        munrel_model_install::scribe::preferred(&descriptors, &language).map(|d| d.id.clone())
    else {
        set_scribe_status(crate::tr!(
            "Aucune langue de nettoyage disponible : le catalogue Scribe n’est pas chargé."
        ));
        return;
    };
    backend.spawn(async move {
        let message = backend::scribe::install_language(&id).await;
        backend::ui(move || set_scribe_status(message));
    });
}

/// Munrel's ScribePhase for Dictate: `off` (switch off), `checking` (the
/// catalogue was never loaded), `down` (this build ships no llama-server),
/// `missing` (no language installed), else `up` (the runtime starts on the
/// first take).
pub fn scribe_phase(
    enabled: bool,
    attempted: bool,
    runtime: bool,
    installed: bool,
) -> &'static str {
    match (enabled, attempted, runtime, installed) {
        (false, ..) => "off",
        (true, _, false, _) => "down",
        (true, _, true, true) => "up",
        (true, false, true, false) => "checking",
        (true, true, true, false) => "missing",
    }
}

/// The « Langue » column of the Scribe table: full names, as in Munrel.
fn scribe_language_name(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "fr" => crate::tr!("Français"),
        "en" => crate::tr!("Anglais"),
        "de" => crate::tr!("Allemand"),
        "es" => crate::tr!("Espagnol"),
        "it" => crate::tr!("Italien"),
        other => other.to_uppercase(),
    }
}

/// « 378.3 MB », as Munrel's Scribe table.
fn scribe_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return String::new();
    }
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

/// Munrel's `row_b`: one catalogue row as the shared table shows it.
fn scribe_row(r: &munrel_model_install::peer::ModelRow) -> SpeechModelRow {
    use munrel_model_install::peer::RowState;
    let size = r
        .size_formatted
        .clone()
        .unwrap_or_else(|| scribe_size(r.size_bytes));
    let (state, percent) = match &r.state {
        RowState::Installed => ("installed", 100),
        RowState::UpdateAvailable => ("update_available", 100),
        RowState::Available => ("available", 0),
        RowState::Busy { percent, .. } => ("busy", percent.unwrap_or(0.0).round() as i32),
        RowState::Failed { .. } => ("failed", 0),
        RowState::Unavailable => ("unavailable", 0),
    };
    SpeechModelRow {
        id: r.id.as_str().into(),
        name: r.name.as_str().into(),
        languages: r
            .languages
            .iter()
            .map(|c| scribe_language_name(c))
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
        size: size.into(),
        speed: 0,
        accuracy: 0,
        state: state.into(),
        percent,
        removable: r.removable || r.is_installed(),
    }
}

/// Everything ScribeData shows; loads the catalogue the first time.
pub fn refresh_scribe() {
    if !backend::scribe::attempted() {
        backend::scribe::refresh_catalog(|| backend::ui(refresh_scribe));
    }
    let rows = backend::scribe::rows();
    let enabled = crate::app::settings().scribe_enabled;
    let runtime = backend::scribe::available();
    let installed = rows.iter().any(|r| r.is_installed()) || models::scribe_installed();
    let phase = scribe_phase(enabled, backend::scribe::attempted(), runtime, installed);
    let action = SCRIBE_STATUS.with(|s| s.borrow().clone());
    let status = if !action.is_empty() {
        action
    } else if enabled && !runtime {
        crate::tr!("Le moteur Scribe n’est pas inclus dans cette version de l’app.")
    } else if rows.is_empty() {
        backend::scribe::fetch_error().unwrap_or_default()
    } else {
        String::new()
    };
    let table: Vec<SpeechModelRow> = rows.iter().map(scribe_row).collect();
    with_window(|w| {
        let g = w.global::<ScribeData>();
        g.set_rows(ModelRc::new(VecModel::from(table)));
        g.set_phase(phase.into());
        g.set_status(status.into());
    });
}

#[cfg(test)]
mod scribe_tests {
    use super::*;

    #[test]
    fn scribe_phase_matches_munrel() {
        assert_eq!(scribe_phase(false, true, true, true), "off");
        assert_eq!(scribe_phase(true, true, false, true), "down");
        assert_eq!(scribe_phase(true, false, true, false), "checking");
        assert_eq!(scribe_phase(true, true, true, false), "missing");
        assert_eq!(scribe_phase(true, true, true, true), "up");
        assert_eq!(scribe_size(396_712_345), "378.3 MB");
    }
}
