// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! [`Account`]: what an app holds — one gateway, one token store, its
//! sign-up attribution.

use std::future::Future;
use std::sync::Arc;

use crate::api::{Attribution, AuthApi, LoginRequest, RegisterRequest};
use crate::error::{AuthError, StoreError};
use crate::oauth::{self, OAuthError, OAuthRequest};
use crate::session::{self, Verification};
use crate::tokens::TokenStore;
use crate::types::{AccountSummary, AiTransformRequest, AiTransformResponse, Profile};

/// The account of one app.
#[derive(Clone)]
pub struct Account {
    api: AuthApi,
    store: Arc<dyn TokenStore>,
    attribution: Attribution,
}

impl Account {
    /// `attribution` names the app for the accounts it creates (its
    /// marketing consent, if any, is given per sign-up).
    pub fn new(api: AuthApi, store: Arc<dyn TokenStore>, attribution: Attribution) -> Self {
        Self {
            api,
            store,
            attribution,
        }
    }

    pub fn api(&self) -> &AuthApi {
        &self.api
    }

    pub fn store(&self) -> &Arc<dyn TokenStore> {
        &self.store
    }

    /// Create an account, then keep its session.
    pub async fn register(
        &self,
        email: &str,
        password: &str,
        full_name: Option<&str>,
        marketing_consent: bool,
    ) -> Result<Profile, AuthError> {
        let request = RegisterRequest {
            email: email.to_owned(),
            password: password.to_owned(),
            full_name: full_name.map(str::to_owned),
            attribution: self.attribution.clone().with_consent(marketing_consent),
        };
        let login = self.api.register(&request).await?;
        Ok(session::store_login(&*self.store, &login).await?)
    }

    /// Sign in with an e-mail and a password, then keep the session.
    pub async fn sign_in_email(&self, request: &LoginRequest) -> Result<Profile, AuthError> {
        let login = self.api.login(request).await?;
        Ok(session::store_login(&*self.store, &login).await?)
    }

    /// Sign in (or sign up) through the browser; see [`oauth::sign_in`].
    /// `marketing_consent` is recorded only if this creates the account.
    pub async fn sign_in_oauth(
        &self,
        provider: &str,
        marketing_consent: Option<bool>,
        open: impl FnOnce(&str) -> Result<(), String> + Send,
        cancelled: impl Fn() -> bool + Send,
        on_waiting: impl FnOnce() + Send,
    ) -> Result<Profile, OAuthError> {
        let mut attribution = self.attribution.clone();
        attribution.marketing_consent = marketing_consent;
        let request = OAuthRequest::new(provider, attribution);
        let login = oauth::sign_in(
            &self.api,
            &*self.store,
            &request,
            open,
            cancelled,
            on_waiting,
        )
        .await?;
        Ok(login.user.profile())
    }

    /// Check the stored session (launch). A session the gateway refuses is
    /// forgotten here.
    pub async fn verify(&self) -> Verification {
        let verification = session::verify(&self.api, &*self.store).await;
        if matches!(verification, Verification::Rejected) {
            let _ = self.store.clear().await;
        }
        if let Verification::Confirmed(user) = &verification {
            // Keep the name shown offline in step with the server.
            let _ = self.store.save_profile(&user.profile()).await;
        }
        verification
    }

    /// Who is signed in, from the store (no network).
    pub async fn profile(&self) -> Option<Profile> {
        match self.store.load().await {
            Ok(Some(_)) => self
                .store
                .load_profile()
                .await
                .ok()
                .flatten()
                .or_else(|| Some(Profile::default())),
            _ => None,
        }
    }

    /// Sign out. With `revoke`, the gateway first ends the session on the
    /// server (best effort: offline, the local session is still forgotten).
    pub async fn sign_out(&self, revoke: bool) -> Result<(), StoreError> {
        if revoke {
            match session::revoke(&self.api, &*self.store).await {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(%error, "server sign-out failed, signing out locally"),
            }
        }
        self.store.clear().await
    }

    /// Permanently delete the signed-in account (`DELETE /auth/account`,
    /// refreshing once on 401), then clear the local tokens and profile.
    /// On error, local tokens are preserved.
    pub async fn delete_account(&self) -> Result<(), AuthError> {
        let api = &self.api;
        session::with_access(api, &*self.store, |token| async move {
            api.delete_account(&token).await
        })
        .await?;
        self.store.clear().await?;
        Ok(())
    }

    /// Give or withdraw the marketing consent of the signed-in account.
    pub async fn set_marketing_consent(&self, consent: bool) -> Result<(), AuthError> {
        let api = &self.api;
        session::with_access(api, &*self.store, |token| async move {
            api.set_marketing_consent(&token, consent).await
        })
        .await
    }

    /// `GET /api/account/summary`, refreshing the access token once on 401.
    pub async fn fetch_account_summary(&self) -> Result<AccountSummary, AuthError> {
        let api = &self.api;
        session::with_access(api, &*self.store, |token| async move {
            api.account_summary(&token).await
        })
        .await
    }

    /// `POST /api/ai/transform`, refreshing the access token once on 401.
    pub async fn ai_transform(
        &self,
        request: &AiTransformRequest,
    ) -> Result<AiTransformResponse, AuthError> {
        let api = &self.api;
        session::with_access(api, &*self.store, |token| async move {
            api.ai_transform(&token, request).await
        })
        .await
    }

    /// Run an app's own authenticated call with the stored access token,
    /// refreshed and retried once on 401.
    pub async fn with_access<T, F, Fut>(&self, call: F) -> Result<T, AuthError>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T, AuthError>>,
    {
        session::with_access(&self.api, &*self.store, call).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};
    use crate::tokens::MemoryTokenStore;
    use crate::types::TokenPair;

