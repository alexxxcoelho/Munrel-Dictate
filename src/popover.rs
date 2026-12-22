// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The menu bar popover (the shared `PopoverWindow` of munrel-first-run):
//! opened by a click on the status item, left or right
//! (`munrel_tray::Tray::install_popover`), under the icon.
//!
//! What it shows comes from the app's state: the take phase, « Dicter », the
//! last dictation (its time), and the list of rows built by the pure [`rows`]
//! — Micro, Modèle, Langue (sub-lists), Nettoyage Scribe (a switch), then
//! Historique, Importer, Réglages, Quitter. Every action but the sub-lists
//! and the switch hides it; so do Escape and, on macOS, losing the focus.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use munrel_live::devices::{self, DeviceLabel};
use munrel_tray::Anchor;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::backend::{self, dictation};
use crate::{PopoverRow, PopoverWindow, tr};

// ---------------------------------------------------------------- the model (pure)

/// One option of a sub-list: the stored value and what to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub label: String,
}

/// Which sub-list is open in place of the main rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    Microphone,
    Model,
    Language,
    Preset,
}

/// What the row list is built from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PopoverState {
    /// A take is running.
    pub busy: bool,
    pub mics: Vec<Choice>,
    pub mic_current: usize,
    pub languages: Vec<Choice>,
    pub language_current: usize,
    /// The speech models ready to use (id "bundled" = the one in the app).
    pub models: Vec<Choice>,
    pub model_current: usize,
    /// The AI presets (local cleanup first, then built-ins and installed presets).
    pub presets: Vec<Choice>,
    pub preset_current: usize,
    /// « Nettoyage Scribe »: on, and whether Scribe can run at all.
    pub scribe_on: bool,
    pub scribe_ready: bool,
    /// An update is downloaded: a restart applies it.
    pub update_ready: bool,
    pub open: Option<Sub>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A plain action.
    Entry,
    /// Opens a sub-list; shows the current value.
    Submenu,
    /// Back from a sub-list.
    Back,
    /// An option of the open sub-list.
    Choice,
    /// A switch (`checked` = on).
    Toggle,
    Separator,
}

impl RowKind {
    fn as_str(self) -> &'static str {
        match self {
            RowKind::Entry => "entry",
            RowKind::Submenu => "submenu",
            RowKind::Back => "back",
            RowKind::Choice => "choice",
            RowKind::Toggle => "toggle",
            RowKind::Separator => "separator",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// What a click on it means (see [`Pick::parse`]).
    pub id: String,
    pub kind: RowKind,
    pub label: String,
    pub value: String,
    pub checked: bool,
    pub enabled: bool,
}

impl Row {
    fn new(id: &str, kind: RowKind, label: String) -> Row {
        Row {
            id: id.to_owned(),
            kind,
            label,
            value: String::new(),
            checked: false,
            enabled: true,
        }
    }

