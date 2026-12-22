// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-account-core — the Munrel account, once, for every app
//!
//! Everything an app needs to have a Munrel account, and nothing more:
//!
//! * [`api`] — the account endpoints of the Munrel gateway: create an
//!   account (with its sign-up source and the separate marketing consent),
//!   sign in by e-mail, refresh, read the profile, sign out everywhere,
//!   update the marketing consent, and the browser OAuth endpoints.
//! * [`oauth`] — sign-in with Google, Apple or GitHub through the system
//!   browser: start, open the consent page, wait for the browser to finish,
//!   exchange the provider token for a Munrel session.
//! * [`session`] — the session rules: refresh an expired access token (and
//!   only end the session when the gateway says the refresh token is dead),
//!   retry once after a refresh, check the stored session at launch,
//!   revoke it on the server.
//! * [`tokens`] — the [`TokenStore`] contract every token storage implements,
//!   and an in-memory store.
//! * [`secrets`] — the OS secret store (macOS and iOS Keychain, Windows
//!   Credential Manager, Android Keystore), a private-file fallback used only
//!   when the OS store is unavailable, and [`SecretTokenStore`], a
//!   [`TokenStore`] over them.
//! * [`phone`] — how the two compose on a phone, where a passing failure of
//!   the OS store is an error rather than a reason to write a file.
//! * [`Account`] — the facade an app holds: one gateway, one token store.
//! * [`legacy`] — import of a session an earlier build kept in a JSON file.
//!
//! The gateway URL is always given by the host app; this crate has no
//! built-in server address. Nothing here runs on its own: every request is
//! the consequence of a call the app makes.

pub mod account;
pub mod api;
pub mod error;
pub mod go;
pub mod legacy;
pub mod oauth;
pub mod phone;
pub mod pkce;
pub mod secrets;
pub mod session;
pub mod tokens;
pub mod types;

#[cfg(target_os = "android")]
mod android;

#[cfg(test)]
mod test_server;

pub use account::Account;
pub use api::{Attribution, AuthApi, LoginRequest, RegisterRequest};
pub use error::{AuthError, StoreError};
pub use go::{
    format_credits, go_url, go_url_for_platform, has_managed_ai_access, parse_return_url,
    recharge_allowed_on_platform, GoApp, GoDestination, ReturnAction, DEFAULT_WEB_ORIGIN,
    DICTATE_SCHEME, RECHARGE_ALLOWED,
};
pub use oauth::{OAuthError, OAuthRequest, PollPolicy, PROVIDERS};
pub use pkce::{PkceChallenge, PkceConfig, PkceError, PkceToken};
pub use secrets::{
    system_secrets, Keychain, MemorySecrets, PrivateFiles, SecretBackend, SecretTokenStore,
    WithFallback,
};
pub use session::Verification;
pub use tokens::{MemoryTokenStore, TokenStore};
pub use types::{
    AccountSummary, AiTransformRequest, AiTransformResponse, LoginResponse, MeResponse,
    OAuthInitiateResponse, OAuthPollOutcome, OAuthPollResult, Profile, RefreshResponse, TokenPair,
    User,
};
