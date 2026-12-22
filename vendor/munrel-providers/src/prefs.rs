// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Which providers and which of their models the model lists offer
//! (Settings › Modèles › Fournisseurs, the composer's model Picker).
//!
//! One JSON object under `suite.ai_provider_prefs`:
//! `{ "disabled": ["openai", "<connection id>"], "selected": { "managed": ["id", …] } }`.
//! A provider key is `managed` | `openai` | a keyed provider id (`zai`,
//! `anthropic`…, [`crate::KEYED`]) | a connection id (an added endpoint). A
//! provider is on unless listed in `disabled`; a provider with no `selected`
//! entry has the default selection: every model, except Munrel AI
//! (OpenRouter), whose first [`MANAGED_DEFAULT_CHECKED`] of the first
//! [`MANAGED_LISTED`] are checked on first use, and the keyed providers, whose
//! featured models are ([`crate::keyed::default_checked`]). Pure logic, no I/O.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MANAGED: &str = "managed";
pub const OPENAI: &str = "openai";
pub const ZAI: &str = "zai";

/// Munrel AI models listed from the gateway's catalogue (OpenRouter, most
/// requested first) before a search or a scroll asks for more.
pub const MANAGED_LISTED: usize = 50;
/// Of those, checked by default on first use.
pub const MANAGED_DEFAULT_CHECKED: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub disabled: Vec<String>,
    #[serde(default)]
    pub selected: BTreeMap<String, Vec<String>>,
}

/// One line of a provider's model table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRow {
    pub id: String,
    pub label: String,
    pub checked: bool,
}

