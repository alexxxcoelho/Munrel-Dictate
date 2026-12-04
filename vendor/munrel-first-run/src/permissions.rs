// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The permission buttons of the onboarding steps, on `munrel-permissions`.
//! Every function here may block (the microphone prompt waits up to 30 s):
//! the host calls them on a worker thread and shows the result on the UI one.

use munrel_permissions::{self as sys, MicrophonePermission, Permission};

use crate::i18n::tr;

/// What the window shows after a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Granted {
    pub microphone: bool,
    pub accessibility: bool,
}

/// Re-reads both permissions. Never prompts.
pub fn probe() -> Granted {
    Granted {
        microphone: sys::microphone_status() == MicrophonePermission::Granted,
        accessibility: sys::accessibility_trusted(),
    }
}

/// The outcome of a request button: the permission now, and whether its
/// settings pane had to be opened (`Err` = it could not be).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requested {
    pub granted: bool,
    pub settings: Result<bool, String>,
}

impl Requested {
    /// The notice line ("" = nothing to say), in the interface language.
    pub fn notice(&self) -> String {
        match &self.settings {
            Err(e) => tr!("Réglages Système non ouverts : {}", e),
            Ok(_) => String::new(),
        }
    }
}

/// After a prompt: open the settings pane only when still not granted.
pub fn settle(granted: bool, open: impl FnOnce() -> Result<bool, String>) -> Requested {
    Requested {
        granted,
        settings: if granted { Ok(false) } else { open() },
    }
}

/// « Autoriser l'accès » (microphone): the system prompt while undecided,
/// the settings pane otherwise.
pub fn request_microphone() -> Requested {
    let granted = sys::request_microphone() == MicrophonePermission::Granted;
    settle(granted, || sys::open_settings(Permission::Microphone))
}

/// « Ouvrir les réglages d'Accessibilité »: the prompt while not trusted, and
/// the pane every time — the button says it opens the settings, so it does,
/// even once granted (to check or remove the entry). Poll [`probe`] afterwards.
pub fn request_accessibility() -> Requested {
    let granted = sys::request_accessibility() || sys::accessibility_trusted();
    Requested {
        granted,
        settings: sys::open_settings(Permission::Accessibility),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_opens_only_when_still_refused() {
        let opened = std::cell::Cell::new(false);
        let ok = settle(true, || {
            opened.set(true);
            Ok(true)
        });
        assert_eq!(
            ok,
            Requested {
                granted: true,
                settings: Ok(false)
            }
        );
        assert!(!opened.get());
        let refused = settle(false, || Ok(true));
        assert_eq!(refused.settings, Ok(true));
        assert_eq!(refused.notice(), "");
    }

    #[test]
    fn a_pane_that_cannot_open_is_said() {
        let failed = settle(false, || Err("no handler".into()));
        assert!(failed.notice().contains("no handler"));
    }
}
