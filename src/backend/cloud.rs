// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The account and the only network client of Munrel Dictate.
//!
//! The account itself (create an account, sign in by e-mail or through the
//! browser with Google, Apple or GitHub, refresh, check the session at
//! launch, sign out with server revocation, marketing consent, tokens in the
//! macOS Keychain or the Windows Credential Manager) is `munrel-account-core`,
//! the same code as the rest of the Munrel suite. This module adds the
//! product's attribution, the model catalogue (`GET /api/local-models`, the
//! same rows as Munrel: speech families, and the Scribe languages) and the
//! French messages.
//!
//! Nothing here runs on its own: every call is the direct consequence of a
//! button the user pressed (create account, sign in, refresh catalogue), plus
//! one session check at launch when an account is signed in. There is no
//! background poll, no "phone home" and no telemetry in this file.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use munrel_account_core::session::Verification;
use munrel_account_core::{
    Account, AccountSummary, AiTransformRequest, AiTransformResponse, Attribution, AuthApi,
    AuthError, LoginRequest, OAuthError, SecretTokenStore, TokenStore,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::settings::Session;

/// Identifies this product to the gateway; the account stays a standard
/// Munrel account, shared with the rest of the suite.
pub const SIGNUP_SOURCE: &str = "munrel_dictate";
/// Product id in the gateway catalogue.
pub const PRODUCT_ID: &str = "munrel-dictate";
/// Service name of the session in the OS secret store (the bundle id).
pub const SECRET_SERVICE: &str = "ch.munrel.dictate";
/// Separate service name when talking to a non-production gateway so dev
/// runs never overwrite or clear the production Keychain session.
pub const SECRET_SERVICE_DEV: &str = "ch.munrel.dictate.dev";

/// Shown when the OS secret store could not be used.
pub const SECRET_STORE_FALLBACK: &str = "Le trousseau du système est indisponible : la session est gardée dans un fichier lisible par votre seul compte utilisateur.";

const USER_AGENT: &str = concat!(
    "munrel-dictate/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/alexxxcoelho/Munrel-Dictate)"
);

static STORE: OnceLock<Arc<SecretTokenStore>> = OnceLock::new();

/// The OS secret store, unless a development build opts out with
/// `MUNREL_DISABLE_KEYCHAIN=1` (the OS asks again about an unsigned binary
/// at every rebuild); the session then stays in the private fallback file.
fn use_os_store() -> bool {
    !matches!(
        std::env::var("MUNREL_DISABLE_KEYCHAIN").ok().as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn secret_service_for(gateway_url: &str) -> (&'static str, &'static str) {
    if gateway_url == crate::core::settings::DEFAULT_GATEWAY_URL {
        (SECRET_SERVICE, "secrets")
    } else {
        (SECRET_SERVICE_DEV, "secrets-dev")
    }
}

/// The one token store of the process.
fn store() -> Arc<SecretTokenStore> {
    STORE
        .get_or_init(|| {
            let (service, fallback_name) =
                secret_service_for(&crate::core::settings::resolved_gateway());
            let fallback = crate::core::paths::state_dir().join(fallback_name);
            Arc::new(SecretTokenStore::for_app(
                service,
                &fallback,
                use_os_store(),
            ))
        })
        .clone()
}

/// Open the session at launch: move a plain session file left by an
/// earlier build into the secret store (the file is deleted once the store
/// holds it), then say who is signed in. The notes are for the window.
pub async fn open_session(legacy_file: &Path) -> (Option<Session>, Vec<String>) {
    let store = store();
    let mut notes = Vec::new();
    if let Err(error) = munrel_account_core::legacy::import_session_file(legacy_file, &*store).await
    {
        tracing::warn!(%error, "plain session file not moved to the secret store");
        notes.push(
            "La session n'a pas pu être déplacée dans le trousseau : nouvel essai au prochain lancement."
                .into(),
        );
    }
    let session = match store.load().await {
        Ok(Some(_)) => Some(
            store
                .load_profile()
                .await
                .ok()
                .flatten()
                .map(Session::from)
                .unwrap_or_default(),
        ),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "secret store unreadable");
            notes.push("Le trousseau n'a pas pu être lu : reconnectez-vous si besoin.".into());
            None
        }
    };
    if store.warning().is_some() {
        notes.push(SECRET_STORE_FALLBACK.into());
    }
    (session, notes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudError {
    /// The session is dead (401 after a refresh attempt).
    Unauthorized,
    /// The gateway answered with an error body.
    Api { status: u16, message: String },
    /// No connection, DNS, TLS, timeout…
    Network(String),
    /// The gateway answered something this build cannot read.
    Parse(String),
    /// The OS secret store (or its fallback file) refused the session.
    Storage(String),
    /// Browser sign-in: the browser could not be opened.
    Browser,
    /// Browser sign-in: cancelled by the user.
    Cancelled,
    /// Browser sign-in: not finished in time.
    TimedOut,
}

impl From<AuthError> for CloudError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Unauthorized => CloudError::Unauthorized,
            AuthError::Api { status, message } => CloudError::Api {
                status,
                message: message.chars().take(300).collect(),
            },
            AuthError::Network(error) => CloudError::Network(error.to_string()),
            AuthError::Parse(detail) => CloudError::Parse(detail),
            AuthError::UnknownProvider(provider) => CloudError::Parse(provider),
            AuthError::Store(error) => CloudError::Storage(error.0),
        }
    }
}

