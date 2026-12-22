// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The account endpoints of the Munrel gateway, one call each, no state.
//!
//! The unauthenticated endpoints (register, login, OAuth) never answer
//! [`AuthError::Unauthorized`]: a 401 there is a wrong password or a refused
//! provider token, not an expired session, so it comes back as
//! [`AuthError::Api`] with the gateway's message. The authenticated ones
//! answer `Unauthorized` on 401; refreshing and retrying is the job of
//! [`crate::session`].

use std::time::Duration;

use reqwest::Response;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::error::{api_error, AuthError};
use crate::types::{
    AccountSummary, AiTransformRequest, AiTransformResponse, LoginResponse, MeResponse,
    OAuthInitiateResponse, OAuthPollOutcome, OAuthPollResult, OAuthPollWire, RefreshResponse, User,
};

/// Whole-request timeout of a client built by [`AuthApi::new`].
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Connection timeout of a client built by [`AuthApi::new`].
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Who brought a new account, and whether its owner accepted marketing
/// e-mails. Sent with a sign-up (e-mail or OAuth); the gateway only uses it
/// when the call creates the account.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attribution {
    /// Sign-up source, e.g. `"munrel_dictate"`. The gateway keeps
    /// `[a-z0-9_-]`, 64 characters at most. `None`: the gateway's default.
    pub source: Option<String>,
    /// Product id the account was created from.
    pub product: Option<String>,
    /// The separate, optional marketing consent. `None`: not asked.
    pub marketing_consent: Option<bool>,
}

impl Attribution {
    /// An attribution with a source and a product.
    pub fn from_product(source: &str, product: &str) -> Self {
        Self {
            source: Some(source.to_owned()),
            product: Some(product.to_owned()),
            marketing_consent: None,
        }
    }

    /// The same attribution with the marketing consent answered.
    pub fn with_consent(mut self, consent: bool) -> Self {
        self.marketing_consent = Some(consent);
        self
    }

    fn apply(&self, body: &mut Value) {
        if let Some(source) = self
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["source"] = Value::String(source.to_owned());
        }
        if let Some(product) = self
            .product
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["product"] = Value::String(product.to_owned());
        }
        if let Some(consent) = self.marketing_consent {
            body["marketing_consent"] = Value::Bool(consent);
        }
    }
}

/// `POST /auth/register`.
#[derive(Debug, Clone, Default)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    /// Omitted when blank.
    pub full_name: Option<String>,
    pub attribution: Attribution,
}

impl RegisterRequest {
    fn body(&self) -> Value {
        let mut body = json!({ "email": self.email.trim(), "password": self.password });
        if let Some(name) = self
            .full_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            body["full_name"] = Value::String(name.to_owned());
        }
        // A sign-up always answers the consent question, `false` when unasked.
        let attribution = Attribution {
            marketing_consent: Some(self.attribution.marketing_consent.unwrap_or(false)),
            ..self.attribution.clone()
        };
        attribution.apply(&mut body);
        body
    }
}

/// `POST /auth/login`. The app version and OS name are optional context the
/// gateway records with the session.
#[derive(Debug, Clone, Default)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
    pub app_version: Option<String>,
    pub os_name: Option<String>,
}

impl LoginRequest {
    pub fn new(email: &str, password: &str) -> Self {
        Self {
            email: email.trim().to_owned(),
            password: password.to_owned(),
            ..Self::default()
        }
    }

    fn body(&self) -> Value {
        let mut body = json!({ "email": self.email, "password": self.password });
        if let Some(version) = &self.app_version {
            body["app_version"] = Value::String(version.clone());
        }
        if let Some(os) = &self.os_name {
            body["os_name"] = Value::String(os.clone());
        }
        body
    }
}

/// The account endpoints of one gateway.
#[derive(Debug, Clone)]
pub struct AuthApi {
    http: reqwest::Client,
    base_url: String,
}

