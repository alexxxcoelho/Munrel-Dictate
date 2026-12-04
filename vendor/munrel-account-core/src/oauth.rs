// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Sign-in with Google, Apple or GitHub through the system browser.
//!
//! 1. `POST /oauth/initiate` gives the provider consent page and a polling key;
//! 2. the host app opens the page in the user's browser;
//! 3. `GET /oauth/poll/:state` is asked every [`PollPolicy::interval`] until
//!    the browser part is done (an unknown or expired key is ignored, the
//!    flow stops after [`PollPolicy::max_errors`] other errors in a row or
//!    [`PollPolicy::tries`] rounds);
//! 4. the provider token is exchanged for a Munrel session, with the app's
//!    [`Attribution`] so a new account records where it came from;
//! 5. the session is stored.
//!
//! No deep link and no local web server: it works from any desktop app.

use std::time::Duration;

use crate::api::{Attribution, AuthApi};
use crate::error::AuthError;
use crate::session::store_login;
use crate::tokens::TokenStore;
use crate::types::{LoginResponse, OAuthPollOutcome};

/// The providers the gateway signs in with.
pub const PROVIDERS: [&str; 3] = ["google", "github", "apple"];

/// How long and how often to wait for the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollPolicy {
    pub interval: Duration,
    pub tries: u32,
    pub max_errors: u32,
    /// Limit of one call (initiate, poll, exchange).
    pub call_timeout: Duration,
}

impl Default for PollPolicy {
    /// One poll a second for five minutes; ten failures in a row stop it.
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            tries: 300,
            max_errors: 10,
            call_timeout: Duration::from_secs(15),
        }
    }
}

/// One OAuth sign-in.
#[derive(Debug, Clone)]
pub struct OAuthRequest {
    /// One of [`PROVIDERS`].
    pub provider: String,
    /// `web` for a desktop app that opens the system browser.
    pub client_type: String,
    pub attribution: Attribution,
    pub policy: PollPolicy,
}

impl OAuthRequest {
    pub fn new(provider: &str, attribution: Attribution) -> Self {
        Self {
            provider: provider.to_owned(),
            client_type: "web".to_owned(),
            attribution,
            policy: PollPolicy::default(),
        }
    }
}

/// Why an OAuth sign-in did not complete.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("unknown OAuth provider")]
    UnknownProvider,
    /// The gateway's start answer had no page or no polling key.
    #[error("the OAuth start answer is incomplete")]
    Incomplete,
    /// The host could not open the browser.
    #[error("browser: {0}")]
    Browser(String),
    #[error("cancelled")]
    Cancelled,
    #[error("timed out")]
    Timeout,
    #[error(transparent)]
    Auth(#[from] AuthError),
}

async fn timed<T>(
    limit: Duration,
    call: impl std::future::Future<Output = Result<T, AuthError>>,
) -> Result<T, OAuthError> {
    match tokio::time::timeout(limit, call).await {
        Ok(result) => result.map_err(OAuthError::Auth),
        Err(_) => Err(OAuthError::Timeout),
    }
}

