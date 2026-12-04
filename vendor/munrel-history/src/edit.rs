// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Writes: a word fix of the Original, the record type, deletion.
//!
//! * Word fix: the correction is applied on the content word spans of the
//!   Original (the `raw` version), then written back as an edit of that
//!   version.
//! * Record type: `recordType` on the entry.
//! * Persist: the history.db row only (the entry and its artifact in
//!   `artifact_json`); the database is the only record.
//! * Delete: the DB row and its track rows, then the folders holding the
//!   entry's audio, only inside `recordings/`.

use std::fs;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::record::{blocks_of, raw_stage};
use crate::text::{content_word_spans, word_count};
use crate::{err, Error, HistoryDb, Result, RECORD_TYPES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixScope {
    /// « Seulement ici »: the clicked occurrence.
    Here,
    /// « Partout »: every whole-word occurrence of the record (when ≥ 2).
    Everywhere,
}

/// A word fix as the record page reports it: the block it was made in and
/// the byte range of the replaced words in that block.
#[derive(Debug, Clone)]
pub struct WordFix {
    pub version_id: String,
    pub block: usize,
    pub start: usize,
    pub end: usize,
    pub original: String,
    pub next: String,
    pub scope: FixScope,
}

/// Punctuation that may follow a whole word.
const TRAILING: &str = ",.;:!?»";

/// Starts (span index) of whole-word occurrences of `words` in the spans.
fn occurrences(text: &str, spans: &[(usize, usize)], words: &[&str]) -> Vec<usize> {
    let n = words.len();
    if n == 0 || spans.len() < n {
        return Vec::new();
    }
    (0..=spans.len() - n)
        .filter(|&k| {
            (0..n).all(|j| {
                let w = &text[spans[k + j].0..spans[k + j].1];
                if j + 1 < n {
                    return w == words[j];
                }
                w == words[j]
                    || (w.starts_with(words[j])
                        && w[words[j].len()..]
                            .chars()
                            .next()
                            .is_some_and(|c| TRAILING.contains(c)))
            })
        })
        .collect()
}

/// The stored text after the fix, and how many occurrences changed.
pub(crate) fn apply_fix(
    text: &str,
    timed: bool,
    blocks: &[String],
    fix: &WordFix,
) -> Result<(String, usize)> {
    let block = blocks
        .get(fix.block)
        .ok_or_else(|| Error("bloc inconnu".into()))?;
    if block.get(fix.start..fix.end) != Some(fix.original.as_str()) {
        return err("le texte affiché a changé, rechargez l’enregistrement");
    }
    let words: Vec<&str> = fix.original.split_whitespace().collect();
    if words.is_empty() {
        return err("aucun mot à corriger");
    }
    let spans = content_word_spans(text, timed);
    let shown: Vec<&str> = blocks.iter().flat_map(|b| b.split_whitespace()).collect();
    if shown.len() != spans.len()
        || shown
            .iter()
            .zip(&spans)
            .any(|(w, &(s, e))| *w != &text[s..e])
    {
        // Never rewrite a text through a guess.
        return err("les mots affichés ne correspondent pas au texte enregistré");
    }
    let ordinal = blocks[..fix.block]
        .iter()
        .map(|b| b.split_whitespace().count())
        .sum::<usize>()
        + block[..fix.start].split_whitespace().count();
    let all = occurrences(text, &spans, &words);
    let targets: Vec<usize> = if fix.scope == FixScope::Everywhere && all.len() >= 2 {
        all
    } else {
        vec![ordinal]
    };
    let mut out = text.to_string();
    for &k in targets.iter().rev() {
        let start = spans[k].0;
        let last = spans[k + words.len() - 1];
        // Only the word part matched: a trailing punctuation mark stays.
        let end = (last.0 + words[words.len() - 1].len()).min(last.1);
        out.replace_range(start..end, &fix.next);
    }
    Ok((out, targets.len()))
}

fn same_stage(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

/// Replaces the raw stage of the entry JSON.
fn edit_raw(entry: &mut Value, new_text: &str) {
    let old_raw = raw_stage(entry).to_string();
    let text = entry
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    entry["rawText"] = json!(new_text);
    if let Some(steps) = entry
        .get_mut("processingSteps")
        .and_then(Value::as_array_mut)
    {
        for step in steps {
            let mirrors = step.get("modeId").and_then(Value::as_str) == Some("transcription")
                && same_stage(
                    step.get("outputText").and_then(Value::as_str).unwrap_or(""),
                    &old_raw,
                );
            if mirrors {
                step["outputText"] = json!(new_text);
            }
        }
    }
    if same_stage(&text, &old_raw) && text != new_text {
        entry["text"] = json!(new_text);
        entry["wordCount"] = json!(word_count(new_text));
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

impl HistoryDb {
    /// Rewrites one entry's row (entry + whole artifact) in history.db.
    fn persist(&self, id: &str, mutate: impl FnOnce(&mut Value)) -> Result<()> {
        self.persist_with(id, |entry, _| mutate(entry))
    }

    /// [`Self::persist`] when the change also touches the artifact (its
    /// speakers, its archived transcripts). `mutate` gets (entry, artifact);
    /// the artifact's `entry` is overwritten with the entry afterwards.
    pub(crate) fn persist_with(
        &self,
        id: &str,
        mutate: impl FnOnce(&mut Value, &mut Value),
    ) -> Result<()> {
        let (db_entry, db_artifact) = self
            .load(id)?
            .ok_or_else(|| Error(format!("entrée introuvable : {id}")))?;
        let mut artifact = if db_artifact.get("entry").is_some() {
            db_artifact
        } else {
            json!({ "schemaVersion": 2, "createdAt": now(), "entry": db_entry.clone() })
        };
        // The `json` column is the entry as last written by anyone.
        let mut entry = db_entry;
        mutate(&mut entry, &mut artifact);
        artifact["entry"] = entry.clone();
        artifact["updatedAt"] = json!(now());
        let s = |k: &str| {
            entry
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let n = |k: &str| entry.get(k).and_then(Value::as_i64);
        let record = munrel_store::RecordingRecord {
            id: id.to_string(),
            created_at: s("createdAt"),
            mode: s("mode"),
            mode_name: s("modeName"),
            status: s("status"),
            text: s("text"),
            raw_text: entry
                .get("rawText")
                .and_then(Value::as_str)
                .map(str::to_string),
            word_count: n("wordCount").unwrap_or(0),
            duration_ms: n("duration").unwrap_or(0),
            transcription_duration_ms: n("transcriptionDurationMs"),
            language: s("language"),
            transcription_model: s("transcriptionModel"),
            ai_model: s("aiModel"),
            json: serde_json::to_string(&entry)?,
            artifact_json: Some(serde_json::to_string(&artifact)?),
        };
        self.rw()?.upsert(&record)?;
        Ok(())
    }

    /// A word fix of the Original. Returns the occurrences changed.
    pub fn fix_word(&self, id: &str, fix: &WordFix) -> Result<usize> {
        if fix.version_id != "raw" {
            return self.fix_version_word(id, fix);
        }
        let (entry, artifact) = self
            .load(id)?
            .ok_or_else(|| Error(format!("entrée introuvable : {id}")))?;
        let duration = entry.get("duration").and_then(Value::as_u64).unwrap_or(0);
        let text = raw_stage(&entry).to_string();
        let (blocks, timed) = blocks_of(&text, &artifact, duration);
        let (new_text, count) = apply_fix(&text, timed, &blocks, fix)?;
        if new_text.trim().is_empty() {
            return err("le texte corrigé ne peut pas être vide");
        }
        if new_text != text {
            self.persist(id, |entry| edit_raw(entry, &new_text))?;
        }
        Ok(count)
    }

    /// A word fix in a version other than the Original: a processing step
    /// (« step-N »: a preset, an LLM run, a translation, a re-transcription)
    /// or the current text (« current »). The page shows such a version as
    /// one text (its paragraphs joined by a blank line, block 0): the fix is
    /// made on that text, which becomes the step's output. When the step held
    /// the current text, the current text follows.
    fn fix_version_word(&self, id: &str, fix: &WordFix) -> Result<usize> {
        let (entry, artifact) = self
            .load(id)?
            .ok_or_else(|| Error(format!("entrée introuvable : {id}")))?;
        let duration = entry.get("duration").and_then(Value::as_u64).unwrap_or(0);
        let step = match fix.version_id.strip_prefix("step-") {
            Some(n) => Some(
                n.parse::<usize>()
                    .map_err(|_| Error("version inconnue".into()))?,
            ),
            None if fix.version_id == "current" => None,
            None => return err("cette version ne se corrige pas"),
        };
        let text = match step {
            Some(index) => entry
                .get("processingSteps")
                .and_then(Value::as_array)
                .and_then(|steps| steps.get(index))
                .and_then(|s| s.get("outputText"))
                .and_then(Value::as_str)
                .ok_or_else(|| Error("version introuvable".into()))?
                .to_string(),
            None => entry
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        let (blocks, _) = blocks_of(&text, &artifact, duration);
        let whole = blocks.join("\n\n");
        let single = [whole.clone()];
        let shown_fix = WordFix {
            block: 0,
            ..fix.clone()
        };
        let (new_text, count) = apply_fix(&whole, false, &single, &shown_fix)?;
        if new_text.trim().is_empty() {
            return err("le texte corrigé ne peut pas être vide");
        }
        if new_text == whole {
            return Ok(count);
        }
        self.persist(id, |entry| {
            let current = entry
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(index) = step {
                if let Some(step) = entry
                    .get_mut("processingSteps")
                    .and_then(Value::as_array_mut)
                    .and_then(|s| s.get_mut(index))
                {
                    step["outputText"] = json!(new_text);
                }
            }
            if step.is_none() || same_stage(&current, &text) {
                entry["text"] = json!(new_text);
                entry["wordCount"] = json!(word_count(&new_text));
            }
        })?;
        Ok(count)
    }

    /// A transformation applied to the record: its output becomes a new version
    /// (`processingSteps[]`, shown by the record page) and the current text.
    pub fn append_applied(
        &self,
        id: &str,
        mode_id: &str,
        mode_name: &str,
        input: &str,
        output: &str,
    ) -> Result<()> {
        self.append_applied_timed(id, mode_id, mode_name, input, output, None)
    }

    /// [`Self::append_applied`] with how long the transformation took
    /// (`durationMs`, shown under the version).
    pub fn append_applied_timed(
        &self,
        id: &str,
        mode_id: &str,
        mode_name: &str,
        input: &str,
        output: &str,
        duration_ms: Option<u64>,
    ) -> Result<()> {
        if output.trim().is_empty() {
            return err("le résultat est vide");
        }
        self.persist(id, |entry| {
            let mut step = json!({
                "modeId": mode_id,
                "modeName": mode_name,
                "inputText": input,
                "outputText": output,
                "appliedAt": now(),
            });
            if let Some(ms) = duration_ms {
                step["durationMs"] = json!(ms);
            }
            // The text the step replaces is kept once (`deliveredText`) when it
            // is no other version (neither the raw transcript nor a step's
            // output): the text pasted at dictation time — a live Scribe
            // clean-up, a preset — would otherwise vanish from the versions
            // and the new step would look like it merely replaced it.
            if entry.get("deliveredText").is_none() {
                let previous = entry
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let raw = entry
                    .get("rawText")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let in_steps = entry
                    .get("processingSteps")
                    .and_then(Value::as_array)
                    .is_some_and(|s| {
                        s.iter().any(|st| {
                            st.get("outputText").and_then(Value::as_str).map(str::trim)
                                == Some(previous.as_str())
                        })
                    });
                if !previous.is_empty() && previous != raw && !in_steps {
                    entry["deliveredText"] = json!(previous);
                }
            }
            match entry
                .get_mut("processingSteps")
                .and_then(Value::as_array_mut)
            {
                Some(steps) => steps.push(step),
                None => entry["processingSteps"] = json!([step]),
            }
            entry["text"] = json!(output);
            entry["wordCount"] = json!(word_count(output));
        })
    }

    /// Processing step `index` of record `id` (the version « step-<index> »):
    /// the snippet / workflow id that made it and the text it was applied to
    /// (« Relancer » applies it again on that text).
    pub fn step(&self, id: &str, index: usize) -> Result<Option<(String, String)>> {
        let Some((entry, _)) = self.load(id)? else {
            return Ok(None);
        };
        let step = entry
            .get("processingSteps")
            .and_then(Value::as_array)
            .and_then(|steps| steps.get(index))
            .cloned();
        Ok(step.map(|step| {
            let text = |k: &str| {
                step.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            (text("modeId"), text("inputText"))
        }))
    }

    /// « Supprimer la version » of step `index`: the step goes; when it held
    /// the current text, the current text becomes the previous step's output
    /// (or the raw transcript).
    pub fn delete_step(&self, id: &str, index: usize) -> Result<()> {
        self.persist(id, |entry| {
            let raw = entry
                .get("rawText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let delivered = entry
                .get("deliveredText")
                .and_then(Value::as_str)
                .map(str::to_string);
            let Some(steps) = entry
                .get_mut("processingSteps")
                .and_then(Value::as_array_mut)
            else {
                return;
            };
            if index >= steps.len() {
                return;
            }
            let removed = steps.remove(index);
            let previous = steps
                .last()
                .and_then(|s| s.get("outputText"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let removed_text = removed
                .get("outputText")
                .and_then(Value::as_str)
                .unwrap_or("");
            if entry.get("text").and_then(Value::as_str) == Some(removed_text) {
                let fallback = previous.or(delivered).unwrap_or(raw);
                entry["wordCount"] = json!(word_count(&fallback));
                entry["text"] = json!(fallback);
            }
        })
    }

    /// The record type picked on the record page (`None` clears it).
    pub fn set_record_type(&self, id: &str, kind: Option<&str>) -> Result<()> {
        if let Some(kind) = kind {
            if !RECORD_TYPES.contains(&kind) {
                return err(format!("type inconnu : {kind}"));
            }
        }
        self.persist(id, |entry| match kind {
            Some(kind) => entry["recordType"] = json!(kind),
            None => {
                if let Some(map) = entry.as_object_mut() {
                    map.remove("recordType");
                }
            }
        })
    }

    /// Deletes the entry: its history.db row and track rows, then its
    /// folder and the folders of its audio tracks. What other features of
    /// the host app keep about the record is theirs to clean up.
    /// Gives the space of deleted entries back to the disk (VACUUM).
    pub fn compact(&self) -> Result<()> {
        self.rw()?.vacuum()?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let folder = self.folder(id)?;
        let mut dirs: Vec<PathBuf> = vec![folder];
        if let Some((entry, _)) = self.load(id)? {
            if let Some(audio) = self.audio_part(id, &entry)? {
                for track in &audio.tracks {
                    if let Some(parent) = track.path.parent() {
                        if !dirs.iter().any(|d| d == parent) {
                            dirs.push(parent.to_path_buf());
                        }
                    }
                }
            }
        }
        self.rw()?.delete(id)?;
        let root = fs::canonicalize(&self.recordings).ok();
        for dir in dirs {
            let inside = match (fs::canonicalize(&dir), &root) {
                (Ok(dir), Some(root)) => dir.starts_with(root) && dir != *root,
                _ => false,
            };
            if inside {
                fs::remove_dir_all(&dir)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(
        block: usize,
        start: usize,
        end: usize,
        original: &str,
        next: &str,
        scope: FixScope,
    ) -> WordFix {
        WordFix {
            version_id: "raw".into(),
            block,
            start,
            end,
            original: original.into(),
            next: next.into(),
            scope,
        }
    }

    #[test]
    fn fix_here_and_everywhere_in_turns() {
        let text = "[00:00] [Speaker 1]: la maquete, ok\n[00:05] [Speaker 2]: une maquete";
        let blocks = vec!["la maquete, ok".to_string(), "une maquete".to_string()];
        let (here, n) = apply_fix(
            text,
            true,
            &blocks,
            &fix(1, 4, 11, "maquete", "maquette", FixScope::Here),
        )
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            here,
            "[00:00] [Speaker 1]: la maquete, ok\n[00:05] [Speaker 2]: une maquette"
        );
        let (all, n) = apply_fix(
            text,
            true,
            &blocks,
            &fix(1, 4, 11, "maquete", "maquette", FixScope::Everywhere),
        )
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            all,
            "[00:00] [Speaker 1]: la maquette, ok\n[00:05] [Speaker 2]: une maquette"
        );
    }

    #[test]
    fn mismatch_is_refused() {
        let blocks = vec!["autre texte".to_string()];
        assert!(apply_fix(
            "un texte",
            false,
            &blocks,
            &fix(0, 0, 5, "autre", "x", FixScope::Here)
        )
        .is_err());
    }

    #[test]
    fn raw_edit_follows_text() {
        let mut entry = json!({ "text": "a b", "rawText": null, "processingSteps": [{ "modeId": "transcription", "outputText": "a b" }] });
        edit_raw(&mut entry, "a c");
        assert_eq!(entry["rawText"], "a c");
        assert_eq!(entry["text"], "a c");
        assert_eq!(entry["processingSteps"][0]["outputText"], "a c");
        assert_eq!(entry["wordCount"], 2);
    }
}
