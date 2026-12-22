// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Whitelisted web destinations (`/go/*`) and return URL helpers (`munrel-dictate://`).
//!
//! Apps never assemble billing or recharge paths from untrusted strings: only
//! the four destinations in [`GoDestination`] are allowed.

use crate::types::AccountSummary;

/// Default public web origin for Munrel account pages.
pub const DEFAULT_WEB_ORIGIN: &str = "https://munrel.com";

/// Default custom URL scheme used by Munrel Dictate for return deep-links.
pub const DICTATE_SCHEME: &str = "munrel-dictate";

/// Whitelisted `/go/<slug>` web destinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoDestination {
    Account,
    Recharge,
    Billing,
    Upgrade,
}

impl GoDestination {
    pub const fn as_slug(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Recharge => "recharge",
            Self::Billing => "billing",
            Self::Upgrade => "upgrade",
        }
    }

    pub fn parse_slug(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "account" => Some(Self::Account),
            "recharge" => Some(Self::Recharge),
            "billing" => Some(Self::Billing),
            "upgrade" => Some(Self::Upgrade),
            _ => None,
        }
    }
}

/// Calling app identifier passed as `?app=...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoApp {
    Dictate,
    Munrel,
}

impl GoApp {
    pub const fn as_param(self) -> &'static str {
        match self {
            Self::Dictate => "dictate",
            Self::Munrel => "munrel",
        }
    }
}

/// Normalize a web origin to `https://` or loopback `http://`. Any other
/// scheme or malformed input falls back to [`DEFAULT_WEB_ORIGIN`].
pub fn normalize_web_origin(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_WEB_ORIGIN.to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return trimmed.to_owned();
    }
    if let Some(rest) = lower.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or_default();
        let host = host.split(':').next().unwrap_or_default();
        if matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1") {
            return trimmed.to_owned();
        }
    }
    DEFAULT_WEB_ORIGIN.to_owned()
}

/// Build a whitelisted `<origin>/go/<destination>?app=<app>` URL.
pub fn go_url(web_origin: &str, destination: GoDestination, app: GoApp) -> String {
    let origin = normalize_web_origin(web_origin);
    format!(
        "{origin}/go/{}?app={}",
        destination.as_slug(),
        app.as_param()
    )
}

/// Whether Wallet recharge / purchase links may be shown on this platform.
/// On iOS, using an existing balance or subscription is allowed, while top-up
/// and purchase buttons are suppressed.
pub const fn recharge_allowed_on_platform(is_ios: bool) -> bool {
    !is_ios
}

/// Compile-time check for the current build target.
pub const RECHARGE_ALLOWED: bool = recharge_allowed_on_platform(cfg!(target_os = "ios"));

/// Platform-guarded version of [`go_url`]. Returns `None` for
/// [`GoDestination::Recharge`] when `is_ios` is `true`.
pub fn go_url_for_platform(
    web_origin: &str,
    destination: GoDestination,
    app: GoApp,
    is_ios: bool,
) -> Option<String> {
    if destination == GoDestination::Recharge && !recharge_allowed_on_platform(is_ios) {
        return None;
    }
    Some(go_url(web_origin, destination, app))
}

/// Parsed deep-link return action for `munrel-dictate://`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnAction {
    /// Browser returned from account, billing, recharge, or upgrade flow:
    /// refresh [`AccountSummary`].
    RefreshAccount { source: Option<String> },
    /// Browser returned from an OAuth PKCE authorization callback.
    OAuthCallback { provider: String, url: String },
}

/// Parse a `munrel-dictate://` URL into a typed [`ReturnAction`].
pub fn parse_return_url(raw_url: &str) -> Option<ReturnAction> {
    let trimmed = raw_url.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case(DICTATE_SCHEME) {
        return None;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = parsed.path().trim_matches('/').to_ascii_lowercase();
    match (host.as_str(), path.as_str()) {
        ("account" | "billing" | "recharge" | "upgrade", "" | "done" | "refresh") => {
            Some(ReturnAction::RefreshAccount { source: Some(host) })
        }
        ("oauth", sub) if sub.starts_with("chatgpt") => Some(ReturnAction::OAuthCallback {
            provider: "chatgpt".to_owned(),
            url: trimmed.to_owned(),
        }),
        ("auth", "callback") => Some(ReturnAction::OAuthCallback {
            provider: "chatgpt".to_owned(),
            url: trimmed.to_owned(),
        }),
        _ => None,
    }
}

/// Credits as shown on screen: whole numbers grouped by thousands (`6 278`),
/// one decimal below 10 so a small balance does not read as empty (`4.4`).
pub fn format_credits(credits: f64) -> String {
    let safe = if credits.is_finite() {
        credits.max(0.0)
    } else {
        0.0
    };
    if safe < 9.95 {
        let small = format!("{safe:.1}");
        return small.strip_suffix(".0").unwrap_or(&small).to_owned();
    }
    let digits = format!("{safe:.0}");
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push('\u{00A0}');
        }
        grouped.push(digit);
    }
    grouped
}