impl From<OAuthError> for CloudError {
    fn from(error: OAuthError) -> Self {
        match error {
            OAuthError::Browser(_) => CloudError::Browser,
            OAuthError::Cancelled => CloudError::Cancelled,
            OAuthError::Timeout => CloudError::TimedOut,
            OAuthError::UnknownProvider | OAuthError::Incomplete => {
                CloudError::Parse("OAuth".into())
            }
            OAuthError::Auth(error) => error.into(),
        }
    }
}

impl CloudError {
    /// A sentence the UI can show; never contains a token or a raw body.
    pub fn user_message(&self) -> String {
        match self {
            CloudError::Unauthorized => "Session expirée : reconnectez-vous.".to_owned(),
            CloudError::Api { status, message } => match status {
                401 => "Adresse e-mail ou mot de passe incorrect.".to_owned(),
                409 => "Cette adresse e-mail possède déjà un compte Munrel.".to_owned(),
                429 => "Trop de tentatives : réessayez dans quelques minutes.".to_owned(),
                500.. => format!(
                    "Le serveur Munrel a rencontré une erreur ({status}). Réessayez plus tard."
                ),
                _ => format!("Le serveur a refusé la demande ({status}) : {message}"),
            },
            CloudError::Network(detail) => {
                #[cfg(target_os = "android")]
                crate::android_log(&format!("CloudError::Network: {detail}"));
                #[cfg(not(target_os = "android"))]
                let _ = detail;
                "Pas de connexion au serveur Munrel.".to_owned()
            }
            CloudError::Parse(detail) => format!("Réponse du serveur illisible ({detail})."),
            CloudError::Storage(_) => {
                "Le trousseau du système a refusé l'accès : la session n'a pas pu être enregistrée."
                    .to_owned()
            }
            CloudError::Browser => "Le navigateur n'a pas pu être ouvert.".to_owned(),
            CloudError::Cancelled => "Connexion annulée.".to_owned(),
            CloudError::TimedOut => {
                "La connexion dans le navigateur n'a pas abouti à temps.".to_owned()
            }
        }
    }
}

/// A catalogue row as the gateway serves it (`GET /api/local-models`, the
/// catalogue Munrel reads).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    /// Download URL (https).
    #[serde(default)]
    pub url: Option<String>,
    /// Lowercase hex SHA-256 of the served file.
    #[serde(default)]
    pub sha256: Option<String>,
    /// Sent as a string on the wire, tolerated as a number too.
    #[serde(default, rename = "sizeBytes", deserialize_with = "de_u64")]
    pub size_bytes: u64,
    /// Licence of the *weights*, shown before any download.
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default, rename = "licenseUrl")]
    pub license_url: Option<String>,
    /// Comma-separated language codes; JSON-array-style brackets and quotes
    /// are stripped by [`RemoteModel::language_list`].
    #[serde(default)]
    pub languages: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub quant: Option<String>,
    /// Multi-file models: their file list (JSON), as Munrel's catalogue rows.
    #[serde(default)]
    pub context: Option<String>,
    /// Leaderboard fills, 0–100 (gateway-side, from the Open ASR Leaderboard);
    /// `None` = not rated: no bar is drawn.
    #[serde(default)]
    pub speed: Option<u8>,
    #[serde(default)]
    pub accuracy: Option<u8>,
}

