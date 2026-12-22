// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Pure state and preparation rules for the Ask-style preset quick input
//! (`windows/preset-quick-ask.slint`), shared by every Munrel app.

use crate::i18n::tr;

/// Where the text inside the quick-ask input came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefillSource {
    Selection,
    Clipboard,
    #[default]
    None,
}

impl PrefillSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Clipboard => "clipboard",
            Self::None => "",
        }
    }
}

/// Optional text available when opening the quick-ask surface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvailableSources {
    pub selection: Option<String>,
    pub clipboard: Option<String>,
}

/// Initial or pre-filled text paired with its origin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedText {
    pub text: String,
    pub source: PrefillSource,
}

/// A variable choice required by a preset before running (for example,
/// the target language of Translation or a style/tone option).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetChoiceQuestion {
    pub label: String,
    /// Display labels shown in the picker.
    pub choices: Vec<String>,
    /// Underlying values passed to the preset runner (falls back to `choices`
    /// when empty).
    pub values: Vec<String>,
    /// Index of the remembered/default choice (`-1` when none is chosen yet).
    pub current: i32,
}

/// Summary of a preset selectable in the quick-ask surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickPreset {
    pub id: String,
    pub title: String,
    pub description: String,
    pub uses_ai: bool,
    pub question: Option<PresetChoiceQuestion>,
}

/// Validation failure before running a preset in quick-ask mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionError {
    NoPreset,
    EmptyText,
    MissingChoice(String),
}

impl SubmissionError {
    pub fn message(&self) -> String {
        match self {
            Self::NoPreset => tr!("Aucun preset disponible."),
            Self::EmptyText => {
                tr!("Saisissez, collez ou dictez un texte avant de lancer le preset.")
            }
            Self::MissingChoice(label) => tr!("Choisissez une valeur pour « {} ».", label),
        }
    }
}

/// Trims optional source text and drops empty/whitespace-only inputs.
pub fn normalize_source_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Picks the initial text when opening the quick-ask field: active selection
/// first, then clipboard when `auto_prefill` is enabled, else empty.
pub fn prepare_initial_text(sources: &AvailableSources, auto_prefill: bool) -> PreparedText {
    if !auto_prefill {
        return PreparedText::default();
    }
    if let Some(selection) = normalize_source_text(sources.selection.as_deref()) {
        return PreparedText {
            text: selection,
            source: PrefillSource::Selection,
        };
    }
    if let Some(clipboard) = normalize_source_text(sources.clipboard.as_deref()) {
        return PreparedText {
            text: clipboard,
            source: PrefillSource::Clipboard,
        };
    }
    PreparedText::default()
}

/// Pre-fills text explicitly from `source` (`Selection`, `Clipboard`, or `None`
/// to clear the field). Returns `None` when a requested source has no text.
pub fn prefill_from(sources: &AvailableSources, source: PrefillSource) -> Option<PreparedText> {
    match source {
        PrefillSource::Selection => {
            normalize_source_text(sources.selection.as_deref()).map(|text| PreparedText {
                text,
                source: PrefillSource::Selection,
            })
        }
        PrefillSource::Clipboard => {
            normalize_source_text(sources.clipboard.as_deref()).map(|text| PreparedText {
                text,
                source: PrefillSource::Clipboard,
            })
        }
        PrefillSource::None => Some(PreparedText::default()),
    }
}

/// Appends dictated words into the quick-ask draft cleanly without creating
/// double spaces when the field is empty or already ends with whitespace.
pub fn append_dictation(existing: &str, dictated: &str) -> String {
    let dictated = dictated.trim();
    if dictated.is_empty() {
        return existing.to_owned();
    }
    if existing.trim().is_empty() {
        return dictated.to_owned();
    }
    if existing.ends_with([' ', '\n', '\t']) {
        format!("{existing}{dictated}")
    } else {
        format!("{existing} {dictated}")
    }
}

/// Chooses which preset index should be selected initially:
/// 1. `requested_id` when provided and present;
/// 2. `active_id` when present and AI-enabled;
/// 3. first AI-enabled preset;
/// 4. fallback `0`.
pub fn select_preset_index(
    presets: &[QuickPreset],
    requested_id: Option<&str>,
    active_id: &str,
) -> usize {
    if let Some(requested) = requested_id.map(str::trim).filter(|id| !id.is_empty()) {
        if let Some(idx) = presets.iter().position(|p| p.id == requested) {
            return idx;
        }
    }
    if let Some(idx) = presets
        .iter()
        .position(|p| p.id == active_id.trim() && p.uses_ai)
    {
        return idx;
    }
    presets.iter().position(|p| p.uses_ai).unwrap_or(0)
}

/// Resolves the value of a preset's variable at `selected_index`.
pub fn resolve_variable_value(
    question: Option<&PresetChoiceQuestion>,
    selected_index: i32,
) -> Option<String> {
    let question = question?;
    let index = usize::try_from(selected_index).ok()?;
    let raw = if !question.values.is_empty() {
        question.values.get(index)
    } else {
        question.choices.get(index)
    }?;
    normalize_source_text(Some(raw.as_str()))
}

/// Validates that a preset is selected, input text is non-empty, and any
/// required variable choice is resolved before running.
pub fn validate_submission(
    preset: Option<&QuickPreset>,
    text: &str,
    question_index: i32,
) -> Result<(String, Option<String>), SubmissionError> {
    let preset = preset.ok_or(SubmissionError::NoPreset)?;
    let trimmed = normalize_source_text(Some(text)).ok_or(SubmissionError::EmptyText)?;
    let choice = if let Some(question) = &preset.question {
        if question.choices.is_empty() {
            None
        } else {
            let value = resolve_variable_value(Some(question), question_index)
                .ok_or_else(|| SubmissionError::MissingChoice(question.label.clone()))?;
            Some(value)
        }
    } else {
        None
    };
    Ok((trimmed, choice))
}

