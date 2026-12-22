// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The main window (`ui/main-window.slint`): Munrel's rail (the shared
//! TreeRail, as Capture: groups, multi-selection), the weekly dashboard, a dictation's page (the shared
//! capture page, filled through `CaptureBackend`), the file import, and the
//! status bar. A second view, Automate, holds the AI presets (the shared
//! presets editor), switched from the top bar.
//!
//! The history is the account's (`backend::history`); the record page's
//! conversion and the dashboard texts are the shared crate's
//! (`munrel_first_run::capture_record!`, `munrel_first_run::dashboard`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Datelike;
use munrel_first_run::dashboard::{self, Day, WeekNumbers};
use munrel_history::export::{self, Format};
use munrel_history::{FixScope, Group, Record, WordFix};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::backend::{self, dictation, history, models};
use crate::core::imports::{self, Imported};
use crate::{
    CaptureBackend, CaptureRecord, CaptureShare, CaptureText, CaptureTurn, CaptureVersion, Icons,
    LiveCapture, MainWindow, PickerLayout, PickerOption, PickerSlot, PickerText, RecordWaveform,
    RollGlyph, TreeNode, WeekFigure,
};

thread_local! {
    static WINDOW: RefCell<Option<MainWindow>> = const { RefCell::new(None) };
    /// The ids the rail shows, in order (previous / next).
    static ORDER: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// What the centre shows (an « Afficher plus » row lit by the rail goes back to it).
    static SHOWN: RefCell<String> = RefCell::new("week".to_owned());
    /// The groups the user folded (their section ids).
    static FOLDED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Rows each group lists (`RAIL_GROUPS` order), grown by « Afficher plus ».
    static LIMITS: RefCell<[usize; 2]> = const { RefCell::new([RAIL_PAGE; 2]) };
}

/// Rows a group lists before « Afficher N de plus » (as Munrel's Capture).
const RAIL_PAGE: usize = 100;
/// The rail's groups: Munrel's Capture minus Ask (no assistant here).
const RAIL_GROUPS: [(Group, &str, &str); 2] = [
    (Group::Dictation, "s-dict", "more:s-dict"),
    (Group::Meeting, "s-meet", "more:s-meet"),
];

/// The record on screen (the player and the exports read it).
static OPEN: Mutex<Option<Record>> = Mutex::new(None);
/// (record id, fine envelope) of the last record whose waveform was read: a
/// new bar count (the page was resized) only resamples it.
static ENVELOPE: Mutex<Option<(String, Vec<f32>)>> = Mutex::new(None);
static IMPORT_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

fn imports_path() -> PathBuf {
    crate::core::paths::state_dir().join("imports.json")
}

fn player() -> &'static munrel_history::audio::Player {
    static PLAYER: std::sync::OnceLock<munrel_history::audio::Player> = std::sync::OnceLock::new();
    PLAYER.get_or_init(munrel_history::audio::Player::new)
}

fn with_window(work: impl FnOnce(&MainWindow)) {
    WINDOW.with(|w| {
        if let Some(window) = w.borrow().as_ref() {
            work(window);
        }
    });
}

fn work(job: impl FnOnce() + Send + 'static) {
    match backend::get() {
        Some(backend) => backend.spawn_blocking(job),
        None => {
            std::thread::spawn(job);
        }
    }
}

/// A short message at the bottom of the record page.
fn toast(text: String) {
    backend::ui(move || with_window(|w| w.global::<CaptureBackend>().set_toast(text.into())));
}

// ---------------------------------------------------------------- presence

/// Creates the window once, then shows it.
pub fn open() {
    let created = WINDOW.with(|w| w.borrow().is_some());
    if !created {
        match crate::as_titled(MainWindow::new) {
            Ok(window) => {
                munrel_first_run::window_chrome!(window, crate::WindowChrome);
                wire(&window);
                wire_model_updates(&window);
                crate::tour::wire_main(&window);
                WINDOW.with(|w| *w.borrow_mut() = Some(window));
                refresh_all();
                // Surface any updates already detected during startup before the window existed.
                notify_model_catalog_refreshed();
                crate::app::show_update_banner();
            }
            Err(error) => {
                tracing::warn!(%error, "main window not created");
                return;
            }
        }
    }
    with_window(|w| {
        if let Err(error) = w.show() {
            tracing::warn!(%error, "main window not shown");
        }
    });
    crate::app::note_window_shown("main");
}

pub fn hide() {
    crate::backend::dictation::MAIN_FOCUSED.store(false, std::sync::atomic::Ordering::Relaxed);
    with_window(|w| {
        let _ = w.hide();
    });
    crate::app::note_window_hidden("main");
}

/// Opens the window on « Ma semaine » (there are no tabs any more: the
/// imported files are dictations of the rail like the others).
pub fn open_tab(_files: bool) {
    open();
    with_window(|w| show_doc(w, "week"));
}

/// Opens the window and the file chooser.
pub fn open_import() {
    open();
    import_file();
}

enum PendingAskAction {
    Apply {
        record: String,
        version: String,
        preset_id: String,
    },
    Retranscribe {
        id: String,
        value_prefix: String,
        preset_id: String,
    },
}

thread_local! {
    static NOTICE_ACTION: RefCell<Option<fn()>> = const { RefCell::new(None) };
    /// The dictations « Supprimer » asked for, waiting for its confirmation.
    static PENDING_DELETE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    /// One-shot preset question waiting to run on a history record.
    static PENDING_ASK_ACTION: RefCell<Option<PendingAskAction>> = const { RefCell::new(None) };
}

/// A message under the top bar ("" clears it).
pub fn set_notice(text: &str) {
    NOTICE_ACTION.with(|a| *a.borrow_mut() = None);
    with_window(|w| {
        w.set_notice(text.into());
        w.set_notice_action("".into());
    });
}

/// A message with a button, for whenever the window is looked at: it is not
/// opened.
pub fn set_quiet_notice(text: &str, label: &str, action: fn()) {
    NOTICE_ACTION.with(|a| *a.borrow_mut() = Some(action));
    with_window(|w| {
        w.set_notice(text.into());
        w.set_notice_action(label.into());
    });
}

/// A message with a button (« Ouvrir le réglage »), the window opened.
pub fn set_notice_with_action(text: &str, label: &str, action: fn()) {
    open();
    NOTICE_ACTION.with(|a| *a.borrow_mut() = Some(action));
    with_window(|w| {
        w.set_notice(text.into());
        w.set_notice_action(label.into());
    });
}

/// Opens a dictation in the « Dictées » tab.
pub fn show_record(id: &str) {
    with_window(|w| show_doc(w, id));
}

// ---------------------------------------------------------------- refresh

/// Separator between a preset id and its chosen option in run/step ids.
const CHOICE_SEP: char = '\x1f';
const SCRIBE_CANDIDATE: &str = "scribe";
const SUGGEST_CANDIDATE: &str = "suggest";
const PRESET_PREFIX: &str = "preset:";

#[derive(Debug, Clone, PartialEq, Eq)]
struct PresetOption {
    id: String,
    label: String,
    description: String,
    group: String,
}

fn excerpt(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn signed_in() -> bool {
    backend::get().is_some_and(|b| b.signed_in())
}

fn build_apply_options(
    _settings: &crate::core::settings::Settings,
    store_presets: &[munrel_first_run::presets::PresetEntry],
) -> Vec<PresetOption> {
    let presets_group = crate::tr!("Presets");
    let mut out = vec![PresetOption {
        id: SCRIBE_CANDIDATE.to_owned(),
        label: crate::tr!("Nettoyer avec Scribe"),
        description: crate::tr!("Nettoyage Scribe, sur cet ordinateur"),
        group: crate::tr!("Scribe"),
    }];
    // The decision model needs an account.
    if signed_in() {
        out.push(PresetOption {
            id: SUGGEST_CANDIDATE.to_owned(),
            label: crate::tr!("Suggérer…"),
            description: crate::tr!("Demande au modèle de décision quel preset appliquer"),
            group: crate::tr!("Décision"),
        });
    }

    for p in store_presets {
        let description = if p.description.trim().is_empty() {
            let line = p.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
            excerpt(&line, 72)
        } else {
            p.description.trim().to_owned()
        };
        out.push(PresetOption {
            id: format!("{PRESET_PREFIX}{}", p.id),
            label: p.name.clone(),
            description,
            group: presets_group.clone(),
        });
    }

    out
}

fn build_retranscribe_presets(
    settings: &crate::core::settings::Settings,
    store_presets: &[munrel_first_run::presets::PresetEntry],
) -> (Vec<String>, Vec<String>) {
    let mut ids = vec![String::new()];
    let mut names = vec![crate::tr!("Aucun")];
    for opt in build_apply_options(settings, store_presets) {
        if let Some(id) = opt.id.strip_prefix(PRESET_PREFIX) {
            ids.push(id.to_owned());
            names.push(opt.label);
        }
    }
    (ids, names)
}

fn parse_retranscribe_payload(value: &str) -> (String, bool, bool, Option<String>, Option<String>) {
    let mut parts = value.splitn(5, '|');
    let requested_lang = parts.next().unwrap_or("auto").trim().to_owned();
    let diarize = parts.next() == Some("1");
    let scribe = parts.next() == Some("1");
    let chosen_model = parts
        .next()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);
    let chosen_preset = parts
        .next()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    (requested_lang, diarize, scribe, chosen_model, chosen_preset)
}

fn refresh_run_options(w: &MainWindow) {
    let settings = crate::app::settings();
    let store_presets = munrel_first_run::presets::listed();
    let icons = w.global::<Icons>();
    let options: Vec<PickerOption> = build_apply_options(&settings, &store_presets)
        .into_iter()
        .map(|opt| PickerOption {
            id: opt.id.into(),
            icon: icons.get_sparkles(),
            label: opt.label.into(),
            description: opt.description.into(),
            group: opt.group.into(),
            ..Default::default()
        })
        .collect();
    w.global::<CaptureBackend>()
        .set_run_options(ModelRc::new(VecModel::from(options)));
}

/// Everything the window shows (after a take, a setting, the language).
pub fn refresh_all() {
    with_window(|w| {
        presets_glue::refresh(w);
        sync_active_preset(w);
        refresh_run_options(w);
        backend::marketplace::refresh_on_language_change(w);
    });
    refresh_rail();
    refresh_week();
    refresh_status();
}

/// The status bar, as Munrel's (status_bar.rs): language, speech model and
/// Scribe clean-up each open their menu above them; « Dicter » + the key
/// starts or stops a take.
pub fn refresh_status() {
    let bar = status_bar();
    with_window(|w| {
        w.set_mac(cfg!(target_os = "macos"));
        render_status(w, &bar);
    });
}

/// One installed speech model of the model menu.
struct SpeechModel {
    id: String,
    name: String,
    active: bool,
    /// Codes the catalogue declares (empty = no restriction).
    languages: Vec<String>,
}

struct StatusBar {
    language: String,
    models: Vec<SpeechModel>,
    scribe: bool,
    hotkey: String,
    busy: bool,
    /// The step of a stopped take (nothing to start or stop then).
    processing: Option<String>,
}

