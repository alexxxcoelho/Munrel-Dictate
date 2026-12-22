// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The global shortcut, wired to the app's two actions.
//!
//! `munrel-shortcuts` owns the OS hook, the chord grammar, the toggle /
//! push-to-talk arbitration and the "one chord, one owner" ledger. This module
//! only maps the app's settings onto a [`Bindings`] value, translates refusals
//! into sentences the settings field can show, and keeps the pause key armed
//! while a take runs (outside a take it would steal the key from other apps).

use std::sync::OnceLock;

use munrel_shortcuts::{
    APP_STORE_DEFAULT_RECORD, ActivationMode, Bindings, ShortcutEngine, ShortcutError, Slot,
    validate,
};

pub use munrel_shortcuts::Action;

static ENGINE: OnceLock<ShortcutEngine> = OnceLock::new();

/// Bind the recording key and arm the hook. Idempotent. `on_action`
/// receives the engine's actions on its own thread (never the UI thread):
/// hop to the UI before touching Slint. `on_error` receives every failure the
/// user must see (a chord the OS refused, the hook that could not start), as a
/// French sentence, possibly later and from another thread.
pub fn start(
    on_action: impl Fn(Action) + Send + Sync + 'static,
    on_error: impl Fn(String) + Send + Sync + 'static,
) {
    if ENGINE.get().is_some() {
        return;
    }
    let Some(backend) = super::get() else { return };
    let binding = bindings(&backend.settings());
    let (engine, errors) = ShortcutEngine::start(binding, on_action);
    if let Some(message) = refusals(&errors) {
        on_error(message);
    }
    engine.on_hook_failure(move || {
        let trusted = munrel_shortcuts::accessibility_trusted();
        tracing::warn!(trusted, "global shortcut unavailable");
        on_error(hook_failure(trusted));
    });
    let _ = ENGINE.set(engine);
}

/// The sentence for a hook that could not start.
fn hook_failure(accessibility_trusted: bool) -> String {
    if accessibility_trusted {
        "Le raccourci global n'a pas pu être activé. Redémarrez Munrel Dictate ; en attendant, dictez avec le bouton.".into()
    } else {
        "Le raccourci global a besoin de l'autorisation Accessibilité : Réglages Système › Confidentialité et sécurité › Accessibilité › Munrel Dictate.".into()
    }
}

