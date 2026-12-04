// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The values the onboarding window reads and writes, behind a trait each app
//! implements on its own storage.
//!
//! The window speaks in settings keys (`echo.language_ui`, `echo.hotkey`…:
//! stored identifiers, kept as they are). It asks `OnboardingConfig.get(key)`,
//! which the host answers from a [`ConfigCache`] filled off the UI thread by
//! [`load`], and writes every change at once with `OnboardingConfig.set`,
//! which the host sends to [`write`] on a worker. Buttons send
//! `OnboardingConfig.action(id, arg)`, parsed by [`Action::parse`].

use std::collections::HashMap;

use crate::i18n::tr;

/// Keys of the values the window shows.
pub mod keys {
    pub const LANGUAGE_UI: &str = "echo.language_ui";
    pub const DICTATION_LANGUAGE: &str = "echo.default_language";
    pub const HOTKEY: &str = "echo.hotkey";
    pub const CONTEXT: &str = "echo.transcription_context_enabled";
    pub const AUTO_COPY: &str = "echo.auto_copy_to_clipboard";
    pub const AUTO_PASTE: &str = "echo.auto_paste";
    pub const SPEECH_FEEDBACK: &str = "echo.tts_automatic_feedback_enabled";
    pub const ANALYTICS_OPTED_OUT: &str = "echo.analytics_opted_out";
    pub const ONBOARDING_COMPLETED: &str = "echo.onboarding_completed";
    pub const INPUT_DEVICE: &str = "echo.default_audio_device";
    pub const OUTPUT_DEVICE: &str = "echo.default_audio_output_device";
    pub const ACTIVE_MODEL: &str = "echo.active_model_id";

    /// Every key the window reads (loaded together).
    pub const WINDOW: &[&str] = &[
        LANGUAGE_UI,
        DICTATION_LANGUAGE,
        HOTKEY,
        CONTEXT,
        AUTO_COPY,
        AUTO_PASTE,
        SPEECH_FEEDBACK,
        ANALYTICS_OPTED_OUT,
        ONBOARDING_COMPLETED,
        // The microphone the test records from and the select shows.
        INPUT_DEVICE,
    ];

    /// Keys whose write is checked and applied at once (the recording
    /// shortcut: grammar, one owner per chord, re-armed).
    pub const CHECKED: &[&str] = &[HOTKEY];
}

/// An app's storage for the onboarding values. Calls may block: the host runs
/// them on a worker thread.
pub trait OnboardingSettings: Send + Sync {
    /// The stored value, `None` when nothing is stored (the window then shows
    /// its default).
    fn get(&self, key: &str) -> Option<String>;
    /// Stores a value.
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    /// Stores a value of [`keys::CHECKED`]: refused when invalid or taken,
    /// applied at once when accepted. Defaults to [`OnboardingSettings::set`].
    fn set_checked(&self, key: &str, value: &str) -> Result<(), String> {
        self.set(key, value)
    }
}

/// Reads `keys` from the storage (worker thread).
pub fn load(settings: &dyn OnboardingSettings, keys: &[&str]) -> Vec<(String, Option<String>)> {
    keys.iter()
        .map(|k| (k.to_string(), settings.get(k)))
        .collect()
}

/// The outcome of one write, for the window's notice line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Saved,
    /// A checked key was refused: the window must show the stored value again.
    Refused(String),
    /// The storage failed.
    Failed {
        key: String,
        error: String,
    },
}

impl WriteOutcome {
    /// The notice line ("" = clear it), in the interface language.
    pub fn notice(&self) -> String {
        match self {
            WriteOutcome::Saved => String::new(),
            WriteOutcome::Refused(e) => tr!("Raccourci refusé : {}", e),
            WriteOutcome::Failed { key, error } => {
                tr!("Réglage non enregistré ({}) : {}", key, error)
            }
        }
    }
}

/// Writes one value (worker thread), through the checked path when the key is.
pub fn write(settings: &dyn OnboardingSettings, key: &str, value: &str) -> WriteOutcome {
    if keys::CHECKED.contains(&key) {
        match settings.set_checked(key, value) {
            Ok(()) => WriteOutcome::Saved,
            Err(e) => WriteOutcome::Refused(e),
        }
    } else {
        match settings.set(key, value) {
            Ok(()) => WriteOutcome::Saved,
            Err(e) => WriteOutcome::Failed {
                key: key.to_string(),
                error: e,
            },
        }
    }
}

/// The values the window reads, on the UI thread.
#[derive(Clone, Debug, Default)]
pub struct ConfigCache {
    values: HashMap<String, String>,
    loaded: bool,
}

impl ConfigCache {
    /// Replaces the loaded keys (a `None` removes the key).
    pub fn apply(&mut self, values: Vec<(String, Option<String>)>) {
        for (k, v) in values {
            match v {
                Some(v) => self.values.insert(k, v),
                None => self.values.remove(&k),
            };
        }
        self.loaded = true;
    }

    pub fn loaded(&self) -> bool {
        self.loaded
    }

    /// The value for `OnboardingConfig.get` (`""` when nothing is stored).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// A change the window made: visible to its bindings before the write ends.
    pub fn insert(&mut self, key: &str, value: &str) {
        self.values.insert(key.to_string(), value.to_string());
    }

    /// The stored recording shortcut as the window's key caps.
    pub fn hotkey_keys(&self) -> Option<Vec<String>> {
        self.get(keys::HOTKEY)
            .map(split_keys)
            .filter(|k| !k.is_empty())
    }
}

/// `Cmd+Shift+K` → `["Cmd", "Shift", "K"]`.
pub fn split_keys(chord: &str) -> Vec<String> {
    chord
        .split('+')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect()
}

