// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! What a preset asks before it runs (a language, a style…), and its prompt
//! filled with the answer. Every app asks the same question.

use std::collections::HashMap;

use crate::list::PresetVariable;
use crate::store::RUNTIME_PLACEHOLDERS;

/// Placeholders that stand for the text itself, never asked (with the ones
/// the runtime fills, [`RUNTIME_PLACEHOLDERS`]).
const TEXT_SLOTS: [&str; 4] = ["content", "selection", "transcript", "texte"];

/// Declared variables asked at each run even without a closed list: they say
/// what the result is, so a silent default would be a guess.
const ALWAYS_ASKED: [&str; 3] = ["target_language", "langue_cible", "style"];

/// The value a snippet needs before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// The `{{name}}` it fills ("" when the prompt names none).
    pub name: String,
    pub label: String,
    /// The allowed values, the one in use first; empty = free text.
    pub options: Vec<String>,
    /// The value a run takes when nothing is asked: saved, else the default.
    pub current: Option<String>,
}

/// Where the value of a hand-written preset is saved (no declared variable).
pub fn value_key(name: &str) -> &str {
    if name.is_empty() {
        "value"
    } else {
        name
    }
}

/// The saved value of `v`, else its default.
pub fn in_use<'a>(v: &'a PresetVariable, values: &'a HashMap<String, String>) -> Option<&'a str> {
    values
        .get(&v.name)
        .map(String::as_str)
        .or(Some(v.default.as_str()).filter(|d| !d.is_empty()))
}

pub fn is_text_slot(slot: &str) -> bool {
    let slot = slot.to_lowercase();
    TEXT_SLOTS.contains(&slot.as_str()) || RUNTIME_PLACEHOLDERS.contains(&slot.as_str())
}

/// The first `{{name}}` of `prompt` that is not the text.
fn first_slot(prompt: &str) -> Option<&str> {
    let mut rest = prompt;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let end = after.find("}}")?;
        let slot = after[..end].trim();
        if !slot.is_empty() && !is_text_slot(slot) {
            return Some(slot);
        }
        rest = &after[end + 2..];
    }
    None
}

/// Offered for a language the preset lists no values for.
const LANGUAGES: [&str; 6] = [
    "English",
    "French",
    "German",
    "Italian",
    "Spanish",
    "Portuguese",
];

pub fn ask_of(
    name: &str,
    prompt: &str,
    variables: &[PresetVariable],
    values: &HashMap<String, String>,
) -> Option<Ask> {
    if !variables.is_empty() {
        let v = variables
            .iter()
            .find(|v| !v.options.is_empty() || ALWAYS_ASKED.contains(&v.name.as_str()))?;
        let mut options = v.options.clone();
        let current = in_use(v, values).map(str::to_owned);
        if let Some(current) = &current {
            if let Some(at) = options.iter().position(|o| o == current) {
                options[..=at].rotate_right(1);
            }
        }
        let label = if v.label.is_empty() {
            v.name.clone()
        } else {
            v.label.clone()
        };
        return Some(Ask {
            name: v.name.clone(),
            label,
            options,
            current,
        });
    }
    if let Some(slot) = first_slot(prompt) {
        let mut label = slot.replace(['_', '-'], " ");
        if let Some(first) = label.get(..1) {
            label = first.to_uppercase() + &label[1..];
        }
        let current = values.get(value_key(slot)).cloned();
        return Some(Ask {
            name: slot.to_owned(),
            label,
            options: Vec::new(),
            current,
        });
    }
    let lower = format!("{name} {prompt}").to_lowercase();
    (lower.contains("tradu") || lower.contains("translat")).then(|| Ask {
        name: String::new(),
        label: "Langue".to_owned(),
        options: Vec::new(),
        current: values.get(value_key("")).cloned(),
    })
}