impl StatusBar {
    fn active(&self) -> Option<&SpeechModel> {
        self.models.iter().find(|m| m.active)
    }

    fn declared(&self) -> Option<Vec<String>> {
        self.active()
            .map(|m| m.languages.clone())
            .filter(|l| !l.is_empty())
    }
}

fn status_bar() -> StatusBar {
    let settings = crate::app::settings();
    let models = models::rows()
        .into_iter()
        .filter(|row| row.installed && row.kind != "scribe")
        .map(|row| SpeechModel {
            id: row.id,
            name: row.name,
            active: row.active,
            languages: row
                .languages
                .split(',')
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty())
                .collect(),
        })
        .collect();
    StatusBar {
        language: settings.language,
        models,
        scribe: settings.scribe_enabled,
        hotkey: settings.hotkey,
        busy: dictation::busy(),
        processing: dictation::processing_step(),
    }
}

fn menu_action(id: &str, label: &str, checked: bool, section: &str) -> crate::MenuAction {
    crate::MenuAction {
        id: id.into(),
        label: label.into(),
        icon: SharedString::new(),
        shortcut: ModelRc::default(),
        danger: false,
        enabled: true,
        checked,
        separator: false,
        section: section.into(),
        submenu: false,
    }
}

/// Munrel's footer menu metrics: 8 px + 32 px per entry + 28 px per caption.
fn menu_height(items: &[crate::MenuAction]) -> f32 {
    if items.is_empty() {
        return 0.0;
    }
    let captions = items.iter().filter(|i| !i.section.is_empty()).count();
    8.0 + 32.0 * items.len() as f32 + 28.0 * captions as f32
}

fn render_status(w: &MainWindow, bar: &StatusBar) {
    use munrel_models::dictation_language as lang;
    let language: Vec<crate::MenuAction> = lang::language_options(bar.declared().as_deref())
        .into_iter()
        .map(|(code, label)| {
            menu_action(&code, &label, code.eq_ignore_ascii_case(&bar.language), "")
        })
        .collect();
    let mut model: Vec<crate::MenuAction> = bar
        .models
        .iter()
        .map(|m| menu_action(&m.id, &m.name, m.active, ""))
        .collect();
    model.push(menu_action(
        "models-settings",
        &crate::tr!("Télécharger des modèles dans Réglages…"),
        false,
        &crate::tr!("Gestion des modèles"),
    ));
    let clean = vec![
        menu_action("on", &crate::tr!("Actif"), bar.scribe, ""),
        menu_action("off", &crate::tr!("Inactif"), !bar.scribe, ""),
    ];
    let settings = crate::app::settings();
    let presets = backend::ai::all_presets(&settings);
    let active_preset = backend::ai::active_preset(&settings);
    let mut preset_menu: Vec<crate::MenuAction> = vec![menu_action(
        "preset-quick",
        &crate::tr!("Saisie rapide…"),
        false,
        "",
    )];
    preset_menu.extend(
        presets
            .iter()
            .map(|p| menu_action(&p.id, &p.title, p.id == active_preset.id, "")),
    );
    preset_menu.push(menu_action(
        "preset-settings",
        &crate::tr!("Gérer les presets et l’IA…"),
        false,
        &crate::tr!("Service : {}", backend::ai::active_service_label(&settings)),
    ));
    let model_label = match bar.active() {
        Some(m) => m.name.clone(),
        None if bar.models.is_empty() => crate::tr!("Aucun modèle prêt"),
        None => crate::tr!("Choisir un modèle"),
    };
    let record_label = match &bar.processing {
        Some(step) => step.clone(),
        None if bar.busy => crate::tr!("Arrêter"),
        None => crate::tr!("Dicter"),
    };
    let mut record = menu_action("record", &record_label, false, "");
    // Processing: the item only says the step; its click does nothing.
    if bar.processing.is_none() {
        record.shortcut = caps(&bar.hotkey);
    }
    let clean_label = if bar.scribe {
        crate::tr!("Nettoyer")
    } else {
        crate::tr!("Sans nettoyage")
    };
    let preset_label = if active_preset.uses_ai() {
        active_preset.title.clone()
    } else {
        crate::tr!("Local")
    };
    let ai_snap = munrel_providers::snapshot(backend::providers::host()).ok();
    let mut ai_menu: Vec<crate::MenuAction> = Vec::new();
    let mut ai_label = crate::tr!("Modèle IA");
    let signed_in = signed_in();
    // Without an account, only the user's own AI is shown.
    let mut own_ai = false;
    if let Some(snap) = &ai_snap {
        for c in snap
            .choices
            .iter()
            .filter(|c| signed_in || c.provider != munrel_providers::MANAGED)
        {
            own_ai |= c.value == snap.value;
            ai_menu.push(menu_action(&c.value, &c.label, c.value == snap.value, ""));
            if c.value == snap.value && !c.label.is_empty() {
                let short: String = c.label.chars().take(18).collect();
                ai_label = if c.label.chars().count() > 18 {
                    format!("{short}…")
                } else {
                    short
                };
            }
        }
    }
    ai_menu.push(menu_action(
        "ai-model-settings",
        &crate::tr!("Gérer les modèles…"),
        false,
        &crate::tr!("Modèle IA"),
    ));
    let decision_route = backend::providers::decision_route();
    let managed_decision_models = backend::providers::cached_decision_models();
    let managed_decision_details = backend::providers::cached_decision_details();
    let free_word = crate::tr!("Gratuit");
    let mut decision_menu: Vec<crate::MenuAction> = vec![menu_action(
        "off",
        &crate::tr!("Désactivée"),
        matches!(decision_route, munrel_providers::DecisionRoute::Off),
        "",
    )];
    let active_managed = match &decision_route {
        munrel_providers::DecisionRoute::Managed { model } => Some(model.as_str()),
        _ => None,
    };
    for id in &managed_decision_models {
        let label = munrel_providers::decision_model_display_label(
            id,
            &managed_decision_details,
            &free_word,
        );
        let checked = active_managed == Some(id.as_str());
        decision_menu.push(menu_action(&format!("managed:{id}"), &label, checked, ""));
    }
    decision_menu.push(menu_action(
        "custom-settings",
        &crate::tr!("Point d’accès personnalisé…"),
        matches!(
            decision_route,
            munrel_providers::DecisionRoute::Custom { .. }
        ),
        &crate::tr!("Décision"),
    ));
    let decision_label = match &decision_route {
        munrel_providers::DecisionRoute::Off => crate::tr!("Déc. : off"),
        munrel_providers::DecisionRoute::Managed { model } => {
            if model.is_empty() {
                crate::tr!("Décision")
            } else {
                let name = munrel_providers::decision_model_name(model, &managed_decision_details);
                let short: String = name.chars().take(18).collect();
                if name.chars().count() > 18 {
                    format!("Déc. : {short}…")
                } else {
                    format!("Déc. : {short}")
                }
            }
        }
        munrel_providers::DecisionRoute::Custom { model, .. } => {
            let tail = model.rsplit('/').next().unwrap_or(model.as_str());
            let short: String = tail.chars().take(16).collect();
            format!("Déc. : {short}")
        }
    };
    // Each item with its menu: the window matches them by position.
    let mut entries = vec![
        (
            menu_action("lang", &lang::language_label(&bar.language), false, ""),
            language,
        ),
        (menu_action("model", &model_label, false, ""), model),
        (menu_action("clean", &clean_label, false, ""), clean),
        (menu_action("preset", &preset_label, false, ""), preset_menu),
    ];
    if signed_in || own_ai {
        entries.push((menu_action("ai-model", &ai_label, false, ""), ai_menu));
    }
    if signed_in {
        entries.push((
            menu_action("decision", &decision_label, false, ""),
            decision_menu,
        ));
    }
    entries.push((record, Vec::new()));
    let (items, menus): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
    let heights: Vec<f32> = menus.iter().map(|m| menu_height(m)).collect();
    w.set_status_items(ModelRc::new(VecModel::from(items)));
    w.set_status_menus(ModelRc::new(VecModel::from(
        menus
            .into_iter()
            .map(|m| ModelRc::new(VecModel::from(m)))
            .collect::<Vec<_>>(),
    )));
    w.set_status_menu_heights(ModelRc::new(VecModel::from(heights)));
}

/// A status bar menu choice: the same settings the Réglages write.
fn status_chosen(item: &str, choice: &str) {
    use munrel_first_run::config::keys;
    use munrel_models::dictation_language as lang;
    let bar = status_bar();
    // As Munrel: language and model stay put while a take runs.
    if bar.busy && (item == "lang" || (item == "model" && choice != "models-settings")) {
        refresh_status();
        return;
    }
    match item {
        "lang" => crate::settings_panels::set(keys::DICTATION_LANGUAGE, choice),
        "model" if choice == "models-settings" => crate::app::open_settings("dictation"),
        "model" => {
            let Some(model) = bar.models.iter().find(|m| m.id == choice) else {
                return;
            };
            crate::settings_panels::set(keys::ACTIVE_MODEL, &model.id);
            // The language follows the model (Munrel's `set_active_model_for`).
            let declared = (!model.languages.is_empty()).then(|| model.languages.clone());
            let ui = crate::app::settings().ui_language;
            let negotiated = lang::negotiate(declared.as_deref(), &bar.language, &ui);
            if negotiated.change.is_some() && negotiated.language != bar.language {
                crate::settings_panels::set(keys::DICTATION_LANGUAGE, &negotiated.language);
            }
        }
        "clean" => crate::settings_panels::set(
            "echo.scribe_enabled",
            if choice == "on" { "true" } else { "false" },
        ),
        "ai-model" if choice == "ai-model-settings" => crate::app::open_settings("models"),
        "ai-model" => {
            if let Err(err) = munrel_providers::choose(backend::providers::host(), choice) {
                tracing::warn!(%err, "failed to switch AI model from status bar");
            }
            crate::settings_window::refresh_ai_settings();
            refresh_status();
        }
        "decision" if choice == "custom-settings" => crate::app::open_settings("models"),
        "decision" if choice == "off" => {
            if munrel_providers::save_decision_route(
                backend::providers::host(),
                &munrel_providers::DecisionRoute::Off,
            )
            .is_ok()
            {
                backend::telemetry::decision_route_changed("off");
            }
            crate::settings_window::refresh_ai_settings();
            refresh_status();
        }
        "decision" if choice.starts_with("managed:") => {
            let model = choice.trim_start_matches("managed:").to_owned();
            if munrel_providers::save_decision_route(
                backend::providers::host(),
                &munrel_providers::DecisionRoute::Managed { model },
            )
            .is_ok()
            {
                backend::telemetry::decision_route_changed("managed");
            }
            crate::settings_window::refresh_ai_settings();
            refresh_status();
        }
        "preset" if choice == "preset-settings" => show_automate(),
        "preset" if choice == "preset-quick" => crate::preset_quick_ask::open(None),
        "preset" => {
            let chosen = choice.to_owned();
            let settings = crate::app::settings();
            let preset = backend::ai::preset_by_id(&settings, &chosen);
            let preset_id = preset.id.clone();
            let preset_kind = preset.kind.as_str().to_owned();
            let source = backend::ai::active_source().as_str().to_owned();
            crate::app::save(move |s| s.ai_transform = preset_id);
            backend::telemetry::ai_preset_selected(preset_kind, source);
            crate::notch::refresh_preset();
            crate::settings_window::refresh();
            PENDING_ASK_ACTION.with(|p| *p.borrow_mut() = None);
            with_window(|w| {
                let _ = crate::preset_ask::ask(w.global::<crate::PresetAsk>(), &chosen);
            });
            crate::app::offer_ai();
        }
        _ => return,
    }
    refresh_status();
}

