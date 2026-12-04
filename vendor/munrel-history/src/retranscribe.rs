// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! « Re-transcrire… » written back into the entry as a **new version**, on
//! the history.db row only. Nothing that exists is replaced:
//!
//! - the Original (`rawText`, the first transcription) and every processing
//!   step (Scribe, presets, workflows, earlier re-transcriptions) stay as
//!   they are, in their order;
//! - the new transcription is appended as a `retranscription` step
//!   (« Transcription N »: the Original is 1, the first re-transcription 2…),
//!   followed by its Scribe step when Scribe ran;
//! - `text` (the current version) becomes the newest new stage; word count,
//!   `transformed`, model and language follow;
//! - a diarized re-transcription replaces the artifact's speakers and turns.
//!
//! Older entries may still carry `artifact.transcriptVersions` (the texts the
//! previous in-place rule archived): the record page keeps listing them.
//!
//! Decoding the audio is the caller's (it owns the speech engine): this
//! module only writes what came out.

use serde_json::{json, Value};

use crate::text::word_count;
use crate::{err, Error, HistoryDb, Result};

pub const TRANSCRIPTION_STEP_ID: &str = "transcription";
pub const SCRIBE_STEP_ID: &str = "budgie-scribe";
pub const HISTORY_MERGE_STEP_ID: &str = "history-merge";
/// A re-transcription's step (« Transcription N »).
pub const RETRANSCRIPTION_STEP_ID: &str = "retranscription";

/// What a re-transcription produced.
#[derive(Debug, Clone, Default)]
pub struct Retranscription {
    /// The engine's text (after filters and speaker rendering, before Scribe).
    pub raw_text: String,
    /// The Scribe step (a `processingSteps[]` item, camelCase) when it ran.
    pub scribe_step: Option<Value>,
    /// Detected or forced language; `None` = `auto`.
    pub language: Option<String>,
    /// The model / engine that produced `raw_text`.
    pub model: String,
    /// `(speakers, speakerSegments)` of the artifact when the speakers were
    /// told apart; `None` leaves the artifact's speakers as they are.
    pub speakers: Option<(Vec<Value>, Vec<Value>)>,
}

impl Retranscription {
    /// The newest new stage: Scribe's output when it ran, else the raw text.
    pub fn newest_text(&self) -> String {
        self.scribe_step
            .as_ref()
            .and_then(|step| step.get("outputText").and_then(Value::as_str))
            .filter(|text| !text.trim().is_empty())
            .map_or_else(|| self.raw_text.clone(), str::to_string)
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Appends the re-transcription to the entry JSON as a new version.
pub(crate) fn apply(entry: &mut Value, outcome: &Retranscription, now: &str) {
    if !entry.get("processingSteps").is_some_and(Value::is_array) {
        entry["processingSteps"] = json!([]);
    }
    let Some(steps) = entry["processingSteps"].as_array_mut() else {
        return;
    };
    // The Original is transcription 1; each earlier re-transcription counts.
    let number = 2 + steps
        .iter()
        .filter(|s| str_of(s, "modeId") == RETRANSCRIPTION_STEP_ID)
        .count();
    steps.push(json!({
        "modeId": RETRANSCRIPTION_STEP_ID,
        "modeName": (format!("Transcription {number}")),
        "outputText": (outcome.raw_text.clone()),
        "modelId": (outcome.model.clone()),
        "language": (outcome.language.clone().unwrap_or_else(|| "auto".into())),
        "appliedAt": now,
    }));
    if let Some(mut scribe) = outcome.scribe_step.clone() {
        if scribe.is_object() {
            scribe["modeName"] = json!(format!("Scribe · Transcription {number}"));
            if scribe.get("appliedAt").is_none() {
                scribe["appliedAt"] = json!(now);
            }
        }
        steps.push(scribe);
    }
    let text = outcome.newest_text();
    entry["wordCount"] = json!(word_count(&text));
    entry["text"] = json!(text);
    entry["transformed"] = json!(true);
    entry["transcriptionModel"] = json!(outcome.model);
    entry["language"] = json!(outcome.language.clone().unwrap_or_else(|| "auto".into()));
}

impl HistoryDb {
    /// Writes a re-transcription into entry `id` (see the module doc).
    /// Returns the entry's new current text. Refuses an empty transcription
    /// (the old text stays) and an entry still being processed.
    pub fn apply_retranscription(&self, id: &str, outcome: &Retranscription) -> Result<String> {
        if outcome.raw_text.trim().is_empty() {
            return err("la re-transcription n’a produit aucun texte ; l’ancienne transcription est conservée");
        }
        let (entry, _) = self
            .load(id)?
            .ok_or_else(|| Error(format!("entrée introuvable : {id}")))?;
        let status = str_of(&entry, "status");
        if !status.is_empty() && status != "completed" {
            return err(format!(
                "l’enregistrement est encore en traitement ({status})"
            ));
        }
        let now = chrono::Utc::now().to_rfc3339();
        let mut text = String::new();
        self.persist_with(id, |entry, artifact| {
            apply(entry, outcome, &now);
            if let Some((speakers, segments)) = &outcome.speakers {
                artifact["speakers"] = Value::Array(speakers.clone());
                artifact["speakerSegments"] = Value::Array(segments.clone());
            }
            text = str_of(entry, "text").to_string();
        })?;
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(raw: &str, scribe: Option<&str>) -> Retranscription {
        Retranscription {
            raw_text: raw.into(),
            scribe_step: scribe.map(
                |s| json!({ "modeId": SCRIBE_STEP_ID, "modeName": "Scribe", "outputText": s }),
            ),
            language: Some("fr".into()),
            model: "Cohere".into(),
            speakers: None,
        }
    }

    #[test]
    fn a_retranscription_is_a_new_version_and_keeps_every_other() {
        let mut entry = json!({
            "text": "Résumé.", "rawText": "salu", "transcriptionModel": "Whisper",
            "processingSteps": [
                { "modeId": "transcription", "outputText": "salu" },
                { "modeId": "budgie-scribe", "outputText": "Salu." },
                { "modeId": "summary", "modeName": "Résumé", "outputText": "Résumé." }
            ]
        });
        apply(&mut entry, &outcome("salut", Some("Salut !")), "now");
        let ids: Vec<&str> = entry["processingSteps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| str_of(s, "modeId"))
            .collect();
        assert_eq!(
            ids,
            [
                "transcription",
                "budgie-scribe",
                "summary",
                "retranscription",
                "budgie-scribe"
            ]
        );
        assert_eq!(entry["processingSteps"][3]["modeName"], "Transcription 2");
        assert_eq!(entry["processingSteps"][3]["outputText"], "salut");
        assert_eq!(
            entry["processingSteps"][4]["modeName"],
            "Scribe · Transcription 2"
        );
        // The Original stays; the new text is the current one.
        assert_eq!(entry["rawText"], "salu");
        assert_eq!(entry["text"], "Salut !");
        assert_eq!(entry["transcriptionModel"], "Cohere");
    }

    #[test]
    fn each_retranscription_gets_the_next_number() {
        let mut entry = json!({ "text": "a", "rawText": "a" });
        apply(&mut entry, &outcome("b", None), "t1");
        apply(&mut entry, &outcome("b", None), "t2");
        let names: Vec<&str> = entry["processingSteps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| str_of(s, "modeName"))
            .collect();
        assert_eq!(names, ["Transcription 2", "Transcription 3"]);
        assert_eq!(entry["text"], "b");
    }
}
