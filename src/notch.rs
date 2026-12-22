// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The dictation notch: the Munrel apps' shared notch (`DictationNotch`,
//! faces from `munrel_first_run::notch`) in a frameless window at the top
//! centre of the screen (`ui/notch.slint`).
//!
//! What it shows comes from the take's events ([`on_event`]) through
//! [`Tracker`] (pure, tested). It paints only during a take and while the
//! pasted card or a message lingers; on a Mac with a camera housing the
//! resting bar (« Dicter » + the recent dictations) stays around it.
//!
//! macOS: the frame is created once and stays on screen, transparent, pinned
//! over the menu bar (status window level, every Space) and click-through
//! outside what it paints (cursor polled at 20 Hz), so a take never has to
//! show — and activate — a window. Windows: a small frame at the top centre,
//! shown for the take and hidden after.
//!
//! The placement follows the desktop's notch window (same level, same
//! top-left pinning, same hit rectangles); the desktop's copy is bound to its
//! own window type and stays there.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use munrel_first_run::notch::{self, Face, TakeState};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::backend::{self, dictation, history};
use crate::{NotchWindow, StackEntry};

/// How many recent dictations the chevron unfolds.
const RECENT: usize = 5;

/// Opens a recent dictation: `(history id, whether it was the pasted take)`.
type OpenHook = Box<dyn Fn(String, bool)>;

thread_local! {
    static WINDOW: RefCell<Option<NotchWindow>> = const { RefCell::new(None) };
    static TRACKER: RefCell<Tracker> = RefCell::new(Tracker::default());
    /// Bumped on every face change: a stale linger timer does nothing.
    static GENERATION: Cell<u64> = const { Cell::new(0) };
    static CLOCK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static ON_START: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static ON_OPEN: RefCell<Option<OpenHook>> = const { RefCell::new(None) };
    /// History ids behind the stack rows, and the pasted take's id.
    static RECENT_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The preset ids behind the ✦ list rows.
    static PRESET_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static PASTED_ID: RefCell<String> = const { RefCell::new(String::new()) };
    /// Pending post-dictation preset suggestion: `(preset_id, preset_kind)`.
    static SUGGESTION: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------- tracker

/// Where the take is, as the notch needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Stage {
    #[default]
    Idle,
    Recording,
    Transcribing,
    Finished,
}

/// Turns the take's events into notch faces. Pure.
#[derive(Debug, Default)]
pub struct Tracker {
    stage: Stage,
}

impl Tracker {
    /// A phase of the take; `held` = push to talk. `None`: the face does not
    /// change.
    pub fn phase(&mut self, phase: &dictation::Phase, held: bool) -> Option<Face> {
        use dictation::Phase;
        match phase {
            Phase::Starting | Phase::Listening | Phase::Paused => {
                if self.stage == Stage::Recording {
                    return None;
                }
                self.stage = Stage::Recording;
                Some(notch::face(TakeState::Recording { held }))
            }
            // Sent again at delivery: the face stays (it may say « cleaning »).
            Phase::Transcribing => {
                if self.stage == Stage::Transcribing {
                    return None;
                }
                self.stage = Stage::Transcribing;
                Some(notch::face(TakeState::Transcribing))
            }
            Phase::Idle => {
                let face = match self.stage {
                    // The finished face lingers and goes back by itself.
                    Stage::Finished | Stage::Idle => None,
                    // Stopped before any transcription: cancelled.
                    Stage::Recording => Some(notch::face(TakeState::Cancelled)),
                    // Transcribed without a final text: nothing was heard.
                    Stage::Transcribing => Some(notch::face(TakeState::Done {
                        heard: false,
                        delivered: false,
                    })),
                };
                self.stage = Stage::Idle;
                face
            }
            // The error is shown by the main window and the menu bar.
            Phase::Error(_) => {
                self.stage = Stage::Idle;
                Some(Face::Idle)
            }
        }
    }

