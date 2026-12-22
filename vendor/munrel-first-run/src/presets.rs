// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The presets editor (`spaces/presets.slint`, global `PresetsData`), the one
//! every app shows: the form's values, saving and deleting on the shared
//! store, and [`presets_glue!`](crate::presets_glue), which binds them to the
//! types an app's Slint compile generates.

use std::collections::HashMap;

use munrel_presets::ask;
use munrel_presets::list::list_presets;
use munrel_presets::{self as store, PresetDraft, PresetSaveError, PresetVariable};

use crate::i18n::tr;

pub use munrel_presets::emoji::search as search_emojis;
pub use munrel_presets::insert_at_caret;
pub use munrel_presets::list::PresetEntry;
pub use munrel_presets::render::Runtime;

/// The presets the editor lists: all but the two built-in dictation modes,
/// which have nothing to edit. Blocking.
pub fn listed() -> Vec<PresetEntry> {
    list_presets(&store::default_modes_path())
        .into_iter()
        .filter(|p| p.id != store::DEFAULT_MODE_ID && p.id != store::AUTOPILOT_MODE_ID)
        .collect()
}

/// Resolves a preset id or catalog `recipe_id` to its local preset id.
pub fn resolve_preset_id(target_id: &str) -> Option<String> {
    store::load_modes_readonly(&store::default_modes_path())
        .ok()
        .and_then(|modes| {
            modes
                .into_iter()
                .find(|m| m.catalog.as_ref().is_some_and(|c| c.recipe_id == target_id))
                .map(|m| m.id)
        })
}

/// The prompt of preset `id` as it runs: its variables with the answer or the
/// saved value, the take, the selection and the clipboard in their slots.
/// `None` when the store has no such preset. Blocking.
pub fn prompt(id: &str, runtime: Runtime) -> Option<String> {
    prompt_with_choice(id, None, runtime)
}

/// Like [`prompt`], using `choice` for the preset's asked variable when
/// provided instead of the remembered value. Blocking.
pub fn prompt_with_choice(id: &str, choice: Option<&str>, runtime: Runtime) -> Option<String> {
    let preset = listed().into_iter().find(|p| p.id == id)?;
    let ask = ask::ask_of(
        &preset.name,
        &preset.prompt,
        &preset.variables,
        &preset.variable_values,
    );
    let answer = ask.as_ref().and_then(|a| {
        let chosen = choice
            .filter(|c| !c.trim().is_empty())
            .or(a.current.as_deref())?;
        Some((a, chosen))
    });
    let filled = ask::fill(
        &preset.prompt,
        &preset.variables,
        &preset.variable_values,
        answer,
    );
    Some(munrel_presets::render::render(
        &filled,
        &Default::default(),
        &Default::default(),
        runtime,
    ))
}

/// What to ask when a preset is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub preset: String,
    pub label: String,
    pub choices: Vec<String>,
    /// Position of the value a run would take now (-1 = none).
    pub current: i32,
}

/// `None` when preset `id` asks nothing that has buttons. Blocking.
pub fn question(id: &str) -> Option<Question> {
    let preset = listed().into_iter().find(|p| p.id == id)?;
    let ask = ask::ask_of(
        &preset.name,
        &preset.prompt,
        &preset.variables,
        &preset.variable_values,
    )?;
    let choices = ask::choices(&ask)?;
    let current = choices
        .iter()
        .position(|c| Some(c) == ask.current.as_ref())
        .map_or(-1, |i| i as i32);
    Some(Question {
        preset: preset.name,
        label: ask.label,
        choices,
        current,
    })
}

/// Keeps `value` as the one preset `id` uses from now on. Blocking.
pub fn remember(id: &str, value: &str) -> Result<(), String> {
    let Some(preset) = listed().into_iter().find(|p| p.id == id) else {
        return Ok(());
    };
    let Some(ask) = ask::ask_of(
        &preset.name,
        &preset.prompt,
        &preset.variables,
        &preset.variable_values,
    ) else {
        return Ok(());
    };
    store::modify_modes(&store::default_modes_path(), |modes| {
        let Some(mode) = modes.iter_mut().find(|m| m.id == id) else {
            return Ok(((), false));
        };
        mode.variable_values
            .insert(ask::value_key(&ask.name).to_owned(), value.to_owned());
        Ok(((), true))
    })
    .map_err(|e| e.to_string())
}