impl RemoteModel {
    pub fn display_name(&self) -> String {
        self.title
            .as_deref()
            .or(Some(self.name.as_str()))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
            .to_owned()
    }

    pub fn language_list(&self) -> Vec<String> {
        self.languages
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(|code| {
                code.trim_matches(|c: char| c == '[' || c == ']' || c == '"' || c.is_whitespace())
                    .to_owned()
            })
            .filter(|code| !code.is_empty())
            .collect()
    }

    /// Whether this row is a Scribe (transcript-cleanup) model: only the
    /// family the engine loads (`munrel_model_install::scribe::SCRIBE_FAMILY`).
    pub fn is_scribe(&self) -> bool {
        self.family.as_deref() == Some(munrel_model_install::scribe::SCRIBE_FAMILY)
    }

    /// Convert to the neutral row the installer consumes. `None` when the row
    /// is not installable here (no URL, no checksum) — a catalogue row that
    /// cannot be verified is never offered.
    pub fn to_catalog_row(&self) -> Option<munrel_models::CatalogRow> {
        let url = self.url.as_deref()?.trim();
        if !url.to_ascii_lowercase().starts_with("https://") {
            return None;
        }
        let checksum = self.sha256.as_deref()?.trim();
        if checksum.len() != 64 || !checksum.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(munrel_models::CatalogRow {
            id: self.id.clone(),
            name: self.name.clone(),
            title: self.title.clone(),
            family: self.family.clone(),
            download_url: Some(url.to_owned()),
            sha256: Some(checksum.to_ascii_lowercase()),
            size_bytes: self.size_bytes,
            context: self.context.clone(),
            description: self.description.clone(),
            languages: self.languages.clone(),
            speed: None,
            accuracy: None,
            recommended: None,
            size_formatted: None,
        })
    }
}

fn de_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::String(text) => text.trim().parse::<u64>().unwrap_or(0),
        Value::Number(number) => number.as_u64().unwrap_or(0),
        _ => 0,
    })
}

/// The account of this app against one gateway.
#[derive(Clone)]
pub struct Cloud {
    account: Account,
}

impl Cloud {
    pub fn new(base_url: &str) -> Self {
        let store: Arc<dyn TokenStore> = store();
        Self {
            account: Account::new(
                AuthApi::new(base_url, Some(USER_AGENT)),
                store,
                Attribution::from_product(SIGNUP_SOURCE, PRODUCT_ID),
            ),
        }
    }

    pub fn base_url(&self) -> &str {
        self.account.api().base_url()
    }

    /// `POST /auth/register` — a standard Munrel account, attributed to this
    /// product, with the marketing consent the user ticked (separate from
    /// account creation). The session goes to the secret store.
    pub async fn register(
        &self,
        email: &str,
        password: &str,
        full_name: &str,
        marketing_consent: bool,
    ) -> Result<Session, CloudError> {
        // A blank name is omitted rather than sent as an empty string.
        let name = Some(full_name.trim()).filter(|name| !name.is_empty());
        let profile = self
            .account
            .register(email.trim(), password, name, marketing_consent)
            .await?;
        Ok(profile.into())
    }

    /// `POST /auth/login`. The session goes to the secret store.
    pub async fn login(&self, email: &str, password: &str) -> Result<Session, CloudError> {
        let request = LoginRequest {
            app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            os_name: Some(std::env::consts::OS.to_owned()),
            ..LoginRequest::new(email.trim(), password)
        };
        Ok(self.account.sign_in_email(&request).await?.into())
    }

