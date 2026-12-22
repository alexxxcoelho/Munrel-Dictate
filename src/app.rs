// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The Slint host: which window shows when, the menu bar icon, the takes'
//! events fanned out to the windows, and the helpers the windows share.
//!
//! Windows (each in its own module):
//! * the onboarding (shared with the other Munrel apps, `first_run`);
//! * the main window (`main_window`: dictations, files, dashboard);
//! * the Settings window (`settings_window`);
//! * the menu bar popover (`popover`, right click on the icon);
//! * the dictation notch (`notch`).
//!
//! The account is required: nothing records without a session; a take asked
//! without one, a sign-out or a refused session reopens the onboarding's
//! account step.
//!
//! Every callback runs on the UI thread. Anything slow is handed to the
//! backend and comes back through [`crate::backend::ui`].

use std::cell::{Cell, RefCell};
use std::time::Duration;

use munrel_tray::{DockPolicy, PopoverEvent, Tray};

use crate::backend::{self, dictation, shortcuts};
use crate::core::upsell::Surface;
use crate::{
    first_run, main_window, notch, popover, preset_quick_ask, settings_window, suggestion_popup,
};

thread_local! {
    static TICK: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// The menu bar / notification area icon (lives as long as the app).
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    static DOCK: RefCell<DockPolicy> = RefCell::new(DockPolicy::new());
}

/// Used by the About page and tests: the app version string.
pub const VERSION: &str = backend::APP_VERSION;

// ---------------------------------------------------------------- helpers

pub(crate) fn settings() -> crate::core::settings::Settings {
    backend::get()
        .map(|backend| backend.settings())
        .unwrap_or_default()
}

pub(crate) fn save(change: impl FnOnce(&mut crate::core::settings::Settings)) {
    if let Some(backend) = backend::get() {
        if let Err(error) = backend.update_settings(change) {
            tracing::warn!(%error, "settings not saved");
        }
        // Every surface shows the new value at once, wherever it was changed
        // (the menu bar, Réglages, the status bar): on the UI thread, after
        // the caller's own work.
        backend::ui(settings_changed);
    }
}

/// A setting changed somewhere: the main window's status bar and the menu
/// bar popover read it again, and so do the Settings window's shared panels.
fn settings_changed() {
    main_window::refresh_status();
    notch::refresh_preset();
    popover::refresh();
    crate::settings_panels::reread();
}

pub(crate) fn signed_in() -> bool {
    backend::get().is_some_and(|b| b.signed_in())
}

// ---------------------------------------------------------------- run

