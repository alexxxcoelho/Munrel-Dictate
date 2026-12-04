// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The finished take, and its write into the history.
//!
//! The history database is the only record: the entry row of `history.db`
//! (`munrel_store::HistoryStore`) carries the entry (`json`, camelCase
//! metadata) and the whole artifact (`artifact_json`, `HistoryArtifact`
//! schema 2); the audio files are rows of `entry_audio_tracks`. No
//! `history.json` is written.
//!
//! Audio: FLAC only, in `recordings/<id>/`. A dictation or a single import
//! is one `audio.flac`; a meeting keeps its two tracks apart
//! (`microphone.flac`, `system.flac`, no mixed copy: readers mix on the
//! fly); a multi-file import keeps one `track-NN.flac` per file. The
//! capture's recovery WAVs only live during the take and are removed once
//! the entry is saved.
//!
//! Not handled here: encryption of the audio, page projection, memory
//! ingestion, and change notifications. A host reads new rows from
//! `history.db` on its own schedule.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::delivery::DeliveryOutcome;
use crate::error::LiveError;
use crate::scribe::ProcessingStep;
use crate::types::TranscriptionSegment;

/// What produced the take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureKind {
    /// Microphone (or a single chosen source): dictation.
    Dictation,
    /// Microphone + system audio, live turns per track.
    Meeting,
    /// An audio file.
    Import,
}

impl CaptureKind {
    /// `recordType` on the entry; `None` lets the reader infer it, as for imports.
    pub fn record_type(self) -> Option<&'static str> {
        match self {
            Self::Dictation => Some("dictation"),
            Self::Meeting => Some("meeting"),
            Self::Import => None,
        }
    }
}

/// The result of one take or one import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub kind: CaptureKind,
    pub created_at: String,
    /// Kept text (after filters, diarization rendering and Scribe).
    pub text: String,
    /// Text before Scribe; `None` when Scribe did not change anything.
    pub raw_text: Option<String>,
    pub language: Option<String>,
    pub duration_ms: u64,
    /// Stop → text ready (or the whole import), wall clock.
    pub transcription_ms: u64,
    /// Stop → text pasted / copied (a dictation that was delivered).
    #[serde(default)]
    pub delivery_ms: Option<u64>,
    /// Engine label (`Whisper`, `Parakeet`, `Cohere`, …).
    pub model: String,
    /// Timed, speaker-attributed segments when available.
    pub segments: Vec<TranscriptionSegment>,
    pub diarized: bool,
    pub steps: Vec<ProcessingStep>,
    /// The entry folder, when the take was written to the history.
    pub folder: Option<PathBuf>,
    pub delivery: DeliveryOutcome,
}

/// Where takes are written.
#[derive(Debug, Clone)]
pub struct HistoryTarget {
    /// Data directory holding `history.db` and `recordings/`.
    pub echo_dir: PathBuf,
    /// `mode` / `modeName` of the entry (the selected mode).
    pub mode: String,
    pub mode_name: String,
}

impl HistoryTarget {
    /// The default data directory (see `munrel_paths`).
    pub fn default_location() -> Self {
        Self {
            echo_dir: munrel_paths::data_path("echo"),
            mode: "Recording".into(),
            mode_name: "Recording".into(),
        }
    }
}

pub const HISTORY_DB_FILENAME: &str = "history.db";
pub const HISTORY_ARTIFACT_SCHEMA_VERSION: u32 = 2;

/// What a track of the take is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackRole {
    /// The take's only track (dictation, single-file import).
    Main,
    /// A meeting's microphone.
    Microphone,
    /// A meeting's computer audio.
    System,
    /// One file of a multi-file import.
    Source,
}

impl TrackRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Microphone => "microphone",
            Self::System => "system",
            Self::Source => "source",
        }
    }
}

/// One track of a take, 16 kHz mono.
#[derive(Debug, Clone)]
pub struct TrackAudio {
    pub role: TrackRole,
    /// Display name (an imported file's name).
    pub label: Option<String>,
    pub samples: Vec<f32>,
}