/// One sentence for every chord the engine refused, or `None`.
fn refusals(errors: &[(Slot, ShortcutError)]) -> Option<String> {
    let lines: Vec<String> = errors
        .iter()
        .map(|(slot, error)| {
            tracing::warn!(?slot, %error, "shortcut not bound");
            let which = match slot {
                Slot::Pause => "Raccourci de pause",
                Slot::ModeMenu => "Raccourci de preset",
                _ => "Raccourci de dictée",
            };
            format!("{which} : {}", sentence(error.clone()))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The app's two slots; every other Munrel slot is unbound here.
fn bindings(settings: &crate::core::settings::Settings) -> Bindings {
    Bindings {
        record: settings.hotkey.clone(),
        activation_mode: activation_mode(&settings.activation_mode),
        mode_menu: settings.ai_transform_hotkey.clone(),
        ask: String::new(),
        annotation: String::new(),
        snip: String::new(),
        dictation_last: String::new(),
        dictation_new: String::new(),
        converse: String::new(),
        pause: settings.pause_hotkey.clone(),
        modes: Vec::new(),
    }
}

fn activation_mode(value: &str) -> ActivationMode {
    match value {
        "push_to_talk" => ActivationMode::PushToTalk,
        _ => ActivationMode::Toggle,
    }
}

/// Re-arm everything after the settings changed. `Err` is what the user
/// must read (the chord was saved but the OS refused it).
pub fn reload() -> Result<(), String> {
    let (Some(engine), Some(backend)) = (ENGINE.get(), super::get()) else {
        return Ok(());
    };
    match refusals(&engine.apply_all(bindings(&backend.settings()))) {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// Validate a candidate recording chord before persisting it. `Err` is a sentence.
pub fn check(chord: &str) -> Result<(), String> {
    check_slot(&Slot::Record, chord)
}

/// Validate a candidate pause chord.
pub fn check_pause(chord: &str) -> Result<(), String> {
    check_slot(&Slot::Pause, chord)
}

/// Validate a candidate quick preset switcher chord (empty allowed to unbind).
pub fn check_preset_hotkey(chord: &str) -> Result<(), String> {
    if chord.trim().is_empty() {
        return Ok(());
    }
    check_slot(&Slot::ModeMenu, chord)
}

fn check_slot(slot: &Slot, chord: &str) -> Result<(), String> {
    let chord = chord.trim();
    if chord.is_empty() {
        return Err("Raccourci vide : choisissez une touche ou une combinaison.".into());
    }
    let result = match ENGINE.get() {
        Some(engine) => engine.check(slot, chord),
        None => validate(slot, chord),
    };
    result.map_err(sentence)
}

fn sentence(error: ShortcutError) -> String {
    match error {
        ShortcutError::Taken { .. } => "Ce raccourci est déjà utilisé par l'application.".into(),
        ShortcutError::Invalid(detail) => format!("Raccourci invalide ({detail})."),
        ShortcutError::Unavailable(detail) => {
            format!("Raccourci indisponible sur ce système ({detail}).")
        }
    }
}

/// Arm the pause key for the duration of a take.
pub fn arm_pause(armed: bool) {
    if let Some(engine) = ENGINE.get()
        && let Err(error) = engine.set_pause_armed(armed)
    {
        tracing::debug!(%error, "pause shortcut not armed");
    }
}

/// The hook stays up; unregister every chord (quit).
pub fn stop() {
    if let Some(engine) = ENGINE.get() {
        engine.stop();
    }
}

/// Default chord shown by "Réinitialiser".
pub const DEFAULT_HOTKEY: &str = APP_STORE_DEFAULT_RECORD;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_slots_are_bound() {
        let settings = crate::core::settings::Settings::default();
        let bindings = bindings(&settings);
        assert_eq!(bindings.record, settings.hotkey);
        assert_eq!(bindings.pause, settings.pause_hotkey);
        assert!(bindings.mode_menu.is_empty());
        assert!(bindings.ask.is_empty());
        assert!(bindings.annotation.is_empty());
        assert!(bindings.dictation_last.is_empty());
        assert!(bindings.dictation_new.is_empty());
        assert!(bindings.modes.is_empty());
    }

    #[test]
    fn activation_modes_are_the_two_known_ones() {
        assert_eq!(activation_mode("push_to_talk"), ActivationMode::PushToTalk);
        assert_eq!(activation_mode("toggle"), ActivationMode::Toggle);
        assert_eq!(activation_mode("anything"), ActivationMode::Toggle);
    }

    #[test]
    fn the_default_chord_is_valid() {
        assert!(check(DEFAULT_HOTKEY).is_ok());
        assert!(check("").is_err());
        assert!(check("NotAKey+Zzz").is_err());
        assert!(check_pause(munrel_shortcuts::DEFAULT_PAUSE).is_ok());
        assert!(check_pause(" ").is_err());
    }

    #[test]
    fn refusals_name_the_slot_in_french() {
        assert_eq!(refusals(&[]), None);
        let message = refusals(&[
            (
                Slot::Record,
                ShortcutError::Unavailable("taken by the OS".into()),
            ),
            (Slot::Pause, ShortcutError::Invalid("x".into())),
        ])
        .unwrap();
        assert!(
            message.starts_with("Raccourci de dictée : Raccourci indisponible"),
            "{message}"
        );
        assert!(
            message.contains("Raccourci de pause : Raccourci invalide"),
            "{message}"
        );
    }

    #[test]
    fn a_hook_failure_explains_the_accessibility_permission() {
        assert!(hook_failure(false).contains("Accessibilité"));
        assert!(!hook_failure(true).contains("Accessibilité"));
    }
}