/// Create the windows, wire everything, run the event loop.
///
/// The app lives in the menu bar: closing a window hides it, the global
/// shortcut keeps working, and only « Quitter » ends the event loop.
pub fn run() -> Result<(), slint::PlatformError> {
    let backend = backend::init().map_err(slint::PlatformError::Other)?;
    // A previous run that crashed mid-take may have left other apps muted.
    dictation::recover_sound();
    let settings = backend.settings();
    // `cargo run` has no bundle: without this the Dock shows « exec ».
    munrel_tray::set_dock_icon(include_bytes!("../assets/munrel-dictate.icns"));
    first_run::install();
    notch::install()?;
    suggestion_popup::install()?;
    notch::on_start(start_take);
    notch::on_open(|id, _raw| {
        main_window::open_tab(false);
        main_window::show_record(&id);
    });
    crate::i18n::apply(&crate::i18n::resolve(&settings.ui_language));
    for note in backend.take_notes() {
        tracing::info!(%note, "startup note");
    }

    // The paste target is the last other frontmost app; poll every 250 ms so
    // app switches log immediately and a take started from a button lands right.
    let tick = slint::Timer::default();
    let ticks = std::rc::Rc::new(std::cell::Cell::new(0u8));
    tick.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            munrel_live::delivery::note_frontmost();
            let n = ticks.get().wrapping_add(1);
            ticks.set(n);
            if n % 4 == 0 {
                settings_window::tick();
            }
        },
    );
    TICK.with(|slot| *slot.borrow_mut() = Some(tick));

    // Backend events → the windows.
    dictation::install(|event| backend::ui(move || on_take_event(event)));
    start_shortcuts();
    dictation::apply_engine_settings();
    dictation::warm_engine();
    verify_session();
    if settings.onboarded && backend.signed_in() {
        main_window::open();
    } else {
        first_run::open(open_main)?;
    }
    // A new interface language: the main window and the menu bar popover
    // rewrite their Rust-made texts (« Prêt », « Modèle », the status bar).
    crate::i18n::on_change(|| {
        main_window::refresh_all();
        popover::refresh();
    });
    // The status item needs the running loop (AppKit has finished launching).
    slint::Timer::single_shot(Duration::ZERO, install_tray);
    // Self-update: the backend's state → the Settings rail and the banner.
    // The launch check (opt-in) may already have answered.
    backend::updates::set_listener(|state| backend::ui(move || on_update_state(state)));
    on_update_state(backend::updates::state());
    backend::ai::set_summary_listener(|summary| {
        backend::ui(move || {
            settings_window::set_account_summary(&summary);
            main_window::refresh_status();
        });
    });
    // Handle any `munrel-dictate://` deep link passed on the command line (Windows/Linux/launch).
    for arg in std::env::args().skip(1) {
        if arg.starts_with("munrel-dictate://") {
            let _ = backend::ai::handle_deep_link(&arg);
        }
    }
    // The upsell card never shows in the first minute: look again after it.
    slint::Timer::single_shot(
        crate::core::upsell::QUIET_START + Duration::from_secs(1),
        main_window::refresh_week,
    );

    // Same cleanup on every quit path: after the event loop for an in-app
    // quit, from applicationShouldTerminate: for a system one (⌘Q, Dock).
    munrel_tray::exit_cleanup::set(|| {
        notch::hide();
        preset_quick_ask::hide();
        suggestion_popup::hide();
        dictation::shutdown();
        shortcuts::stop();
        TRAY.with(|tray| tray.borrow_mut().take());
    });
    munrel_tray::exit_cleanup::install_terminate_hook();

    let result = slint::run_event_loop_until_quit();
    munrel_tray::exit_cleanup::run();
    result
}

// ---------------------------------------------------------------- presence

/// A window of the app showed: the Dock icon comes with the first one.
pub(crate) fn note_window_shown(id: &'static str) {
    if DOCK.with(|dock| dock.borrow_mut().shown(id)) == Some(true) {
        munrel_tray::set_dock_visible(true);
    }
}

/// A window was closed: the Dock icon goes with the last one; the app stays
/// in the menu bar.
pub(crate) fn note_window_hidden(id: &'static str) {
    if DOCK.with(|dock| dock.borrow_mut().hidden(id)) == Some(false) {
        munrel_tray::set_dock_visible(false);
    }
}

/// The main window (or the onboarding while it is not done).
pub(crate) fn open_main() {
    if first_run::is_open() {
        return;
    }
    if !signed_in() {
        return first_run::open_account();
    }
    // Signed in but the onboarding was closed before its end: back to it.
    if !backend::get().is_some_and(|b| b.settings().onboarded) {
        return first_run::resume();
    }
    main_window::open();
}

pub(crate) fn open_history() {
    if signed_in() {
        main_window::open_tab(false);
    } else {
        first_run::open_account();
    }
}

pub(crate) fn open_import() {
    if signed_in() {
        main_window::open_import();
    } else {
        first_run::open_account();
    }
}

pub(crate) fn open_settings(section: &str) {
    if let Err(error) = settings_window::open(section) {
        tracing::warn!(%error, "settings window not shown");
    }
}

pub(crate) fn quit() {
    let _ = slint::quit_event_loop();
}

/// « Vérifier les mises à jour » (Settings).
pub(crate) fn check_updates() {
    backend::updates::check_now();
}

/// A new update state: the rail's line, and the main window's banner for a
/// version on offer (« Installer » asks nothing more: the click is the
/// confirmation), its download, a failed install; quit to restart.
fn on_update_state(state: crate::core::updates::UpdateState) {
    use crate::core::updates::UpdateState;
    thread_local! {
        static BANNER: Cell<bool> = const { Cell::new(false) };
    }
    settings_window::set_update_status(&state);
    let (id, args) = state.message_parts();
    let text = crate::i18n::text(id, &args);
    match &state {
        UpdateState::Available { .. } => {
            BANNER.with(|b| b.set(true));
            main_window::set_notice_with_action(
                &text,
                &crate::tr!("Installer"),
                backend::updates::install,
            );
        }
        UpdateState::Downloading { .. } => {
            BANNER.with(|b| b.set(true));
            main_window::set_notice(&text);
        }
        UpdateState::Restarting { .. } => {
            main_window::set_notice(&text);
            tracing::info!("update installed: quitting to restart");
            quit();
        }
        UpdateState::Failed { .. } if BANNER.with(Cell::get) => {
            BANNER.with(|b| b.set(false));
            main_window::set_notice(&text);
        }
        _ => {}
    }
}

