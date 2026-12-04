// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Silence the other applications while the user dictates, then put every
//! sound back exactly as it was.
//!
//! What "the other applications" means depends on what the OS lets a normal
//! app touch:
//!
//! * **Windows** — every audio session of the default output device that
//!   belongs to another process (music player, browser tab, video call) is
//!   muted individually through its session volume. The app's own sounds and
//!   the system sounds stay audible.
//! * **macOS** — there is no public per-application volume, so the default
//!   output device itself is muted. The app's own cues are silenced for the
//!   duration too: callers play the start cue before [`Muting::begin`] and the
//!   end cue after [`Muting::end`].
//!
//! # Restoring is the part that matters
//!
//! Muting is system-wide state that outlives the app. A take that is
//! cancelled, fails, or a process that is killed mid-take must not leave the
//! user's music silenced with no idea why. So, as in
//! [`crate::endpoint_volume`]:
//!
//! 1. the list of what is about to be muted is written to disk *before*
//!    anything is touched;
//! 2. [`Muting::end`] (also run on drop) unmutes exactly that list;
//! 3. a restore point left behind by a crash is applied by [`recover`] at the
//!    next start.
//!
//! Only targets that were audible before and are still muted at restore time
//! are unmuted: something the user had muted themselves stays muted, and
//! something the user unmuted during the take is left alone. That decision is
//! the pure function [`plan_restore`], unit-tested without any audio API.

use crate::error::AudioError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows_impl;

/// One thing that can be muted: a Windows audio session, or the macOS
/// default output device. `id` is stable for as long as the target exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    pub muted: bool,
}

/// The OS mixer, behind a trait so the muting logic is testable.
pub trait Mixer: Send {
    /// Every target that muting would consider, with its current state. The
    /// app's own output is never listed.
    fn targets(&self) -> Result<Vec<Target>, AudioError>;
    fn set_muted(&self, id: &str, muted: bool) -> Result<(), AudioError>;
}

/// What was muted, saved before anything was touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutePoint {
    /// Ids that were audible and that this app muted.
    pub muted: Vec<String>,
    /// Unix milliseconds.
    pub applied_at_ms: u64,
    pub pid: u32,
}

/// Restore points older than this are dropped instead of applied: a week
/// later the ids describe sessions that no longer exist.
pub const RESTORE_MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// The targets to mute now: the audible ones.
pub fn plan_mute(current: &[Target]) -> Vec<String> {
    current
        .iter()
        .filter(|target| !target.muted)
        .map(|target| target.id.clone())
        .collect()
}

/// The targets to unmute: muted by us, still present, still muted.
pub fn plan_restore(saved: &MutePoint, current: &[Target], now_ms: u64) -> Vec<String> {
    if now_ms.saturating_sub(saved.applied_at_ms) > RESTORE_MAX_AGE_MS {
        return Vec::new();
    }
    saved
        .muted
        .iter()
        .filter(|id| {
            current
                .iter()
                .any(|target| &target.id == *id && target.muted)
        })
        .cloned()
        .collect()
}

/// The mixer of this machine (empty where the OS offers none).
pub fn system_mixer() -> Box<dyn Mixer> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::DefaultOutput)
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(windows_impl::Sessions)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Box::new(NoMixer)
    }
}

/// A platform with nothing to mute.
pub struct NoMixer;

impl Mixer for NoMixer {
    fn targets(&self) -> Result<Vec<Target>, AudioError> {
        Ok(Vec::new())
    }

    fn set_muted(&self, _id: &str, _muted: bool) -> Result<(), AudioError> {
        Ok(())
    }
}

/// One muting episode (one take). [`Muting::end`] restores; dropping the
/// value without calling it restores too.
pub struct Muting {
    mixer: Box<dyn Mixer>,
    path: PathBuf,
    point: Option<MutePoint>,
}