fn caps(chord: &str) -> ModelRc<SharedString> {
    let keys: Vec<SharedString> = munrel_first_run::hotkey::caps(chord)
        .into_iter()
        .map(SharedString::from)
        .collect();
    ModelRc::new(VecModel::from(keys))
}

/// The rail, as Munrel's Capture: « Ma semaine », then each group
/// (« Dictées · N ») with its newest rows and « Afficher N de plus ».
pub fn refresh_rail() {
    let limits = LIMITS.with(|l| *l.borrow());
    work(move || {
        let wanted: Vec<(Group, usize)> = RAIL_GROUPS
            .iter()
            .zip(limits)
            .map(|(&(g, _, _), n)| (g, n))
            .collect();
        let pages = history::open()
            .and_then(|db| db.rail_pages(&wanted).ok())
            .unwrap_or_default();
        backend::ui(move || apply_rail(pages));
    });
}

/// (id, label, icon key, depth, section, meta) → the rail's rows.
fn apply_rail(pages: Vec<munrel_history::RailGroupPage>) {
    let folded = FOLDED.with(|f| f.borrow().clone());
    let mut rows: Vec<(String, String, &'static str, i32, bool, String)> = vec![(
        "week".into(),
        crate::tr!("Ma semaine"),
        "layout-dashboard",
        0,
        false,
        String::new(),
    )];
    let mut order = Vec::new();
    let mut any = false;
    for (page, &(_, section, more)) in pages.into_iter().zip(RAIL_GROUPS.iter()) {
        if page.total == 0 {
            continue;
        }
        any = true;
        let (title, icon) = match page.group {
            Group::Meeting => (crate::tr!("Réunions"), "meeting"),
            _ => (crate::tr!("Dictées"), "mic"),
        };
        rows.push((
            section.into(),
            format!("{title} · {}", page.total),
            "section",
            0,
            true,
            String::new(),
        ));
        let open = !folded.contains(section);
        let listed = page.entries.len();
        for entry in page.entries {
            order.push(entry.id.clone());
            if open {
                rows.push((entry.id, entry.title, icon, 1, false, entry.time));
            }
        }
        let left = page.total.saturating_sub(listed);
        if open && left > 0 {
            rows.push((
                more.into(),
                crate::tr!("Afficher {} de plus", left.min(RAIL_PAGE)),
                "action",
                1,
                false,
                String::new(),
            ));
        }
    }
    if !any {
        rows.push((
            "empty".into(),
            crate::tr!("Aucune dictée pour l’instant"),
            "empty",
            1,
            false,
            String::new(),
        ));
    }
    ORDER.with(|o| *o.borrow_mut() = order);
    with_window(|w| {
        let icons = w.global::<Icons>();
        let nodes: Vec<TreeNode> = rows
            .into_iter()
            .map(|(id, label, icon, depth, section, meta)| TreeNode {
                expanded: section && !folded.contains(&id),
                id: id.into(),
                kind: match icon {
                    "section" | "action" | "empty" => icon,
                    _ => "",
                }
                .into(),
                label: label.into(),
                icon: match icon {
                    "layout-dashboard" => icons.get_layout_dashboard(),
                    "mic" => icons.get_mic(),
                    "meeting" => icons.get_meeting(),
                    _ => SharedString::new(),
                },
                depth,
                expandable: section,
                badge: SharedString::new(),
                meta: meta.into(),
                dot: SharedString::new(),
                device: SharedString::new(),
                device_icon: SharedString::new(),
            })
            .collect();
        w.set_nodes(ModelRc::new(VecModel::from(nodes)));
    });
}

/// A group folded or unfolded.
fn toggle_group(id: &str) {
    FOLDED.with(|f| {
        let mut f = f.borrow_mut();
        if !f.remove(id) {
            f.insert(id.to_owned());
        }
    });
    refresh_rail();
}

/// « Afficher plus » under a group: one more page of it.
fn show_more(row: &str) -> bool {
    let Some(slot) = RAIL_GROUPS.iter().position(|&(_, _, more)| more == row) else {
        return false;
    };
    LIMITS.with(|l| l.borrow_mut()[slot] += RAIL_PAGE);
    refresh_rail();
    true
}

/// Maj-clic: every dictation between two rail rows (the rows the search
/// leaves, as the rail counts them).
fn select_range(from: i32, to: i32) {
    with_window(|w| {
        let (lo, hi) = (from.min(to).max(0) as usize, from.max(to).max(0) as usize);
        let query = w.get_query().to_lowercase();
        let nodes = w.get_nodes();
        let mut ids = String::from(",");
        for i in lo..=hi.min(nodes.row_count().saturating_sub(1)) {
            let Some(n) = nodes.row_data(i) else { continue };
            if !n.kind.is_empty()
                || n.id == "week"
                || (!query.is_empty() && !n.label.to_lowercase().contains(&query))
            {
                continue;
            }
            ids.push_str(&n.id);
            ids.push(',');
        }
        w.set_rail_multi(if ids == "," {
            SharedString::new()
        } else {
            ids.into()
        });
    });
}