    /// The Scribe cleanup of the stopped take started.
    pub fn cleaning(&mut self) -> Option<Face> {
        (self.stage == Stage::Transcribing).then(|| notch::face(TakeState::Cleaning))
    }

    /// The AI preset or workflow of the stopped take started.
    pub fn applying(&mut self) -> Option<Face> {
        (self.stage == Stage::Transcribing).then(|| notch::face(TakeState::Applying))
    }

    /// The take ended with its text (`heard`), pasted or copied (`delivered`).
    pub fn finished(&mut self, heard: bool, delivered: bool) -> Face {
        self.stage = Stage::Finished;
        notch::face(TakeState::Done { heard, delivered })
    }

    /// A take is running (the clock counts).
    pub fn recording(&self) -> bool {
        self.stage == Stage::Recording
    }
}

/// The stack rows: the start of each dictation, its time (`HH:MM`). Pure.
pub fn recent_rows(rows: &[history::Row], limit: usize) -> Vec<(String, String, String)> {
    rows.iter()
        .take(limit)
        .map(|row| {
            (
                row.id.clone(),
                one_line(&row.text),
                short_time(&row.created_at),
            )
        })
        .collect()
}

/// The text on one line (the card elides the end).
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `2026-12-03T14:30:12+01:00` → `14:30` in local time; `""` when unreadable.
pub fn short_time(stamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(stamp.trim())
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- window

fn with_window(work: impl FnOnce(&NotchWindow)) {
    WINDOW.with(|w| {
        if let Some(window) = w.borrow().as_ref() {
            work(window);
        }
    });
}

/// What « Dicter » in the resting notch does (the host's take start).
pub fn on_start(start: impl Fn() + 'static) {
    ON_START.with(|s| *s.borrow_mut() = Some(Box::new(start)));
}

/// Opens a dictation of the history in the main window: `(id, raw)`, `raw` =
/// the « Version brute » link of the pasted card.
pub fn on_open(open: impl Fn(String, bool) + 'static) {
    ON_OPEN.with(|o| *o.borrow_mut() = Some(Box::new(open)));
}

fn open(id: String, raw: bool) {
    if id.is_empty() {
        return;
    }
    ON_OPEN.with(|o| {
        if let Some(open) = o.borrow().as_ref() {
            open(id, raw);
        }
    });
}

/// Creates the notch window (hidden on Windows, on screen and empty on
/// macOS). Call once, with the event loop about to run.
pub fn install() -> Result<(), slint::PlatformError> {
    let window = crate::as_tool(NotchWindow::new)?;
    window.set_phase("idle".into());
    window.set_kind(surface_kind().into());
    window.set_shown(false);
    #[cfg(target_os = "macos")]
    {
        window.set_frame_width(380.0);
        window.set_frame_height(420.0);
    }
    #[cfg(not(target_os = "macos"))]
    {
        // No click-through here: the frame holds the bar and one card only.
        window.set_frame_width(380.0);
        window.set_frame_height(130.0);
    }
    window.on_start(|| {
        ON_START.with(|s| {
            if let Some(start) = s.borrow().as_ref() {
                start();
            }
        })
    });
    window.on_pause(dictation::toggle_pause);
    // Windows: the bubble moves with the system's move loop (macOS moves the
    // window by its background itself).
    #[cfg(not(target_os = "macos"))]
    window.on_drag_window(|| {
        with_window(|w| {
            use slint::winit_030::WinitWindowAccessor;
            if w.get_kind() == "bubble" {
                let _ = w.window().with_winit_window(|winit| winit.drag_window());
            }
        })
    });
    window.on_copy_pasted(|| {
        let id = PASTED_ID.with(|p| p.borrow().clone());
        if let Some(text) = crate::backend::history::text(&id) {
            crate::app::copy_to_clipboard(text);
        }
    });
    window.on_stop(dictation::stop);
    window.on_cancel(dictation::cancel);
    window.on_open_recent(|i| {
        let id = RECENT_IDS.with(|ids| ids.borrow().get(i.max(0) as usize).cloned());
        with_window(|w| w.set_recent_open(false));
        open(id.unwrap_or_default(), false);
    });
    window.on_open_pasted(|| open(PASTED_ID.with(|p| p.borrow().clone()), false));
    window.on_open_pasted_link(|| open(PASTED_ID.with(|p| p.borrow().clone()), true));
    window.on_choose_preset(|i| {
        let id = PRESET_IDS.with(|ids| ids.borrow().get(i.max(0) as usize).cloned());
        if let Some(id) = id {
            crate::app::choose_preset_notice(&id);
        }
    });
    window.on_open_preset_quick(|| crate::preset_quick_ask::open(None));
    window.on_suggestion_accept(|| {
        if let Some((id, kind)) = SUGGESTION.with(|s| s.borrow_mut().take()) {
            backend::telemetry::preset_suggestion_accepted(kind);
            crate::app::choose_preset_notice(&id);
        }
        clear_suggestion();
    });
    window.on_suggestion_dismiss(|| {
        if let Some((_, kind)) = SUGGESTION.with(|s| s.borrow_mut().take()) {
            backend::telemetry::preset_suggestion_dismissed(kind);
        }
        clear_suggestion();
    });
    WINDOW.with(|w| *w.borrow_mut() = Some(window));
    #[cfg(target_os = "macos")]
    {
        with_window(|w| {
            if let Err(error) = w.show() {
                tracing::warn!(%error, "notch window not shown");
            }
            mac::keep_pinned(w);
            mac::track_hits(w);
        });
        show_face(Face::Idle);
    }
    refresh_recent();
    refresh_preset();
    Ok(())
}

/// The second line of a preset row: what the preset does. A built-in says it
/// in one phrase; a custom preset shows the start of its own instruction.
fn preset_blurb(preset: &munrel_live::presets::Preset) -> String {
    use munrel_live::presets::PresetKind;
    match preset.kind {
        PresetKind::LocalClean => crate::tr!("Nettoyage local hors ligne, rien n’est envoyé"),
        PresetKind::Email => crate::tr!("Réécrit la dictée en e-mail prêt à envoyer"),
        PresetKind::Message => crate::tr!("Message court et naturel pour le chat"),
        PresetKind::Summary => crate::tr!("Résume la dictée en points clairs"),
        PresetKind::Translation => {
            let language = preset
                .target_language
                .as_deref()
                .map_or("", munrel_live::presets::target_language_label);
            crate::tr!("Traduit la dictée en {}", language)
        }
        PresetKind::Custom => {
            let line = preset
                .instruction
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let mut short: String = line.chars().take(80).collect();
            if line.chars().count() > 80 {
                short.push('…');
            }
            short
        }
    }
}

/// Displays a non-blocking preset suggestion card under the notch.
pub fn show_suggestion(preset_id: String, preset_title: String, preset_kind: String) {
    SUGGESTION.with(|s| *s.borrow_mut() = Some((preset_id, preset_kind.clone())));
    backend::telemetry::preset_suggestion_shown(preset_kind);
    let title = crate::tr!("Appliquer « {} » ?", preset_title);
    let detail = crate::tr!("Suggestion automatique");
    with_window(|w| {
        w.set_suggestion_title(title.into());
        w.set_suggestion_detail(detail.into());
    });
}

/// Clears any visible preset suggestion card.
pub fn clear_suggestion() {
    SUGGESTION.with(|s| *s.borrow_mut() = None);
    with_window(|w| {
        w.set_suggestion_title(SharedString::new());
        w.set_suggestion_detail(SharedString::new());
    });
}

/// Update the compact preset indicator on the notch idle bar.
pub fn refresh_preset() {
    let settings = crate::app::settings();
    let preset = backend::ai::active_preset(&settings);
    let active_ai = preset.uses_ai();
    let label = if active_ai {
        preset.title
    } else {
        crate::tr!("Local")
    };
    // The list under the ✦ control: Local first, the AI presets after; the
    // active one carries the green dot. The list scrolls past a few rows.
    let rows: Vec<(String, StackEntry)> = backend::ai::all_presets(&settings)
        .into_iter()
        .map(|p| {
            let active = p.id == preset.id;
            let reply = preset_blurb(&p);
            let entry = StackEntry {
                id: p.id.as_str().into(),
                kind: "chat".into(),
                title: p.title.as_str().into(),
                reply: reply.into(),
                status: if active {
                    "done".into()
                } else {
                    SharedString::new()
                },
            };
            (p.id, entry)
        })
        .collect();
    let (ids, entries): (Vec<String>, Vec<StackEntry>) = rows.into_iter().unzip();
    PRESET_IDS.with(|p| *p.borrow_mut() = ids);
    with_window(|w| {
        w.set_preset_label(label.into());
        w.set_preset_ai(active_ai);
        w.set_presets(ModelRc::new(VecModel::from(entries)));
    });
}

/// Général › « Indicateur d'enregistrement »: « Aucun » never paints it.
fn indicator_on() -> bool {
    backend::get().is_none_or(|b| b.settings().indicator != "none")
}

/// The surface's place: `bubble` floats (moved by hand), else the notch
/// under the menu bar (split around a camera housing on such a Mac).
fn surface_kind() -> &'static str {
    let bubble = backend::get().is_some_and(|b| b.settings().indicator == "bubble");
    if bubble {
        return "bubble";
    }
    #[cfg(target_os = "macos")]
    if mac::has_hardware_notch() {
        return "notch-lens";
    }
    "notch"
}

