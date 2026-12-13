// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Reads: the history rail (completed entries grouped by kind) and one
//! record with its versions (the Original, each processing step, the edits).

use std::path::PathBuf;

use chrono::{DateTime, Local, Utc};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::text::{self, TimedTurn};
use crate::{HistoryDb, Result};

/// The rail group of an entry (« Dictées », « Réunions », « Ask »).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Dictation,
    Meeting,
    Ask,
}

/// One rail row.
#[derive(Debug, Clone)]
pub struct RailEntry {
    pub id: String,
    pub group: Group,
    pub title: String,
    pub created_at: String,
    /// Local `HH:MM` (`formatTime`).
    pub time: String,
}

/// One timed turn as the record page shows it.
#[derive(Debug, Clone)]
pub struct Turn {
    /// `mm:ss`.
    pub time: String,
    pub at_secs: u32,
    pub who: String,
    /// 1..4 colour slot.
    pub slot: u32,
}

#[derive(Debug, Clone)]
pub struct Share {
    pub name: String,
    pub pct: u32,
    pub slot: u32,
}

/// One version of the record's text. `kind` "raw" = the Original (the only
/// word-correctable one here), "preset" = a stage or a run's output.
#[derive(Debug, Clone)]
pub struct Version {
    pub id: String,
    pub label: String,
    pub kind: &'static str,
    pub meta: String,
    /// Stored text (verbatim).
    pub text: String,
    /// The text is a diarized transcript read as turns.
    pub timed: bool,
    /// What the page shows: turn texts (timed) or paragraphs.
    pub blocks: Vec<String>,
    /// How long the step that made it took (`durationMs`); `None` = not
    /// measured (the Original, older entries).
    pub duration_ms: Option<u64>,
}

/// One audio file of an entry (path on disk, base64 AES-GCM key if
/// encrypted), with its role (`main`, `microphone`, `system`, `source`,
/// `mixed`) and display label.
#[derive(Debug, Clone)]
pub struct TrackFile {
    pub path: PathBuf,
    pub key: Option<String>,
    pub role: String,
    pub label: Option<String>,
}

/// The audio of an entry. `path` / `key` are its first file (what a
/// single-track reader needs); `tracks` lists every file — a meeting's
/// microphone and system tracks, a multi-file import's sources — which
/// playback, export and re-transcription mix together.
#[derive(Debug, Clone)]
pub struct AudioPart {
    pub path: PathBuf,
    pub key: Option<String>,
    pub tracks: Vec<TrackFile>,
}

impl AudioPart {
    pub(crate) fn from_tracks(tracks: Vec<TrackFile>) -> Option<Self> {
        let first = tracks.first()?;
        Some(Self {
            path: first.path.clone(),
            key: first.key.clone(),
            tracks,
        })
    }

    /// The files to hear: a legacy pre-mixed meeting file alone when there
    /// is one, else every track (mixed on the fly when several).
    pub fn playback_tracks(&self) -> Vec<&TrackFile> {
        match self.tracks.iter().find(|t| t.role == "mixed") {
            Some(mixed) => vec![mixed],
            None => self.tracks.iter().collect(),
        }
    }

    /// Bytes on disk, every track.
    pub fn size_bytes(&self) -> u64 {
        self.tracks
            .iter()
            .filter_map(|t| std::fs::metadata(&t.path).ok())
            .map(|m| m.len())
            .sum()
    }
}

#[derive(Debug, Clone)]
pub struct Record {
    pub id: String,
    pub title: String,
    /// dictation | interview | meeting | lecture | note.
    pub kind: String,
    /// A voice message sent to the host app's chat.
    pub ask: bool,
    pub words: u32,
    pub duration_ms: u64,
    /// Stop → text ready (`transcriptionDurationMs`); `None` = not measured.
    pub transcription_ms: Option<u64>,
    /// Stop → text pasted (`deliveryLatencyMs`); `None` = not delivered or
    /// not measured.
    pub delivery_ms: Option<u64>,
    pub created_at: String,
    /// « aujourd’hui 09:30 » / « 12/11/2026 09:30 ».
    pub when: String,
    /// The entry's audio (every track), when it is on disk.
    pub audio: Option<AudioPart>,
    pub turns: Vec<Turn>,
    pub shares: Vec<Share>,
    /// Original first.
    pub versions: Vec<Version>,
    /// What Smart Decisions proposed for it, until applied or ignored.
    pub suggestion: Option<crate::Suggestion>,
}