    const LOGIN: &str = r#"{"user":{"id":"u-1","email":"a@example.com"},"tokens":{"access_token":"acc","refresh_token":"ref"}}"#;

    fn account(url: &str, store: Arc<MemoryTokenStore>) -> Account {
        Account::new(
            AuthApi::new(url, None),
            store,
            Attribution::from_product("munrel_dictate", "munrel-dictate"),
        )
    }

    #[tokio::test]
    async fn register_sends_the_product_attribution_and_keeps_the_session() {
        let server = TestServer::start(vec![Reply::json(201, LOGIN)]).await;
        let store = Arc::new(MemoryTokenStore::new());
        let account = account(&server.url(), store.clone());
        let profile = account
            .register("a@example.com", "password123", None, true)
            .await
            .unwrap();
        assert_eq!(profile.email, "a@example.com");
        assert_eq!(account.profile().await.unwrap().user_id, "u-1");
        let body: serde_json::Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert_eq!(body["source"], "munrel_dictate");
        assert_eq!(body["product"], "munrel-dictate");
        assert_eq!(body["marketing_consent"], true);
    }

    #[tokio::test]
    async fn consent_of_an_existing_account_goes_to_the_server_after_a_refresh() {
        let server = TestServer::start(vec![
            Reply::json(401, "{}"),
            Reply::json(200, r#"{"access_token":"new"}"#),
            Reply::empty(200),
        ])
        .await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("old", "ref")).await;
        account(&server.url(), store)
            .set_marketing_consent(true)
            .await
            .unwrap();
        let seen = server.requests();
        assert_eq!(seen[2].path, "/auth/marketing-consent");
        assert_eq!(seen[2].authorization.as_deref(), Some("Bearer new"));
    }

    #[tokio::test]
    async fn sign_out_revokes_and_still_forgets_the_session_offline() {
        let server = TestServer::start(vec![Reply::empty(200)]).await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("acc", "ref")).await;
        account(&server.url(), store.clone())
            .sign_out(true)
            .await
            .unwrap();
        assert!(store.load().await.unwrap().is_none());
        assert_eq!(server.requests()[0].path, "/auth/logout");

        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("acc", "ref")).await;
        account("http://127.0.0.1:9", store.clone())
            .sign_out(true)
            .await
            .unwrap();
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_rejected_session_is_forgotten_at_launch() {
        let server = TestServer::start(vec![Reply::json(401, "{}")]).await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("acc", "")).await;
        let account = account(&server.url(), store.clone());
        assert!(matches!(account.verify().await, Verification::Rejected));
        assert!(store.load().await.unwrap().is_none());
        assert!(account.profile().await.is_none());
    }

    #[tokio::test]
    async fn delete_account_refreshes_and_clears_tokens_on_success() {
        let server = TestServer::start(vec![
            Reply::json(401, "{}"),
            Reply::json(200, r#"{"access_token":"new"}"#),
            Reply::json(200, r#"{"success":true}"#),
        ])
        .await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("old", "ref")).await;
        store
            .save_profile(&Profile {
                user_id: "u-1".into(),
                email: "a@example.com".into(),
            })
            .await
            .unwrap();

        let account = account(&server.url(), store.clone());
        account.delete_account().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        assert!(store.load_profile().await.unwrap().is_none());
        assert!(account.profile().await.is_none());

        let seen = server.requests();
        assert_eq!(
            (seen[2].method.as_str(), seen[2].path.as_str()),
            ("DELETE", "/auth/account")
        );
        assert_eq!(seen[2].authorization.as_deref(), Some("Bearer new"));
    }

    #[tokio::test]
    async fn delete_account_error_preserves_local_tokens() {
        let server = TestServer::start(vec![Reply::json(
            503,
            r#"{"error":"Service unavailable","message":"Try again later"}"#,
        )])
        .await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("acc", "ref")).await;
        let account = account(&server.url(), store.clone());
        assert!(matches!(
            account.delete_account().await,
            Err(AuthError::Api { status: 503, .. })
        ));
        assert!(store.load().await.unwrap().is_some());

        let server = TestServer::start(vec![Reply::json(401, "{}")]).await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("acc", "")).await;
        let acc = self::account(&server.url(), store.clone());
        assert!(matches!(
            acc.delete_account().await,
            Err(AuthError::Unauthorized)
        ));
        assert!(store.load().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn fetch_account_summary_refreshes_once_on_401() {
        let server = TestServer::start(vec![
            Reply::json(401, "{}"),
            Reply::json(200, r#"{"access_token":"fresh"}"#),
            Reply::json(
                200,
                r#"{"offer_id":"cloud_dev","ai_offer_id":"ai_pro","offer_name":"Munrel Dev + Munrel AI Pro","includes_managed_ai":true,"usage_percent":18.5,"balance_credits":2.25}"#,
            ),
        ])
        .await;
        let store = Arc::new(MemoryTokenStore::new());
        store.seed(TokenPair::new("expired", "ref")).await;
        let summary = account(&server.url(), store)
            .fetch_account_summary()
            .await
            .unwrap();
        assert_eq!(summary.offer_id, "cloud_dev");
        assert_eq!(summary.ai_offer_id.as_deref(), Some("ai_pro"));
        assert_eq!(summary.offer_name, "Munrel Dev + Munrel AI Pro");
        assert!(summary.includes_managed_ai);
        assert_eq!(summary.usage_percent, Some(18.5));
        assert!((summary.balance_credits - 2.25).abs() < f64::EPSILON);
        assert_eq!(
            server.requests()[2].authorization.as_deref(),
            Some("Bearer fresh")
        );
    }
}
