// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Session rules, the same for every app.
//!
//! * **Refresh**: an access token refused with 401 is renewed once with the
//!   refresh token, then the call is retried once. Only the gateway's verdict
//!   on the refresh token ends the session (400 malformed, 401 invalid or
//!   revoked, 403 account expired): the store is then cleared. A server
//!   error, a rate limit or a proxy failure keeps the session for the next
//!   call. The refresh token itself is kept: the gateway does not rotate it.
//! * **Launch check** ([`verify`]): is the stored session one the gateway
//!   accepts now? A network failure never clears anything.
//! * **Revocation** ([`revoke`]): `DELETE /auth/logout`, then forget the
//!   session locally. A session the gateway already refuses counts as done.

use std::future::Future;

use tracing::warn;

use crate::api::AuthApi;
use crate::error::{AuthError, StoreError};
use crate::tokens::TokenStore;
use crate::types::{LoginResponse, Profile, TokenPair, User};

/// Store a fresh sign-in: the tokens, then who signed in.
pub async fn store_login(
    store: &dyn TokenStore,
    login: &LoginResponse,
) -> Result<Profile, StoreError> {
    store.save(&login.tokens).await?;
    let profile = login.user.profile();
    store.save_profile(&profile).await?;
    Ok(profile)
}

/// Renew the access token with the stored refresh token. Returns the new
/// access token, already stored.
pub async fn refresh(api: &AuthApi, store: &dyn TokenStore) -> Result<String, AuthError> {
    let pair = store.load().await?.ok_or(AuthError::Unauthorized)?;
    if pair.refresh_token.is_empty() {
        return Err(AuthError::Unauthorized);
    }
    refresh_with(api, store, &pair.refresh_token).await
}

/// Renew the access token with `refresh_token` (see the module docs for what
/// ends the session). Returns the new access token, already stored.
pub async fn refresh_with(
    api: &AuthApi,
    store: &dyn TokenStore,
    refresh_token: &str,
) -> Result<String, AuthError> {
    let refreshed = match api.refresh(refresh_token).await {
        Ok(refreshed) => refreshed,
        Err(error) => {
            if refresh_token_is_dead(&error) {
                warn!("refresh token refused: the stored session is cleared");
                // The session is over whether or not the wipe succeeds.
                let _ = store.clear().await;
            } else {
                warn!("refresh failed, session kept for the next call");
            }
            return Err(error);
        }
    };
    let mut pair = store.load().await?.unwrap_or_else(|| TokenPair {
        access_token: String::new(),
        refresh_token: refresh_token.to_owned(),
        token_type: None,
        expires_in: None,
    });
    pair.access_token = refreshed.access_token;
    pair.token_type = refreshed.token_type.or(pair.token_type);
    pair.expires_in = refreshed.expires_in.or(pair.expires_in);
    store.save(&pair).await?;
    Ok(pair.access_token)
}

/// The gateway's verdict that a refresh token can no longer be used.
pub fn refresh_token_is_dead(error: &AuthError) -> bool {
    matches!(error, AuthError::Unauthorized) || matches!(error.status(), Some(400 | 403))
}

/// Run an authenticated call with the stored access token; on 401, refresh
/// once and run it again with the new token.
pub async fn with_access<T, F, Fut>(
    api: &AuthApi,
    store: &dyn TokenStore,
    call: F,
) -> Result<T, AuthError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, AuthError>>,
{
    let pair = store.load().await?.ok_or(AuthError::Unauthorized)?;
    match call(pair.access_token.clone()).await {
        Err(AuthError::Unauthorized) if !pair.refresh_token.is_empty() => {
            let access = refresh_with(api, store, &pair.refresh_token).await?;
            call(access).await
        }
        other => other,
    }
}

/// Outcome of [`verify`].
#[derive(Debug, Clone)]
pub enum Verification {
    /// The gateway accepted the session (after a refresh when the access
    /// token had expired; the new one is stored).
    Confirmed(User),
    /// No session is stored.
    SignedOut,
    /// The gateway refused the session. Whether the store is cleared depends
    /// on the store (see [`TokenStore::clear`]); the caller signs out.
    Rejected,
    /// The gateway could not be reached or failed on its side: the session
    /// is kept, try again later.
    Unreachable(String),
    /// The gateway answered something else (a 4xx other than 401, an
    /// unreadable body).
    Failed(String),
    /// The stored session cannot be read.
    Unavailable(String),
}

/// Check the stored session at launch: `/auth/me`, refreshed and retried
/// once on 401.
pub async fn verify(api: &AuthApi, store: &dyn TokenStore) -> Verification {
    match store.load().await {
        Ok(Some(_)) => {}
        Ok(None) => return Verification::SignedOut,
        Err(error) => return Verification::Unavailable(error.0),
    }
    match with_access(api, store, |token| async move { api.me(&token).await }).await {
        Ok(user) => Verification::Confirmed(user),
        Err(AuthError::Unauthorized) => Verification::Rejected,
        Err(AuthError::Store(error)) => Verification::Unavailable(error.0),
        Err(error) if error.is_transient() => Verification::Unreachable(detail(&error)),
        Err(error) => {
            // A refused refresh token cleared a store that really clears:
            // the session is gone, not merely unchecked.
            if refresh_token_is_dead(&error) && matches!(store.load().await, Ok(None)) {
                Verification::Rejected
            } else {
                Verification::Failed(detail(&error))
            }
        }
    }
}

