// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The sign-in window's account calls, behind a trait each app implements
//! (with the public account core, [`CoreAccount`], or its own client).
//!
//! The window sends `LoginState.login-email(email, password)` and
//! `LoginState.login-oauth(provider)`; the host runs the matching call on a
//! worker thread, tagged with an [`Attempts`] number so that an answer that
//! arrives after « Annuler » or after a newer attempt is dropped.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::i18n::tr;

/// The OAuth providers the window offers.
pub const PROVIDERS: [&str; 3] = ["google", "github", "apple"];

/// Why a sign-in did not end signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInError {
    /// The gateway refused the credentials (its message).
    Rejected(String),
    /// Sign-up: this e-mail already has an account (the host signs in instead).
    Exists,
    /// The gateway could not be reached.
    Network(String),
    /// The user cancelled (no message to show).
    Cancelled,
    /// Waiting for the browser took too long.
    Timeout,
    /// The browser could not be opened.
    Browser(String),
    UnknownProvider,
    /// Anything else (its text).
    Other(String),
}

impl SignInError {
    /// The status line under the form ("" for a cancellation).
    pub fn message(&self) -> String {
        match self {
            SignInError::Rejected(m) | SignInError::Other(m) => m.clone(),
            SignInError::Exists => tr!("Cette adresse e-mail a déjà un compte."),
            SignInError::Network(m) => tr!("Serveur injoignable : {}", m),
            SignInError::Cancelled => String::new(),
            SignInError::Timeout => tr!("Délai d’autorisation dépassé. Réessayez."),
            SignInError::Browser(m) => tr!("Impossible d’ouvrir le navigateur : {}", m),
            SignInError::UnknownProvider => tr!("Fournisseur de connexion inconnu."),
        }
    }
}

/// The account calls of the sign-in window. Blocking: the host calls them on
/// a worker thread. Both answer the signed-in e-mail.
pub trait AccountPort: Send + Sync {
    fn sign_in_email(&self, email: &str, password: &str) -> Result<String, SignInError>;

    /// « Créer le compte » (e-mail + password): a new account, signed in at
    /// once, with the consent given by [`AccountPort::set_marketing_consent`].
    /// A port without sign-up says so.
    fn sign_up_email(&self, _email: &str, _password: &str) -> Result<String, SignInError> {
        Err(SignInError::Other(tr!(
            "Créez votre compte avec Google, GitHub ou Apple."
        )))
    }

    /// Browser sign-in: `cancelled` is polled while waiting, `on_waiting` runs
    /// once the browser is open (the window then offers « Annuler »).
    fn sign_in_oauth(
        &self,
        provider: &str,
        cancelled: &(dyn Fn() -> bool + Sync),
        on_waiting: &(dyn Fn() + Sync),
    ) -> Result<String, SignInError>;

    /// The separate marketing consent of the account step (unticked unless
    /// the user ticked it), given before each sign-in. The port sends it with
    /// the sign-in (a new account) or to the account afterwards.
    fn set_marketing_consent(&self, _consent: bool) {}
}

/// Sign-in attempts: each one gets a number; « Annuler » and a newer attempt
/// make the older ones stale.
#[derive(Debug, Default)]
pub struct Attempts(AtomicU64);

impl Attempts {
    pub const fn new() -> Self {
        Attempts(AtomicU64::new(0))
    }