/// `2026-12-03T14:30:00+01:00` → « 14:30 » (local).
pub fn local_time(rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// The weekly dashboard and the « Passer à Munrel » card.
pub fn refresh_week() {
    work(|| {
        let stats = history::open().and_then(|db| db.week_stats().ok());
        backend::ui(move || {
            let numbers = stats
                .as_ref()
                .map_or(WeekNumbers::default(), |s| WeekNumbers {
                    words: s.words,
                    dictations: s.dictations,
                    words_per_minute: s.words_per_minute,
                    latency_ms: s.latency_ms,
                });
            let (monday, sunday) = match stats.as_ref().and_then(|s| s.monday.zip(s.sunday)) {
                Some(days) => days,
                None => munrel_history::week::week_of(chrono::Local::now().date_naive()),
            };
            let day = |d: chrono::NaiveDate| Day {
                day: d.day(),
                month: d.month(),
            };
            let subtitle = dashboard::subtitle(
                day(monday),
                day(sunday),
                &crate::tr!("tout est sur cet ordinateur"),
            );
            let figures: Vec<WeekFigure> = dashboard::figures(&numbers)
                .into_iter()
                .map(|f| WeekFigure {
                    value: f.value.into(),
                    label: f.label.into(),
                })
                .collect();
            with_window(|w| {
                // Asked only while the dashboard is on screen: the rule
                // records an appearance (once per launch, cadence).
                let card = w.window().is_visible()
                    && w.get_doc() == "week"
                    && backend::upsell::card_visible();
                w.set_week_subtitle(subtitle.into());
                w.set_figures(ModelRc::new(VecModel::from(figures)));
                w.set_upsell_visible(card);
                let copy = crate::core::upsell::COPY;
                let text = |id: &str| crate::i18n::text(id, &[]);
                w.set_upsell_title(text(copy.card_title).into());
                w.set_upsell_body(text(copy.card_body).into());
                w.set_upsell_action(text(copy.card_action).into());
                w.set_upsell_close(text(copy.card_close).into());
            });
        });
    });
}

// ---------------------------------------------------------------- wiring

/// Automate is the shared presets editor (`munrel_first_run::presets`); here
/// one preset also runs on every dictation.
mod presets_glue {
    use crate::{AutoPreset, AutoPresetVar, MainWindow, PresetsData, SpecialItem, TokenInsert};
    munrel_first_run::presets_glue!(MainWindow);
}

/// Switches the window to Automate (the AI presets), showing it if needed.
pub fn show_automate() {
    open();
    with_window(|w| {
        w.set_space("automate".into());
        presets_glue::refresh(w);
        sync_active_preset(w);
    });
}

/// Switches the window to Automate and selects the given preset (by local id or recipe id).
pub fn show_automate_preset(id: &str) {
    open();
    let target = id.to_owned();
    with_window(|w| {
        w.set_space("automate".into());
        presets_glue::refresh_and_open(w, target);
        sync_active_preset(w);
    });
}

/// Refreshes preset surfaces after a preset was installed or uninstalled.
pub fn notify_presets_changed() {
    with_window(|w| {
        presets_glue::refresh(w);
        sync_active_preset(w);
        refresh_run_options(w);
    });
    crate::notch::refresh_preset();
    crate::settings_window::refresh_ai_settings();
    refresh_status();
}

fn sync_active_preset(w: &MainWindow) {
    let active = crate::app::settings().ai_transform;
    w.global::<crate::PresetsData>()
        .set_active_preset_id(active.as_str().into());
}

fn install_presets(w: &MainWindow) {
    presets_glue::install(w);
    let g = w.global::<crate::PresetsData>();
    g.set_show_activate(true);
    g.on_activate_preset(|id| {
        let s = crate::app::settings();
        let chosen = backend::ai::preset_by_id(&s, &id);
        let source = backend::ai::active_source().as_str().to_owned();
        let kind = chosen.kind.as_str().to_owned();
        crate::app::save(move |st| st.ai_transform = chosen.id);
        backend::telemetry::ai_preset_selected(kind, source);
        crate::notch::refresh_preset();
        crate::settings_window::refresh_ai_settings();
        PENDING_ASK_ACTION.with(|p| *p.borrow_mut() = None);
        with_window(|w| {
            sync_active_preset(w);
            let _ = crate::preset_ask::ask(
                w.global::<crate::PresetAsk>(),
                &crate::app::settings().ai_transform,
            );
        });
        crate::app::offer_ai();
        refresh_status();
    });
    g.on_notify(|_, _, change| {
        backend::telemetry::ai_preset_changed(change.into());
        with_window(refresh_run_options);
        crate::notch::refresh_preset();
        crate::settings_window::refresh_ai_settings();
        refresh_status();
    });
    g.on_quick_ask(|id| {
        crate::preset_quick_ask::open(Some(&id));
    });
    g.on_open_marketplace(|| {
        with_window(|w| {
            w.set_space("marketplace".into());
            backend::marketplace::ensure_loaded(w);
        });
    });
    w.on_space_changed(|space| {
        if space == "automate" {
            with_window(|w| {
                presets_glue::refresh(w);
                sync_active_preset(w);
            });
        } else if space == "marketplace" {
            with_window(backend::marketplace::ensure_loaded);
        }
    });
}

fn wire(w: &MainWindow) {
    install_presets(w);
    backend::marketplace::install(w);
    w.global::<crate::PresetAsk>().on_answer(|index| {
        let pending = PENDING_ASK_ACTION.with(|p| p.borrow_mut().take());
        match pending {
            Some(PendingAskAction::Apply {
                record,
                version,
                preset_id,
            }) => {
                let mut picked = None;
                with_window(|w| {
                    picked = crate::preset_ask::take_choice(
                        w.global::<crate::PresetAsk>(),
                        &preset_id,
                        index,
                    );
                });
                if let Some(choice) = picked {
                    run_option(
                        record,
                        format!("{PRESET_PREFIX}{preset_id}{CHOICE_SEP}{choice}"),
                        version,
                    );
                }
            }
            Some(PendingAskAction::Retranscribe {
                id,
                value_prefix,
                preset_id,
            }) => {
                let mut picked = None;
                with_window(|w| {
                    picked = crate::preset_ask::take_choice(
                        w.global::<crate::PresetAsk>(),
                        &preset_id,
                        index,
                    );
                });
                if let Some(choice) = picked {
                    retranscribe(
                        id,
                        format!("{value_prefix}|{preset_id}{CHOICE_SEP}{choice}"),
                    );
                }
            }
            None => {
                with_window(|w| {
                    crate::preset_ask::answer(w.global::<crate::PresetAsk>(), index);
                    sync_active_preset(w);
                });
                crate::settings_window::refresh();
                refresh_status();
            }
        }
    });
    w.window().on_close_requested(|| {
        crate::backend::dictation::MAIN_FOCUSED.store(false, std::sync::atomic::Ordering::Relaxed);
        crate::app::note_window_hidden("main");
        slint::CloseRequestResponse::HideWindow
    });
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        w.window().on_winit_window_event(|_, event| {
            if let WindowEvent::Focused(focused) = event {
                crate::backend::dictation::MAIN_FOCUSED
                    .store(*focused, std::sync::atomic::Ordering::Relaxed);
                if *focused {
                    backend::ai::refresh_account_summary_if_stale();
                }
            }
            EventResult::Propagate
        });
    }
    w.on_open_doc(|doc| {
        if show_more(&doc) {
            let shown = SHOWN.with(|s| s.borrow().clone());
            with_window(|w| w.set_doc(shown.into()));
        } else {
            with_window(|w| show_doc(w, &doc));
        }
    });
    w.on_toggle_node(|id| toggle_group(&id));
    w.on_select_range(select_range);
    w.on_delete_many(|ids| {
        let ids: Vec<String> = ids
            .split(',')
            .filter(|i| !i.is_empty() && *i != "week")
            .map(str::to_owned)
            .collect();
        confirm_delete_many(ids);
    });
    w.on_open_settings(|section| crate::app::open_settings(&section));
    w.on_status_action(|id| {
        if id == "record" {
            if dictation::busy() {
                dictation::stop();
            } else {
                crate::app::start_take();
            }
        }
    });
    w.on_status_chosen(|item, choice| status_chosen(&item, &choice));
    w.on_upsell_discover(|| {
        let url = backend::upsell::clicked(crate::core::upsell::Surface::Dashboard);
        crate::app::open_url(&url);
    });
    w.on_upsell_dismiss(|| {
        backend::upsell::refuse_card();
        with_window(|w| w.set_upsell_visible(false));
    });
    w.on_import_file(import_file);
    w.on_delete_record(|id| confirm_delete(id.to_string()));
    w.on_record_action(|id, action| record_action(&id, &action));
    w.on_retranscribe_done(|id, value| retranscribe(id.into(), value.into()));
    w.on_history_menu(|| crate::app::open_settings("data"));
    w.on_dismiss_notice(|| set_notice(""));
    w.on_notice_act(|| {
        if let Some(action) = NOTICE_ACTION.with(|a| *a.borrow()) {
            action();
        }
    });
    w.on_back(|| step(-1));
    w.on_forward(|| step(1));

    let capture = w.global::<CaptureBackend>();
    capture.set_real(true);
    capture.set_standalone(true);
    capture.on_fix_word(
        |record, version, block, start, end, original, next, scope, always| {
            fix_word(
                record.into(),
                version.into(),
                block,
                start,
                end,
                original.into(),
                next.into(),
                scope == "everywhere",
                always,
            )
        },
    );
    capture.on_act(|record, action, version| act(record.into(), action.into(), version.into()));
    capture.on_set_type(|_, _| {});
    capture.on_play(|record, at, rate| play(record.into(), at as f64, rate as f64));
    capture.on_stop(|| work(|| player().stop()));
    capture.on_run(|record, candidate, version| {
        run_option(record.into(), candidate.into(), version.into())
    });
    refresh_run_options(w);
    // « Appliquer » is a Picker: its list is laid out by munrel_first_run::picker,
    // wired on every window (without it the list is always empty).
    munrel_first_run::install_picker_text!(w; PickerText, PickerOption, PickerLayout, PickerSlot, RollGlyph);
    munrel_first_run::install_capture_text!(w; CaptureText);
    w.global::<LiveCapture>().on_cancel_import(cancel_import);
    // The player's waveform, as in Munrel: `bars` peaks of the record's audio.
    w.global::<RecordWaveform>().on_load(|record, bars| {
        let record = record.to_string();
        let bars = bars.clamp(1, 4096) as usize;
        work(move || {
            let Some(peaks) = waveform_peaks(&record, bars) else {
                return;
            };
            backend::ui(move || {
                with_window(|w| {
                    let g = w.global::<RecordWaveform>();
                    g.set_peaks(ModelRc::new(VecModel::from(peaks)));
                    g.set_record_id(record.into());
                })
            });
        });
    });
}

/// The record's waveform as `bars` peaks (0..1), off the UI thread.
fn waveform_peaks(record: &str, bars: usize) -> Option<Vec<f32>> {
    use munrel_history::audio;
    if let Some((id, envelope)) = ENVELOPE.lock().ok()?.as_ref()
        && id == record
    {
        return Some(audio::resample_peaks(envelope, bars));
    }
    let part = open_record().filter(|r| r.id == record)?.audio?;
    let envelope = audio::envelope(record, &part).ok()?;
    let peaks = audio::resample_peaks(&envelope, bars);
    if let Ok(mut slot) = ENVELOPE.lock() {
        *slot = Some((record.to_owned(), envelope));
    }
    Some(peaks)
}

/// What the centre shows: "week" or a record.
fn show_doc(w: &MainWindow, doc: &str) {
    SHOWN.with(|s| *s.borrow_mut() = doc.to_owned());
    w.set_doc(doc.into());
    match doc {
        "week" => refresh_week(),
        id => load_record(id.to_owned()),
    }
}

/// Previous / next dictation of the rail.
fn step(delta: i32) {
    with_window(|w| {
        let current = w.get_doc().to_string();
        let next = ORDER.with(|o| {
            let order = o.borrow();
            let at = order.iter().position(|id| *id == current)?;
            let to = at as i32 + delta;
            (to >= 0).then(|| order.get(to as usize).cloned()).flatten()
        });
        if let Some(id) = next {
            show_doc(w, &id);
        }
    });
}

fn load_record(id: String) {
    work(move || {
        player().stop();
        let record = history::open().and_then(|db| db.record(&id).ok().flatten());
        let Some(record) = record else {
            toast(crate::tr!("Cette dictée n’existe plus."));
            return;
        };
        *OPEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(record.clone());
        let suggestion = record.suggestion.clone();
        backend::ui(move || {
            let model = munrel_first_run::capture_record!(
                record,
                CaptureRecord,
                CaptureVersion,
                CaptureTurn,
                CaptureShare
            );
            with_window(|w| {
                if w.get_doc().as_str() == model.id.as_str() {
                    let capture = w.global::<CaptureBackend>();
                    let rec_id = model.id.to_string();
                    capture.set_record(model);
                    capture.set_loading(false);
                    show_suggestion(&capture, &rec_id, suggestion.as_ref());
                }
            });
        });
    });
}

fn show_suggestion(
    capture: &CaptureBackend,
    record_id: &str,
    suggestion: Option<&munrel_history::Suggestion>,
) {
    match suggestion {
        Some(s) => {
            capture.set_suggestion_id(s.candidate_id.as_str().into());
            capture.set_suggestion_label(s.label.as_str().into());
            capture.set_suggestion_text(s.transformation.as_str().into());
            capture.set_suggestion_record(record_id.into());
        }
        None => {
            if capture.get_suggestion_record().as_str() == record_id {
                capture.set_suggestion_record(SharedString::new());
            }
        }
    }
}

/// Reloads the record on screen if a suggestion was just stored for it.
pub fn suggestion_stored(record: &str) {
    let record = record.to_owned();
    backend::ui(move || {
        if SHOWN.with(|s| *s.borrow() == record) {
            load_record(record);
        }
    });
}

/// Clears a stored suggestion from the UI and `history.db`.
pub fn forget_suggestion(record: String) {
    {
        let record = record.clone();
        backend::ui(move || {
            with_window(|w| {
                let capture = w.global::<CaptureBackend>();
                if capture.get_suggestion_record().as_str() == record {
                    capture.set_suggestion_record(SharedString::new());
                }
            });
        });
    }
    work(move || {
        if let Some(db) = history::open() {
            let _ = db.clear_suggestion(&record);
        }
        if let Ok(mut open) = OPEN.lock() {
            if let Some(r) = open.as_mut().filter(|r| r.id == record) {
                r.suggestion = None;
            }
        }
    });
}

fn open_record() -> Option<Record> {
    OPEN.lock().ok().and_then(|o| o.clone())
}

/// « Supprimer »: asked once more under the top bar (the text and the audio
/// cannot come back).
fn confirm_delete(id: String) {
    confirm_delete_many(vec![id]);
}

/// Suppr / ⌫ on the rail, one row or the multi-selection: one question.
fn confirm_delete_many(ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let question = if ids.len() == 1 {
        crate::tr!("Supprimer cette dictée et son audio ? Ils ne pourront pas être récupérés.")
    } else {
        crate::tr!(
            "Supprimer ces {} dictées et leur audio ? Elles ne pourront pas être récupérées.",
            ids.len()
        )
    };
    PENDING_DELETE.with(|p| *p.borrow_mut() = Some(ids));
    set_notice_with_action(&question, &crate::tr!("Supprimer"), || {
        if let Some(ids) = PENDING_DELETE.with(|p| p.borrow_mut().take()) {
            set_notice("");
            delete_records(ids);
        }
    });
}

fn delete_records(ids: Vec<String>) {
    work(move || {
        player().stop();
        let failed = ids.iter().filter_map(|id| history::delete(id).err()).next();
        backend::ui(move || {
            with_window(|w| {
                w.set_rail_multi(SharedString::new());
                if ids.iter().any(|id| w.get_doc().as_str() == id.as_str()) {
                    show_doc(w, "week");
                }
            });
            refresh_all();
            if let Some(error) = failed {
                toast(crate::tr!("Suppression impossible : {}", error));
            }
        });
    });
}

