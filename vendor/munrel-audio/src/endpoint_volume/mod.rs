// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Capture-endpoint input level: read it, raise it, and put it back.
//!
//! The endpoint is often already close to its maximum, so raising it buys very
//! little. That is why the read-only headroom diagnostic matters more than the
//! write: on many machines the answer is "there is nothing left to take here,
//! the speech normaliser is the control that matters".
//!
//! cpal exposes only a device *name*, never the WASAPI endpoint, so this
//! talks to Core Audio directly rather than going through the capture stack.
//!
//! # Why restoring is the hard part
//!
//! The input level is a **system-wide** setting: raising it changes what
//! Teams, Discord and every other application receive. Restoring it on
//! `Drop` is not enough — a hard kill, a power loss or a panic in an audio
//! callback all skip destructors, and the user is left permanently at 100%
//! with no idea why. So the previous value is written to disk *before* the
//! change, and the decision to restore is a pure function
//! ([`decide_restore`]) that the next startup evaluates. That function is
//! unit-tested with zero COM calls, which is the only way this logic is
//! testable at all.

use crate::error::AudioError;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[cfg(target_os = "windows")]
mod windows_impl;
#[cfg(target_os = "windows")]
pub use windows_impl::{read_default_capture, set_default_capture_scalar};

#[cfg(not(target_os = "windows"))]
mod unsupported;
#[cfg(not(target_os = "windows"))]
pub use unsupported::{read_default_capture, set_default_capture_scalar};

/// `ENDPOINT_HARDWARE_SUPPORT_VOLUME` — the endpoint implements volume in
/// hardware. Without this bit, setting the level is either unavailable or a
/// software scale that buys no signal-to-noise at all.
pub const HARDWARE_SUPPORT_VOLUME: u32 = 0x1;

/// A capture endpoint's current level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointVolume {
    pub endpoint_id: String,
    pub friendly_name: String,
    /// 0.0..=1.0, the value the Windows slider shows.
    pub scalar: f32,
    pub level_db: f32,
    pub min_db: f32,
    pub max_db: f32,
    pub increment_db: f32,
    pub hardware_support: u32,
}

impl EndpointVolume {
    pub fn supports_volume(&self) -> bool {
        self.hardware_support & HARDWARE_SUPPORT_VOLUME != 0
    }

    /// How many dB are actually left to gain by going to 100%.
    ///
    /// This is the number that decides whether the boost is worth offering.
    pub fn headroom_db(&self) -> f32 {
        self.max_db - self.level_db
    }
}

/// What was saved before the level was raised, so it can be put back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestorePoint {
    pub endpoint_id: String,
    pub friendly_name: String,
    pub previous_scalar: f32,
    pub previous_level_db: f32,
    pub applied_scalar: f32,
    /// Unix milliseconds. Stored rather than derived so a clock change cannot
    /// silently expire a pending restore.
    pub applied_at_ms: u64,
    pub pid: u32,
}

/// The outcome of evaluating a pending restore.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreDecision {
    /// Nothing was pending.
    Nothing,
    /// Put the endpoint back to this scalar, then delete the restore point.
    Restore(f32),
    /// The level no longer matches what we applied: the user moved it
    /// themselves. Delete the restore point and change nothing — stomping a
    /// deliberate user choice is worse than leaving the boost in place.
    UserChangedIt,
    /// The saved endpoint is not the current one (device unplugged, or
    /// another default). KEEP the restore point so it still applies when the
    /// device comes back.
    EndpointAbsent,
    /// Too old to be trusted. Delete it.
    Expired,
}

/// Restore points older than this are dropped rather than applied: after a
/// month, "the value before the boost" describes a machine that no longer
/// exists.
pub const RESTORE_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// How far the current level may drift from what we applied before we
/// conclude the user moved it. The Windows slider steps in whole percents.
const USER_CHANGE_EPSILON: f32 = 0.01;

/// Pure decision function — no COM, no I/O, fully unit-testable.
pub fn decide_restore(
    saved: Option<&RestorePoint>,
    current: Option<&EndpointVolume>,
    now_ms: u64,
) -> RestoreDecision {
    let Some(saved) = saved else {
        return RestoreDecision::Nothing;
    };
    let Some(current) = current else {
        return RestoreDecision::EndpointAbsent;
    };
    if current.endpoint_id != saved.endpoint_id {
        return RestoreDecision::EndpointAbsent;
    }
    // Age is checked AFTER identity: an expired restore point for a device
    // that is not even present should not be reported as expired, it should
    // be reported as absent — the caller keeps it in one case and deletes it
    // in the other.
    if now_ms.saturating_sub(saved.applied_at_ms) > RESTORE_MAX_AGE_MS {
        return RestoreDecision::Expired;
    }
    if (current.scalar - saved.applied_scalar).abs() > USER_CHANGE_EPSILON {
        return RestoreDecision::UserChangedIt;
    }
    RestoreDecision::Restore(saved.previous_scalar)
}

