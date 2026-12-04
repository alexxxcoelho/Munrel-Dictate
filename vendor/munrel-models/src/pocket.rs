// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Stable voice IDs and verified files shared by the Pocket TTS player and installer.

use serde::Deserialize;
use std::sync::LazyLock;

pub const REVISION: &str = "a7056f505a4a8ca72d8b5fb1440071d6f1a35739";

#[derive(Debug, Deserialize)]
pub struct Asset {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
pub struct Voice {
    pub slug: String,
    pub name: String,
    pub embedding: Asset,
}

#[derive(Debug, Deserialize)]
pub struct Language {
    pub code: String,
    pub locale: String,
    pub upstream: String,
    pub model: Asset,
    pub tokenizer: Asset,
    /// The first speaker is the default for this language.
    pub voices: Vec<Voice>,
}

impl Language {
    pub fn install_id(&self) -> String {
        format!("pocket-lang:{}", self.code)
    }

    pub fn voice_id(&self, voice: &Voice) -> String {
        format!("pocket:{}-{}", self.code, voice.slug)
    }
}

pub fn languages() -> &'static [Language] {
    static CATALOG: LazyLock<Vec<Language>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("pocket-assets.json"))
            .expect("checked-in Pocket manifest")
    });
    &CATALOG
}

pub fn resolve_voice(id: &str) -> Option<(&'static Language, &'static Voice)> {
    let (code, speaker) = id.strip_prefix("pocket:")?.split_once('-')?;
    let language = languages().iter().find(|language| language.code == code)?;
    let voice = language.voices.iter().find(|voice| voice.slug == speaker)?;
    Some((language, voice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_snapshot_voice_round_trips_to_its_language_and_its_files() {
        let mut ids = HashSet::new();
        assert_eq!(languages().len(), 7);
        for lang in languages() {
            assert_eq!(lang.voices.len(), 23);
            for voice in &lang.voices {
                let id = lang.voice_id(voice);
                assert!(ids.insert(id.clone()));
                let (matched, speaker) = resolve_voice(&id).unwrap();
                assert_eq!(matched.code, lang.code);
                assert_eq!(speaker.slug, voice.slug);
                for asset in [&matched.model, &matched.tokenizer, &speaker.embedding] {
                    assert!(asset.size > 0);
                    assert!(munrel_install::Checksum::sha256(&asset.sha256).is_some());
                }
            }
        }
        assert_eq!(ids.len(), 161);
        for invalid in [
            "pocket:",
            "pocket:de-../../voice",
            "pocket:en-cosette",
            "pocket:en-jean",
            "pocket:pt-rafael",
            "pocket:de-juergen",
            "pocket-lang:fr",
        ] {
            assert!(resolve_voice(invalid).is_none());
        }
    }
}