/// The indicator setting changed: the surface takes its new place and
/// shows or goes at once (the same bar, notch or bubble).
pub fn apply_indicator() {
    let kind = surface_kind();
    with_window(|w| {
        w.set_kind(kind.into());
        #[cfg(target_os = "macos")]
        mac::place(w);
        #[cfg(not(target_os = "macos"))]
        win::place_if_shown(w.window(), kind == "bubble");
    });
    if !crate::backend::dictation::busy() {
        show_face(Face::Idle);
    }
}

/// Takes the notch off screen (quitting, or the user turned it off).
pub fn hide() {
    with_window(|w| {
        w.set_shown(false);
        let _ = w.hide();
    });
}

/// A take event (UI thread).
pub fn on_event(event: &dictation::Ui) {
    let face = match event {
        dictation::Ui::Phase(phase) => {
            let held = push_to_talk();
            let face = TRACKER.with(|t| t.borrow_mut().phase(phase, held));
            if matches!(phase, dictation::Phase::Starting) {
                with_window(|w| w.set_elapsed(0));
            }
            // ⏸ on the bar: the take is paused, the clock stands still.
            let paused = matches!(phase, dictation::Phase::Paused);
            with_window(|w| w.set_paused(paused));
            face
        }
        dictation::Ui::Finished(finished) => {
            let heard = !finished.text.trim().is_empty();
            let delivered = finished.pasted || finished.copied;
            PASTED_ID.with(|p| *p.borrow_mut() = finished.history_id.clone());
            with_window(|w| {
                w.set_pasted_title(one_line(&finished.text).into());
                // The app the text went to is not in the result yet: « Collé ».
                w.set_pasted_details(
                    notch::pasted_details(
                        finished.pasted,
                        None,
                        finished.text.split_whitespace().count(),
                    )
                    .into(),
                );
                w.set_pasted_link(notch::pasted_link(finished.raw_text.is_some()).into());
            });
            refresh_recent();
            Some(TRACKER.with(|t| t.borrow_mut().finished(heard, delivered)))
        }
        dictation::Ui::Cleaning => TRACKER.with(|t| t.borrow_mut().cleaning()),
        dictation::Ui::Applying => TRACKER.with(|t| t.borrow_mut().applying()),
        // « Fin de la transcription » reads in the status line; the notch keeps its face.
        dictation::Ui::Transcribed => None,
        dictation::Ui::Level(_) | dictation::Ui::Partial(_) | dictation::Ui::Warning(_) => None,
    };
    if let Some(face) = face {
        show_face(face);
    }
}