    fn separator(id: &str) -> Row {
        Row::new(id, RowKind::Separator, String::new())
    }
}

fn current_label(choices: &[Choice], current: usize) -> String {
    choices
        .get(current)
        .map(|c| c.label.clone())
        .unwrap_or_default()
}

/// The popover's list for `state` (pure).
pub fn rows(state: &PopoverState) -> Vec<Row> {
    let sub = |back: String, choices: &[Choice], current: usize, prefix: &str| {
        let mut out = vec![
            Row::new("back", RowKind::Back, back),
            Row::separator("sep-back"),
        ];
        out.extend(choices.iter().enumerate().map(|(i, c)| Row {
            checked: i == current,
            ..Row::new(&format!("{prefix}:{i}"), RowKind::Choice, c.label.clone())
        }));
        out
    };
    let sub_preset = |back: String, choices: &[Choice], current: usize| {
        let mut out = vec![
            Row::new("back", RowKind::Back, back),
            Row::separator("sep-back"),
            Row::new("preset-quick", RowKind::Entry, tr!("Saisie rapide…")),
            Row::separator("sep-preset-quick"),
        ];
        out.extend(choices.iter().enumerate().map(|(i, c)| Row {
            checked: i == current,
            ..Row::new(&format!("preset:{i}"), RowKind::Choice, c.label.clone())
        }));
        out
    };
    let mut out = match state.open {
        Some(Sub::Microphone) => sub(tr!("Micro"), &state.mics, state.mic_current, "mic"),
        Some(Sub::Model) => sub(tr!("Modèle"), &state.models, state.model_current, "model"),
        Some(Sub::Language) => sub(
            tr!("Langue"),
            &state.languages,
            state.language_current,
            "language",
        ),
        Some(Sub::Preset) => sub_preset(tr!("Preset"), &state.presets, state.preset_current),
        // The dictation's settings together, then the app's actions.
        None => vec![
            Row {
                value: current_label(&state.mics, state.mic_current),
                ..Row::new("micro", RowKind::Submenu, tr!("Micro"))
            },
            Row {
                value: current_label(&state.models, state.model_current),
                enabled: !state.busy,
                ..Row::new("models", RowKind::Submenu, tr!("Modèle"))
            },
            Row {
                value: current_label(&state.languages, state.language_current),
                ..Row::new("language", RowKind::Submenu, tr!("Langue"))
            },
            Row {
                checked: state.scribe_on,
                enabled: state.scribe_ready,
                ..Row::new("scribe", RowKind::Toggle, tr!("Nettoyage Scribe"))
            },
            Row {
                value: current_label(&state.presets, state.preset_current),
                ..Row::new("preset", RowKind::Submenu, tr!("Preset"))
            },
            Row::new(
                "preset-quick",
                RowKind::Entry,
                tr!("Saisie rapide (Preset)…"),
            ),
            Row::separator("sep-1"),
            Row::new("history", RowKind::Entry, tr!("Historique")),
            // A file import needs the engine a take holds.
            Row {
                enabled: !state.busy,
                ..Row::new("import", RowKind::Entry, tr!("Importer un fichier…"))
            },
            Row::new("settings", RowKind::Entry, tr!("Réglages…")),
            Row::separator("sep-2"),
            Row::new("quit", RowKind::Entry, tr!("Quitter")),
        ],
    };
    if state.open.is_none() && state.update_ready {
        let update = Row {
            enabled: !state.busy,
            ..Row::new(
                "update",
                RowKind::Entry,
                tr!("Redémarrer pour mettre à jour"),
            )
        };
        out.splice(0..0, [update, Row::separator("sep-update")]);
    }
    out
}

/// What a click on a row id means (pure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    OpenSub(Sub),
    Back,
    Mic(usize),
    Model(usize),
    Language(usize),
    Preset(usize),
    PresetQuick,
    Scribe,
    History,
    Import,
    Settings,
    Update,
    Quit,
}

impl Pick {
    pub fn parse(id: &str) -> Option<Pick> {
        if let Some(i) = id.strip_prefix("mic:") {
            return i.parse().ok().map(Pick::Mic);
        }
        if let Some(i) = id.strip_prefix("language:") {
            return i.parse().ok().map(Pick::Language);
        }
        if let Some(i) = id.strip_prefix("model:") {
            return i.parse().ok().map(Pick::Model);
        }
        if let Some(i) = id.strip_prefix("preset:") {
            return i.parse().ok().map(Pick::Preset);
        }
        Some(match id {
            "micro" => Pick::OpenSub(Sub::Microphone),
            "language" => Pick::OpenSub(Sub::Language),
            "models" => Pick::OpenSub(Sub::Model),
            "preset" => Pick::OpenSub(Sub::Preset),
            "preset-quick" => Pick::PresetQuick,
            "scribe" => Pick::Scribe,
            "back" => Pick::Back,
            "history" => Pick::History,
            "import" => Pick::Import,
            "settings" => Pick::Settings,
            "update" => Pick::Update,
            "quit" => Pick::Quit,
            _ => return None,
        })
    }
}