/// Write the restore point durably before the endpoint is touched.
///
/// Temp file, fsync, atomic rename: a crash mid-write must not leave a
/// truncated file, because a truncated restore point is an unrestorable one.
pub fn save_restore_point(path: &Path, point: &RestorePoint) -> Result<(), AudioError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AudioError::new(format!("cannot create {}: {e}", parent.display())))?;
    }
    let json = serde_json::to_string_pretty(point)
        .map_err(|e| AudioError::new(format!("cannot serialize restore point: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| AudioError::new(format!("cannot write {}: {e}", tmp.display())))?;
        f.write_all(json.as_bytes())
            .map_err(|e| AudioError::new(format!("cannot write {}: {e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| AudioError::new(format!("cannot flush {}: {e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| AudioError::new(format!("cannot move into {}: {e}", path.display())))?;
    Ok(())
}

pub fn load_restore_point(path: &Path) -> Option<RestorePoint> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn clear_restore_point(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(id: &str, scalar: f32) -> EndpointVolume {
        EndpointVolume {
            endpoint_id: id.to_string(),
            friendly_name: "Microphone".to_string(),
            scalar,
            level_db: -1.89,
            min_db: -74.0,
            max_db: 0.0,
            increment_db: 1.0,
            hardware_support: HARDWARE_SUPPORT_VOLUME,
        }
    }

    fn point(id: &str, previous: f32, applied: f32, at: u64) -> RestorePoint {
        RestorePoint {
            endpoint_id: id.to_string(),
            friendly_name: "Microphone".to_string(),
            previous_scalar: previous,
            previous_level_db: -1.89,
            applied_scalar: applied,
            applied_at_ms: at,
            pid: 1234,
        }
    }

    #[test]
    fn nothing_pending_restores_nothing() {
        assert_eq!(
            decide_restore(None, Some(&endpoint("a", 1.0)), 0),
            RestoreDecision::Nothing
        );
    }

    #[test]
    fn normal_case_restores_the_saved_value() {
        let p = point("a", 0.882, 1.0, 1_000);
        assert_eq!(
            decide_restore(Some(&p), Some(&endpoint("a", 1.0)), 2_000),
            RestoreDecision::Restore(0.882)
        );
    }

    /// The rule that keeps this from being obnoxious: if the level is not what
    /// we left it at, someone moved it on purpose.
    #[test]
    fn a_user_change_is_not_stomped() {
        let p = point("a", 0.882, 1.0, 1_000);
        assert_eq!(
            decide_restore(Some(&p), Some(&endpoint("a", 0.5)), 2_000),
            RestoreDecision::UserChangedIt
        );
    }

    #[test]
    fn tiny_drift_is_not_a_user_change() {
        let p = point("a", 0.882, 1.0, 1_000);
        assert_eq!(
            decide_restore(Some(&p), Some(&endpoint("a", 0.995)), 2_000),
            RestoreDecision::Restore(0.882)
        );
    }

    /// Unplugged headset: keep the restore point, do not silently forget it.
    #[test]
    fn absent_endpoint_keeps_the_restore_point() {
        let p = point("a", 0.882, 1.0, 1_000);
        assert_eq!(
            decide_restore(Some(&p), None, 2_000),
            RestoreDecision::EndpointAbsent
        );
        assert_eq!(
            decide_restore(Some(&p), Some(&endpoint("other", 1.0)), 2_000),
            RestoreDecision::EndpointAbsent
        );
    }

    #[test]
    fn stale_restore_points_expire() {
        let p = point("a", 0.882, 1.0, 0);
        assert_eq!(
            decide_restore(Some(&p), Some(&endpoint("a", 1.0)), RESTORE_MAX_AGE_MS + 1),
            RestoreDecision::Expired
        );
    }

    /// An absent device must win over expiry: the two outcomes lead to
    /// opposite actions (keep the file vs delete it).
    #[test]
    fn absence_outranks_expiry() {
        let p = point("a", 0.882, 1.0, 0);
        assert_eq!(
            decide_restore(Some(&p), None, RESTORE_MAX_AGE_MS + 1),
            RestoreDecision::EndpointAbsent
        );
    }

    #[test]
    fn restore_point_survives_a_round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("munrel-endpoint-vol-{}", std::process::id()));
        let path = dir.join("mic-volume-restore.json");
        let p = point("endpoint-1", 0.882, 1.0, 42);
        save_restore_point(&path, &p).expect("save");
        assert_eq!(load_restore_point(&path), Some(p));
        clear_restore_point(&path);
        assert_eq!(load_restore_point(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headroom_reports_what_is_actually_left() {
        // 88.2% of a -74..0 dB range leaves 1.89 dB of headroom.
        let e = endpoint("a", 0.882);
        assert!((e.headroom_db() - 1.89).abs() < 0.001);
        assert!(e.supports_volume());
    }
}
