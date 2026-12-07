// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-permissions — the system permissions a dictation app needs
//!
//! * the **microphone** (macOS TCC consent: granted, pending or denied);
//! * **Accessibility** (macOS: required to paste the text into the active app
//!   and to listen to a global shortcut);
//! * the **System Settings / Windows Settings pane** of each permission
//!   ([`settings_url`], [`open_settings`]), notifications included.
//!
//! Checks never prompt. Prompts ([`request_microphone`],
//! [`request_accessibility`]) are separate calls, and the microphone one is
//! blocking: run it off the UI thread.
//!
//! Without the `direct-distribution` feature (a store build) Accessibility is
//! neither linked nor offered: the check answers `false` and the prompt and
//! its settings link are no-ops.
//!
//! Windows and Linux have no per-app consent an app could query for these:
//! the microphone answers granted (Windows' own privacy switch shows up as a
//! device error when the capture opens) and synthetic keystrokes need no grant.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod macos;

/// A permission whose settings pane the app can open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Microphone,
    Accessibility,
    Notifications,
}

/// Microphone state, keeping pending (the system dialog can still unlock it)
/// apart from denied (only the system settings can).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MicrophonePermission {
    Granted,
    Pending,
    Denied,
}

/// How long [`request_microphone`] waits for the user: 120 × 250 ms.
pub const MICROPHONE_POLL_ATTEMPTS: usize = 120;
pub const MICROPHONE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// `AVAuthorizationStatus` → tri-state: 3 Authorized, 1 Restricted / 2 Denied,
/// 0 NotDetermined (and anything unknown) pending.
pub fn microphone_from_av_status(status: i64) -> MicrophonePermission {
    match status {
        3 => MicrophonePermission::Granted,
        1 | 2 => MicrophonePermission::Denied,
        _ => MicrophonePermission::Pending,
    }
}

/// Keep polling only while pending and under the attempt budget.
pub fn should_poll_microphone(status: MicrophonePermission, completed_attempts: usize) -> bool {
    status == MicrophonePermission::Pending && completed_attempts < MICROPHONE_POLL_ATTEMPTS
}

/// Error slug a recording entry point returns for a blocked state
/// (`microphone_permission_pending` / `_denied`), `None` when allowed.
pub fn microphone_gate_error(status: MicrophonePermission) -> Option<&'static str> {
    match status {
        MicrophonePermission::Granted => None,
        MicrophonePermission::Pending => Some("microphone_permission_pending"),
        MicrophonePermission::Denied => Some("microphone_permission_denied"),
    }
}

/// Current microphone permission. Never prompts.
pub fn microphone_status() -> MicrophonePermission {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        microphone_from_av_status(macos::av_microphone_status())
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        MicrophonePermission::Granted
    }
}

/// Show the microphone dialog when not determined yet, then wait (polling,
/// at most 30 s) for the user's answer. **Blocking**: call it from a worker
/// thread, never from the UI thread. Already granted / denied answers
/// immediately — macOS/iOS never prompts again after a denial; offer
/// [`open_settings`] instead.
pub fn request_microphone() -> MicrophonePermission {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let current = microphone_status();
        if current != MicrophonePermission::Pending {
            return current;
        }
        macos::request_av_microphone();
        let mut attempts = 0;
        let mut status = microphone_status();
        while should_poll_microphone(status, attempts) {
            std::thread::sleep(MICROPHONE_POLL_INTERVAL);
            attempts += 1;
            status = microphone_status();
        }
        tracing::info!(
            ?status,
            attempts,
            "[permissions] microphone request resolved"
        );
        status
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        MicrophonePermission::Granted
    }
}

/// Is the process trusted for Accessibility? Never prompts.
pub fn accessibility_trusted() -> bool {
    #[cfg(all(target_os = "macos", feature = "direct-distribution"))]
    {
        macos::ax_trusted()
    }
    #[cfg(all(target_os = "macos", not(feature = "direct-distribution")))]
    {
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        // No equivalent consent: synthetic keystrokes need no OS grant.
        true
    }
}

/// Show the native Accessibility prompt (it also opens System Settings →
/// Accessibility). Returns the immediate trust; poll
/// [`accessibility_trusted`] afterwards (once a second is enough).
pub fn request_accessibility() -> bool {
    #[cfg(all(target_os = "macos", feature = "direct-distribution"))]
    {
        macos::ax_trusted() || macos::ax_request()
    }
    #[cfg(all(target_os = "macos", not(feature = "direct-distribution")))]
    {
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// The operating systems that have a settings pane per permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsOs {
    MacOs,
    Windows,
    Other,
}

impl SettingsOs {
    /// The system this build runs on.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            SettingsOs::MacOs
        } else if cfg!(target_os = "windows") {
            SettingsOs::Windows
        } else {
            SettingsOs::Other
        }
    }
}

/// The settings deep link of a permission on `os`, `None` where there is
/// none. `direct` = Accessibility is part of this build (`direct-distribution`).
pub fn settings_url_for(
    os: SettingsOs,
    permission: Permission,
    direct: bool,
) -> Option<&'static str> {
    match (os, permission) {
        (SettingsOs::MacOs, Permission::Microphone) => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        }
        (SettingsOs::MacOs, Permission::Accessibility) if direct => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        }
        (SettingsOs::MacOs, Permission::Notifications) => {
            Some("x-apple.systempreferences:com.apple.Notifications-Settings.extension")
        }
        (SettingsOs::Windows, Permission::Microphone) => Some("ms-settings:privacy-microphone"),
        (SettingsOs::Windows, Permission::Notifications) => Some("ms-settings:notifications"),
        // Windows has no Accessibility consent to grant.
        _ => None,
    }
}