fn push_to_talk() -> bool {
    backend::get().is_some_and(|b| b.settings().activation_mode == "push_to_talk")
}

/// The resting notch stays painted between takes.
fn rest_visible() -> bool {
    // As Munrel's notch: it stays at rest after a take, on every screen
    // (with or without a camera housing) and on Windows.
    true
}

fn show_face(face: Face) {
    let generation = GENERATION.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    let shown = indicator_on() && (face != Face::Idle || rest_visible());
    with_window(|w| {
        w.set_phase(face.as_str().into());
        if face != Face::Idle {
            w.set_recent_open(false);
        }
        w.set_shown(shown);
        #[cfg(not(target_os = "macos"))]
        {
            if shown && !w.window().is_visible() {
                if let Err(error) = w.show() {
                    tracing::warn!(%error, "notch window not shown");
                }
                win::place(w.window(), w.get_kind() == "bubble");
            } else if !shown && w.window().is_visible() {
                win::remember(w.window(), w.get_kind() == "bubble");
                let _ = w.hide();
            }
        }
    });
    start_clock(matches!(face, Face::Listening | Face::HandsFree));
    if let Some(linger) = face.linger() {
        slint::Timer::single_shot(linger, move || {
            if GENERATION.with(|g| g.get()) == generation {
                show_face(Face::Idle);
            }
        });
    }
}