    /// Sign in (or sign up) with Google, Apple or GitHub in the browser.
    /// `open` shows the consent page; `cancelled` is asked every second.
    /// The consent is recorded if this creates the account.
    pub async fn sign_in_browser(
        &self,
        provider: &str,
        marketing_consent: bool,
        open: impl FnOnce(&str) -> Result<(), String> + Send,
        cancelled: impl Fn() -> bool + Send,
        on_waiting: impl FnOnce() + Send,
    ) -> Result<Session, CloudError> {
        let profile = self
            .account
            .sign_in_oauth(
                provider,
                Some(marketing_consent),
                open,
                cancelled,
                on_waiting,
            )
            .await?;
        Ok(profile.into())
    }

    /// The launch check of the stored session (a refused one is forgotten).
    pub async fn verify(&self) -> Verification {
        self.account.verify().await
    }

    /// Sign out: the gateway ends the session, then the secret store forgets
    /// it (offline, only the local copy goes).
    pub async fn sign_out(&self) -> Result<(), CloudError> {
        self.account
            .sign_out(true)
            .await
            .map_err(|error| CloudError::Storage(error.0))
    }

    /// Permanently delete the signed-in account (`DELETE /auth/account`), then
    /// clear the secret store and profile. On error, local tokens are kept.
    pub async fn delete_account(&self) -> Result<(), CloudError> {
        Ok(self.account.delete_account().await?)
    }

    /// Give the marketing consent of the signed-in account to the server.
    pub async fn set_marketing_consent(&self, consent: bool) -> Result<(), CloudError> {
        Ok(self.account.set_marketing_consent(consent).await?)
    }

    /// Renew the access token (kept in the secret store). Who is signed in
    /// does not change.
    pub async fn refresh(&self, session: &Session) -> Result<Session, CloudError> {
        munrel_account_core::session::refresh(self.account.api(), &**self.account.store()).await?;
        Ok(session.clone())
    }

    /// `GET /api/local-models` — Munrel's catalogue, kept to the speech
    /// families Munrel offers (`munrel_model_install::families::STT_FAMILIES`,
    /// in that order, deduplicated: 'Cohere' and 'cohere' are the same rows),
    /// with the stored access token (renewed and retried once on 401).
    pub async fn catalog(&self, _session: &Session) -> Result<Vec<RemoteModel>, CloudError> {
        #[derive(Deserialize)]
        struct Catalog {
            #[serde(default)]
            data: Vec<RemoteModel>,
        }
        let api = self.account.api();
        let catalog: Catalog = self
            .account
            .with_access(|token| async move { api.get_json("/api/local-models", &token).await })
            .await?;
        Ok(speech_rows(catalog.data))
    }

    /// `GET /api/local-models?family=BudgieScribe` — the Scribe languages,
    /// the very request Munrel makes (`gateway_catalog::fetch_scribe_rows`),
    /// with the stored access token (renewed and retried once on 401).
    pub async fn scribe_catalog(&self) -> Result<Vec<munrel_models::CatalogRow>, CloudError> {
        let api = self.account.api();
        let answer: LocalModels = self
            .account
            .with_access(|token| async move {
                api.get_json("/api/local-models?family=BudgieScribe", &token)
                    .await
            })
            .await?;
        Ok(answer.data.into_iter().map(LocalModel::into_row).collect())
    }

    /// An authenticated `GET` of the gateway, refreshed once on 401.
    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, CloudError> {
        let api = self.account.api();
        Ok(self
            .account
            .with_access(|token| async move { api.get_json::<T>(path, &token).await })
            .await?)
    }

    /// `GET /api/intelligence/config`: managed provider base URL and ordered decision models.
    pub async fn intelligence_config(&self) -> Result<IntelligenceConfig, CloudError> {
        self.get_json("/api/intelligence/config").await
    }

