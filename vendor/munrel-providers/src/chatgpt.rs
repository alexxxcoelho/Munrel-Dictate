// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Native ChatGPT plan OAuth. The shell owns the loopback listener and browser;
//! this service owns PKCE, verified identity, registrations and renewable tokens.
//! Tokens never cross the IPC boundary. HTTP and storage are injectable.
use crate::pkce::{generate_code_challenge, generate_code_verifier, generate_state};
use crate::transport::HttpTransport;
use anyhow::{anyhow, bail, Result};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// Key/value secret storage. Values are opaque strings. Implementations must never log values.
pub trait CredentialStore: Send + Sync {
    fn put(&self, key: &str, value: &str) -> Result<()>;
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn delete(&self, key: &str) -> Result<()>;
}

pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const ISSUER: &str = "https://auth.openai.com";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const INDEX: &str = "ai:openai:registrations";
const HOST: &str = "ai:openai:host";
pub const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub email: String,
    pub subject: String,
    pub client_id: String,
    pub connected: bool,
}
// Deliberately no Debug on anything carrying a credential or authorization URL.
#[derive(Serialize, Deserialize)]
struct Session {
    access_token: String,
    refresh_token: String,
    id_token: String,
    scope: String,
    expires_at: i64,
}
struct Pending {
    verifier: String,
    nonce: String,
    redirect: String,
    profile: Option<Profile>,
    created: Instant,
}
pub struct Authorization {
    pub state: String,
    pub url: String,
}
#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    scope: String,
    expires_in: u64,
    token_type: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Identity {
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
    exp: usize,
}
pub struct ChatGptAuth {
    http: Arc<dyn HttpTransport>,
    store: Arc<dyn CredentialStore>,
    pending: Mutex<HashMap<String, Pending>>,
    // Serialize credential updates, including rotating refreshes.
    credentials: Mutex<()>,
    lock_path: Option<std::path::PathBuf>,
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn session_key(id: &str) -> String {
    format!("ai:openai:{id}:session")
}
fn has_plan(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == PLAN_SCOPE)
}

