// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The question of a preset just chosen (translation: into which language),
//! asked in the window it was chosen from; the answer is kept for the takes
//! that follow.

use std::cell::RefCell;

use slint::{ModelRc, SharedString, VecModel};

use crate::backend;
use crate::{PresetAsk, tr};

/// Translation targets offered for the built-in Translation preset.
pub const LANGUAGES: [&str; 7] = ["en", "fr", "de", "es", "it", "pt", "nl"];

thread_local! {
    /// The preset the dialog on screen is about.
    static PENDING: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Builds the Translation target-language question for `current` language code.
pub fn translation_question(current: &str) -> munrel_first_run::presets::Question {
    munrel_first_run::presets::Question {
        preset: tr!("Traduction"),
        label: tr!("Langue cible"),
        choices: LANGUAGES
            .iter()
            .map(|c| munrel_live::presets::target_language_label(c).to_owned())
            .collect(),
        current: LANGUAGES
            .iter()
            .position(|c| *c == current)
            .map_or(-1, |i| i as i32),
    }
}

/// Opens the dialog of `g`'s window when preset `id` needs a value.
/// Returns `true` when the dialog was opened.
pub fn ask(g: PresetAsk<'_>, id: &str) -> bool {
    let question = if id == munrel_live::presets::TRANSLATION_PRESET_ID {
        let current = crate::app::settings().ai_translation_lang;
        Some(translation_question(&current))
    } else {
        munrel_first_run::presets::question(id)
    };
    let Some(question) = question else {
        return false;
    };
    PENDING.with(|p| *p.borrow_mut() = id.to_owned());
    g.set_title(question.preset.into());
    g.set_label(question.label.into());
    g.set_choices(ModelRc::new(VecModel::from(
        question
            .choices
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    )));
    g.set_current(question.current);
    g.set_open(true);
    true
}

/// Closes the dialog and returns the picked value for preset `id` without
/// changing the default dictation preset settings.
pub fn take_choice(g: PresetAsk<'_>, id: &str, index: i32) -> Option<String> {
    use slint::Model as _;
    g.set_open(false);
    let index = usize::try_from(index).ok()?;
    if id == munrel_live::presets::TRANSLATION_PRESET_ID {
        LANGUAGES.get(index).map(|c| (*c).to_owned())
    } else {
        g.get_choices().row_data(index).map(|s| s.to_string())
    }
}

/// Choice `index` of the dialog of `g` was picked.
pub fn answer(g: PresetAsk<'_>, index: i32) {
    use slint::Model as _;
    g.set_open(false);
    let id = PENDING.with(|p| p.borrow().clone());
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    if id == munrel_live::presets::TRANSLATION_PRESET_ID {
        let Some(code) = LANGUAGES.get(index) else {
            return;
        };
        crate::app::save(move |s| s.ai_translation_lang = (*code).to_owned());
    } else if let Some(value) = g.get_choices().row_data(index) {
        if let Err(error) = munrel_first_run::presets::remember(&id, &value) {
            eprintln!("preset: value not saved: {error}");
        }
    }
    backend::telemetry::ai_preset_changed("value".into());
    crate::notch::refresh_preset();
}