impl Prefs {
    /// Unreadable or empty text = the defaults.
    pub fn parse(text: &str) -> Self {
        serde_json::from_str(text.trim()).unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn enabled(&self, key: &str) -> bool {
        !self.disabled.iter().any(|k| k == key)
    }

    pub fn set_enabled(&mut self, key: &str, on: bool) {
        self.disabled.retain(|k| k != key);
        if !on {
            self.disabled.push(key.to_owned());
        }
    }

    /// The models of `key` that are checked, in `ids` order (`ids` = what the
    /// provider serves now).
    pub fn checked(&self, key: &str, ids: &[String]) -> Vec<String> {
        match self.selected.get(key) {
            Some(chosen) => ids
                .iter()
                .filter(|id| chosen.contains(id))
                .cloned()
                .collect(),
            None if key == MANAGED => ids
                .iter()
                .take(MANAGED_LISTED)
                .take(MANAGED_DEFAULT_CHECKED)
                .cloned()
                .collect(),
            None => crate::keyed::default_checked(key, ids).unwrap_or_else(|| ids.to_vec()),
        }
    }

    pub fn is_checked(&self, key: &str, id: &str, ids: &[String]) -> bool {
        self.checked(key, ids).iter().any(|c| c == id)
    }

    /// Checks or unchecks one model (the default selection is made explicit first).
    pub fn set_checked(&mut self, key: &str, id: &str, on: bool, ids: &[String]) {
        let mut now = self.checked(key, ids);
        now.retain(|c| c != id);
        if on {
            now.push(id.to_owned());
        }
        self.selected.insert(key.to_owned(), now);
    }

    /// « Tout sélectionner » / « Tout désélectionner » on the listed models.
    pub fn set_all(&mut self, key: &str, on: bool, ids: &[String]) {
        self.selected
            .insert(key.to_owned(), if on { ids.to_vec() } else { Vec::new() });
    }

    /// The table of `key`: `models` = (id, label) as served, filtered by `query`
    /// (case-insensitive, on the label or the id).
    pub fn rows(&self, key: &str, models: &[(String, String)], query: &str) -> Vec<ModelRow> {
        let ids: Vec<String> = models.iter().map(|(id, _)| id.clone()).collect();
        let checked = self.checked(key, &ids);
        let query = query.trim().to_lowercase();
        models
            .iter()
            .filter(|(id, label)| {
                query.is_empty()
                    || id.to_lowercase().contains(&query)
                    || label.to_lowercase().contains(&query)
            })
            .map(|(id, label)| ModelRow {
                id: id.clone(),
                label: label.clone(),
                checked: checked.contains(id),
            })
            .collect()
    }
}

/// The order of the model lists: Munrel AI, ChatGPT, the keyed providers
/// (Z.AI first, in [`crate::KEYED`] order), then the endpoints.
pub fn provider_rank(provider: &str) -> u8 {
    match provider {
        crate::MANAGED => 0,
        crate::OPENAI => 1,
        other => match crate::keyed::rank(other) {
            Some(i) => 2 + i as u8,
            None => 2 + crate::KEYED.len() as u8,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("m{i}")).collect()
    }

    #[test]
    fn managed_defaults_to_the_first_twenty_of_fifty() {
        let p = Prefs::default();
        let all = ids(80);
        let c = p.checked(MANAGED, &all);
        assert_eq!(c.len(), MANAGED_DEFAULT_CHECKED);
        assert_eq!(c[0], "m0");
        assert!(!p.is_checked(MANAGED, "m20", &all));
    }

    #[test]
    fn other_providers_default_to_everything() {
        assert_eq!(Prefs::default().checked(OPENAI, &ids(3)).len(), 3);
    }

    #[test]
    fn toggling_makes_the_default_explicit_and_keeps_order() {
        let mut p = Prefs::default();
        let all = ids(60);
        p.set_checked(MANAGED, "m25", true, &all);
        p.set_checked(MANAGED, "m0", false, &all);
        let c = p.checked(MANAGED, &all);
        assert_eq!(c.len(), 20);
        assert_eq!(c.first().map(String::as_str), Some("m1"));
        assert_eq!(c.last().map(String::as_str), Some("m25"));
    }

    #[test]
    fn select_all_and_none() {
        let mut p = Prefs::default();
        let all = ids(5);
        p.set_all(ZAI, false, &all);
        assert!(p.checked(ZAI, &all).is_empty());
        p.set_all(ZAI, true, &all);
        assert_eq!(p.checked(ZAI, &all).len(), 5);
    }

    #[test]
    fn enable_flags_round_trip() {
        let mut p = Prefs::default();
        assert!(p.enabled(OPENAI));
        p.set_enabled(OPENAI, false);
        p.set_enabled(OPENAI, false);
        assert_eq!(p.disabled.len(), 1);
        let back = Prefs::parse(&p.to_json());
        assert!(!back.enabled(OPENAI) && back.enabled(ZAI));
        p.set_enabled(OPENAI, true);
        assert!(p.enabled(OPENAI));
        assert_eq!(Prefs::parse("garbage"), Prefs::default());
        assert_eq!(Prefs::parse(""), Prefs::default());
    }

    #[test]
    fn rows_filter_by_query_and_follow_the_selection() {
        let mut p = Prefs::default();
        let models: Vec<(String, String)> = vec![
            ("a/x".into(), "Alpha X".into()),
            ("b/y".into(), "Beta Y".into()),
        ];
        p.set_all(MANAGED, false, &["a/x".into(), "b/y".into()]);
        p.set_checked(MANAGED, "b/y", true, &["a/x".into(), "b/y".into()]);
        let rows = p.rows(MANAGED, &models, "BETA");
        assert_eq!(
            rows,
            vec![ModelRow {
                id: "b/y".into(),
                label: "Beta Y".into(),
                checked: true
            }]
        );
        assert_eq!(p.rows(MANAGED, &models, "").len(), 2);
    }

    #[test]
    fn order_is_managed_chatgpt_zai_endpoints() {
        assert!(provider_rank(crate::MANAGED) < provider_rank(crate::OPENAI));
        assert!(provider_rank(crate::OPENAI) < provider_rank(crate::ZAI));
        assert!(provider_rank(crate::ZAI) < provider_rank(crate::CUSTOM));
        assert_eq!(provider_rank(crate::LOCAL), provider_rank(crate::CUSTOM));
    }
}
