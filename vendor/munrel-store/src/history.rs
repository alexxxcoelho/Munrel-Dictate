// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! HistoryStore — SQLite persistence for recording-history entries.
//!
//! One row per history entry. The full app-side metadata object is stored
//! serialized in the `json` column (source of truth for reads); the other
//! columns are extracted copies of the fields the app uses to list, sort and
//! filter (created_at, status, mode, ...), so listing is a single indexed
//! query instead of a folder scan.
//!
//! The database is the only record of an entry: `json` holds the entry,
//! `artifact_json` the whole rich artifact, and `entry_audio_tracks`
//! the entry's audio files (FLAC), one row per track. A meeting keeps its
//! microphone and system tracks as two files; readers mix them on the fly.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};

/// Errors returned by the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store lock poisoned")]
    Poisoned,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Neutral record for one history entry. The app converts its own metadata
/// type to/from this (`json` carries the complete serialized object).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingRecord {
    pub id: String,
    /// RFC3339 timestamp — the sort key for listing (descending).
    pub created_at: String,
    pub mode: String,
    pub mode_name: String,
    pub status: String,
    pub text: String,
    pub raw_text: Option<String>,
    pub word_count: i64,
    /// Audio length in milliseconds.
    pub duration_ms: i64,
    /// Wall-clock milliseconds the engine took to transcribe. Promoted out of
    /// `json` to a real column so speed can be aggregated per model: the ratio
    /// `duration_ms / transcription_duration_ms` is the realtime factor
    /// actually observed on this machine, which is the only speed figure that
    /// means anything — a server-side rating cannot know the user's hardware.
    /// `None` for entries that never ran through an engine (imports, merges).
    pub transcription_duration_ms: Option<i64>,
    pub language: String,
    pub transcription_model: String,
    pub ai_model: String,
    /// Complete serialized app-side metadata object (source of truth).
    pub json: String,
    /// Complete serialized rich artifact (the entry plus whatever the host app
    /// attaches to it: audio stems, speakers, attachments...). The database holds the only
    /// copy. `None` on an entry-only write means "leave the stored artifact
    /// untouched": the column is only ever replaced by a full artifact write,
    /// never cleared by a metadata-only upsert.
    pub artifact_json: Option<String>,
}

/// Observed transcription speed for one model, aggregated from this machine's
/// own history. There is deliberately no server-side equivalent: speed is a
/// property of model x hardware x backend, so the same model is 15x realtime on
/// one machine and slower than realtime on another. Only the local measurement
/// can be stated as fact.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSpeedStat {
    /// Matches `RecordingRecord::transcription_model`.
    pub transcription_model: String,
    /// Audio seconds processed per wall-clock second. `12.0` reads as
    /// "12x faster than realtime"; below `1.0` the engine is slower than the
    /// speech it transcribes.
    pub realtime_factor: f64,
    /// How many recordings back the figure. A single sample is noise — callers
    /// decide the threshold below which they show nothing.
    pub samples: u32,
}

/// Default number of recent recordings per model to aggregate. Bounded so the
/// figure tracks the machine's current hardware and backend rather than
/// averaging in results from before a GPU or driver change.
pub const SPEED_WINDOW: u32 = 50;

/// One entry placed in time, without its text, for a federated-source listing
/// (source keys of the form `history:<id>`).
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEvent {
    pub id: String,
    /// `created_at` as stored.
    pub created_at: String,
    /// `created_at` in Unix epoch milliseconds (parsed by SQLite).
    pub start_ms: i64,
    /// `start_ms + duration_ms`, a negative duration counting as 0.
    pub end_ms: i64,
    pub mode: String,
    pub mode_name: String,
    pub status: String,
    pub word_count: i64,
    pub duration_ms: i64,
    /// Characters of `text`.
    pub text_chars: i64,
}

/// Query behind a recordings list.
///
/// Type filtering uses the same rules as [`infer_record_type`], so a count
/// and the rows it opens never disagree: the type the user picked
/// (`recordType` in the entry JSON), else `meeting` when the artifact has
/// audio stems or speakers, else `interview` when the text is diarized (two
/// or more `[mm:ss] Speaker: …` turns), else `dictation`. Because that
/// inference reads text, the type is applied as a Rust post-filter after the
/// SQL date/order pass, not as a pure SQL predicate. The text filter is also
/// applied in Rust: SQLite `LIKE` only folds ASCII case, and « É » must match
/// « é ».
#[derive(Debug, Clone, Default)]
pub struct RecordingQuery {
    /// Empty = every type.
    pub types: Vec<String>,
    /// Inclusive day bound `YYYY-MM-DD`, compared with the date part of `created_at`.
    pub from: Option<String>,
    pub to: Option<String>,
    /// Case-insensitive substring of the text or of the artifact title.
    pub text: Option<String>,
    /// Pre-resolved constraint (labels / space): only these ids. `Some(vec![])` matches nothing.
    pub entry_ids: Option<Vec<String>>,
    /// Ids never returned (e.g. entries not filed in any space).
    pub exclude_entry_ids: Option<Vec<String>>,
    pub sort_desc: bool,
    /// Max rows (0 = no limit).
    pub limit: u32,
    pub offset: u32,
}

/// Record type of an entry: the explicit type when it is a known one, else
/// `meeting` for a meeting, `interview` for diarized text, `dictation` otherwise.
pub fn infer_record_type(explicit: Option<&str>, is_meeting: bool, text: &str) -> &'static str {
    const TYPES: [&str; 5] = ["dictation", "interview", "meeting", "lecture", "note"];
    if let Some(e) = explicit {
        if let Some(t) = TYPES.iter().find(|t| **t == e) {
            return t;
        }
    }
    if is_meeting {
        "meeting"
    } else if timed_turn_count(text) >= 2 {
        "interview"
    } else {
        "dictation"
    }
}

/// Number of turns of a diarized transcript; 0 when the first non-empty line
/// does not open a timed turn.
fn timed_turn_count(text: &str) -> usize {
    let mut turns = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if opens_turn(line) {
            turns += 1;
        } else if turns == 0 {
            return 0;
        }
    }
    turns
}

