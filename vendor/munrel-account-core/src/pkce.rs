// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Public OAuth 2.0 PKCE (RFC 7636, `S256`) helper for direct user-owned
//! provider sign-in (such as ChatGPT OAuth).
//!
//! Tokens produced by this flow belong strictly to the user and are stored
//! locally in the OS secret store. Nothing here routes through a Munrel
//! server or mutates the Munrel account session.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Errors returned while preparing, parsing, or exchanging a PKCE flow.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PkceError {
    #[error("invalid PKCE configuration: {0}")]
    Config(String),
    #[error("invalid callback URL: {0}")]
    Callback(String),
    #[error("OAuth state mismatch")]
    StateMismatch,
    #[error("OAuth provider error: {0}")]
    Provider(String),
    #[error("token exchange network error: {0}")]
    Network(String),
    #[error("token exchange failed ({status}): {message}")]
    Http { status: u16, message: String },
    #[error("invalid token response: {0}")]
    Parse(String),
}

/// Generated verifier, `S256` challenge, and CSRF `state` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub state: String,
}

impl PkceChallenge {
    /// Generate a fresh high-entropy PKCE verifier (48 random bytes,
    /// base64url no-pad) and CSRF state token using OS randomness.
    pub fn generate() -> Self {
        let mut verifier_bytes = [0u8; 48];
        verifier_bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        verifier_bytes[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
        verifier_bytes[32..48].copy_from_slice(Uuid::new_v4().as_bytes());
        let mut state_bytes = [0u8; 32];
        state_bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        state_bytes[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
        let verifier = base64url_encode(&verifier_bytes);
        let challenge = sha256_challenge(&verifier);
        let state = base64url_encode(&state_bytes);
        Self {
            verifier,
            challenge,
            state,
        }
    }

    /// Construct a challenge from explicit values (RFC 7636 validation:
    /// verifier length must be 43..=128 ASCII unreserved characters).
    pub fn from_verifier_and_state(verifier: &str, state: &str) -> Result<Self, PkceError> {
        let len = verifier.len();
        if !(43..=128).contains(&len) {
            return Err(PkceError::Config(
                "verifier must be between 43 and 128 characters".into(),
            ));
        }
        if !verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return Err(PkceError::Config(
                "verifier contains invalid characters".into(),
            ));
        }
        if state.trim().is_empty() {
            return Err(PkceError::Config("state must not be empty".into()));
        }
        Ok(Self {
            verifier: verifier.to_owned(),
            challenge: sha256_challenge(verifier),
            state: state.to_owned(),
        })
    }
}

/// Configuration for a standard OAuth 2.0 Authorization Code + PKCE provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkceConfig {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
}

impl PkceConfig {
    /// Default ChatGPT OAuth 2.0 PKCE configuration using OpenAI's public
    /// authorize/token endpoints and the caller's redirect URI.
    pub fn chatgpt_default(client_id: &str, redirect_uri: &str) -> Self {
        Self {
            authorization_endpoint: "https://auth.openai.com/oauth/authorize".to_owned(),
            token_endpoint: "https://auth.openai.com/oauth/token".to_owned(),
            client_id: client_id.trim().to_owned(),
            redirect_uri: redirect_uri.trim().to_owned(),
            scopes: vec![
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned(),
                "offline_access".to_owned(),
            ],
        }
    }

    /// Build the browser authorization URL with `code_challenge_method=S256`.
    pub fn authorize_url(&self, pkce: &PkceChallenge) -> Result<String, PkceError> {
        if self.client_id.trim().is_empty() {
            return Err(PkceError::Config("client_id is required".into()));
        }
        let mut parsed = url::Url::parse(&self.authorization_endpoint)
            .map_err(|e| PkceError::Config(format!("authorization_endpoint: {e}")))?;
        let scope = self.scopes.join(" ");
        parsed
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", &scope)
            .append_pair("state", &pkce.state)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(parsed.to_string())
    }
}

/// Token payload returned by an OAuth 2.0 token endpoint and stored in the OS
/// secret store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkceToken {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub token_type: Option<String>,
}

/// Parse an authorization callback URL, verifying `state` against
/// `expected_state` before returning the authorization `code`.
pub fn parse_callback(callback_url: &str, expected_state: &str) -> Result<String, PkceError> {
    let parsed =
        url::Url::parse(callback_url.trim()).map_err(|e| PkceError::Callback(e.to_string()))?;
    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            _ => {}
        }
    }
    if let Some(err) = error {
        let message = error_description.unwrap_or(err);
        return Err(PkceError::Provider(message));
    }
    let Some(state) = state else {
        return Err(PkceError::Callback("missing state parameter".into()));
    };
    if state != expected_state {
        return Err(PkceError::StateMismatch);
    }
    code.filter(|c| !c.trim().is_empty())
        .ok_or_else(|| PkceError::Callback("missing code parameter".into()))
}

