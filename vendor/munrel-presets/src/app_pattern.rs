// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Application-matching patterns shared by workflow triggers and user modes.
//!
//! Used by presets and by workflow triggers: pure data and regex.

use regex::Regex;
use serde::{Deserialize, Serialize};
use tracing::debug;

/// Pattern match types for application filtering
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AppMatchType {
    /// Exact match (case-insensitive by default)
    Exact,
    /// Contains substring
    Contains,
    /// Regular expression match
    Regex,
    /// Match process name only
    ProcessName,
    /// Match host/domain (exact or subdomain) extracted from a browser URL,
    /// or `domain/path` prefix when a slash is present in the pattern.
    Domain,
    /// Match substring against a browser URL
    Url,
}

impl Default for AppMatchType {
    fn default() -> Self {
        AppMatchType::Contains
    }
}

/// Extract the host (without scheme, credentials, port, or path) from a URL.
pub fn extract_domain(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = match trimmed.split_once("://") {
        Some((_, rest)) => rest,
        None => trimmed,
    };
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next()?.trim_start_matches('[')
    } else {
        host_port.split(':').next()?
    };
    let host = host.trim().trim_end_matches('.');
    (!host.is_empty() && !host.contains(char::is_whitespace)).then_some(host)
}

/// Match `url` against a domain pattern (`linkedin.com` matches `linkedin.com`
/// and `www.linkedin.com`, not `notlinkedin.com`; `github.com/org` also
/// requires the URL path to start with `/org`).
pub fn matches_domain(url: &str, pattern: &str) -> bool {
    let Some(host) = extract_domain(url) else {
        return false;
    };
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let pat_no_scheme = pattern.split_once("://").map_or(pattern, |(_, r)| r);
    let (pat_host_raw, pat_path) = match pat_no_scheme.split_once('/') {
        Some((h, p)) => (h, Some(p.trim_end_matches('/'))),
        None => (pat_no_scheme, None),
    };
    let pat_host = pat_host_raw
        .split(':')
        .next()
        .unwrap_or(pat_host_raw)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if pat_host.is_empty() {
        return false;
    }
    let host_lower = host.to_ascii_lowercase();
    let host_ok = host_lower == pat_host
        || (host_lower.len() > pat_host.len()
            && host_lower.ends_with(&pat_host)
            && host_lower.as_bytes()[host_lower.len() - pat_host.len() - 1] == b'.');
    if !host_ok {
        return false;
    }
    match pat_path.filter(|p| !p.is_empty()) {
        None => true,
        Some(prefix) => {
            let after_scheme = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
            let path = after_scheme
                .split_once('/')
                .map(|(_, p)| p.split(['?', '#']).next().unwrap_or(""))
                .unwrap_or("")
                .to_ascii_lowercase();
            let prefix_lower = prefix.to_ascii_lowercase();
            path == prefix_lower || path.starts_with(&format!("{prefix_lower}/"))
        }
    }
}

/// Application pattern for filtering when mode/snippet is active
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPattern {
    /// Type of matching to use
    #[serde(default)]
    pub match_type: AppMatchType,
    /// The pattern to match against
    pub pattern: String,
    /// Whether matching should be case-sensitive
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub exclude: bool,
}

impl AppPattern {
    /// Check if this pattern matches the given window title and process name
    pub fn matches(&self, window_title: &str, process_name: &str) -> bool {
        self.matches_context(window_title, process_name, None)
    }

    /// Check if this pattern matches the given window title, process name, and optional browser URL
    pub fn matches_context(
        &self,
        window_title: &str,
        process_name: &str,
        browser_url: Option<&str>,
    ) -> bool {
        match self.match_type {
            AppMatchType::Domain => browser_url.is_some_and(|u| matches_domain(u, &self.pattern)),
            AppMatchType::Url => {
                let Some(url) = browser_url else {
                    return false;
                };
                if self.case_sensitive {
                    url.contains(&self.pattern)
                } else {
                    url.to_lowercase().contains(&self.pattern.to_lowercase())
                }
            }
            AppMatchType::ProcessName
            | AppMatchType::Exact
            | AppMatchType::Contains
            | AppMatchType::Regex => {
                let target = match self.match_type {
                    AppMatchType::ProcessName => process_name,
                    _ => window_title,
                };

                let (target, pattern) = if self.case_sensitive {
                    (target.to_string(), self.pattern.clone())
                } else {
                    (target.to_lowercase(), self.pattern.to_lowercase())
                };

                match self.match_type {
                    AppMatchType::Exact => target == pattern,
                    AppMatchType::Contains | AppMatchType::ProcessName => target.contains(&pattern),
                    AppMatchType::Regex => match Regex::new(&self.pattern) {
                        Ok(re) => re.is_match(&target),
                        Err(e) => {
                            debug!("Invalid regex pattern '{}': {}", self.pattern, e);
                            false
                        }
                    },
                    AppMatchType::Domain | AppMatchType::Url => unreachable!(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_extraction_and_matching_handles_subdomains_and_paths() {
        assert_eq!(
            extract_domain("https://www.linkedin.com/feed/"),
            Some("www.linkedin.com")
        );
        assert_eq!(
            extract_domain("http://localhost:3000/chat"),
            Some("localhost")
        );
        assert!(matches_domain(
            "https://www.linkedin.com/feed/",
            "linkedin.com"
        ));
        assert!(matches_domain(
            "https://linkedin.com/in/someone",
            "linkedin.com"
        ));
        assert!(!matches_domain("https://notlinkedin.com/", "linkedin.com"));
        assert!(matches_domain(
            "https://github.com/org/repo/issues",
            "github.com/org"
        ));
        assert!(!matches_domain(
            "https://github.com/other/repo",
            "github.com/org"
        ));
    }

    #[test]
    fn app_pattern_matches_browser_domain_and_url() {
        let domain = AppPattern {
            match_type: AppMatchType::Domain,
            pattern: "linkedin.com".into(),
            case_sensitive: false,
            exclude: false,
        };
        assert!(domain.matches_context(
            "Feed | LinkedIn",
            "Google Chrome",
            Some("https://www.linkedin.com/feed/")
        ));
        assert!(!domain.matches_context("Feed | LinkedIn", "Google Chrome", None));
        assert!(!domain.matches("Feed | LinkedIn", "Google Chrome"));

        let url = AppPattern {
            match_type: AppMatchType::Url,
            pattern: "mail.google.com/mail".into(),
            case_sensitive: false,
            exclude: false,
        };
        assert!(url.matches_context(
            "Inbox",
            "Arc",
            Some("https://mail.google.com/mail/u/0/#inbox")
        ));
    }
}
