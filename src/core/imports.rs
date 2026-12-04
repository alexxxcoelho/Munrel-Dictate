// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The « Fichiers » tab's list: the files imported on this computer, newest
//! first. The transcript itself is a history entry (shared with the other
//! Munrel apps of the account); this list only remembers which entries came
//! from a file, under which name. A file being transcribed has no entry yet.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// One imported file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Imported {
    /// The history entry (`""` while it is transcribed or after a failure).
    pub entry: String,
    /// The file name (never the path: the original is not kept).
    pub name: String,
    /// Length of the audio, ms (0 until known).
    pub duration_ms: u64,
    /// Words of the transcript.
    pub words: u64,
}

/// Rows kept at most.
pub const KEEP: usize = 200;

/// Reads the list (an unreadable file is an empty list).
pub fn load(path: &Path) -> Vec<Imported> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save(path: &Path, list: &[Imported]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?;
    std::fs::write(path, bytes)
}

/// Adds a finished import on top (pure); an entry already listed moves up.
pub fn push(list: &mut Vec<Imported>, item: Imported) {
    list.retain(|i| item.entry.is_empty() || i.entry != item.entry);
    list.insert(0, item);
    list.truncate(KEEP);
}

/// Drops the rows whose entry the history no longer has (pure).
pub fn keep_existing(list: &mut Vec<Imported>, exists: impl Fn(&str) -> bool) {
    list.retain(|i| !i.entry.is_empty() && exists(&i.entry));
}

/// The file name of a path, for the list.
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The entry ids of the list (the « Dictées » tab leaves them out).
pub fn entries(list: &[Imported]) -> Vec<String> {
    list.iter()
        .map(|i| i.entry.clone())
        .filter(|e| !e.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(entry: &str, name: &str) -> Imported {
        Imported {
            entry: entry.into(),
            name: name.into(),
            duration_ms: 0,
            words: 0,
        }
    }

    #[test]
    fn newest_first_without_duplicates() {
        let mut list = vec![item("a", "a.m4a"), item("b", "b.mov")];
        push(&mut list, item("b", "b.mov"));
        assert_eq!(entries(&list), vec!["b".to_owned(), "a".to_owned()]);
        push(&mut list, item("c", "c.wav"));
        assert_eq!(list[0].name, "c.wav");
    }

    #[test]
    fn deleted_entries_leave_the_list() {
        let mut list = vec![item("a", "a"), item("b", "b"), item("", "failed")];
        keep_existing(&mut list, |id| id == "b");
        assert_eq!(entries(&list), vec!["b".to_owned()]);
    }

    #[test]
    fn round_trip_and_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imports.json");
        assert!(load(&path).is_empty());
        save(&path, &[item("a", "a.m4a")]).unwrap();
        assert_eq!(load(&path), vec![item("a", "a.m4a")]);
        std::fs::write(&path, b"{").unwrap();
        assert!(load(&path).is_empty());
        assert_eq!(file_name(Path::new("/x/y/note.m4a")), "note.m4a");
    }
}
