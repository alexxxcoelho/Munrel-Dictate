// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! A file the application ships next to its executable (the bundled speech
//! model, the voice-activity detector), pinned by exact size and SHA-256 and
//! verified **once**.
//!
//! Hashing a model of several hundred megabytes on every launch is wasteful,
//! trusting the size alone is not a verification. So the first load hashes the
//! file and records a stamp (path, size, modification time, digest) in a small
//! JSON file; later loads compare the stamp with the file's metadata and only
//! hash again when anything changed (an update replaced the file, someone
//! edited it, the stamp is missing or belongs to another pin).
//!
//! The digest function is passed in by the caller so this crate stays free of
//! a hashing dependency; any streaming SHA-256 returning lowercase hex fits.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

/// What a shipped file must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pin<'a> {
    /// Lowercase or uppercase hex, 64 characters.
    pub sha256: &'a str,
    /// Exact size in bytes; `0` means "not pinned" and is refused.
    pub size_bytes: u64,
}

impl Pin<'_> {
    /// A usable pin: a 64-hex digest and a non-zero size.
    pub fn is_valid(&self) -> bool {
        self.size_bytes > 0
            && self.sha256.len() == 64
            && self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

/// How a successful verification was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verified {
    /// The file was hashed now (first load, or something changed).
    Hashed,
    /// A stamp from an earlier hash still matches the file's metadata.
    FromStamp,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PinError {
    #[error("the pin is not a 64-hex SHA-256 with a size")]
    InvalidPin,
    #[error("file missing: {0}")]
    Missing(String),
    #[error("size differs: expected {expected} bytes, found {actual}")]
    WrongSize { expected: u64, actual: u64 },
    #[error("SHA-256 differs: expected {expected}, found {actual}")]
    WrongDigest { expected: String, actual: String },
    #[error("cannot read the file: {0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    sha256: String,
    size_bytes: u64,
    /// Modification time in nanoseconds since the epoch (0 when unknown).
    modified_ns: u128,
}

/// Verify `path` against `pin`, hashing only when no matching stamp exists.
///
/// `stamps` is the JSON file that remembers earlier verifications (created on
/// first success; an unreadable file is treated as empty). A failed
/// verification removes any stamp for `path`, so the next call hashes again.
pub fn verify_once(
    path: &Path,
    pin: Pin<'_>,
    stamps: &Path,
    hash: impl FnOnce(&Path) -> io::Result<String>,
) -> Result<Verified, PinError> {
    if !pin.is_valid() {
        return Err(PinError::InvalidPin);
    }
    let key = path.to_string_lossy().into_owned();
    let metadata = std::fs::metadata(path).map_err(|_| PinError::Missing(key.clone()))?;
    if !metadata.is_file() {
        return Err(PinError::Missing(key));
    }
    let mut book = read_stamps(stamps);
    let current = Stamp {
        sha256: pin.sha256.to_ascii_lowercase(),
        size_bytes: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos()),
    };
    if metadata.len() != pin.size_bytes {
        forget(&mut book, &key, stamps);
        return Err(PinError::WrongSize {
            expected: pin.size_bytes,
            actual: metadata.len(),
        });
    }
    if current.modified_ns != 0 && book.get(&key) == Some(&current) {
        return Ok(Verified::FromStamp);
    }
    let actual = hash(path).map_err(|error| PinError::Io(error.to_string()))?;
    if !actual.eq_ignore_ascii_case(pin.sha256) {
        forget(&mut book, &key, stamps);
        return Err(PinError::WrongDigest {
            expected: current.sha256,
            actual: actual.to_ascii_lowercase(),
        });
    }
    book.insert(key, current);
    if let Err(error) = write_stamps(stamps, &book) {
        // The file is verified; only the memo is lost (next load hashes again).
        tracing::warn!(%error, "could not record the verification stamp");
    }
    Ok(Verified::Hashed)
}

fn read_stamps(path: &Path) -> BTreeMap<String, Stamp> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn forget(book: &mut BTreeMap<String, Stamp>, key: &str, stamps: &Path) {
    if book.remove(key).is_some() {
        let _ = write_stamps(stamps, book);
    }
}

