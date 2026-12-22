// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Secrets on a phone: the system store first, the private files of the app
//! sandbox only where the system store cannot exist.
//!
//! Unlike [`crate::secrets::WithFallback`], a passing failure of the system
//! store (device still locked, say) is reported as an error: a secret is never
//! silently written in the clear, and a stored one is never taken for missing.
//!
//! * [`SystemStore`] — the system store, which says whether it is absent for
//!   good ([`SystemError::Unavailable`]) or only failed this time.
//! * [`SystemFirst`] — a [`SecretBackend`] over it and [`PrivateFiles`]. A
//!   secret an earlier build left in a file moves to the system store the
//!   first time it is read.
//! * [`SealedFiles`] — a [`SystemStore`] for a platform whose key store holds
//!   keys rather than secrets (Android): each secret is a file encrypted by a
//!   [`KeyWrapper`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::error::StoreError;
use crate::secrets::{PrivateFiles, SecretBackend, FALLBACK_WARNING};

/// Apple `errSecMissingEntitlement`: the build may not use the Keychain at all
/// (an unsigned simulator build, say).
pub const MISSING_ENTITLEMENT: i32 = -34018;

/// Why the system store did not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SystemError {
    /// This build or device has no usable system store.
    #[error("{0}")]
    Unavailable(String),
    /// The store exists but refused this call.
    #[error("{0}")]
    Failed(String),
}

/// The error for an Apple Security status.
pub fn keychain_error(code: i32, message: String) -> SystemError {
    if code == MISSING_ENTITLEMENT {
        SystemError::Unavailable(message)
    } else {
        SystemError::Failed(message)
    }
}

/// The system secret store. Same contract as [`SecretBackend`].
pub trait SystemStore: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, SystemError>;
    fn set(&self, account: &str, value: &[u8]) -> Result<(), SystemError>;
    fn delete(&self, account: &str) -> Result<(), SystemError>;
}

/// The system store first, the private files only when it is unavailable.
pub struct SystemFirst<S> {
    system: S,
    files: PrivateFiles,
    /// A move from a file must not overwrite a newer write.
    order: Mutex<()>,
    fell_back: AtomicBool,
}

impl<S: SystemStore> SystemFirst<S> {
    pub fn new(system: S, files: PrivateFiles) -> Self {
        Self {
            system,
            files,
            order: Mutex::new(()),
            fell_back: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn fall_back(&self, reason: &str) {
        if !self.fell_back.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                reason,
                "system secret store unavailable, using private files"
            );
        }
    }

    /// Move a file secret to the system store; the file goes only once the
    /// store gives the same bytes back.
    fn migrate(&self, account: &str, value: &[u8]) {
        let moved = self
            .system
            .set(account, value)
            .and_then(|()| self.system.get(account))
            .map(|read| read.as_deref() == Some(value));
        match moved {
            Ok(true) => {
                if let Err(error) = self.files.delete(account) {
                    tracing::warn!(%error, "moved secret, but its file could not be removed");
                }
            }
            Ok(false) => tracing::warn!("system secret store did not return what it was given"),
            Err(SystemError::Unavailable(reason)) => self.fall_back(&reason),
            Err(error) => tracing::warn!(%error, "secret not moved to the system store yet"),
        }
    }
}

