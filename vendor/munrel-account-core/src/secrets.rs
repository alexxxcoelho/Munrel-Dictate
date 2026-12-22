// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where secrets live.
//!
//! * [`Keychain`] — the OS secret store: the macOS or iOS Keychain (generic
//!   passwords) or the Windows Credential Manager (generic credentials),
//!   under a service name the app chooses (its bundle id, say).
//! * [`system_secrets`] — what an app uses: the OS store of the platform with
//!   its fallback. On Android the secrets are files encrypted by a key held in
//!   the Android Keystore; phones follow the rules of [`crate::phone`].
//! * [`PrivateFiles`] — one file per secret in a folder only the user can
//!   read (`0700` folder, `0600` files on Unix). Used only as a fallback.
//! * [`WithFallback`] — the OS store first; when it fails (no secret
//!   service, access refused, entry too large) the private files, and a
//!   warning the app can show once.
//! * [`MemorySecrets`] — a fake OS store for tests, which can be told to
//!   fail like an unavailable Keychain.
//! * [`SecretTokenStore`] — a [`TokenStore`] that keeps the session (tokens
//!   and who signed in) as one secret entry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::StoreError;
use crate::tokens::TokenStore;
use crate::types::{Profile, TokenPair};

/// A place that keeps named secrets for one app. Calls may block (an OS
/// prompt): [`SecretTokenStore`] runs them off the async threads.
pub trait SecretBackend: Send + Sync {
    /// The secret, or `None` when there is none.
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError>;
    /// Create or replace a secret.
    fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError>;
    /// Remove a secret; removing a missing one succeeds.
    fn delete(&self, account: &str) -> Result<(), StoreError>;
    /// A sentence for the user when secrets are not where they should be
    /// (the OS store was unavailable and a fallback was used).
    fn warning(&self) -> Option<String> {
        None
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── OS secret store ─────────────────────────────────────────────────────

/// The OS secret store, under one service name.
#[derive(Debug, Clone)]
pub struct Keychain {
    service: String,
}

impl Keychain {
    pub fn new(service: &str) -> Self {
        Self {
            service: service.to_owned(),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    /// Whether this platform has an OS secret store this crate uses.
    pub const fn supported() -> bool {
        cfg!(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "windows"
        ))
    }
}

#[cfg(target_os = "macos")]
mod os {
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    use super::{Keychain, SecretBackend, StoreError};

    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn error(what: &str, e: security_framework::base::Error) -> StoreError {
        StoreError::new(format!("Keychain {what}: {e} ({})", e.code()))
    }

    impl SecretBackend for Keychain {
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
            match get_generic_password(&self.service, account) {
                Ok(value) => Ok(Some(value)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(error("read", e)),
            }
        }

        fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
            set_generic_password(&self.service, account, value).map_err(|e| error("write", e))
        }

        fn delete(&self, account: &str) -> Result<(), StoreError> {
            match delete_generic_password(&self.service, account) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(error("delete", e)),
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod os {
    use std::sync::Arc;

    use keyring_core::{CredentialStore, Entry, Error};

    use super::{Keychain, SecretBackend, StoreError};

    fn error(what: &str, e: Error) -> StoreError {
        StoreError::new(format!("Credential Manager {what}: {e}"))
    }

    impl Keychain {
        fn entry(&self, account: &str) -> Result<Entry, StoreError> {
            let store: Arc<CredentialStore> =
                windows_native_keyring_store::Store::new().map_err(|e| error("open", e))?;
            Entry::new_in_store(&store, &self.service, account).map_err(|e| error("entry", e))
        }
    }

    impl SecretBackend for Keychain {
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
            match self.entry(account)?.get_secret() {
                Ok(value) => Ok(Some(value)),
                Err(Error::NoEntry) => Ok(None),
                Err(e) => Err(error("read", e)),
            }
        }

        fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
            self.entry(account)?
                .set_secret(value)
                .map_err(|e| error("write", e))
        }

        fn delete(&self, account: &str) -> Result<(), StoreError> {
            match self.entry(account)?.delete_credential() {
                Ok(()) | Err(Error::NoEntry) => Ok(()),
                Err(e) => Err(error("delete", e)),
            }
        }
    }
}

/// The data-protection Keychain: items are readable after the first unlock
/// and stay on this device.
#[cfg(target_os = "ios")]
mod os {
    use security_framework::access_control::{ProtectionMode, SecAccessControl};
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
        set_generic_password_options, PasswordOptions,
    };

    use super::{Keychain, SecretBackend, StoreError};
    use crate::phone::{keychain_error, SystemError, SystemStore};

    /// `errSecItemNotFound`.
    const NOT_FOUND: i32 = -25300;

    fn error(what: &str, e: security_framework::base::Error) -> SystemError {
        keychain_error(e.code(), format!("Keychain {what}: {e} ({})", e.code()))
    }

    impl SystemStore for Keychain {
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, SystemError> {
            match get_generic_password(&self.service, account) {
                Ok(value) => Ok(Some(value)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(error("read", e)),
            }
        }

        fn set(&self, account: &str, value: &[u8]) -> Result<(), SystemError> {
            // An update keeps the item's protection, and must not name it.
            if SystemStore::get(self, account)?.is_some() {
                return set_generic_password(&self.service, account, value)
                    .map_err(|e| error("write", e));
            }
            let protection = SecAccessControl::create_with_protection(
                Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
                0,
            )
            .map_err(|e| error("protection", e))?;
            let mut options = PasswordOptions::new_generic_password(&self.service, account);
            options.set_access_control(protection);
            set_generic_password_options(value, options).map_err(|e| error("write", e))
        }

        fn delete(&self, account: &str) -> Result<(), SystemError> {
            match delete_generic_password(&self.service, account) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(error("delete", e)),
            }
        }
    }

    impl SecretBackend for Keychain {
        fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
            SystemStore::get(self, account).map_err(|e| StoreError::new(e.to_string()))
        }

        fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
            SystemStore::set(self, account, value).map_err(|e| StoreError::new(e.to_string()))
        }

        fn delete(&self, account: &str) -> Result<(), StoreError> {
            SystemStore::delete(self, account).map_err(|e| StoreError::new(e.to_string()))
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows")))]
mod os {
    use super::{Keychain, SecretBackend, StoreError};

    fn unavailable() -> StoreError {
        StoreError::new("no OS secret store on this platform")
    }

    impl SecretBackend for Keychain {
        fn get(&self, _account: &str) -> Result<Option<Vec<u8>>, StoreError> {
            Err(unavailable())
        }

        fn set(&self, _account: &str, _value: &[u8]) -> Result<(), StoreError> {
            Err(unavailable())
        }

        fn delete(&self, _account: &str) -> Result<(), StoreError> {
            Err(unavailable())
        }
    }
}

// ── Private files ───────────────────────────────────────────────────────

/// One file per secret in a folder only the user can read.
#[derive(Debug, Clone)]
pub struct PrivateFiles {
    dir: PathBuf,
}

impl PrivateFiles {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, account: &str) -> PathBuf {
        let name: String = account
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.dir.join(format!("{name}.secret"))
    }
}

impl SecretBackend for PrivateFiles {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match std::fs::read(self.path(account)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = self.path(account);
        let tmp = path.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // 0600 from creation, never a umask-dependent file fixed afterwards.
            options.mode(0o600);
        }
        {
            use std::io::Write;
            let mut file = options.open(&tmp)?;
            file.write_all(value)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        match std::fs::remove_file(self.path(account)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

// ── Fallback ────────────────────────────────────────────────────────────

/// The warning shown when secrets had to go to the fallback files.
pub const FALLBACK_WARNING: &str =
    "The system keychain is unavailable: the session is kept in a file only your user account can read.";

/// The OS store first, the private files when it fails.
pub struct WithFallback {
    primary: Arc<dyn SecretBackend>,
    fallback: Arc<dyn SecretBackend>,
    fell_back: AtomicBool,
}

impl WithFallback {
    pub fn new(primary: Arc<dyn SecretBackend>, fallback: Arc<dyn SecretBackend>) -> Self {
        Self {
            primary,
            fallback,
            fell_back: AtomicBool::new(false),
        }
    }

    fn fall_back(&self, error: &StoreError) {
        if !self.fell_back.swap(true, Ordering::SeqCst) {
            tracing::warn!(%error, "OS secret store unavailable, using the private-file fallback");
        }
    }
}

impl SecretBackend for WithFallback {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self.primary.get(account) {
            Ok(Some(value)) => Ok(Some(value)),
            // A secret written while the OS store was down is still found.
            Ok(None) => self.fallback.get(account),
            Err(error) => {
                self.fall_back(&error);
                self.fallback.get(account)
            }
        }
    }

    fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
        match self.primary.set(account, value) {
            Ok(()) => {
                // The OS store has it again: no plain copy left behind.
                let _ = self.fallback.delete(account);
                Ok(())
            }
            Err(error) => {
                self.fall_back(&error);
                self.fallback.set(account, value)
            }
        }
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        let primary = self.primary.delete(account);
        let fallback = self.fallback.delete(account);
        if let Err(error) = &primary {
            self.fall_back(error);
        }
        // Gone from the place that matters: the one that can still be read.
        match (primary, fallback) {
            (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn warning(&self) -> Option<String> {
        self.fell_back
            .load(Ordering::SeqCst)
            .then(|| FALLBACK_WARNING.to_owned())
    }
}

// ── The platform's store ────────────────────────────────────────────────

/// The secrets of an app: the OS secret store under `service`, falling back to
/// private files in `fallback_dir`. With `use_os_store` false only the files
/// are used, and the warning says so.
pub fn system_secrets(
    service: &str,
    fallback_dir: &Path,
    use_os_store: bool,
) -> Arc<dyn SecretBackend> {
    let files = PrivateFiles::new(fallback_dir);
    #[cfg(target_os = "ios")]
    if use_os_store {
        return Arc::new(crate::phone::SystemFirst::new(
            Keychain::new(service),
            files,
        ));
    }
    #[cfg(target_os = "android")]
    if use_os_store {
        let sealed = crate::phone::SealedFiles::new(
            crate::android::AndroidKeystore::new(service),
            service,
            fallback_dir.join("sealed"),
        );
        return Arc::new(crate::phone::SystemFirst::new(sealed, files));
    }
    let primary: Arc<dyn SecretBackend> = if use_os_store && Keychain::supported() {
        Arc::new(Keychain::new(service))
    } else {
        Arc::new(Unavailable)
    };
    Arc::new(WithFallback::new(primary, Arc::new(files)))
}

// ── Fake OS store ───────────────────────────────────────────────────────

/// A fake OS secret store in memory. [`MemorySecrets::set_failing`] makes
/// every call fail, like an unavailable Keychain.
#[derive(Debug, Default)]
pub struct MemorySecrets {
    entries: Mutex<HashMap<String, Vec<u8>>>,
    failing: AtomicBool,
}

impl MemorySecrets {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    pub fn contains(&self, account: &str) -> bool {
        lock(&self.entries).contains_key(account)
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.failing.load(Ordering::SeqCst) {
            Err(StoreError::new("secret store unavailable"))
        } else {
            Ok(())
        }
    }
}

impl SecretBackend for MemorySecrets {
    fn get(&self, account: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.check()?;
        Ok(lock(&self.entries).get(account).cloned())
    }

    fn set(&self, account: &str, value: &[u8]) -> Result<(), StoreError> {
        self.check()?;
        lock(&self.entries).insert(account.to_owned(), value.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        self.check()?;
        lock(&self.entries).remove(account);
        Ok(())
    }
}

// ── Token store over a secret backend ───────────────────────────────────

/// Entry name of the session in the secret backend.
pub const SESSION_ACCOUNT: &str = "session";

/// The session as one secret entry: a small JSON document, well under the
/// Windows Credential Manager limit (2 560 bytes) for gateway tokens.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredSession {
    #[serde(default)]
    tokens: Option<TokenPair>,
    #[serde(default)]
    profile: Option<Profile>,
}

/// A [`TokenStore`] over a [`SecretBackend`], with an in-memory copy so the
/// OS store is read once per process.
pub struct SecretTokenStore {
    backend: Arc<dyn SecretBackend>,
    cache: Mutex<Option<StoredSession>>,
}

impl SecretTokenStore {
    pub fn new(backend: Arc<dyn SecretBackend>) -> Self {
        Self {
            backend,
            cache: Mutex::new(None),
        }
    }

    /// The usual store of an app: [`system_secrets`]. `use_os_store` false is
    /// for an unsigned development build, which the OS would ask about at
    /// every rebuild.
    pub fn for_app(service: &str, fallback_dir: &Path, use_os_store: bool) -> Self {
        Self::new(system_secrets(service, fallback_dir, use_os_store))
    }

    /// See [`SecretBackend::warning`].
    pub fn warning(&self) -> Option<String> {
        self.backend.warning()
    }

    /// Read a named non-session secret (such as a user-provided AI API key or
    /// PKCE token) from the same OS secret store / private-file fallback.
    pub async fn get_secret(&self, account: &str) -> Result<Option<String>, StoreError> {
        let backend = self.backend.clone();
        let key = account.to_owned();
        let bytes = blocking(move || backend.get(&key)).await?;
        match bytes {
            None => Ok(None),
            Some(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| StoreError::new("stored secret is not valid UTF-8")),
        }
    }

    /// Store a named non-session secret in the OS secret store / fallback.
    pub async fn set_secret(&self, account: &str, value: &str) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let key = account.to_owned();
        let bytes = value.as_bytes().to_vec();
        blocking(move || backend.set(&key, &bytes)).await
    }

    /// Delete a named non-session secret from the OS secret store / fallback.
    pub async fn delete_secret(&self, account: &str) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let key = account.to_owned();
        blocking(move || backend.delete(&key)).await
    }

    async fn read(&self) -> Result<StoredSession, StoreError> {
        let cached = lock(&self.cache).clone();
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let backend = self.backend.clone();
        let bytes = blocking(move || backend.get(SESSION_ACCOUNT)).await?;
        let stored = match bytes {
            None => StoredSession::default(),
            Some(bytes) => serde_json::from_slice(&bytes)?,
        };
        *lock(&self.cache) = Some(stored.clone());
        Ok(stored)
    }

    async fn write(&self, stored: StoredSession) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let bytes = serde_json::to_vec(&stored)?;
        blocking(move || backend.set(SESSION_ACCOUNT, &bytes)).await?;
        *lock(&self.cache) = Some(stored);
        Ok(())
    }
}

/// Never available: forces [`WithFallback`] onto its fallback.
struct Unavailable;

impl SecretBackend for Unavailable {
    fn get(&self, _account: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Err(StoreError::new("OS secret store not used"))
    }
    fn set(&self, _account: &str, _value: &[u8]) -> Result<(), StoreError> {
        Err(StoreError::new("OS secret store not used"))
    }
    fn delete(&self, _account: &str) -> Result<(), StoreError> {
        Err(StoreError::new("OS secret store not used"))
    }
}

/// Run a blocking secret-store call off the async threads when a runtime is
/// there, inline otherwise.
async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::CurrentThread => {
            handle
                .spawn_blocking(call)
                .await
                .map_err(|e| StoreError::new(format!("secret store task: {e}")))?
        }
        _ => call(),
    }
}

#[async_trait]
impl TokenStore for SecretTokenStore {
    async fn load(&self) -> Result<Option<TokenPair>, StoreError> {
        Ok(self
            .read()
            .await?
            .tokens
            .filter(|t| !t.access_token.trim().is_empty()))
    }

