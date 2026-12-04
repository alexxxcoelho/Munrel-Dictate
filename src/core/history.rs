// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Dictation history: the Munrel history (`history.db`, shared with the other
//! Munrel apps of the same account through `munrel-history`), and the
//! one-time import of the JSON Lines file earlier versions of this app wrote.
//!
//! Every dictation is written by the engine (`munrel_live`) as one entry with
//! its audio (FLAC), its recognised text and, when Scribe cleaned it, the
//! cleaned version. This module holds the pure parts: reading the old file,
//! turning one of its lines into an entry, and the list rows.

use std::fs;
use std::path::{Path, PathBuf};

use munrel_live::scribe::{ProcessingStep, SCRIBE_STEP_MODE_ID};
use munrel_live::{CaptureKind, DeliveryOutcome, Record};
use serde::Deserialize;

/// Snippet length in the list.
pub const SNIPPET_CHARS: usize = 120;

/// One line of the history file of earlier versions (`history.jsonl`).
/// Unknown keys (the removed preset) are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LegacyEntry {
    pub id: String,
    /// RFC 3339, local offset included.
    pub created_at: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub transcription_ms: u64,
    /// What was delivered (after the cleanup).
    #[serde(default)]
    pub text: String,
    /// What the recogniser heard, when the cleanup changed it.
    #[serde(default)]
    pub raw_text: Option<String>,
}

/// Every readable line of `path`, oldest first. Unparsable lines (a torn
/// write after a crash) are skipped; a missing file is an empty history.
pub fn read_legacy(path: &Path) -> Vec<LegacyEntry> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<LegacyEntry>(line).ok())
        .collect()
}

/// Where the old file goes once imported (kept, renamed: never re-imported).
pub fn imported_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".imported");
    path.with_file_name(name)
}

/// The entry an old line becomes: a dictation without audio. An empty line
/// (a take that heard nothing) or an unsafe id is skipped. When the cleanup
/// changed the text, the recognised text is the Original and the delivered
/// text a Scribe version, as for a new dictation.
pub fn legacy_record(entry: &LegacyEntry) -> Option<Record> {
    let text = entry.text.trim();
    let id = entry.id.trim();
    if text.is_empty()
        || id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
    {
        return None;
    }
    let raw = entry
        .raw_text
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty() && *raw != text)
        .map(str::to_owned);
    let steps = match raw {
        Some(_) => vec![ProcessingStep {
            mode_id: SCRIBE_STEP_MODE_ID.into(),
            mode_name: "Scribe".into(),
            output_text: text.to_owned(),
            model_id: None,
            applied_at: entry.created_at.clone(),
            terms: Vec::new(),
            duration_ms: None,
        }],
        None => Vec::new(),
    };
    let language = match entry.language.trim() {
        "" | "auto" => None,
        code => Some(code.to_owned()),
    };
    Some(Record {
        id: id.to_owned(),
        kind: CaptureKind::Dictation,
        created_at: entry.created_at.clone(),
        text: text.to_owned(),
        raw_text: raw,
        language,
        duration_ms: entry.duration_ms,
        transcription_ms: entry.transcription_ms,
        // Older takes imported from the legacy history: the paste delay was not measured.
        delivery_ms: None,
        model: entry.model.clone(),
        segments: Vec::new(),
        diarized: false,
        steps,
        folder: None,
        delivery: DeliveryOutcome::default(),
    })
}

/// One line for the history list: whitespace collapsed, elided.
pub fn snippet(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SNIPPET_CHARS {
        return flat;
    }
    let mut out: String = flat.chars().take(SNIPPET_CHARS.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Case-insensitive substring match over the text.
pub fn matches(text: &str, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty() || text.to_lowercase().contains(&query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, text: &str, raw: Option<&str>) -> String {
        serde_json::json!({
            "id": id,
            "created_at": "2026-12-01T09:30:00+01:00",
            "preset": "email",
            "language": "fr",
            "model": "Parakeet",
            "duration_ms": 4_000,
            "transcription_ms": 300,
            "text": text,
            "raw_text": raw,
            "delivered": true,
        })
        .to_string()
    }

    #[test]
    fn the_old_file_is_read_oldest_first_and_torn_lines_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let body = format!(
            "{}\n{{torn\n{}\n",
            line("a", "un", None),
            line("b", "deux", None)
        );
        fs::write(&path, body).unwrap();
        let entries = read_legacy(&path);
        assert_eq!(
            entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(read_legacy(&dir.path().join("missing.jsonl")).is_empty());
        assert_eq!(
            imported_path(&path),
            dir.path().join("history.jsonl.imported")
        );
    }

    #[test]
    fn a_cleaned_dictation_keeps_both_versions() {
        let entry: LegacyEntry =
            serde_json::from_str(&line("a", "Bonjour à tous.", Some("euh bonjour à tous")))
                .unwrap();
        let record = legacy_record(&entry).expect("record");
        assert_eq!(record.kind, CaptureKind::Dictation);
        assert_eq!(record.text, "Bonjour à tous.");
        assert_eq!(record.raw_text.as_deref(), Some("euh bonjour à tous"));
        assert_eq!(record.steps.len(), 1);
        assert_eq!(record.steps[0].mode_id, SCRIBE_STEP_MODE_ID);
        assert_eq!(record.steps[0].output_text, "Bonjour à tous.");
        assert_eq!(record.language.as_deref(), Some("fr"));
        assert_eq!((record.duration_ms, record.transcription_ms), (4_000, 300));
    }

    #[test]
    fn a_raw_dictation_has_one_version() {
        let entry: LegacyEntry =
            serde_json::from_str(&line("a", "bonjour", Some("bonjour"))).unwrap();
        let record = legacy_record(&entry).expect("record");
        assert_eq!(record.raw_text, None);
        assert!(record.steps.is_empty());
    }

    #[test]
    fn empty_takes_and_unsafe_ids_are_not_imported() {
        let empty: LegacyEntry = serde_json::from_str(&line("a", "  ", None)).unwrap();
        assert!(legacy_record(&empty).is_none());
        let escape: LegacyEntry = serde_json::from_str(&line("../x", "texte", None)).unwrap();
        assert!(legacy_record(&escape).is_none());
        let auto: LegacyEntry =
            serde_json::from_str(&line("b", "texte", None).replace("\"fr\"", "\"auto\"")).unwrap();
        assert_eq!(legacy_record(&auto).unwrap().language, None);
    }

    #[test]
    fn snippets_are_flat_and_bounded() {
        let mut long = "mot ".repeat(100);
        long.push('\n');
        let snippet = snippet(&long);
        assert!(!snippet.contains('\n'));
        assert!(snippet.chars().count() <= SNIPPET_CHARS);
        assert!(snippet.ends_with('…'));
        assert!(matches("Réunion produit", "RÉUNION"));
        assert!(!matches("café", "email"));
        assert!(matches("café", "  "));
    }
}