/// The file name of track `index` in the entry folder.
fn track_file(role: TrackRole, index: usize) -> String {
    match role {
        TrackRole::Main => "audio.flac".into(),
        TrackRole::Microphone => "microphone.flac".into(),
        TrackRole::System => "system.flac".into(),
        TrackRole::Source => format!("track-{:02}.flac", index + 1),
    }
}

/// Write `record` into the history: its tracks as FLAC (`tracks` empty =
/// one `main` track of `mixed`), the row, the track rows. Returns the folder.
pub fn write(
    target: &HistoryTarget,
    record: &Record,
    mixed: &[f32],
    tracks: &[TrackAudio],
) -> Result<PathBuf, LiveError> {
    if record.id.is_empty() || record.id.contains('/') || record.id.contains("..") {
        return Err(LiveError::io(format!("invalid entry id: {}", record.id)));
    }
    let folder = target.echo_dir.join("recordings").join(&record.id);
    // A take without audio (an entry carried over from a text-only history)
    // gets its row only, no empty folder.
    if !mixed.is_empty() || tracks.iter().any(|t| !t.samples.is_empty()) {
        std::fs::create_dir_all(&folder)?;
    }
    let rate = crate::capture::OUTPUT_SAMPLE_RATE;
    let single = [TrackAudio {
        role: TrackRole::Main,
        label: None,
        samples: Vec::new(),
    }];
    let parts: Vec<(&TrackAudio, &[f32])> = if tracks.is_empty() {
        vec![(&single[0], mixed)]
    } else {
        tracks.iter().map(|t| (t, t.samples.as_slice())).collect()
    };
    let mut rows = Vec::with_capacity(parts.len());
    for (index, (track, samples)) in parts.into_iter().enumerate() {
        if samples.is_empty() {
            continue; // nothing captured on this track: no file, no row
        }
        let name = track_file(track.role, index);
        let size = crate::flac::write_flac(samples, rate, &folder.join(&name))?;
        rows.push(munrel_store::AudioTrack {
            role: track.role.as_str().into(),
            path: name,
            format: "flac".into(),
            sample_rate: rate as i64,
            channels: 1,
            duration_ms: (samples.len() as u64 * 1000 / rate as u64) as i64,
            byte_size: size as i64,
            encryption_key: None,
            label: track.label.clone(),
        });
    }

    let entry = entry_json(target, record, &folder, &rows);
    let artifact = artifact_json(record, &entry, &rows);
    let store = munrel_store::HistoryStore::open(&target.echo_dir.join(HISTORY_DB_FILENAME))
        .map_err(|e| LiveError::io(format!("history.db: {e}")))?;
    store
        .upsert(&munrel_store::RecordingRecord {
            id: record.id.clone(),
            created_at: record.created_at.clone(),
            mode: target.mode.clone(),
            mode_name: target.mode_name.clone(),
            status: "completed".into(),
            text: record.text.clone(),
            raw_text: record.raw_text.clone(),
            word_count: word_count(&record.text) as i64,
            duration_ms: record.duration_ms as i64,
            transcription_duration_ms: Some(record.transcription_ms as i64),
            language: record.language.clone().unwrap_or_else(|| "auto".into()),
            transcription_model: record.model.clone(),
            ai_model: ai_model(record),
            json: entry.to_string(),
            artifact_json: Some(artifact.to_string()),
        })
        .map_err(|e| LiveError::io(format!("history.db: {e}")))?;
    store
        .set_tracks(&record.id, &rows)
        .map_err(|e| LiveError::io(format!("history.db: {e}")))?;
    Ok(folder)
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

fn ai_model(record: &Record) -> String {
    record
        .steps
        .last()
        .and_then(|step| step.model_id.clone())
        .unwrap_or_else(|| "none".into())
}

/// Entry metadata (camelCase). `audioPath` names the first track so older
/// readers still find the audio; newer readers use `entry_audio_tracks`.
fn entry_json(
    target: &HistoryTarget,
    record: &Record,
    folder: &Path,
    tracks: &[munrel_store::AudioTrack],
) -> serde_json::Value {
    let audio_path = tracks
        .first()
        .map(|t| folder.join(&t.path).to_string_lossy().to_string())
        .unwrap_or_default();
    let file_size: i64 = tracks.iter().map(|t| t.byte_size).sum();
    let mut entry = json!({
        "id": record.id,
        "mode": target.mode,
        "modeName": target.mode_name,
        "originalUrl": audio_path,
        "text": record.text,
        "rawText": record.raw_text,
        "selectedText": null,
        "processingSteps": record.steps,
        "transformed": !record.steps.is_empty(),
        "createdAt": record.created_at,
        "duration": record.duration_ms,
        "fileSize": file_size,
        "language": record.language.clone().unwrap_or_else(|| "auto".into()),
        "wordCount": word_count(&record.text),
        "status": "completed",
        "transcriptionModel": record.model,
        "aiModel": ai_model(record),
        "confidence": 0.0,
        "transcriptionDurationMs": record.transcription_ms,
        "deliveryLatencyMs": record.delivery_ms,
        "llmMetrics": null,
        "metadata": {
            "audioPath": audio_path,
            "savedAt": record.created_at,
            "immediateSave": true,
            "mergeSources": [],
            "encryptionKey": null,
        },
        "executionLog": null,
    });
    if let Some(record_type) = record.kind.record_type() {
        entry["recordType"] = json!(record_type);
    }
    entry
}

/// `HistoryArtifact` (camelCase, schema 2) with speakers when diarized and
/// `audioStems` for a meeting's two tracks (readers tell a meeting by them).
fn artifact_json(
    record: &Record,
    entry: &serde_json::Value,
    tracks: &[munrel_store::AudioTrack],
) -> serde_json::Value {
    let (speakers, speaker_segments) = if record.diarized {
        speakers_of(&record.segments)
    } else {
        (Vec::new(), Vec::new())
    };
    let stems: Vec<serde_json::Value> = tracks
        .iter()
        .filter(|t| t.role == "microphone" || t.role == "system")
        .map(|t| {
            json!({
                "kind": t.role,
                "path": t.path,
                "sampleRate": t.sample_rate,
                "channels": t.channels,
                "durationMs": t.duration_ms,
            })
        })
        .collect();
    json!({
        "schemaVersion": HISTORY_ARTIFACT_SCHEMA_VERSION,
        "createdAt": record.created_at,
        "updatedAt": record.created_at,
        "entry": entry,
        "workflowRuns": [],
        "audioStems": stems,
        "speakers": speakers,
        "speakerSegments": speaker_segments,
    })
}

/// `s<n>` speakers and their turns in ms. Consecutive segments of one voice
/// are one turn.
pub fn speakers_of(
    segments: &[TranscriptionSegment],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut ids: Vec<u8> = Vec::new();
    let mut turns: Vec<(u8, i64, i64)> = Vec::new();
    for segment in segments {
        if !ids.contains(&segment.speaker_id) {
            ids.push(segment.speaker_id);
        }
        match turns.last_mut() {
            Some(last) if last.0 == segment.speaker_id => last.2 = last.2.max(segment.end_ms),
            _ => turns.push((segment.speaker_id, segment.start_ms, segment.end_ms)),
        }
    }
    ids.sort_unstable();
    let speakers = ids
        .iter()
        .map(|id| json!({ "id": format!("s{id}"), "label": null, "sampleRangeMs": null }))
        .collect();
    let turns = turns
        .into_iter()
        .map(|(id, start, end)| {
            json!({ "speakerId": format!("s{id}"), "startMs": start.max(0), "endMs": end.max(0) })
        })
        .collect();
    (speakers, turns)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(text: &str) -> Record {
        Record {
            id: "take-1".into(),
            kind: CaptureKind::Dictation,
            created_at: "2026-11-30T10:00:00+00:00".into(),
            text: text.into(),
            raw_text: None,
            language: Some("fr".into()),
            duration_ms: 1_000,
            transcription_ms: 120,
            delivery_ms: None,
            model: "Whisper".into(),
            segments: Vec::new(),
            diarized: false,
            steps: Vec::new(),
            folder: None,
            delivery: DeliveryOutcome::default(),
        }
    }

    fn target(dir: &Path) -> HistoryTarget {
        HistoryTarget {
            echo_dir: dir.to_path_buf(),
            mode: "Recording".into(),
            mode_name: "Recording".into(),
        }
    }

    #[test]
    fn a_take_lands_as_flac_and_one_row_without_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let folder = write(
            &target(dir.path()),
            &record("bonjour à tous"),
            &vec![0.1; 16_000],
            &[],
        )
        .unwrap();
        assert!(folder.join("audio.flac").exists());
        assert!(!folder.join("audio.wav").exists());
        assert!(!folder.join("history.json").exists());

        let store =
            munrel_store::HistoryStore::open(&dir.path().join(HISTORY_DB_FILENAME)).unwrap();
        let row = store.get("take-1").unwrap().expect("row written");
        assert_eq!(row.text, "bonjour à tous");
        assert_eq!(row.status, "completed");
        let artifact: serde_json::Value =
            serde_json::from_str(row.artifact_json.as_deref().unwrap()).unwrap();
        assert_eq!(artifact["schemaVersion"], 2);
        assert_eq!(artifact["entry"]["recordType"], "dictation");
        assert_eq!(artifact["entry"]["wordCount"], 3);
        let tracks = store.tracks("take-1").unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            (tracks[0].role.as_str(), tracks[0].path.as_str()),
            ("main", "audio.flac")
        );
        assert_eq!(tracks[0].duration_ms, 1_000);
    }

    #[test]
    fn a_meeting_keeps_two_flac_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut meeting = record("réunion");
        meeting.kind = CaptureKind::Meeting;
        let tracks = [
            TrackAudio {
                role: TrackRole::Microphone,
                label: None,
                samples: vec![0.1; 16_000],
            },
            TrackAudio {
                role: TrackRole::System,
                label: None,
                samples: vec![0.2; 8_000],
            },
        ];
        let folder = write(&target(dir.path()), &meeting, &[], &tracks).unwrap();
        assert!(folder.join("microphone.flac").exists());
        assert!(folder.join("system.flac").exists());
        assert!(!folder.join("audio.flac").exists());
        let store =
            munrel_store::HistoryStore::open(&dir.path().join(HISTORY_DB_FILENAME)).unwrap();
        let roles: Vec<String> = store
            .tracks("take-1")
            .unwrap()
            .into_iter()
            .map(|t| t.role)
            .collect();
        assert_eq!(roles, ["microphone", "system"]);
        let row = store.get("take-1").unwrap().unwrap();
        let artifact: serde_json::Value =
            serde_json::from_str(row.artifact_json.as_deref().unwrap()).unwrap();
        assert_eq!(artifact["audioStems"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn a_take_without_audio_gets_its_row_and_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut take = record("Bonjour à tous.");
        take.raw_text = Some("bonjour à tous".into());
        let folder = write(&target(dir.path()), &take, &[], &[]).unwrap();
        assert!(!folder.exists(), "no empty recording folder");
        let store =
            munrel_store::HistoryStore::open(&dir.path().join(HISTORY_DB_FILENAME)).unwrap();
        let row = store.get("take-1").unwrap().expect("row written");
        assert_eq!(row.raw_text.as_deref(), Some("bonjour à tous"));
        assert!(store.tracks("take-1").unwrap().is_empty());
        let entry: serde_json::Value = serde_json::from_str(&row.json).unwrap();
        assert_eq!(entry["originalUrl"], "");
    }

    #[test]
    fn an_unsafe_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = HistoryTarget {
            echo_dir: dir.path().into(),
            mode: "m".into(),
            mode_name: "m".into(),
        };
        let mut bad = record("x");
        bad.id = "../escape".into();
        assert!(write(&target, &bad, &[], &[]).is_err());
    }

    #[test]
    fn consecutive_segments_of_one_voice_make_one_turn() {
        let seg = |speaker_id, start_ms, end_ms| TranscriptionSegment {
            text: "x".into(),
            start_ms,
            end_ms,
            speaker_id,
            words: None,
        };
        let (speakers, turns) =
            speakers_of(&[seg(1, 0, 1_000), seg(1, 1_000, 2_000), seg(0, 2_000, 3_000)]);
        assert_eq!(speakers.len(), 2);
        assert_eq!(speakers[0]["id"], "s0");
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0],
            json!({ "speakerId": "s1", "startMs": 0, "endMs": 2_000 })
        );
    }
}