impl<S: SystemStore> SecretBackend for SystemFirst<S> {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let _order = self.lock();
        match self.system.get(account) {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) => {
                let file = self.files.get(account)?;
                if let Some(value) = &file {
                    self.migrate(account, value);
                }
                Ok(file)
            }
            Err(SystemError::Unavailable(reason)) => {
                self.fall_back(&reason);
                self.files.get(account)
            }
            Err(SystemError::Failed(reason)) => match self.files.get(account)? {
                Some(value) => Ok(Some(value)),
                None => Err(StoreError::new(reason)),
            },
        }
    }

    fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
        let _order = self.lock();
        match self.system.set(account, value) {
            Ok(()) => {
                if let Err(error) = self.files.delete(account) {
                    tracing::warn!(%error, "stored secret, but its old file could not be removed");
                }
                Ok(())
            }
            Err(SystemError::Unavailable(reason)) => {
                self.fall_back(&reason);
                // An older copy in the system store must not win later.
                let _ = self.system.delete(account);
                self.files.set(account, value)
            }
            Err(SystemError::Failed(reason)) => Err(StoreError::new(reason)),
        }
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        let _order = self.lock();
        let system = self.system.delete(account);
        self.files.delete(account)?;
        match system {
            Ok(()) => Ok(()),
            Err(SystemError::Unavailable(reason)) => {
                self.fall_back(&reason);
                Ok(())
            }
            Err(SystemError::Failed(reason)) => Err(StoreError::new(reason)),
        }
    }

    fn warning(&self) -> Option<String> {
        self.fell_back
            .load(Ordering::SeqCst)
            .then(|| FALLBACK_WARNING.to_owned())
    }
}

// ── Sealed files ────────────────────────────────────────────────────────

/// A sealed secret: the nonce and the ciphertext with its tag.
#[derive(Clone, PartialEq, Eq)]
pub struct Sealed {
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

/// Authenticated encryption with a key that never leaves the system.
pub trait KeyWrapper: Send + Sync {
    fn seal(&self, aad: &[u8], plain: &[u8]) -> Result<Sealed, SystemError>;
    /// `None` when the secret can never be opened again: the key is gone, or
    /// is not the one that sealed it (files restored on another device).
    fn open(&self, aad: &[u8], sealed: &Sealed) -> Result<Option<Vec<u8>>, SystemError>;
}

/// Magic and version of a sealed file.
const MAGIC: &[u8; 4] = b"MSK1";

/// `MSK1 ‖ nonce length (1 byte) ‖ nonce ‖ ciphertext`.
pub fn encode_sealed(sealed: &Sealed) -> Result<Vec<u8>, SystemError> {
    let length = u8::try_from(sealed.nonce.len())
        .ok()
        .filter(|length| *length > 0)
        .ok_or_else(|| SystemError::Failed("sealed secret: bad nonce length".into()))?;
    let mut out = MAGIC.to_vec();
    out.push(length);
    out.extend_from_slice(&sealed.nonce);
    out.extend_from_slice(&sealed.ciphertext);
    Ok(out)
}

/// The reverse of [`encode_sealed`].
pub fn decode_sealed(bytes: &[u8]) -> Result<Sealed, SystemError> {
    let corrupt = || SystemError::Failed("sealed secret: unreadable file".into());
    let rest = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(corrupt)?;
    let (&length, rest) = rest.split_first().ok_or_else(corrupt)?;
    let length = usize::from(length);
    if length == 0 || rest.len() <= length {
        return Err(corrupt());
    }
    let (nonce, ciphertext) = rest.split_at(length);
    Ok(Sealed {
        nonce: nonce.to_vec(),
        ciphertext: ciphertext.to_vec(),
    })
}

/// One encrypted file per secret. A sealed file cannot be moved to another
/// service or name: both are authenticated.
pub struct SealedFiles<W> {
    wrapper: W,
    service: String,
    files: PrivateFiles,
}

impl<W: KeyWrapper> SealedFiles<W> {
    pub fn new(wrapper: W, service: &str, dir: impl Into<PathBuf>) -> Self {
        Self {
            wrapper,
            service: service.to_owned(),
            files: PrivateFiles::new(dir),
        }
    }

    fn aad(&self, account: &str) -> Vec<u8> {
        format!("{}\0{account}", self.service).into_bytes()
    }
}

fn file_error(error: StoreError) -> SystemError {
    SystemError::Failed(error.0)
}

impl<W: KeyWrapper> SystemStore for SealedFiles<W> {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, SystemError> {
        let Some(bytes) = self.files.get(account).map_err(file_error)? else {
            return Ok(None);
        };
        let sealed = decode_sealed(&bytes)?;
        // The secret exists: a missing key store is a failure here, so that it
        // is not taken for an absent secret and replaced.
        self.wrapper
            .open(&self.aad(account), &sealed)
            .map_err(|error| match error {
                SystemError::Unavailable(reason) => SystemError::Failed(reason),
                failed => failed,
            })
    }