/// The take's clock, one tick a second while it records.
fn start_clock(running: bool) {
    CLOCK.with(|c| {
        let mut slot = c.borrow_mut();
        if !running {
            *slot = None;
            return;
        }
        if slot.is_some() {
            return;
        }
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
            if TRACKER.with(|t| t.borrow().recording()) {
                with_window(|w| {
                    if !w.get_paused() {
                        w.set_elapsed(w.get_elapsed() + 1);
                    }
                });
            }
        });
        *slot = Some(timer);
    });
}

/// Reloads the recent dictations of the chevron (off the UI thread).
fn refresh_recent() {
    std::thread::spawn(|| {
        let rows = recent_rows(&history::list(""), RECENT);
        backend::ui(move || {
            let ids: Vec<String> = rows.iter().map(|(id, ..)| id.clone()).collect();
            let entries: Vec<StackEntry> = rows
                .into_iter()
                .map(|(id, title, time)| StackEntry {
                    id: id.into(),
                    kind: "recording".into(),
                    title: title.into(),
                    reply: time.into(),
                    status: SharedString::new(),
                })
                .collect();
            RECENT_IDS.with(|r| *r.borrow_mut() = ids);
            with_window(|w| w.set_recent(ModelRc::new(VecModel::from(entries))));
        });
    });
}

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSEvent, NSScreen, NSView, NSWindow, NSWindowCollectionBehavior};
    use objc2_foundation::NSPoint;
    use slint::ComponentHandle;
    use slint::winit_030::{WinitWindowAccessor, winit};

    use crate::NotchWindow;

    thread_local! {
        static PIN: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
        static HITS: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    }

    /// The screen that carries the menu bar (origin 0,0, else the main one):
    /// its frame and whether a camera housing cuts its top edge.
    fn menu_bar_screen() -> Option<([i64; 4], bool)> {
        let mtm = MainThreadMarker::new()?;
        let screens = NSScreen::screens(mtm);
        let screen = screens
            .iter()
            .find(|s| s.frame().origin.x == 0.0 && s.frame().origin.y == 0.0)
            .or_else(|| NSScreen::mainScreen(mtm))?;
        let f = screen.frame();
        #[allow(unused_unsafe)]
        let insets = unsafe { screen.safeAreaInsets() };
        Some((
            [
                f.origin.x as i64,
                f.origin.y as i64,
                f.size.width as i64,
                f.size.height as i64,
            ],
            insets.top > 0.0,
        ))
    }

    pub fn has_hardware_notch() -> bool {
        menu_bar_screen().is_some_and(|(_, notch)| notch)
    }

    fn ns_window_of(w: &winit::window::Window) -> Option<Retained<NSWindow>> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = w.window_handle().ok()?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return None;
        };
        // SAFETY: winit hands out this window's live NSView; main thread.
        let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
        view.window()
    }

    /// The notch: over the menu bar, on every Space, never moved, the
    /// frame's top edge on the menu-bar screen's top edge, centred. The
    /// bubble: same level and Spaces, but moved by hand (drag its pill), first
    /// placed bottom centre. False while the native window does not exist yet.
    fn pin(window: &slint::Window, floating: bool) -> bool {
        window
            .with_winit_window(|w: &winit::window::Window| {
                let Some(ns_window) = ns_window_of(w) else {
                    return false;
                };
                let Some(mtm) = MainThreadMarker::new() else {
                    return false;
                };
                #[allow(unused_unsafe)]
                unsafe {
                    ns_window.setLevel(25);
                    ns_window.setCollectionBehavior(
                        NSWindowCollectionBehavior::CanJoinAllSpaces
                            | NSWindowCollectionBehavior::Stationary
                            | NSWindowCollectionBehavior::FullScreenAuxiliary,
                    );
                    ns_window.setMovable(floating);
                    ns_window.setMovableByWindowBackground(floating);
                    ns_window.setHidesOnDeactivate(false);
                    ns_window.setHasShadow(false);
                }
                let screens = NSScreen::screens(mtm);
                let Some(screen) = screens
                    .iter()
                    .find(|s| s.frame().origin.x == 0.0 && s.frame().origin.y == 0.0)
                    .or_else(|| NSScreen::mainScreen(mtm))
                else {
                    return false;
                };
                let sf = screen.frame();
                let wf = ns_window.frame();
                let x = sf.origin.x + (sf.size.width - wf.size.width) / 2.0;
                // Bubble: the frame's top 24 px above the frame height from the
                // bottom (the pill sits at the top of the frame, its stack under it).
                let top = if floating {
                    sf.origin.y + 24.0 + wf.size.height
                } else {
                    sf.origin.y + sf.size.height
                };
                let top_left = NSPoint::new(x, top);
                ns_window.setFrameTopLeftPoint(top_left);
                true
            })
            .unwrap_or(false)
    }

    /// Places the frame for its current kind at once (the setting changed).
    pub fn place(window: &NotchWindow) {
        pin(window.window(), window.get_kind() == "bubble");
    }

    /// Pins the frame once the native window exists, then again whenever
    /// the menu-bar screen changes (a screen plugged in or out). Idempotent.
    pub fn keep_pinned(window: &NotchWindow) {
        if PIN.with(|p| p.borrow().is_some()) {
            return;
        }
        let weak = window.as_weak();
        let pinned = Cell::new(false);
        let last = Cell::new(menu_bar_screen());
        let timer = slint::Timer::default();
        // Fast while the native window appears, then a cheap screen check.
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(250),
            move || {
                let Some(window) = weak.upgrade() else { return };
                let now = menu_bar_screen();
                if !pinned.get() || now != last.get() {
                    last.set(now);
                    pinned.set(pin(window.window(), window.get_kind() == "bubble"));
                }
            },
        );
        PIN.with(|p| *p.borrow_mut() = Some(timer));
    }

    /// Outside the painted bar and card the frame lets clicks through
    /// (`ignoresMouseEvents`), polled at 20 Hz from the cursor position.
    pub fn track_hits(window: &NotchWindow) {
        if HITS.with(|h| h.borrow().is_some()) {
            return;
        }
        let weak = window.as_weak();
        let ignoring = Cell::new(None::<bool>);
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                let Some(notch) = weak.upgrade() else { return };
                let width = notch
                    .window()
                    .size()
                    .to_logical(notch.window().scale_factor())
                    .width;
                let bar = (notch.get_hit_bar_width(), notch.get_hit_bar_height());
                let below = notch.get_hit_below().then(|| {
                    (
                        notch.get_hit_below_top(),
                        notch.get_hit_below_width(),
                        notch.get_hit_below_height(),
                    )
                });
                let left = notch
                    .window()
                    .with_winit_window(|w: &winit::window::Window| {
                        let ns_window = ns_window_of(w)?;
                        let frame = ns_window.frame();
                        #[allow(unused_unsafe)]
                        let mouse = unsafe { NSEvent::mouseLocation() };
                        let x = (mouse.x - frame.origin.x) as f32;
                        let y = (frame.origin.y + frame.size.height - mouse.y) as f32;
                        let inside = super::hit(width, bar, below, x, y);
                        let ignore = !inside;
                        if ignoring.get() != Some(ignore) {
                            ns_window.setIgnoresMouseEvents(ignore);
                            ignoring.set(Some(ignore));
                            return Some(ignore);
                        }
                        None
                    });
                // Leaving through a now click-through frame sends no exit event.
                if let Some(Some(true)) = left {
                    notch
                        .window()
                        .dispatch_event(slint::platform::WindowEvent::PointerExited);
                }
            },
        );
        HITS.with(|h| *h.borrow_mut() = Some(timer));
    }
}

