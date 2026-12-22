// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The dictation and recording history shared by the Munrel apps: the list
//! (the history rail), one record with its versions, word fixes of the
//! Original, the record type, re-transcription written back, deletion,
//! exports, the « Toujours corriger » dictionary, audio playback, the
//! delivery of a dictation (target app, latency) and the weekly dashboard.
//!
//! Storage: `capture/history.db` (`munrel_store::HistoryStore`,
//! `munrel_paths::data_path("echo/history.db")`) is the only record: the
//! entry (`json`), its whole artifact (`artifact_json`) and its audio files
//! (`entry_audio_tracks`, FLAC under `recordings/<id>/`). Reads go through a
//! read-only connection; writes through `HistoryStore`. Two apps may share
//! one profile's history: SQLite serialises their writes.
//!
//! Not done here (they belong to the host app): change notifications,
//! indexing a record elsewhere after an edit, and cleaning up what other
//! features keep about a deleted record.

pub mod audio;
pub mod delivery;
pub mod dictionary;
mod edit;
pub mod export;
mod facts;
mod generated_title;
pub mod merge;
mod record;
mod retranscribe;
mod suggestion;
pub mod text;
pub mod week;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusqlite::{Connection, OpenFlags};

pub use delivery::Delivery;
pub use edit::{FixScope, WordFix};
pub use facts::TakeFact;
pub use record::{
    when_label_with, AudioPart, Group, RailEntry, RailGroupPage, Record, Share, TrackFile, Turn,
    Version,
};
pub use retranscribe::{
    Retranscription, RETRANSCRIPTION_STEP_ID, SCRIBE_STEP_ID, TRANSCRIPTION_STEP_ID,
};
pub use suggestion::Suggestion;
pub use week::{TakeRow, WeekStats};

#[derive(Debug, Clone)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

macro_rules! from_error {
    ($($t:ty),*) => {$(
        impl From<$t> for Error {
            fn from(e: $t) -> Self {
                Error(e.to_string())
            }
        }
    )*};
}
from_error!(
    rusqlite::Error,
    munrel_store::StoreError,
    std::io::Error,
    serde_json::Error
);

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn err<T>(message: impl Into<String>) -> Result<T> {
    Err(Error(message.into()))
}

/// Record types an entry may carry.
pub const RECORD_TYPES: [&str; 5] = ["dictation", "interview", "meeting", "lecture", "note"];

/// The capture history of the active account.
pub struct HistoryDb {
    path: PathBuf,
    recordings: PathBuf,
    ro: Mutex<Connection>,
    rw: OnceLock<munrel_store::HistoryStore>,
}

impl HistoryDb {
    /// The active profile's history (`echo/history.db`, `echo/recordings`).
    pub fn open_default() -> Result<Self> {
        Self::open(
            &munrel_paths::data_path("echo/history.db"),
            &munrel_paths::data_path("echo/recordings"),
        )
    }

    /// Opens read-only; the writer (which may run the store's migrations,
    /// never a newer schema's) opens on the first write.
    pub fn open(db: &Path, recordings: &Path) -> Result<Self> {
        if !db.is_file() {
            return err(format!("no capture history at {}", db.display()));
        }
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self {
            path: db.to_path_buf(),
            recordings: recordings.to_path_buf(),
            ro: Mutex::new(conn),
            rw: OnceLock::new(),
        })
    }

    pub(crate) fn ro(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.ro
            .lock()
            .map_err(|_| Error("history connection poisoned".into()))
    }

    pub(crate) fn rw(&self) -> Result<&munrel_store::HistoryStore> {
        if let Some(store) = self.rw.get() {
            return Ok(store);
        }
        let store = munrel_store::HistoryStore::open(&self.path)?;
        let _ = self.rw.set(store);
        self.rw
            .get()
            .ok_or_else(|| Error("history store unavailable".into()))
    }

    /// Folder of one entry (`recordings/<id>`), refusing ids that could
    /// leave it.
    pub(crate) fn folder(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
            return err(format!("invalid entry id: {id}"));
        }
        Ok(self.recordings.join(id))
    }

    /// Changes whenever another connection (another app, or this crate's writer)
    /// committed to history.db: a cheap poll (`PRAGMA data_version`).
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .ro()?
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }
}
