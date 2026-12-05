// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Manifeste de mise à jour, aux deux formes que lisait tauri-plugin-updater :
//!
//! * **plate** (ce que publient les scripts de release, un fichier par
//!   plateforme) : `{version, pub_date, notes, url, signature}` ;
//! * **multi-plateforme** : `{version, pub_date, notes, platforms: {"darwin-aarch64": {url, signature}}}`.

use serde::Deserialize;

use crate::{parse_version, Update, UpdateError};

#[derive(Debug, Clone, Deserialize)]
pub struct PlatformEntry {
    pub url: String,
    pub signature: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub pub_date: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub platforms: Option<std::collections::BTreeMap<String, PlatformEntry>>,
}

impl Manifest {
    /// L'archive de `platform` (`darwin-aarch64`…) si le manifeste annonce une
    /// version plus récente que `current` ; `None` = à jour.
    pub fn newer_than(
        &self,
        current: &semver::Version,
        platform: &str,
    ) -> Result<Option<Update>, UpdateError> {
        let version = parse_version(&self.version).ok_or_else(|| {
            UpdateError::Manifest(format!("version illisible « {} »", self.version))
        })?;
        if version <= *current {
            return Ok(None);
        }
        let (url, signature) = match (&self.url, &self.signature, &self.platforms) {
            (Some(url), Some(sig), _) => (url.clone(), sig.clone()),
            (_, _, Some(platforms)) => {
                // Une release peut ne servir qu'une plateforme (un correctif
                // Windows seul) : pas d'entrée pour la nôtre = pas de mise à
                // jour pour nous, pas une erreur.
                let Some(entry) = platforms.get(platform) else {
                    return Ok(None);
                };
                (entry.url.clone(), entry.signature.clone())
            }
            _ => {
                return Err(UpdateError::Manifest(
                    "ni url/signature ni platforms".into(),
                ))
            }
        };
        if url.trim().is_empty() {
            return Err(UpdateError::Manifest("url vide".into()));
        }
        // Un manifeste publié par --manifest-only sans archive a une signature vide.
        if signature.trim().is_empty() {
            return Err(UpdateError::Signature(
                "archive publiée sans signature".into(),
            ));
        }
        if !url.starts_with("https://")
            && !url.starts_with("http://localhost")
            && !url.starts_with("http://127.0.0.1")
        {
            return Err(UpdateError::Manifest("adresse d'archive non HTTPS".into()));
        }
        Ok(Some(Update {
            current_version: current.to_string(),
            version: version.to_string(),
            notes: self.notes.clone().filter(|n| !n.trim().is_empty()),
            date: self.pub_date.clone().filter(|d| !d.trim().is_empty()),
            url,
            signature,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn flat_manifest() {
        let m: Manifest = serde_json::from_str(
            r#"{"version":"0.9.1","pub_date":"2026-12-01T10:00:00Z","notes":"v0.9.1 for macOS",
                "url":"https://cdn.example/App.app.tar.gz","signature":"c2ln"}"#,
        )
        .unwrap();
        let u = m
            .newer_than(&v("0.9.0"), "darwin-aarch64")
            .unwrap()
            .unwrap();
        assert_eq!(u.version, "0.9.1");
        assert_eq!(u.url, "https://cdn.example/App.app.tar.gz");
        assert!(m
            .newer_than(&v("0.9.1"), "darwin-aarch64")
            .unwrap()
            .is_none());
        assert!(m
            .newer_than(&v("1.0.0"), "darwin-aarch64")
            .unwrap()
            .is_none());
    }

    #[test]
    fn platforms_manifest_picks_the_platform() {
        let m: Manifest = serde_json::from_str(
            r#"{"version":"v2.0.0","platforms":{"windows-x86_64":{"url":"https://c/a.zip","signature":"s"}}}"#,
        )
        .unwrap();
        assert_eq!(
            m.newer_than(&v("1.0.0"), "windows-x86_64")
                .unwrap()
                .unwrap()
                .url,
            "https://c/a.zip"
        );
        // A release for another platform only: nothing to install here.
        assert!(m
            .newer_than(&v("1.0.0"), "darwin-aarch64")
            .unwrap()
            .is_none());
    }

    #[test]
    fn unsigned_or_plain_http_archives_are_refused() {
        let m: Manifest =
            serde_json::from_str(r#"{"version":"2.0.0","url":"https://c/a","signature":""}"#)
                .unwrap();
        assert!(matches!(
            m.newer_than(&v("1.0.0"), "x"),
            Err(UpdateError::Signature(_))
        ));
        let m: Manifest =
            serde_json::from_str(r#"{"version":"2.0.0","url":"http://evil/a","signature":"s"}"#)
                .unwrap();
        assert!(matches!(
            m.newer_than(&v("1.0.0"), "x"),
            Err(UpdateError::Manifest(_))
        ));
    }
}
