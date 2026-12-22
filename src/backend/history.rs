// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where dictations are kept, and the list the window shows.
//!
//! Without an account, dictations, the dictionary and the presets live in a
//! profile of this computer ([`LOCAL_PROFILE`]). Signed in, they are the
//! account's (`munrel_paths::data_path("echo")`: `history.db` and
//! `recordings/`), the same ones the other Munrel apps of that account read,
//! so a dictation made here also appears in their history.
//!
//! The folders are chosen once per run ([`start`]). Signing in changes them at
//! the next launch, where what was kept locally joins the account; after a
//! sign-out ([`leave_account`]) nothing more is written to the account's.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use munrel_history::{Delivery, HistoryDb};
use munrel_live::HistoryTarget;
use munrel_paths::profile::{self, Layout};

use crate::core::history::{self as rows, imported_path, legacy_record, read_legacy};
use crate::core::paths;

/// The profile of someone without an account.
const LOCAL_PROFILE: &str = "local";

/// The account was left during this run: its folders are no longer used.
static LEFT_ACCOUNT: AtomicBool = AtomicBool::new(false);

/// The folders are chosen (always, once [`start`] ran).
fn ready() -> bool {
    profile::profile_is_initialized() && munrel_paths::active_user_id().is_some()
}

fn local_layout() -> Option<Layout> {
    Layout::new(munrel_paths::base_dir()?, Some(LOCAL_PROFILE)).ok()
}

/// The folder holding `history.db` and `recordings/`.
pub fn dir() -> Option<PathBuf> {
    if LEFT_ACCOUNT.load(Ordering::SeqCst) {
        return Some(local_layout()?.path("echo"));
    }
    ready().then(|| HistoryTarget::default_location().echo_dir)
}

/// Where the engine writes a finished take.
pub fn target() -> Option<HistoryTarget> {
    Some(HistoryTarget {
        echo_dir: dir()?,
        ..HistoryTarget::default_location()
    })
}

/// The word replacements applied to every take (`None`: no dictionary yet).
pub fn dictionary() -> Option<munrel_live::TextFilter> {
    if LEFT_ACCOUNT.load(Ordering::SeqCst) {
        return None;
    }
    ready().then(munrel_live::dictionary::user_filter).flatten()
}

/// Choose this run's folders, before anything is opened: the account's, or
/// the local ones when nobody is signed in. What was kept locally joins the
/// account here, while no file is open; a failure is retried next launch.
pub fn start(user_id: Option<&str>) {
    if profile::profile_is_initialized() {
        return;
    }
    let account = user_id.map(str::trim).filter(|id| !id.is_empty());
    if let Some(id) = account {
        match profile::pin_existing_profile(Some(id)) {
            Ok(()) => return join_account(),
            Err(error) => {
                tracing::warn!(%error, "account folders not used; the history stays local")
            }
        }
    }
    if let Err(error) = profile::pin_existing_profile(Some(LOCAL_PROFILE)) {
        tracing::warn!(%error, "no folder for the history");
    }
}

fn join_account() {
    let Some(local) = local_layout() else { return };
    let source = local.path("echo");
    if munrel_history::merge::pending(&source) {
        match munrel_history::merge::move_into(&source, &munrel_paths::data_path("echo")) {
            Ok(count) => tracing::info!(count, "local history joined the account"),
            Err(error) => {
                tracing::warn!(%error, "local history not joined; next launch tries again")
            }
        }
    }
    let presets = local.path("echo/modes.json");
    if presets.is_file()
        && let Err(error) = join_presets(&presets, &munrel_presets::default_modes_path())
    {
        tracing::warn!(%error, "local presets not joined; next launch tries again");
    }
}

/// Adds the presets of `source` that `target` does not have, then removes
/// `source`.
fn join_presets(source: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let local = munrel_presets::load_modes_readonly(source).map_err(|e| e.to_string())?;
    munrel_presets::modify_modes(target, |modes| {
        let before = modes.len();
        for mut preset in local {
            if modes.iter().all(|m| m.id != preset.id) {
                preset.position = modes.len() as i32;
                modes.push(preset);
            }
        }
        Ok(((), modes.len() != before))
    })
    .map_err(|e| e.to_string())?;
    std::fs::remove_file(source).map_err(|e| e.to_string())
}

/// Whether this run writes to the folders of `user_id` (false after signing
/// in during a run, until the next launch).
pub fn uses_account(user_id: &str) -> bool {
    !LEFT_ACCOUNT.load(Ordering::SeqCst) && munrel_paths::active_user_id() == Some(user_id.trim())
}

/// The account was left during this run: what the shared stores still read
/// from its folders must not be shown.
pub fn left_account() -> bool {
    LEFT_ACCOUNT.load(Ordering::SeqCst)
}

/// The user signed out or deleted the account: from now on takes go to the
/// local folders and the account's history is no longer shown.
pub fn leave_account() {
    if munrel_paths::active_user_id() != Some(LOCAL_PROFILE) {
        LEFT_ACCOUNT.store(true, Ordering::SeqCst);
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

/// Bring the history file of earlier versions into the history, once; the
/// file is renamed afterwards (kept, never imported twice). Returns how many
/// dictations were imported.
pub fn import_legacy() -> Result<usize, String> {
    let legacy = paths::history_path();
    if !legacy.is_file() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_presets_join_without_replacing_the_accounts() {
        let tmp = tempfile::tempdir().unwrap();
        let (source, target) = (
            tmp.path().join("local.json"),
            tmp.path().join("account.json"),
        );
        let preset = |id: &str, name: &str| munrel_presets::UserMode {
            id: id.into(),
            name: name.into(),
            ..munrel_presets::UserMode::voice_only()
        };
        let mut local = munrel_presets::builtin_modes();
        local.extend([preset("mine", "Local"), preset("both", "Local")]);
        munrel_presets::save_modes(&source, &local).unwrap();
        let mut account = munrel_presets::builtin_modes();
        account.push(preset("both", "Account"));
        munrel_presets::save_modes(&target, &account).unwrap();

        join_presets(&source, &target).unwrap();

        let joined = munrel_presets::load_modes_readonly(&target).unwrap();
        let name = |id: &str| joined.iter().find(|m| m.id == id).map(|m| m.name.clone());
        assert_eq!(name("mine").as_deref(), Some("Local"));
        assert_eq!(name("both").as_deref(), Some("Account"));
        assert_eq!(joined.len(), 4);
        assert!(!source.exists());
    }
}