fn write_stamps(path: &Path, book: &BTreeMap<String, Stamp>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(book).map_err(io::Error::other)?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const DIGEST: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("model.gguf");
        std::fs::write(&file, b"hello").unwrap();
        let stamps = dir.path().join("state").join("verified.json");
        (dir, file, stamps)
    }

    fn pin() -> Pin<'static> {
        Pin {
            sha256: DIGEST,
            size_bytes: 5,
        }
    }

    #[test]
    fn the_first_load_hashes_and_the_next_ones_trust_the_stamp() {
        let (_dir, file, stamps) = fixture();
        let calls = Cell::new(0);
        let hash = |_: &Path| {
            calls.set(calls.get() + 1);
            Ok(DIGEST.to_uppercase())
        };
        assert_eq!(
            verify_once(&file, pin(), &stamps, hash),
            Ok(Verified::Hashed)
        );
        assert_eq!(
            verify_once(&file, pin(), &stamps, hash),
            Ok(Verified::FromStamp)
        );
        assert_eq!(
            verify_once(&file, pin(), &stamps, hash),
            Ok(Verified::FromStamp)
        );
        assert_eq!(calls.get(), 1, "hashed exactly once");
        assert!(stamps.is_file());
    }

    #[test]
    fn a_wrong_digest_is_refused_and_never_stamped() {
        let (_dir, file, stamps) = fixture();
        let wrong = |_: &Path| Ok("0".repeat(64));
        let error = verify_once(&file, pin(), &stamps, wrong).unwrap_err();
        assert!(matches!(error, PinError::WrongDigest { .. }), "{error}");
        // Still refused next time: no stamp was written.
        assert!(verify_once(&file, pin(), &stamps, wrong).is_err());
    }

    #[test]
    fn a_size_change_is_caught_without_hashing_even_after_a_stamp() {
        let (_dir, file, stamps) = fixture();
        verify_once(&file, pin(), &stamps, |_| Ok(DIGEST.into())).unwrap();
        std::fs::write(&file, b"hello, tampered").unwrap();
        let error = verify_once(&file, pin(), &stamps, |_| panic!("must not hash")).unwrap_err();
        assert_eq!(
            error,
            PinError::WrongSize {
                expected: 5,
                actual: 15
            }
        );
    }

    #[test]
    fn a_replaced_file_of_the_same_size_is_hashed_again() {
        let (_dir, file, stamps) = fixture();
        verify_once(&file, pin(), &stamps, |_| Ok(DIGEST.into())).unwrap();
        // Same size, different bytes and a later modification time.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&file, b"HELLO").unwrap();
        let hashed = Cell::new(false);
        let result = verify_once(&file, pin(), &stamps, |_| {
            hashed.set(true);
            Ok("f".repeat(64))
        });
        assert!(
            hashed.get(),
            "metadata changed: the stamp must not be trusted"
        );
        assert!(matches!(result, Err(PinError::WrongDigest { .. })));
    }

    #[test]
    fn a_stamp_for_another_pin_does_not_count() {
        let (_dir, file, stamps) = fixture();
        verify_once(&file, pin(), &stamps, |_| Ok(DIGEST.into())).unwrap();
        let other = "a".repeat(64);
        let result = verify_once(
            &file,
            Pin {
                sha256: &other,
                size_bytes: 5,
            },
            &stamps,
            |_| Ok(DIGEST.into()),
        );
        assert!(matches!(result, Err(PinError::WrongDigest { .. })));
    }

    #[test]
    fn missing_files_and_unpinned_entries_fail_closed() {
        let (dir, _file, stamps) = fixture();
        let absent = dir.path().join("absent.gguf");
        assert!(matches!(
            verify_once(&absent, pin(), &stamps, |_| Ok(DIGEST.into())),
            Err(PinError::Missing(_))
        ));
        let unpinned = Pin {
            sha256: "",
            size_bytes: 5,
        };
        assert_eq!(
            verify_once(&absent, unpinned, &stamps, |_| Ok(DIGEST.into())),
            Err(PinError::InvalidPin)
        );
        let no_size = Pin {
            sha256: DIGEST,
            size_bytes: 0,
        };
        assert!(!no_size.is_valid());
    }

    #[test]
    fn an_unreadable_stamp_file_is_treated_as_empty() {
        let (_dir, file, stamps) = fixture();
        std::fs::create_dir_all(stamps.parent().unwrap()).unwrap();
        std::fs::write(&stamps, b"{not json").unwrap();
        assert_eq!(
            verify_once(&file, pin(), &stamps, |_| Ok(DIGEST.into())),
            Ok(Verified::Hashed)
        );
    }
}
