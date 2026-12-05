// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The preset or workflow Smart Decisions proposed for a record
//! (2026-12-05: a recommendation is saved with the transcription so it can be
//! found again). Kept in the entry (`suggestion`), so the record page
//! shows it again later; « Appliquer » or « Ignorer » clears it.

use serde_json::{json, Value};

use crate::{HistoryDb, Result};

const KEY: &str = "suggestion";

/// A proposal made for one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// `snippet:<id>` or `workflow:<id>`.
    pub candidate_id: String,
    pub label: String,
    /// What it does, in the preset's / workflow's own words.
    pub transformation: String,
    /// RFC 3339, when it was proposed.
    pub suggested_at: String,
}

impl HistoryDb {
    /// Keeps `suggestion` on record `id` (replaces the previous one).
    pub fn set_suggestion(&self, id: &str, suggestion: &Suggestion) -> Result<()> {
        self.persist_with(id, |entry, _| {
            entry[KEY] = json!({
                "candidateId": suggestion.candidate_id,
                "label": suggestion.label,
                "transformation": suggestion.transformation,
                "suggestedAt": suggestion.suggested_at,
            });
        })
    }

    /// Forgets the record's suggestion (applied or ignored). No-op without one.
    pub fn clear_suggestion(&self, id: &str) -> Result<()> {
        let Some((entry, _)) = self.load(id)? else {
            return Ok(());
        };
        if entry.get(KEY).is_none() {
            return Ok(());
        }
        self.persist_with(id, |entry, _| {
            if let Some(map) = entry.as_object_mut() {
                map.remove(KEY);
            }
        })
    }
}

/// The suggestion stored in an entry, if any.
pub(crate) fn suggestion_of(entry: &Value) -> Option<Suggestion> {
    let s = entry.get(KEY)?;
    let text = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let candidate_id = text("candidateId");
    if candidate_id.is_empty() {
        return None;
    }
    Some(Suggestion {
        candidate_id,
        label: text("label"),
        transformation: text("transformation"),
        suggested_at: text("suggestedAt"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_suggestion_reads_back_and_a_blank_one_is_none() {
        let entry = json!({ "suggestion": { "candidateId": "snippet:x", "label": "Code Brief", "transformation": "Résume", "suggestedAt": "t" } });
        let s = suggestion_of(&entry).unwrap();
        assert_eq!(
            (s.candidate_id.as_str(), s.label.as_str()),
            ("snippet:x", "Code Brief")
        );
        assert_eq!(
            suggestion_of(&json!({ "suggestion": { "candidateId": "" } })),
            None
        );
        assert_eq!(suggestion_of(&json!({})), None);
    }
}
