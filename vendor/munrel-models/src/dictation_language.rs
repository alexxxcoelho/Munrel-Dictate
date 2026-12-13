// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Dictation language of a speech model: the option list the UI offers and
//! the negotiation against what a catalog row declares.
//!
//! * [`DICTATION_LANGUAGES`] — the option list, in display order (`auto`
//!   first, then by usage). Hosts can filter it per model with
//!   [`language_options`].
//! * [`declared_languages`] / [`negotiate`] — pick the language to use with a
//!   model from what its catalog row declares, the configured language and
//!   the interface language.
//!
//! Pure: no I/O. A host reads the catalog row and its two language settings
//! (the dictation language and the interface language) itself.

use crate::CatalogRow;

/// `(code, label)` of every dictation language, in the schema's order
/// (`auto` first, then by usage).
pub const DICTATION_LANGUAGES: &[(&str, &str)] = &[
    ("auto", "Auto-detect"),
    ("en", "English"),
    ("fr", "French"),
    ("es", "Spanish"),
    ("de", "German"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("nl", "Dutch"),
    ("pl", "Polish"),
    ("ru", "Russian"),
    ("zh", "Chinese"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("ar", "Arabic"),
    ("el", "Greek"),
    ("vi", "Vietnamese"),
];

/// Why [`negotiate`] changed the configured language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageChange {
    /// The configured language is not supported, the interface language is.
    UiLanguage,
    /// Neither is supported; the model declares `auto`.
    AutoDetect,
    /// Neither is supported and no `auto`: the (first) language it does.
    OnlyOption,
}

/// Result of [`negotiate`]; `change` is `None` when the configured value stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    pub language: String,
    pub change: Option<LanguageChange>,
}

/// The languages `row` declares (its `languages` JSON array, `auto` included
/// when listed). `None` = no restriction declared, or malformed JSON (a
/// broken row must never block a recording).
pub fn declared_languages(row: &CatalogRow) -> Option<Vec<String>> {
    parse_declared(row.languages.as_deref()?)
}

/// [`declared_languages`] from the raw catalog string.
pub fn parse_declared(raw: &str) -> Option<Vec<String>> {
    let parsed: Vec<String> = serde_json::from_str(raw).ok()?;
    (!parsed.is_empty()).then_some(parsed)
}

fn supports_auto(languages: &[String]) -> bool {
    let mut non_auto = 0usize;
    for code in languages {
        if code.eq_ignore_ascii_case("auto") {
            return true;
        }
        if !code.trim().is_empty() {
            non_auto += 1;
        }
    }
    non_auto > 1
}

/// The dictation language to use with a model declaring `declared`:
/// 1. `configured` is declared (case-insensitive) → kept, in the list's casing;
/// 2. `configured` is `"auto"` and the model supports more than one language → `"auto"`;
/// 3. else `ui_language` is declared → that;
/// 4. else the model supports auto (`"auto"` or >1 languages) → `"auto"`;
/// 5. else the first non-`auto` entry.
///
/// No declaration → `configured` unchanged.
pub fn negotiate(declared: Option<&[String]>, configured: &str, ui_language: &str) -> Negotiated {
    let Some(languages) = declared.filter(|l| !l.is_empty()) else {
        return Negotiated {
            language: configured.to_string(),
            change: None,
        };
    };
    let find = |code: &str| {
        languages
            .iter()
            .find(|l| l.eq_ignore_ascii_case(code))
            .cloned()
    };
    if let Some(language) = find(configured) {
        return Negotiated {
            language,
            change: None,
        };
    }
    if configured.eq_ignore_ascii_case("auto") && supports_auto(languages) {
        return Negotiated {
            language: "auto".to_string(),
            change: None,
        };
    }
    if let Some(language) = find(ui_language) {
        return Negotiated {
            language,
            change: Some(LanguageChange::UiLanguage),
        };
    }
    if supports_auto(languages) {
        return Negotiated {
            language: "auto".to_string(),
            change: Some(LanguageChange::AutoDetect),
        };
    }
    let language = languages
        .iter()
        .find(|l| !l.eq_ignore_ascii_case("auto"))
        .cloned()
        .unwrap_or_else(|| languages[0].clone());
    Negotiated {
        language,
        change: Some(LanguageChange::OnlyOption),
    }
}

/// The `(code, label)` options to offer for a model declaring `declared`:
/// every [`DICTATION_LANGUAGES`] entry the model declares (in the schema's
/// order), plus `"auto"` whenever the model supports multiple languages, or
/// all of them when it declares nothing. A declared code the table does not
/// know is appended with its code as label.
pub fn language_options(declared: Option<&[String]>) -> Vec<(String, String)> {
    let all = || {
        DICTATION_LANGUAGES
            .iter()
            .map(|(c, l)| (c.to_string(), l.to_string()))
            .collect()
    };
    let Some(languages) = declared.filter(|l| !l.is_empty()) else {
        return all();
    };
    let allow_auto = supports_auto(languages);
    let mut out: Vec<(String, String)> = DICTATION_LANGUAGES
        .iter()
        .filter(|(code, _)| {
            (*code == "auto" && allow_auto)
                || languages.iter().any(|l| l.eq_ignore_ascii_case(code))
        })
        .map(|(c, l)| (c.to_string(), l.to_string()))
        .collect();
    for code in languages {
        if !out.iter().any(|(c, _)| c.eq_ignore_ascii_case(code)) {
            out.push((code.to_lowercase(), code.to_uppercase()));
        }
    }
    if out.is_empty() {
        all()
    } else {
        out
    }
}

/// Label of `code` in [`DICTATION_LANGUAGES`], else the code itself (so a
/// language the table does not list still shows as its raw value).
pub fn language_label(code: &str) -> String {
    DICTATION_LANGUAGES
        .iter()
        .find(|(c, _)| c.eq_ignore_ascii_case(code))
        .map(|(_, l)| l.to_string())
        .unwrap_or_else(|| code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn negotiation_follows_echo_order() {
        assert_eq!(negotiate(None, "fr", "en").language, "fr");
        let fr_en = list(&["fr", "en"]);
        assert_eq!(
            negotiate(Some(&fr_en), "FR", "en"),
            Negotiated {
                language: "fr".into(),
                change: None
            }
        );
        assert_eq!(
            negotiate(Some(&fr_en), "de", "en").change,
            Some(LanguageChange::UiLanguage)
        );
        let with_auto = list(&["auto", "en"]);
        assert_eq!(negotiate(Some(&with_auto), "de", "fr").language, "auto");
        let only = list(&["en"]);
        assert_eq!(
            negotiate(Some(&only), "auto", "fr"),
            Negotiated {
                language: "en".into(),
                change: Some(LanguageChange::OnlyOption)
            }
        );
    }

    #[test]
    fn options_are_filtered_in_schema_order() {
        assert_eq!(language_options(None).len(), DICTATION_LANGUAGES.len());
        let declared = list(&["fr", "en", "auto", "sv"]);
        let codes: Vec<String> = language_options(Some(&declared))
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(codes, ["auto", "en", "fr", "sv"]);
        assert_eq!(parse_declared("not json"), None);
        assert_eq!(parse_declared("[]"), None);
    }

    #[test]
    fn multilingual_models_keep_auto_even_without_explicit_auto_tag() {
        let cohere = list(&["en", "fr", "de", "es"]);
        assert_eq!(
            negotiate(Some(&cohere), "auto", "fr"),
            Negotiated {
                language: "auto".into(),
                change: None
            }
        );
        let codes: Vec<String> = language_options(Some(&cohere))
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        assert_eq!(codes, ["auto", "en", "fr", "es", "de"]);
    }
}
