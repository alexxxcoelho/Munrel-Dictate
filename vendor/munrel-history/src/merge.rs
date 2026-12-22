// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Moves one capture folder's history into another: the dictations made
//! before signing in join the account's history.
//!
//! Entries, their audio folders and the dictionary are copied first; the
//! source goes only once everything is in place. An interrupted run is simply
//! run again: what already arrived is recognised and not written twice.

use std::fs;
use std::path::{Path, PathBuf};

use munrel_store::{HistoryFilter, HistoryStore};
use serde_json::Value;

use crate::{dictionary, err, Result};

const DB: &str = "history.db";
const RECORDINGS: &str = "recordings";
const DICTIONARY: &str = "word_replacements.json";

/// Whether `source` (a capture folder) holds anything to move.
pub fn pending(source: &Path) -> bool {
    source.join(DB).is_file() || source.join(DICTIONARY).is_file()
}

/// Moves the history and the dictionary of `source` into `target` (two
/// capture folders). Nothing may have `source` open. Returns how many entries
/// arrived in this run.
pub fn move_into(source: &Path, target: &Path) -> Result<usize> {
    if source == target {
        return err("the two histories are the same");
    }
    let moved = copy_entries(source, target)?;
    dictionary::merge_in(&source.join(DICTIONARY), &target.join(DICTIONARY))?;
    // The database goes first: without it, a folder left behind by a failed
    // removal is only disk space, never a second import.
    for name in [DB, "history.db-wal", "history.db-shm", DICTIONARY] {
        remove(fs::remove_file(source.join(name)))?;
    }
    remove(fs::remove_dir_all(source.join(RECORDINGS)))?;
    Ok(moved)
}

