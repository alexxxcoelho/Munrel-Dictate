// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The presets as a list shows them.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value as Json;

/// One variable of a preset.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PresetVariable {
    pub name: String,
    pub label: String,
    pub options: Vec<String>,
    pub default: String,
}

/// One AI preset (`UserMode` of modes.json, camelCase on disk).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PresetEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Emoji or icon name.
    pub icon: String,
    /// `customPrompt`, else `promptContent`.
    pub prompt: String,
    pub variables: Vec<PresetVariable>,
    /// Installed from the catalogue: (recipe id, installed version).
    pub catalog: Option<(String, Option<u32>)>,
    pub is_system: bool,
    /// `isDeletable` (false for Voice Only and Autopilot).
    pub deletable: bool,
    /// `variableValues`: the value chosen for each variable.
    pub variable_values: HashMap<String, String>,
    /// `thinking`: « Réflexion » on (the model may reason; slower).
    pub thinking: bool,
    pub suggest_apps: Vec<String>,
    pub suggest_domains: Vec<String>,
    pub exclude_apps: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub good_when: Vec<String>,
    pub bad_when: Vec<String>,
}

/// The AI presets in their saved order; empty when the file is missing.
pub fn list_presets(file: &Path) -> Vec<PresetEntry> {
    let Some(Json::Array(modes)) = read_json(file) else {
        return Vec::new();
    };
    let mut out: Vec<(i64, PresetEntry)> = modes
        .iter()
        .map(|m| {
            let prompt = js(m, "customPrompt");
            let entry = PresetEntry {
                id: js(m, "id"),
                name: js(m, "name"),
                description: js(m, "description"),
                icon: js(m, "icon"),
                prompt: if prompt.is_empty() {
                    js(m, "promptContent")
                } else {
                    prompt
                },
                variables: m
                    .get("variables")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .map(|v| PresetVariable {
                        name: js(v, "name"),
                        label: js(v, "label"),
                        options: v
                            .get("options")
                            .and_then(Json::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|o| o.as_str().map(str::to_string))
                            .collect(),
                        default: js(v, "default"),
                    })
                    .collect(),
                catalog: m.get("catalog").filter(|c| c.is_object()).map(|c| {
                    (
                        js(c, "recipeId"),
                        c.get("installedVersion")
                            .and_then(Json::as_u64)
                            .map(|v| v as u32),
                    )
                }),
                is_system: m.get("isSystem").and_then(Json::as_bool).unwrap_or(false),
                deletable: m.get("isDeletable").and_then(Json::as_bool).unwrap_or(true),
                thinking: m.get("thinking").and_then(Json::as_bool).unwrap_or(false),
                suggest_apps: str_list(m, "suggestApps"),
                suggest_domains: str_list(m, "suggestDomains"),
                exclude_apps: str_list(m, "excludeApps"),
                exclude_domains: str_list(m, "excludeDomains"),
                good_when: str_list(m, "goodWhen"),
                bad_when: str_list(m, "badWhen"),
                variable_values: m
                    .get("variableValues")
                    .and_then(Json::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect(),
            };
            (
                m.get("position").and_then(Json::as_i64).unwrap_or(i64::MAX),
                entry,
            )
        })
        .collect();
    out.sort_by_key(|(p, _)| *p);
    out.into_iter().map(|(_, e)| e).collect()
}

fn read_json(path: &Path) -> Option<Json> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn js(v: &Json, key: &str) -> String {
    v.get(key)
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string()
}

fn str_list(v: &Json, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}
