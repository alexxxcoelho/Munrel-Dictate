// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The gateway's account shapes, as they travel on the wire.

use serde::{Deserialize, Serialize};

/// The account as the gateway describes it after a sign-in or on `/auth/me`.
///
/// `id` is kept as a JSON value: the gateway sends a string (UUID), older
/// servers sent a number.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: serde_json::Value,
    pub email: String,
    /// Display name, sent as `username` or `name`.
    #[serde(default, alias = "name")]
    pub username: Option<String>,
    #[serde(default, alias = "accountType")]
    pub account_type: Option<String>,
}

impl User {
    /// The id as text, without JSON quotes.
    pub fn id_string(&self) -> String {
        match &self.id {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Null => String::new(),
            other => other.to_string(),
        }
    }

    /// What an app keeps to show who is signed in.
    pub fn profile(&self) -> Profile {
        Profile {
            user_id: self.id_string(),
            email: self.email.clone(),
        }
    }
}

/// Access and refresh tokens.
///
/// `refresh_token` may be empty: a restricted session (account deletion
/// only) has none, and an empty refresh token means "nothing to refresh
/// with". `expires_in` is a duration string such as `"7d"`, not seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenPair {
    #[serde(alias = "accessToken")]
    pub access_token: String,
    #[serde(default, alias = "refreshToken")]
    pub refresh_token: String,
    #[serde(default, alias = "tokenType")]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<String>,
}

impl TokenPair {
    pub fn new(access_token: impl Into<String>, refresh_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            token_type: Some("Bearer".to_owned()),
            expires_in: None,
        }
    }
}

/// Who is signed in, kept beside the tokens so an app can name the account
/// without a network call. Not a secret, never a credential.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub email: String,
}

/// Answer of `POST /auth/register`, `POST /auth/login` and the OAuth
/// exchanges: `{message, user, tokens}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResponse {
    #[serde(default)]
    pub message: Option<String>,
    pub user: User,
    pub tokens: TokenPair,
}

/// Answer of `POST /auth/refresh`: a new access token only. The refresh
/// token stays valid and is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<String>,
}

/// Answer of `GET /auth/me`: `{user}` (other fields ignored).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeResponse {
    pub user: User,
}

/// Answer of `POST /oauth/initiate`: the provider consent page to open in a
/// browser and the key to poll with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthInitiateResponse {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub provider: String,
}

/// One round of `GET /oauth/poll/:state`.
#[derive(Debug, Clone)]
pub enum OAuthPollOutcome {
    /// The user is still in the browser.
    Pending,
    /// The browser part is done: exchange the provider token.
    Completed(OAuthPollResult),
}

/// The provider token handed over by a completed poll: an ID token (Google,
/// Apple) or an access token (GitHub). Apple adds the authorization code and,
/// on the very first consent only, the user's name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthPollResult {
    pub provider: String,
    pub token: String,
    #[serde(default)]
    pub authorization_code: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
}

/// Raw poll body: every field optional, so a success without a token reads
/// as "still pending" rather than as an error.
#[derive(Debug, Deserialize)]
pub(crate) struct OAuthPollWire {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub authorization_code: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_pairs_accept_both_casings_and_a_missing_refresh_token() {
        let pair: TokenPair =
            serde_json::from_str(r#"{"accessToken":"a","refreshToken":"r","tokenType":"Bearer"}"#)
                .unwrap();
        assert_eq!(pair.access_token, "a");
        assert_eq!(pair.refresh_token, "r");
        let restricted: TokenPair = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        assert!(restricted.refresh_token.is_empty());
    }

    #[test]
    fn user_ids_read_as_text_whatever_their_json_type() {
        let user: User = serde_json::from_str(r#"{"id":"u-1","email":"a@example.com"}"#).unwrap();
        assert_eq!(user.id_string(), "u-1");
        let user: User =
            serde_json::from_str(r#"{"id":42,"email":"a@example.com","name":"A"}"#).unwrap();
        assert_eq!(user.id_string(), "42");
        assert_eq!(user.username.as_deref(), Some("A"));
        assert_eq!(
            user.profile(),
            Profile {
                user_id: "42".into(),
                email: "a@example.com".into()
            }
        );
    }
}
