// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Local IPC bridge between the Munrel Dictate app and its iOS extensions
//! (Custom Keyboard + Action Button / Shortcuts App Intents) through the
//! shared App Group container (`group.ch.munrel.dictate`).

use std::fs;
use std::path::PathBuf;
#[cfg(target_os = "ios")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[cfg(target_os = "ios")]
const APP_GROUP_ID: &str = "group.ch.munrel.dictate";
const COMMAND_FILE: &str = "pending-command.json";
const STATE_FILE: &str = "shared-state.json";
/// Ignore stale commands older than 30 seconds (e.g. left over from a killed run).
const MAX_COMMAND_AGE_MS: i64 = 30_000;

/// Pending command delivered via Darwin notifications (`0` = none, `1` = toggle,
/// `2` = start, `3` = stop). Works in both unsigned Simulator and signed iOS.
static DARWIN_CMD: AtomicU8 = AtomicU8::new(0);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCommand {
    pub action: String,
    pub source: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentItem {
    pub id: String,
    pub preview: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInsert {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SharedState {
    phase: String,
    phase_label: String,
    latest_text: String,
    pending_insert: Option<PendingInsert>,
    recent: Vec<RecentItem>,
    updated_at_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(target_os = "ios")]
fn container_dir() -> Option<PathBuf> {
    static CACHED: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            use objc2_foundation::{NSFileManager, NSString};

            let manager = NSFileManager::defaultManager();
            let group_id = NSString::from_str(APP_GROUP_ID);
            let url = manager.containerURLForSecurityApplicationGroupIdentifier(&group_id)?;
            let path = url.path()?;
            Some(PathBuf::from(path.to_string()))
        })
        .clone()
}

#[cfg(target_os = "android")]
fn container_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join("bridge");
    let _ = fs::create_dir_all(&dir);
    Some(dir)
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn container_dir() -> Option<PathBuf> {
    None
}

/// Register CoreFoundation Darwin notification observers so the Action Button
/// and Keyboard extensions can trigger dictation immediately across processes
/// without requiring App Group entitlements (works in Simulator and on device).
pub fn install_darwin_observer() {
    #[cfg(target_os = "ios")]
    {
        use std::ffi::{c_char, c_void};
        use std::sync::Once;

        type CFNotificationCenterRef = *mut c_void;
        type CFStringRef = *const c_void;
        type CFDictionaryRef = *const c_void;
        type CFNotificationCallback = unsafe extern "C" fn(
            center: CFNotificationCenterRef,
            observer: *mut c_void,
            name: CFStringRef,
            object: *const c_void,
            user_info: CFDictionaryRef,
        );

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFNotificationCenterGetDarwinNotifyCenter() -> CFNotificationCenterRef;
            fn CFNotificationCenterAddObserver(
                center: CFNotificationCenterRef,
                observer: *const c_void,
                call_back: CFNotificationCallback,
                name: CFStringRef,
                object: *const c_void,
                suspension_behavior: isize,
            );
            fn CFStringCreateWithCString(
                alloc: *const c_void,
                c_str: *const c_char,
                encoding: u32,
            ) -> CFStringRef;
            fn CFRelease(cf: *const c_void);
        }

        const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
        const DELIVER_IMMEDIATELY: isize = 4;

        unsafe extern "C" fn on_toggle(
            _: CFNotificationCenterRef,
            _: *mut c_void,
            _: CFStringRef,
            _: *const c_void,
            _: CFDictionaryRef,
        ) {
            DARWIN_CMD.store(1, Ordering::SeqCst);
        }

        unsafe extern "C" fn on_start(
            _: CFNotificationCenterRef,
            _: *mut c_void,
            _: CFStringRef,
            _: *const c_void,
            _: CFDictionaryRef,
        ) {
            DARWIN_CMD.store(2, Ordering::SeqCst);
        }

        unsafe extern "C" fn on_stop(
            _: CFNotificationCenterRef,
            _: *mut c_void,
            _: CFStringRef,
            _: *const c_void,
            _: CFDictionaryRef,
        ) {
            DARWIN_CMD.store(3, Ordering::SeqCst);
        }

        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(|| unsafe {
            let center = CFNotificationCenterGetDarwinNotifyCenter();
            let pairs: &[(&[u8], CFNotificationCallback)] = &[
                (b"ch.munrel.dictate.cmd.toggle\0", on_toggle),
                (b"ch.munrel.dictate.cmd.start\0", on_start),
                (b"ch.munrel.dictate.cmd.stop\0", on_stop),
            ];
            for (name_bytes, cb) in pairs {
                let cf_name = CFStringCreateWithCString(
                    std::ptr::null(),
                    name_bytes.as_ptr().cast::<c_char>(),
                    K_CF_STRING_ENCODING_UTF8,
                );
                if !cf_name.is_null() {
                    CFNotificationCenterAddObserver(
                        center,
                        std::ptr::null(),
                        *cb,
                        cf_name,
                        std::ptr::null(),
                        DELIVER_IMMEDIATELY,
                    );
                    CFRelease(cf_name);
                }
            }
        });
    }
}

/// Read and remove any pending command written by the keyboard extension or
/// the Action Button App Intent.
pub fn take_pending_command() -> Option<PendingCommand> {
    let darwin = DARWIN_CMD.swap(0, Ordering::SeqCst);
    if darwin != 0 {
        // Clear any duplicate file command if App Group is also active.
        if let Some(dir) = container_dir() {
            let _ = fs::remove_file(dir.join(COMMAND_FILE));
        }
        let action = match darwin {
            1 => "toggle",
            2 => "start",
            3 => "stop",
            _ => return None,
        };
        return Some(PendingCommand {
            action: action.to_owned(),
            source: "action_button".to_owned(),
            timestamp_ms: now_ms(),
        });
    }

    let dir = container_dir()?;
    let path = dir.join(COMMAND_FILE);
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    let cmd: PendingCommand = serde_json::from_str(&raw).ok()?;
    if now_ms().saturating_sub(cmd.timestamp_ms) > MAX_COMMAND_AGE_MS {
        return None;
    }
    Some(cmd)
}

/// Publish the current dictation state, recent dictations, and optional
/// auto-insert text for the iOS keyboard extension.
pub fn publish_state(
    phase: &str,
    phase_label: &str,
    latest_text: &str,
    pending_insert: Option<PendingInsert>,
    recent: Vec<RecentItem>,
) {
    let Some(dir) = container_dir() else { return };
    let state = SharedState {
        phase: phase.to_owned(),
        phase_label: phase_label.to_owned(),
        latest_text: latest_text.to_owned(),
        pending_insert,
        recent,
        updated_at_ms: now_ms(),
    };
    if let Ok(json) = serde_json::to_vec(&state) {
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        let dst = dir.join(STATE_FILE);
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &dst);
        }
    }
}