/// « Passer à Munrel » of the popover footer.
pub(crate) fn upgrade_url() -> String {
    backend::upsell::clicked(Surface::Popover)
}

// ---------------------------------------------------------------- account

/// Nobody is signed in any more (sign-out, refused session): the history is
/// the account's, so the windows close and the account step opens.
pub(crate) fn require_account() {
    if let Some(backend) = backend::get() {
        backend.clear_session();
    }
    munrel_first_run::host::set_signed_in(None);
    // Every window of the account closes; only the sign-in step stays.
    main_window::hide();
    settings_window::hide();
    popover::hide();
    first_run::open_account();
}

/// The account step signed in: every window shows the account.
pub(crate) fn on_signed_in() {
    if let Some(backend) = backend::get()
        && !backend::models::refreshed_this_session()
        && !backend::models::is_refreshing()
    {
        backend.spawn(async {
            if let Err(error) = backend::models::refresh_catalog().await {
                tracing::debug!(%error, "post-sign-in catalogue refresh failed");
            }
        });
    }
    if first_run::finish_if_account_only() {
        backend::ai::refresh_account_summary();
        main_window::set_notice("");
        popover::refresh();
        return;
    }
    backend::ai::refresh_account_summary();
    settings_window::refresh();
    main_window::refresh_all();
    main_window::set_notice("");
    popover::refresh();
}

/// At launch, when an account is signed in: does the gateway still accept
/// the session? A refused one reopens the account step; offline, nothing
/// changes.
fn verify_session() {
    let Some(backend) = backend::get() else {
        return;
    };
    if !backend.signed_in() {
        return;
    }
    let cloud = backend::cloud::Cloud::new(&backend.settings().gateway_url);
    backend.spawn(async move {
        use munrel_account_core::session::Verification;
        let verification = cloud.verify().await;
        backend::ui(move || match verification {
            Verification::Confirmed(user) => {
                let session = crate::core::settings::Session::from(user.profile());
                if let Some(backend) = backend::get() {
                    let _ = backend.store_session(&session);
                }
                munrel_first_run::host::set_signed_in(Some(session.masked_email()));
                backend::ai::refresh_account_summary();
                settings_window::refresh();
            }
            Verification::Rejected | Verification::SignedOut => require_account(),
            Verification::Unreachable(_) | Verification::Failed(_) => {}
            Verification::Unavailable(detail) => {
                tracing::warn!(%detail, "stored session unreadable");
            }
        });
    });
}

// ---------------------------------------------------------------- tray

fn install_tray() {
    let tray = Tray::install_popover("Munrel Dictate", |event| {
        backend::ui(move || match event {
            // Both clicks open the popover (History opens the main window).
            PopoverEvent::Primary(anchor) | PopoverEvent::Secondary(anchor) => {
                popover::toggle(anchor)
            }
        })
    });
    match tray {
        Ok(tray) => TRAY.with(|slot| *slot.borrow_mut() = Some(tray)),
        Err(error) => {
            // Without an icon the app must not hide itself away: keep it in the Dock.
            tracing::warn!(%error, "no menu bar icon");
            munrel_tray::set_dock_visible(true);
        }
    }
}

// ---------------------------------------------------------------- takes

fn start_shortcuts() {
    shortcuts::start(
        |action| match action {
            shortcuts::Action::RecordToggle => backend::ui(|| {
                if dictation::busy() {
                    dictation::stop();
                } else {
                    start_take();
                }
            }),
            shortcuts::Action::RecordStart => backend::ui(start_take),
            shortcuts::Action::RecordStop => backend::ui(dictation::stop),
            shortcuts::Action::RecordCancel => backend::ui(dictation::cancel),
            shortcuts::Action::Pause => backend::ui(dictation::toggle_pause),
            shortcuts::Action::ModeMenu => backend::ui(cycle_preset_notice),
            _ => {}
        },
        |message| backend::ui(move || main_window::set_notice(&message)),
    );
}