/// The settings deep link of a permission on this system and build.
pub fn settings_url(permission: Permission) -> Option<&'static str> {
    settings_url_for(
        SettingsOs::current(),
        permission,
        cfg!(feature = "direct-distribution"),
    )
}

/// Whether the user has something to do in the system settings for this
/// permission on `os` (an Accessibility step is pointless on Windows).
pub fn needs_user_grant(os: SettingsOs, permission: Permission, direct: bool) -> bool {
    match permission {
        Permission::Accessibility => os == SettingsOs::MacOs && direct,
        Permission::Microphone => os == SettingsOs::MacOs,
        Permission::Notifications => os != SettingsOs::Other,
    }
}

/// Open the permission's settings pane. `Ok(false)` when this system has no
/// such pane (nothing opened).
pub fn open_settings(permission: Permission) -> Result<bool, String> {
    #[cfg(target_os = "ios")]
    {
        match permission {
            Permission::Microphone | Permission::Notifications => macos::open_ios_app_settings(),
            Permission::Accessibility => Ok(false),
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = permission;
        Ok(false)
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        match settings_url(permission) {
            Some(url) => open::that_detached(url)
                .map(|()| true)
                .map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_gate_distinguishes_pending_from_denied() {
        assert_eq!(microphone_gate_error(MicrophonePermission::Granted), None);
        assert_eq!(
            microphone_gate_error(MicrophonePermission::Pending),
            Some("microphone_permission_pending")
        );
        assert_eq!(
            microphone_gate_error(MicrophonePermission::Denied),
            Some("microphone_permission_denied")
        );
    }

    #[test]
    fn microphone_status_serializes_as_slugs() {
        assert_eq!(
            serde_json::to_string(&MicrophonePermission::Pending).unwrap(),
            "\"pending\""
        );
        assert_eq!(
            serde_json::to_string(&MicrophonePermission::Denied).unwrap(),
            "\"denied\""
        );
        assert_eq!(
            serde_json::to_string(&MicrophonePermission::Granted).unwrap(),
            "\"granted\""
        );
    }

    #[test]
    fn av_status_mapping() {
        assert_eq!(microphone_from_av_status(0), MicrophonePermission::Pending);
        assert_eq!(microphone_from_av_status(1), MicrophonePermission::Denied);
        assert_eq!(microphone_from_av_status(2), MicrophonePermission::Denied);
        assert_eq!(microphone_from_av_status(3), MicrophonePermission::Granted);
        assert_eq!(microphone_from_av_status(42), MicrophonePermission::Pending);
    }

    #[test]
    fn microphone_polling_is_bounded_and_pending_only() {
        assert!(should_poll_microphone(MicrophonePermission::Pending, 0));
        assert!(!should_poll_microphone(
            MicrophonePermission::Pending,
            MICROPHONE_POLL_ATTEMPTS
        ));
        assert!(!should_poll_microphone(MicrophonePermission::Denied, 0));
        assert!(!should_poll_microphone(MicrophonePermission::Granted, 0));
    }

    #[test]
    fn macos_settings_links() {
        let mac = SettingsOs::MacOs;
        assert_eq!(
            settings_url_for(mac, Permission::Microphone, true),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        );
        assert_eq!(
            settings_url_for(mac, Permission::Accessibility, true),
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        );
        // A store build does not offer Accessibility at all.
        assert_eq!(
            settings_url_for(mac, Permission::Accessibility, false),
            None
        );
        assert!(settings_url_for(mac, Permission::Notifications, false).is_some());
    }

    #[test]
    fn windows_settings_links() {
        let win = SettingsOs::Windows;
        assert_eq!(
            settings_url_for(win, Permission::Microphone, true),
            Some("ms-settings:privacy-microphone")
        );
        assert_eq!(
            settings_url_for(win, Permission::Notifications, true),
            Some("ms-settings:notifications")
        );
        assert_eq!(settings_url_for(win, Permission::Accessibility, true), None);
        assert_eq!(
            settings_url_for(SettingsOs::Other, Permission::Microphone, true),
            None
        );
    }

    #[test]
    fn only_macos_asks_for_accessibility_and_microphone() {
        assert!(needs_user_grant(
            SettingsOs::MacOs,
            Permission::Accessibility,
            true
        ));
        assert!(!needs_user_grant(
            SettingsOs::MacOs,
            Permission::Accessibility,
            false
        ));
        assert!(!needs_user_grant(
            SettingsOs::Windows,
            Permission::Accessibility,
            true
        ));
        assert!(needs_user_grant(
            SettingsOs::MacOs,
            Permission::Microphone,
            true
        ));
        assert!(!needs_user_grant(
            SettingsOs::Windows,
            Permission::Microphone,
            true
        ));
    }

    #[test]
    fn this_build_link_matches_the_table() {
        for p in [
            Permission::Microphone,
            Permission::Accessibility,
            Permission::Notifications,
        ] {
            assert_eq!(
                settings_url(p),
                settings_url_for(
                    SettingsOs::current(),
                    p,
                    cfg!(feature = "direct-distribution")
                )
            );
        }
    }
}