    /// A new attempt; earlier ones become stale.
    pub fn begin(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// « Annuler »: every running attempt becomes stale.
    pub fn cancel(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether `attempt` is still the one the window waits for.
    pub fn is_current(&self, attempt: u64) -> bool {
        self.0.load(Ordering::SeqCst) == attempt
    }
}

/// The form can be sent: both fields filled.
pub fn form_ready(email: &str, password: &str) -> bool {
    !email.trim().is_empty() && !password.is_empty()
}

#[cfg(feature = "account-core")]
pub use core_account::CoreAccount;

#[cfg(feature = "account-core")]
mod core_account {
    use munrel_account_core::{Account, AuthError, LoginRequest, OAuthError};

    use super::{AccountPort, SignInError};

    /// Opens a URL in the browser.
    type OpenUrl = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

    /// [`AccountPort`] over the public account core, blocking on `runtime`.
    pub struct CoreAccount {
        account: Account,
        runtime: tokio::runtime::Handle,
        /// Recorded only if the browser sign-in creates the account.
        pub marketing_consent: Option<bool>,
        /// Opens the consent page (the app checks the URL first).
        open: OpenUrl,
    }

    impl CoreAccount {
        pub fn new(
            account: Account,
            runtime: tokio::runtime::Handle,
            open: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
        ) -> Self {
            CoreAccount {
                account,
                runtime,
                marketing_consent: None,
                open: Box::new(open),
            }
        }
    }

    fn auth_error(e: AuthError) -> SignInError {
        match e {
            AuthError::Network(e) => SignInError::Network(e.to_string()),
            AuthError::Api { status: 409, .. } => SignInError::Exists,
            AuthError::Api { message, .. } => SignInError::Rejected(message),
            AuthError::UnknownProvider(_) => SignInError::UnknownProvider,
            other => SignInError::Other(other.to_string()),
        }
    }

    impl AccountPort for CoreAccount {
        fn sign_in_email(&self, email: &str, password: &str) -> Result<String, SignInError> {
            let request = LoginRequest {
                email: email.trim().to_string(),
                password: password.to_string(),
                app_version: None,
                os_name: Some(std::env::consts::OS.to_string()),
            };
            self.runtime
                .block_on(self.account.sign_in_email(&request))
                .map(|profile| profile.email)
                .map_err(auth_error)
        }

        fn sign_up_email(&self, email: &str, password: &str) -> Result<String, SignInError> {
            let consent = self.marketing_consent.unwrap_or(false);
            self.runtime
                .block_on(self.account.register(email.trim(), password, None, consent))
                .map(|profile| profile.email)
                .map_err(auth_error)
        }

        fn sign_in_oauth(
            &self,
            provider: &str,
            cancelled: &(dyn Fn() -> bool + Sync),
            on_waiting: &(dyn Fn() + Sync),
        ) -> Result<String, SignInError> {
            let open = |url: &str| (self.open)(url);
            let result = self.runtime.block_on(self.account.sign_in_oauth(
                provider,
                self.marketing_consent,
                open,
                cancelled,
                on_waiting,
            ));
            result.map(|profile| profile.email).map_err(|e| match e {
                OAuthError::UnknownProvider => SignInError::UnknownProvider,
                OAuthError::Cancelled => SignInError::Cancelled,
                OAuthError::Timeout => SignInError::Timeout,
                OAuthError::Browser(m) => SignInError::Browser(m),
                OAuthError::Auth(e) => auth_error(e),
                other => SignInError::Other(other.to_string()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_attempt_or_a_cancel_makes_older_answers_stale() {
        let attempts = Attempts::new();
        let first = attempts.begin();
        assert!(attempts.is_current(first));
        let second = attempts.begin();
        assert!(!attempts.is_current(first));
        assert!(attempts.is_current(second));
        attempts.cancel();
        assert!(!attempts.is_current(second));
    }

    #[test]
    fn the_form_needs_both_fields() {
        assert!(form_ready("a@b.c", "pw"));
        assert!(!form_ready(" ", "pw"));
        assert!(!form_ready("a@b.c", ""));
    }

    #[test]
    fn a_cancellation_shows_nothing() {
        assert_eq!(SignInError::Cancelled.message(), "");
        assert_eq!(
            SignInError::Rejected("Mot de passe incorrect".into()).message(),
            "Mot de passe incorrect"
        );
        assert!(SignInError::Network("dns".into()).message().contains("dns"));
    }

    struct Fake;

    impl AccountPort for Fake {
        fn sign_in_email(&self, email: &str, password: &str) -> Result<String, SignInError> {
            if password == "right" {
                Ok(email.to_string())
            } else {
                Err(SignInError::Rejected("wrong".into()))
            }
        }

        fn sign_in_oauth(
            &self,
            provider: &str,
            cancelled: &(dyn Fn() -> bool + Sync),
            on_waiting: &(dyn Fn() + Sync),
        ) -> Result<String, SignInError> {
            if !PROVIDERS.contains(&provider) {
                return Err(SignInError::UnknownProvider);
            }
            on_waiting();
            if cancelled() {
                Err(SignInError::Cancelled)
            } else {
                Ok(format!("{provider}@example.com"))
            }
        }
    }

    #[test]
    fn the_trait_answers_the_signed_in_email() {
        let port: &dyn AccountPort = &Fake;
        assert_eq!(port.sign_in_email("a@b.c", "right"), Ok("a@b.c".into()));
        assert_eq!(
            port.sign_in_email("a@b.c", "nope"),
            Err(SignInError::Rejected("wrong".into()))
        );
        let waited = std::sync::atomic::AtomicBool::new(false);
        let on_waiting = || waited.store(true, Ordering::SeqCst);
        assert_eq!(
            port.sign_in_oauth("github", &|| false, &on_waiting),
            Ok("github@example.com".into())
        );
        assert!(waited.load(Ordering::SeqCst));
        assert_eq!(
            port.sign_in_oauth("github", &|| true, &|| {}),
            Err(SignInError::Cancelled)
        );
        assert_eq!(
            port.sign_in_oauth("myspace", &|| false, &|| {}),
            Err(SignInError::UnknownProvider)
        );
    }
}