/// Run the browser flow and store the session. `open` shows the consent
/// page (the host checks and opens the URL), `on_waiting` runs once the
/// browser is open, `cancelled` is asked before each poll.
pub async fn sign_in(
    api: &AuthApi,
    store: &dyn TokenStore,
    request: &OAuthRequest,
    open: impl FnOnce(&str) -> Result<(), String> + Send,
    cancelled: impl Fn() -> bool + Send,
    on_waiting: impl FnOnce() + Send,
) -> Result<LoginResponse, OAuthError> {
    if !PROVIDERS.contains(&request.provider.as_str()) {
        return Err(OAuthError::UnknownProvider);
    }
    let policy = request.policy;
    let start = timed(
        policy.call_timeout,
        api.oauth_initiate(&request.provider, &request.client_type),
    )
    .await?;
    if start.url.is_empty() || start.state.is_empty() {
        return Err(OAuthError::Incomplete);
    }
    open(&start.url).map_err(OAuthError::Browser)?;
    on_waiting();

    let mut errors = 0;
    for _ in 0..policy.tries {
        tokio::time::sleep(policy.interval).await;
        if cancelled() {
            return Err(OAuthError::Cancelled);
        }
        match timed(policy.call_timeout, api.oauth_poll(&start.state)).await {
            Ok(OAuthPollOutcome::Pending) => errors = 0,
            Ok(OAuthPollOutcome::Completed(mut token)) => {
                if cancelled() {
                    return Err(OAuthError::Cancelled);
                }
                // The poll names the provider; fall back to the one asked for.
                if !PROVIDERS.contains(&token.provider.as_str()) {
                    token.provider = request.provider.clone();
                }
                let login = timed(
                    policy.call_timeout,
                    api.oauth_exchange(&token, &request.attribution),
                )
                .await?;
                store_login(store, &login).await.map_err(AuthError::from)?;
                return Ok(login);
            }
            // Unknown or expired key: the gateway may not have it yet.
            Err(OAuthError::Auth(AuthError::Api {
                status: 404 | 410, ..
            })) => {}
            Err(error) => {
                errors += 1;
                if errors >= policy.max_errors {
                    return Err(error);
                }
            }
        }
    }
    Err(OAuthError::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};
    use crate::tokens::MemoryTokenStore;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    const START: &str = r#"{"success":true,"url":"https://accounts.example/consent","state":"st","provider":"google"}"#;
    const LOGIN: &str = r#"{"user":{"id":"u-9","email":"g@example.com"},"tokens":{"access_token":"acc","refresh_token":"ref"}}"#;

    fn fast(provider: &str) -> OAuthRequest {
        let mut request = OAuthRequest::new(
            provider,
            Attribution::from_product("munrel_dictate", "munrel-dictate"),
        );
        request.policy = PollPolicy {
            interval: Duration::from_millis(1),
            tries: 20,
            max_errors: 2,
            call_timeout: Duration::from_secs(5),
        };
        request
    }

    #[tokio::test]
    async fn the_flow_opens_the_page_waits_exchanges_with_the_source_and_stores() {
        let server = TestServer::start(vec![
            Reply::json(200, START),
            Reply::empty(204),
            Reply::json(404, "{}"),
            Reply::json(
                200,
                r#"{"success":true,"provider":"google","token":"idtok"}"#,
            ),
            Reply::json(200, LOGIN),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        let store = MemoryTokenStore::new();
        let opened = Mutex::new(String::new());
        let waiting = AtomicBool::new(false);
        let login = sign_in(
            &api,
            &store,
            &fast("google"),
            |url| {
                *opened.lock().unwrap() = url.to_owned();
                Ok(())
            },
            || false,
            || waiting.store(true, Ordering::SeqCst),
        )
        .await
        .unwrap();
        assert_eq!(login.user.email, "g@example.com");
        assert_eq!(*opened.lock().unwrap(), "https://accounts.example/consent");
        assert!(waiting.load(Ordering::SeqCst));
        assert_eq!(store.load().await.unwrap().unwrap().access_token, "acc");
        assert_eq!(
            store.load_profile().await.unwrap().unwrap().email,
            "g@example.com"
        );

        let seen = server.requests();
        let start: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(start["client_type"], "web");
        assert_eq!(seen[4].path, "/oauth/google");
        let exchange: serde_json::Value = serde_json::from_str(&seen[4].body).unwrap();
        assert_eq!(exchange["source"], "munrel_dictate");
        assert_eq!(exchange["id_token"], "idtok");
    }

    #[tokio::test]
    async fn cancel_unknown_provider_browser_failure_and_repeated_errors_stop_the_flow() {
        let api = AuthApi::new("http://127.0.0.1:9", None);
        let store = MemoryTokenStore::new();
        assert!(matches!(
            sign_in(&api, &store, &fast("myspace"), |_| Ok(()), || false, || {}).await,
            Err(OAuthError::UnknownProvider)
        ));

        let server = TestServer::start(vec![Reply::json(200, START)]).await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            sign_in(
                &api,
                &store,
                &fast("google"),
                |_| Err("no browser".into()),
                || false,
                || {}
            )
            .await,
            Err(OAuthError::Browser(_))
        ));

        let server = TestServer::start(vec![Reply::json(200, START)]).await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            sign_in(&api, &store, &fast("google"), |_| Ok(()), || true, || {}).await,
            Err(OAuthError::Cancelled)
        ));

        let server = TestServer::start(vec![
            Reply::json(200, START),
            Reply::json(500, "{}"),
            Reply::json(500, "{}"),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            sign_in(&api, &store, &fast("google"), |_| Ok(()), || false, || {}).await,
            Err(OAuthError::Auth(AuthError::Api { status: 500, .. }))
        ));
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_incomplete_start_never_opens_a_browser() {
        let server = TestServer::start(vec![Reply::json(
            200,
            r#"{"success":true,"url":"","state":""}"#,
        )])
        .await;
        let api = AuthApi::new(&server.url(), None);
        let result = sign_in(
            &api,
            &MemoryTokenStore::new(),
            &fast("apple"),
            |_| panic!("opened"),
            || false,
            || {},
        )
        .await;
        assert!(matches!(result, Err(OAuthError::Incomplete)));
    }
}
