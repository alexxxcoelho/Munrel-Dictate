// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The two error types: [`AuthError`] for anything that talks to the
//! gateway, [`StoreError`] for token storage.

/// Token storage failure (OS secret store, file, serialisation). The text is
/// for logs: it never contains a token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct StoreError(pub String);

impl StoreError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self(format!("serialisation: {error}"))
    }
}

/// Failure of an account call.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Transport failure: DNS, TLS, connection, timeout.
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),

    /// The gateway answered a non-success status. `message` is the gateway's
    /// own `message` (or `error`) field when it sent one, else an excerpt.
    #[error("gateway error ({status}): {message}")]
    Api { status: u16, message: String },

    /// The session is over: a 401 on an authenticated call that a refresh
    /// could not fix, or no session at all. The user must sign in again.
    #[error("unauthorized: sign in again")]
    Unauthorized,

    /// The answer did not have the expected shape.
    #[error("unexpected answer: {0}")]
    Parse(String),

    /// Not one of the OAuth providers this crate knows ([`crate::PROVIDERS`]).
    #[error("unknown OAuth provider: {0}")]
    UnknownProvider(String),

    /// The token storage failed.
    #[error("token storage: {0}")]
    Store(#[from] StoreError),
}

impl AuthError {
    /// HTTP status of a gateway refusal.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            Self::Unauthorized => Some(401),
            _ => None,
        }
    }

    /// The gateway could not be reached or failed on its side (network,
    /// 5xx): the session is intact and the call can be tried again.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::Api { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

/// The gateway's error body: `{error, message?}`.
#[derive(serde::Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// `{status, message}` from an error body: the gateway's `message`, else its
/// `error`, else an excerpt of the body (at most 500 characters).
pub(crate) fn api_error(status: u16, body: &str) -> AuthError {
    let message = serde_json::from_str::<ErrorBody>(body)
        .ok()
        .and_then(|b| b.message.or(b.error))
        .unwrap_or_else(|| excerpt(body, 500));
    AuthError::Api { status, message }
}

/// The first `max` characters of `text` (character-safe), with an ellipsis
/// when cut.
pub(crate) fn excerpt(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateway_message_wins_over_the_error_code() {
        match api_error(
            409,
            r#"{"error":"User already exists","message":"Email already registered"}"#,
        ) {
            AuthError::Api { status, message } => {
                assert_eq!(status, 409);
                assert_eq!(message, "Email already registered");
            }
            other => panic!("{other:?}"),
        }
        match api_error(400, r#"{"error":"Validation failed"}"#) {
            AuthError::Api { message, .. } => assert_eq!(message, "Validation failed"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_non_json_body_is_cut_on_a_character_boundary() {
        let body = "é".repeat(600);
        match api_error(502, &body) {
            AuthError::Api { message, .. } => {
                assert_eq!(message.chars().count(), 501);
                assert!(message.ends_with('…'));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_network_and_server_failures_are_transient() {
        assert!(AuthError::Api {
            status: 503,
            message: String::new()
        }
        .is_transient());
        assert!(!AuthError::Api {
            status: 400,
            message: String::new()
        }
        .is_transient());
        assert!(!AuthError::Unauthorized.is_transient());
        assert_eq!(AuthError::Unauthorized.status(), Some(401));
    }
}