/// One line for a failed check: `"<status> <message>"` for a server error,
/// the gateway's message for another refusal, the error text otherwise.
pub fn detail(error: &AuthError) -> String {
    match error {
        AuthError::Api { status, message } if *status >= 500 => format!("{status} {message}"),
        AuthError::Api { message, .. } => message.clone(),
        AuthError::Network(e) => e.to_string(),
        other => other.to_string(),
    }
}

/// Revoke the session on the gateway (`DELETE /auth/logout`, refreshed once
/// if needed), then clear the store. A session the gateway already refuses
/// is cleared too. Any other failure (network, 5xx) keeps the local session
/// and is returned.
pub async fn revoke(api: &AuthApi, store: &dyn TokenStore) -> Result<(), AuthError> {
    match with_access(api, store, |token| async move { api.logout(&token).await }).await {
        Ok(()) | Err(AuthError::Unauthorized) => {
            store.clear().await?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};
    use crate::tokens::MemoryTokenStore;

    const ME: &str = r#"{"user":{"id":"u-1","email":"a@example.com"}}"#;

    async fn seeded(refresh: &str) -> MemoryTokenStore {
        let store = MemoryTokenStore::new();
        store.seed(TokenPair::new("old", refresh)).await;
        store
    }

    #[tokio::test]
    async fn a_401_refreshes_once_keeps_the_refresh_token_and_retries() {
        let server = TestServer::start(vec![
            Reply::json(401, "{}"),
            Reply::json(200, r#"{"access_token":"new","expires_in":"7d"}"#),
            Reply::json(200, ME),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        let store = seeded("ref").await;
        let user = with_access(&api, &store, |t| {
            let api = api.clone();
            async move { api.me(&t).await }
        })
        .await
        .unwrap();
        assert_eq!(user.email, "a@example.com");
        let pair = store.load().await.unwrap().unwrap();
        assert_eq!(pair.access_token, "new");
        assert_eq!(
            pair.refresh_token, "ref",
            "the refresh token is not rotated"
        );
        assert_eq!(pair.expires_in.as_deref(), Some("7d"));
        let seen = server.requests();
        assert_eq!(seen[1].path, "/auth/refresh");
        assert_eq!(seen[1].body, r#"{"refresh_token":"ref"}"#);
        assert_eq!(seen[2].authorization.as_deref(), Some("Bearer new"));
    }

    #[tokio::test]
    async fn a_dead_refresh_token_clears_the_store_but_a_server_error_keeps_it() {
        for (status, cleared) in [
            (401, true),
            (400, true),
            (403, true),
            (502, false),
            (429, false),
        ] {
            let server = TestServer::start(vec![
                Reply::json(401, "{}"),
                Reply::json(status, r#"{"error":"x"}"#),
            ])
            .await;
            let api = AuthApi::new(&server.url(), None);
            let store = seeded("ref").await;
            let result = with_access(&api, &store, |t| {
                let api = api.clone();
                async move { api.me(&t).await }
            })
            .await;
            assert!(result.is_err(), "status {status}");
            assert_eq!(
                store.load().await.unwrap().is_none(),
                cleared,
                "status {status}"
            );
        }
    }

    #[tokio::test]
    async fn without_a_refresh_token_a_401_is_final() {
        let server = TestServer::start(vec![Reply::json(401, "{}")]).await;
        let api = AuthApi::new(&server.url(), None);
        let store = seeded("").await;
        assert!(matches!(verify(&api, &store).await, Verification::Rejected));
        assert_eq!(server.requests().len(), 1, "no refresh attempted");
    }

    #[tokio::test]
    async fn verify_tells_signed_out_confirmed_unreachable_and_rejected_apart() {
        let api = AuthApi::new("http://127.0.0.1:9", None);
        assert!(matches!(
            verify(&api, &MemoryTokenStore::new()).await,
            Verification::SignedOut
        ));

        // Nothing listens on port 9: unreachable, and the session is kept.
        let store = seeded("ref").await;
        assert!(matches!(
            verify(&api, &store).await,
            Verification::Unreachable(_)
        ));
        assert!(store.load().await.unwrap().is_some());

        let server = TestServer::start(vec![Reply::json(200, ME)]).await;
        let api = AuthApi::new(&server.url(), None);
        match verify(&api, &seeded("ref").await).await {
            Verification::Confirmed(user) => assert_eq!(user.id_string(), "u-1"),
            other => panic!("{other:?}"),
        }

        let server = TestServer::start(vec![
            Reply::json(401, "{}"),
            Reply::json(403, r#"{"error":"Account expired"}"#),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            verify(&api, &seeded("ref").await).await,
            Verification::Rejected
        ));

        let server = TestServer::start(vec![Reply::json(503, "{}")]).await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            verify(&api, &seeded("ref").await).await,
            Verification::Unreachable(_)
        ));
    }

    #[tokio::test]
    async fn revoke_clears_on_success_or_when_already_refused_and_keeps_on_failure() {
        let server = TestServer::start(vec![Reply::empty(200)]).await;
        let api = AuthApi::new(&server.url(), None);
        let store = seeded("ref").await;
        revoke(&api, &store).await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        assert_eq!(server.requests()[0].method, "DELETE");

        let server = TestServer::start(vec![Reply::json(401, "{}"), Reply::json(401, "{}")]).await;
        let api = AuthApi::new(&server.url(), None);
        let store = seeded("ref").await;
        revoke(&api, &store).await.unwrap();
        assert!(store.load().await.unwrap().is_none());

        let server = TestServer::start(vec![Reply::json(500, "{}")]).await;
        let api = AuthApi::new(&server.url(), None);
        let store = seeded("ref").await;
        assert!(revoke(&api, &store).await.is_err());
        assert!(store.load().await.unwrap().is_some());
    }
}