/// `prompt` with its `{{name}}` placeholders (not the text's) replaced: the
/// answer to `ask`, else the saved value, else the default. An answer with no
/// placeholder to fill is said after the prompt (« Langue cible : anglais »).
pub fn fill(
    prompt: &str,
    variables: &[PresetVariable],
    values: &HashMap<String, String>,
    answer: Option<(&Ask, &str)>,
) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    let mut placed = false;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let slot = after[..end].trim();
        out.push_str(&rest[..start]);
        let declared = variables.iter().find(|v| v.name == slot);
        let value = match answer {
            _ if is_text_slot(slot) => None,
            Some((ask, answer)) if variables.is_empty() || ask.name == slot => {
                placed = true;
                Some(answer)
            }
            _ => declared.and_then(|v| in_use(v, values)),
        };
        match value {
            Some(value) => out.push_str(value),
            None => out.push_str(&rest[start..start + end + 4]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    if let Some((ask, value)) = answer.filter(|_| !placed) {
        let label = if ask.label == "Langue" {
            "Langue cible"
        } else {
            ask.label.as_str()
        };
        out.push_str(&format!("\n\n{label} : {value}"));
    }
    out
}

/// The values offered as buttons; `None` for free text that is not a language.
pub fn choices(ask: &Ask) -> Option<Vec<String>> {
    let language = ask.label == "Langue"
        || ["target_language", "langue_cible", "langue", "language"].contains(&ask.name.as_str());
    if !ask.options.is_empty() {
        Some(ask.options.clone())
    } else if language {
        Some(LANGUAGES.iter().map(|l| (*l).to_owned()).collect())
    } else {
        None
    }
}

#[cfg(test)]
mod parameter_tests {
    use super::{ask_of, fill};
    use crate::list::PresetVariable;
    use std::collections::HashMap;

    fn var(name: &str, options: &[&str], default: &str) -> PresetVariable {
        PresetVariable {
            name: name.into(),
            label: String::new(),
            options: options.iter().map(|o| (*o).into()).collect(),
            default: default.into(),
        }
    }

    #[test]
    fn a_closed_list_is_asked_with_the_value_in_use_first() {
        let vars = [
            var("count", &[], "3"),
            var("style", &["formal", "casual", "short"], "formal"),
        ];
        let saved = HashMap::from([("style".to_string(), "short".to_string())]);
        let ask = ask_of("Restyle", "{{count}} {{style}}", &vars, &saved).unwrap();
        assert_eq!(ask.name, "style");
        assert_eq!(ask.options, ["short", "formal", "casual"]);
        assert_eq!(ask_of("Hooks", "{{count}}", &vars[..1], &saved), None);
    }

    #[test]
    fn the_answer_then_the_saved_value_then_the_default_fill_the_prompt() {
        let vars = [
            var("style", &["formal", "casual"], "formal"),
            var("count", &[], "3"),
        ];
        let none = HashMap::new();
        let ask = ask_of("Restyle", "{{style}}", &vars, &none).unwrap();
        let prompt = "{{count}} lines, {{ style }}: {{text}}";
        assert_eq!(
            fill(prompt, &vars, &none, Some((&ask, "casual"))),
            "3 lines, casual: {{text}}"
        );
        assert_eq!(
            fill(prompt, &vars, &none, None),
            "3 lines, formal: {{text}}"
        );
    }

    #[test]
    fn a_hand_written_preset_takes_the_answer_in_its_slot_or_after_the_prompt() {
        let none = HashMap::new();
        for (prompt, out) in [
            (
                "Traduis en {{langue}} : {{text}}",
                "Traduis en anglais : {{text}}",
            ),
            (
                "Traduis le texte.",
                "Traduis le texte.\n\nLangue cible : anglais",
            ),
        ] {
            let ask = ask_of("Traduire", prompt, &[], &none).unwrap();
            assert_eq!(fill(prompt, &[], &none, Some((&ask, "anglais"))), out);
        }
    }
}
