// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Idle detection — seconds since the user's last keyboard/mouse input.
//!
//! A second global tap would fight the app's hotkey listener, so this polls
//! the OS instead:
//! - macOS: `CGEventSourceSecondsSinceLastEventType(CombinedSessionState,
//!   AnyInputEventType)` — no Accessibility / Input Monitoring prompt;
//! - Windows: `GetLastInputInfo` against `GetTickCount`;
//! - elsewhere: `None` (idle pause disabled).

/// Monotonic counters of meaningful input (click, typing, scroll). Pointer
/// motion is absent on macOS. Windows supplies its combined last-input stamp.
/// No global event tap is installed.
pub fn activity_counters() -> Option<[u32; 5]> {
    #[cfg(target_os = "macos")]
    {
        Some(imp::activity_counters())
    }
    #[cfg(target_os = "windows")]
    {
        imp::activity_counters()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Seconds since the last user input, or `None` when the platform cannot say.
pub fn seconds_since_last_input() -> Option<f64> {
    imp::seconds_since_last_input()
}

#[cfg(target_os = "macos")]
mod imp {
    /// `kCGEventSourceStateCombinedSessionState`.
    const COMBINED_SESSION_STATE: i32 = 0;
    /// `kCGAnyInputEventType` (`~0`).
    const ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
        fn CGEventSourceCounterForEventType(state_id: i32, event_type: u32) -> u32;
    }

    pub fn activity_counters() -> [u32; 5] {
        // Left/right/other mouse down, key down and scroll wheel.
        [1, 3, 25, 10, 22]
            .map(|kind| unsafe { CGEventSourceCounterForEventType(COMBINED_SESSION_STATE, kind) })
    }

    pub fn seconds_since_last_input() -> Option<f64> {
        // SAFETY: pure query, no pointers.
        let secs = unsafe {
            CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT_TYPE)
        };
        (secs.is_finite() && secs >= 0.0).then_some(secs)
    }
}

#[cfg(target_os = "windows")]
mod imp {
    #[repr(C)]
    struct LastInputInfo {
        cb_size: u32,
        dw_time: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
    }

    pub fn activity_counters() -> Option<[u32; 5]> {
        let mut info = LastInputInfo {
            cb_size: std::mem::size_of::<LastInputInfo>() as u32,
            dw_time: 0,
        };
        (unsafe { GetLastInputInfo(&mut info) } != 0).then_some([info.dw_time, 0, 0, 0, 0])
    }

    pub fn seconds_since_last_input() -> Option<f64> {
        let mut info = LastInputInfo {
            cb_size: std::mem::size_of::<LastInputInfo>() as u32,
            dw_time: 0,
        };
        // SAFETY: `info` is a valid, correctly sized LASTINPUTINFO.
        let ok = unsafe { GetLastInputInfo(&mut info) };
        if ok == 0 {
            return None;
        }
        // Both are 32-bit millisecond tick counts; wrapping_sub survives the
        // 49.7-day rollover.
        let now = unsafe { GetTickCount() };
        Some(now.wrapping_sub(info.dw_time) as f64 / 1000.0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    pub fn seconds_since_last_input() -> Option<f64> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn value_is_sane_when_available() {
        if let Some(secs) = super::seconds_since_last_input() {
            assert!(secs.is_finite() && secs >= 0.0);
        }
    }
}