/// A preset stores an emoji or an icon name; the list shows text.
pub fn icon(stored: &str) -> String {
    match stored {
        "" => "✨".into(),
        "microphone" => "🎙️".into(),
        "compass" => "🧭".into(),
        i if i.is_ascii() => "✨".into(),
        i => i.into(),
    }
}

/// Second line of a list row.
pub fn meta(preset: &PresetEntry) -> String {
    match &preset.catalog {
        Some((_, version)) => format!(
            "{}{}",
            tr!("Catalogue"),
            version.map(|v| format!(" · v{v}")).unwrap_or_default()
        ),
        None => preset.description.clone(),
    }
}

/// One variable row of the form, as typed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Variable {
    pub name: String,
    pub label: String,
    /// Comma separated.
    pub options: String,
    pub fallback: String,
    pub value: String,
}

impl Variable {
    /// The rows of a stored preset.
    pub fn rows(preset: &PresetEntry) -> Vec<Variable> {
        preset
            .variables
            .iter()
            .map(|v| Variable {
                name: v.name.clone(),
                label: v.label.clone(),
                options: v.options.join(", "),
                fallback: v.default.clone(),
                value: preset
                    .variable_values
                    .get(&v.name)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect()
    }

    pub fn choices(&self) -> Vec<String> {
        self.options
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Positions of the default and of the value in use among the choices
    /// (-1 = none); without a value the default is the one in use.
    pub fn indexes(&self) -> (i32, i32) {
        let choices = self.choices();
        let index = |s: &str| {
            choices
                .iter()
                .position(|c| c == s.trim())
                .map_or(-1, |i| i as i32)
        };
        let fallback = index(&self.fallback);
        let value = match index(&self.value) {
            -1 => fallback,
            i => i,
        };
        (fallback, value)
    }

    /// Changes the field the form names.
    pub fn set(&mut self, field: &str, text: &str) -> bool {
        let slot = match field {
            "name" => &mut self.name,
            "label" => &mut self.label,
            "options" => &mut self.options,
            "fallback" => &mut self.fallback,
            "value" => &mut self.value,
            _ => return false,
        };
        *slot = text.to_owned();
        true
    }
}

/// Splits a comma- or semicolon-separated list of app names or domains.
fn parse_csv_list(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The form's content.
#[derive(Debug, Clone, Default)]
pub struct Form {
    /// `"new"` or empty for a preset not saved yet.
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub prompt: String,
    pub thinking: bool,
    pub suggest_apps: String,
    pub suggest_domains: String,
    pub variables: Vec<Variable>,
}

impl Form {
    fn draft(&self) -> PresetDraft {
        PresetDraft {
            id: (self.id != "new" && !self.id.is_empty()).then(|| self.id.clone()),
            name: self.name.clone(),
            description: self.description.clone(),
            icon: self.icon.clone(),
            prompt: self.prompt.clone(),
            variables: self
                .variables
                .iter()
                .map(|v| PresetVariable {
                    name: v.name.clone(),
                    label: v.label.clone(),
                    description: None,
                    options: v.choices(),
                    default: Some(v.fallback.trim().to_string()).filter(|d| !d.is_empty()),
                })
                .collect(),
            variable_values: self
                .variables
                .iter()
                .filter(|v| !v.value.trim().is_empty())
                .map(|v| (v.name.trim().to_string(), v.value.trim().to_string()))
                .collect::<HashMap<_, _>>(),
            thinking: self.thinking,
            suggest_apps: parse_csv_list(&self.suggest_apps),
            suggest_domains: parse_csv_list(&self.suggest_domains),
        }
    }
}

/// Saves the form; returns the preset's id. Blocking.
pub fn save(form: &Form) -> Result<String, String> {
    let file = store::default_modes_path();
    let mut draft = form.draft();
    // The form shows an icon name as its emoji: an untouched icon keeps the
    // stored name.
    if let Some(old) = list_presets(&file)
        .into_iter()
        .find(|p| Some(&p.id) == draft.id.as_ref())
    {
        if icon(&old.icon) == draft.icon {
            draft.icon = old.icon;
        }
    }
    store::save_preset(&file, &draft).map_err(|e| error_text(&e))
}

/// Blocking.
pub fn delete(id: &str) -> Result<(), String> {
    store::delete_preset(&store::default_modes_path(), id).map_err(|e| error_text(&e))
}

pub fn saved_text(name: &str) -> String {
    tr!("Preset « {} » enregistré.", name.trim())
}

pub fn deleted_text() -> String {
    tr!("Preset supprimé.")
}

fn error_text(e: &PresetSaveError) -> String {
    match e {
        PresetSaveError::Required => tr!("Donnez un nom et un prompt au preset."),
        PresetSaveError::VariableName(n) if n.is_empty() => tr!(
            "Une variable n’a pas de nom : lettres minuscules, chiffres et _ (par exemple ton)."
        ),
        PresetSaveError::VariableName(n) => tr!(
            "« {} » n’est pas un nom de variable : lettres minuscules, chiffres et _ uniquement.",
            n
        ),
        PresetSaveError::DuplicateVariable(n) => tr!(
            "Le nom « {} » est déjà pris (par une autre variable ou un bouton Insérer).",
            n
        ),
        PresetSaveError::VariableDefault(n) => {
            tr!("Le défaut de « {} » doit être l’une de ses options.", n)
        }
        PresetSaveError::NotFound(_) => tr!("Ce preset n’existe plus : la liste a été rechargée."),
        PresetSaveError::NotDeletable(n) => tr!(
            "« {} » est un preset intégré : il ne peut pas être supprimé.",
            n
        ),
        PresetSaveError::Store(e) => tr!("Enregistrement impossible : {}", e),
    }
}

/// Binds `PresetsData` of the window type `$window`. The calling module
/// imports the generated types first:
///
/// ```text
/// use ui::{AutoPreset, AutoPresetVar, MainWindow, PresetsData, SpecialItem, TokenInsert};
/// munrel_first_run::presets_glue!(MainWindow);
/// ```
///
/// It defines `install(&window)` (once, at start) and `refresh(&window)`
/// (reads the store again, off the UI thread).
#[macro_export]
macro_rules! presets_glue {
    ($window:ty) => {
        use ::slint::{ComponentHandle as _, Model as _};
        use $crate::presets as shared;

        fn model<T: Clone + 'static>(rows: ::std::vec::Vec<T>) -> ::slint::ModelRc<T> {
            ::slint::ModelRc::new(::slint::VecModel::from(rows))
        }

        fn var_row(v: &shared::Variable) -> AutoPresetVar {
            let (fallback_index, value_index) = v.indexes();
            AutoPresetVar {
                name: v.name.as_str().into(),
                label: v.label.as_str().into(),
                options: v.options.as_str().into(),
                fallback: v.fallback.as_str().into(),
                value: v.value.as_str().into(),
                fallback_index,
                value_index,
                choices: model(
                    v.choices()
                        .into_iter()
                        .map(::slint::SharedString::from)
                        .collect(),
                ),
            }
        }

        fn variable(row: AutoPresetVar) -> shared::Variable {
            shared::Variable {
                name: row.name.into(),
                label: row.label.into(),
                options: row.options.into(),
                fallback: row.fallback.into(),
                value: row.value.into(),
            }
        }

        fn emoji_rows(query: &str) -> ::slint::ModelRc<SpecialItem> {
            model(
                shared::search_emojis(query)
                    .into_iter()
                    .map(|(e, words)| SpecialItem {
                        text: e.into(),
                        id: words.into(),
                        ..::std::default::Default::default()
                    })
                    .collect(),
            )
        }

        type Entries = ::std::vec::Vec<$crate::presets::PresetEntry>;

        fn apply(g: &PresetsData, presets: &Entries) {
            g.set_presets(model(
                presets
                    .iter()
                    .map(|p| AutoPreset {
                        id: p.id.as_str().into(),
                        name: p.name.as_str().into(),
                        meta: shared::meta(p).into(),
                        icon: shared::icon(&p.icon).into(),
                        description: p.description.as_str().into(),
                        prompt: p.prompt.as_str().into(),
                        deletable: p.deletable,
                        thinking: p.thinking,
                        suggest_apps: p.suggest_apps.join(", ").into(),
                        suggest_domains: p.suggest_domains.join(", ").into(),
                        variables: model(shared::Variable::rows(p).iter().map(var_row).collect()),
                    })
                    .collect(),
            ));
            if g.get_selected_preset() >= presets.len() as i32 && !g.get_preset_created() {
                g.set_selected_preset(-1);
            }
        }

        /// `work` on a thread of its own, `done` back on the UI thread.
        fn off_ui<T: Send + 'static>(
            weak: &::slint::Weak<$window>,
            work: impl FnOnce() -> T + Send + 'static,
            done: impl FnOnce(&PresetsData, T) + Send + 'static,
        ) {
            let weak = weak.clone();
            ::std::thread::spawn(move || {
                let out = work();
                let _ = weak.upgrade_in_event_loop(move |w| done(&w.global::<PresetsData>(), out));
            });
        }

        pub fn refresh(window: &$window) {
            off_ui(&window.as_weak(), shared::listed, |g, list| apply(g, &list));
        }

        pub fn refresh_and_open(window: &$window, target_id: String) {
            off_ui(
                &window.as_weak(),
                move || {
                    let list = shared::listed();
                    let resolved = if list.iter().any(|p| p.id == target_id) {
                        target_id
                    } else {
                        shared::resolve_preset_id(&target_id).unwrap_or(target_id)
                    };
                    (list, resolved)
                },
                |g, (list, resolved)| {
                    apply(g, &list);
                    if let Some(i) = list.iter().position(|p| p.id == resolved) {
                        g.invoke_open_preset(i as i32);
                    }
                },
            );
        }

        pub fn install(window: &$window) {
            let g = window.global::<PresetsData>();
            g.set_emojis(emoji_rows(""));

            let weak = window.as_weak();
            g.on_preset_vars_of(move |i| {
                let rows: ::std::vec::Vec<AutoPresetVar> = weak
                    .upgrade()
                    .and_then(|w| {
                        usize::try_from(i)
                            .ok()
                            .and_then(|i| w.global::<PresetsData>().get_presets().row_data(i))
                    })
                    .map(|p| p.variables.iter().collect())
                    .unwrap_or_default();
                model(rows)
            });
            let weak = window.as_weak();
            g.on_preset_var_add(move || {
                let Some(w) = weak.upgrade() else { return };
                let g = w.global::<PresetsData>();
                let mut rows: ::std::vec::Vec<AutoPresetVar> = g.get_preset_vars().iter().collect();
                rows.push(var_row(&shared::Variable::default()));
                g.set_preset_vars(model(rows));
            });
            let weak = window.as_weak();
            g.on_preset_var_remove(move |i| {
                let Some(w) = weak.upgrade() else { return };
                let g = w.global::<PresetsData>();
                let mut rows: ::std::vec::Vec<AutoPresetVar> = g.get_preset_vars().iter().collect();
                if let Some(i) = usize::try_from(i).ok().filter(|i| *i < rows.len()) {
                    rows.remove(i);
                    g.set_preset_vars(model(rows));
                }
            });
            // One row updated in place: a new model would rebuild the rows and
            // take the focus from the field being typed in.
            let weak = window.as_weak();
            g.on_preset_var_edited(move |i, field, text| {
                let Some(w) = weak.upgrade() else { return };
                let vars = w.global::<PresetsData>().get_preset_vars();
                let Ok(i) = usize::try_from(i) else { return };
                let Some(row) = vars.row_data(i) else { return };
                let mut v = variable(row);
                if v.set(&field, &text) {
                    vars.set_row_data(i, var_row(&v));
                }
            });
            g.on_insert_token(|text, anchor, caret, token| {
                let at = |n: i32| usize::try_from(n).unwrap_or(0);
                let (text, caret) = shared::insert_at_caret(&text, at(anchor), at(caret), &token);
                TokenInsert {
                    text: text.into(),
                    caret: caret as i32,
                }
            });
            let weak = window.as_weak();
            g.on_emoji_search(move |query| {
                let Some(w) = weak.upgrade() else { return };
                let g = w.global::<PresetsData>();
                g.set_emoji_query(query.clone());
                g.set_emojis(emoji_rows(&query));
            });

            let weak = window.as_weak();
            g.on_preset_save(move || {
                let Some(w) = weak.upgrade() else { return };
                let g = w.global::<PresetsData>();
                let form = shared::Form {
                    id: g.get_preset_id().into(),
                    name: g.get_preset_name().into(),
                    description: g.get_preset_description().into(),
                    icon: g.get_preset_icon().into(),
                    prompt: g.get_preset_prompt().into(),
                    thinking: g.get_preset_thinking(),
                    suggest_apps: g.get_preset_suggest_apps().into(),
                    suggest_domains: g.get_preset_suggest_domains().into(),
                    variables: g.get_preset_vars().iter().map(variable).collect(),
                };
                g.set_preset_error(::slint::SharedString::new());
                off_ui(
                    &weak,
                    move || (shared::save(&form), form.name, shared::listed()),
                    |g, (saved, name, list)| match saved {
                        Ok(id) => {
                            g.set_preset_created(false);
                            apply(g, &list);
                            if let Some(i) = list.iter().position(|p| p.id == id) {
                                g.invoke_open_preset(i as i32);
                            }
                            g.invoke_notify(
                                "success".into(),
                                shared::saved_text(&name).into(),
                                "saved".into(),
                            );
                        }
                        Err(e) => g.set_preset_error(e.into()),
                    },
                );
            });
            let weak = window.as_weak();
            g.on_preset_delete(move |id| {
                let id = ::std::string::String::from(id);
                off_ui(
                    &weak,
                    move || (shared::delete(&id), shared::listed()),
                    |g, (deleted, list)| match deleted {
                        Ok(()) => {
                            g.set_selected_preset(-1);
                            apply(g, &list);
                            g.invoke_notify(
                                "success".into(),
                                shared::deleted_text().into(),
                                "deleted".into(),
                            );
                        }
                        Err(e) => g.set_preset_error(e.into()),
                    },
                );
            });
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_value_in_use_falls_back_to_the_default() {
        let mut v = Variable {
            options: "a, b".into(),
            fallback: "b".into(),
            ..Variable::default()
        };
        assert_eq!(v.indexes(), (1, 1));
        assert!(v.set("value", "a"));
        assert_eq!(v.indexes(), (1, 0));
        assert!(!v.set("nope", "x"));
    }

    #[test]
    fn a_new_form_has_no_id_and_keeps_only_chosen_values() {
        let form = Form {
            id: "new".into(),
            variables: vec![Variable {
                name: "ton".into(),
                ..Variable::default()
            }],
            ..Form::default()
        };
        let draft = form.draft();
        assert_eq!(draft.id, None);
        assert!(draft.variable_values.is_empty());
    }

    #[test]
    fn form_draft_parses_suggest_apps_and_domains() {
        let form = Form {
            id: "budgie-email".into(),
            suggest_apps: "Mail, Outlook; Thunderbird, ".into(),
            suggest_domains: "mail.google.com, hotmail.com, yahoo.com".into(),
            ..Form::default()
        };
        let draft = form.draft();
        assert_eq!(draft.suggest_apps, vec!["Mail", "Outlook", "Thunderbird"]);
        assert_eq!(
            draft.suggest_domains,
            vec!["mail.google.com", "hotmail.com", "yahoo.com"]
        );
    }
}