/// Whether `(x, y)` (logical, from the frame's top-left) falls on what the
/// notch paints: the bar centred at the top, the card or stack under it. Pure.
pub fn hit(
    frame_width: f32,
    bar: (f32, f32),
    below: Option<(f32, f32, f32)>,
    x: f32,
    y: f32,
) -> bool {
    let within = |rx: f32, ry: f32, rw: f32, rh: f32| {
        rw > 0.0 && rh > 0.0 && x >= rx && x <= rx + rw && y >= ry && y <= ry + rh
    };
    within((frame_width - bar.0) / 2.0, 0.0, bar.0, bar.1)
        || below.is_some_and(|(top, w, h)| within((frame_width - w) / 2.0, top, w, h))
}

// ---------------------------------------------------------------- Windows

#[cfg(not(target_os = "macos"))]
mod win {
    use std::cell::Cell;

    thread_local! {
        /// Where the user left the bubble (kept while the app runs).
        static BUBBLE_AT: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    }

    /// The notch: top centre of the primary screen. The bubble: where the
    /// user left it, else bottom centre of the work area (above the taskbar).
    pub fn place(window: &slint::Window, floating: bool) {
        let size = window.size();
        let Some((left, top, right, bottom)) = work_area() else {
            return;
        };
        let x = left + ((right - left) - size.width as i32) / 2;
        let (x, y) = if floating {
            BUBBLE_AT
                .with(Cell::get)
                .unwrap_or((x, bottom - size.height as i32 - 24))
        } else {
            (x, top)
        };
        window.set_position(slint::PhysicalPosition::new(x.max(left), y.max(top)));
    }