/// `[mm:ss]` / `[h:mm:ss]` followed by `[Speaker]` or `Name:`.
fn opens_turn(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let Some(end) = rest.find(']') else {
        return false;
    };
    let clock = &rest[..end];
    let parts: Vec<&str> = clock.split(':').collect();
    let max_len = [3usize, 2, 2];
    let ok = (parts.len() == 2 || parts.len() == 3)
        && parts.iter().enumerate().all(|(i, p)| {
            !p.is_empty() && p.len() <= max_len[i] && p.bytes().all(|b| b.is_ascii_digit())
        });
    if !ok {
        return false;
    }
    let rest = rest[end + 1..].trim_start();
    if let Some(inner) = rest.strip_prefix('[') {
        return inner
            .find(']')
            .map(|i| !inner[..i].trim().is_empty())
            .unwrap_or(false);
    }
    match rest.find(':') {
        Some(i) => {
            let name = &rest[..i];
            !name.trim().is_empty() && name.chars().count() <= 60 && !name.contains(['[', ']'])
        }
        None => false,
    }
}

/// What the type/text passes need from one row.
struct Candidate {
    id: String,
    record_type: &'static str,
    haystack: String,
}

/// Ids bound per `IN (…)` statement, far under SQLite's variable limit.
const IDS_PER_STATEMENT: usize = 500;

/// `created_at` (RFC 3339 text, any offset, fractional seconds) → epoch ms;
/// NULL when SQLite cannot read it.
const START_MS_SQL: &str =
    "CAST(round((julianday(created_at) - 2440587.5) * 86400000.0) AS INTEGER)";

/// Aggregate of the whole history table (see [`HistoryStore::span`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistorySpan {
    pub entries: u64,
    pub total_duration_ms: i64,
    pub oldest: Option<String>,
    pub newest: Option<String>,
}

/// Listing filter. `None` fields are not filtered on.
#[derive(Debug, Clone, Default)]
pub struct HistoryFilter {
    pub status: Option<String>,
    pub mode: Option<String>,
    /// Max rows returned. `None` = no limit.
    pub limit: Option<u32>,
    /// Rows skipped (pagination). `None` = 0.
    pub offset: Option<u32>,
}

/// Versioned schema migrations. Index i = migration from user_version i to i+1.
/// Never edit a shipped step — append a new one.
const MIGRATIONS: &[&str] = &[
    // v0 -> v1: initial schema.
    "CREATE TABLE IF NOT EXISTS entries (
        id                  TEXT PRIMARY KEY,
        created_at          TEXT NOT NULL DEFAULT '',
        mode                TEXT NOT NULL DEFAULT '',
        mode_name           TEXT NOT NULL DEFAULT '',
        status              TEXT NOT NULL DEFAULT '',
        text                TEXT NOT NULL DEFAULT '',
        raw_text            TEXT,
        word_count          INTEGER NOT NULL DEFAULT 0,
        duration_ms         INTEGER NOT NULL DEFAULT 0,
        language            TEXT NOT NULL DEFAULT '',
        transcription_model TEXT NOT NULL DEFAULT '',
        ai_model            TEXT NOT NULL DEFAULT '',
        json                TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_entries_created_at ON entries(created_at DESC);
    CREATE INDEX IF NOT EXISTS idx_entries_status ON entries(status);",
    // v1 -> v2: recover the two facts needed to measure transcription speed
    // per model, both of which already sit inside the `json` blob. Backfilling
    // means the figure is useful on first launch instead of after fifty new
    // recordings.
    //
    // The app serializes its metadata with `rename_all = "camelCase"`, so the
    // camelCase keys are authoritative; the snake_case fallbacks cover entries
    // written before that convention settled.
    //
    // `transcription_model` is also repaired: the recording pipeline never set
    // it (every row reads "unknown") while the real id was written to
    // `executionLog.transcription.modelId`. Without this, every model's timings
    // would be pooled under a single meaningless key.
    "ALTER TABLE entries ADD COLUMN transcription_duration_ms INTEGER;
    UPDATE entries
       SET transcription_duration_ms = CAST(COALESCE(
               json_extract(json, '$.transcriptionDurationMs'),
               json_extract(json, '$.transcription_duration_ms')
           ) AS INTEGER)
     WHERE COALESCE(
               json_extract(json, '$.transcriptionDurationMs'),
               json_extract(json, '$.transcription_duration_ms')
           ) IS NOT NULL;
    UPDATE entries
       SET transcription_model = COALESCE(
               json_extract(json, '$.executionLog.transcription.modelId'),
               json_extract(json, '$.execution_log.transcription.model_id')
           )
     WHERE (transcription_model = '' OR transcription_model = 'unknown')
       AND COALESCE(
               json_extract(json, '$.executionLog.transcription.modelId'),
               json_extract(json, '$.execution_log.transcription.model_id')
           ) IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_entries_model_speed
        ON entries(transcription_model, transcription_duration_ms);",
    // v2 -> v3: mirror the whole rich artifact (no third history structure).
    // Audio stems, speakers, decision receipts,
    // agent runs, assistant links, memory refs and attachments all live in
    // the app's `HistoryArtifact`; the DB keeps its serialized form in one
    // JSON column, the same way `execution_log` / `processing_steps` already
    // travel inside `json`. Rows written before this step keep NULL until the
    // app next touches their artifact.
    "ALTER TABLE entries ADD COLUMN artifact_json TEXT;",
    // v3 -> v4: the entry's audio files as rows. Until now the
    // audio was found through `json.metadata.audioPath` (+ `audioStems` in
    // the artifact, + a .wav/.flac twin guess). One row per file: a
    // dictation or a single import has one `main` track, a meeting a
    // `microphone` and a `system` track, a multi-file import one `source`
    // track per file (`label` = the file name). `path` is relative to the
    // entry folder (`recordings/<id>/`), or absolute for a file elsewhere.
    // Existing rows are filled by a one-off backfill, not by this step.
    "CREATE TABLE IF NOT EXISTS entry_audio_tracks (
        entry_id        TEXT NOT NULL,
        position        INTEGER NOT NULL,
        role            TEXT NOT NULL,
        path            TEXT NOT NULL,
        format          TEXT NOT NULL DEFAULT 'flac',
        sample_rate     INTEGER NOT NULL DEFAULT 16000,
        channels        INTEGER NOT NULL DEFAULT 1,
        duration_ms     INTEGER NOT NULL DEFAULT 0,
        byte_size       INTEGER NOT NULL DEFAULT 0,
        encryption_key  TEXT,
        label           TEXT,
        PRIMARY KEY (entry_id, position)
    );",
];

/// One audio file of an entry (`entry_audio_tracks`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioTrack {
    /// `main` | `microphone` | `system` | `source` | `mixed` (a legacy
    /// pre-mixed meeting file kept next to its stems).
    pub role: String,
    /// Relative to the entry folder, or absolute.
    pub path: String,
    /// `flac` for everything written now.
    pub format: String,
    pub sample_rate: i64,
    pub channels: i64,
    pub duration_ms: i64,
    pub byte_size: i64,
    /// Base64 AES-256-GCM key when the file is encrypted.
    pub encryption_key: Option<String>,
    /// Display name (the imported file's name).
    pub label: Option<String>,
}