    /// `POST /api/intelligence/credentials/claim` with `role: "decision"`.
    /// Never falls back to another funding source; never logs the returned secret.
    pub async fn claim_decision_credential(&self) -> Result<ClaimedDecisionCredential, CloudError> {
        let base_url = self.base_url().to_owned();
        let url = format!(
            "{}/api/intelligence/credentials/claim",
            base_url.trim_end_matches('/')
        );
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| CloudError::Network(e.to_string()))?;
        let token = self
            .account
            .store()
            .load()
            .await
            .map_err(|e| CloudError::Storage(e.0))?
            .ok_or(CloudError::Unauthorized)?
            .access_token;
        let body = serde_json::json!({
            "provider": "openrouter",
            "role": "decision"
        });
        let send = |bearer: &str| client.post(&url).bearer_auth(bearer).json(&body).send();
        let mut resp = send(&token)
            .await
            .map_err(|e| CloudError::Network(e.to_string()))?;
        if resp.status().as_u16() == 401 {
            munrel_account_core::session::refresh(self.account.api(), &**self.account.store())
                .await?;
            let fresh = self
                .account
                .store()
                .load()
                .await
                .map_err(|e| CloudError::Storage(e.0))?
                .ok_or(CloudError::Unauthorized)?
                .access_token;
            resp = send(&fresh)
                .await
                .map_err(|e| CloudError::Network(e.to_string()))?;
        }
        let status = resp.status().as_u16();
        if status == 401 {
            return Err(CloudError::Unauthorized);
        }
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("message")
                        .or_else(|| v.get("error"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| text.chars().take(240).collect());
            return Err(CloudError::Api { status, message });
        }
        resp.json::<ClaimedDecisionCredential>()
            .await
            .map_err(|e| CloudError::Parse(e.to_string()))
    }

    /// `GET /api/account/summary`: plan, included AI flag, fractional Wallet
    /// balance, usage percentage, ZDR state, storage quota, and status banner.
    pub async fn fetch_account_summary(&self) -> Result<AccountSummary, CloudError> {
        Ok(self.account.fetch_account_summary().await?)
    }

    /// `POST /api/ai/transform`: transform transcript/selected text using the
    /// user's Munrel account (Wallet or included Munrel AI).
    pub async fn ai_transform(
        &self,
        request: &AiTransformRequest,
    ) -> Result<AiTransformResponse, CloudError> {
        Ok(self.account.ai_transform(request).await?)
    }
}

/// Non-secret managed AI configuration returned by `GET /api/intelligence/config`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntelligenceConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub decision_model: Option<String>,
    #[serde(default)]
    pub decision_models: Vec<String>,
    #[serde(default)]
    pub decision_model_details: Vec<munrel_providers::catalogue::ManagedModel>,
}

/// Managed decision credential returned by `POST /api/intelligence/credentials/claim`.
/// `Debug` intentionally omits `secret`.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClaimedDecisionCredential {
    pub secret: String,
    pub base_url: String,
    pub expires_at: String,
}

impl std::fmt::Debug for ClaimedDecisionCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimedDecisionCredential")
            .field("base_url", &self.base_url)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// OS secret store entry name for the cached managed decision credential.
pub const MANAGED_DECISION_SECRET: &str = "managed_decision_cred";

/// Loads a cached managed decision credential from the OS secret store if it
/// still has more than one hour before `expires_at`.
pub async fn load_cached_decision_credential() -> Option<ClaimedDecisionCredential> {
    let raw = get_secret(MANAGED_DECISION_SECRET).await.ok()??;
    let cred: ClaimedDecisionCredential = serde_json::from_str(&raw).ok()?;
    let expires = chrono::DateTime::parse_from_rfc3339(&cred.expires_at).ok()?;
    if chrono::Utc::now() + chrono::Duration::hours(1) < expires.with_timezone(&chrono::Utc) {
        Some(cred)
    } else {
        None
    }
}

/// Saves a managed decision credential to the OS secret store.
pub async fn save_cached_decision_credential(
    cred: &ClaimedDecisionCredential,
) -> Result<(), CloudError> {
    let raw = serde_json::to_string(cred).map_err(|e| CloudError::Parse(e.to_string()))?;
    set_secret(MANAGED_DECISION_SECRET, &raw).await
}

/// Deletes the cached managed decision credential (e.g. after 401/403).
pub async fn forget_cached_decision_credential() {
    let _ = delete_secret(MANAGED_DECISION_SECRET).await;
}

