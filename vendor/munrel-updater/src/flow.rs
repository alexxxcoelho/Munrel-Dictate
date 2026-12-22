// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The update flow of an app: what is found, downloaded ahead, ready, applied.
//!
//! * [`Flow::check`]`(false)`, the automatic check: silent; a newer version is
//!   downloaded, verified and unpacked, and only then announced
//!   ([`FlowState::Ready`]).
//! * [`Flow::check`]`(true)`, asked by the user: every answer is announced, and
//!   a newer version is offered ([`FlowState::Available`]), not downloaded.
//! * [`Flow::install`], the user's click: hands the unpacked version over to
//!   the helper (downloading it first when needed) and announces
//!   [`FlowState::Restarting`]: the app then quits.
//! * [`Flow::apply_on_quit`], for the app's exit.
//!
//! The app keeps one `static` [`Flow`], decides when to check, and draws the
//! states. They are announced from the task that runs the flow: the app hops to
//! its UI thread itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::{Staged, Update, UpdateError, Updater};

/// What the app shows about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowState {
    Checking,
    UpToDate,
    /// Found, not downloaded: [`Flow::install`] does both.
    Available(Update),
    /// `percent` 0–100 (`None`: size unknown).
    Downloading {
        update: Update,
        percent: Option<u8>,
    },
    /// Downloaded, verified and unpacked: a restart applies it.
    Ready(Update),
    /// The helper waits for the app to quit: quit now.
    Restarting(Update),
    /// `stage`: `check` or `install`.
    Failed {
        error: UpdateError,
        stage: &'static str,
    },
}

pub struct Flow {
    updater: fn() -> Result<Updater, UpdateError>,
    announce: fn(FlowState),
    last: Mutex<Option<FlowState>>,
    pending: Mutex<Option<Update>>,
    staged: Mutex<Option<(Update, Staged)>>,
    /// One check or download at a time.
    busy: AtomicBool,
    /// The user asked for what is under way: it answers aloud.
    watched: AtomicBool,
    /// Handed over to the helper: its folder is not to be touched any more.
    closing: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Download progress in percent, clamped.
fn percent(received: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|t| *t > 0)?;
    Some((received.min(total) as f64 / total as f64 * 100.0) as u8)
}

impl Flow {
    /// `updater` builds the updater on the app's channel; `announce` receives
    /// every state to show.
    pub const fn new(
        updater: fn() -> Result<Updater, UpdateError>,
        announce: fn(FlowState),
    ) -> Self {
        Self {
            updater,
            announce,
            last: Mutex::new(None),
            pending: Mutex::new(None),
            staged: Mutex::new(None),
            busy: AtomicBool::new(false),
            watched: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        }
    }

    /// The version a restart would apply.
    pub fn ready(&self) -> Option<Update> {
        lock(&self.staged)
            .as_ref()
            .map(|(update, _)| update.clone())
    }

    fn tell(&self, state: FlowState) {
        *lock(&self.last) = Some(state.clone());
        (self.announce)(state);
    }

    /// Looks for a newer version (see the module docs for `manual`). Returns the
    /// answer, or `None` when a check or a download was already running: that
    /// one then answers aloud if `manual`.
    pub async fn check(&self, manual: bool) -> Option<FlowState> {
        // Before `busy`: an automatic check already running sees it.
        if manual {
            self.watched.store(true, Ordering::SeqCst);
            self.tell(FlowState::Checking);
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return None;
        }
        if !manual {
            self.watched.store(false, Ordering::SeqCst);
        }
        let next = self.find(manual).await;
        self.busy.store(false, Ordering::SeqCst);
        // Read once `busy` is released: a request made meanwhile is counted.
        let watched = self.watched.load(Ordering::SeqCst);
        let quiet = matches!(next, FlowState::UpToDate | FlowState::Failed { .. });
        let known = lock(&self.last).as_ref() == Some(&next);
        if watched || (!quiet && !known) {
            self.tell(next.clone());
        }
        Some(next)
    }

    async fn find(&self, manual: bool) -> FlowState {
        let found = match (self.updater)() {
            Ok(updater) => updater.check().await,
            Err(error) => Err(error),
        };
        let update = match found {
            Ok(Some(update)) => update,
            Ok(None) => return FlowState::UpToDate,
            Err(error) => {
                tracing::info!(%error, manual, "update check failed");
                // What is already downloaded can still be applied.
                return match self.ready() {
                    Some(update) => FlowState::Ready(update),
                    None => FlowState::Failed {
                        error,
                        stage: "check",
                    },
                };
            }
        };
        *lock(&self.pending) = Some(update.clone());
        if self
            .ready()
            .is_some_and(|ready| ready.version == update.version)
        {
            return FlowState::Ready(update);
        }
        if manual {
            return FlowState::Available(update);
        }
        match self.prepare(&update).await {
            Ok(()) => FlowState::Ready(update),
            // Still offered: installing tries again and shows what is wrong.
            Err(error) => {
                tracing::warn!(%error, "update not downloaded in advance");
                FlowState::Available(update)
            }
        }
    }

