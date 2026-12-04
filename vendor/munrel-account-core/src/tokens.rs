// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The token storage contract.

use async_trait::async_trait;
use tokio::sync::RwLock;

use crate::error::StoreError;
use crate::types::{Profile, TokenPair};

/// Where an app keeps its session.
///
/// Implementations are called on every authenticated request: keep `load`
/// cheap (cache inside the implementation if the backing store is slow).
#[async_trait]
pub trait TokenStore: Send + Sync {
    /// The stored tokens, or `None` when signed out.
    async fn load(&self) -> Result<Option<TokenPair>, StoreError>;

    /// Store a pair (sign-in, or a new access token after a refresh).
    async fn save(&self, tokens: &TokenPair) -> Result<(), StoreError>;

    /// Forget the session (sign-out, or a refresh token the gateway refused).
    /// Also forgets the stored [`Profile`].
    async fn clear(&self) -> Result<(), StoreError>;

    /// Who is signed in, when the store keeps it. Default: not kept.
    async fn load_profile(&self) -> Result<Option<Profile>, StoreError> {
        Ok(None)
    }

    /// Keep who signed in. Default: not kept.
    async fn save_profile(&self, _profile: &Profile) -> Result<(), StoreError> {
        Ok(())
    }
}

/// A [`TokenStore`] in memory: tests, and apps that keep the session for the
/// life of the process only.
#[derive(Debug, Default)]
pub struct MemoryTokenStore {
    tokens: RwLock<Option<TokenPair>>,
    profile: RwLock<Option<Profile>>,
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start with a session already stored.
    pub async fn seed(&self, tokens: TokenPair) {
        *self.tokens.write().await = Some(tokens);
    }
}

#[async_trait]
impl TokenStore for MemoryTokenStore {
    async fn load(&self) -> Result<Option<TokenPair>, StoreError> {
        Ok(self.tokens.read().await.clone())
    }

    async fn save(&self, tokens: &TokenPair) -> Result<(), StoreError> {
        *self.tokens.write().await = Some(tokens.clone());
        Ok(())
    }

    async fn clear(&self) -> Result<(), StoreError> {
        *self.tokens.write().await = None;
        *self.profile.write().await = None;
        Ok(())
    }

    async fn load_profile(&self) -> Result<Option<Profile>, StoreError> {
        Ok(self.profile.read().await.clone())
    }

    async fn save_profile(&self, profile: &Profile) -> Result<(), StoreError> {
        *self.profile.write().await = Some(profile.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_round_trips_and_clears_the_profile_too() {
        let store = MemoryTokenStore::new();
        assert!(store.load().await.unwrap().is_none());
        store.save(&TokenPair::new("a", "r")).await.unwrap();
        store
            .save_profile(&Profile {
                user_id: "u".into(),
                email: "e@example.com".into(),
            })
            .await
            .unwrap();
        assert_eq!(store.load().await.unwrap().unwrap().access_token, "a");
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        assert!(store.load_profile().await.unwrap().is_none());
    }
}
