// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Interface language. The sources are written in French; English is the
//! first translation (`lang/en_US`). The Slint `@tr` strings come from the
//! same catalogs, bundled by `build.rs` (merged with the shared windows'
//! catalogs); the text built in Rust goes through [`tr!`].
//!
//! One language for the whole process (`munrel_first_run::i18n`): the shared
//! windows and their Rust text follow the same switch.

use std::cell::RefCell;

use munrel_first_run::i18n::{self as engine, Catalogs, FOLDERS};

/// This app's catalogs, in `FOLDERS` order after French (no catalog).
pub static PO: Catalogs = Catalogs::new([
    include_str!("../lang/en_US/LC_MESSAGES/munrel-dictate-app.po"),
    include_str!("../lang/de/LC_MESSAGES/munrel-dictate-app.po"),
    include_str!("../lang/es/LC_MESSAGES/munrel-dictate-app.po"),
    include_str!("../lang/it/LC_MESSAGES/munrel-dictate-app.po"),
]);

thread_local! {
    static LISTENERS: RefCell<Vec<Box<dyn Fn()>>> = const { RefCell::new(Vec::new()) };
}

/// The language to use: the stored choice, else the system's.
pub fn resolve(stored: &str) -> String {
    if !stored.trim().is_empty() {
        return stored.trim().to_owned();
    }
    system_language()
}

/// The system's preferred language code (`fr`, `en`…), `en` when unknown.
pub fn system_language() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(var) {
            let code = value
                .split(['_', '.', '-'])
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if code.len() == 2 {
                return code;
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(code) = first_apple_language(&text) {
            return code;
        }
    }
    "en".to_owned()
}

/// `( "fr-CH", "en-US" )` → `fr` (pure, tested).
pub fn first_apple_language(plist: &str) -> Option<String> {
    plist
        .split(|c: char| c == '"' || c == ',' || c == '(' || c == ')' || c.is_whitespace())
        .find(|t| t.len() >= 2 && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic()))
        .map(|t| t.split(['-', '_']).next().unwrap_or(t).to_ascii_lowercase())
}

/// Switches every window to `language` (UI thread, once a window exists).
pub fn apply(language: &str) {
    let changed = engine::set_language(language);
    if let Err(e) = slint::select_bundled_translation(FOLDERS[engine::current()]) {
        tracing::warn!(?e, %language, "translation not selected");
    }
    if changed {
        let count = LISTENERS.with(|l| l.borrow().len());
        for i in 0..count {
            LISTENERS.with(|l| {
                if let Some(f) = l.borrow().get(i) {
                    f();
                }
            });
        }
    }
}

/// Runs `refill` on the UI thread each time the language changes.
pub fn on_change(refill: impl Fn() + 'static) {
    LISTENERS.with(|l| l.borrow_mut().push(Box::new(refill)));
}

/// A message id held in a constant (`core::upsell::COPY`,
/// `core::updates::UpdateState::message_parts`), in the interface language.
pub fn text(msgid: &str, args: &[String]) -> String {
    PO.translate(msgid, args)
}

/// A text of this app, in the interface language: `tr!("Copié : {}", n)`.
#[macro_export]
macro_rules! tr {
    ($msgid:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::PO.translate($msgid, &[$(::std::string::ToString::to_string(&$arg)),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_languages_first_code() {
        assert_eq!(
            first_apple_language("(\n    \"fr-CH\",\n    \"en-US\"\n)").as_deref(),
            Some("fr")
        );
        assert_eq!(first_apple_language("(\n    en\n)").as_deref(), Some("en"));
        assert_eq!(first_apple_language("").as_deref(), None);
    }

    #[test]
    fn a_stored_choice_wins() {
        assert_eq!(resolve(" en "), "en");
    }
}