/// The microphones a dictation can record from: the system default and the
/// named devices (no computer-audio sources), with the stored one current.
pub fn mic_choices(rows: Vec<devices::DeviceRow>, stored: Option<&str>) -> (Vec<Choice>, usize) {
    let choices: Vec<Choice> = rows
        .into_iter()
        .filter_map(|row| {
            // The shared label (« Par défaut du système »…); no computer-audio source.
            let label = match row.label {
                DeviceLabel::ComputerAudio
                | DeviceLabel::MicPlusComputerAudio
                | DeviceLabel::NamedPlusComputerAudio(_) => {
                    return None;
                }
                ref label => munrel_first_run::host::device_label_text(label),
            };
            Some(Choice { id: row.id, label })
        })
        .collect();
    let stored = stored.map(devices::clean_stored).unwrap_or_default();
    let current = choices.iter().position(|c| c.id == stored).unwrap_or(0);
    (choices, current)
}

/// « Détection auto » then the model's languages, with `stored` current.
pub fn language_choices(codes: &[String], stored: &str) -> (Vec<Choice>, usize) {
    let mut choices = vec![Choice {
        id: "auto".to_owned(),
        label: tr!("Détection auto"),
    }];
    for code in codes {
        let code = code.trim().to_ascii_lowercase();
        if code.is_empty() || code == "auto" || choices.iter().any(|c| c.id == code) {
            continue;
        }
        choices.push(Choice {
            label: code.to_uppercase(),
            id: code,
        });
    }
    let stored = stored.trim().to_ascii_lowercase();
    let current = choices.iter().position(|c| c.id == stored).unwrap_or(0);
    (choices, current)
}