/// The window's key caps → the stored spelling (`Cmd+Shift+K`).
pub fn join_keys(keys: &[String]) -> String {
    keys.join("+")
}

/// A button of the window (`OnboardingConfig.action(id, arg)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// « Commencer »: the onboarding is done.
    Finish,
    /// « Autoriser l'accès » (microphone): the prompt, else its settings pane.
    RequestMicrophone,
    /// « Vérifier à nouveau les autorisations ».
    RefreshPermissions,
    /// « Ouvrir les réglages d'Accessibilité »: the prompt, else the pane.
    OpenAccessibility,
    /// Re-check Accessibility (also polled).
    CheckAccessibility,
    /// Anything else belongs to the host app (`keychain.check`, its tour…).
    Host { id: String, arg: String },
}

impl Action {
    pub fn parse(id: &str, arg: &str) -> Action {
        match id {
            "finish" => Action::Finish,
            "mic.request" => Action::RequestMicrophone,
            "permissions.refresh" => Action::RefreshPermissions,
            "accessibility.open" => Action::OpenAccessibility,
            "accessibility.check" => Action::CheckAccessibility,
            _ => Action::Host {
                id: id.to_string(),
                arg: arg.to_string(),
            },
        }
    }
}

/// Storage in memory: tests, demos, or an app that keeps nothing.
#[derive(Default)]
pub struct MemorySettings {
    values: std::sync::Mutex<HashMap<String, String>>,
    /// Values `set_checked` refuses (tests).
    pub refuse: Vec<String>,
}

impl MemorySettings {
    pub fn with(values: &[(&str, &str)]) -> Self {
        MemorySettings {
            values: std::sync::Mutex::new(
                values
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            refuse: Vec::new(),
        }
    }
}

impl OnboardingSettings for MemorySettings {
    fn get(&self, key: &str) -> Option<String> {
        self.values.lock().ok()?.get(key).cloned()
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let mut values = self.values.lock().map_err(|_| "poisoned".to_string())?;
        values.insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn set_checked(&self, key: &str, value: &str) -> Result<(), String> {
        if self.refuse.iter().any(|v| v == value) {
            return Err(format!("{value} is taken"));
        }
        self.set(key, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_fills_the_cache_and_missing_keys_stay_empty() {
        let store =
            MemorySettings::with(&[(keys::LANGUAGE_UI, "fr"), (keys::HOTKEY, "Cmd+Shift+K")]);
        let mut cache = ConfigCache::default();
        assert!(!cache.loaded());
        cache.apply(load(&store, keys::WINDOW));
        assert!(cache.loaded());
        assert_eq!(cache.get(keys::LANGUAGE_UI), Some("fr"));
        assert_eq!(cache.get(keys::AUTO_PASTE), None);
        assert_eq!(
            cache.hotkey_keys(),
            Some(vec!["Cmd".into(), "Shift".into(), "K".into()])
        );
    }

    #[test]
    fn a_reload_forgets_values_that_were_removed() {
        let mut cache = ConfigCache::default();
        cache.insert(keys::AUTO_PASTE, "true");
        cache.apply(vec![(keys::AUTO_PASTE.to_string(), None)]);
        assert_eq!(cache.get(keys::AUTO_PASTE), None);
    }

    #[test]
    fn writes_go_through_the_checked_path_for_the_shortcut() {
        let mut store = MemorySettings::default();
        store.refuse = vec!["Cmd+Q".into()];
        assert_eq!(write(&store, keys::AUTO_PASTE, "true"), WriteOutcome::Saved);
        assert_eq!(store.get(keys::AUTO_PASTE).as_deref(), Some("true"));
        assert_eq!(
            write(&store, keys::HOTKEY, "Cmd+Q"),
            WriteOutcome::Refused("Cmd+Q is taken".into())
        );
        assert_eq!(store.get(keys::HOTKEY), None);
        assert_eq!(
            write(&store, keys::HOTKEY, "Ctrl+Space"),
            WriteOutcome::Saved
        );
        assert_eq!(store.get(keys::HOTKEY).as_deref(), Some("Ctrl+Space"));
    }

    #[test]
    fn notices_say_what_failed() {
        assert_eq!(WriteOutcome::Saved.notice(), "");
        assert!(WriteOutcome::Refused("taken".into())
            .notice()
            .contains("taken"));
        let failed = WriteOutcome::Failed {
            key: "k".into(),
            error: "disk".into(),
        }
        .notice();
        assert!(failed.contains('k') && failed.contains("disk"));
    }

    #[test]
    fn keys_round_trip() {
        let keys = split_keys(" Cmd + Shift +K ");
        assert_eq!(keys, vec!["Cmd", "Shift", "K"]);
        assert_eq!(join_keys(&keys), "Cmd+Shift+K");
        assert!(split_keys("").is_empty());
    }

    #[test]
    fn actions_are_parsed_and_unknown_ones_go_to_the_host() {
        assert_eq!(Action::parse("finish", ""), Action::Finish);
        assert_eq!(Action::parse("mic.request", ""), Action::RequestMicrophone);
        assert_eq!(
            Action::parse("permissions.refresh", ""),
            Action::RefreshPermissions
        );
        assert_eq!(
            Action::parse("accessibility.open", ""),
            Action::OpenAccessibility
        );
        assert_eq!(
            Action::parse("accessibility.check", ""),
            Action::CheckAccessibility
        );
        assert_eq!(
            Action::parse("tutorial.seen", "work.new"),
            Action::Host {
                id: "tutorial.seen".into(),
                arg: "work.new".into()
            }
        );
    }
}