    /// The setting changed while the surface shows: its new place at once.
    pub fn place_if_shown(window: &slint::Window, floating: bool) {
        if window.is_visible() {
            place(window, floating);
        }
    }

    /// The bubble is hidden: its place is kept for the next show.
    pub fn remember(window: &slint::Window, floating: bool) {
        if floating {
            let at = window.position();
            BUBBLE_AT.with(|b| b.set(Some((at.x, at.y))));
        }
    }

    /// The primary screen's work area (without the taskbar), physical pixels.
    #[cfg(target_os = "windows")]
    fn work_area() -> Option<(i32, i32, i32, i32)> {
        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(
                action: u32,
                param: u32,
                value: *mut core::ffi::c_void,
                ini: u32,
            ) -> i32;
        }
        const SPI_GETWORKAREA: u32 = 0x0030;
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: SPI_GETWORKAREA writes one RECT into the buffer we own.
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut Rect).cast(), 0)
        };
        (ok != 0 && rect.right > rect.left).then_some((
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
        ))
    }

    #[cfg(not(target_os = "windows"))]
    fn work_area() -> Option<(i32, i32, i32, i32)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dictation::Phase;

    #[test]
    fn a_toggled_take_that_is_pasted() {
        let mut t = Tracker::default();
        assert_eq!(t.phase(&Phase::Starting, false), Some(Face::HandsFree));
        assert_eq!(t.phase(&Phase::Listening, false), None);
        assert!(t.recording());
        assert_eq!(
            t.phase(&Phase::Transcribing, false),
            Some(Face::Transcribing)
        );
        // The second « Transcribing » (delivery) without Scribe changes nothing.
        assert_eq!(t.phase(&Phase::Transcribing, false), None);
        assert_eq!(t.finished(true, true), Face::Pasted);
        // The pasted card lingers: idle does not cut it short.
        assert_eq!(t.phase(&Phase::Idle, false), None);
    }

    #[test]
    fn push_to_talk_and_scribe() {
        let mut t = Tracker::default();
        assert_eq!(t.phase(&Phase::Listening, true), Some(Face::Listening));
        assert_eq!(t.cleaning(), None);
        assert_eq!(
            t.phase(&Phase::Transcribing, true),
            Some(Face::Transcribing)
        );
        assert_eq!(t.cleaning(), Some(Face::Cleaning));
        assert_eq!(t.phase(&Phase::Transcribing, true), None);
    }

    #[test]
    fn cancelled_nothing_heard_and_errors() {
        let mut t = Tracker::default();
        t.phase(&Phase::Listening, false);
        assert_eq!(t.phase(&Phase::Idle, false), Some(Face::Cancelled));
        t.phase(&Phase::Listening, false);
        t.phase(&Phase::Transcribing, false);
        assert_eq!(t.phase(&Phase::Idle, false), Some(Face::NoVoice));
        assert_eq!(t.phase(&Phase::Idle, false), None);
        t.phase(&Phase::Listening, false);
        assert_eq!(
            t.phase(&Phase::Error("micro".into()), false),
            Some(Face::Idle)
        );
        assert_eq!(t.finished(false, false), Face::NoVoice);
        assert_eq!(t.finished(true, false), Face::Idle);
    }

    #[test]
    fn stack_rows() {
        let rows = vec![
            history::Row {
                id: "a".into(),
                created_at: "nonsense".into(),
                language: "fr".into(),
                duration_ms: 1,
                text: "  Merci pour\n ton retour.  ".into(),
            },
            history::Row {
                id: "b".into(),
                created_at: String::new(),
                language: String::new(),
                duration_ms: 0,
                text: "b".into(),
            },
        ];
        let out = recent_rows(&rows, 1);
        assert_eq!(
            out,
            vec![(
                "a".to_owned(),
                "Merci pour ton retour.".to_owned(),
                String::new()
            )]
        );
        assert_eq!(short_time("2026-12-03T14:30:12Z").len(), 5);
    }

    #[test]
    fn clicks_land_only_on_what_is_painted() {
        // A 380 px frame, a 300 × 37 bar, a 300 × 60 card from y = 43.
        let bar = (300.0, 37.0);
        let card = Some((43.0, 300.0, 60.0));
        assert!(hit(380.0, bar, None, 190.0, 10.0));
        assert!(!hit(380.0, bar, None, 20.0, 10.0));
        assert!(!hit(380.0, bar, None, 190.0, 80.0));
        assert!(hit(380.0, bar, card, 190.0, 80.0));
        assert!(!hit(380.0, bar, card, 190.0, 200.0));
        // Nothing painted: everything goes through.
        assert!(!hit(380.0, (0.0, 0.0), None, 190.0, 0.0));
    }
}