/// « 14:30 »: the local time of a dictation made at `created_at` (RFC 3339).
pub fn last_meta(created_at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// The speech models a dictation can use: the one in the app, then every
/// installed one, with the active one current.
pub fn model_choices(rows: &[crate::backend::models::ModelRow]) -> (Vec<Choice>, usize) {
    let usable: Vec<&crate::backend::models::ModelRow> = rows
        .iter()
        .filter(|r| r.kind != "scribe" && r.installed)
        .collect();
    let choices: Vec<Choice> = usable
        .iter()
        .map(|r| Choice {
            id: if r.kind == "bundled" {
                "bundled".to_owned()
            } else {
                r.id.clone()
            },
            label: r.name.clone(),
        })
        .collect();
    let current = usable.iter().position(|r| r.active).unwrap_or(0);
    (choices, current)
}

/// The AI presets available for dictation, with `active_id` current.
pub fn preset_choices(
    presets: &[munrel_live::presets::Preset],
    active_id: &str,
) -> (Vec<Choice>, usize) {
    let choices: Vec<Choice> = presets
        .iter()
        .map(|p| Choice {
            id: p.id.clone(),
            label: p.title.clone(),
        })
        .collect();
    let current = choices.iter().position(|c| c.id == active_id).unwrap_or(0);
    (choices, current)
}

/// The start of a dictation, on at most `max` characters.
pub fn excerpt(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let cut: String = text.chars().take(max).collect();
    let cut = cut
        .rsplit_once(' ')
        .map_or(cut.as_str(), |(head, _)| head)
        .trim_end();
    format!("{cut}…")
}

// ---------------------------------------------------------------- the window

thread_local! {
    static WINDOW: RefCell<Option<PopoverWindow>> = const { RefCell::new(None) };
    static STATE: RefCell<PopoverState> = RefCell::new(PopoverState::default());
    static ANCHOR: Cell<Option<Anchor>> = const { Cell::new(None) };
    /// When focus loss hid it: the click on the icon that caused it must not
    /// open it again.
    static HIDDEN_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The last history entry shown (id, text): for « Copier ».
    static LAST_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
}

fn with_window<T>(work: impl FnOnce(&PopoverWindow) -> T) -> Option<T> {
    WINDOW.with(|w| w.borrow().as_ref().map(work))
}

fn visible() -> bool {
    with_window(|w| w.window().is_visible()).unwrap_or(false)
}

/// Opens the popover under the icon at `anchor`, or closes it when open.
pub fn toggle(anchor: Option<Anchor>) {
    if anchor.is_some() {
        ANCHOR.with(|a| a.set(anchor));
    }
    if visible() {
        hide();
        return;
    }
    let just_hidden = HIDDEN_AT
        .with(|h| h.get())
        .is_some_and(|at| at.elapsed() < Duration::from_millis(400));
    if just_hidden {
        return;
    }
    if let Err(error) = ensure_window() {
        tracing::warn!(%error, "popover not created");
        return;
    }
    STATE.with(|s| s.borrow_mut().open = None);
    refresh();
    munrel_tray::activate_app();
    with_window(|w| {
        place(w);
        if let Err(error) = w.show() {
            tracing::warn!(%error, "popover not shown");
        }
        // The size is final once shown.
        place(w);
    });
}

pub fn hide() {
    with_window(|w| {
        let _ = w.hide();
    });
}

#[cfg(target_os = "macos")]
thread_local! {
    static OUTSIDE: std::cell::RefCell<Option<munrel_tray::OutsideClicks>> = const { std::cell::RefCell::new(None) };
}

/// Closed from outside (focus lost, click elsewhere).
#[cfg(target_os = "macos")]
fn hide_after_focus_loss() {
    if visible() {
        HIDDEN_AT.with(|h| h.set(Some(Instant::now())));
        hide();
    }
}

/// Puts the window under (or above) the icon.
fn place(window: &PopoverWindow) {
    let Some(anchor) = ANCHOR.with(|a| a.get()) else {
        return;
    };
    let size = window.window().size();
    let scale = f64::from(window.window().scale_factor());
    // Before the first show the size may still be unknown: the declared width.
    let width = if size.width > 0 {
        f64::from(size.width)
    } else {
        320.0 * scale
    };
    let height = if size.height > 0 {
        f64::from(size.height)
    } else {
        600.0 * scale
    };
    let (x, y) = munrel_tray::popover_origin(anchor, (width, height), screen_of(window, anchor));
    window
        .window()
        .set_position(slint::PhysicalPosition::new(x as i32, y as i32));
}

/// The screen holding the icon (macOS: from winit; elsewhere unknown).
#[cfg(target_os = "macos")]
fn screen_of(window: &PopoverWindow, anchor: Anchor) -> Option<munrel_tray::Screen> {
    use slint::winit_030::WinitWindowAccessor;
    window
        .window()
        .with_winit_window(|w| {
            w.available_monitors().find_map(|m| {
                let p = m.position();
                let s = m.size();
                let screen = munrel_tray::Screen {
                    x: f64::from(p.x),
                    y: f64::from(p.y),
                    width: f64::from(s.width),
                    height: f64::from(s.height),
                };
                let (cx, cy) = (
                    anchor.x + anchor.width / 2.0,
                    anchor.y + anchor.height / 2.0,
                );
                (cx >= screen.x
                    && cx < screen.x + screen.width
                    && cy >= screen.y
                    && cy < screen.y + screen.height)
                    .then_some(screen)
            })
        })
        .flatten()
}

#[cfg(not(target_os = "macos"))]
fn screen_of(_window: &PopoverWindow, _anchor: Anchor) -> Option<munrel_tray::Screen> {
    None
}

fn ensure_window() -> Result<(), slint::PlatformError> {
    if WINDOW.with(|w| w.borrow().is_some()) {
        return Ok(());
    }
    let window = crate::as_tool(PopoverWindow::new)?;
    window.on_dismiss(hide);
    window.on_dictate(|| {
        hide();
        if dictation::busy() {
            dictation::stop();
        } else {
            crate::app::start_take();
        }
    });
    window.on_copy_last(|| {
        let text = LAST_TEXT.with(|t| t.borrow().clone());
        if !text.is_empty() {
            crate::app::copy_to_clipboard(text);
        }
        hide();
    });
    window.on_upgrade(|| {
        hide();
        crate::app::open_url(&crate::app::upgrade_url());
    });
    window.on_picked(|id| picked(&id));
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        let outside = munrel_tray::watch_outside_clicks(|| {
            slint::Timer::single_shot(Duration::ZERO, hide_after_focus_loss);
        });
        OUTSIDE.with(|o| *o.borrow_mut() = outside);
        window.window().on_winit_window_event(|_, event| {
            if let WindowEvent::Focused(false) = event {
                slint::Timer::single_shot(Duration::ZERO, hide_after_focus_loss);
            }
            EventResult::Propagate
        });
    }
    WINDOW.with(|w| *w.borrow_mut() = Some(window));
    Ok(())
}

