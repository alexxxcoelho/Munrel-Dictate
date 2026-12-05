// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Interface language for the text built in Rust, on the same `.po`
//! catalogs as the Slint `@tr` strings.
//!
//! The sources are written in French: French is the default language (no
//! catalog, folder `""`), English is a translation like the others (folder
//! `en_US`: Slint reserves `en` for the default language).
//!
//! One language for the whole process: the app calls [`set_language`] when
//! its interface language changes (and selects the same folder for Slint's
//! bundled translations); every [`Catalogs`] — the app's and this crate's —
//! then answers in it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Catalog folders, in [`Catalogs`] order; index 0 is French (no catalog).
pub const FOLDERS: [&str; 5] = ["", "en_US", "de", "es", "it"];

static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// A stored language value (`fr`, `"fr-CH"`, `en`…) → index in [`FOLDERS`].
/// Unknown or empty values fall back to English.
pub fn language_index(language: &str) -> usize {
    let code = language
        .trim()
        .trim_matches('"')
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match code.as_str() {
        "fr" => 0,
        "de" => 2,
        "es" => 3,
        "it" => 4,
        _ => 1,
    }
}

/// Switches the process to `language`. Returns whether it changed.
pub fn set_language(language: &str) -> bool {
    let idx = language_index(language);
    CURRENT.swap(idx, Ordering::SeqCst) != idx
}

/// The current index in [`FOLDERS`].
pub fn current() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

/// The Slint bundle folder of the current language (`""` = French).
pub fn current_folder() -> &'static str {
    FOLDERS[current()]
}