fn remove(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn copy_entries(source: &Path, target: &Path) -> Result<usize> {
    if !source.join(DB).is_file() {
        return Ok(0);
    }
    let from = HistoryStore::open(&source.join(DB))?;
    let to = HistoryStore::open(&target.join(DB))?;
    let mut moved = 0;
    for mut record in from.list(&HistoryFilter::default())? {
        let id = record.id.clone();
        if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
            return err(format!("invalid entry id: {id}"));
        }
        let mut tracks = from.tracks(&id)?;
        // Already there with its tracks: a previous run copied it (and the
        // user may have edited it since).
        if to.get(&id)?.is_some() && to.tracks(&id)?.len() == tracks.len() {
            continue;
        }
        let old = source.join(RECORDINGS).join(&id);
        let new = target.join(RECORDINGS).join(&id);
        copy_folder(&old, &new)?;
        record.json = rebase_json(&record.json, &old, &new)?;
        if let Some(artifact) = &record.artifact_json {
            record.artifact_json = Some(rebase_json(artifact, &old, &new)?);
        }
        for track in &mut tracks {
            if let Some(path) = rebase(&track.path, &old, &new) {
                track.path = path;
            }
        }
        to.upsert(&record)?;
        to.set_tracks(&id, &tracks)?;
        moved += 1;
    }
    Ok(moved)
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    if !from.is_dir() {
        return Ok(()); // text only
    }
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let destination: PathBuf = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_folder(&entry.path(), &destination)?;
        } else {
            fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

/// `saved` under `new` when it is a path inside `old`.
fn rebase(saved: &str, old: &Path, new: &Path) -> Option<String> {
    let rest = Path::new(saved).strip_prefix(old).ok()?;
    Some(new.join(rest).to_string_lossy().into_owned())
}

fn rebase_json(json: &str, old: &Path, new: &Path) -> Result<String> {
    fn walk(value: &mut Value, old: &Path, new: &Path) {
        match value {
            Value::String(text) => {
                if let Some(path) = rebase(text, old, new) {
                    *text = path;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, old, new)),
            Value::Object(map) => map.values_mut().for_each(|v| walk(v, old, new)),
            _ => {}
        }
    }
    let mut value: Value = serde_json::from_str(json)?;
    walk(&mut value, old, new);
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use munrel_store::{AudioTrack, RecordingRecord};
    use serde_json::json;

    fn add(dir: &Path, id: &str, text: &str) {
        let folder = dir.join(RECORDINGS).join(id);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("audio.flac"), text).unwrap();
        let audio = folder.join("audio.flac").to_string_lossy().into_owned();
        let store = HistoryStore::open(&dir.join(DB)).unwrap();
        store
            .upsert(&RecordingRecord {
                id: id.into(),
                created_at: "2026-01-01T10:00:00Z".into(),
                status: "completed".into(),
                text: text.into(),
                json: json!({ "id": id, "text": text, "metadata": { "audioPath": audio } })
                    .to_string(),
                artifact_json: Some(json!({ "stems": [{ "path": audio }] }).to_string()),
                ..Default::default()
            })
            .unwrap();
        let track = AudioTrack {
            role: "main".into(),
            path: "audio.flac".into(),
            format: "flac".into(),
            ..Default::default()
        };
        store.set_tracks(id, &[track]).unwrap();
    }

    fn draft(source: &str) -> dictionary::Draft {
        dictionary::Draft {
            source_pattern: source.into(),
            replacement: "x".into(),
            case_sensitive: false,
            whole_word: true,
            scope: "global".into(),
            scope_value: String::new(),
        }
    }

    #[test]
    fn entries_audio_and_dictionary_move_and_the_source_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let (local, account) = (tmp.path().join("local"), tmp.path().join("account"));
        add(&local, "a", "before signing in");
        add(&account, "b", "already there");
        dictionary::add_in(&local.join(DICTIONARY), &draft("one")).unwrap();
        dictionary::add_in(&local.join(DICTIONARY), &draft("both")).unwrap();
        dictionary::add_in(&account.join(DICTIONARY), &draft("both")).unwrap();

        assert!(pending(&local));
        assert_eq!(move_into(&local, &account).unwrap(), 1);

        let store = HistoryStore::open(&account.join(DB)).unwrap();
        assert_eq!(store.count().unwrap(), 2);
        let audio = account.join(RECORDINGS).join("a").join("audio.flac");
        assert_eq!(fs::read_to_string(&audio).unwrap(), "before signing in");
        let record = store.get("a").unwrap().unwrap();
        let entry: Value = serde_json::from_str(&record.json).unwrap();
        assert_eq!(
            entry["metadata"]["audioPath"],
            audio.to_string_lossy().as_ref()
        );
        let artifact: Value = serde_json::from_str(&record.artifact_json.unwrap()).unwrap();
        assert_eq!(
            artifact["stems"][0]["path"],
            audio.to_string_lossy().as_ref()
        );
        assert_eq!(store.tracks("a").unwrap().len(), 1);
        let rules = dictionary::list_in(&account.join(DICTIONARY)).unwrap();
        assert_eq!(
            rules
                .iter()
                .map(|r| r.source_pattern.as_str())
                .collect::<Vec<_>>(),
            ["both", "one"]
        );

        assert!(!pending(&local));
        assert!(!local.join(RECORDINGS).exists());
        assert_eq!(move_into(&local, &account).unwrap(), 0);
    }

    #[test]
    fn an_interrupted_run_is_finished_without_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let (local, account) = (tmp.path().join("local"), tmp.path().join("account"));
        add(&local, "done", "original");
        add(&local, "half", "half");
        // The earlier run brought "done" (edited since) and stopped between
        // the row and the tracks of "half".
        add(&account, "done", "edited in the account");
        add(&account, "half", "half");
        HistoryStore::open(&account.join(DB))
            .unwrap()
            .set_tracks("half", &[])
            .unwrap();

        assert_eq!(move_into(&local, &account).unwrap(), 1);
        let store = HistoryStore::open(&account.join(DB)).unwrap();
        assert_eq!(store.count().unwrap(), 2);
        assert_eq!(
            store.get("done").unwrap().unwrap().text,
            "edited in the account"
        );
        assert_eq!(store.tracks("half").unwrap().len(), 1);
    }

    #[test]
    fn a_failed_copy_keeps_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let (local, account) = (tmp.path().join("local"), tmp.path().join("account"));
        add(&local, "a", "kept");
        fs::create_dir_all(&account).unwrap();
        // A file where the recordings folder must go.
        fs::write(account.join(RECORDINGS), "").unwrap();
        assert!(move_into(&local, &account).is_err());
        assert_eq!(
            HistoryStore::open(&local.join(DB))
                .unwrap()
                .count()
                .unwrap(),
            1
        );
        assert!(local
            .join(RECORDINGS)
            .join("a")
            .join("audio.flac")
            .is_file());
    }
}
