// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Build-script helpers for an app that compiles the windows of this crate.
//!
//! Slint bundles the translations of ONE folder of catalogs. The app's
//! catalogs and this crate's are merged into `out_dir`: for each language the
//! app ships, the app's `.po` then every entry of this crate's `.po` that the
//! app does not already translate. Pass the returned folder to
//! `CompilerConfiguration::with_bundled_translations`.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use crate::i18n::parse_po;

/// The domain (file name) of this crate's catalogs.
pub const DOMAIN: &str = "munrel-first-run";

/// Merges `app_lang/<folder>/LC_MESSAGES/<app_domain>.po` with this crate's
/// catalog of the same folder into `out_dir/lang/<folder>/LC_MESSAGES/<app_domain>.po`.
/// Returns `out_dir/lang`. Prints the `rerun-if-changed` lines. Without
/// `app_lang`, the folders are this crate's own.
pub fn merge_catalogs(app_lang: &Path, out_dir: &Path, app_domain: &str) -> io::Result<PathBuf> {
    merge_catalogs_from(app_lang, &crate::lang_dir(), out_dir, app_domain)
}

/// [`merge_catalogs`] with an explicit catalog folder for this crate (tests).
pub fn merge_catalogs_from(
    app_lang: &Path,
    own_lang: &Path,
    out_dir: &Path,
    app_domain: &str,
) -> io::Result<PathBuf> {
    println!("cargo:rerun-if-changed={}", own_lang.display());
    println!("cargo:rerun-if-changed={}", crate::ui_dir().display());
    let target = out_dir.join("lang");
    // An app without catalogs of its own (French only so far) ships this
    // crate's languages.
    let listed = if app_lang.is_dir() {
        app_lang
    } else {
        own_lang
    };
    let mut folders: Vec<_> = std::fs::read_dir(listed)?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name())
        .collect();
    folders.sort();
    for folder in folders {
        let app_po = app_lang
            .join(&folder)
            .join("LC_MESSAGES")
            .join(format!("{app_domain}.po"));
        let own_po = own_lang
            .join(&folder)
            .join("LC_MESSAGES")
            .join(format!("{DOMAIN}.po"));
        let app = std::fs::read_to_string(&app_po).unwrap_or_default();
        let own = std::fs::read_to_string(&own_po).unwrap_or_default();
        let dir = target.join(&folder).join("LC_MESSAGES");
        std::fs::create_dir_all(&dir)?;
        let out_po = dir.join(format!("{app_domain}.po"));
        let merged = merge(&app, &own);
        if std::fs::read_to_string(&out_po).ok().as_deref() != Some(merged.as_str()) {
            std::fs::write(&out_po, merged)?;
        }
    }
    Ok(target)
}

/// The entries of a `.po` text, blank-line separated, with their msgid.
fn entries(po: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for block in po.split("\n\n") {
        let block = block.trim_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        let ids: Vec<String> = parse_po(block).into_keys().collect();
        let id = ids.into_iter().next().unwrap_or_default();
        out.push((id, block.to_string()));
    }
    out
}

/// The app's catalog, then the entries of `own` it does not have (`own`'s
/// header only when the app has no catalog). Normalised to `\n` line ends.
pub fn merge(app: &str, own: &str) -> String {
    let app = app.replace("\r\n", "\n");
    let own = own.replace("\r\n", "\n");
    let known: HashSet<String> = entries(&app).into_iter().map(|(id, _)| id).collect();
    let mut out = app.trim_end_matches('\n').to_string();
    for (id, block) in entries(&own) {
        // The header (empty msgid) is the app's, or this crate's when the app has none.
        if (id.is_empty() && !out.is_empty()) || (!id.is_empty() && known.contains(&id)) {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&block);
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "msgid \"\"\nmsgstr \"Content-Type: text/plain; charset=UTF-8\\n\"\n\nmsgid \"Ouvrir\"\nmsgstr \"Open\"\n";
    const OWN: &str = "msgid \"\"\nmsgstr \"Language: en\\n\"\n\nmsgid \"Ouvrir\"\nmsgstr \"Open it\"\n\nmsgid \"Continuer\"\nmsgstr \"Continue\"\n";

    #[test]
    fn the_app_keeps_its_words_and_gains_the_missing_ones() {
        let merged = merge(APP, OWN);
        let map = parse_po(&merged);
        assert_eq!(map["Ouvrir"], vec!["Open".to_string()]);
        assert_eq!(map["Continuer"], vec!["Continue".to_string()]);
        // One header only: the app's.
        assert_eq!(merged.matches("msgid \"\"").count(), 1);
        assert!(merged.contains("charset=UTF-8"));
    }

    #[test]
    fn folders_are_merged_into_the_output() {
        let tmp = std::env::temp_dir().join(format!("first-run-merge-{}", std::process::id()));
        let app = tmp.join("app");
        let own = tmp.join("own");
        for (root, name, text) in [(&app, "app.po", APP), (&own, "munrel-first-run.po", OWN)] {
            let dir = root.join("en_US").join("LC_MESSAGES");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), text).unwrap();
        }
        let out = merge_catalogs_from(&app, &own, &tmp.join("out"), "app").unwrap();
        let merged = std::fs::read_to_string(out.join("en_US/LC_MESSAGES/app.po")).unwrap();
        assert!(parse_po(&merged).contains_key("Continuer"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_app_without_catalogs_gets_the_crate_languages() {
        let tmp = std::env::temp_dir().join(format!("first-run-merge-none-{}", std::process::id()));
        let own = tmp.join("own");
        let dir = own.join("de").join("LC_MESSAGES");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("munrel-first-run.po"), OWN).unwrap();
        let out = merge_catalogs_from(&tmp.join("missing"), &own, &tmp.join("out"), "app").unwrap();
        let merged = std::fs::read_to_string(out.join("de/LC_MESSAGES/app.po")).unwrap();
        assert!(parse_po(&merged).contains_key("Continuer"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_shipped_catalogs_cover_the_same_folders() {
        let mut folders: Vec<String> = std::fs::read_dir(crate::lang_dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        folders.sort();
        let mut expected: Vec<String> = crate::i18n::FOLDERS[1..]
            .iter()
            .map(|s| s.to_string())
            .collect();
        expected.sort();
        assert_eq!(folders, expected);
    }
}