/// Read a named non-session secret from the app's OS secret store.
pub async fn get_secret(name: &str) -> Result<Option<String>, CloudError> {
    store()
        .get_secret(name)
        .await
        .map_err(|error| CloudError::Storage(error.0))
}

/// Store a named non-session secret in the app's OS secret store.
pub async fn set_secret(name: &str, value: &str) -> Result<(), CloudError> {
    store()
        .set_secret(name, value)
        .await
        .map_err(|error| CloudError::Storage(error.0))
}

/// Delete a named non-session secret from the app's OS secret store.
pub async fn delete_secret(name: &str) -> Result<(), CloudError> {
    store()
        .delete_secret(name)
        .await
        .map_err(|error| CloudError::Storage(error.0))
}

/// The speech rows of the catalogue, in Munrel's family order, each id once.
pub fn speech_rows(rows: Vec<RemoteModel>) -> Vec<RemoteModel> {
    use munrel_model_install::families::STT_FAMILIES;
    let rank = |row: &RemoteModel| {
        let family = row.family.as_deref().unwrap_or_default();
        STT_FAMILIES
            .iter()
            .position(|f| f.eq_ignore_ascii_case(family))
    };
    let mut kept: Vec<(usize, RemoteModel)> = rows
        .into_iter()
        .filter_map(|row| rank(&row).map(|index| (index, row)))
        .collect();
    // Stable: the gateway's name order stays inside a family.
    kept.sort_by_key(|(index, _)| *index);
    let mut seen = std::collections::HashSet::new();
    kept.into_iter()
        .map(|(_, row)| row)
        .filter(|row| seen.insert(row.id.clone()))
        .collect()
}

/// `/api/local-models` answer (the gateway client's `LocalModelsResponse`).
#[derive(Deserialize)]
struct LocalModels {
    #[serde(default)]
    data: Vec<LocalModel>,
}

/// One `/api/local-models` row, read with the same aliases as the gateway
/// client's `LocalModel` (sizes arrive as strings).
#[derive(Deserialize)]
struct LocalModel {
    id: String,
    name: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default, alias = "downloadUrl")]
    download_url: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default, alias = "sizeBytes")]
    size_bytes: Option<Value>,
    #[serde(default, alias = "sizeFormatted")]
    size_formatted: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    languages: Option<String>,
    #[serde(default)]
    recommended: Option<bool>,
}