impl ChatGptAuth {
    pub fn new(http: Arc<dyn HttpTransport>, store: Arc<dyn CredentialStore>) -> Self {
        Self {
            http,
            store,
            pending: Mutex::default(),
            credentials: Mutex::default(),
            lock_path: None,
        }
    }
    /// The file whose lock keeps two processes from rotating a token at once.
    pub fn with_lock_path(mut self, path: std::path::PathBuf) -> Self {
        self.lock_path = Some(path);
        self
    }
    /// Test hook: marks the saved access token expired.
    #[doc(hidden)]
    pub fn expire_for_test(&self, id: &str) -> Result<()> {
        let mut session = self.read_session(id)?;
        session.expires_at = 0;
        self.store
            .put(&session_key(id), &serde_json::to_string(&session)?)
    }
    /// Test hook: the saved refresh token.
    #[doc(hidden)]
    pub fn refresh_token_for_test(&self, id: &str) -> Result<String> {
        Ok(self.read_session(id)?.refresh_token)
    }
    async fn disk_lock(&self) -> Result<Option<std::fs::File>> {
        let Some(path) = self.lock_path.clone() else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || -> Result<Option<std::fs::File>> {
            std::fs::create_dir_all(
                path.parent()
                    .ok_or_else(|| anyhow!("Invalid credential lock path"))?,
            )?;
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(path)?;
            file.lock()?;
            Ok(Some(file))
        })
        .await
        .map_err(|_| anyhow!("Credential lock failed"))?
    }
    pub async fn profiles(&self) -> Result<Vec<Profile>> {
        let _lock = self.credentials.lock().await;
        let _disk = self.disk_lock().await?;
        self.read_profiles()
    }
    fn read_profiles(&self) -> Result<Vec<Profile>> {
        self.store
            .get(INDEX)?
            .map(|v| serde_json::from_str(&v).map_err(Into::into))
            .unwrap_or(Ok(Vec::new()))
    }
    fn write_profiles(&self, profiles: &[Profile]) -> Result<()> {
        self.store.put(INDEX, &serde_json::to_string(profiles)?)
    }
    fn read_session(&self, id: &str) -> Result<Session> {
        let raw = self
            .store
            .get(&session_key(id))?
            .ok_or_else(|| anyhow!("Sign in to ChatGPT again"))?;
        serde_json::from_str(&raw).map_err(|_| anyhow!("Invalid saved ChatGPT session"))
    }
    pub async fn begin(&self, redirect: String, profile_id: Option<&str>) -> Result<Authorization> {
        let uri = reqwest::Url::parse(&redirect)?;
        if uri.scheme() != "http"
            || uri.host_str() != Some("127.0.0.1")
            || uri.path() != "/auth/callback"
            || uri.port().is_none()
            || uri.query().is_some()
            || uri.fragment().is_some()
            || !uri.username().is_empty()
            || uri.password().is_some()
        {
            bail!("Invalid OAuth callback address");
        }
        let _lock = self.credentials.lock().await;
        let _disk = self.disk_lock().await?;
        let profile = match profile_id {
            Some(id) => Some(
                self.read_profiles()?
                    .into_iter()
                    .find(|p| p.id == id)
                    .ok_or_else(|| anyhow!("Unknown ChatGPT account"))?,
            ),
            None => None,
        };
        let host = match self.store.get(HOST)? {
            Some(host) => host,
            None => {
                let host = format!("urn:uuid:{}", uuid::Uuid::new_v4());
                self.store.put(HOST, &host)?;
                host
            }
        };
        let state = generate_state();
        let nonce = generate_state();
        let verifier = generate_code_verifier();
        let challenge = generate_code_challenge(&verifier);
        let client_id = profile
            .as_ref()
            .map(|p| p.client_id.as_str())
            .unwrap_or("dynamic_agent_client");
        let mut url = reqwest::Url::parse(&format!("{ISSUER}/api/accounts/authorize"))?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", client_id),
            ("ext_agent_host_id", &host),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ]);
        if let Some(profile) = &profile {
            if let Ok(session) = self.read_session(&profile.id) {
                url.query_pairs_mut()
                    .append_pair("id_token_hint", &session.id_token);
            }
            if !profile.subject.is_empty() {
                url.query_pairs_mut()
                    .append_pair("login_hint", &profile.email);
            }
        } else {
            url.query_pairs_mut()
                .append_pair("agent_name_hint", "Munrel");
        }
        let mut pending = self.pending.lock().await;
        pending.retain(|_, p| p.created.elapsed() < Duration::from_secs(300));
        pending.insert(
            state.clone(),
            Pending {
                verifier,
                nonce,
                redirect,
                profile,
                created: Instant::now(),
            },
        );
        Ok(Authorization {
            state,
            url: url.to_string(),
        })
    }
    pub async fn cancel(&self, state: &str) {
        self.pending.lock().await.remove(state);
    }
    pub async fn complete(&self, expected_state: &str, callback: &reqwest::Url) -> Result<Profile> {
        let mut pairs = HashMap::new();
        for (key, value) in callback.query_pairs().into_owned() {
            if pairs.insert(key, value).is_some() {
                bail!("Ambiguous OAuth callback");
            }
        }
        if pairs.get("state").map(String::as_str) != Some(expected_state) {
            bail!("OAuth state mismatch");
        }
        let pending = self
            .pending
            .lock()
            .await
            .remove(expected_state)
            .ok_or_else(|| anyhow!("OAuth attempt expired"))?;
        if pending.created.elapsed() >= Duration::from_secs(300) {
            bail!("OAuth attempt expired");
        }
        let expected = reqwest::Url::parse(&pending.redirect)?;
        if callback.scheme() != expected.scheme()
            || callback.host_str() != expected.host_str()
            || callback.port() != expected.port()
            || callback.path() != expected.path()
            || !callback.username().is_empty()
            || callback.password().is_some()
            || callback.fragment().is_some()
        {
            bail!("OAuth callback mismatch");
        }
        if pairs.contains_key("error") {
            bail!("ChatGPT sign-in was declined");
        }
        let client_id = match &pending.profile {
            Some(p) => {
                if pairs.get("client_id").is_some_and(|id| id != &p.client_id) {
                    bail!("OAuth client mismatch");
                }
                p.client_id.clone()
            }
            None => pairs
                .get("client_id")
                .filter(|id| !id.is_empty() && id.as_str() != "dynamic_agent_client")
                .cloned()
                .ok_or_else(|| anyhow!("ChatGPT registration incomplete"))?,
        };
        let code = pairs
            .get("code")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Missing OAuth code"))?;
        let _lock = self.credentials.lock().await;
        let _disk = self.disk_lock().await?;
        // Registration survives an exchange/network failure. The next sign-in
        // reuses the issued client rather than registering a new app.
        let registration = pending.profile.clone().unwrap_or_else(|| Profile {
            id: uuid::Uuid::new_v4().to_string(),
            email: "ChatGPT".into(),
            subject: String::new(),
            client_id: client_id.clone(),
            connected: false,
        });
        if pending.profile.is_none() {
            let mut profiles = self.read_profiles()?;
            profiles.push(registration.clone());
            self.write_profiles(&profiles)?;
        }
        let tokens = self
            .token(vec![
                ("grant_type", "authorization_code".into()),
                ("client_id", client_id.clone()),
                ("code", code.clone()),
                ("code_verifier", pending.verifier),
                ("redirect_uri", pending.redirect),
                ("resource", RESOURCE.into()),
            ])
            .await?;
        if !has_plan(&tokens.scope) {
            bail!("Enable ChatGPT plan usage and sign in again");
        }
        let identity = self
            .identity(
                tokens
                    .id_token
                    .as_deref()
                    .ok_or_else(|| anyhow!("Missing verified identity"))?,
                &client_id,
                Some(&pending.nonce),
            )
            .await?;
        if pending
            .profile
            .as_ref()
            .is_some_and(|p| !p.subject.is_empty() && p.subject != identity.sub)
        {
            bail!("ChatGPT account mismatch");
        }
        let profile = Profile {
            id: registration.id,
            email: identity.email.unwrap_or_else(|| identity.sub.clone()),
            subject: identity.sub,
            client_id,
            connected: true,
        };
        let session = Session {
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .ok_or_else(|| anyhow!("Missing renewable session"))?,
            id_token: tokens.id_token.unwrap_or_default(),
            scope: tokens.scope,
            expires_at: now() + tokens.expires_in.min(i64::MAX as u64) as i64,
        };
        let mut profiles = self.read_profiles()?;
        profiles.retain(|p| p.id != profile.id);
        profiles.push(profile.clone());
        self.store
            .put(&session_key(&profile.id), &serde_json::to_string(&session)?)?;
        self.write_profiles(&profiles)?;
        Ok(profile)
    }
    async fn token(&self, form: Vec<(&str, String)>) -> Result<Tokens> {
        let form: Vec<_> = form.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let value = self
            .http
            .post_form(TOKEN_URL, &form)
            .await
            .map_err(|_| anyhow!("OpenAI token request failed"))?;
        let tokens: Tokens = serde_json::from_value(value)
            .map_err(|_| anyhow!("OpenAI refused the token request; sign in again"))?;
        if !tokens.token_type.eq_ignore_ascii_case("bearer")
            || tokens.access_token.is_empty()
            || tokens.expires_in == 0
            || tokens.expires_in > 86400 * 31
        {
            bail!("Invalid OpenAI token response");
        }
        Ok(tokens)
    }
    async fn identity(&self, token: &str, client: &str, nonce: Option<&str>) -> Result<Identity> {
        let header = decode_header(token).map_err(|_| anyhow!("Invalid OpenAI identity"))?;
        if header.alg != jsonwebtoken::Algorithm::RS256 {
            bail!("Unexpected identity signature");
        }
        let metadata = self
            .http
            .get_json(&format!("{ISSUER}/.well-known/openid-configuration"))
            .await
            .map_err(|_| anyhow!("Identity discovery failed"))?;
        let jwks_uri = metadata["jwks_uri"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing identity keys"))?;
        trusted_auth_url(jwks_uri)?;
        let keys: JwkSet = serde_json::from_value(
            self.http
                .get_json(jwks_uri)
                .await
                .map_err(|_| anyhow!("Identity keys unavailable"))?,
        )
        .map_err(|_| anyhow!("Invalid identity keys"))?;
        let key = keys
            .find(
                header
                    .kid
                    .as_deref()
                    .ok_or_else(|| anyhow!("Missing identity key ID"))?,
            )
            .ok_or_else(|| anyhow!("Unknown identity key"))?;
        let mut validation = Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[client]);
        validation.set_required_spec_claims(&["exp", "sub", "iss", "aud"]);
        let identity = decode::<Identity>(
            token,
            &DecodingKey::from_jwk(key).map_err(|_| anyhow!("Invalid identity key"))?,
            &validation,
        )
        .map_err(|_| anyhow!("Identity validation failed"))?
        .claims;
        if identity.sub.is_empty()
            || nonce.is_some_and(|nonce| identity.nonce.as_deref() != Some(nonce))
        {
            bail!("Identity nonce mismatch");
        }
        Ok(identity)
    }
    /// Refreshed at each request boundary; a rotating refresh token is never
    /// raced by requests in any Munrel process.
    pub async fn access_token(&self, id: &str) -> Result<String> {
        let _lock = self.credentials.lock().await;
        let _disk = self.disk_lock().await?;
        let profile = self
            .read_profiles()?
            .into_iter()
            .find(|p| p.id == id && p.connected)
            .ok_or_else(|| anyhow!("Sign in to ChatGPT again"))?;
        let mut session = self.read_session(id)?;
        if !has_plan(&session.scope) {
            bail!("ChatGPT plan usage is not enabled");
        }
        if session.expires_at <= now() + 60 {
            let tokens = self
                .token(vec![
                    ("grant_type", "refresh_token".into()),
                    ("client_id", profile.client_id.clone()),
                    ("refresh_token", session.refresh_token.clone()),
                    ("resource", RESOURCE.into()),
                ])
                .await?;
            if !tokens.scope.is_empty() && !has_plan(&tokens.scope) {
                bail!("ChatGPT plan usage is no longer enabled");
            }
            if let Some(id_token) = &tokens.id_token {
                if self.identity(id_token, &profile.client_id, None).await?.sub != profile.subject {
                    bail!("Refreshed ChatGPT identity mismatch");
                }
            }
            session.access_token = tokens.access_token;
            if let Some(token) = tokens.refresh_token {
                session.refresh_token = token;
            }
            if let Some(token) = tokens.id_token {
                session.id_token = token;
            }
            if !tokens.scope.is_empty() {
                session.scope = tokens.scope;
            }
            session.expires_at = now() + tokens.expires_in as i64;
            self.store
                .put(&session_key(id), &serde_json::to_string(&session)?)?;
        }
        Ok(session.access_token)
    }
    pub async fn disconnect(&self, id: &str) -> Result<bool> {
        let _lock = self.credentials.lock().await;
        let _disk = self.disk_lock().await?;
        let mut profiles = self.read_profiles()?;
        let profile = profiles
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow!("Unknown ChatGPT account"))?;
        let mut revoked = false;
        if let Ok(session) = self.read_session(id) {
            if let Ok(metadata) = self
                .http
                .get_json(&format!("{ISSUER}/.well-known/openid-configuration"))
                .await
            {
                if let Some(endpoint) = metadata["revocation_endpoint"].as_str() {
                    if trusted_auth_url(endpoint).is_ok() {
                        let form = vec![
                            ("token".into(), session.refresh_token),
                            ("token_type_hint".into(), "refresh_token".into()),
                            ("client_id".into(), profile.client_id.clone()),
                        ];
                        for attempt in 0..2 {
                            if attempt > 0 {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                            if self.http.post_form_empty(endpoint, &form).await.is_ok() {
                                revoked = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        profile.connected = false;
        self.store.delete(&session_key(id))?;
        self.write_profiles(&profiles)?;
        Ok(revoked)
    }
}
fn trusted_auth_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw)?;
    if url.scheme() != "https"
        || url.host_str() != Some("auth.openai.com")
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("Untrusted OpenAI authentication endpoint");
    }
    Ok(())
}
