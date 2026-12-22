// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! « Toujours corriger »: a global, learned word replacement appended to
//! `capture/word_replacements.json` (scope global, origin learned).
//!
//! Réglages › Dictionnaire: list / add / update / toggle / delete over the
//! same file ([`list_in`] …). Every write re-reads the file, edits the JSON
//! values in place (fields this crate does not know are kept) and replaces
//! the file atomically; `display_order` is renumbered after a deletion.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::{err, Result};

/// The user's dictionary file (`echo/word_replacements.json`).
pub fn default_path() -> PathBuf {
    munrel_paths::data_path("echo/word_replacements.json")
}

/// The scopes a rule may have (`ReplacementScope`, snake_case).
pub const SCOPES: [&str; 3] = ["global", "application", "activity"];

/// One rule as Réglages shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub id: String,
    pub source_pattern: String,
    pub replacement: String,
    pub is_enabled: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub display_order: usize,
    /// `global` | `application` | `activity`.
    pub scope: String,
    /// The application name or the activity id ("" for global).
    pub scope_value: String,
    /// `manual` | `learned`.
    pub origin: String,
}

/// What the add / edit modal sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub source_pattern: String,
    pub replacement: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub scope: String,
    pub scope_value: String,
}

impl Draft {
    /// The checks: a non-empty source that is not only jokers, a known
    /// scope, a value for a scoped rule. Returns the trimmed draft.
    fn checked(&self) -> Result<Draft> {
        let source = self.source_pattern.trim();
        if source.is_empty() || source.chars().all(|c| c == '*') {
            return err("empty_source");
        }
        let scope = match self.scope.trim() {
            "" => "global",
            s if SCOPES.contains(&s) => s,
            _ => return err("unknown_scope"),
        };
        let value = if scope == "global" {
            ""
        } else {
            self.scope_value.trim()
        };
        if scope != "global" && value.is_empty() {
            return err("missing_scope_value");
        }
        Ok(Draft {
            source_pattern: source.to_string(),
            replacement: self.replacement.clone(),
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            scope: scope.to_string(),
            scope_value: value.to_string(),
        })
    }
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn flag(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn to_replacement(v: &Value, index: usize) -> Replacement {
    let scope = text(v, "scope");
    Replacement {
        id: text(v, "id"),
        source_pattern: text(v, "source_pattern"),
        replacement: text(v, "replacement"),
        is_enabled: flag(v, "is_enabled", true),
        case_sensitive: flag(v, "case_sensitive", false),
        whole_word: flag(v, "whole_word", true),
        display_order: v
            .get("display_order")
            .and_then(Value::as_u64)
            .map_or(index, |n| n as usize),
        scope: if scope.is_empty() {
            "global".into()
        } else {
            scope
        },
        scope_value: text(v, "scope_value"),
        origin: {
            let o = text(v, "origin");
            if o.is_empty() {
                "manual".into()
            } else {
                o
            }
        },
    }
}

fn read_rules(path: &Path) -> Result<Vec<Value>> {
    match fs::read_to_string(path) {
        Ok(content) if content.trim().is_empty() => Ok(Vec::new()),
        Ok(content) => Ok(serde_json::from_str(&content)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_rules(path: &Path, rules: &[Value]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.munrel-tmp");
    fs::write(&tmp, serde_json::to_string_pretty(rules)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn write_draft(rule: &mut Value, draft: &Draft) {
    rule["source_pattern"] = json!(draft.source_pattern);
    rule["replacement"] = json!(draft.replacement);
    rule["case_sensitive"] = json!(draft.case_sensitive);
    rule["whole_word"] = json!(draft.whole_word);
    rule["scope"] = json!(draft.scope);
    match draft.scope.as_str() {
        "global" => {
            if let Some(map) = rule.as_object_mut() {
                map.remove("scope_value");
            }
        }
        _ => rule["scope_value"] = json!(draft.scope_value),
    }
}

/// Every rule of `path`, in display order (a missing file = none).
pub fn list_in(path: &Path) -> Result<Vec<Replacement>> {
    let mut rules: Vec<Replacement> = read_rules(path)?
        .iter()
        .enumerate()
        .map(|(i, v)| to_replacement(v, i))
        .collect();
    rules.sort_by_key(|r| r.display_order);
    Ok(rules)
}

/// Appends a manual rule; returns it.
pub fn add_in(path: &Path, draft: &Draft) -> Result<Replacement> {
    let draft = draft.checked()?;
    let mut rules = read_rules(path)?;
    let mut rule = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "is_enabled": true,
        "display_order": rules.len(),
        "origin": "manual",
    });
    write_draft(&mut rule, &draft);
    let out = to_replacement(&rule, rules.len());
    rules.push(rule);
    write_rules(path, &rules)?;
    Ok(out)
}

fn position(rules: &[Value], id: &str) -> Result<usize> {
    rules
        .iter()
        .position(|r| r.get("id").and_then(Value::as_str) == Some(id))
        .ok_or_else(|| crate::Error("not_found".into()))
}

/// Edits a rule: enabled state, order and
/// origin are kept.
pub fn update_in(path: &Path, id: &str, draft: &Draft) -> Result<()> {
    let draft = draft.checked()?;
    let mut rules = read_rules(path)?;
    let at = position(&rules, id)?;
    write_draft(&mut rules[at], &draft);
    write_rules(path, &rules)
}

/// Switches a rule on or off.
pub fn toggle_in(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut rules = read_rules(path)?;
    let at = position(&rules, id)?;
    rules[at]["is_enabled"] = json!(enabled);
    write_rules(path, &rules)
}

/// Removes a rule and renumbers `display_order`.
pub fn delete_in(path: &Path, id: &str) -> Result<()> {
    let mut rules = read_rules(path)?;
    let at = position(&rules, id)?;
    rules.remove(at);
    for (i, rule) in rules.iter_mut().enumerate() {
        rule["display_order"] = json!(i);
    }
    write_rules(path, &rules)
}

/// Appends the rules of `source` that `target` does not have (same pattern and
/// scope: the target's rule wins). Returns how many were added.
pub(crate) fn merge_in(source: &Path, target: &Path) -> Result<usize> {
    let key = |v: &Value| {
        (
            text(v, "source_pattern").to_lowercase(),
            to_replacement(v, 0).scope,
            text(v, "scope_value"),
        )
    };
    let mut rules = read_rules(target)?;
    let before = rules.len();
    for mut rule in read_rules(source)? {
        if rules.iter().any(|r| key(r) == key(&rule)) {
            continue;
        }
        rule["display_order"] = json!(rules.len());
        rules.push(rule);
    }
    let added = rules.len() - before;
    if added > 0 {
        write_rules(target, &rules)?;
    }
    Ok(added)
}

/// [`list_in`] on the user's file.
pub fn list() -> Result<Vec<Replacement>> {
    list_in(&default_path())
}

/// [`add_in`] on the user's file.
pub fn add(draft: &Draft) -> Result<Replacement> {
    add_in(&default_path(), draft)
}

/// [`update_in`] on the user's file.
pub fn update(id: &str, draft: &Draft) -> Result<()> {
    update_in(&default_path(), id, draft)
}

/// [`toggle_in`] on the user's file.
pub fn toggle(id: &str, enabled: bool) -> Result<()> {
    toggle_in(&default_path(), id, enabled)
}

/// [`delete_in`] on the user's file.
pub fn delete(id: &str) -> Result<()> {
    delete_in(&default_path(), id)
}

/// Adds the rule to the user's dictionary file; `false` when the same rule
/// already exists.
pub fn add_always(source: &str, replacement: &str) -> Result<bool> {
    add_always_in(&default_path(), source, replacement)
}

pub fn add_always_in(path: &Path, source: &str, replacement: &str) -> Result<bool> {
    const EDGE_PUNCT: &[char] = &[
        ',', '.', ';', ':', '!', '?', '…', '"', '\'', '’', '`', '(', ')', '[', ']', '{', '}', '«',
        '»', '“', '”',
    ];
    let source = source.trim().trim_matches(EDGE_PUNCT).trim();
    let replacement = replacement.trim();
    if source.is_empty() || source == replacement {
        return err("Correction must change a non-empty term");
    }
    let mut rules = read_rules(path)?;
    let same = |r: &Value| {
        r.get("source_pattern").and_then(Value::as_str) == Some(source)
            && r.get("replacement").and_then(Value::as_str) == Some(replacement)
    };
    if rules.iter().any(same) {
        return Ok(false);
    }
    // A capitalisation-only fix must match case-sensitively.
    let case_only = !replacement.is_empty() && source.to_lowercase() == replacement.to_lowercase();
    rules.push(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "source_pattern": source,
        "replacement": replacement,
        "is_enabled": true,
        "case_sensitive": case_only,
        "whole_word": true,
        "display_order": rules.len(),
        "scope": "global",
        "origin": "learned",
    }));
    write_rules(path, &rules)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("word_replacements.json");
        assert!(add_always_in(&path, "maquete", "maquette").unwrap());
        assert!(!add_always_in(&path, "maquete", "maquette").unwrap());
        let rules: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["origin"], "learned");
    }

    #[test]
    fn strips_trailing_punctuation_from_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("word_replacements.json");
        assert!(add_always_in(&path, "VapShop,", "VapeShop").unwrap());
        let rules: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rules[0]["source_pattern"], "VapShop");
        assert_eq!(rules[0]["replacement"], "VapeShop");
    }

    fn draft(source: &str, replacement: &str, scope: &str, value: &str) -> Draft {
        Draft {
            source_pattern: source.into(),
            replacement: replacement.into(),
            case_sensitive: false,
            whole_word: true,
            scope: scope.into(),
            scope_value: value.into(),
        }
    }

    #[test]
    fn crud_round_trip_keeps_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("word_replacements.json");
        fs::write(
            &path,
            r#"[{"id":"old","source_pattern":"euh","replacement":"","extra":42}]"#,
        )
        .unwrap();
        let added = add_in(
            &path,
            &draft(" maquete ", "maquette", "application", "Mail"),
        )
        .unwrap();
        assert_eq!(added.source_pattern, "maquete");
        assert_eq!(added.scope_value, "Mail");
        update_in(
            &path,
            &added.id,
            &draft("maquete", "maquette", "global", "ignored"),
        )
        .unwrap();
        toggle_in(&path, "old", false).unwrap();
        let rules = list_in(&path).unwrap();
        assert_eq!(rules.len(), 2);
        assert!(!rules[0].is_enabled);
        assert_eq!(rules[1].scope, "global");
        assert_eq!(rules[1].scope_value, "");
        delete_in(&path, "old").unwrap();
        let raw: Vec<Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[0]["display_order"], 0);
        assert!(raw[0].get("scope_value").is_none());
    }

    #[test]
    fn refuses_bad_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.json");
        assert_eq!(
            add_in(&path, &draft("**", "x", "global", ""))
                .unwrap_err()
                .0,
            "empty_source"
        );
        assert_eq!(
            add_in(&path, &draft("a", "x", "application", " "))
                .unwrap_err()
                .0,
            "missing_scope_value"
        );
        assert_eq!(
            add_in(&path, &draft("a", "x", "planet", "")).unwrap_err().0,
            "unknown_scope"
        );
        assert_eq!(toggle_in(&path, "nope", true).unwrap_err().0, "not_found");
    }
}