#[cfg(target_os = "android")]
fn android_system_certs() -> Vec<reqwest::Certificate> {
    static CERTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    CERTS
        .get_or_init(|| {
            let dir = if std::path::Path::new("/apex/com.android.conscrypt/cacerts").is_dir() {
                "/apex/com.android.conscrypt/cacerts"
            } else {
                "/system/etc/security/cacerts"
            };
            let mut out = Vec::new();
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Ok(bytes) = std::fs::read(entry.path()) {
                        if let Ok(certs) = reqwest::Certificate::from_pem_bundle(&bytes) {
                            out.extend(certs);
                        }
                    }
                }
            }
            // `reqwest::ClientBuilder::tls_certs_only` aborts the whole build
            // if a single CA cert fails `webpki` validation. Keep only certs
            // that rustls/webpki accepts.
            if reqwest::Client::builder()
                .tls_certs_only(out.clone())
                .build()
                .is_err()
            {
                out.retain(|c| {
                    reqwest::Client::builder()
                        .tls_certs_only(std::iter::once(c.clone()))
                        .build()
                        .is_ok()
                });
            }
            out
        })
        .clone()
}

impl AuthApi {
    /// A client for `base_url` (trailing slashes removed) with the crate's
    /// timeouts and, when given, a user agent.
    pub fn new(base_url: &str, user_agent: Option<&str>) -> Self {
        let mut builder = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT);
        #[cfg(target_os = "android")]
        {
            let certs = android_system_certs();
            if !certs.is_empty() {
                builder = builder.tls_certs_only(certs);
            }
        }
        if let Some(agent) = user_agent {
            builder = builder.user_agent(agent.to_owned());
        }
        let http = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        Self::with_http(http, base_url)
    }

    /// A client over an HTTP client the app already configured.
    pub fn with_http(http: reqwest::Client, base_url: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim().trim_end_matches('/').to_owned(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The HTTP client, for an app's own product calls.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Absolute URL of a gateway path (`"/auth/login"` or `"auth/login"`).
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path.trim_start_matches('/'))
    }

    // ── Unauthenticated ─────────────────────────────────────────────────

    /// `POST /auth/register`: a new account with its attribution.
    pub async fn register(&self, request: &RegisterRequest) -> Result<LoginResponse, AuthError> {
        let resp = self
            .http
            .post(self.url("/auth/register"))
            .json(&request.body())
            .send()
            .await?;
        public_json(resp).await
    }

    /// `POST /auth/login`.
    pub async fn login(&self, request: &LoginRequest) -> Result<LoginResponse, AuthError> {
        let resp = self
            .http
            .post(self.url("/auth/login"))
            .json(&request.body())
            .send()
            .await?;
        public_json(resp).await
    }

    /// `POST /auth/refresh`: a new access token. 401 → `Unauthorized`; any
    /// other refusal → `Api` with its status (the caller decides what ends a
    /// session, see [`crate::session::refresh_with`]).
    pub async fn refresh(&self, refresh_token: &str) -> Result<RefreshResponse, AuthError> {
        let resp = self
            .http
            .post(self.url("/auth/refresh"))
            .json(&json!({ "refresh_token": refresh_token }))
            .send()
            .await?;
        authed_json(resp).await
    }

    /// `POST /oauth/initiate`: the provider consent page and the polling key.
    /// `client_type` is `web`, `desktop` or `flutter`.
    pub async fn oauth_initiate(
        &self,
        provider: &str,
        client_type: &str,
    ) -> Result<OAuthInitiateResponse, AuthError> {
        let resp = self
            .http
            .post(self.url("/oauth/initiate"))
            .json(&json!({ "provider": provider, "client_type": client_type }))
            .send()
            .await?;
        public_json(resp).await
    }

    /// `GET /oauth/poll/:state`. 204, or 200 without a token: pending. An
    /// unknown or expired state (404 / 410) is an `Api` error.
    pub async fn oauth_poll(&self, state: &str) -> Result<OAuthPollOutcome, AuthError> {
        let resp = self
            .http
            .get(self.url(&format!("/oauth/poll/{state}")))
            .send()
            .await?;
        match resp.status().as_u16() {
            200 => {
                let body = resp.text().await?;
                let wire: OAuthPollWire = parse(&body)?;
                match (wire.success, wire.token) {
                    (true, Some(token)) if !token.is_empty() => {
                        Ok(OAuthPollOutcome::Completed(OAuthPollResult {
                            provider: wire.provider.unwrap_or_else(|| "unknown".to_owned()),
                            token,
                            authorization_code: wire.authorization_code,
                            full_name: wire.full_name,
                        }))
                    }
                    _ => Ok(OAuthPollOutcome::Pending),
                }
            }
            204 => Ok(OAuthPollOutcome::Pending),
            status => Err(api_error(status, &resp.text().await.unwrap_or_default())),
        }
    }

    /// `POST /oauth/{google,github,apple}`: exchange a provider token for a
    /// Munrel session. The attribution is used if the exchange creates the
    /// account. Apple's optional code and name are omitted when empty (the
    /// gateway refuses present-but-empty strings).
    pub async fn oauth_exchange(
        &self,
        token: &OAuthPollResult,
        attribution: &Attribution,
    ) -> Result<LoginResponse, AuthError> {
        let mut body = match token.provider.as_str() {
            "google" => json!({ "id_token": token.token }),
            "github" => json!({ "access_token": token.token }),
            "apple" => {
                let mut body = json!({ "identity_token": token.token });
                if let Some(code) = token
                    .authorization_code
                    .as_deref()
                    .filter(|v| !v.is_empty())
                {
                    body["authorization_code"] = Value::String(code.to_owned());
                }
                if let Some(name) = token.full_name.as_deref().filter(|v| !v.is_empty()) {
                    body["full_name"] = Value::String(name.to_owned());
                }
                body
            }
            other => return Err(AuthError::UnknownProvider(other.to_owned())),
        };
        attribution.apply(&mut body);
        let resp = self
            .http
            .post(self.url(&format!("/oauth/{}", token.provider)))
            .json(&body)
            .send()
            .await?;
        public_json(resp).await
    }

    // ── Authenticated (bearer given by the caller) ──────────────────────

    /// `GET /auth/me`.
    pub async fn me(&self, access_token: &str) -> Result<User, AuthError> {
        let me: MeResponse = self.get_json("/auth/me", access_token).await?;
        Ok(me.user)
    }

    /// `DELETE /auth/logout`: the gateway ends every session of the account.
    pub async fn logout(&self, access_token: &str) -> Result<(), AuthError> {
        let resp = self
            .http
            .delete(self.url("/auth/logout"))
            .bearer_auth(access_token)
            .send()
            .await?;
        authed_empty(resp).await
    }

    /// `DELETE /auth/account`: permanently delete the signed-in account.
    pub async fn delete_account(&self, access_token: &str) -> Result<(), AuthError> {
        let resp = self
            .http
            .delete(self.url("/auth/account"))
            .bearer_auth(access_token)
            .send()
            .await?;
        authed_empty(resp).await
    }

    /// `PUT /auth/marketing-consent`: give or withdraw the marketing consent
    /// of an existing account.
    pub async fn set_marketing_consent(
        &self,
        access_token: &str,
        consent: bool,
    ) -> Result<(), AuthError> {
        let resp = self
            .http
            .put(self.url("/auth/marketing-consent"))
            .bearer_auth(access_token)
            .json(&json!({ "marketing_consent": consent }))
            .send()
            .await?;
        authed_empty(resp).await
    }

    /// `GET` of a public gateway path, parsed as JSON: no session is read or
    /// sent, so it works without an account.
    pub async fn get_public_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, AuthError> {
        let resp = self.http.get(self.url(path)).send().await?;
        public_json(resp).await
    }

    /// Authenticated `GET` of any gateway path, parsed as JSON. For an app's
    /// own product endpoints (catalogues…).
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        access_token: &str,
    ) -> Result<T, AuthError> {
        let resp = self
            .http
            .get(self.url(path))
            .bearer_auth(access_token)
            .send()
            .await?;
        authed_json(resp).await
    }

    /// `GET /api/account/summary`: current offer, managed AI status, fractional
    /// Wallet balance, ZDR flags, storage usage, and optional status banner.
    pub async fn account_summary(&self, access_token: &str) -> Result<AccountSummary, AuthError> {
        self.get_json("/api/account/summary", access_token).await
    }

    /// `POST /api/ai/transform`: run a text transformation using the user's
    /// Munrel account (Wallet or included Munrel AI). Sends only text
    /// and instructions, never voice audio.
    pub async fn ai_transform(
        &self,
        access_token: &str,
        request: &AiTransformRequest,
    ) -> Result<AiTransformResponse, AuthError> {
        let resp = self
            .http
            .post(self.url("/api/ai/transform"))
            .bearer_auth(access_token)
            .json(request)
            .send()
            .await?;
        authed_json(resp).await
    }
}