impl Muting {
    /// Mute every audible target, persisting the restore point first.
    /// Returns the episode even when some targets refused: what was muted is
    /// what will be restored.
    pub fn begin(mixer: Box<dyn Mixer>, path: &Path) -> Result<Muting, AudioError> {
        let planned = plan_mute(&mixer.targets()?);
        let mut point = MutePoint {
            muted: planned.clone(),
            applied_at_ms: crate::endpoint_volume::now_ms(),
            pid: std::process::id(),
        };
        if !planned.is_empty() {
            save_point(path, &point)?;
        }
        let mut muted = Vec::with_capacity(planned.len());
        for id in planned {
            match mixer.set_muted(&id, true) {
                Ok(()) => muted.push(id),
                Err(error) => tracing::warn!(%error, %id, "mute: target refused"),
            }
        }
        if muted.len() != point.muted.len() {
            point.muted = muted;
            if point.muted.is_empty() {
                clear_point(path);
            } else {
                save_point(path, &point)?;
            }
        }
        Ok(Muting {
            mixer,
            path: path.to_owned(),
            point: (!point.muted.is_empty()).then_some(point),
        })
    }

    /// How many targets this episode muted.
    pub fn muted_count(&self) -> usize {
        self.point.as_ref().map_or(0, |point| point.muted.len())
    }

    /// Put every target back. Idempotent.
    pub fn end(&mut self) {
        let Some(point) = self.point.take() else {
            return;
        };
        restore(self.mixer.as_ref(), &point);
        clear_point(&self.path);
    }
}

impl Drop for Muting {
    fn drop(&mut self) {
        self.end();
    }
}

fn restore(mixer: &dyn Mixer, point: &MutePoint) {
    let current = match mixer.targets() {
        Ok(current) => current,
        Err(error) => {
            tracing::warn!(%error, "mute: cannot read the mixer to restore it");
            return;
        }
    };
    for id in plan_restore(point, &current, crate::endpoint_volume::now_ms()) {
        if let Err(error) = mixer.set_muted(&id, false) {
            tracing::warn!(%error, %id, "mute: target not restored");
        }
    }
}

/// Apply a restore point left by a process that did not end its episode
/// (crash, kill). Call once at startup, before any take.
pub fn recover(mixer: &dyn Mixer, path: &Path) {
    let Some(point) = load_point(path) else {
        return;
    };
    restore(mixer, &point);
    clear_point(path);
}