/// Cycle the active formatting/AI preset (quick switcher shortcut or notch)
/// and show the active preset and service name.
pub(crate) fn cycle_preset_notice() {
    announce_preset(backend::ai::cycle_preset());
}

/// The notch list picked the preset `id`.
pub(crate) fn choose_preset_notice(id: &str) {
    announce_preset(backend::ai::select_preset(id));
}

fn announce_preset(next: Option<munrel_live::presets::Preset>) {
    if let Some(next) = next {
        let service = backend::ai::active_service_label(&settings());
        main_window::set_notice(&crate::tr!("Preset : {} · {}", next.title, service));
        main_window::refresh_status();
        notch::refresh_preset();
        settings_window::refresh();
    }
}

/// A take, from a button, the popover, the notch or the shortcut. Without an
/// account nothing records: the account step opens instead.
pub(crate) fn start_take() {
    if first_run::needs_account(signed_in()) {
        first_run::open_account();
        return;
    }
    // The main window stays where it is: the paste hands the focus back to the
    // previous app by itself.
    popover::hide();
    if dictation::start() {
        shortcuts::arm_pause(true);
    }
}

fn on_take_event(event: dictation::Ui) {
    notch::on_event(&event);
    popover::on_event(&event);
    match &event {
        dictation::Ui::Phase(phase) => {
            let busy = matches!(
                phase,
                dictation::Phase::Starting
                    | dictation::Phase::Listening
                    | dictation::Phase::Paused
                    | dictation::Phase::Transcribing
            );
            if let dictation::Phase::Error(message) = phase {
                main_window::set_notice(message);
            }
            main_window::refresh_status();
            if !busy {
                settings_window::set_level(0.0);
                shortcuts::arm_pause(false);
            }
        }
        dictation::Ui::Transcribed | dictation::Ui::Cleaning | dictation::Ui::Applying => {
            main_window::refresh_status()
        }
        dictation::Ui::Level(value) => settings_window::set_level(*value),
        dictation::Ui::Partial(_) => {}
        dictation::Ui::Warning(message) => {
            tracing::warn!(%message, "dictation warning");
            main_window::set_notice(message);
        }
        dictation::Ui::Finished(finished) => {
            let accessibility = munrel_first_run::permissions::probe().accessibility;
            if let Some(notice) = paste_notice(
                finished.pasted,
                finished.delivery_error.as_deref(),
                settings().auto_paste,
                accessibility,
            ) {
                main_window::set_notice_with_action(
                    &notice,
                    &crate::tr!("Ouvrir le réglage"),
                    open_accessibility,
                );
                popover::refresh();
            }
            main_window::refresh_all();
        }
    }
}

/// What to say when a dictation was not pasted (pure). The text stays on the
/// clipboard; without the Accessibility permission the message says so and
/// the button opens the setting.
pub fn paste_notice(
    pasted: bool,
    error: Option<&str>,
    auto_paste: bool,
    accessibility: bool,
) -> Option<String> {
    if pasted || !auto_paste {
        return None;
    }
    if !accessibility {
        return Some(crate::tr!(
            "Texte non collé : Munrel Dictate n’a pas l’autorisation Accessibilité. Le texte est dans le presse-papiers."
        ));
    }
    error.map(|e| {
        crate::tr!(
            "Texte non collé ({}). Le texte est dans le presse-papiers.",
            e
        )
    })
}

fn open_accessibility() {
    std::thread::spawn(|| {
        let requested = munrel_first_run::permissions::request_accessibility();
        if requested.settings.is_err() {
            let notice = requested.notice();
            backend::ui(move || main_window::set_notice(&notice));
        }
    });
}

// ---------------------------------------------------------------- outside

pub(crate) fn copy_to_clipboard(text: String) {
    let copy = move || {
        if let Err(error) = munrel_live::delivery::copy_text(&text) {
            tracing::warn!(%error, "clipboard");
        }
    };
    match backend::get() {
        Some(backend) => backend.spawn_blocking(copy),
        None => copy(),
    }
}

pub(crate) fn open_url(url: &str) {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    if let Err(error) = spawn_browser(url) {
        tracing::warn!(%error, "could not open the browser");
    }
}