fn picked(id: &str) {
    let Some(pick) = Pick::parse(id) else { return };
    match pick {
        Pick::OpenSub(sub) => set_open(Some(sub)),
        Pick::Back => set_open(None),
        Pick::Mic(i) => {
            let id = STATE.with(|s| s.borrow().mics.get(i).map(|c| c.id.clone()));
            if let Some(id) = id {
                crate::app::save(move |s| s.input_device = Some(id).filter(|id| !id.is_empty()));
            }
            set_open(None);
            refresh();
        }
        Pick::Model(i) => {
            let id = STATE.with(|s| s.borrow().models.get(i).map(|c| c.id.clone()));
            if let Some(id) = id {
                crate::app::save(move |s| {
                    s.model_id = (id != "bundled").then_some(id);
                    s.imported_model = None;
                });
                dictation::warm_engine();
            }
            set_open(None);
            refresh();
        }
        Pick::Scribe => {
            let on = !STATE.with(|s| s.borrow().scribe_on);
            crate::app::save(move |s| s.scribe_enabled = on);
            refresh();
        }
        Pick::Language(i) => {
            let code = STATE.with(|s| s.borrow().languages.get(i).map(|c| c.id.clone()));
            if let Some(code) = code {
                crate::app::save(move |s| s.language = code);
            }
            set_open(None);
            refresh();
        }
        Pick::Preset(i) => {
            let id = STATE.with(|s| s.borrow().presets.get(i).map(|c| c.id.clone()));
            if let Some(chosen) = id {
                let settings = crate::app::settings();
                let preset = backend::ai::preset_by_id(&settings, &chosen);
                let preset_id = preset.id.clone();
                let preset_kind = preset.kind.as_str().to_owned();
                let source = backend::ai::active_source().as_str().to_owned();
                crate::app::save(move |s| s.ai_transform = preset_id);
                backend::telemetry::ai_preset_selected(preset_kind, source);
                crate::notch::refresh_preset();
                crate::settings_window::refresh_ai_settings();
                crate::main_window::refresh_all();
                crate::app::offer_ai();
            }
            set_open(None);
            refresh();
        }
        Pick::PresetQuick => {
            hide();
            crate::preset_quick_ask::open(None);
        }
        Pick::History => {
            hide();
            crate::app::open_history();
        }
        Pick::Import => {
            hide();
            crate::app::open_import();
        }
        Pick::Settings => {
            hide();
            crate::app::open_settings("general");
        }
        Pick::Update => {
            hide();
            crate::app::install_update();
        }
        Pick::Quit => {
            hide();
            crate::app::quit();
        }
    }
}

fn set_open(open: Option<Sub>) {
    STATE.with(|s| s.borrow_mut().open = open);
    push_rows();
    // The height changed: keep it on its anchor once the layout settled.
    slint::Timer::single_shot(Duration::ZERO, || {
        with_window(place);
    });
}

fn push_rows() {
    let rows: Vec<PopoverRow> = STATE
        .with(|s| rows(&s.borrow()))
        .into_iter()
        .map(|r| PopoverRow {
            id: r.id.into(),
            kind: r.kind.as_str().into(),
            label: r.label.into(),
            value: r.value.into(),
            checked: r.checked,
            enabled: r.enabled,
        })
        .collect();
    with_window(|w| w.set_rows(ModelRc::new(VecModel::from(rows))));
}