fn save_point(path: &Path, point: &MutePoint) -> Result<(), AudioError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AudioError::new(format!("cannot create {}: {e}", parent.display())))?;
    }
    let json = serde_json::to_vec(point)
        .map_err(|e| AudioError::new(format!("cannot serialize restore point: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| AudioError::new(format!("cannot write {}: {e}", tmp.display())))?;
        file.write_all(&json)
            .and_then(|()| file.sync_all())
            .map_err(|e| AudioError::new(format!("cannot write {}: {e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| AudioError::new(format!("cannot move into {}: {e}", path.display())))
}

fn load_point(path: &Path) -> Option<MutePoint> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn clear_point(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// An in-memory mixer whose state the test can inspect and change.
    #[derive(Clone, Default)]
    struct FakeMixer {
        state: Arc<Mutex<Vec<Target>>>,
        refuse: Arc<Mutex<Vec<String>>>,
    }

    impl FakeMixer {
        fn with(targets: &[(&str, bool)]) -> Self {
            let fake = FakeMixer::default();
            *fake.state.lock().unwrap() = targets
                .iter()
                .map(|(id, muted)| Target {
                    id: id.to_string(),
                    muted: *muted,
                })
                .collect();
            fake
        }

        fn muted(&self, id: &str) -> Option<bool> {
            self.state
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.muted)
        }

        fn set(&self, id: &str, muted: bool) {
            for target in self.state.lock().unwrap().iter_mut() {
                if target.id == id {
                    target.muted = muted;
                }
            }
        }

        fn remove(&self, id: &str) {
            self.state.lock().unwrap().retain(|t| t.id != id);
        }
    }

    impl Mixer for FakeMixer {
        fn targets(&self) -> Result<Vec<Target>, AudioError> {
            Ok(self.state.lock().unwrap().clone())
        }

        fn set_muted(&self, id: &str, muted: bool) -> Result<(), AudioError> {
            if self.refuse.lock().unwrap().iter().any(|r| r == id) {
                return Err(AudioError::new("refused"));
            }
            self.set(id, muted);
            Ok(())
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("munrel-mute-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("mute-restore.json")
    }

    fn target(id: &str, muted: bool) -> Target {
        Target {
            id: id.into(),
            muted,
        }
    }

    #[test]
    fn only_audible_targets_are_muted() {
        let current = [
            target("music", false),
            target("chat", true),
            target("video", false),
        ];
        assert_eq!(
            plan_mute(&current),
            vec!["music".to_string(), "video".to_string()]
        );
    }

    #[test]
    fn restore_skips_what_the_user_changed_or_what_vanished() {
        let point = MutePoint {
            muted: vec!["music".into(), "video".into(), "tab".into()],
            applied_at_ms: 0,
            pid: 1,
        };
        let current = [
            target("music", true),  // still muted by us → restore
            target("video", false), // unmuted by the user → leave it
            // "tab" closed during the take → nothing to do
            target("chat", true), // muted before, not ours → never touched
        ];
        assert_eq!(
            plan_restore(&point, &current, 10),
            vec!["music".to_string()]
        );
    }

    #[test]
    fn a_stale_restore_point_is_ignored() {
        let point = MutePoint {
            muted: vec!["music".into()],
            applied_at_ms: 0,
            pid: 1,
        };
        assert!(plan_restore(&point, &[target("music", true)], RESTORE_MAX_AGE_MS + 1).is_empty());
    }

    #[test]
    fn an_episode_mutes_then_restores_exactly() {
        let path = temp_path("episode");
        let fake = FakeMixer::with(&[("music", false), ("chat", true)]);
        let mut muting = Muting::begin(Box::new(fake.clone()), &path).unwrap();
        assert_eq!(muting.muted_count(), 1);
        assert_eq!(fake.muted("music"), Some(true));
        assert!(
            path.exists(),
            "the restore point is on disk during the take"
        );
        muting.end();
        assert_eq!(fake.muted("music"), Some(false));
        assert_eq!(fake.muted("chat"), Some(true), "muted before, muted after");
        assert!(!path.exists());
        // A second end is harmless.
        muting.end();
    }

    #[test]
    fn dropping_an_episode_restores() {
        let path = temp_path("drop");
        let fake = FakeMixer::with(&[("music", false)]);
        {
            let _muting = Muting::begin(Box::new(fake.clone()), &path).unwrap();
            assert_eq!(fake.muted("music"), Some(true));
        }
        assert_eq!(fake.muted("music"), Some(false));
        assert!(!path.exists());
    }

    #[test]
    fn a_crash_is_repaired_at_the_next_start() {
        let path = temp_path("crash");
        let fake = FakeMixer::with(&[("music", false), ("video", false)]);
        let muting = Muting::begin(Box::new(fake.clone()), &path).unwrap();
        // The process dies: no destructor runs.
        std::mem::forget(muting);
        assert_eq!(fake.muted("music"), Some(true));
        fake.remove("video");
        recover(&fake, &path);
        assert_eq!(fake.muted("music"), Some(false));
        assert!(!path.exists());
        // Nothing pending: recover is a no-op.
        recover(&fake, &path);
    }

    #[test]
    fn a_refused_target_is_not_restored_later() {
        let path = temp_path("refused");
        let fake = FakeMixer::with(&[("music", false), ("locked", false)]);
        fake.refuse.lock().unwrap().push("locked".into());
        let mut muting = Muting::begin(Box::new(fake.clone()), &path).unwrap();
        assert_eq!(muting.muted_count(), 1);
        // The user mutes "locked" by hand during the take: it must stay muted.
        fake.refuse.lock().unwrap().clear();
        fake.set("locked", true);
        muting.end();
        assert_eq!(fake.muted("locked"), Some(true));
        assert_eq!(fake.muted("music"), Some(false));
    }

    #[test]
    fn nothing_audible_writes_nothing() {
        let path = temp_path("silent");
        let fake = FakeMixer::with(&[("chat", true)]);
        let muting = Muting::begin(Box::new(fake), &path).unwrap();
        assert_eq!(muting.muted_count(), 0);
        assert!(!path.exists());
    }
}