/// Only plain https pages leave the app (the provider consent page).
pub(crate) fn open_https(url: &str) -> Result<(), String> {
    let url = url.trim();
    if !url.starts_with("https://") || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("refused link".into());
    }
    spawn_browser(url).map_err(|error| error.to_string())
}

/// About → licences: the folder of the packaged build that holds NOTICE and
/// THIRD_PARTY_LICENSES.txt, or the public NOTICE for a development build.
pub(crate) fn open_notices() {
    use crate::core::notices;
    let folder = std::env::current_exe()
        .ok()
        .and_then(|exe| notices::notices_dir(&exe, |path| path.exists()));
    match folder {
        Some(folder) => {
            if let Err(error) = spawn_browser(&folder.to_string_lossy()) {
                tracing::warn!(%error, "could not open the licence folder");
            }
        }
        None => open_url(notices::NOTICE_URL),
    }
}

#[cfg(target_os = "macos")]
fn spawn_browser(url: &str) -> std::io::Result<()> {
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "windows")]
fn spawn_browser(url: &str) -> std::io::Result<()> {
    // No `cmd /C start`: cmd reads each `&` of a query string as a new command.
    open::that_detached(url)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_browser(url: &str) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
}

#[cfg(not(any(unix, target_os = "windows")))]
fn spawn_browser(_url: &str) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "no browser launcher on this platform",
    ))
}

// ---------------------------------------------------------------- formatting

pub(crate) fn short_date(rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|at| at.format("%d/%m %H:%M").to_string())
        .unwrap_or_else(|_| rfc3339.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The callbacks a window component declares (`    callback name(` lines
    /// of its `export component … inherits Window` block).
    fn declared_callbacks(slint: &str, component: &str) -> Vec<String> {
        let Some(start) = slint.find(&format!("export component {component} inherits Window"))
        else {
            return Vec::new();
        };
        slint[start..]
            .lines()
            .filter_map(|line| line.strip_prefix("    callback "))
            .filter_map(|rest| rest.split('(').next())
            .map(|name| name.trim().trim_end_matches(';').to_owned())
            .collect()
    }

    /// A callback declared but never invoked from the UI, or never wired in
    /// Rust, is a control that silently does nothing. Every window of the
    /// app, with its glue.
    #[test]
    fn every_slint_callback_is_invoked_and_wired() {
        let root = env!("CARGO_MANIFEST_DIR");
        let windows = [
            ("ui/main-window.slint", "MainWindow", "src/main_window.rs"),
            (
                "ui/settings-window.slint",
                "SettingsWindow",
                "src/settings_window.rs",
            ),
            ("ui/popover.slint", "PopoverWindow", "src/popover.rs"),
            ("ui/notch.slint", "NotchWindow", "src/notch.rs"),
        ];
        let mut broken = Vec::new();
        let mut seen = 0;
        for (file, component, glue) in windows {
            let slint = std::fs::read_to_string(format!("{root}/{file}")).unwrap();
            let rust = std::fs::read_to_string(format!("{root}/{glue}")).unwrap();
            let snake = |name: &str| name.replace('-', "_");
            for name in declared_callbacks(&slint, component) {
                seen += 1;
                if !slint.contains(&format!("root.{name}(")) {
                    broken.push(format!(
                        "{component}.{name}: declared, never invoked in {file}"
                    ));
                }
                if !rust.contains(&format!(".on_{}(", snake(&name))) {
                    broken.push(format!(
                        "{component}.{name}: no on_{} in {glue}",
                        snake(&name)
                    ));
                }
            }
        }
        assert!(seen > 10, "parser found {seen} callbacks");
        assert!(broken.is_empty(), "{broken:#?}");
    }

    #[test]
    fn the_callback_parser_sees_a_missing_wire() {
        let slint = "export component W inherits Window {\n    callback set-language(string);\n    callback start();\n}";
        assert_eq!(declared_callbacks(slint, "W"), ["set-language", "start"]);
    }

    #[test]
    fn a_failed_paste_says_why() {
        assert_eq!(paste_notice(true, None, true, false), None);
        assert_eq!(paste_notice(false, None, false, false), None);
        assert!(
            paste_notice(false, None, true, false)
                .unwrap()
                .contains("Accessibilité")
        );
        assert!(
            paste_notice(false, Some("boom"), true, true)
                .unwrap()
                .contains("boom")
        );
        assert_eq!(paste_notice(false, None, true, true), None);
    }
}