/// The phase line of the header and its dot.
fn phase_line(phase: &dictation::Phase) -> (String, &'static str) {
    match phase {
        dictation::Phase::Idle => (tr!("Prêt"), "ready"),
        dictation::Phase::Starting => (tr!("Ouverture du micro…"), "working"),
        dictation::Phase::Listening => (tr!("J’écoute…"), "recording"),
        dictation::Phase::Paused => (tr!("En pause"), "working"),
        dictation::Phase::Transcribing => (tr!("Transcription…"), "working"),
        dictation::Phase::Error(message) => (message.clone(), "error"),
    }
}

/// Follows the take: phase line and the big button.
pub fn on_event(event: &dictation::Ui) {
    if !WINDOW.with(|w| w.borrow().is_some()) {
        return;
    }
    match event {
        dictation::Ui::Phase(phase) => {
            let (text, tone) = phase_line(phase);
            let busy = dictation::busy();
            let processing = dictation::processing_step().is_some();
            STATE.with(|s| s.borrow_mut().busy = busy);
            with_window(|w| {
                w.set_processing(processing);
                w.set_state_text(text.into());
                w.set_state_tone(tone.into());
                w.set_busy(busy);
            });
            push_rows();
        }
        dictation::Ui::Transcribed | dictation::Ui::Cleaning | dictation::Ui::Applying => {
            if let Some(step) = dictation::processing_step() {
                with_window(|w| w.set_state_text(step.into()));
            }
        }
        dictation::Ui::Finished(_) => refresh(),
        _ => {}
    }
}

/// Pushes everything the popover shows (settings now; devices and the last
/// dictation off the UI thread).
pub fn refresh() {
    if !WINDOW.with(|w| w.borrow().is_some()) {
        return;
    }
    let settings = crate::app::settings();
    let busy = dictation::busy();
    let scribe_ready = backend::get().is_some_and(|b| b.scribe_ready());
    let codes = crate::core::default_model::spec()
        .map(|s| s.languages)
        .unwrap_or_default();
    let (languages, language_current) = language_choices(&codes, &settings.language);
    let (models, model_current) = model_choices(&crate::backend::models::rows());
    let (presets, preset_current) = preset_choices(
        &backend::ai::all_presets(&settings),
        &backend::ai::active_preset(&settings).id,
    );
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.busy = busy;
        s.languages = languages;
        s.language_current = language_current;
        s.models = models;
        s.model_current = model_current;
        s.presets = presets;
        s.preset_current = preset_current;
        s.scribe_on = settings.scribe_enabled && scribe_ready;
        s.scribe_ready = scribe_ready;
        s.update_ready = matches!(
            backend::updates::state(),
            crate::core::updates::UpdateState::Ready { .. }
        );
    });
    let step = dictation::processing_step();
    with_window(|w| {
        w.set_processing(step.is_some());
        if let Some(step) = step {
            w.set_state_text(step.into());
            w.set_state_tone("working".into());
        }
        if !busy {
            let (text, tone) = phase_line(&dictation::Phase::Idle);
            w.set_state_text(text.into());
            w.set_state_tone(tone.into());
        }
        w.set_busy(busy);
        w.set_app_name("Munrel Dictate".into());
        let copy = crate::core::upsell::COPY;
        w.set_upsell_features(crate::i18n::text(copy.popover_features, &[]).into());
        w.set_upsell_link(crate::i18n::text(copy.popover_link, &[]).into());
    });
    push_rows();

    let stored = settings.input_device.clone();
    std::thread::spawn(move || {
        let inputs = munrel_live::list_input_devices().unwrap_or_else(|e| {
            tracing::warn!(%e, "popover: microphones");
            Vec::new()
        });
        let (mics, mic_current) = mic_choices(
            devices::input_rows(inputs, stored.as_deref()),
            stored.as_deref(),
        );
        let last = last_dictation();
        backend::ui(move || {
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.mics = mics;
                s.mic_current = mic_current;
            });
            push_rows();
            let (meta, text) = match last {
                Some((meta, text)) => (meta, text),
                None => (String::new(), String::new()),
            };
            LAST_TEXT.with(|t| *t.borrow_mut() = text.clone());
            with_window(|w| {
                w.set_has_last(!text.is_empty());
                w.set_last_meta(meta.into());
                w.set_last_text(excerpt(&text, 140).into());
            });
        });
    });
}

