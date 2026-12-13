// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Stable voice IDs of the Pocket TTS languages. The files to download come
//! from the model catalogue (family `PocketTTS`, one row per language).

use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Debug, Deserialize)]
pub struct Voice {
    pub slug: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct Language {
    pub code: String,
    pub locale: String,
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
    fn every_voice_round_trips_to_its_language() {
        let mut ids = HashSet::new();
        assert_eq!(languages().len(), 7);
        for lang in languages() {
            let expected = match lang.code.as_str() {
                "fr" => 6,
                "en" => 8,
                _ => 22,
            };
            assert_eq!(lang.voices.len(), expected);
            for voice in &lang.voices {
                let id = lang.voice_id(voice);
                assert!(ids.insert(id.clone()));
                let (matched, speaker) = resolve_voice(&id).unwrap();
                assert_eq!(matched.code, lang.code);
                assert_eq!(speaker.slug, voice.slug);
            }
        }
        assert_eq!(ids.len(), 124);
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
