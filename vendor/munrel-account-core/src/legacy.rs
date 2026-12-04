// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Import of a session that an earlier build kept in a plain JSON file
//! (`{access_token, refresh_token, user_id, email}`), into a [`TokenStore`].
//!
//! The file is removed once the store holds the session (or once it is
//! known to be useless); it is kept when the store could not be written, so
//! nothing is lost and the import runs again at the next launch.

use std::path::Path;

use serde::Deserialize;

use crate::error::StoreError;
use crate::tokens::TokenStore;
use crate::types::{Profile, TokenPair};

/// What [`import_session_file`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Import {
    /// No file: nothing to do.
    NoFile,
    /// The session moved into the store; the file is gone.
    Imported(Profile),
    /// The store already had a session, which wins; the file is gone.
    AlreadyStored,
    /// The file held no usable session; it is gone.
    Discarded,
}

#[derive(Deserialize)]
struct LegacySession {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    email: String,
}

fn remove(path: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Move the session of `path` into `store`, then delete `path`.
pub async fn import_session_file(
    path: &Path,
    store: &dyn TokenStore,
) -> Result<Import, StoreError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Import::NoFile),
        Err(e) => return Err(e.into()),
    };
    let legacy = serde_json::from_slice::<LegacySession>(&bytes)
        .ok()
        .filter(|s| !s.access_token.trim().is_empty() && !s.refresh_token.trim().is_empty());
    let Some(legacy) = legacy else {
        remove(path)?;
        return Ok(Import::Discarded);
    };
    if store.load().await?.is_some() {
        remove(path)?;
        return Ok(Import::AlreadyStored);
    }
    let profile = Profile {
        user_id: legacy.user_id,
        email: legacy.email,
    };
    store
        .save(&TokenPair::new(legacy.access_token, legacy.refresh_token))
        .await?;
    store.save_profile(&profile).await?;
    // Delete the plain copy only once the store reads the session back.
    if store.load().await?.is_none() {
        return Err(StoreError::new(
            "the session was not readable after the import",
        ));
    }
    remove(path)?;
    Ok(Import::Imported(profile))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::secrets::{MemorySecrets, SecretTokenStore};
    use crate::tokens::MemoryTokenStore;

    const FILE: &str = r#"{"access_token":"a-test-only","refresh_token":"r-test-only","user_id":"u-1","email":"a@example.com","signed_in_at":"2026-01-01T00:00:00Z"}"#;

    #[tokio::test]
    async fn a_plain_session_file_moves_into_the_store_and_disappears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, FILE).unwrap();
        let store = MemoryTokenStore::new();
        let outcome = import_session_file(&path, &store).await.unwrap();
        assert_eq!(
            outcome,
            Import::Imported(Profile {
                user_id: "u-1".into(),
                email: "a@example.com".into()
            })
        );
        let pair = store.load().await.unwrap().unwrap();
        assert_eq!(
            (pair.access_token.as_str(), pair.refresh_token.as_str()),
            ("a-test-only", "r-test-only")
        );
        assert!(!path.exists());
        assert_eq!(
            import_session_file(&path, &store).await.unwrap(),
            Import::NoFile
        );
    }

    #[tokio::test]
    async fn the_file_stays_when_the_store_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, FILE).unwrap();
        let os = Arc::new(MemorySecrets::new());
        os.set_failing(true);
        let store = SecretTokenStore::new(os);
        assert!(import_session_file(&path, &store).await.is_err());
        assert!(
            path.exists(),
            "nothing is lost: the next launch tries again"
        );
    }

    #[tokio::test]
    async fn an_existing_session_wins_and_a_useless_file_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::write(&path, FILE).unwrap();
        let store = MemoryTokenStore::new();
        store.seed(TokenPair::new("current", "current-r")).await;
        assert_eq!(
            import_session_file(&path, &store).await.unwrap(),
            Import::AlreadyStored
        );
        assert_eq!(store.load().await.unwrap().unwrap().access_token, "current");
        assert!(!path.exists());

        std::fs::write(&path, r#"{"access_token":"","refresh_token":""}"#).unwrap();
        assert_eq!(
            import_session_file(&path, &MemoryTokenStore::new())
                .await
                .unwrap(),
            Import::Discarded
        );
        assert!(!path.exists());
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(
            import_session_file(&path, &MemoryTokenStore::new())
                .await
                .unwrap(),
            Import::Discarded
        );
    }
}