/// The catalogs of one domain: the `.po` text of `en_US`, `de`, `es`, `it`
/// (the order of [`FOLDERS`] after French), parsed on first use.
pub struct Catalogs {
    sources: [&'static str; 4],
    parsed: OnceLock<Vec<HashMap<String, Vec<String>>>>,
}

impl Catalogs {
    pub const fn new(sources: [&'static str; 4]) -> Self {
        Catalogs {
            sources,
            parsed: OnceLock::new(),
        }
    }

    fn maps(&self) -> &Vec<HashMap<String, Vec<String>>> {
        self.parsed
            .get_or_init(|| self.sources.iter().map(|po| parse_po(po)).collect())
    }

    /// Translations of `msgid` in the current language (None for French or untranslated).
    pub fn lookup(&self, msgid: &str) -> Option<&[String]> {
        self.lookup_in(current(), msgid)
    }

    fn lookup_in(&self, idx: usize, msgid: &str) -> Option<&[String]> {
        if idx == 0 {
            return None;
        }
        let forms = self.maps().get(idx - 1)?.get(msgid)?;
        (!forms.is_empty() && forms.iter().all(|f| !f.is_empty())).then_some(forms.as_slice())
    }

    /// Whether this domain translates `msgid` at all (any language).
    pub fn knows(&self, msgid: &str) -> bool {
        self.maps().iter().any(|m| m.contains_key(msgid))
    }

    /// The translated text with `{}` / `{0}` filled by `args`.
    pub fn translate(&self, msgid: &str, args: &[String]) -> String {
        let text = self.lookup(msgid).map(|f| f[0].as_str()).unwrap_or(msgid);
        format(text, args, None)
    }

    /// Singular or plural form by `n`, `{n}` filled with it.
    pub fn translate_plural(
        &self,
        singular: &str,
        plural: &str,
        n: i64,
        args: &[String],
    ) -> String {
        let text = match self.lookup(singular) {
            Some(forms) => forms[usize::from(n != 1).min(forms.len() - 1)].as_str(),
            // French source: 0 and 1 are singular.
            None if !(-1..=1).contains(&n) => plural,
            None => singular,
        };
        format(text, args, Some(n))
    }

    /// Text that arrives at runtime: translated when the catalogs know it.
    pub fn tr_dyn(&self, text: &str) -> String {
        self.lookup(text)
            .map(|f| f[0].clone())
            .unwrap_or_else(|| text.to_owned())
    }
}

/// This crate's own catalogs (`lang/*/LC_MESSAGES/munrel-first-run.po`).
pub static CATALOGS: Catalogs = Catalogs::new([
    include_str!("../lang/en_US/LC_MESSAGES/munrel-first-run.po"),
    include_str!("../lang/de/LC_MESSAGES/munrel-first-run.po"),
    include_str!("../lang/es/LC_MESSAGES/munrel-first-run.po"),
    include_str!("../lang/it/LC_MESSAGES/munrel-first-run.po"),
]);

/// A text of this crate: `tr!("Raccourci refusé : {}", e)`.
#[allow(unused_macros)]
macro_rules! tr {
    ($msgid:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::CATALOGS.translate($msgid, &[$(::std::string::ToString::to_string(&$arg)),*])
    };
}
#[allow(unused_imports)]
pub(crate) use tr;

/// Fills `{}` (next argument), `{0}`…`{9}` (by position) and `{n}`; `{{` `}}` are braces.
pub fn format(text: &str, args: &[String], n: Option<i64>) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut next = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut name = String::new();
                for d in chars.by_ref() {
                    if d == '}' {
                        break;
                    }
                    name.push(d);
                }
                let value = match name.as_str() {
                    "" => {
                        next += 1;
                        args.get(next - 1).cloned()
                    }
                    "n" => n.map(|n| n.to_string()),
                    digits => digits
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| args.get(i).cloned()),
                };
                out.push_str(&value.unwrap_or_default());
            }
            _ => out.push(c),
        }
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let s = s
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Minimal `.po` reader: msgid → its msgstr forms (one, or `msgstr[n]`).
pub fn parse_po(po: &str) -> HashMap<String, Vec<String>> {
    #[derive(PartialEq)]
    enum Field {
        Id,
        Plural,
        Str(usize),
    }
    let mut map = HashMap::new();
    let mut id: Option<String> = None;
    let mut strs: Vec<String> = Vec::new();
    let mut field = Field::Id;
    let mut flush = |id: &mut Option<String>, strs: &mut Vec<String>| {
        if let Some(id) = id.take().filter(|i| !i.is_empty()) {
            map.insert(id, std::mem::take(strs));
        }
        strs.clear();
    };
    for line in po.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("msgid_plural ") {
            field = Field::Plural;
        } else if let Some(rest) = line.strip_prefix("msgid ") {
            flush(&mut id, &mut strs);
            id = Some(unquote(rest));
            field = Field::Id;
        } else if let Some(rest) = line.strip_prefix("msgstr[") {
            let (n, value) = rest.split_once(']').unwrap_or(("0", rest));
            let n: usize = n.parse().unwrap_or(0);
            while strs.len() <= n {
                strs.push(String::new());
            }
            strs[n] = unquote(value);
            field = Field::Str(n);
        } else if let Some(rest) = line.strip_prefix("msgstr ") {
            strs = vec![unquote(rest)];
            field = Field::Str(0);
        } else if line.starts_with('"') {
            let more = unquote(line);
            match field {
                Field::Id => {
                    if let Some(id) = id.as_mut() {
                        id.push_str(&more);
                    }
                }
                Field::Plural => {}
                Field::Str(n) => {
                    if let Some(s) = strs.get_mut(n) {
                        s.push_str(&more);
                    }
                }
            }
        }
    }
    flush(&mut id, &mut strs);
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_values_map_to_folders() {
        assert_eq!(FOLDERS[language_index("fr")], "");
        assert_eq!(FOLDERS[language_index("\"fr-CH\"")], "");
        assert_eq!(FOLDERS[language_index("en")], "en_US");
        assert_eq!(FOLDERS[language_index("de")], "de");
        assert_eq!(FOLDERS[language_index("")], "en_US");
    }

    #[test]
    fn placeholders_fill_in_order_by_index_and_count() {
        let args = ["a".to_string(), "b".to_string()];
        assert_eq!(format("{} et {}", &args, None), "a et b");
        assert_eq!(format("{1} puis {0}", &args, None), "b puis a");
        assert_eq!(format("{n} fois {{x}}", &[], Some(3)), "3 fois {x}");
    }

    #[test]
    fn po_reader_handles_plurals_and_escapes() {
        let po = "msgid \"\"\nmsgstr \"h\"\n\nmsgid \"Un \\\"mot\\\"\"\nmsgstr \"A \\\"word\\\"\"\n\nmsgid \"{n} élément\"\nmsgid_plural \"{n} éléments\"\nmsgstr[0] \"{n} item\"\nmsgstr[1] \"{n} items\"\n";
        let map = parse_po(po);
        assert_eq!(map["Un \"mot\""], vec!["A \"word\"".to_string()]);
        assert_eq!(
            map["{n} élément"],
            vec!["{n} item".to_string(), "{n} items".to_string()]
        );
    }

    #[test]
    fn own_catalogs_translate_the_crate_text() {
        assert!(CATALOGS.knows("Raccourci refusé : {}"));
        assert_eq!(
            CATALOGS
                .lookup_in(1, "Raccourci refusé : {}")
                .map(|f| f[0].as_str()),
            Some("Shortcut refused: {}")
        );
        // French = the source text.
        assert_eq!(CATALOGS.lookup_in(0, "Raccourci refusé : {}"), None);
    }

    #[test]
    fn every_language_has_a_catalog_for_every_slint_text_of_the_windows() {
        for (i, po) in CATALOGS.sources.iter().enumerate() {
            let map = parse_po(po);
            assert!(
                map.contains_key("Connexion à Munrel"),
                "{}: login title missing",
                FOLDERS[i + 1]
            );
            assert!(
                map.contains_key("Continuer"),
                "{}: onboarding button missing",
                FOLDERS[i + 1]
            );
        }
    }
}