fn is_ask(mode: &str, record_type: Option<&str>) -> bool {
    [Some(mode), record_type]
        .into_iter()
        .flatten()
        .any(|m| m.eq_ignore_ascii_case("ask") || m.eq_ignore_ascii_case("assistant"))
}

/// The rail group of an entry, with the « Réunions » layout setting on auto.
pub fn group_of(mode: &str, record_type: Option<&str>, is_meeting: bool, raw: &str) -> Group {
    if is_ask(mode, record_type) {
        return Group::Ask;
    }
    match munrel_store::infer_record_type(record_type, is_meeting, raw) {
        "meeting" | "interview" => Group::Meeting,
        _ => Group::Dictation,
    }
}

fn local(created_at: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(created_at)
        .ok()
        .map(|d| d.with_timezone(&Local))
}

fn time_label(created_at: &str) -> String {
    local(created_at)
        .map(|d| d.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// « aujourd’hui 09:30 », else the day then the time.
fn when_label(created_at: &str) -> String {
    when_label_with(created_at, |time| format!("aujourd’hui {time}"))
}

/// [`Record::when`] in the interface language: `today` turns the `HH:MM` of
/// a take made today into its label (« today 09:30 »); another day reads
/// `dd/mm/yyyy HH:MM`. The apps call it with their translation.
pub fn when_label_with(created_at: &str, today: impl Fn(&str) -> String) -> String {
    let Some(d) = local(created_at) else {
        return String::new();
    };
    if d.date_naive() == Local::now().date_naive() {
        today(&d.format("%H:%M").to_string())
    } else {
        d.format("%d/%m/%Y %H:%M").to_string()
    }
}

/// The user's title, else the one the AI gave it (`generatedTitle`, see
/// [`crate::HistoryDb::set_generated_title`]), else the dictated words' (the
/// raw transcript, never a preset's output), else the time.
fn title_of(artifact_title: &str, generated: &str, text_head: &str, created_at: &str) -> String {
    for given in [artifact_title.trim(), generated.trim()] {
        if !given.is_empty() {
            return given.to_string();
        }
    }
    text::title_from_text(text_head).unwrap_or_else(|| {
        local(created_at)
            .map(|d| d.format("%H:%M:%S").to_string())
            .unwrap_or_default()
    })
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// `raw_text` when set, else `text`.
pub(crate) fn raw_stage(entry: &Value) -> &str {
    match entry.get("rawText").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => raw,
        _ => str_of(entry, "text"),
    }
}

/// `(id, label)` per speaker.
type Speakers = Vec<(String, Option<String>)>;
/// `(speaker id, start ms, end ms)` per segment.
type SpeakerSegments = Vec<(String, u64, u64)>;

fn speakers_of(artifact: &Value) -> (Speakers, SpeakerSegments) {
    let speakers = artifact
        .get("speakers")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|s| {
                    (
                        str_of(s, "id").to_string(),
                        s.get("label").and_then(Value::as_str).map(str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let segments = artifact
        .get("speakerSegments")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|s| {
                    let n = |k: &str| s.get(k).and_then(Value::as_u64).unwrap_or(0);
                    (str_of(s, "speakerId").to_string(), n("startMs"), n("endMs"))
                })
                .collect()
        })
        .unwrap_or_default();
    (speakers, segments)
}

fn has_items(artifact: &Value, key: &str) -> bool {
    artifact
        .get(key)
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

/// Turns (named, merged) when the text is diarized (≥ 2 turns), else none.
pub(crate) fn named_turns(text_value: &str, artifact: &Value, duration_ms: u64) -> Vec<TimedTurn> {
    let turns = text::parse_timed_turns(text_value);
    if turns.len() < 2 {
        return Vec::new();
    }
    let (speakers, segments) = speakers_of(artifact);
    text::name_turns(&turns, &speakers, &segments, duration_ms)
}

/// The blocks a version shows and whether they are turns.
pub(crate) fn blocks_of(
    text_value: &str,
    artifact: &Value,
    duration_ms: u64,
) -> (Vec<String>, bool) {
    let turns = named_turns(text_value, artifact, duration_ms);
    if turns.is_empty() {
        (text::paragraphs(text_value), false)
    } else {
        (turns.into_iter().map(|t| t.text).collect(), true)
    }
}

/// Older rows that have no track rows (written before
/// `entry_audio_tracks` existed): the audio path stored in
/// the entry (`json` column), merged parts first. Never a file on disk.
fn audio_from_entry(entry: &Value) -> Option<AudioPart> {
    let meta = entry.get("metadata")?;
    let merged = meta
        .get("mergeSources")
        .and_then(Value::as_array)
        .and_then(|parts| {
            parts
                .iter()
                .map(|p| str_of(p, "copiedAudioPath"))
                .find(|p| !p.is_empty())
        });
    let path = merged.unwrap_or_else(|| str_of(meta, "audioPath"));
    if path.is_empty() {
        return None;
    }
    let key = meta
        .get("encryptionKey")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    let path = crate::audio::resolve_part(path)?;
    AudioPart::from_tracks(vec![TrackFile {
        path,
        key,
        role: "main".into(),
        label: None,
    }])
}

fn stamp(meta_kind: &str, at: &str) -> String {
    let time = time_label(at);
    if time.is_empty() {
        meta_kind.to_string()
    } else {
        format!("{meta_kind} · {time}")
    }
}

/// Original, stage outputs, completed runs, the current text — each text
/// once (Original always first).
fn versions_of(entry: &Value, artifact: &Value, duration_ms: u64) -> Vec<Version> {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Version> = Vec::new();
    let mut push = |out: &mut Vec<Version>,
                    id: String,
                    label: String,
                    kind: &'static str,
                    meta: String,
                    value: &str,
                    force: bool,
                    version_ms: Option<u64>| {
        let trimmed = value.trim().to_string();
        if !force && (trimmed.is_empty() || seen.contains(&trimmed)) {
            return;
        }
        seen.push(trimmed);
        let (blocks, timed) = blocks_of(value, artifact, version_ms.unwrap_or(duration_ms));
        out.push(Version {
            id,
            label,
            kind,
            meta,
            text: value.to_string(),
            timed,
            blocks,
            duration_ms: version_ms,
        });
    };
    push(
        &mut out,
        "raw".into(),
        "Original".into(),
        "raw",
        String::new(),
        raw_stage(entry),
        true,
        None,
    );
    // The text delivered at dictation time, kept when a later step replaced it.
    push(
        &mut out,
        "delivered".into(),
        "Dictée".into(),
        "preset",
        String::new(),
        str_of(entry, "deliveredText"),
        false,
        None,
    );
    if let Some(steps) = entry.get("processingSteps").and_then(Value::as_array) {
        for (i, step) in steps.iter().enumerate() {
            let mode_id = str_of(step, "modeId");
            let label = if mode_id == "budgie-scribe" || mode_id == "scribe" {
                "Scribe".to_string()
            } else if !str_of(step, "modeName").is_empty() {
                str_of(step, "modeName").to_string()
            } else if !mode_id.is_empty() {
                mode_id.to_string()
            } else {
                format!("Étape {}", i + 1)
            };
            // A re-transcription is always its own version, even when it
            // heard exactly the same words: the user asked for it.
            let again = mode_id == crate::retranscribe::RETRANSCRIPTION_STEP_ID;
            let meta = stamp(
                if again { "Re-transcription" } else { "Preset" },
                str_of(step, "appliedAt"),
            );
            let took = step.get("durationMs").and_then(Value::as_u64);
            push(
                &mut out,
                format!("step-{i}"),
                label,
                "preset",
                meta,
                str_of(step, "outputText"),
                again,
                took,
            );
        }
    }
    if let Some(runs) = artifact.get("workflowRuns").and_then(Value::as_array) {
        for (i, run) in runs.iter().enumerate() {
            let status = str_of(run, "status");
            if !status.is_empty() && status != "Completed" {
                continue;
            }
            let run_id = str_of(run, "runId");
            let id = if run_id.is_empty() {
                format!("run-{i}")
            } else {
                format!("run-{run_id}")
            };
            let label = [str_of(run, "workflowName"), str_of(run, "workflowId")]
                .into_iter()
                .find(|l| !l.is_empty())
                .map_or_else(|| format!("Exécution {}", i + 1), str::to_string);
            let at = [str_of(run, "completedAt"), str_of(run, "startedAt")]
                .into_iter()
                .find(|a| !a.is_empty())
                .unwrap_or("");
            push(
                &mut out,
                id,
                label,
                "preset",
                stamp("Workflow", at),
                str_of(run, "returnValue"),
                false,
                None,
            );
        }
    }
    push(
        &mut out,
        "current".into(),
        "Actuel".into(),
        "preset",
        String::new(),
        str_of(entry, "text"),
        false,
        None,
    );
    // Transcripts a « Re-transcrire » replaced (`transcriptVersions`), newest first.
    if let Some(archived) = artifact.get("transcriptVersions").and_then(Value::as_array) {
        for version in archived.iter().rev() {
            let number = version.get("number").and_then(Value::as_u64).unwrap_or(0);
            let meta = stamp("Archivée", str_of(version, "created_at"));
            push(
                &mut out,
                format!("archive-{number}"),
                format!("Transcription {number}"),
                "preset",
                meta,
                str_of(version, "text"),
                false,
                None,
            );
        }
    }
    out
}

/// One rail group as `HistoryDb::rail_pages` returns it: the group's total and
/// its newest `limit` entries (newest first).
#[derive(Debug, Clone)]
pub struct RailGroupPage {
    pub group: Group,
    /// Every completed entry of the group (« Dictées · 1 500 »).
    pub total: usize,
    pub entries: Vec<RailEntry>,
}

/// Rows the rail lists at most.
const RAIL_MAX: usize = 5000;

impl HistoryDb {
    /// The rail by pages: for each `(group, limit)`, the group's total and its
    /// newest `limit` entries. Grouping needs the start of the raw text
    /// (`group_of`), so one light pass classifies every row (no titles, no
    /// dates formatted), then only the listed rows are read in full. Ask for a
    /// larger limit to show more of a group (« Afficher plus »).
    pub fn rail_pages(&self, limits: &[(Group, usize)]) -> Result<Vec<RailGroupPage>> {
        let conn = self.ro()?;
        let mut pages: Vec<RailGroupPage> = limits
            .iter()
            .map(|&(group, _)| RailGroupPage {
                group,
                total: 0,
                entries: Vec::new(),
            })
            .collect();
        // Pass 1: classify, count, keep the ids of each group's first page.
        let mut wanted: Vec<(String, usize)> = Vec::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT id, mode, \
                    COALESCE(json_extract(json, '$.recordType'), json_extract(json, '$.record_type')), \
                    (COALESCE(json_array_length(artifact_json, '$.audioStems'), 0) > 0 \
                     OR COALESCE(json_array_length(artifact_json, '$.speakers'), 0) > 0), \
                    substr(COALESCE(NULLIF(raw_text, ''), text), 1, 4000) \
                 FROM entries WHERE status = 'completed' AND trim(text) <> '' \
                 ORDER BY created_at DESC, id DESC LIMIT {RAIL_MAX}"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let mode: String = r.get(1)?;
                let record_type: Option<String> = r.get::<_, Option<String>>(2).unwrap_or(None);
                let is_meeting: bool = r.get::<_, i64>(3)? != 0;
                let raw: String = r.get(4)?;
                let group = group_of(&mode, record_type.as_deref(), is_meeting, &raw);
                let Some(slot) = limits.iter().position(|&(g, _)| g == group) else {
                    continue;
                };
                pages[slot].total += 1;
                if pages[slot].total <= limits[slot].1 {
                    wanted.push((r.get(0)?, slot));
                }
            }
        }
        if wanted.is_empty() {
            return Ok(pages);
        }
        // Pass 2: titles and times of the listed rows only, in the same order.
        let placeholders = vec!["?"; wanted.len()].join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT id, created_at, substr(COALESCE(NULLIF(raw_text, ''), text), 1, 600), \
                COALESCE(json_extract(artifact_json, '$.title'), ''), COALESCE(json_extract(json, '$.generatedTitle'), '') \
             FROM entries WHERE id IN ({placeholders})"
        ))?;
        let mut details: std::collections::HashMap<String, (String, String, String, String)> = stmt
            .query_map(
                rusqlite::params_from_iter(wanted.iter().map(|(id, _)| id.as_str())),
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, Option<String>>(3)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                            r.get::<_, Option<String>>(4)
                                .unwrap_or(None)
                                .unwrap_or_default(),
                        ),
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        for (id, slot) in wanted {
            let Some((created_at, head, title, generated)) = details.remove(&id) else {
                continue;
            };
            let group = pages[slot].group;
            pages[slot].entries.push(RailEntry {
                group,
                title: title_of(&title, &generated, &head, &created_at),
                time: time_label(&created_at),
                id,
                created_at,
            });
        }
        Ok(pages)
    }

    /// Completed entries with text, newest first (5000 max).
    /// The notch stack reads `rail_pages` instead.
    pub fn rail(&self) -> Result<Vec<RailEntry>> {
        self.entries_where("?1 = ''", "")
    }

    /// The entries created in `[from, to)`, newest first (one day's list).
    pub fn rail_between(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<RailEntry>> {
        // `created_at` is RFC 3339 text and offsets may differ between
        // writers: the SQL bound is a day early, the exact cut is made on the
        // parsed instant.
        let coarse = (from - chrono::Duration::days(1)).to_rfc3339();
        let mut entries = self.entries_where("created_at >= ?1", &coarse)?;
        entries.retain(|e| {
            DateTime::parse_from_rfc3339(&e.created_at).is_ok_and(|at| {
                let at = at.with_timezone(&Utc);
                at >= from && at < to
            })
        });
        Ok(entries)
    }

    /// Completed entries matching `filter` (which reads `?1`), newest first.
    fn entries_where(&self, filter: &str, value: &str) -> Result<Vec<RailEntry>> {
        let conn = self.ro()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, created_at, mode, \
                COALESCE(json_extract(json, '$.recordType'), json_extract(json, '$.record_type')), \
                (COALESCE(json_array_length(artifact_json, '$.audioStems'), 0) > 0 \
                 OR COALESCE(json_array_length(artifact_json, '$.speakers'), 0) > 0), \
                substr(text, 1, 600), \
                substr(COALESCE(NULLIF(raw_text, ''), text), 1, 4000), \
                COALESCE(json_extract(artifact_json, '$.title'), ''), \
                COALESCE(json_extract(json, '$.generatedTitle'), '') \
             FROM entries WHERE status = 'completed' AND trim(text) <> '' AND {filter} \
             ORDER BY created_at DESC, id DESC LIMIT 5000"
        ))?;
        let rows = stmt.query_map(params![value], |r| {
            let id: String = r.get(0)?;
            let created_at: String = r.get(1)?;
            let mode: String = r.get(2)?;
            let record_type: Option<String> = r.get::<_, Option<String>>(3).unwrap_or(None);
            let is_meeting: bool = r.get::<_, i64>(4)? != 0;
            let raw: String = r.get(6)?;
            let title: String = r
                .get::<_, Option<String>>(7)
                .unwrap_or(None)
                .unwrap_or_default();
            let generated: String = r
                .get::<_, Option<String>>(8)
                .unwrap_or(None)
                .unwrap_or_default();
            Ok(RailEntry {
                group: group_of(&mode, record_type.as_deref(), is_meeting, &raw),
                title: title_of(&title, &generated, &raw, &created_at),
                time: time_label(&created_at),
                id,
                created_at,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The stored entry (`json` column, camelCase metadata)
    /// and its artifact (`artifact_json`, camelCase `HistoryArtifact`; `{}`
    /// when absent), as they were written. For readers that need fields the
    /// record page does not model (the meetings capabilities). `None` =
    /// unknown id.
    pub fn raw_entry(&self, id: &str) -> Result<Option<(Value, Value)>> {
        self.load(id)
    }

    /// `(id, created_at, duration_ms)` of every completed entry, newest
    /// first (list bound: 5000). Cheap: no text, no artifact.
    pub fn completed_summaries(&self) -> Result<Vec<(String, String, u64)>> {
        let conn = self.ro()?;
        let mut stmt = conn.prepare(
            "SELECT id, created_at, COALESCE(json_extract(json, '$.duration'), 0) \
             FROM entries WHERE status = 'completed' \
             ORDER BY created_at DESC, id DESC LIMIT 5000",
        )?;
        let rows = stmt.query_map([], |r| {
            let duration: i64 = r.get::<_, Option<i64>>(2).unwrap_or(None).unwrap_or(0);
            let created_at: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            Ok((r.get::<_, String>(0)?, created_at, duration.max(0) as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The stored entry (`json` column) and its rich artifact (`{}` when the
    /// row predates the artifact mirror).
    pub(crate) fn load(&self, id: &str) -> Result<Option<(Value, Value)>> {
        let conn = self.ro()?;
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT json, artifact_json FROM entries WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((json, artifact)) = row else {
            return Ok(None);
        };
        let entry: Value = serde_json::from_str(&json)?;
        let artifact = artifact
            .and_then(|a| serde_json::from_str::<Value>(&a).ok())
            .unwrap_or_else(|| Value::Object(Default::default()));
        Ok(Some((entry, artifact)))
    }

    /// One record as the record page reads it.
    pub fn record(&self, id: &str) -> Result<Option<Record>> {
        let Some((entry, artifact)) = self.load(id)? else {
            return Ok(None);
        };
        let audio = self.audio_part(id, &entry)?;
        Ok(Some(build_record(id, &entry, &artifact, audio)))
    }

    /// The entry's audio: its `entry_audio_tracks` rows (files that exist),
    /// else the path stored in the entry for older rows.
    pub(crate) fn audio_part(&self, id: &str, entry: &Value) -> Result<Option<AudioPart>> {
        let rows = {
            let conn = self.ro()?;
            match munrel_store::read_tracks(&conn, id) {
                Ok(rows) => rows,
                // A history.db no app has opened for writing since the
                // tracks table was added: no rows yet.
                Err(e) if e.to_string().contains("no such table") => Vec::new(),
                Err(e) => return Err(e.into()),
            }
        };
        if rows.is_empty() {
            return Ok(audio_from_entry(entry));
        }
        let folder = self.folder(id)?;
        let tracks = rows
            .into_iter()
            .filter_map(|row| {
                let saved = std::path::Path::new(&row.path);
                let path = if saved.is_absolute() {
                    crate::audio::resolve_part(&row.path)?
                } else {
                    let path = folder.join(saved);
                    path.is_file().then_some(path)?
                };
                Some(TrackFile {
                    path,
                    key: row.encryption_key,
                    role: row.role,
                    label: row.label,
                })
            })
            .collect();
        Ok(AudioPart::from_tracks(tracks))
    }
}

pub(crate) fn build_record(
    id: &str,
    entry: &Value,
    artifact: &Value,
    audio: Option<AudioPart>,
) -> Record {
    let duration_ms = entry.get("duration").and_then(Value::as_u64).unwrap_or(0);
    let created_at = str_of(entry, "createdAt").to_string();
    let original = raw_stage(entry);
    let record_type = entry.get("recordType").and_then(Value::as_str);
    let is_meeting = has_items(artifact, "audioStems") || has_items(artifact, "speakers");
    let ask = is_ask(str_of(entry, "mode"), record_type);
    let kind = munrel_store::infer_record_type(record_type, is_meeting, original).to_string();
    let named = named_turns(original, artifact, duration_ms);
    let mut slots: Vec<String> = Vec::new();
    let turns = named
        .iter()
        .map(|t| {
            let slot = match slots.iter().position(|s| *s == t.speaker) {
                Some(i) => i,
                None => {
                    slots.push(t.speaker.clone());
                    slots.len() - 1
                }
            };
            Turn {
                time: text::clock_label(t.start_ms),
                at_secs: (t.start_ms / 1000) as u32,
                who: t.speaker.clone(),
                slot: (slot % 4) as u32 + 1,
            }
        })
        .collect();
    let shares = text::speaker_shares(&named, duration_ms)
        .into_iter()
        .map(|(name, pct, slot)| Share { name, pct, slot })
        .collect();
    let words = entry
        .get("wordCount")
        .and_then(Value::as_u64)
        .map(|w| w as u32)
        .unwrap_or_else(|| text::word_count(str_of(entry, "text")));
    Record {
        id: id.to_string(),
        title: title_of(
            str_of(artifact, "title"),
            str_of(entry, "generatedTitle"),
            raw_stage(entry),
            &created_at,
        ),
        kind,
        ask,
        words,
        duration_ms,
        transcription_ms: entry.get("transcriptionDurationMs").and_then(Value::as_u64),
        delivery_ms: entry
            .get(crate::delivery::LATENCY_KEY)
            .and_then(Value::as_u64),
        when: when_label(&created_at),
        created_at,
        audio,
        turns,
        shares,
        versions: versions_of(entry, artifact, duration_ms),
        suggestion: crate::suggestion::suggestion_of(entry),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn groups() {
        assert_eq!(group_of("assistant", None, false, "x"), Group::Ask);
        assert_eq!(group_of("Recording", None, true, "x"), Group::Meeting);
        assert_eq!(
            group_of("Recording", Some("dictation"), true, "x"),
            Group::Dictation
        );
        assert_eq!(
            group_of("Recording", None, false, "[00:00] A: x\n[00:05] B: y"),
            Group::Meeting
        );
    }

    #[test]
    fn rail_pages_count_every_row_and_list_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE entries (id TEXT PRIMARY KEY, created_at TEXT, mode TEXT, status TEXT, \
                 text TEXT, raw_text TEXT, json TEXT, artifact_json TEXT);",
            )
            .unwrap();
            for i in 0..5 {
                conn.execute(
                    "INSERT INTO entries VALUES (?1, ?2, 'Recording', 'completed', ?3, '', '{}', '{}')",
                    params![format!("d{i}"), format!("2026-11-0{}T10:00:00Z", i + 1), format!("Dictée {i}")],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO entries VALUES ('a0', '2026-11-09T10:00:00Z', 'assistant', 'completed', 'Question', '', '{}', '{}')",
                [],
            )
            .unwrap();
            // Not listed: still running, or empty.
            conn.execute(
                "INSERT INTO entries VALUES ('x', '2026-11-10T10:00:00Z', 'Recording', 'recording', 'x', '', '{}', '{}')",
                [],
            )
            .unwrap();
        }
        let db = HistoryDb::open(&path, dir.path()).unwrap();
        let pages = db
            .rail_pages(&[(Group::Dictation, 2), (Group::Meeting, 2), (Group::Ask, 2)])
            .unwrap();
        assert_eq!(pages[0].total, 5);
        let ids: Vec<&str> = pages[0].entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["d4", "d3"]);
        assert_eq!((pages[1].total, pages[1].entries.len()), (0, 0));
        assert_eq!((pages[2].total, pages[2].entries[0].id.as_str()), (1, "a0"));
    }

    #[test]
    fn versions_are_unique_and_original_first() {
        let entry = json!({
            "id": "1", "text": "Bonjour Julien.", "rawText": null, "duration": 6000,
            "processingSteps": [
                { "modeId": "transcription", "modeName": "Transcription", "outputText": "bonjour julien" },
                { "modeId": "email", "modeName": "Email", "outputText": "Bonjour Julien." }
            ],
        });
        let record = build_record("1", &entry, &json!({}), None);
        let ids: Vec<&str> = record.versions.iter().map(|v| v.id.as_str()).collect();
        // rawText is null: the Original is `text`; the identical step and
        // current are dropped, the transcription stage differs.
        assert_eq!(ids, ["raw", "step-0"]);
        assert_eq!(record.versions[0].blocks, ["Bonjour Julien."]);
    }
}