/// SQLite-backed store for recording history.
///
/// Thread-safe: the connection is behind a mutex, so a single instance can be
/// shared globally (e.g. in a `OnceLock`).
pub struct HistoryStore {
    conn: Mutex<Connection>,
}

impl HistoryStore {
    /// Open (creating if needed) the history DB at `db_path`, enable WAL and
    /// run any pending schema migrations.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        // WAL for concurrent-read friendliness; NORMAL sync is the standard
        // WAL pairing (durable across app crashes, fast).
        conn.pragma_update(None, "journal_mode", "wal")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        loop {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let next = version as usize;
            if next >= MIGRATIONS.len() {
                return Ok(());
            }
            conn.execute_batch(&format!(
                "BEGIN;\n{}\nPRAGMA user_version = {};\nCOMMIT;",
                MIGRATIONS[next],
                next + 1
            ))?;
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::Poisoned)
    }

    /// Gives the space of deleted rows back to the disk (checkpoint + VACUUM).
    pub fn vacuum(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        Ok(())
    }

    /// Current schema version (`PRAGMA user_version`).
    pub fn user_version(&self) -> Result<i64> {
        let conn = self.lock()?;
        Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    /// Insert or fully replace the row for `record.id`. Idempotent.
    pub fn upsert(&self, record: &RecordingRecord) -> Result<()> {
        let conn = self.lock()?;
        Self::upsert_on(&conn, record)
    }

    /// Upsert a batch in a single transaction (used by the startup import).
    /// Returns the number of records written.
    pub fn upsert_many(&self, records: &[RecordingRecord]) -> Result<usize> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        for record in records {
            Self::upsert_on(&tx, record)?;
        }
        tx.commit()?;
        Ok(records.len())
    }

    fn upsert_on(conn: &Connection, record: &RecordingRecord) -> Result<()> {
        conn.execute(
            "INSERT INTO entries (
                id, created_at, mode, mode_name, status, text, raw_text,
                word_count, duration_ms, transcription_duration_ms, language,
                transcription_model, ai_model, json, artifact_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(id) DO UPDATE SET
                created_at = excluded.created_at,
                mode = excluded.mode,
                mode_name = excluded.mode_name,
                status = excluded.status,
                text = excluded.text,
                raw_text = excluded.raw_text,
                word_count = excluded.word_count,
                duration_ms = excluded.duration_ms,
                transcription_duration_ms = excluded.transcription_duration_ms,
                language = excluded.language,
                transcription_model = excluded.transcription_model,
                ai_model = excluded.ai_model,
                json = excluded.json,
                artifact_json = COALESCE(excluded.artifact_json, entries.artifact_json)",
            params![
                record.id,
                record.created_at,
                record.mode,
                record.mode_name,
                record.status,
                record.text,
                record.raw_text,
                record.word_count,
                record.duration_ms,
                record.transcription_duration_ms,
                record.language,
                record.transcription_model,
                record.ai_model,
                record.json,
                record.artifact_json,
            ],
        )?;
        Ok(())
    }

    /// Replace only the mirrored rich artifact of an existing row. Returns
    /// false when `id` is unknown (the entry itself must be upserted first).
    pub fn set_artifact_json(&self, id: &str, artifact_json: &str) -> Result<bool> {
        let conn = self.lock()?;
        let n = conn.execute(
            "UPDATE entries SET artifact_json = ?2 WHERE id = ?1",
            params![id, artifact_json],
        )?;
        Ok(n > 0)
    }

    /// The mirrored rich artifact of one row, if the row exists and has one.
    pub fn get_artifact_json(&self, id: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        let value: Option<Option<String>> = conn
            .query_row(
                "SELECT artifact_json FROM entries WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    /// Fetch one entry by id.
    pub fn get(&self, id: &str) -> Result<Option<RecordingRecord>> {
        let conn = self.lock()?;
        let record = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM entries WHERE id = ?1"),
                params![id],
                row_to_record,
            )
            .optional()?;
        Ok(record)
    }

    /// List entries, newest first (`created_at DESC, id DESC`), with optional
    /// status/mode filters and limit/offset pagination.
    pub fn list(&self, filter: &HistoryFilter) -> Result<Vec<RecordingRecord>> {
        let conn = self.lock()?;

        let mut sql = format!("SELECT {COLUMNS} FROM entries");
        let mut clauses: Vec<&str> = Vec::new();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(status) = &filter.status {
            clauses.push("status = ?");
            args.push(Box::new(status.clone()));
        }
        if let Some(mode) = &filter.mode {
            clauses.push("mode = ?");
            args.push(Box::new(mode.clone()));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC");
        // SQLite: LIMIT -1 = unlimited (OFFSET requires a LIMIT clause).
        sql.push_str(" LIMIT ? OFFSET ?");
        args.push(Box::new(filter.limit.map(i64::from).unwrap_or(-1)));
        args.push(Box::new(filter.offset.map(i64::from).unwrap_or(0)));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_to_record)?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Entries whose span `[created_at, created_at + duration_ms]` overlaps
    /// `[from_ms, to_ms)` (epoch ms): `start < to && end >= from`. Oldest
    /// first (`start, id`), without text. An entry whose `created_at` SQLite
    /// cannot parse is never listed.
    pub fn list_overlapping(&self, from_ms: i64, to_ms: i64) -> Result<Vec<HistoryEvent>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, created_at, start_ms, start_ms + max(duration_ms, 0), mode, mode_name,
                    status, word_count, duration_ms, length(text)
               FROM (SELECT *, {START_MS_SQL} AS start_ms FROM entries)
              WHERE start_ms IS NOT NULL AND start_ms < ?2 AND start_ms + max(duration_ms, 0) >= ?1
              ORDER BY start_ms, id"
        ))?;
        let rows = stmt.query_map(params![from_ms, to_ms], |row| {
            Ok(HistoryEvent {
                id: row.get(0)?,
                created_at: row.get(1)?,
                start_ms: row.get(2)?,
                end_ms: row.get(3)?,
                mode: row.get(4)?,
                mode_name: row.get(5)?,
                status: row.get(6)?,
                word_count: row.get(7)?,
                duration_ms: row.get(8)?,
                text_chars: row.get(9)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StoreError::from)
    }

    /// Entries for `ids`, in the order of `ids`. Unknown ids are omitted; a
    /// repeated id is returned once, at its first position.
    pub fn get_many(&self, ids: &[String]) -> Result<Vec<RecordingRecord>> {
        let mut unique: Vec<&String> = Vec::with_capacity(ids.len());
        for id in ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        let conn = self.lock()?;
        let mut found: std::collections::HashMap<String, RecordingRecord> =
            std::collections::HashMap::with_capacity(unique.len());
        for chunk in unique.chunks(IDS_PER_STATEMENT) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM entries WHERE id IN ({placeholders})"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), row_to_record)?;
            for row in rows {
                let record = row?;
                found.insert(record.id.clone(), record);
            }
        }
        Ok(unique
            .into_iter()
            .filter_map(|id| found.remove(id))
            .collect())
    }

    /// Delete one entry (and its track rows). Returns true if a row was removed.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM entry_audio_tracks WHERE entry_id = ?1",
            params![id],
        )?;
        let n = tx.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Replace the audio tracks of `id` (in this order).
    pub fn set_tracks(&self, id: &str, tracks: &[AudioTrack]) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM entry_audio_tracks WHERE entry_id = ?1",
            params![id],
        )?;
        for (position, track) in tracks.iter().enumerate() {
            tx.execute(
                "INSERT INTO entry_audio_tracks (
                    entry_id, position, role, path, format, sample_rate, channels,
                    duration_ms, byte_size, encryption_key, label
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    position as i64,
                    track.role,
                    track.path,
                    track.format,
                    track.sample_rate,
                    track.channels,
                    track.duration_ms,
                    track.byte_size,
                    track.encryption_key,
                    track.label,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The audio tracks of `id`, in order (empty when none is recorded).
    pub fn tracks(&self, id: &str) -> Result<Vec<AudioTrack>> {
        let conn = self.lock()?;
        read_tracks(&conn, id).map_err(StoreError::from)
    }

    /// Rows to scan for the recordings queries, in display order. `with_text`
    /// also loads the text and artifact title (only needed for the type and
    /// text filters).
    fn scan_candidates(&self, q: &RecordingQuery, with_text: bool) -> Result<Vec<Candidate>> {
        let conn = self.lock()?;
        let text_cols = if with_text {
            "COALESCE(raw_text, text), text, COALESCE(json_extract(artifact_json, '$.title'), '')"
        } else {
            "'', '', ''"
        };
        let mut sql = format!(
            "SELECT id, \
                COALESCE(json_extract(json, '$.recordType'), json_extract(json, '$.record_type')), \
                (COALESCE(json_array_length(artifact_json, '$.audioStems'), 0) > 0 \
                 OR COALESCE(json_array_length(artifact_json, '$.speakers'), 0) > 0), \
                {text_cols} FROM entries"
        );
        let mut clauses: Vec<&str> = Vec::new();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(from) = &q.from {
            clauses.push("substr(created_at, 1, 10) >= ?");
            args.push(Box::new(from.clone()));
        }
        if let Some(to) = &q.to {
            clauses.push("substr(created_at, 1, 10) <= ?");
            args.push(Box::new(to.clone()));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(if q.sort_desc {
            " ORDER BY created_at DESC, id DESC"
        } else {
            " ORDER BY created_at ASC, id ASC"
        });
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let explicit: Option<String> = r.get(1)?;
            let is_meeting: bool = r.get(2)?;
            let raw: String = r.get(3)?;
            let text: String = r.get(4)?;
            let title: String = r.get(5)?;
            Ok(Candidate {
                id: r.get(0)?,
                record_type: infer_record_type(explicit.as_deref(), is_meeting, &raw),
                haystack: format!("{title}\n{text}"),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Filtered, sorted, paged recordings plus the total matching the filter
    /// (before paging). See [`RecordingQuery`] for the semantics.
    pub fn query_recordings(&self, q: &RecordingQuery) -> Result<(Vec<RecordingRecord>, u64)> {
        let needle = q
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
        let with_text = needle.is_some() || !q.types.is_empty();
        let only: Option<std::collections::HashSet<&str>> = q
            .entry_ids
            .as_ref()
            .map(|ids| ids.iter().map(String::as_str).collect());
        let excluded: std::collections::HashSet<&str> = q
            .exclude_entry_ids
            .iter()
            .flatten()
            .map(String::as_str)
            .collect();

        let ids: Vec<String> = self
            .scan_candidates(q, with_text)?
            .into_iter()
            .filter(|c| only.as_ref().map_or(true, |s| s.contains(c.id.as_str())))
            .filter(|c| !excluded.contains(c.id.as_str()))
            .filter(|c| q.types.is_empty() || q.types.iter().any(|t| t == c.record_type))
            .filter(|c| {
                needle
                    .as_ref()
                    .map_or(true, |n| c.haystack.to_lowercase().contains(n.as_str()))
            })
            .map(|c| c.id)
            .collect();
        let total = ids.len() as u64;
        let start = (q.offset as usize).min(ids.len());
        let end = if q.limit == 0 {
            ids.len()
        } else {
            (start + q.limit as usize).min(ids.len())
        };
        let page = &ids[start..end];
        let mut by_id: std::collections::HashMap<String, RecordingRecord> = self
            .get_many(page)?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        let rows = page.iter().filter_map(|id| by_id.remove(id)).collect();
        Ok((rows, total))
    }

    /// Number of entries per record type (only types that occur), using the
    /// same inference as [`query_recordings`].
    pub fn count_by_type(&self) -> Result<std::collections::HashMap<String, u64>> {
        let q = RecordingQuery {
            sort_desc: true,
            ..Default::default()
        };
        let mut counts = std::collections::HashMap::new();
        for c in self.scan_candidates(&q, true)? {
            *counts.entry(c.record_type.to_string()).or_insert(0) += 1;
        }
        Ok(counts)
    }

    /// Total number of stored entries.
    pub fn count(&self) -> Result<u64> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// Entry count, summed audio duration (ms), and the oldest / newest
    /// `created_at` (empty values ignored), for the storage overview.
    pub fn span(&self) -> Result<HistorySpan> {
        let conn = self.lock()?;
        let span = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(duration_ms), 0),
                    MIN(NULLIF(created_at, '')), MAX(NULLIF(created_at, ''))
             FROM entries",
            [],
            |r| {
                Ok(HistorySpan {
                    entries: r.get::<_, i64>(0)? as u64,
                    total_duration_ms: r.get(1)?,
                    oldest: r.get(2)?,
                    newest: r.get(3)?,
                })
            },
        )?;
        Ok(span)
    }

    /// Observed realtime factor per transcription model, over the most recent
    /// `window` usable recordings of each.
    ///
    /// The ratio is duration-weighted (total audio / total engine time) rather
    /// than an average of per-file ratios: a two-second clip and a ten-minute
    /// one should not carry the same weight, and the weighted form is exactly
    /// "how long does an hour of speech take on this machine".
    ///
    /// Rows without both durations are excluded, never defaulted — an entry
    /// that was imported rather than transcribed carries no speed information
    /// and must not be counted as instantaneous.
    pub fn model_speed_stats(&self, window: u32) -> Result<Vec<ModelSpeedStat>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "WITH recent AS (
                 SELECT transcription_model,
                        duration_ms,
                        transcription_duration_ms,
                        ROW_NUMBER() OVER (
                            PARTITION BY transcription_model
                            ORDER BY created_at DESC
                        ) AS rn
                   FROM entries
                  WHERE transcription_model <> ''
                    AND duration_ms > 0
                    AND transcription_duration_ms > 0
             )
             SELECT transcription_model,
                    SUM(duration_ms),
                    SUM(transcription_duration_ms),
                    COUNT(*)
               FROM recent
              WHERE rn <= ?1
              GROUP BY transcription_model",
        )?;
        let rows = stmt.query_map(params![window], |row| {
            let audio_ms: i64 = row.get(1)?;
            let engine_ms: i64 = row.get(2)?;
            let samples: i64 = row.get(3)?;
            Ok(ModelSpeedStat {
                transcription_model: row.get(0)?,
                // engine_ms > 0 is guaranteed by the WHERE clause above.
                realtime_factor: audio_ms as f64 / engine_ms as f64,
                samples: samples as u32,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StoreError::from)
    }
}

/// The track rows of `id` on any connection (also used by read-only readers).
pub fn read_tracks(conn: &Connection, id: &str) -> rusqlite::Result<Vec<AudioTrack>> {
    let mut stmt = conn.prepare(
        "SELECT role, path, format, sample_rate, channels, duration_ms, byte_size, \
                encryption_key, label \
         FROM entry_audio_tracks WHERE entry_id = ?1 ORDER BY position",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        Ok(AudioTrack {
            role: r.get(0)?,
            path: r.get(1)?,
            format: r.get(2)?,
            sample_rate: r.get(3)?,
            channels: r.get(4)?,
            duration_ms: r.get(5)?,
            byte_size: r.get(6)?,
            encryption_key: r.get(7)?,
            label: r.get(8)?,
        })
    })?;
    let tracks = rows.collect::<rusqlite::Result<Vec<_>>>();
    tracks
}

const COLUMNS: &str = "id, created_at, mode, mode_name, status, text, raw_text, \
     word_count, duration_ms, transcription_duration_ms, language, \
     transcription_model, ai_model, json, artifact_json";

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecordingRecord> {
    Ok(RecordingRecord {
        id: row.get(0)?,
        created_at: row.get(1)?,
        mode: row.get(2)?,
        mode_name: row.get(3)?,
        status: row.get(4)?,
        text: row.get(5)?,
        raw_text: row.get(6)?,
        word_count: row.get(7)?,
        duration_ms: row.get(8)?,
        transcription_duration_ms: row.get(9)?,
        language: row.get(10)?,
        transcription_model: row.get(11)?,
        ai_model: row.get(12)?,
        json: row.get(13)?,
        artifact_json: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, created_at: &str, status: &str, text: &str) -> RecordingRecord {
        RecordingRecord {
            id: id.to_string(),
            created_at: created_at.to_string(),
            mode: "voice_only".to_string(),
            mode_name: "Voice Only".to_string(),
            status: status.to_string(),
            text: text.to_string(),
            raw_text: Some(format!("raw {text}")),
            word_count: text.split_whitespace().count() as i64,
            duration_ms: 1500,
            transcription_duration_ms: Some(500),
            language: "fr".to_string(),
            transcription_model: "whisper-turbo".to_string(),
            ai_model: "none".to_string(),
            json: format!("{{\"id\":\"{id}\",\"text\":\"{text}\"}}"),
            artifact_json: Some(format!(
                "{{\"schemaVersion\":2,\"entry\":{{\"id\":\"{id}\"}},\"speakers\":[]}}"
            )),
        }
    }

    /// Build a record with explicit audio/engine durations for a given model.
    fn timed(
        id: &str,
        model: &str,
        duration_ms: i64,
        transcription_duration_ms: Option<i64>,
    ) -> RecordingRecord {
        RecordingRecord {
            transcription_model: model.to_string(),
            duration_ms,
            transcription_duration_ms,
            ..record(id, "2026-08-09T10:00:00+00:00", "completed", "texte")
        }
    }

    fn open_temp() -> (tempfile::TempDir, HistoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&dir.path().join("history.db")).unwrap();
        (dir, store)
    }

    fn rec_with(
        id: &str,
        created_at: &str,
        text: &str,
        extra_json: &str,
        artifact: &str,
    ) -> RecordingRecord {
        RecordingRecord {
            json: format!("{{\"id\":\"{id}\"{extra_json}}}"),
            artifact_json: Some(artifact.to_string()),
            raw_text: None,
            ..record(id, created_at, "completed", text)
        }
    }

    fn seeded() -> (tempfile::TempDir, HistoryStore) {
        let (dir, store) = open_temp();
        let plain = "{\"entry\":{}}";
        let diarized = "[00:01] [Speaker 1]: bonjour\n[00:05] [Speaker 2]: salut";
        store
            .upsert(&rec_with(
                "d1",
                "2026-10-01T09:00:00+00:00",
                "Bonjour monde",
                "",
                plain,
            ))
            .unwrap();
        store
            .upsert(&rec_with(
                "i1",
                "2026-10-02T09:00:00+00:00",
                diarized,
                "",
                plain,
            ))
            .unwrap();
        store
            .upsert(&rec_with(
                "m1",
                "2026-10-03T09:00:00+00:00",
                "reunion",
                "",
                "{\"speakers\":[{\"id\":\"s0\"}],\"audioStems\":[]}",
            ))
            .unwrap();
        store
            .upsert(&rec_with(
                "l1",
                "2026-10-04T09:00:00+00:00",
                "cours Éléphant",
                ",\"recordType\":\"lecture\"",
                plain,
            ))
            .unwrap();
        store
            .upsert(&rec_with(
                "n1",
                "2026-10-05T09:00:00+00:00",
                "memo",
                ",\"recordType\":\"note\"",
                "{\"title\":\"Courses du soir\"}",
            ))
            .unwrap();
        // Explicit type wins over diarized text.
        store
            .upsert(&rec_with(
                "x1",
                "2026-10-06T09:00:00+00:00",
                diarized,
                ",\"recordType\":\"dictation\"",
                plain,
            ))
            .unwrap();
        (dir, store)
    }

    fn ids(rows: &[RecordingRecord]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    fn q() -> RecordingQuery {
        RecordingQuery {
            sort_desc: true,
            ..Default::default()
        }
    }

    #[test]
    fn recordings_sorted_both_ways_with_total() {
        let (_d, s) = seeded();
        let (rows, total) = s.query_recordings(&q()).unwrap();
        assert_eq!(total, 6);
        assert_eq!(ids(&rows), ["x1", "n1", "l1", "m1", "i1", "d1"]);
        let (rows, _) = s
            .query_recordings(&RecordingQuery {
                sort_desc: false,
                ..q()
            })
            .unwrap();
        assert_eq!(ids(&rows), ["d1", "i1", "m1", "l1", "n1", "x1"]);
    }

    #[test]
    fn recordings_type_filter_mirrors_record_type_of() {
        let (_d, s) = seeded();
        let by = |t: &str| {
            let (rows, total) = s
                .query_recordings(&RecordingQuery {
                    types: vec![t.into()],
                    ..q()
                })
                .unwrap();
            assert_eq!(total as usize, rows.len());
            rows.into_iter().map(|r| r.id).collect::<Vec<_>>()
        };
        assert_eq!(by("dictation"), ["x1", "d1"]);
        assert_eq!(by("interview"), ["i1"]);
        assert_eq!(by("meeting"), ["m1"]);
        assert_eq!(by("lecture"), ["l1"]);
        assert_eq!(by("note"), ["n1"]);
        let (rows, _) = s
            .query_recordings(&RecordingQuery {
                types: vec!["lecture".into(), "note".into()],
                ..q()
            })
            .unwrap();
        assert_eq!(ids(&rows), ["n1", "l1"]);
    }

    #[test]
    fn recordings_count_by_type_matches_filters() {
        let (_d, s) = seeded();
        let c = s.count_by_type().unwrap();
        assert_eq!(c.get("dictation"), Some(&2));
        assert_eq!(c.get("interview"), Some(&1));
        assert_eq!(c.get("meeting"), Some(&1));
        assert_eq!(c.get("lecture"), Some(&1));
        assert_eq!(c.get("note"), Some(&1));
    }

    #[test]
    fn recordings_text_matches_text_and_title_case_insensitively() {
        let (_d, s) = seeded();
        let find = |t: &str| {
            s.query_recordings(&RecordingQuery {
                text: Some(t.into()),
                ..q()
            })
            .unwrap()
            .0
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(find("BONJOUR"), ["x1", "i1", "d1"]);
        assert_eq!(find("courses"), ["n1"]); // artifact title only
        assert_eq!(find("éléphant"), ["l1"]); // non-ASCII case folding
        assert_eq!(find("100%"), Vec::<String>::new()); // no wildcard semantics
        assert_eq!(find("  ").len(), 6); // blank text = no filter
    }

    #[test]
    fn recordings_date_bounds_are_inclusive_days() {
        let (_d, s) = seeded();
        let (rows, total) = s
            .query_recordings(&RecordingQuery {
                from: Some("2026-10-02".into()),
                to: Some("2026-10-04".into()),
                ..q()
            })
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(ids(&rows), ["l1", "m1", "i1"]);
        let (rows, _) = s
            .query_recordings(&RecordingQuery {
                to: Some("2026-10-01".into()),
                ..q()
            })
            .unwrap();
        assert_eq!(ids(&rows), ["d1"]);
    }

    #[test]
    fn recordings_entry_id_constraints() {
        let (_d, s) = seeded();
        let (rows, total) = s
            .query_recordings(&RecordingQuery {
                entry_ids: Some(vec!["d1".into(), "n1".into(), "i1".into(), "ghost".into()]),
                exclude_entry_ids: Some(vec!["i1".into()]),
                ..q()
            })
            .unwrap();
        assert_eq!((ids(&rows), total), (vec!["n1", "d1"], 2));
        let (rows, total) = s
            .query_recordings(&RecordingQuery {
                entry_ids: Some(vec![]),
                ..q()
            })
            .unwrap();
        assert!(rows.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn recordings_paging_keeps_total() {
        let (_d, s) = seeded();
        let (rows, total) = s
            .query_recordings(&RecordingQuery {
                limit: 2,
                offset: 2,
                ..q()
            })
            .unwrap();
        assert_eq!(total, 6);
        assert_eq!(ids(&rows), ["l1", "m1"]);
        let (rows, _) = s
            .query_recordings(&RecordingQuery {
                limit: 5,
                offset: 5,
                ..q()
            })
            .unwrap();
        assert_eq!(ids(&rows), ["d1"]);
        let (rows, total) = s
            .query_recordings(&RecordingQuery {
                limit: 5,
                offset: 99,
                ..q()
            })
            .unwrap();
        assert!(rows.is_empty());
        assert_eq!(total, 6);
    }

    #[test]
    fn diarized_detection_needs_two_timed_turns() {
        assert_eq!(
            infer_record_type(None, false, "[00:01] Camille: a\nsuite\n[1:02:03] Bob: b"),
            "interview"
        );
        assert_eq!(
            infer_record_type(None, false, "[00:01] [Speaker 1]: seul"),
            "dictation"
        );
        assert_eq!(
            infer_record_type(None, false, "intro\n[00:01] A: x\n[00:02] B: y"),
            "dictation"
        );
        assert_eq!(infer_record_type(Some("bogus"), true, "x"), "meeting");
    }

    #[test]
    fn model_speed_stats_weight_by_audio_duration() {
        let (_dir, store) = open_temp();
        // 90 s of audio in 10 s (9x) and 2 s in 4 s (0.5x). A plain mean of the
        // per-file ratios would claim 4.75x; the weighted figure is 92 s of
        // speech in 14 s of compute — 6.57x — which is what "how long does an
        // hour of speech take on one machine" actually means.
        store
            .upsert(&timed("a", "whisper-max", 90_000, Some(10_000)))
            .unwrap();
        store
            .upsert(&timed("b", "whisper-max", 2_000, Some(4_000)))
            .unwrap();
        // A different model must not be pooled into the same figure.
        store
            .upsert(&timed("c", "whisper-base", 30_000, Some(1_000)))
            .unwrap();
        // Rows with no engine time are excluded, not counted as instantaneous.
        store
            .upsert(&timed("d", "whisper-max", 60_000, None))
            .unwrap();

        let stats = store.model_speed_stats(SPEED_WINDOW).unwrap();
        let max = stats
            .iter()
            .find(|s| s.transcription_model == "whisper-max")
            .expect("whisper-max should be measured");
        // 92 s of audio / 14 s of engine time.
        assert!((max.realtime_factor - 92_000.0 / 14_000.0).abs() < 1e-9);
        assert_eq!(max.samples, 2, "the row without engine time is excluded");

        let base = stats
            .iter()
            .find(|s| s.transcription_model == "whisper-base")
            .expect("whisper-base should be measured");
        assert!((base.realtime_factor - 30.0).abs() < 1e-9);
        assert_eq!(base.samples, 1);
    }

    #[test]
    fn migration_backfills_transcription_duration_from_json() {
        // A v1 database, written before the column existed: the value lives
        // only inside the `json` blob. Opening it must recover the history
        // rather than start measuring from zero.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("history.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            // Exactly what the app writes: camelCase keys, the model id only
            // inside executionLog, and the "unknown" placeholder in the column.
            conn.execute(
                "INSERT INTO entries (id, created_at, duration_ms, transcription_model, json)
                 VALUES ('old', '2026-01-01T00:00:00+00:00', 8000, 'unknown', ?1)",
                params![
                    r#"{"id":"old","transcriptionDurationMs":2000,
                        "executionLog":{"transcription":{"modelId":"ggml-large-v3.bin"}}}"#
                ],
            )
            .unwrap();
        }

        let store = HistoryStore::open(&db_path).unwrap();
        assert_eq!(store.user_version().unwrap(), MIGRATIONS.len() as i64);
        let loaded = store.get("old").unwrap().expect("row survives migration");
        assert_eq!(loaded.transcription_duration_ms, Some(2000));
        assert_eq!(
            loaded.transcription_model, "ggml-large-v3.bin",
            "the real model id is recovered from executionLog"
        );

        let stats = store.model_speed_stats(SPEED_WINDOW).unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].transcription_model, "ggml-large-v3.bin");
        assert!((stats[0].realtime_factor - 4.0).abs() < 1e-9);
    }

    #[test]
    fn migration_v2_to_v3_adds_artifact_column_and_keeps_rows() {
        // A v2 database (before the artifact column existed): no artifact_json
        // column. Opening it must add the column, keep every row readable, and leave the
        // mirrored artifact empty until the app next writes it.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("history.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute(
                "INSERT INTO entries (id, created_at, status, text, duration_ms, json)
                 VALUES ('v2-row', '2026-01-01T00:00:00+00:00', 'completed', 'ancien', 8000, ?1)",
                params![r#"{"id":"v2-row","text":"ancien"}"#],
            )
            .unwrap();
        }

        let store = HistoryStore::open(&db_path).unwrap();
        assert_eq!(store.user_version().unwrap(), MIGRATIONS.len() as i64);
        assert!(MIGRATIONS.len() >= 3, "the v2 -> v3 step must exist");
        let loaded = store
            .get("v2-row")
            .unwrap()
            .expect("row survives migration");
        assert_eq!(loaded.text, "ancien");
        assert_eq!(loaded.artifact_json, None);
        assert_eq!(store.get_artifact_json("v2-row").unwrap(), None);

        // The old row can now receive a mirrored artifact.
        assert!(store
            .set_artifact_json("v2-row", "{\"schemaVersion\":2}")
            .unwrap());
        assert_eq!(
            store.get_artifact_json("v2-row").unwrap().as_deref(),
            Some("{\"schemaVersion\":2}")
        );
        assert!(!store.set_artifact_json("missing", "{}").unwrap());
    }

    #[test]
    fn entry_only_upsert_keeps_mirrored_artifact() {
        // Double-write invariant: a metadata-only upsert (artifact_json =
        // None) must never erase the artifact mirrored by an earlier full
        // write — otherwise every in-flight sync would wipe stems/speakers.
        let (_dir, store) = open_temp();
        let full = record("keep", "2026-08-09T10:00:00+00:00", "completed", "un");
        store.upsert(&full).unwrap();

        let entry_only = RecordingRecord {
            text: "deux".to_string(),
            artifact_json: None,
            ..full.clone()
        };
        store.upsert(&entry_only).unwrap();

        let loaded = store.get("keep").unwrap().unwrap();
        assert_eq!(loaded.text, "deux", "metadata columns are updated");
        assert_eq!(
            loaded.artifact_json, full.artifact_json,
            "the mirrored artifact survives an entry-only write"
        );

        // A later full write replaces it.
        let replaced = RecordingRecord {
            artifact_json: Some("{\"schemaVersion\":2,\"speakers\":[{\"id\":\"s0\"}]}".to_string()),
            ..full.clone()
        };
        store.upsert(&replaced).unwrap();
        assert_eq!(
            store.get("keep").unwrap().unwrap().artifact_json,
            replaced.artifact_json
        );
    }

    #[test]
    fn round_trip_preserves_all_fields() {
        let (_dir, store) = open_temp();
        let rec = record(
            "abc",
            "2026-08-09T10:00:00+00:00",
            "completed",
            "bonjour le monde",
        );
        store.upsert(&rec).unwrap();

        let loaded = store.get("abc").unwrap().expect("record should exist");
        assert_eq!(loaded, rec);
        assert_eq!(store.count().unwrap(), 1);
        assert!(store.get("missing").unwrap().is_none());
    }

    #[test]
    fn upsert_is_idempotent_and_updates_in_place() {
        let (_dir, store) = open_temp();
        let mut rec = record("dup", "2026-08-09T10:00:00+00:00", "recorded", "v1");
        store.upsert(&rec).unwrap();
        store.upsert(&rec).unwrap();
        assert_eq!(store.count().unwrap(), 1);

        rec.status = "completed".to_string();
        rec.text = "v2".to_string();
        rec.json = "{\"id\":\"dup\",\"text\":\"v2\"}".to_string();
        store.upsert(&rec).unwrap();

        assert_eq!(store.count().unwrap(), 1);
        let loaded = store.get("dup").unwrap().unwrap();
        assert_eq!(loaded.status, "completed");
        assert_eq!(loaded.text, "v2");
    }

    #[test]
    fn list_sorts_desc_filters_and_paginates() {
        let (_dir, store) = open_temp();
        // Insert out of order on purpose.
        for (id, ts, status) in [
            ("b", "2026-08-02T00:00:00+00:00", "completed"),
            ("e", "2026-08-05T00:00:00+00:00", "recorded"),
            ("a", "2026-08-01T00:00:00+00:00", "completed"),
            ("d", "2026-08-04T00:00:00+00:00", "completed"),
            ("c", "2026-08-03T00:00:00+00:00", "completed"),
        ] {
            store.upsert(&record(id, ts, status, "text")).unwrap();
        }

        // Full listing: newest first.
        let all = store.list(&HistoryFilter::default()).unwrap();
        let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["e", "d", "c", "b", "a"]);

        // Status filter.
        let completed = store
            .list(&HistoryFilter {
                status: Some("completed".to_string()),
                ..Default::default()
            })
            .unwrap();
        let ids: Vec<&str> = completed.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["d", "c", "b", "a"]);

        // Pagination: page 2 of size 2 over the filtered set.
        let page = store
            .list(&HistoryFilter {
                status: Some("completed".to_string()),
                limit: Some(2),
                offset: Some(2),
                ..Default::default()
            })
            .unwrap();
        let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"]);

        // Mode filter matches everything here (all "voice_only").
        let by_mode = store
            .list(&HistoryFilter {
                mode: Some("voice_only".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_mode.len(), 5);
    }

    #[test]
    fn delete_removes_row_and_reports_absence() {
        let (_dir, store) = open_temp();
        store
            .upsert(&record(
                "gone",
                "2026-08-09T10:00:00+00:00",
                "completed",
                "x",
            ))
            .unwrap();
        assert!(store.delete("gone").unwrap());
        assert!(!store.delete("gone").unwrap());
        assert!(store.get("gone").unwrap().is_none());
        assert_eq!(store.count().unwrap(), 0);
    }

    #[test]
    fn user_version_is_set_and_reopen_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("history.db");

        let store = HistoryStore::open(&db_path).unwrap();
        assert_eq!(store.user_version().unwrap(), MIGRATIONS.len() as i64);
        store
            .upsert(&record(
                "persist",
                "2026-08-09T10:00:00+00:00",
                "completed",
                "x",
            ))
            .unwrap();
        drop(store);

        // Re-open: migrations must be a no-op and data must survive.
        let store = HistoryStore::open(&db_path).unwrap();
        assert_eq!(store.user_version().unwrap(), MIGRATIONS.len() as i64);
        assert_eq!(store.count().unwrap(), 1);
        assert!(store.get("persist").unwrap().is_some());
    }

    #[test]
    fn tracks_are_replaced_in_order_and_deleted_with_the_entry() {
        let (_dir, store) = open_temp();
        store
            .upsert(&record(
                "meet",
                "2026-12-01T10:00:00+00:00",
                "completed",
                "x",
            ))
            .unwrap();
        let track = |role: &str, path: &str| AudioTrack {
            role: role.into(),
            path: path.into(),
            format: "flac".into(),
            sample_rate: 16_000,
            channels: 1,
            duration_ms: 1_000,
            byte_size: 10,
            encryption_key: None,
            label: None,
        };
        store
            .set_tracks("meet", &[track("main", "audio.flac")])
            .unwrap();
        store
            .set_tracks(
                "meet",
                &[
                    track("microphone", "microphone.flac"),
                    track("system", "system.flac"),
                ],
            )
            .unwrap();
        let roles: Vec<String> = store
            .tracks("meet")
            .unwrap()
            .into_iter()
            .map(|t| t.role)
            .collect();
        assert_eq!(roles, ["microphone", "system"]);
        assert!(store.delete("meet").unwrap());
        assert!(store.tracks("meet").unwrap().is_empty());
    }

    #[test]
    fn upsert_many_is_transactional_batch() {
        let (_dir, store) = open_temp();
        let records: Vec<RecordingRecord> = (0..10)
            .map(|i| {
                record(
                    &format!("id-{i}"),
                    &format!("2026-08-0{}T00:00:00+00:00", (i % 9) + 1),
                    "completed",
                    "batch",
                )
            })
            .collect();
        assert_eq!(store.upsert_many(&records).unwrap(), 10);
        assert_eq!(store.count().unwrap(), 10);
        // Re-import (idempotence of the startup migration).
        assert_eq!(store.upsert_many(&records).unwrap(), 10);
        assert_eq!(store.count().unwrap(), 10);
    }

    /// 2026-09-25T10:00:00Z in epoch milliseconds.
    const T10: i64 = 1_790_330_400_000;
    const HOUR: i64 = 3_600_000;

    fn spanning(id: &str, created_at: &str, duration_ms: i64) -> RecordingRecord {
        RecordingRecord {
            duration_ms,
            ..record(id, created_at, "completed", "hello world")
        }
    }

    #[test]
    fn list_overlapping_uses_start_before_to_and_end_at_or_after_from() {
        let (_dir, store) = open_temp();
        store
            .upsert_many(&[
                spanning("point-at-from", "2026-09-25T10:00:00+00:00", 0),
                spanning("ends-at-from", "2026-09-25T09:59:59+00:00", 1_000),
                spanning("ended-before", "2026-09-25T09:00:00+00:00", 1_799_999),
                spanning("spans", "2026-09-25T09:00:00Z", 2 * HOUR),
                spanning("offset", "2026-09-25T12:30:00+02:00", 1_500),
                spanning("fraction", "2026-09-25T11:59:59.5+00:00", 0),
                spanning("at-to", "2026-09-25T12:00:00+00:00", 0),
                spanning("unreadable", "", 0),
                spanning("negative", "2026-09-25T09:59:00+00:00", -5_000),
            ])
            .unwrap();

        let events = store.list_overlapping(T10, T10 + 2 * HOUR).unwrap();
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "spans",
                "ends-at-from",
                "point-at-from",
                "offset",
                "fraction"
            ]
        );

        let offset = events.iter().find(|e| e.id == "offset").unwrap();
        assert_eq!(offset.created_at, "2026-09-25T12:30:00+02:00");
        assert_eq!(
            (offset.start_ms, offset.end_ms),
            (T10 + HOUR / 2, T10 + HOUR / 2 + 1_500)
        );
        assert_eq!(offset.text_chars, "hello world".chars().count() as i64);
        assert_eq!(
            (offset.mode.as_str(), offset.status.as_str()),
            ("voice_only", "completed")
        );
        assert_eq!(events.last().unwrap().start_ms, T10 + 2 * HOUR - 500);
    }

    #[test]
    fn get_many_keeps_input_order_and_skips_unknown_or_repeated_ids() {
        let (_dir, store) = open_temp();
        for id in ["a", "b", "c"] {
            store
                .upsert(&record(id, "2026-09-25T10:00:00+00:00", "completed", id))
                .unwrap();
        }
        let ids: Vec<String> = ["c", "missing", "a", "c"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let got = store.get_many(&ids).unwrap();
        assert_eq!(
            got.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["c", "a"]
        );
        assert_eq!(got[1].text, "a");
        assert!(store.get_many(&[]).unwrap().is_empty());
    }
}
