// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where dictations are kept, and the list the window shows.
//!
//! The history is the signed-in account's Munrel history
//! (`munrel_paths::data_path("echo")`: `history.db` and `recordings/`), the
//! same one the other Munrel apps of that account read, so a dictation made
//! here also appears in their history. The same goes for the dictionary of
//! word replacements. An account is required from the first launch: without
//! one (never in normal use) a take is delivered and not kept.

use std::path::PathBuf;

use munrel_history::{Delivery, HistoryDb};
use munrel_live::HistoryTarget;

use crate::core::history::{self as rows, imported_path, legacy_record, read_legacy};
use crate::core::paths;

/// The account's folders are in use (a session was found or just opened).
fn on_account() -> bool {
    munrel_paths::profile::profile_is_initialized() && munrel_paths::active_user_id().is_some()
}

/// The folder holding `history.db` and `recordings/`, once signed in.
pub fn dir() -> Option<PathBuf> {
    on_account().then(|| HistoryTarget::default_location().echo_dir)
}

/// Where the engine writes a finished take (`None`: not signed in).
pub fn target() -> Option<HistoryTarget> {
    on_account().then(HistoryTarget::default_location)
}

/// The account's word replacements, applied to every take (`None`: not
/// signed in, or no dictionary yet).
pub fn dictionary() -> Option<munrel_live::TextFilter> {
    on_account()
        .then(munrel_live::dictionary::user_filter)
        .flatten()
}

/// Use the signed-in account's folders from now on. Once per process: a
/// different account needs a restart (the engine never moves open files).
pub fn use_account(user_id: &str) {
    if munrel_paths::profile::profile_is_initialized() || user_id.trim().is_empty() {
        return;
    }
    if let Err(error) = munrel_paths::profile::pin_existing_profile(Some(user_id.trim())) {
        tracing::warn!(%error, "account folders not used; the history stays local");
    }
}

/// The history, once a first take created it.
pub fn open() -> Option<HistoryDb> {
    let dir = dir()?;
    HistoryDb::open(
        &dir.join(munrel_live::record::HISTORY_DB_FILENAME),
        &dir.join("recordings"),
    )
    .ok()
}

/// Bring the history file of earlier versions into the account's history,
/// once. Waits for a signed-in account (that history is where it belongs);
/// the file is renamed afterwards (kept, never imported twice). Returns how
/// many dictations were imported.
pub fn import_legacy() -> Result<usize, String> {
    let legacy = paths::history_path();
    if !legacy.is_file() || !on_account() {
        return Ok(0);
    }
    let Some(target) = target() else { return Ok(0) };
    let mut imported = 0;
    for entry in read_legacy(&legacy) {
        let Some(record) = legacy_record(&entry) else {
            continue;
        };
        munrel_live::record::write(&target, &record, &[], &[]).map_err(|e| e.to_string())?;
        imported += 1;
    }
    std::fs::rename(&legacy, imported_path(&legacy)).map_err(|e| e.to_string())?;
    Ok(imported)
}

/// One row of the window's list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: String,
    pub created_at: String,
    pub language: String,
    pub duration_ms: u64,
    pub text: String,
}

/// Completed dictations, newest first, filtered by `query`.
pub fn list(query: &str) -> Vec<Row> {
    let Some(dir) = dir() else { return Vec::new() };
    let path = dir.join(munrel_live::record::HISTORY_DB_FILENAME);
    if !path.is_file() {
        return Vec::new();
    }
    let Ok(store) = munrel_store::HistoryStore::open(&path) else {
        return Vec::new();
    };
    let filter = munrel_store::HistoryFilter {
        status: Some("completed".into()),
        limit: Some(1_000),
        ..Default::default()
    };
    store
        .list(&filter)
        .unwrap_or_default()
        .into_iter()
        .filter(|record| {
            // The search also reads the raw transcript (before Scribe).
            !record.text.trim().is_empty()
                && (rows::matches(&record.text, query)
                    || record
                        .raw_text
                        .as_deref()
                        .is_some_and(|raw| rows::matches(raw, query)))
        })
        .map(|record| Row {
            id: record.id,
            created_at: record.created_at,
            language: record.language,
            duration_ms: record.duration_ms.max(0) as u64,
            text: record.text,
        })
        .collect()
}

/// The current text of entry `id` (the cleaned version when there is one).
pub fn text(id: &str) -> Option<String> {
    let path = dir()?.join(munrel_live::record::HISTORY_DB_FILENAME);
    if !path.is_file() {
        return None;
    }
    munrel_store::HistoryStore::open(&path)
        .ok()?
        .get(id)
        .ok()
        .flatten()
        .map(|record| record.text)
}

/// Remove entry `id` and its audio.
pub fn delete(id: &str) -> Result<(), String> {
    open()
        .ok_or_else(|| "Historique introuvable.".to_owned())?
        .delete(id)
        .map_err(|e| e.to_string())
}

/// Where take `id` went and how long it took.
pub fn note_delivery(id: &str, delivery: &Delivery) -> Result<(), String> {
    open()
        .ok_or_else(|| "Historique introuvable.".to_owned())?
        .note_delivery(id, delivery)
        .map_err(|e| e.to_string())
}
