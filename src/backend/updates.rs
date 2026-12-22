// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Self-update: check, download, verify, unpack, then restart to apply.
//!
//! The rules (when a check may run, the channel, the messages) live in
//! `core::updates`; the mechanics in the `munrel-updater` crate (`Flow`). The window
//! registers one listener ([`set_listener`]) and calls [`check_now`],
//! [`install`] and [`apply_on_quit`]. The listener is called from a worker thread:
//! it hops to the UI thread itself (`backend::ui`), and quits the app when it
//! receives [`UpdateState::Restarting`].

use std::sync::{Mutex, OnceLock};

use munrel_updater::{Distribution, Flow, FlowState, UpdateError, Updater};

use crate::core::updates::{self, UpdateState};

use super::{APP_VERSION, get, telemetry};

type Listener = Box<dyn Fn(UpdateState) + Send + Sync>;

static STATE: Mutex<UpdateState> = Mutex::new(UpdateState::Idle);
static LISTENER: OnceLock<Listener> = OnceLock::new();
static FLOW: Flow = Flow::new(updater, |state| publish(shown(state)));

/// The updater on this app's channel.
fn updater() -> Result<Updater, UpdateError> {
    let channel =
        updates::channel().ok_or_else(|| UpdateError::Unavailable("no channel".into()))?;
    Updater::for_channel(APP_VERSION, channel)
}

/// The flow's state as the windows draw it.
fn shown(state: FlowState) -> UpdateState {
    match state {
        FlowState::Checking => UpdateState::Checking,
        FlowState::UpToDate => UpdateState::UpToDate,
        FlowState::Available(update) => UpdateState::Available {
            version: update.version,
            notes: update.notes,
        },
        FlowState::Downloading { update, percent } => UpdateState::Downloading {
            version: update.version,
            percent,
        },
        FlowState::Ready(update) => UpdateState::Ready {
            version: update.version,
            notes: update.notes,
        },
        FlowState::Restarting(update) => UpdateState::Restarting {
            version: update.version,
        },
        FlowState::Failed { error, .. } => UpdateState::Failed {
            code: error.code().to_owned(),
        },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The window's listener (set once).
pub fn set_listener(listener: impl Fn(UpdateState) + Send + Sync + 'static) {
    let _ = LISTENER.set(Box::new(listener));
}

/// The current state (for a window opened after the last change).
pub fn state() -> UpdateState {
    lock(&STATE).clone()
}

fn publish(state: UpdateState) {
    *lock(&STATE) = state.clone();
    if let Some(listener) = LISTENER.get() {
        listener(state);
    }
}

/// This build can update itself: it carries a key and was downloaded
/// directly (not from a store, not on a platform without packages).
pub fn available() -> bool {
    updates::channel().is_some() && munrel_updater::distribution() == Distribution::Direct
}

/// At launch: remember this version, and report an update that was just
/// installed (telemetry, opt-in only). No network call of its own.
pub fn note_launch() {
    let Some(backend) = get() else { return };
    let settings = backend.settings();
    if let Some(from_version) = updates::updated_from(&settings.last_run_version, APP_VERSION) {
        tracing::info!(from = %from_version, to = APP_VERSION, "updated");
        telemetry::update_installed(from_version);
    }
    if settings.last_run_version != APP_VERSION {
        let _ =
            backend.update_settings(|settings| settings.last_run_version = APP_VERSION.to_owned());
    }
}

/// The automatic check: shortly after launch, then every few hours. The
/// setting is read each time, so turning it off or on needs no restart.
pub fn start_auto_check() {
    if !available() {
        return;
    }
    let Some(backend) = get() else { return };
    backend.spawn(async {
        tokio::time::sleep(updates::AUTO_CHECK_DELAY).await;
        loop {
            if get().is_some_and(|backend| backend.settings().auto_update_check) {
                check(false);
            }
            tokio::time::sleep(updates::AUTO_CHECK_EVERY).await;
        }
    });
}

/// « Vérifier les mises à jour ».
pub fn check_now() {
    check(true);
}

/// `manual`: the user asked, so every answer is shown. An automatic check stays
/// silent until the version it found is downloaded and ready.
fn check(manual: bool) {
    let Some(backend) = get() else { return };
    if updates::channel().is_none() {
        if manual {
            publish(UpdateState::Unavailable);
        }
        return;
    }
    let now = chrono::Utc::now().to_rfc3339();
    let _ = backend.update_settings(|settings| settings.update_checked_at = Some(now));
    backend.spawn(async move {
        FLOW.check(manual).await;
    });
}

/// The user confirmed: the version that is ready (or, failing that, the one
/// found, downloaded now) is handed over to `munrel-update-helper`, which waits
/// for the app to quit ([`UpdateState::Restarting`]), swaps it and starts it
/// again.
pub fn install() {
    let Some(backend) = get() else { return };
    backend.spawn(async {
        FLOW.install().await;
    });
}

/// The app is quitting: an update that is ready is applied behind it (macOS).
pub fn apply_on_quit() {
    FLOW.apply_on_quit();
}