/// The page's menu actions that need no version (« Supprimer », « Re-transcrire… »).
fn record_action(id: &str, action: &str) {
    match action {
        "delete" => confirm_delete(id.to_owned()),
        "retranscribe" => open_retranscribe(id),
        "copy" => {
            if let Some(text) = history::text(id) {
                crate::app::copy_to_clipboard(text);
                toast(crate::tr!("Copié"));
            }
        }
        _ => toast(crate::tr!("Indisponible dans Munrel Dictate.")),
    }
}

/// Opens the « Re-transcrire… » popover with the installed speech models and available presets.
fn open_retranscribe(id: &str) {
    let installed: Vec<models::ModelRow> = models::rows()
        .into_iter()
        .filter(|row| row.installed && row.kind != "scribe")
        .collect();
    let ids: Vec<SharedString> = installed.iter().map(|r| r.id.as_str().into()).collect();
    let names: Vec<SharedString> = installed.iter().map(|r| r.name.as_str().into()).collect();
    let current = installed.iter().position(|r| r.active).unwrap_or(0) as i32;
    let (preset_ids, preset_names) = build_retranscribe_presets(
        &crate::app::settings(),
        &munrel_first_run::presets::listed(),
    );
    let preset_ids: Vec<SharedString> = preset_ids.into_iter().map(SharedString::from).collect();
    let preset_names: Vec<SharedString> =
        preset_names.into_iter().map(SharedString::from).collect();
    with_window(|w| {
        let capture = w.global::<CaptureBackend>();
        capture.set_stt_model_ids(ModelRc::new(VecModel::from(ids)));
        capture.set_stt_model_names(ModelRc::new(VecModel::from(names)));
        capture.set_stt_model_current(current);
        capture.set_retranscribe_preset_ids(ModelRc::new(VecModel::from(preset_ids)));
        capture.set_retranscribe_preset_names(ModelRc::new(VecModel::from(preset_names)));
        capture.set_retranscribe_preset_current(0);
        w.set_retranscribe_id(id.into());
    });
}

struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plain_audio(record: &Record, scratch: &std::path::Path) -> Result<Vec<PathBuf>, String> {
    let audio = record
        .audio
        .as_ref()
        .ok_or_else(|| crate::tr!("Cet enregistrement n’a pas d’audio à re-transcrire"))?;
    let mut paths = Vec::new();
    for (index, track) in audio.playback_tracks().into_iter().enumerate() {
        if track.key.is_none() {
            paths.push(track.path.clone());
            continue;
        }
        let (bytes, ext) =
            munrel_history::audio::plain_track_bytes(track).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(scratch).map_err(|e| e.to_string())?;
        let path = scratch.join(format!("track-{index}.{ext}"));
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        paths.push(path);
    }
    if paths.is_empty() {
        return Err(crate::tr!(
            "Cet enregistrement n’a pas d’audio à re-transcrire"
        ));
    }
    Ok(paths)
}

