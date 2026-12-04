// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The capture history (recordings) as a sweep source: dictations, meetings
//! and imports. Deletion erases the whole entry (the history row, the audio
//! and every record derived from it): « supprimé = supprimé ».
//!
//! Kind: the one noted at admission when there is one (imports), otherwise
//! the history group the entry belongs to (meetings → meeting, dictations and
//! assistant questions → dictation). Imports from older builds, never noted,
//! read as dictations.
//!
//! Listed: what the history list shows (completed entries with text, 5000
//! newest). Duration and audio size come from each entry's record, loaded
//! only for unlocked entries.

use chrono::{DateTime, Utc};
use munrel_erase::{Eraser, Targets};
use munrel_history::{Group, HistoryDb};

use crate::rule::{Item, ItemFacts, ItemKind};
use crate::store::RetentionStore;
use crate::sweep::Source;
use crate::{Error, Result};

pub struct HistorySource {
    db: HistoryDb,
    /// Other databases reached by a delete. An error (a database key that
    /// cannot be read) makes every delete fail and be journaled, rather than
    /// delete the history row and leave the dictation's other records behind.
    targets: std::result::Result<Targets, String>,
}

impl HistorySource {
    /// The history alone (no memory.db / documents.db): tests.
    pub fn new(db: HistoryDb) -> Self {
        Self::with_targets(db, Ok(Targets::default()))
    }

    pub fn with_targets(db: HistoryDb, targets: std::result::Result<Targets, String>) -> Self {
        Self { db, targets }
    }

    /// The active account's history and databases; `None` when it has no
    /// history yet.
    pub fn open_default() -> Option<Self> {
        let db = HistoryDb::open_default().ok()?;
        Some(Self::with_targets(
            db,
            Targets::active_profile().map_err(|e| e.to_string()),
        ))
    }

    fn eraser(&self) -> Result<Eraser<'_>> {
        match &self.targets {
            Ok(targets) => Ok(Eraser::new(&self.db, targets.clone())),
            Err(e) => Err(Error(e.clone())),
        }
    }
}

fn err(e: munrel_history::Error) -> Error {
    Error(e.to_string())
}

impl Source for HistorySource {
    fn name(&self) -> &'static str {
        "history"
    }

    fn list(&self, store: &RetentionStore) -> Result<Vec<Item>> {
        let noted = store.noted_kinds()?;
        let locked = store.locked_ids()?;
        let mut out = Vec::new();
        for entry in self.db.rail().map_err(err)? {
            let Ok(created_at) = DateTime::parse_from_rfc3339(&entry.created_at) else {
                continue;
            };
            let created_at = created_at.with_timezone(&Utc);
            let kind = noted.get(&entry.id).copied().unwrap_or(match entry.group {
                Group::Meeting => ItemKind::Meeting,
                Group::Dictation | Group::Ask => ItemKind::Dictation,
            });
            // A locked entry is never deleted: no need to read its record.
            let (duration_ms, size_bytes) = if locked.contains(&entry.id) {
                (None, None)
            } else {
                match self.db.record(&entry.id).map_err(err)? {
                    Some(record) => {
                        let size = record
                            .audio
                            .as_ref()
                            .and_then(|a| std::fs::metadata(&a.path).ok())
                            .map(|m| m.len());
                        // 0 = no `duration` stored (older entries): unknown, so a
                        // « moins de 15 s » rule cannot take it by mistake.
                        ((record.duration_ms > 0).then_some(record.duration_ms), size)
                    }
                    None => continue,
                }
            };
            out.push(Item {
                facts: ItemFacts {
                    kind,
                    duration_ms,
                    size_bytes,
                },
                label: entry.title,
                id: entry.id,
                created_at,
            });
        }
        Ok(out)
    }

    fn delete(&self, id: &str) -> Result<()> {
        self.eraser()?
            .erase(id)
            .map(|_| ())
            .map_err(|e| Error(e.to_string()))
    }

    /// The history database is vacuumed, then the other databases are
    /// compacted (incremental when the file allows it, a full VACUUM only
    /// past 64 MB and 10 % free).
    fn compact(&self) -> Result<()> {
        match self.eraser() {
            Ok(eraser) => eraser
                .compact()
                .map(|_| ())
                .map_err(|e| Error(e.to_string())),
            Err(_) => self.db.compact().map_err(err),
        }
    }
}