/// Builds a [`PresetChoiceQuestion`] from a custom preset in `modes.json`.
#[cfg(feature = "presets")]
pub fn custom_preset_question(id: &str) -> Option<PresetChoiceQuestion> {
    let q = crate::presets::question(id)?;
    if q.choices.is_empty() {
        return None;
    }
    Some(PresetChoiceQuestion {
        label: q.label,
        values: q.choices.clone(),
        choices: q.choices,
        current: q.current,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(id: &str, uses_ai: bool, question: Option<PresetChoiceQuestion>) -> QuickPreset {
        QuickPreset {
            id: id.into(),
            title: id.into(),
            description: String::new(),
            uses_ai,
            question,
        }
    }

    #[test]
    fn prepare_initial_text_prefers_selection_then_clipboard() {
        let both = AvailableSources {
            selection: Some("  Selected text  ".into()),
            clipboard: Some("Clipboard text".into()),
        };
        assert_eq!(
            prepare_initial_text(&both, true),
            PreparedText {
                text: "Selected text".into(),
                source: PrefillSource::Selection
            }
        );

        let clip_only = AvailableSources {
            selection: Some("   \n ".into()),
            clipboard: Some("  From clipboard  ".into()),
        };
        assert_eq!(
            prepare_initial_text(&clip_only, true),
            PreparedText {
                text: "From clipboard".into(),
                source: PrefillSource::Clipboard
            }
        );

        assert_eq!(prepare_initial_text(&both, false), PreparedText::default());
    }

    #[test]
    fn prefill_from_handles_explicit_sources_and_clear() {
        let sources = AvailableSources {
            selection: Some("Sel".into()),
            clipboard: None,
        };
        assert_eq!(
            prefill_from(&sources, PrefillSource::Selection),
            Some(PreparedText {
                text: "Sel".into(),
                source: PrefillSource::Selection
            })
        );
        assert_eq!(prefill_from(&sources, PrefillSource::Clipboard), None);
        assert_eq!(
            prefill_from(&sources, PrefillSource::None),
            Some(PreparedText {
                text: String::new(),
                source: PrefillSource::None
            })
        );
    }

    #[test]
    fn append_dictation_joins_without_duplicate_spaces() {
        assert_eq!(append_dictation("", "  Bonjour  "), "Bonjour");
        assert_eq!(append_dictation("   ", "Bonjour"), "Bonjour");
        assert_eq!(append_dictation("Bonjour", "le monde"), "Bonjour le monde");
        assert_eq!(
            append_dictation("Bonjour\n", "le monde"),
            "Bonjour\nle monde"
        );
        assert_eq!(append_dictation("Bonjour", "   "), "Bonjour");
    }

    #[test]
    fn select_preset_index_respects_requested_else_first_ai() {
        let presets = vec![
            preset("local_clean", false, None),
            preset("email", true, None),
            preset("translation", true, None),
        ];
        assert_eq!(
            select_preset_index(&presets, Some("translation"), "local_clean"),
            2
        );
        assert_eq!(
            select_preset_index(&presets, Some("local_clean"), "email"),
            0
        );
        assert_eq!(select_preset_index(&presets, None, "local_clean"), 1);
        assert_eq!(
            select_preset_index(&presets, Some("missing"), "translation"),
            2
        );
        assert_eq!(select_preset_index(&[], None, "email"), 0);
    }

    #[test]
    fn resolve_variable_value_uses_underlying_values_when_present() {
        let q = PresetChoiceQuestion {
            label: "Langue cible".into(),
            choices: vec!["Anglais".into(), "Allemand".into()],
            values: vec!["en".into(), "de".into()],
            current: 0,
        };
        assert_eq!(resolve_variable_value(Some(&q), 1).as_deref(), Some("de"));
        assert_eq!(resolve_variable_value(Some(&q), -1), None);
        assert_eq!(resolve_variable_value(Some(&q), 9), None);

        let custom = PresetChoiceQuestion {
            label: "Ton".into(),
            choices: vec!["formel".into(), "amical".into()],
            values: Vec::new(),
            current: 1,
        };
        assert_eq!(
            resolve_variable_value(Some(&custom), 1).as_deref(),
            Some("amical")
        );
    }

    #[test]
    fn validate_submission_enforces_empty_text_and_required_choice_guardrails() {
        let q = PresetChoiceQuestion {
            label: "Langue cible".into(),
            choices: vec!["Anglais".into(), "Allemand".into()],
            values: vec!["en".into(), "de".into()],
            current: -1,
        };
        let tr_preset = preset("translation", true, Some(q));
        let plain_preset = preset("email", true, None);

        assert_eq!(
            validate_submission(None, "hello", -1),
            Err(SubmissionError::NoPreset)
        );
        assert_eq!(
            validate_submission(Some(&plain_preset), "  \n\t ", -1),
            Err(SubmissionError::EmptyText)
        );
        assert_eq!(
            validate_submission(Some(&tr_preset), "Bonjour", -1),
            Err(SubmissionError::MissingChoice("Langue cible".into()))
        );
        assert_eq!(
            validate_submission(Some(&tr_preset), "  Bonjour  ", 1),
            Ok(("Bonjour".into(), Some("de".into())))
        );
        assert_eq!(
            validate_submission(Some(&plain_preset), "  Salut  ", -1),
            Ok(("Salut".into(), None))
        );
    }
}