/// Whether an [`AccountSummary`] can currently satisfy managed AI calls.
pub fn has_managed_ai_access(summary: &AccountSummary) -> bool {
    summary.includes_managed_ai || summary.balance_credits > 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_whitelisted_go_urls() {
        assert_eq!(
            go_url(
                "https://munrel.com/",
                GoDestination::Upgrade,
                GoApp::Dictate
            ),
            "https://munrel.com/go/upgrade?app=dictate"
        );
        assert_eq!(
            go_url(
                "http://localhost:3000/",
                GoDestination::Account,
                GoApp::Dictate
            ),
            "http://localhost:3000/go/account?app=dictate"
        );
        assert_eq!(
            go_url(
                "https://app.munrel.com",
                GoDestination::Billing,
                GoApp::Munrel
            ),
            "https://app.munrel.com/go/billing?app=munrel"
        );
        assert_eq!(
            go_url(
                "http://evil.example.com",
                GoDestination::Recharge,
                GoApp::Dictate
            ),
            "https://munrel.com/go/recharge?app=dictate"
        );
        assert_eq!(
            GoDestination::parse_slug("recharge"),
            Some(GoDestination::Recharge)
        );
        assert_eq!(GoDestination::parse_slug("admin"), None);
    }

    #[test]
    fn suppresses_recharge_url_on_ios() {
        assert_eq!(
            go_url_for_platform(
                "https://munrel.com",
                GoDestination::Recharge,
                GoApp::Dictate,
                true
            ),
            None
        );
        assert_eq!(
            go_url_for_platform(
                "https://munrel.com",
                GoDestination::Recharge,
                GoApp::Dictate,
                false
            ),
            Some("https://munrel.com/go/recharge?app=dictate".to_owned())
        );
        assert_eq!(
            go_url_for_platform(
                "https://munrel.com",
                GoDestination::Account,
                GoApp::Dictate,
                true
            ),
            Some("https://munrel.com/go/account?app=dictate".to_owned())
        );
        assert!(!recharge_allowed_on_platform(true));
        assert!(recharge_allowed_on_platform(false));
    }

    #[test]
    fn parses_return_deep_links() {
        assert_eq!(
            parse_return_url("munrel-dictate://account/refresh"),
            Some(ReturnAction::RefreshAccount {
                source: Some("account".into()),
            })
        );
        assert_eq!(
            parse_return_url("munrel-dictate://billing/done"),
            Some(ReturnAction::RefreshAccount {
                source: Some("billing".into()),
            })
        );
        assert_eq!(
            parse_return_url("munrel-dictate://recharge"),
            Some(ReturnAction::RefreshAccount {
                source: Some("recharge".into()),
            })
        );
        assert_eq!(
            parse_return_url("munrel-dictate://oauth/chatgpt/callback?code=abc&state=xyz"),
            Some(ReturnAction::OAuthCallback {
                provider: "chatgpt".into(),
                url: "munrel-dictate://oauth/chatgpt/callback?code=abc&state=xyz".into(),
            })
        );
        assert_eq!(parse_return_url("https://munrel.com/go/account"), None);
        assert_eq!(parse_return_url("munrel-dictate://unknown/action"), None);
    }

    #[test]
    fn preserves_fractional_credits() {
        assert_eq!(format_credits(0.0), "0");
        assert_eq!(format_credits(1.5), "1.5");
        assert_eq!(format_credits(4.375), "4.4");
        assert_eq!(format_credits(9.99), "10");
        assert_eq!(format_credits(12.3456), "12");
        assert_eq!(format_credits(6277.9829), "6\u{00A0}278");
        assert_eq!(format_credits(-1.0), "0");
        assert_eq!(format_credits(f64::NAN), "0");
    }

    #[test]
    fn managed_ai_access_checks_inclusion_or_positive_balance() {
        let mut s = AccountSummary::default();
        assert!(!has_managed_ai_access(&s));
        s.balance_credits = 0.005;
        assert!(has_managed_ai_access(&s));
        s.balance_credits = 0.0;
        s.includes_managed_ai = true;
        assert!(has_managed_ai_access(&s));
    }
}