impl LocalModel {
    fn into_row(self) -> munrel_models::CatalogRow {
        let non_empty = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
        let size_bytes = match &self.size_bytes {
            Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
            Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
            _ => 0,
        };
        munrel_models::CatalogRow {
            id: self.id,
            name: self.name,
            title: self.title,
            family: self.family,
            download_url: non_empty(self.download_url),
            sha256: non_empty(self.sha256),
            size_bytes,
            context: self.context,
            description: self.description,
            languages: self.languages,
            recommended: self.recommended,
            size_formatted: self.size_formatted,
            speed: None,
            accuracy: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> RemoteModel {
        RemoteModel {
            id: "whisper-base".into(),
            name: "ggml-base-q5_1.bin".into(),
            title: Some("Whisper base".into()),
            family: Some("WhisperCPP".into()),
            url: Some("https://example.com/ggml-base-q5_1.bin".into()),
            sha256: Some("a".repeat(64)),
            size_bytes: 59_000_000,
            license: Some("MIT".into()),
            license_url: Some("https://example.com/LICENSE".into()),
            languages: Some("auto,fr,en".into()),
            description: None,
            quant: Some("q5_1".into()),
            context: None,
            speed: None,
            accuracy: None,
        }
    }

    #[test]
    fn the_catalogue_keeps_munrels_speech_families_in_order() {
        let mut whisper = row();
        whisper.id = "w".into();
        let mut cohere_upper = row();
        cohere_upper.id = "c".into();
        cohere_upper.family = Some("Cohere".into());
        let mut cohere_lower = cohere_upper.clone();
        cohere_lower.family = Some("cohere".into());
        let mut llm = row();
        llm.id = "l".into();
        llm.family = Some("llm".into());
        let ids: Vec<String> = speech_rows(vec![cohere_upper, llm, whisper, cohere_lower])
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, ["w", "c"]);
    }

    #[test]
    fn a_verifyable_row_converts_to_the_installer_shape() {
        let catalog = row().to_catalog_row().expect("installable");
        assert_eq!(catalog.id, "whisper-base");
        assert_eq!(catalog.sha256.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(catalog.size_bytes, 59_000_000);
        assert_eq!(catalog.languages.as_deref(), Some("auto,fr,en"));
    }

    #[test]
    fn unverifiable_rows_are_never_offered() {
        let mut missing_sum = row();
        missing_sum.sha256 = None;
        assert!(missing_sum.to_catalog_row().is_none());

        let mut short_sum = row();
        short_sum.sha256 = Some("abc".into());
        assert!(short_sum.to_catalog_row().is_none());

        let mut plain_http = row();
        plain_http.url = Some("http://example.com/model.bin".into());
        assert!(plain_http.to_catalog_row().is_none());

        let mut no_url = row();
        no_url.url = None;
        assert!(no_url.to_catalog_row().is_none());
    }

    #[test]
    fn labels_and_languages_are_readable() {
        assert_eq!(row().display_name(), "Whisper base");
        assert_eq!(row().language_list(), ["auto", "fr", "en"]);
        let mut scribe = row();
        scribe.family = Some("BudgieScribe".into());
        assert!(scribe.is_scribe());
        assert!(!row().is_scribe());
        scribe.family = Some("Scribe".into());
        assert!(
            !scribe.is_scribe(),
            "a family the engine ignores is not Scribe"
        );
    }

    #[test]
    fn size_is_tolerated_as_string_or_number() {
        let string: RemoteModel = serde_json::from_str(r#"{"id":"x","sizeBytes":"42"}"#).unwrap();
        assert_eq!(string.size_bytes, 42);
        let number: RemoteModel = serde_json::from_str(r#"{"id":"x","sizeBytes":42}"#).unwrap();
        assert_eq!(number.size_bytes, 42);
        let missing: RemoteModel = serde_json::from_str(r#"{"id":"x"}"#).unwrap();
        assert_eq!(missing.size_bytes, 0);
    }

    #[test]
    fn errors_are_user_facing_and_do_not_leak_bodies() {
        let api = |status: u16, message: &str| {
            CloudError::from(AuthError::Api {
                status,
                message: message.into(),
            })
        };
        assert!(
            api(409, "Email already registered")
                .user_message()
                .contains("déjà un compte")
        );
        assert!(
            !api(500, "stack trace at /srv/secret/path")
                .user_message()
                .contains("secret")
        );
        assert_eq!(
            api(401, "Invalid credentials").user_message(),
            "Adresse e-mail ou mot de passe incorrect."
        );
        assert_eq!(
            CloudError::from(AuthError::Unauthorized).user_message(),
            "Session expirée : reconnectez-vous."
        );
        assert_eq!(
            CloudError::Network("tls".into()).user_message(),
            "Pas de connexion au serveur Munrel."
        );
        assert_eq!(
            CloudError::from(OAuthError::Cancelled),
            CloudError::Cancelled
        );
        assert_eq!(
            CloudError::from(OAuthError::Browser("no browser".into())).user_message(),
            "Le navigateur n'a pas pu être ouvert."
        );
    }

    #[test]
    fn the_cloud_client_strips_a_trailing_slash() {
        let cloud = Cloud::new("https://api.munrel.com/");
        assert_eq!(cloud.base_url(), "https://api.munrel.com");
    }

    #[test]
    fn dev_and_prod_gateways_use_separate_keychain_services() {
        assert_eq!(
            secret_service_for(crate::core::settings::DEFAULT_GATEWAY_URL),
            (SECRET_SERVICE, "secrets")
        );
        assert_eq!(
            secret_service_for(crate::core::settings::DEV_GATEWAY_URL),
            (SECRET_SERVICE_DEV, "secrets-dev")
        );
    }
}
