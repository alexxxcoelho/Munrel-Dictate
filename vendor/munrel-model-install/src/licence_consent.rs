// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Licence acceptance before a model download.
//!
//! A model whose weights are under a permissive licence (MIT, Apache-2.0,
//! CC-BY-4.0…) downloads directly: its licence is shown on the row and its
//! attribution travels with the app. Any other licence, including a missing
//! or unknown one and every `LicenseRef-*`, must be accepted first. The
//! acceptance is remembered per model **and per licence version**, so a new
//! licence text (another identifier or another URL) asks again.
//!
//! The record is a small JSON file owned by the host; this module only reads,
//! decides and writes it.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// SPDX identifiers whose weights may be downloaded without a dialog.
/// Compared case-insensitively. Everything else needs an explicit acceptance.
pub const PERMISSIVE: &[&str] = &[
    "MIT",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "CC0-1.0",
    "CC-BY-4.0",
    "Unlicense",
];

/// Whether a licence identifier must be accepted before downloading.
/// `None`, empty and unknown identifiers fail closed (acceptance required).
pub fn requires_acceptance(licence: Option<&str>) -> bool {
    let Some(licence) = licence.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    !PERMISSIVE
        .iter()
        .any(|known| known.eq_ignore_ascii_case(licence))
}

/// The version an acceptance is bound to: the identifier and the URL of the
/// text, as served. Changing either one is a new licence to accept.
pub fn licence_version(licence: Option<&str>, url: Option<&str>) -> String {
    format!(
        "{}|{}",
        licence.unwrap_or_default().trim(),
        url.unwrap_or_default().trim()
    )
}

/// The accepted licences, keyed by model id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenceConsents {
    #[serde(default)]
    accepted: BTreeMap<String, String>,
}

impl LicenceConsents {
    /// Read the record; a missing or unreadable file is an empty record (so a
    /// damaged file asks again rather than skipping the dialog).
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Write the record atomically.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let partial = path.with_extension("partial");
        std::fs::write(&partial, bytes)?;
        std::fs::rename(&partial, path)
    }

    /// Whether `model_id`'s licence at `version` was accepted.
    pub fn is_accepted(&self, model_id: &str, version: &str) -> bool {
        self.accepted
            .get(model_id)
            .is_some_and(|accepted| accepted == version)
    }

    /// Record the acceptance of `version` for `model_id` (replaces an older one).
    pub fn accept(&mut self, model_id: &str, version: &str) {
        self.accepted
            .insert(model_id.to_owned(), version.to_owned());
    }

    /// Whether the download of `model_id` must first show its licence.
    pub fn needs_prompt(&self, model_id: &str, licence: Option<&str>, url: Option<&str>) -> bool {
        requires_acceptance(licence) && !self.is_accepted(model_id, &licence_version(licence, url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIBE: Option<&str> = Some("LicenseRef-Munrel-Scribe-Model");
    const TEXT_V1: Option<&str> = Some("https://example.com/LICENSE-MODELS.md?v=1");

    #[test]
    fn permissive_weights_download_directly_everything_else_asks() {
        assert!(!requires_acceptance(Some("MIT")));
        assert!(!requires_acceptance(Some(" cc-by-4.0 ")));
        assert!(!requires_acceptance(Some("Apache-2.0")));
        assert!(requires_acceptance(SCRIBE));
        assert!(requires_acceptance(Some("CC-BY-NC-4.0")));
        assert!(requires_acceptance(Some("Apache-2.0 WITH name clause")));
        assert!(requires_acceptance(None), "no licence = ask");
        assert!(requires_acceptance(Some("  ")), "empty = ask");
    }

    #[test]
    fn an_acceptance_is_remembered_per_model_and_per_version() {
        let mut consents = LicenceConsents::default();
        assert!(consents.needs_prompt("scribe-fr", SCRIBE, TEXT_V1));
        consents.accept("scribe-fr", &licence_version(SCRIBE, TEXT_V1));
        assert!(!consents.needs_prompt("scribe-fr", SCRIBE, TEXT_V1));
        // Another model under the same licence asks on its own.
        assert!(consents.needs_prompt("scribe-en", SCRIBE, TEXT_V1));
        // A new text (URL) or a new identifier asks again.
        assert!(consents.needs_prompt(
            "scribe-fr",
            SCRIBE,
            Some("https://example.com/LICENSE-MODELS.md?v=2")
        ));
        assert!(consents.needs_prompt(
            "scribe-fr",
            Some("LicenseRef-Munrel-Scribe-Model-2"),
            TEXT_V1
        ));
        // A permissive model never asks.
        assert!(!consents.needs_prompt("parakeet", Some("CC-BY-4.0"), None));
    }

    #[test]
    fn the_record_survives_a_restart_and_a_damaged_file_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("licences.json");
        let mut consents = LicenceConsents::load(&path);
        assert_eq!(
            consents,
            LicenceConsents::default(),
            "missing file = nothing accepted"
        );
        consents.accept("scribe-fr", &licence_version(SCRIBE, TEXT_V1));
        consents.save(&path).unwrap();
        let reloaded = LicenceConsents::load(&path);
        assert!(!reloaded.needs_prompt("scribe-fr", SCRIBE, TEXT_V1));

        std::fs::write(&path, b"{broken").unwrap();
        assert!(LicenceConsents::load(&path).needs_prompt("scribe-fr", SCRIBE, TEXT_V1));
    }
}
