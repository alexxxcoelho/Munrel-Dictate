// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Feature tips (coach-marks) of the main and Settings windows: this app's
//! seen-set and timer over the shared engine (`munrel_first_run::tour`). The
//! steps are listed in ui/tour-playbook.slint.

use std::cell::RefCell;
use std::rc::Rc;

use munrel_first_run::tour::{TICK, TourLog};
use slint::{Timer, TimerMode};

use crate::{MainWindow, SettingsWindow, app, backend};

/// Height of the Settings header: a row scrolled under it is not on screen.
const SETTINGS_HEADER: f32 = 46.0;

struct Log;

impl TourLog for Log {
    fn unseen(&self, id: &str) -> bool {
        let settings = app::settings();
        !settings.tips_off && !settings.tips_seen.iter().any(|seen| seen == id)
    }

    fn viewed(&self, id: String) {
        backend::telemetry::tip_viewed(id.clone());
        mark(vec![id]);
    }

    fn skipped(&self, ids: Vec<String>) {
        backend::telemetry::tips_skipped(ids.len());
        mark(ids);
    }
}

fn mark(ids: Vec<String>) {
    app::save(|settings| {
        for id in ids {
            if !settings.tips_seen.contains(&id) {
                settings.tips_seen.push(id);
            }
        }
    });
}

munrel_first_run::window_tour!(
    main_window,
    MainWindow,
    {
        use crate::{Tour, TourAnchors, TourPlaybook};
    },
    0.0,
    |window| window.get_retranscribe_id().is_empty() && !backend::dictation::busy(),
    // The window mounts its overlay itself, on `Tour.open`.
    |_: &MainWindow| {},
    |_: &MainWindow| {}
);

munrel_first_run::window_tour!(
    settings_window,
    SettingsWindow,
    {
        use crate::{Tour, TourAnchors, TourPlaybook};
    },
    SETTINGS_HEADER,
    |_window| !backend::dictation::busy(),
    |_: &SettingsWindow| {},
    |_: &SettingsWindow| {}
);

#[derive(Default)]
struct Windows {
    main: Option<main_window::Handle>,
    settings: Option<settings_window::Handle>,
}

thread_local! {
    static WINDOWS: RefCell<Windows> = RefCell::new(Windows::default());
    static TIMER: Timer = Timer::default();
}

/// Wires the main window once it is created (UI thread).
pub fn wire_main(window: &MainWindow) {
    let handle = main_window::wire(window, Rc::new(Log));
    WINDOWS.with_borrow_mut(|windows| windows.main = Some(handle));
    start();
}

/// Wires the Settings window once it is created (UI thread).
pub fn wire_settings(window: &SettingsWindow) {
    let handle = settings_window::wire(window, Rc::new(Log));
    WINDOWS.with_borrow_mut(|windows| windows.settings = Some(handle));
    start();
}

fn start() {
    TIMER.with(|timer| {
        if timer.running() {
            return;
        }
        timer.start(TimerMode::Repeated, TICK, || {
            WINDOWS.with_borrow(|windows| {
                if let Some(main) = &windows.main {
                    main.tick();
                }
                if let Some(settings) = &windows.settings {
                    settings.tick();
                }
            });
        });
    });
}
