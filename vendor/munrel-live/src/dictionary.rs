// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The user's word replacements as a [`TextFilter`].
//!
//! The rules are read from the rules file when the filter is built (once per
//! take), so an edit applies to the next take. Only GLOBAL rules apply:
//! application / activity scopes need the active-window context, which this
//! crate does not read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::Deserialize;

use crate::text::TextFilter;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
struct Rule {
    source_pattern: String,
    replacement: String,
    #[serde(default = "default_true")]
    is_enabled: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default = "default_true")]
    whole_word: bool,
    #[serde(default)]
    display_order: usize,
    /// `global` (default) | `application` | `activity`.
    #[serde(default)]
    scope: Option<String>,
}

/// The default location of the rules file, under the data directory.
pub fn default_path() -> PathBuf {
    munrel_paths::data_path("echo/word_replacements.json")
}

/// The enabled global rules of `path`, compiled. `None` when there are none
/// (or the file is missing / unreadable).
pub fn filter_from(path: &Path) -> Option<TextFilter> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut rules: Vec<Rule> = serde_json::from_str(&content)
        .map_err(|e| tracing::warn!(error = %e, "word replacements unreadable"))
        .ok()?;
    rules.retain(|r| r.is_enabled && r.scope.as_deref().is_none_or(|s| s == "global"));
    rules.sort_by_key(|r| r.display_order);
    let compiled: Vec<(Regex, String)> = rules
        .iter()
        .filter(|r| {
            let t = r.source_pattern.trim();
            !t.is_empty() && !t.chars().all(|c| c == '*')
        })
        .filter_map(|r| build_regex(r).map(|re| (re, r.replacement.clone())))
        .collect();
    if compiled.is_empty() {
        return None;
    }
    // Replacements apply to the kept text only, not to previews.
    Some(Arc::new(move |text: &str, is_final: bool| {
        if is_final {
            apply(&compiled, text)
        } else {
            text.to_owned()
        }
    }))
}

/// [`filter_from`] on [`default_path`].
pub fn user_filter() -> Option<TextFilter> {
    filter_from(&default_path())
}

fn apply(rules: &[(Regex, String)], text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = text.to_owned();
    let mut removed = false;
    for (regex, replacement) in rules {
        // NoExpand: the target is literal text, never a `$1` template.
        let next = regex
            .replace_all(&result, regex::NoExpand(replacement.as_str()))
            .to_string();
        removed |= replacement.is_empty() && next != result;
        result = next;
    }
    if removed {
        result = tidy_after_deletion(&result);
    }
    result
}

fn build_regex(rule: &Rule) -> Option<Regex> {
    let pattern = rule.source_pattern.trim();
    if pattern.is_empty() {
        return None;
    }
    let body = pattern
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    let full = if rule.whole_word && !pattern.contains('*') {
        let prefix = if pattern
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            r"\b"
        } else {
            ""
        };
        let suffix = if pattern
            .chars()
            .last()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            r"\b"
        } else {
            ""
        };
        format!("{prefix}{body}{suffix}")
    } else {
        body
    };
    regex::RegexBuilder::new(&full)
        .case_insensitive(!rule.case_sensitive)
        .build()
        .ok()
}

static SPACE_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]{2,}").expect("static regex"));
static SPACE_BEFORE_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+([,.])").expect("static regex"));
static LINE_EDGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]+|[ \t]+$").expect("static regex"));

fn tidy_after_deletion(text: &str) -> String {
    let collapsed = SPACE_RUN.replace_all(text, " ");
    let tightened = SPACE_BEFORE_PUNCT.replace_all(&collapsed, "$1");
    LINE_EDGE.replace_all(&tightened, "").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(json: &str) -> TextFilter {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("word_replacements.json");
        std::fs::write(&path, json).unwrap();
        filter_from(&path).expect("rules")
    }

    #[test]
    fn global_rules_apply_to_final_text_only() {
        let f = filter(
            r#"[{"source_pattern":"maquete","replacement":"maquette"},
                {"source_pattern":"euh","replacement":""},
                {"source_pattern":"Slack","replacement":"Teams","scope":"application","scope_value":"Mail"}]"#,
        );
        assert_eq!(f("la Maquete euh , Slack", true), "la maquette, Slack");
        assert_eq!(f("la maquete", false), "la maquete");
    }

    #[test]
    fn multi_word_and_punctuation_rules_match() {
        let f = filter(
            r#"[{"source_pattern":"uploads des produits","replacement":"product uploads"},
                {"source_pattern":"C++","replacement":"Rust"},
                {"source_pattern":"VapShop,","replacement":"VapeShop,"}]"#,
        );
        assert_eq!(
            f("les uploads des produits et C++ sur VapShop, ok", true),
            "les product uploads et Rust sur VapeShop, ok"
        );
    }

    #[test]
    fn a_missing_or_empty_file_gives_no_filter() {
        assert!(filter_from(Path::new("/nonexistent/word_replacements.json")).is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.json");
        std::fs::write(&path, "[]").unwrap();
        assert!(filter_from(&path).is_none());
    }
}