    /// Downloads, verifies and unpacks `update`. The progress is announced only
    /// while the user is watching.
    async fn prepare(&self, update: &Update) -> Result<(), UpdateError> {
        let updater = (self.updater)()?;
        let mut shown = None;
        let package = updater
            .download(update, |received, total| {
                let percent = percent(received, total);
                if self.watched.load(Ordering::SeqCst) && shown != Some(percent) {
                    shown = Some(percent);
                    self.tell(FlowState::Downloading {
                        update: update.clone(),
                        percent,
                    });
                }
            })
            .await?;
        if self.closing.load(Ordering::SeqCst) {
            return Err(UpdateError::Install("the app is quitting".into()));
        }
        // Unpacking removes the version staged before, if any.
        *lock(&self.staged) = None;
        let version = update.version.clone();
        let staged = tokio::task::spawn_blocking(move || crate::stage(&package, &version))
            .await
            .map_err(|error| UpdateError::Install(error.to_string()))??;
        *lock(&self.staged) = Some((update.clone(), staged));
        Ok(())
    }

    /// The user confirmed. A version that is ready is applied at once, even
    /// while a check runs; otherwise the one found is downloaded first. Returns
    /// the answer, already announced (`None`: a download was already running).
    pub async fn install(&self) -> Option<FlowState> {
        self.watched.store(true, Ordering::SeqCst);
        if self.ready().is_none() {
            let pending = lock(&self.pending).clone();
            let Some(update) = pending else {
                return self.check(true).await;
            };
            if self.busy.swap(true, Ordering::SeqCst) {
                return None;
            }
            self.tell(FlowState::Downloading {
                update: update.clone(),
                percent: None,
            });
            let prepared = self.prepare(&update).await;
            self.busy.store(false, Ordering::SeqCst);
            if let Err(error) = prepared {
                return Some(self.failed(error));
            }
        }
        // Taken: quitting must not apply it a second time.
        let staged = lock(&self.staged).take();
        let (update, staged) = staged?;
        self.closing.store(true, Ordering::SeqCst);
        if let Err(error) = crate::hand_over(&staged) {
            self.closing.store(false, Ordering::SeqCst);
            return Some(self.failed(error));
        }
        let state = FlowState::Restarting(update);
        self.tell(state.clone());
        Some(state)
    }

    fn failed(&self, error: UpdateError) -> FlowState {
        tracing::warn!(%error, "update not installed");
        let state = FlowState::Failed {
            error,
            stage: "install",
        };
        self.tell(state.clone());
        state
    }

    /// The app is quitting for good: a version that is ready is applied behind
    /// it, without starting the app again (macOS; elsewhere the next launch
    /// prepares it anew). Not for an app that restarts itself.
    pub fn apply_on_quit(&self) {
        let staged = lock(&self.staged).take();
        let Some((update, staged)) = staged else {
            return;
        };
        self.closing.store(true, Ordering::SeqCst);
        match crate::apply_on_quit(&staged) {
            Ok(applied) => {
                tracing::info!(version = %update.version, applied, "update ready at quit")
            }
            Err(error) => tracing::warn!(%error, "update not applied at quit"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TOLD: Mutex<Vec<FlowState>> = Mutex::new(Vec::new());

    fn no_channel() -> Result<Updater, UpdateError> {
        Err(UpdateError::Unavailable("test".into()))
    }

    #[tokio::test]
    async fn only_a_check_asked_by_the_user_tells_its_failure() {
        static FLOW: Flow = Flow::new(no_channel, |state| lock(&TOLD).push(state));
        let failed = FlowState::Failed {
            error: UpdateError::Unavailable("test".into()),
            stage: "check",
        };

        assert_eq!(FLOW.check(false).await, Some(failed.clone()));
        assert!(lock(&TOLD).is_empty(), "the automatic check is silent");

        assert_eq!(FLOW.check(true).await, Some(failed.clone()));
        assert_eq!(*lock(&TOLD), [FlowState::Checking, failed]);
        assert_eq!(FLOW.ready(), None);
    }

    #[test]
    fn progress_is_clamped() {
        assert_eq!(percent(0, Some(200)), Some(0));
        assert_eq!(percent(100, Some(200)), Some(50));
        assert_eq!(percent(300, Some(200)), Some(100));
        assert_eq!(percent(10, None), None);
        assert_eq!(percent(10, Some(0)), None);
    }
}