    async fn save(&self, tokens: &TokenPair) -> Result<(), StoreError> {
        let mut stored = self.read().await.unwrap_or_default();
        stored.tokens = Some(tokens.clone());
        self.write(stored).await
    }

    async fn clear(&self) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let result = blocking(move || backend.delete(SESSION_ACCOUNT)).await;
        *lock(&self.cache) = None;
        result
    }

    async fn load_profile(&self) -> Result<Option<Profile>, StoreError> {
        Ok(self.read().await?.profile)
    }

    async fn save_profile(&self, profile: &Profile) -> Result<(), StoreError> {
        let mut stored = self.read().await.unwrap_or_default();
        stored.profile = Some(profile.clone());
        self.write(stored).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> TokenPair {
        TokenPair::new("access-test-only", "refresh-test-only")
    }

    #[tokio::test]
    async fn the_session_is_one_entry_in_the_os_store() {
        let os = Arc::new(MemorySecrets::new());
        let store = SecretTokenStore::new(os.clone());
        assert!(store.load().await.unwrap().is_none());
        store.save(&pair()).await.unwrap();
        store
            .save_profile(&Profile {
                user_id: "u".into(),
                email: "a@example.com".into(),
            })
            .await
            .unwrap();
        assert!(os.contains(SESSION_ACCOUNT));

        // A new process reads it back from the OS store, not from a cache.
        let again = SecretTokenStore::new(os.clone());
        assert_eq!(again.load().await.unwrap(), Some(pair()));
        assert_eq!(
            again.load_profile().await.unwrap().unwrap().email,
            "a@example.com"
        );

        again.clear().await.unwrap();
        assert!(!os.contains(SESSION_ACCOUNT));
        assert!(SecretTokenStore::new(os).load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unavailable_os_store_falls_back_to_private_files_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let os = Arc::new(MemorySecrets::new());
        os.set_failing(true);
        let files = Arc::new(PrivateFiles::new(dir.path().join("secrets")));
        let store = SecretTokenStore::new(Arc::new(WithFallback::new(os.clone(), files.clone())));
        assert!(
            store.warning().is_none(),
            "no warning before the OS store is used"
        );
        store.save(&pair()).await.unwrap();
        assert_eq!(store.warning().as_deref(), Some(FALLBACK_WARNING));
        assert!(files.get(SESSION_ACCOUNT).unwrap().is_some());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join("secrets").join("session.secret");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(dir.path().join("secrets"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        // The OS store comes back: the next write moves the secret there and
        // removes the file copy.
        os.set_failing(false);
        let back = SecretTokenStore::new(Arc::new(WithFallback::new(os.clone(), files.clone())));
        assert_eq!(
            back.load().await.unwrap(),
            Some(pair()),
            "found in the fallback"
        );
        back.save(&TokenPair::new("access-2", "refresh-test-only"))
            .await
            .unwrap();
        assert!(os.contains(SESSION_ACCOUNT));
        assert!(files.get(SESSION_ACCOUNT).unwrap().is_none());
        assert!(back.warning().is_none());
    }

    #[tokio::test]
    async fn for_app_without_the_os_store_uses_files_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretTokenStore::for_app("test.service", dir.path(), false);
        store.save(&pair()).await.unwrap();
        assert_eq!(store.warning().as_deref(), Some(FALLBACK_WARNING));
        assert!(dir.path().join("session.secret").exists());
        store.clear().await.unwrap();
        assert!(!dir.path().join("session.secret").exists());
    }

    #[test]
    fn file_names_never_leave_the_folder() {
        let files = PrivateFiles::new("/tmp/x");
        assert_eq!(
            files.path("../../etc/passwd"),
            PathBuf::from("/tmp/x/______etc_passwd.secret")
        );
    }

    #[tokio::test]
    async fn a_blank_access_token_is_no_session() {
        let os = Arc::new(MemorySecrets::new());
        os.set(SESSION_ACCOUNT, br#"{"tokens":{"access_token":"  "}}"#)
            .unwrap();
        assert!(SecretTokenStore::new(os).load().await.unwrap().is_none());
    }
}