    fn set(&self, account: &str, value: &[u8]) -> Result<(), SystemError> {
        let sealed = self.wrapper.seal(&self.aad(account), value)?;
        self.files
            .set(account, &encode_sealed(&sealed)?)
            .map_err(file_error)
    }

    fn delete(&self, account: &str) -> Result<(), SystemError> {
        self.files.delete(account).map_err(file_error)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;

    /// A system store that can be told to fail either way.
    #[derive(Default, Clone)]
    struct Fake {
        entries: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        failure: Arc<Mutex<Option<SystemError>>>,
    }

    impl Fake {
        fn fail(&self, failure: Option<SystemError>) {
            *self.failure.lock().unwrap() = failure;
        }
        fn check(&self) -> Result<(), SystemError> {
            self.failure.lock().unwrap().clone().map_or(Ok(()), Err)
        }
        fn entry(&self, account: &str) -> Option<Vec<u8>> {
            self.entries.lock().unwrap().get(account).cloned()
        }
    }

    impl SystemStore for Fake {
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, SystemError> {
            self.check()?;
            Ok(self.entry(account))
        }
        fn set(&self, account: &str, value: &[u8]) -> Result<(), SystemError> {
            self.check()?;
            self.entries
                .lock()
                .unwrap()
                .insert(account.into(), value.into());
            Ok(())
        }
        fn delete(&self, account: &str) -> Result<(), SystemError> {
            self.check()?;
            self.entries.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn setup() -> (tempfile::TempDir, Fake, PrivateFiles, SystemFirst<Fake>) {
        let dir = tempfile::tempdir().unwrap();
        let files = PrivateFiles::new(dir.path());
        let system = Fake::default();
        let store = SystemFirst::new(system.clone(), files.clone());
        (dir, system, files, store)
    }

    fn unavailable() -> SystemError {
        SystemError::Unavailable("no entitlement".into())
    }

    fn locked() -> SystemError {
        SystemError::Failed("locked".into())
    }

    #[test]
    fn only_a_missing_entitlement_makes_the_keychain_unavailable() {
        assert!(matches!(
            keychain_error(MISSING_ENTITLEMENT, "x".into()),
            SystemError::Unavailable(_)
        ));
        // errSecInteractionNotAllowed: the device is locked, not without a Keychain.
        assert!(matches!(
            keychain_error(-25308, "x".into()),
            SystemError::Failed(_)
        ));
    }

    #[test]
    fn a_file_secret_moves_to_the_system_store_when_read() {
        let (_dir, system, files, store) = setup();
        files.set("session", b"old").unwrap();
        assert_eq!(
            store.get("session").unwrap().as_deref(),
            Some(b"old".as_slice())
        );
        assert_eq!(system.entry("session").as_deref(), Some(b"old".as_slice()));
        assert!(files.get("session").unwrap().is_none());
        assert!(store.warning().is_none());
    }

    #[test]
    fn an_unavailable_store_keeps_the_private_files_and_says_so() {
        let (_dir, system, files, store) = setup();
        files.set("session", b"old").unwrap();
        system.fail(Some(unavailable()));
        assert_eq!(
            store.get("session").unwrap().as_deref(),
            Some(b"old".as_slice())
        );
        store.set("session", b"new").unwrap();
        assert_eq!(
            files.get("session").unwrap().as_deref(),
            Some(b"new".as_slice())
        );
        assert_eq!(store.warning().as_deref(), Some(FALLBACK_WARNING));
        store.delete("session").unwrap();
        assert!(files.get("session").unwrap().is_none());
    }

    #[test]
    fn a_passing_failure_never_writes_in_the_clear_nor_reads_as_missing() {
        let (_dir, system, files, store) = setup();
        system.fail(Some(locked()));
        assert!(store.get("session").is_err());
        assert!(store.set("session", b"v").is_err());
        assert!(store.delete("session").is_err());
        assert!(files.get("session").unwrap().is_none());
        files.set("session", b"legacy").unwrap();
        assert_eq!(
            store.get("session").unwrap().as_deref(),
            Some(b"legacy".as_slice())
        );
        assert!(files.get("session").unwrap().is_some(), "not moved yet");
    }

    #[test]
    fn a_successful_write_leaves_no_file() {
        let (_dir, _system, files, store) = setup();
        files.set("session", b"old").unwrap();
        store.set("session", b"new").unwrap();
        assert!(files.get("session").unwrap().is_none());
        assert_eq!(
            store.get("session").unwrap().as_deref(),
            Some(b"new".as_slice())
        );
    }

    /// Not encryption: binds the key and the AAD the way an AEAD tag would.
    struct FakeWrapper {
        key: u8,
        gone: bool,
    }

    impl KeyWrapper for FakeWrapper {
        fn seal(&self, aad: &[u8], plain: &[u8]) -> Result<Sealed, SystemError> {
            if self.gone {
                return Err(unavailable());
            }
            let mut ciphertext: Vec<u8> = plain.iter().map(|b| b ^ self.key).collect();
            ciphertext.extend_from_slice(aad);
            ciphertext.push(self.key);
            Ok(Sealed {
                nonce: vec![7; 12],
                ciphertext,
            })
        }
        fn open(&self, aad: &[u8], sealed: &Sealed) -> Result<Option<Vec<u8>>, SystemError> {
            if self.gone {
                return Err(unavailable());
            }
            let mut tag = aad.to_vec();
            tag.push(self.key);
            Ok(sealed
                .ciphertext
                .strip_suffix(tag.as_slice())
                .map(|body| body.iter().map(|b| b ^ self.key).collect()))
        }
    }

    fn sealed_files(dir: &std::path::Path, key: u8, gone: bool) -> SealedFiles<FakeWrapper> {
        SealedFiles::new(FakeWrapper { key, gone }, "test.service", dir)
    }

    #[test]
    fn the_sealed_format_round_trips_and_refuses_damage() {
        let sealed = Sealed {
            nonce: vec![1; 12],
            ciphertext: vec![2; 20],
        };
        let bytes = encode_sealed(&sealed).unwrap();
        assert_eq!(&bytes[..5], b"MSK1\x0c");
        assert!(decode_sealed(&bytes).unwrap() == sealed);
        for bad in [
            &b""[..],
            b"MSK1",
            b"MSK1\x00abc",
            b"MSK1\x0cshort",
            b"XXXX\x01ab",
        ] {
            assert!(decode_sealed(bad).is_err());
        }
        assert!(encode_sealed(&Sealed {
            nonce: Vec::new(),
            ciphertext: vec![1]
        })
        .is_err());
    }

    #[test]
    fn a_sealed_file_is_bound_to_its_name_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = sealed_files(dir.path(), 5, false);
        store.set("a", b"test-only-secret").unwrap();
        let raw = std::fs::read(dir.path().join("a.secret")).unwrap();
        assert!(!raw.windows(16).any(|w| w == b"test-only-secret"));
        assert_eq!(
            store.get("a").unwrap().as_deref(),
            Some(b"test-only-secret".as_slice())
        );
        std::fs::copy(dir.path().join("a.secret"), dir.path().join("b.secret")).unwrap();
        assert_eq!(store.get("b").unwrap(), None);
        assert_eq!(sealed_files(dir.path(), 6, false).get("a").unwrap(), None);
        // The key store being away is a failure, not an absent secret.
        let away = sealed_files(dir.path(), 5, true);
        assert!(matches!(away.get("a"), Err(SystemError::Failed(_))));
        assert_eq!(away.get("missing"), Ok(None));
        store.delete("a").unwrap();
        assert_eq!(store.get("a").unwrap(), None);
    }
}