/// The newest dictation of the history: (« 14:30 », its text).
fn last_dictation() -> Option<(String, String)> {
    let row = crate::backend::history::list("").into_iter().next()?;
    Some((last_meta(&row.created_at), row.text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(id: &str, label: &str) -> Choice {
        Choice {
            id: id.into(),
            label: label.into(),
        }
    }

    fn state() -> PopoverState {
        PopoverState {
            busy: false,
            mics: vec![
                choice("", "Par défaut du système"),
                choice("MacBook Pro", "MacBook Pro"),
            ],
            mic_current: 1,
            languages: vec![choice("auto", "Détection auto"), choice("fr", "FR")],
            language_current: 0,
            models: vec![
                choice("bundled", "Parakeet"),
                choice("cohere", "Cohere Transcribe"),
            ],
            model_current: 1,
            presets: vec![choice("local", "Local"), choice("summarize", "Summarize")],
            preset_current: 1,
            scribe_on: true,
            scribe_ready: true,
            update_ready: false,
            open: None,
        }
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn the_main_list_keeps_its_order_without_shortcuts() {
        let rows = rows(&state());
        assert_eq!(
            ids(&rows),
            [
                "micro",
                "models",
                "language",
                "scribe",
                "preset",
                "preset-quick",
                "sep-1",
                "history",
                "import",
                "settings",
                "sep-2",
                "quit"
            ]
        );
        assert_eq!(rows[0].kind, RowKind::Submenu);
        assert_eq!(rows[0].value, "MacBook Pro");
        assert_eq!(rows[1].value, "Cohere Transcribe");
        assert_eq!(rows[2].value, "Détection auto");
        assert_eq!(rows[3].kind, RowKind::Toggle);
        assert!(rows[3].checked);
        assert_eq!(rows[4].kind, RowKind::Submenu);
        assert_eq!(rows[4].value, "Summarize");
        assert!(rows.iter().all(|r| r.enabled));
        // No row carries a key: labels only.
        assert!(rows.iter().all(|r| !r.label.contains('⌘')));
    }

    #[test]
    fn an_update_that_is_ready_comes_first() {
        let ready = PopoverState {
            update_ready: true,
            ..state()
        };
        let list = rows(&ready);
        assert_eq!(ids(&list)[..3], ["update", "sep-update", "micro"]);
        assert!(list[0].enabled);
        assert_eq!(Pick::parse("update"), Some(Pick::Update));
        // Not in a sub-list, and not under a running take.
        assert_eq!(
            rows(&PopoverState {
                open: Some(Sub::Language),
                ..ready.clone()
            })[0]
                .id,
            "back"
        );
        assert!(
            !rows(&PopoverState {
                busy: true,
                ..ready
            })[0]
                .enabled
        );
    }

    #[test]
    fn a_running_take_disables_the_import() {
        let rows = rows(&PopoverState {
            busy: true,
            ..state()
        });
        let import = rows.iter().find(|r| r.id == "import").unwrap();
        assert!(!import.enabled);
        // The model cannot change under a running take either.
        assert!(!rows.iter().find(|r| r.id == "models").unwrap().enabled);
    }

    #[test]
    fn a_sub_list_replaces_the_rows_and_checks_the_current_option() {
        let rows = rows(&PopoverState {
            open: Some(Sub::Microphone),
            ..state()
        });
        assert_eq!(ids(&rows), ["back", "sep-back", "mic:0", "mic:1"]);
        assert_eq!(rows[0].kind, RowKind::Back);
        assert!(!rows[2].checked);
        assert!(rows[3].checked);
        let rows = super::rows(&PopoverState {
            open: Some(Sub::Language),
            ..state()
        });
        assert_eq!(ids(&rows), ["back", "sep-back", "language:0", "language:1"]);
        assert!(rows[2].checked);
        let rows = super::rows(&PopoverState {
            open: Some(Sub::Preset),
            ..state()
        });
        assert_eq!(
            ids(&rows),
            [
                "back",
                "sep-back",
                "preset-quick",
                "sep-preset-quick",
                "preset:0",
                "preset:1"
            ]
        );
        assert!(!rows[4].checked);
        assert!(rows[5].checked);
    }

    #[test]
    fn row_ids_parse_back() {
        assert_eq!(Pick::parse("micro"), Some(Pick::OpenSub(Sub::Microphone)));
        assert_eq!(Pick::parse("language"), Some(Pick::OpenSub(Sub::Language)));
        assert_eq!(Pick::parse("mic:3"), Some(Pick::Mic(3)));
        assert_eq!(Pick::parse("language:0"), Some(Pick::Language(0)));
        assert_eq!(Pick::parse("models"), Some(Pick::OpenSub(Sub::Model)));
        assert_eq!(Pick::parse("model:1"), Some(Pick::Model(1)));
        assert_eq!(Pick::parse("preset"), Some(Pick::OpenSub(Sub::Preset)));
        assert_eq!(Pick::parse("preset:1"), Some(Pick::Preset(1)));
        assert_eq!(Pick::parse("preset-quick"), Some(Pick::PresetQuick));
        assert_eq!(Pick::parse("scribe"), Some(Pick::Scribe));
        assert_eq!(Pick::parse("open"), None);
        assert_eq!(Pick::parse("quit"), Some(Pick::Quit));
        assert_eq!(Pick::parse("mic:x"), None);
        assert_eq!(Pick::parse("sep-1"), None);
        for row in rows(&state()) {
            if row.kind != RowKind::Separator {
                assert!(Pick::parse(&row.id).is_some(), "{}", row.id);
            }
        }
    }

    #[test]
    fn microphones_leave_out_computer_audio_and_keep_the_stored_one() {
        let rows = vec![
            devices::DeviceRow {
                id: String::new(),
                label: DeviceLabel::SystemDefault,
            },
            devices::DeviceRow {
                id: "USB".into(),
                label: DeviceLabel::Named("USB".into()),
            },
            devices::DeviceRow {
                id: "loopback".into(),
                label: DeviceLabel::ComputerAudio,
            },
            devices::DeviceRow {
                id: "Old".into(),
                label: DeviceLabel::Unplugged("Old".into()),
            },
        ];
        let (choices, current) = mic_choices(rows.clone(), Some("USB"));
        assert_eq!(
            choices.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["", "USB", "Old"]
        );
        assert_eq!(current, 1);
        assert_eq!(choices[2].label, "Old (débranché)");
        assert_eq!(mic_choices(rows, None).1, 0);
    }

    #[test]
    fn languages_start_with_auto() {
        let codes = vec![
            "auto".to_owned(),
            "fr".to_owned(),
            "EN".to_owned(),
            "fr".to_owned(),
        ];
        let (choices, current) = language_choices(&codes, "en");
        assert_eq!(
            choices.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["auto", "fr", "en"]
        );
        assert_eq!(choices[2].label, "EN");
        assert_eq!(current, 2);
        assert_eq!(language_choices(&codes, "xx").1, 0);
    }

    #[test]
    fn last_dictation_meta_and_excerpt() {
        assert_eq!(last_meta("garbage"), "");
        // The time alone (never the app the text went to).
        assert_eq!(last_meta("2026-12-03T14:30:00+00:00").len(), "14:30".len());
        assert_eq!(excerpt("  un   deux trois ", 50), "un deux trois");
        assert_eq!(excerpt("un deux trois quatre", 9), "un deux…");
    }
}