fn parse<T: DeserializeOwned>(body: &str) -> Result<T, AuthError> {
    serde_json::from_str(body).map_err(|e| AuthError::Parse(e.to_string()))
}

/// Unauthenticated endpoint: every refusal is `Api`, 401 included.
async fn public_json<T: DeserializeOwned>(resp: Response) -> Result<T, AuthError> {
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &body));
    }
    parse(&body)
}

/// Authenticated endpoint: 401 is `Unauthorized`.
async fn authed_json<T: DeserializeOwned>(resp: Response) -> Result<T, AuthError> {
    let status = resp.status();
    let body = resp.text().await?;
    if status.as_u16() == 401 {
        return Err(AuthError::Unauthorized);
    }
    if !status.is_success() {
        return Err(api_error(status.as_u16(), &body));
    }
    parse(&body)
}

async fn authed_empty(resp: Response) -> Result<(), AuthError> {
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(AuthError::Unauthorized);
    }
    if !status.is_success() {
        return Err(api_error(
            status.as_u16(),
            &resp.text().await.unwrap_or_default(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};

    const LOGIN_OK: &str = r#"{"message":"ok","user":{"id":"u-1","email":"a@example.com"},"tokens":{"access_token":"acc","refresh_token":"ref","token_type":"Bearer","expires_in":"7d"}}"#;

    #[test]
    fn register_sends_the_attribution_and_always_answers_the_consent() {
        let request = RegisterRequest {
            email: " a@example.com ".into(),
            password: "password123".into(),
            full_name: Some("  ".into()),
            attribution: Attribution::from_product("munrel_dictate", "munrel-dictate"),
        };
        let body = request.body();
        assert_eq!(body["email"], "a@example.com");
        assert_eq!(body["source"], "munrel_dictate");
        assert_eq!(body["product"], "munrel-dictate");
        assert_eq!(body["marketing_consent"], false);
        assert!(body.get("full_name").is_none(), "a blank name is omitted");

        let consenting = RegisterRequest {
            full_name: Some("Ada".into()),
            attribution: Attribution::default().with_consent(true),
            ..request
        };
        let body = consenting.body();
        assert_eq!(body["marketing_consent"], true);
        assert_eq!(body["full_name"], "Ada");
        assert!(
            body.get("source").is_none(),
            "no source: the gateway default applies"
        );
    }

    #[test]
    fn login_context_fields_are_optional() {
        let plain = LoginRequest::new(" a@example.com ", "pw").body();
        assert_eq!(plain, json!({ "email": "a@example.com", "password": "pw" }));
        let full = LoginRequest {
            app_version: Some("1.0".into()),
            os_name: Some("macos".into()),
            ..LoginRequest::new("a", "b")
        }
        .body();
        assert_eq!(full["app_version"], "1.0");
        assert_eq!(full["os_name"], "macos");
    }

    #[test]
    fn urls_ignore_slashes() {
        let api = AuthApi::new("https://gateway.example/ ", None);
        assert_eq!(api.base_url(), "https://gateway.example");
        assert_eq!(api.url("auth/me"), "https://gateway.example/auth/me");
        assert_eq!(api.url("/auth/me"), "https://gateway.example/auth/me");
    }

    #[tokio::test]
    async fn a_public_get_carries_no_session() {
        let server = TestServer::start(vec![Reply::json(200, r#"{"data":[1,2]}"#)]).await;
        let api = AuthApi::new(&server.url(), None);
        let answer: Value = api.get_public_json("/api/local-models").await.unwrap();
        assert_eq!(answer["data"][1], 2);
        let seen = server.requests();
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path.as_str()),
            ("GET", "/api/local-models")
        );
        assert_eq!(seen[0].authorization, None);
    }

    #[tokio::test]
    async fn a_failed_login_is_the_gateway_message_not_an_expired_session() {
        let server = TestServer::start(vec![Reply::json(
            401,
            r#"{"error":"Invalid credentials","message":"Wrong e-mail or password"}"#,
        )])
        .await;
        let api = AuthApi::new(&server.url(), None);
        match api.login(&LoginRequest::new("a@example.com", "bad")).await {
            Err(AuthError::Api {
                status: 401,
                message,
            }) => assert_eq!(message, "Wrong e-mail or password"),
            other => panic!("{other:?}"),
        }
        let seen = server.requests();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].path, "/auth/login");
    }

    #[tokio::test]
    async fn register_parses_the_session() {
        let server = TestServer::start(vec![Reply::json(201, LOGIN_OK)]).await;
        let api = AuthApi::new(&server.url(), None);
        let request = RegisterRequest {
            email: "a@example.com".into(),
            password: "password123".into(),
            attribution: Attribution::from_product("munrel_dictate", "munrel-dictate")
                .with_consent(true),
            ..RegisterRequest::default()
        };
        let resp = api.register(&request).await.unwrap();
        assert_eq!(resp.tokens.access_token, "acc");
        assert_eq!(resp.user.profile().user_id, "u-1");
        let sent: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert_eq!(sent["marketing_consent"], true);
        assert_eq!(sent["source"], "munrel_dictate");
    }

    #[tokio::test]
    async fn authenticated_calls_send_the_bearer_and_map_401() {
        let server = TestServer::start(vec![
            Reply::json(401, r#"{"error":"Token expired"}"#),
            Reply::empty(200),
            Reply::json(500, "boom"),
            Reply::empty(200),
            Reply::json(401, r#"{"error":"Token expired"}"#),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(api.me("old").await, Err(AuthError::Unauthorized)));
        api.set_marketing_consent("tok", true).await.unwrap();
        assert!(matches!(
            api.logout("tok").await,
            Err(AuthError::Api { status: 500, .. })
        ));
        api.delete_account("tok").await.unwrap();
        assert!(matches!(
            api.delete_account("old").await,
            Err(AuthError::Unauthorized)
        ));
        let seen = server.requests();
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer old"));
        assert_eq!(
            (seen[1].method.as_str(), seen[1].path.as_str()),
            ("PUT", "/auth/marketing-consent")
        );
        assert_eq!(seen[1].body, r#"{"marketing_consent":true}"#);
        assert_eq!(
            (seen[2].method.as_str(), seen[2].path.as_str()),
            ("DELETE", "/auth/logout")
        );
        assert_eq!(
            (seen[3].method.as_str(), seen[3].path.as_str()),
            ("DELETE", "/auth/account")
        );
        assert_eq!(seen[3].authorization.as_deref(), Some("Bearer tok"));
        assert_eq!(
            (seen[4].method.as_str(), seen[4].path.as_str()),
            ("DELETE", "/auth/account")
        );
    }

    #[tokio::test]
    async fn oauth_exchange_carries_the_source_and_drops_empty_apple_fields() {
        let server =
            TestServer::start(vec![Reply::json(200, LOGIN_OK), Reply::json(200, LOGIN_OK)]).await;
        let api = AuthApi::new(&server.url(), None);
        let attribution =
            Attribution::from_product("munrel_dictate", "munrel-dictate").with_consent(false);
        let google = OAuthPollResult {
            provider: "google".into(),
            token: "idtok".into(),
            authorization_code: None,
            full_name: None,
        };
        api.oauth_exchange(&google, &attribution).await.unwrap();
        let apple = OAuthPollResult {
            provider: "apple".into(),
            token: "apple-id".into(),
            authorization_code: Some(String::new()),
            full_name: Some("Ada".into()),
        };
        api.oauth_exchange(&apple, &Attribution::default())
            .await
            .unwrap();

        let seen = server.requests();
        assert_eq!(seen[0].path, "/oauth/google");
        let first: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(
            first,
            json!({ "id_token": "idtok", "source": "munrel_dictate", "product": "munrel-dictate", "marketing_consent": false })
        );
        assert_eq!(seen[1].path, "/oauth/apple");
        let second: Value = serde_json::from_str(&seen[1].body).unwrap();
        assert_eq!(
            second,
            json!({ "identity_token": "apple-id", "full_name": "Ada" })
        );

        let unknown = OAuthPollResult {
            provider: "myspace".into(),
            ..google
        };
        assert!(matches!(
            api.oauth_exchange(&unknown, &attribution).await,
            Err(AuthError::UnknownProvider(_))
        ));
    }

    #[tokio::test]
    async fn poll_reads_pending_completed_and_expired() {
        let server = TestServer::start(vec![
            Reply::empty(204),
            Reply::json(200, r#"{"success":true}"#),
            Reply::json(200, r#"{"success":true,"provider":"github","token":"gh"}"#),
            Reply::json(410, r#"{"error":"expired"}"#),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        assert!(matches!(
            api.oauth_poll("s").await.unwrap(),
            OAuthPollOutcome::Pending
        ));
        assert!(matches!(
            api.oauth_poll("s").await.unwrap(),
            OAuthPollOutcome::Pending
        ));
        match api.oauth_poll("s").await.unwrap() {
            OAuthPollOutcome::Completed(r) => {
                assert_eq!((r.provider.as_str(), r.token.as_str()), ("github", "gh"))
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            api.oauth_poll("s").await,
            Err(AuthError::Api { status: 410, .. })
        ));
        assert_eq!(server.requests()[0].path, "/oauth/poll/s");
    }

    #[tokio::test]
    async fn account_summary_and_ai_transform_preserve_fractional_credits() {
        let server = TestServer::start(vec![
            Reply::json(
                200,
                r#"{"offer_id":"wallet","offer_name":"Wallet","includes_managed_ai":false,"balance_credits":4.625,"usage_percent":null,"zdr_enabled":true,"zdr_org_locked":false,"storage_used_bytes":10,"storage_quota_bytes":100}"#,
            ),
            Reply::json(
                200,
                r#"{"text":"Formatted email.","model":"default","balance_credits":4.5,"usage_percent":null,"source":"wallet"}"#,
            ),
            Reply::json(402, r#"{"error":"insufficient_credits","message":"Empty balance"}"#),
        ])
        .await;
        let api = AuthApi::new(&server.url(), None);
        let summary = api.account_summary("tok").await.unwrap();
        assert_eq!(summary.offer_id, "wallet");
        assert!((summary.balance_credits - 4.625).abs() < f64::EPSILON);
        assert!(summary.zdr_enabled);

        let req = AiTransformRequest {
            text: "bonjour".into(),
            system_prompt: "Format as email".into(),
            preset_id: "email".into(),
            model: None,
            target_language: None,
        };
        let transformed = api.ai_transform("tok", &req).await.unwrap();
        assert_eq!(transformed.text, "Formatted email.");
        assert_eq!(transformed.balance_credits, Some(4.5));

        match api.ai_transform("tok", &req).await {
            Err(AuthError::Api {
                status: 402,
                message,
            }) => assert_eq!(message, "Empty balance"),
            other => panic!("expected 402, got {other:?}"),
        }

        let seen = server.requests();
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path.as_str()),
            ("GET", "/api/account/summary")
        );
        assert_eq!(
            (seen[1].method.as_str(), seen[1].path.as_str()),
            ("POST", "/api/ai/transform")
        );
        assert_eq!(seen[1].authorization.as_deref(), Some("Bearer tok"));
        let sent: Value = serde_json::from_str(&seen[1].body).unwrap();
        assert_eq!(sent["text"], "bonjour");
        assert_eq!(sent["preset_id"], "email");
        assert!(sent.get("audio").is_none());
    }
}
