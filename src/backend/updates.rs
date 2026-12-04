// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Self-update: check, confirm, download, verify, install, restart.
//!
//! The rules (when a check may run, the channel, the messages) live in
//! `core::updates`; the mechanics in the `munrel-updater` crate. The window
//! registers one listener ([`set_listener`]) and calls [`check_now`],
//! [`set_auto`] and [`install`]. The listener is called from a worker thread:
//! it hops to the UI thread itself (`backend::ui`), and quits the app when it
//! receives [`UpdateState::Restarting`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use munrel_updater::{Distribution, Update, Updater};

use crate::core::updates::{self, UpdateState};

use super::{APP_VERSION, get, telemetry};

type Listener = Box<dyn Fn(UpdateState) + Send + Sync>;

static STATE: Mutex<UpdateState> = Mutex::new(UpdateState::Idle);
static PENDING: Mutex<Option<Update>> = Mutex::new(None);
static LISTENER: OnceLock<Listener> = OnceLock::new();
/// One check or install at a time.
static BUSY: AtomicBool = AtomicBool::new(false);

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

/// At launch: check only if the user turned the automatic check on and the
/// last check is more than a day old.
pub fn check_on_launch() {
    let Some(backend) = get() else { return };
    let settings = backend.settings();
    if updates::auto_check_due(
        settings.update_check_auto,
        settings.update_checked_at.as_deref(),
        chrono::Utc::now(),
    ) {
        check(false);
    }
}

/// « Vérifier les mises à jour ».
pub fn check_now() {
    check(true);
}

/// The automatic check, on or off (Settings).
pub fn set_auto(enabled: bool) {
    let Some(backend) = get() else { return };
    if let Err(error) = backend.update_settings(|settings| settings.update_check_auto = enabled) {
        tracing::warn!(%error, "updates: preference not saved");
    }
}

/// `manual`: the user asked, so « up to date » and failures are shown; an
/// automatic check stays silent unless it finds something.
fn check(manual: bool) {
    let Some(backend) = get() else { return };
    let Some(channel) = updates::channel() else {
        if manual {
            publish(UpdateState::Unavailable);
        }
        return;
    };
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    if manual {
        publish(UpdateState::Checking);
    }
    backend.spawn(async move {
        let result = match Updater::for_channel(APP_VERSION, channel) {
            Ok(updater) => updater.check().await,
            Err(error) => Err(error),
        };
        if let Some(backend) = get() {
            let now = chrono::Utc::now().to_rfc3339();
            let _ = backend.update_settings(|settings| settings.update_checked_at = Some(now));
        }
        let next = match result {
            Ok(Some(update)) => {
                let state = UpdateState::Available {
                    version: update.version.clone(),
                    notes: update.notes.clone(),
                };
                *lock(&PENDING) = Some(update);
                Some(state)
            }
            Ok(None) => manual.then_some(UpdateState::UpToDate),
            Err(error) => {
                tracing::info!(%error, manual, "update check failed");
                manual.then(|| UpdateState::Failed {
                    code: error.code().to_owned(),
                })
            }
        };
        BUSY.store(false, Ordering::SeqCst);
        if let Some(state) = next {
            publish(state);
        }
    });
}

/// The user confirmed: download, verify the signature, install, and ask the
/// window to quit ([`UpdateState::Restarting`]): `munrel-update-helper`
/// waits for the app to quit, swaps it and starts it again.
pub fn install() {
    let Some(backend) = get() else { return };
    let Some(update) = lock(&PENDING).clone() else {
        return;
    };
    let Some(channel) = updates::channel() else {
        publish(UpdateState::Unavailable);
        return;
    };
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let version = update.version.clone();
    publish(UpdateState::Downloading {
        version: version.clone(),
        percent: Some(0),
    });
    backend.spawn(async move {
        let result = async {
            let updater = Updater::for_channel(APP_VERSION, channel)?;
            let mut shown = Some(0u8);
            let package = updater
                .download(&update, |received, total| {
                    let percent = updates::percent(received, total);
                    if percent != shown {
                        shown = percent;
                        publish(UpdateState::Downloading {
                            version: update.version.clone(),
                            percent,
                        });
                    }
                })
                .await?;
            let version = update.version.clone();
            tokio::task::spawn_blocking(move || {
                // Unpacked next to the app; the helper swaps it once we quit.
                let staged = munrel_updater::stage(&package, &version)?;
                munrel_updater::hand_over(&staged)
            })
            .await
            .map_err(|error| munrel_updater::UpdateError::Install(error.to_string()))?
        }
        .await;
        BUSY.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => {
                *lock(&PENDING) = None;
                publish(UpdateState::Restarting { version });
            }
            Err(error) => {
                tracing::warn!(%error, "update not installed");
                publish(UpdateState::Failed {
                    code: error.code().to_owned(),
                });
            }
        }
    });
}