/// Re-transcribes entry `id` in place from `RetranscribePanel` (`"language|diarize|scribe|model id|preset id"`).
fn retranscribe(id: String, value: String) {
    if IMPORT_CANCEL.lock().map(|c| c.is_some()).unwrap_or(true) {
        return toast(crate::tr!("Un import est déjà en cours."));
    }
    let (requested_lang, diarize, scribe, chosen_model, chosen_preset) =
        parse_retranscribe_payload(&value);
    if let Some(preset_id) = chosen_preset.as_deref()
        && !preset_id.contains(CHOICE_SEP)
    {
        let mut asked = false;
        with_window(|w| {
            asked = crate::preset_ask::ask(w.global::<crate::PresetAsk>(), preset_id);
        });
        if asked {
            let value_prefix = format!(
                "{requested_lang}|{}|{}|{}",
                if diarize { "1" } else { "0" },
                if scribe { "1" } else { "0" },
                chosen_model.as_deref().unwrap_or("")
            );
            PENDING_ASK_ACTION.with(|p| {
                *p.borrow_mut() = Some(PendingAskAction::Retranscribe {
                    id,
                    value_prefix,
                    preset_id: preset_id.to_owned(),
                });
            });
            return;
        }
    }
    let _diarize = diarize;

    work(move || {
        let Some(db) = history::open() else {
            return toast(crate::tr!("Historique introuvable."));
        };
        let record = match db.record(&id) {
            Ok(Some(rec)) => rec,
            Ok(None) => return toast(crate::tr!("Cette dictée n’existe plus.")),
            Err(e) => return toast(crate::tr!("Lecture impossible : {}", e)),
        };
        let settings = crate::app::settings();
        let (spec, resolved_model_id, declared_langs) = match chosen_model.as_deref() {
            None | Some("imported") => {
                let spec = match models::engine_spec() {
                    Ok(spec) => spec,
                    Err(e) => return toast(e),
                };
                let model_id = settings
                    .imported_model
                    .as_ref()
                    .map(|m| m.name.clone())
                    .or_else(|| settings.model_id.clone())
                    .unwrap_or_else(|| "imported".to_owned());
                (spec, model_id, None)
            }
            Some(model_id) => {
                let Some(service) = models::service() else {
                    return toast(crate::tr!("Service des modèles indisponible."));
                };
                let spec = match munrel_live::models::EngineSpec::installed(&service, model_id) {
                    Ok(spec) => spec,
                    Err(e) => return toast(e.to_string()),
                };
                let declared = models::rows()
                    .into_iter()
                    .find(|r| r.id == model_id)
                    .map(|r| {
                        r.languages
                            .split(',')
                            .map(|c| c.trim().to_owned())
                            .filter(|c| !c.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .filter(|l| !l.is_empty());
                (spec, model_id.to_owned(), declared)
            }
        };

        let ui_lang = crate::i18n::resolve(&settings.ui_language);
        let asked = munrel_models::dictation_language::negotiate(
            declared_langs.as_deref(),
            if requested_lang.is_empty() {
                "auto"
            } else {
                &requested_lang
            },
            &ui_lang,
        );
        let language = if asked.change.is_none() {
            asked.language
        } else {
            munrel_models::dictation_language::negotiate(
                declared_langs.as_deref(),
                &settings.language,
                &ui_lang,
            )
            .language
        };

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let Ok(mut slot) = IMPORT_CANCEL.lock() else {
                return toast(crate::tr!("Un import est déjà en cours."));
            };
            if slot.is_some() {
                return toast(crate::tr!("Un import est déjà en cours."));
            }
            *slot = Some(Arc::clone(&cancel));
        }
        let preparing = crate::tr!("Re-transcription de {}…", record.title);
        backend::ui(move || {
            with_window(|w| {
                let live = w.global::<LiveCapture>();
                live.set_import_status(preparing.into());
                live.set_import_percent(0.0);
            })
        });

        let scratch = ScratchDir(std::env::temp_dir().join(format!(
            "munrel-dictate-retranscribe-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        )));
        let decoded = plain_audio(&record, &scratch.0).and_then(|paths| {
            let scribe_ready = scribe && backend::get().is_some_and(|b| b.scribe_ready());
            let scribe_fallback =
                if !language.trim().is_empty() && !language.eq_ignore_ascii_case("auto") {
                    language.clone()
                } else {
                    crate::backend::scribe::fallback_language(&settings)
                };
            let mut config = munrel_live::FileConfig::new(dictation::engine_slot(), Some(spec));
            config.language = language.clone();
            config.cancel = Some(Arc::clone(&cancel));
            config.post = munrel_live::PostProcess {
                scribe_provider: scribe_ready
                    .then(|| crate::backend::scribe::provider(scribe_fallback)),
                history: None,
                keep_every_take: true,
                text_filter: history::dictionary(),
                ..munrel_live::PostProcess::default()
            };
            munrel_live::transcribe_files(&paths, config, |event| {
                if let Some(line) = backend::import_line(&event) {
                    backend::ui(move || {
                        with_window(|w| w.global::<LiveCapture>().set_import_status(line.into()))
                    });
                }
            })
            .map_err(|e| match e {
                munrel_live::LiveError::Canceled => crate::tr!("Re-transcription annulée"),
                other => crate::tr!("Re-transcription impossible : {}", other),
            })
        });
        drop(scratch);
        if let Ok(mut slot) = IMPORT_CANCEL.lock() {
            *slot = None;
        }

        let fresh = match decoded {
            Ok(fresh) => fresh,
            Err(message) => {
                backend::ui(|| {
                    with_window(|w| w.global::<LiveCapture>().set_import_status("".into()))
                });
                return toast(message);
            }
        };
        let outcome = munrel_history::Retranscription {
            raw_text: fresh.raw_text.clone().unwrap_or_else(|| fresh.text.clone()),
            scribe_step: fresh
                .steps
                .iter()
                .find(|step| step.mode_id == munrel_live::scribe::SCRIBE_STEP_MODE_ID)
                .and_then(|step| serde_json::to_value(step).ok()),
            language: fresh.language.clone(),
            model: resolved_model_id,
            speakers: None,
        };
        match db.apply_retranscription(&id, &outcome) {
            Ok(new_text) => {
                let mut preset_error: Option<(String, String)> = None;
                let ran_preset = chosen_preset.is_some();
                if let Some(spec) = chosen_preset
                    && let Some((preset, choice, mode_id, mode_name)) =
                        resolve_preset_spec(&settings, &spec)
                {
                    let status = crate::tr!("Application de « {} »…", mode_name);
                    let status_name = mode_name.clone();
                    backend::ui(move || {
                        with_window(|w| w.global::<LiveCapture>().set_import_status(status.into()))
                    });
                    let started = std::time::Instant::now();
                    match backend::ai::run_preset_blocking(
                        &settings,
                        &preset,
                        choice.as_deref(),
                        &new_text,
                    ) {
                        Ok(output) => {
                            let took = started.elapsed().as_millis() as u64;
                            if let Err(err) = db.append_applied_timed(
                                &id,
                                &mode_id,
                                &mode_name,
                                &new_text,
                                &output,
                                Some(took),
                            ) {
                                preset_error = Some((
                                    status_name,
                                    crate::tr!("Version non enregistrée : {}", err),
                                ));
                            }
                        }
                        Err(err) => preset_error = Some((status_name, err)),
                    }
                }
                if !ran_preset {
                    dictation::spawn_suggestion_for_record(id.clone(), new_text);
                }
                backend::ui(|| {
                    with_window(|w| w.global::<LiveCapture>().set_import_status("".into()))
                });
                if let Some((mode_name, err)) = preset_error {
                    show_preset_error(&mode_name, &err);
                } else {
                    toast(crate::tr!("Enregistrement re-transcrit"));
                }
                backend::ui(move || {
                    refresh_rail();
                    with_window(|w| {
                        if w.get_doc().as_str() == id.as_str() {
                            load_record(id);
                        }
                    });
                });
            }
            Err(e) => {
                backend::ui(|| {
                    with_window(|w| w.global::<LiveCapture>().set_import_status("".into()))
                });
                toast(e.to_string());
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn fix_word(
    record: String,
    version: String,
    block: i32,
    start: i32,
    end: i32,
    original: String,
    next: String,
    everywhere: bool,
    always: bool,
) {
    work(move || {
        // A generated version is shown as one text: re-read it once fixed.
        let reread = version != "raw";
        let fix = WordFix {
            version_id: version,
            block: block.max(0) as usize,
            start: start.max(0) as usize,
            end: end.max(0) as usize,
            original: original.clone(),
            next: next.clone(),
            scope: if everywhere {
                FixScope::Everywhere
            } else {
                FixScope::Here
            },
        };
        let saved = history::open()
            .ok_or_else(|| crate::tr!("Historique introuvable."))
            .and_then(|db| db.fix_word(&record, &fix).map_err(|e| e.to_string()));
        match saved {
            Ok(_) => {
                if always {
                    if let Err(error) = munrel_history::dictionary::add_always(&original, &next) {
                        toast(crate::tr!("Dictionnaire non modifié : {}", error));
                    } else {
                        toast(crate::tr!(
                            "Ajouté au dictionnaire · appliqué dès la prochaine dictée"
                        ));
                    }
                }
                if let Some(db) = history::open()
                    && let Ok(Some(fresh)) = db.record(&record)
                {
                    *OPEN.lock().unwrap_or_else(|p| p.into_inner()) = Some(fresh);
                }
                if reread {
                    backend::ui(move || load_record(record));
                }
            }
            Err(error) => {
                toast(crate::tr!("Correction non enregistrée : {}", error));
                backend::ui(move || load_record(record));
            }
        }
    });
}

/// Copies, exports, and version actions of the version on screen.
fn act(record: String, action: String, version: String) {
    if action == "dismiss-suggestion" {
        return forget_suggestion(record);
    }
    if let Some(index) = version
        .strip_prefix("step-")
        .and_then(|i| i.parse::<usize>().ok())
    {
        match action.as_str() {
            "delete-version" => {
                return work(move || {
                    match history::open()
                        .ok_or_else(|| crate::tr!("Historique introuvable."))
                        .and_then(|db| db.delete_step(&record, index).map_err(|e| e.to_string()))
                    {
                        Ok(()) => {
                            toast(crate::tr!("Version supprimée"));
                            backend::ui(move || {
                                refresh_rail();
                                with_window(|w| {
                                    if w.get_doc().as_str() == record.as_str() {
                                        load_record(record);
                                    }
                                });
                            });
                        }
                        Err(e) => toast(crate::tr!("Suppression impossible : {}", e)),
                    }
                });
            }
            "rerun" => {
                return work(move || {
                    let step = history::open()
                        .ok_or_else(|| crate::tr!("Historique introuvable."))
                        .and_then(|db| db.step(&record, index).map_err(|e| e.to_string()));
                    match step {
                        Ok(Some((mode, input)))
                            if mode == munrel_history::SCRIBE_STEP_ID || mode == "scribe" =>
                        {
                            backend::ui(move || {
                                if input.trim().is_empty() {
                                    clean(record, "raw".to_owned());
                                } else {
                                    clean_source(record, input);
                                }
                            });
                        }
                        Ok(Some((mode, input))) => {
                            let settings = crate::app::settings();
                            if let Some((preset, choice, mode_id, mode_name)) =
                                resolve_preset_spec(&settings, &mode)
                            {
                                backend::ui(move || {
                                    if input.trim().is_empty() {
                                        apply_preset(
                                            record,
                                            "raw".to_owned(),
                                            None,
                                            preset,
                                            choice,
                                            mode_id,
                                            mode_name,
                                        );
                                    } else {
                                        apply_preset(
                                            record,
                                            String::new(),
                                            Some(input),
                                            preset,
                                            choice,
                                            mode_id,
                                            mode_name,
                                        );
                                    }
                                });
                            } else {
                                toast(crate::tr!("Le preset de cette version n’existe plus."));
                            }
                        }
                        Ok(None) => toast(crate::tr!("Cette version ne peut pas être relancée.")),
                        Err(e) => toast(e),
                    }
                });
            }
            _ => {}
        }
    }
    let format = match action.as_str() {
        "copy-plain" | "export-txt" => Format::Plain,
        "copy-markdown" | "export-md" => Format::Markdown,
        "copy-timecodes" => Format::Timecodes,
        "export-srt" => Format::Srt,
        "export-audio" => {
            return work(move || {
                let Some(rec) = open_record().filter(|r| r.id == record) else {
                    return;
                };
                match export::export_audio(&rec, &export::downloads_dir()) {
                    Ok(path) => toast(crate::tr!(
                        "Audio exporté dans Téléchargements · {}",
                        imports::file_name(&path)
                    )),
                    Err(e) => toast(crate::tr!("Export audio impossible : {}", e)),
                }
            });
        }
        _ => return toast(crate::tr!("Indisponible dans Munrel Dictate.")),
    };
    work(move || {
        let Some(rec) = open_record().filter(|r| r.id == record) else {
            return;
        };
        let text = match export::render(&rec, &version, format) {
            Ok(text) => text,
            Err(e) => return toast(e.to_string()),
        };
        if action.starts_with("copy-") {
            crate::app::copy_to_clipboard(text);
            toast(crate::tr!("Copié"));
            return;
        }
        match export::write_file(
            &export::downloads_dir(),
            &rec.title,
            format.extension(),
            text.as_bytes(),
        ) {
            Ok(path) => toast(crate::tr!(
                "Exporté dans Téléchargements · {}",
                imports::file_name(&path)
            )),
            Err(e) => toast(crate::tr!("Export impossible : {}", e)),
        }
    });
}

fn play(record: String, at: f64, rate: f64) {
    work(move || {
        let part = open_record()
            .filter(|r| r.id == record)
            .and_then(|r| r.audio);
        let Some(part) = part else {
            return toast(crate::tr!("Audio introuvable"));
        };
        if let Err(e) = player().play(&record, &part, at, rate) {
            toast(crate::tr!("Lecture impossible : {}", e));
        }
    });
}

/// UI thread: `record` shows a run of `label` in flight (its text tinted and
/// pulsing, a spinner line) until [`clear_applying`].
fn set_applying(record: &str, label: &str) {
    let text = crate::tr!("Application de « {} »…", label);
    with_window(|w| {
        let capture = w.global::<CaptureBackend>();
        capture.set_applying_label(text.into());
        capture.set_applying_record(record.into());
    });
}

/// UI thread: the run on `record` ended (another record's run stays shown).
fn clear_applying(record: &str) {
    with_window(|w| {
        let capture = w.global::<CaptureBackend>();
        if capture.get_applying_record().as_str() == record {
            capture.set_applying_record(SharedString::new());
        }
    });
}

fn is_applying(record: &str) -> bool {
    let mut busy = false;
    with_window(|w| {
        busy = w.global::<CaptureBackend>().get_applying_record().as_str() == record;
    });
    busy
}

fn resolve_preset_spec(
    settings: &crate::core::settings::Settings,
    spec: &str,
) -> Option<(munrel_live::presets::Preset, Option<String>, String, String)> {
    let raw = spec.strip_prefix(PRESET_PREFIX).unwrap_or(spec);
    let (preset_id, choice) = match raw.split_once(CHOICE_SEP) {
        Some((id, val)) if !val.trim().is_empty() => (id.trim(), Some(val.trim().to_owned())),
        Some((id, _)) => (id.trim(), None),
        None => (raw.trim(), None),
    };
    let preset = backend::ai::all_presets(settings)
        .into_iter()
        .find(|p| p.id == preset_id && p.uses_ai())?;
    let mode_id = match &choice {
        Some(c) => format!("{preset_id}{CHOICE_SEP}{c}"),
        None => preset_id.to_owned(),
    };
    let mode_name = match &choice {
        Some(c) if preset.kind == munrel_live::presets::PresetKind::Translation => {
            format!(
                "{} → {}",
                preset.title,
                munrel_live::presets::target_language_label(c)
            )
        }
        Some(c) => format!("{} → {c}", preset.title),
        None => preset.title.clone(),
    };
    Some((preset, choice, mode_id, mode_name))
}

fn run_option(record: String, candidate: String, version: String) {
    if candidate == SCRIBE_CANDIDATE {
        return clean(record, version);
    }
    if candidate == SUGGEST_CANDIDATE {
        return suggest_for_record(record, version);
    }
    let raw = candidate
        .strip_prefix(PRESET_PREFIX)
        .or_else(|| candidate.strip_prefix("snippet:"))
        .unwrap_or(&candidate);
    let normalized_candidate = if candidate.starts_with("snippet:") {
        format!("{PRESET_PREFIX}{raw}")
    } else {
        candidate.clone()
    };
    if !raw.contains(CHOICE_SEP) {
        let preset_id = raw.trim();
        let mut asked = false;
        with_window(|w| {
            asked = crate::preset_ask::ask(w.global::<crate::PresetAsk>(), preset_id);
        });
        if asked {
            PENDING_ASK_ACTION.with(|p| {
                *p.borrow_mut() = Some(PendingAskAction::Apply {
                    record,
                    version,
                    preset_id: preset_id.to_owned(),
                });
            });
            return;
        }
    }
    let settings = crate::app::settings();
    let Some((preset, choice, mode_id, mode_name)) =
        resolve_preset_spec(&settings, &normalized_candidate)
    else {
        return toast(crate::tr!("Ce preset n’existe plus."));
    };
    apply_preset(record, version, None, preset, choice, mode_id, mode_name);
}

fn suggest_for_record(record: String, version: String) {
    if is_applying(&record) {
        return;
    }
    let Some(backend) = backend::get() else {
        return toast(crate::tr!("Service IA indisponible."));
    };
    set_notice("");
    set_applying(&record, &crate::tr!("Suggestion…"));
    backend.spawn(async move {
        let text = {
            let rec = record.clone();
            let ver = version.clone();
            tokio::task::spawn_blocking(move || {
                history::open()
                    .and_then(|db| db.record(&rec).ok().flatten())
                    .and_then(|r| {
                        r.versions
                            .iter()
                            .find(|v| v.id == ver)
                            .or_else(|| r.versions.first())
                            .map(|v| v.text.clone())
                    })
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        };
        if text.trim().is_empty() {
            let rec = record.clone();
            backend::ui(move || clear_applying(&rec));
            toast(crate::tr!("Cette version est vide"));
            return;
        }
        let result = backend::dictation::suggest_for_text(text).await;
        {
            let rec = record.clone();
            backend::ui(move || clear_applying(&rec));
        }
        match result {
            Ok(Some((candidate_id, label, transformation))) => {
                let stored = munrel_history::Suggestion {
                    candidate_id,
                    label: label.clone(),
                    transformation,
                    suggested_at: chrono::Utc::now().to_rfc3339(),
                };
                let rec = record.clone();
                let saved = tokio::task::spawn_blocking(move || {
                    history::open()
                        .ok_or_else(|| crate::tr!("Historique introuvable."))
                        .and_then(|db| db.set_suggestion(&rec, &stored).map_err(|e| e.to_string()))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
                match saved {
                    Ok(()) => {
                        suggestion_stored(&record);
                        toast(crate::tr!("Suggestion : « {} »", label));
                    }
                    Err(e) => toast(crate::tr!("Suggestion non enregistrée : {}", e)),
                }
            }
            Ok(None) => toast(crate::tr!(
                "Aucun preset pertinent suggéré pour cette dictée."
            )),
            Err(why) => toast(crate::tr!("Modèle de décision indisponible : {}", why)),
        }
    });
}

/// Opens the diagnostic log file with the system default handler.
fn open_log_file() {
    let path = backend::ai::log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !path.exists() {
        let _ = std::fs::write(&path, "");
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(&path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(&path)
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
}

/// Shows a persistent top notice for a preset failure with an « Ouvrir le journal » action.
fn show_preset_error(mode_name: &str, error: &str) {
    let message = crate::tr!("Échec de « {} » : {}", mode_name, error);
    backend::ui(move || {
        set_notice_with_action(&message, &crate::tr!("Ouvrir le journal"), open_log_file);
    });
}

fn apply_preset(
    record: String,
    version: String,
    explicit_source: Option<String>,
    preset: munrel_live::presets::Preset,
    choice: Option<String>,
    mode_id: String,
    mode_name: String,
) {
    if is_applying(&record) {
        return;
    }
    let cached = open_record().filter(|r| r.id == record);
    let source = explicit_source.or_else(|| {
        cached.as_ref().and_then(|rec| {
            rec.versions
                .iter()
                .find(|v| v.id == version)
                .or(rec.versions.first())
                .map(|v| v.text.clone())
        })
    });
    if let Some(ref text) = source
        && text.trim().is_empty()
    {
        return toast(crate::tr!("Cette version est vide"));
    }
    let versions: Vec<(String, String)> = cached
        .map(|rec| {
            rec.versions
                .into_iter()
                .map(|v| (v.label, v.text))
                .collect()
        })
        .unwrap_or_default();
    set_notice("");
    set_applying(&record, &mode_name);
    work(move || {
        apply_preset_worker(
            record, version, source, versions, preset, choice, mode_id, mode_name,
        )
    });
}

fn apply_preset_worker(
    record: String,
    version: String,
    resolved_source: Option<String>,
    resolved_versions: Vec<(String, String)>,
    preset: munrel_live::presets::Preset,
    choice: Option<String>,
    mode_id: String,
    mode_name: String,
) {
    let clear = |id: &str| {
        let id = id.to_owned();
        backend::ui(move || clear_applying(&id));
    };
    let db = match history::open() {
        Some(db) => db,
        None => {
            clear(&record);
            return show_preset_error(&mode_name, &crate::tr!("Historique introuvable."));
        }
    };
    let (source, versions) = match resolved_source {
        Some(text) if !resolved_versions.is_empty() => (text, resolved_versions),
        other => match db.record(&record) {
            Ok(Some(rec)) => {
                let text = other.unwrap_or_else(|| {
                    rec.versions
                        .iter()
                        .find(|v| v.id == version)
                        .or(rec.versions.first())
                        .map(|v| v.text.clone())
                        .unwrap_or_default()
                });
                let vers = rec
                    .versions
                    .into_iter()
                    .map(|v| (v.label, v.text))
                    .collect();
                (text, vers)
            }
            Ok(None) => {
                clear(&record);
                return show_preset_error(&mode_name, &crate::tr!("Cette dictée n’existe plus."));
            }
            Err(e) => {
                clear(&record);
                return show_preset_error(&mode_name, &crate::tr!("Lecture impossible : {}", e));
            }
        },
    };
    if source.trim().is_empty() {
        clear(&record);
        return toast(crate::tr!("Cette version est vide"));
    }
    let settings = crate::app::settings();
    let started = std::time::Instant::now();
    let outcome = backend::ai::run_preset_blocking(&settings, &preset, choice.as_deref(), &source);
    let took = started.elapsed().as_millis() as u64;
    clear(&record);
    let output = match outcome {
        Ok(text) => text,
        Err(error) => return show_preset_error(&mode_name, &error),
    };
    if let Some((label, _)) = versions.iter().find(|(_, t)| t.trim() == output.trim()) {
        return toast(crate::tr!(
            "Ce résultat existe déjà : version « {} »",
            label
        ));
    }
    match db.append_applied_timed(&record, &mode_id, &mode_name, &source, &output, Some(took)) {
        Ok(()) => {
            toast(crate::tr!("Nouvelle version ajoutée"));
            let applied_id = preset.id.clone();
            backend::ui(move || {
                let mut clear_sug = false;
                with_window(|w| {
                    let capture = w.global::<CaptureBackend>();
                    let sid = capture.get_suggestion_id().to_string();
                    let sid = sid
                        .strip_prefix(PRESET_PREFIX)
                        .or_else(|| sid.strip_prefix("snippet:"))
                        .unwrap_or(&sid);
                    clear_sug =
                        capture.get_suggestion_record().as_str() == record && sid == applied_id;
                });
                if clear_sug {
                    forget_suggestion(record.clone());
                }
                refresh_rail();
                with_window(|w| {
                    if w.get_doc().as_str() == record.as_str() {
                        load_record(record);
                    }
                });
            });
        }
        Err(error) => show_preset_error(&mode_name, &error.to_string()),
    }
}

/// « Nettoyer »: the Scribe clean-up on the version on screen, kept as a
/// new version of the dictation. Highlights/pulses the text while running,
/// then replaces the displayed version once ready.
fn clean(record: String, version: String) {
    if is_applying(&record) {
        return;
    }
    let cached = open_record().filter(|r| r.id == record);
    let source = cached.as_ref().and_then(|rec| {
        rec.versions
            .iter()
            .find(|v| v.id == version)
            .or(rec.versions.first())
            .map(|v| v.text.clone())
    });
    if let Some(ref text) = source
        && text.trim().is_empty()
    {
        return toast(crate::tr!("Cette version est vide"));
    }
    let versions: Vec<(String, String)> = cached
        .map(|rec| {
            rec.versions
                .into_iter()
                .map(|v| (v.label, v.text))
                .collect()
        })
        .unwrap_or_default();
    set_applying(&record, &crate::tr!("Nettoyer avec Scribe"));
    work(move || clean_worker(record, version, source, versions));
}

fn clean_source(record: String, source: String) {
    if is_applying(&record) {
        return;
    }
    if source.trim().is_empty() {
        return toast(crate::tr!("Cette version est vide"));
    }
    let versions: Vec<(String, String)> = open_record()
        .filter(|r| r.id == record)
        .map(|rec| {
            rec.versions
                .into_iter()
                .map(|v| (v.label, v.text))
                .collect()
        })
        .unwrap_or_default();
    set_applying(&record, &crate::tr!("Nettoyer avec Scribe"));
    work(move || clean_worker(record, String::new(), Some(source), versions));
}

fn clean_worker(
    record: String,
    version: String,
    resolved_source: Option<String>,
    resolved_versions: Vec<(String, String)>,
) {
    let clear = |id: &str| {
        let id = id.to_owned();
        backend::ui(move || clear_applying(&id));
    };
    let db = match history::open() {
        Some(db) => db,
        None => {
            clear(&record);
            return toast(crate::tr!("Historique introuvable."));
        }
    };
    let (source, versions) = match resolved_source {
        Some(source) if !resolved_versions.is_empty() => (source, resolved_versions),
        other => match db.record(&record) {
            Ok(Some(rec)) => {
                let text = other.unwrap_or_else(|| {
                    rec.versions
                        .iter()
                        .find(|v| v.id == version)
                        .or(rec.versions.first())
                        .map(|v| v.text.clone())
                        .unwrap_or_default()
                });
                let vers = rec
                    .versions
                    .into_iter()
                    .map(|v| (v.label, v.text))
                    .collect();
                (text, vers)
            }
            Ok(None) => {
                clear(&record);
                return toast(crate::tr!("Cette dictée n’existe plus."));
            }
            Err(e) => {
                clear(&record);
                return toast(crate::tr!("Lecture impossible : {}", e));
            }
        },
    };
    if source.trim().is_empty() {
        clear(&record);
        return toast(crate::tr!("Cette version est vide"));
    }
    let record_lang = db.raw_entry(&record).ok().flatten().and_then(|(entry, _)| {
        entry
            .get("language")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("auto"))
            .map(str::to_owned)
    });
    let language = record_lang
        .unwrap_or_else(|| crate::backend::scribe::fallback_language(&crate::app::settings()));
    let started = std::time::Instant::now();
    let cleaned = crate::backend::scribe::clean_text(&source, &language);
    let took = started.elapsed().as_millis() as u64;
    clear(&record);
    let text = match cleaned {
        Ok(text) => text,
        Err(error) => return toast(error),
    };
    if text.trim() == source.trim() {
        return toast(crate::tr!(
            "Scribe n’a pas pu nettoyer cette version sans risque : le texte reste tel quel"
        ));
    }
    if let Some((label, _)) = versions.iter().find(|(_, t)| t.trim() == text.trim()) {
        return toast(crate::tr!(
            "Ce nettoyage existe déjà : version « {} »",
            label
        ));
    }
    match db.append_applied_timed(
        &record,
        munrel_history::SCRIBE_STEP_ID,
        "Scribe",
        &source,
        &text,
        Some(took),
    ) {
        Ok(()) => {
            toast(crate::tr!("Nouvelle version ajoutée"));
            backend::ui(move || {
                refresh_rail();
                with_window(|w| {
                    if w.get_doc().as_str() == record.as_str() {
                        load_record(record);
                    }
                });
            });
        }
        Err(error) => toast(crate::tr!("Version non enregistrée : {}", error)),
    }
}

// ---------------------------------------------------------------- import

/// « Importer un fichier »: choose, then transcribe on a worker with the
/// progress on the page (« Annuler » raises the cancel flag).
pub fn import_file() {
    if IMPORT_CANCEL.lock().map(|c| c.is_some()).unwrap_or(true) {
        return toast(crate::tr!("Un import est déjà en cours."));
    }
    work(|| {
        let Some(paths) = pick_audio_files() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        *IMPORT_CANCEL.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&cancel));
        let name = paths
            .iter()
            .map(|p| imports::file_name(p))
            .collect::<Vec<_>>()
            .join(", ");
        let preparing = crate::tr!("Préparation de {}…", name);
        backend::ui(move || {
            with_window(|w| {
                let live = w.global::<LiveCapture>();
                live.set_import_status(preparing.into());
                live.set_import_percent(0.0);
            })
        });
        let result = run_import(&paths, cancel);
        *IMPORT_CANCEL.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let outcome = match result {
            Ok(record) => {
                let mut list = imports::load(&imports_path());
                imports::push(
                    &mut list,
                    Imported {
                        entry: record.id.clone(),
                        name: name.clone(),
                        duration_ms: record.duration_ms,
                        words: record.text.split_whitespace().count() as u64,
                    },
                );
                let _ = imports::save(&imports_path(), &list);
                dictation::spawn_suggestion_for_record(record.id.clone(), record.text.clone());
                Ok(record.id)
            }
            Err(message) => Err(message),
        };
        backend::ui(move || {
            with_window(|w| w.global::<LiveCapture>().set_import_status("".into()));
            match outcome {
                Ok(id) => {
                    refresh_rail();
                    with_window(|w| show_doc(w, &id));
                }
                Err(message) => toast(message),
            }
        });
    });
}

fn run_import(paths: &[PathBuf], cancel: Arc<AtomicBool>) -> Result<munrel_live::Record, String> {
    let spec = models::engine_spec()?;
    let settings = crate::app::settings();
    let scribe = settings.scribe_enabled && backend::get().is_some_and(|b| b.scribe_ready());
    let mut config = munrel_live::FileConfig::new(dictation::engine_slot(), Some(spec));
    config.language = settings.language.clone();
    config.cancel = Some(cancel);
    config.post = munrel_live::PostProcess {
        scribe_provider: scribe.then(|| {
            crate::backend::scribe::provider(crate::backend::scribe::fallback_language(&settings))
        }),
        history: history::target().map(|mut target| {
            target.mode = "Import".into();
            target.mode_name = "Import".into();
            target
        }),
        keep_every_take: true,
        text_filter: history::dictionary(),
        ..munrel_live::PostProcess::default()
    };
    munrel_live::transcribe_files(paths, config, |event| {
        if let Some(line) = backend::import_line(&event) {
            backend::ui(move || {
                with_window(|w| w.global::<LiveCapture>().set_import_status(line.into()))
            });
        }
    })
    .map_err(|e| match e {
        munrel_live::LiveError::Canceled => crate::tr!("Import annulé"),
        other => crate::tr!("Import impossible : {}", other),
    })
}

fn cancel_import() {
    if let Some(flag) = IMPORT_CANCEL.lock().ok().and_then(|c| c.clone()) {
        flag.store(true, Ordering::Relaxed);
    }
}

/// The system's file chooser (audio and video files, several allowed).
fn pick_audio_files() -> Option<Vec<PathBuf>> {
    let prompt = crate::tr!("Importer des fichiers audio ou vidéo");
    #[cfg(target_os = "macos")]
    let output = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            &format!(
                "set picked to choose file with prompt \"{}\" with multiple selections allowed",
                prompt.replace('"', "'")
            ),
        ])
        .args(["-e", "set out to \"\""])
        .args(["-e", "repeat with f in picked"])
        .args(["-e", "set out to out & POSIX path of f & linefeed"])
        .args(["-e", "end repeat"])
        .args(["-e", "return out"])
        .output()
        .ok()?;
    #[cfg(target_os = "windows")]
    use munrel_paths::process::NoConsole;
    #[cfg(target_os = "windows")]
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command"])
        .arg(format!(
            "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; \
             $d.Title = '{}'; $d.Multiselect = $true; \
             $d.Filter = 'Audio, video|*.mp3;*.m4a;*.wav;*.flac;*.ogg;*.mp4;*.mov'; \
             if ($d.ShowDialog() -eq 'OK') {{ $d.FileNames -join \"`n\" }}",
            prompt.replace('\'', "''")
        ))
        .no_console()
        .output()
        .ok()?;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return {
        let _ = prompt;
        None
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        if !output.status.success() {
            return None;
        }
        let paths = picked_paths(&String::from_utf8_lossy(&output.stdout));
        (!paths.is_empty()).then_some(paths)
    }
}

/// One path per line (pure).
pub fn picked_paths(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picked_paths_one_per_line() {
        assert_eq!(
            picked_paths("/a.m4a\n\n/b c.mov\r\n"),
            vec![PathBuf::from("/a.m4a"), PathBuf::from("/b c.mov")]
        );
        assert!(picked_paths("").is_empty());
    }

    #[test]
    fn status_menu_height_is_munrels() {
        let row = menu_action("a", "A", false, "");
        let captioned = menu_action("b", "B", false, "Gestion");
        assert_eq!(menu_height(&[]), 0.0);
        assert_eq!(menu_height(&[row, captioned]), 8.0 + 64.0 + 28.0);
    }

    #[test]
    fn rail_time_is_local_hours() {
        assert_eq!(local_time("not a date"), "");
        assert_eq!(local_time("2026-12-03T14:30:00Z").len(), 5);
    }

    fn custom_entry(
        id: &str,
        name: &str,
        description: &str,
        prompt: &str,
        variables: Vec<munrel_presets::list::PresetVariable>,
    ) -> munrel_first_run::presets::PresetEntry {
        munrel_first_run::presets::PresetEntry {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            prompt: prompt.into(),
            variables,
            ..Default::default()
        }
    }

    #[test]
    fn apply_options_lists_scribe_builtins_custom_and_choices() {
        let settings = crate::core::settings::Settings::default();
        let store = vec![
            custom_entry(
                "plain_1",
                "Notes",
                "Structure les notes",
                "Fais des points.",
                vec![],
            ),
            custom_entry(
                "tone_1",
                "Reformuler",
                "Change le ton",
                "Reformule en {{ton}}.",
                vec![munrel_presets::list::PresetVariable {
                    name: "ton".into(),
                    label: "Ton".into(),
                    options: vec!["Formel".into(), "Amical".into()],
                    default: "Formel".into(),
                }],
            ),
        ];

        let opts = build_apply_options(&settings, &store);
        assert_eq!(opts[0].id, SCRIBE_CANDIDATE);
        let ids: Vec<&str> = opts.iter().map(|o| o.id.as_str()).collect();
        assert!(ids.contains(&"preset:plain_1"));
        assert!(ids.contains(&"preset:tone_1"));
        assert!(!ids.contains(&"preset:local_clean"));
        assert!(!ids.contains(&"preset:email"));
        assert!(!ids.iter().any(|id| id.contains('\x1f')));
        assert_eq!(ids.iter().filter(|id| **id == "preset:tone_1").count(), 1);
    }

    #[test]
    fn retranscribe_presets_start_with_none_and_exclude_local_clean() {
        let settings = crate::core::settings::Settings::default();
        let store = vec![custom_entry("plain_1", "Notes", "", "Prompt", vec![])];
        let (ids, names) = build_retranscribe_presets(&settings, &store);
        assert_eq!(ids[0], "");
        assert_eq!(names[0], crate::tr!("Aucun"));
        assert_eq!(ids.len(), names.len());
        assert!(ids.contains(&"plain_1".to_owned()));
        assert!(!ids.contains(&"local_clean".to_owned()));
        assert!(!ids.contains(&"email".to_owned()));
        assert!(!ids.iter().any(|id| id.contains('\x1f')));
    }

    #[test]
    fn retranscribe_payload_handles_four_and_five_fields() {
        assert_eq!(
            parse_retranscribe_payload("fr|0|1|cohere|summary"),
            (
                "fr".into(),
                false,
                true,
                Some("cohere".into()),
                Some("summary".into())
            )
        );
        assert_eq!(
            parse_retranscribe_payload("fr|1|0|cohere|"),
            ("fr".into(), true, false, Some("cohere".into()), None)
        );
        assert_eq!(
            parse_retranscribe_payload("auto|0|1|cohere"),
            ("auto".into(), false, true, Some("cohere".into()), None)
        );
    }
}

// ---------------------------------------------------------------- proactive model updates

static UPDATE_PROMPTED: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);
static UPDATE_PENDING: std::sync::Mutex<Vec<munrel_model_install::peer::PendingUpdate>> =
    std::sync::Mutex::new(Vec::new());
static UPDATE_DEBOUNCE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn lock_updates<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn was_update_prompted(id: &str) -> bool {
    lock_updates(&UPDATE_PROMPTED)
        .as_ref()
        .is_some_and(|set| set.contains(id))
}

fn mark_updates_prompted(items: &[munrel_model_install::peer::PendingUpdate]) {
    let mut guard = lock_updates(&UPDATE_PROMPTED);
    let set = guard.get_or_insert_with(std::collections::HashSet::new);
    for item in items {
        set.insert(item.id.clone());
    }
}

fn wire_model_updates(window: &MainWindow) {
    let g = window.global::<crate::ModelUpdates>();
    g.on_dismiss(|| {
        let items = std::mem::take(&mut *lock_updates(&UPDATE_PENDING));
        mark_updates_prompted(&items);
        with_window(|w| w.global::<crate::ModelUpdates>().set_open(false));
    });
    g.on_update_all(|| {
        let items = std::mem::take(&mut *lock_updates(&UPDATE_PENDING));
        mark_updates_prompted(&items);
        with_window(|w| w.global::<crate::ModelUpdates>().set_open(false));
        if items.is_empty() {
            return;
        }
        let Some(backend) = crate::backend::get() else {
            return;
        };
        toast(if items.len() > 1 {
            crate::tr!("Mise à jour de {} modèles lancée", items.len())
        } else {
            crate::tr!("Mise à jour du modèle lancée")
        });
        backend.spawn(async move {
            for item in &items {
                if item.kind == "scribe" {
                    let _ = crate::backend::scribe::update_language(&item.id).await;
                } else {
                    let _ = crate::backend::models::update(&item.id).await;
                }
            }
            crate::backend::ui(|| {
                crate::settings_panels::refresh_scribe();
                crate::settings_panels::refresh_models();
            });
        });
    });
}

fn dictate_size_label(bytes: u64) -> String {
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

/// Called after either the Scribe or STT catalog finishes refreshing.
/// Debounces so startup fetches coalesce into a single modal.
pub fn notify_model_catalog_refreshed() {
    let Some(backend) = crate::backend::get() else {
        return;
    };
    let generation = UPDATE_DEBOUNCE_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    backend.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        if UPDATE_DEBOUNCE_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
            return;
        }
        let scribe_rows = crate::backend::scribe::rows();
        let mut items = munrel_model_install::peer::pending_updates(&scribe_rows, &[]);
        let mut seen: std::collections::HashSet<String> =
            items.iter().map(|i| i.id.clone()).collect();
        for row in crate::backend::models::rows() {
            if row.kind == "stt"
                && row.installed
                && row.update_available
                && seen.insert(row.id.clone())
            {
                items.push(munrel_model_install::peer::PendingUpdate {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    kind: "stt",
                    size_bytes: row.size_bytes,
                    size_label: dictate_size_label(row.size_bytes),
                });
            }
        }
        items.retain(|i| !was_update_prompted(&i.id));
        if items.is_empty() {
            return;
        }
        let total = munrel_model_install::peer::format_total_size(&items);
        let ui_items: Vec<crate::ModelUpdateItem> = items
            .iter()
            .map(|i| crate::ModelUpdateItem {
                id: i.id.as_str().into(),
                name: i.name.as_str().into(),
                kind: i.kind.into(),
                size: i.size_label.as_str().into(),
            })
            .collect();
        let items_for_pending = items.clone();
        crate::backend::ui(move || {
            let shown = WINDOW.with(|slot| {
                let borrow = slot.borrow();
                let Some(w) = borrow.as_ref() else {
                    return false;
                };
                let g = w.global::<crate::ModelUpdates>();
                if g.get_open() {
                    return false;
                }
                g.set_items(slint::ModelRc::new(slint::VecModel::from(ui_items)));
                g.set_total_size(total.as_str().into());
                g.set_open(true);
                true
            });
            if shown {
                mark_updates_prompted(&items_for_pending);
                *lock_updates(&UPDATE_PENDING) = items_for_pending;
            }
        });
    });
}