/// Exchange an authorization `code` + PKCE `verifier` for tokens.
pub async fn exchange_code(
    http: &reqwest::Client,
    config: &PkceConfig,
    code: &str,
    verifier: &str,
) -> Result<PkceToken, PkceError> {
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", config.client_id.as_str())
        .append_pair("code", code)
        .append_pair("redirect_uri", config.redirect_uri.as_str())
        .append_pair("code_verifier", verifier)
        .finish();
    let resp = http
        .post(&config.token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(encoded)
        .send()
        .await
        .map_err(|e| PkceError::Network(e.to_string()))?;
    parse_token_response(resp).await
}

/// Refresh an existing OAuth 2.0 PKCE token using its `refresh_token`.
pub async fn refresh_token(
    http: &reqwest::Client,
    config: &PkceConfig,
    refresh_tok: &str,
) -> Result<PkceToken, PkceError> {
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("client_id", config.client_id.as_str())
        .append_pair("refresh_token", refresh_tok)
        .finish();
    let resp = http
        .post(&config.token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(encoded)
        .send()
        .await
        .map_err(|e| PkceError::Network(e.to_string()))?;
    parse_token_response(resp).await
}

async fn parse_token_response(resp: reqwest::Response) -> Result<PkceToken, PkceError> {
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| PkceError::Network(e.to_string()))?;
    if !status.is_success() {
        return Err(PkceError::Http {
            status: status.as_u16(),
            message: body.chars().take(300).collect(),
        });
    }
    serde_json::from_str(&body).map_err(|e| PkceError::Parse(e.to_string()))
}

/// Compute the RFC 7636 `S256` challenge (`BASE64URL(SHA256(verifier))`).
pub fn sha256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_encode(&digest)
}

/// RFC 4648 URL-safe Base64 encoding without padding.
pub fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};

    #[test]
    fn matches_rfc7636_appendix_b_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let pkce = PkceChallenge::from_verifier_and_state(verifier, "state-123").unwrap();
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_verifier_satisfies_rfc7636_length_and_charset() {
        let pkce = PkceChallenge::generate();
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert!(!pkce.challenge.contains('='));
        assert!(!pkce.state.is_empty());
        assert_eq!(pkce.challenge, sha256_challenge(&pkce.verifier));
    }

    #[test]
    fn authorize_url_contains_s256_parameters() {
        let cfg =
            PkceConfig::chatgpt_default("test-client", "munrel-dictate://oauth/chatgpt/callback");
        let pkce = PkceChallenge::generate();
        let url = cfg.authorize_url(&pkce).unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            pairs.get("client_id").map(String::as_str),
            Some("test-client")
        );
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(pairs.get("code_challenge"), Some(&pkce.challenge));
        assert_eq!(pairs.get("state"), Some(&pkce.state));
    }

    #[test]
    fn callback_verifies_state_and_handles_provider_errors() {
        assert_eq!(
            parse_callback(
                "munrel-dictate://oauth/chatgpt/callback?code=auth-code&state=s1",
                "s1"
            ),
            Ok("auth-code".into())
        );
        assert_eq!(
            parse_callback(
                "munrel-dictate://oauth/chatgpt/callback?code=auth-code&state=wrong",
                "s1"
            ),
            Err(PkceError::StateMismatch)
        );
        assert_eq!(
            parse_callback(
                "munrel-dictate://oauth/chatgpt/callback?error=access_denied&error_description=Denied",
                "s1"
            ),
            Err(PkceError::Provider("Denied".into()))
        );
    }

    #[tokio::test]
    async fn exchanges_and_refreshes_tokens_against_loopback_server() {
        let server = TestServer::start(vec![
            Reply::json(
                200,
                r#"{"access_token":"tok-1","refresh_token":"ref-1","expires_in":3600,"token_type":"Bearer"}"#,
            ),
            Reply::json(
                200,
                r#"{"access_token":"tok-2","refresh_token":"ref-2","expires_in":3600}"#,
            ),
        ])
        .await;
        let cfg = PkceConfig {
            authorization_endpoint: format!("{}/authorize", server.url()),
            token_endpoint: format!("{}/token", server.url()),
            client_id: "cid".into(),
            redirect_uri: "munrel-dictate://oauth/chatgpt/callback".into(),
            scopes: vec!["openid".into()],
        };
        let http = reqwest::Client::new();
        let token = exchange_code(&http, &cfg, "c1", "v1").await.unwrap();
        assert_eq!(token.access_token, "tok-1");
        assert_eq!(token.refresh_token.as_deref(), Some("ref-1"));

        let refreshed = refresh_token(&http, &cfg, "ref-1").await.unwrap();
        assert_eq!(refreshed.access_token, "tok-2");

        let seen = server.requests();
        assert_eq!(seen[0].path, "/token");
        assert!(seen[0].body.contains("grant_type=authorization_code"));
        assert!(seen[0].body.contains("code_verifier=v1"));
        assert!(seen[1].body.contains("grant_type=refresh_token"));
    }
}
