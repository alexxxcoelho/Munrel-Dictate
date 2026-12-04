// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The text filters every rendering goes through.
//!
//! Filters applied to every rendering. The host's word filter is one hook
//! ([`TextFilter`]); the shape-based artifact cleanup is in [`crate::artifacts`].

use std::sync::Arc;

/// Host word filter: `(text, is_final) -> text`. `is_final` is true for the
/// text that is kept (word replacements apply to final text only).
pub type TextFilter = Arc<dyn Fn(&str, bool) -> String + Send + Sync>;

/// A FINAL rendering: artifacts stripped, host filters applied, trimmed.
pub fn filter_rendering(raw: &str, filter: Option<&TextFilter>) -> String {
    let cleaned = crate::artifacts::clean_whisper_artifacts(raw);
    let filtered = match filter {
        Some(filter) => filter(&cleaned, true),
        None => cleaned,
    };
    filtered.trim().to_owned()
}

/// A live preview: host filters only (no artifact pass on revisable text).
pub fn filter_preview(raw: &str, filter: Option<&TextFilter>) -> String {
    match filter {
        Some(filter) => filter(raw, false),
        None => raw.to_owned(),
    }
}

/// Committed + provisional halves as one display string.
pub fn join_halves(committed: &str, provisional: &str) -> String {
    match (committed.trim(), provisional.trim()) {
        ("", p) => p.to_owned(),
        (c, "") => c.to_owned(),
        (c, p) => format!("{c} {p}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_join_without_stray_spaces() {
        assert_eq!(join_halves("Bonjour", "à tous"), "Bonjour à tous");
        assert_eq!(join_halves("", " à tous "), "à tous");
        assert_eq!(join_halves("Bonjour ", ""), "Bonjour");
    }

    #[test]
    fn the_host_filter_runs_on_final_text() {
        let upper: TextFilter = Arc::new(|text: &str, is_final: bool| {
            if is_final {
                text.to_uppercase()
            } else {
                text.to_owned()
            }
        });
        assert_eq!(filter_rendering(" bonjour ", Some(&upper)), "BONJOUR");
        assert_eq!(filter_preview("bonjour", Some(&upper)), "bonjour");
        assert_eq!(filter_rendering(" bonjour ", None), "bonjour");
    }
}
