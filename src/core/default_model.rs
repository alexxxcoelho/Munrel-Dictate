// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The speech model shipped inside the app, so dictation works before any
//! account, any download and any network call.
//!
//! The metadata lives in `assets/models/default-model.json` (the speech model,
//! Parakeet v3) and `assets/models/vad-model.json` (the Silero voice-activity
//! detector the engine cuts the take with), compiled into the binary; the files
//! themselves are fetched by the release packaging script, pinned by URL, size
//! and SHA-256 (never committed). A development build without them simply has
//! no bundled model and falls back to an installed catalogue model.
//!
//! The first load of a shipped file hashes it against its pin; the result is
//! remembered ([`munrel_model_install::pinned`]) so later launches only compare
//! size and modification time.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A model that must be present for the file to be considered loadable.
pub const MIN_USABLE_BYTES: u64 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundledModel {
    pub id: String,
    /// Display name, English on disk (the UI label is built from it).
    pub name: String,
    /// File name inside `Resources/models/`.
    pub file: String,
    pub url: String,
    /// Lowercase hex, or empty when the packaging script has not pinned it.
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub license_url: String,
    /// Engine family (`Parakeet`); informative, the GGUF names its own.
    #[serde(default)]
    pub family: String,
    /// The attribution the licence requires (CC-BY-4.0), shown on the row.
    #[serde(default)]
    pub attribution: String,
    #[serde(default)]
    pub languages: Vec<String>,
}

/// Parse the compiled-in specification of the speech model.
pub fn spec() -> Result<BundledModel, String> {
    parse(crate::core::paths::DEFAULT_MODEL_SPEC)
}

/// Parse the compiled-in specification of the voice-activity detector.
pub fn vad_spec() -> Result<BundledModel, String> {
    parse_with(
        crate::core::paths::VAD_MODEL_SPEC,
        crate::core::paths::VAD_EXTENSIONS,
    )
}

/// Parse a speech-model specification (testable without the compiled file).
pub fn parse(json: &str) -> Result<BundledModel, String> {
    parse_with(json, crate::core::paths::MODEL_EXTENSIONS)
}

/// Parse a specification whose file must end with one of `extensions`.
pub fn parse_with(json: &str, extensions: &[&str]) -> Result<BundledModel, String> {
    let model: BundledModel =
        serde_json::from_str(json).map_err(|e| format!("default-model.json: {e}"))?;
    if model.id.trim().is_empty() {
        return Err("default-model.json: empty id".into());
    }
    if crate::core::paths::single_component_with(&model.file, extensions).is_none() {
        return Err(format!(
            "default-model.json: unusable file name '{}'",
            model.file
        ));
    }
    if !model.url.trim().is_empty()
        && !model
            .url
            .trim()
            .to_ascii_lowercase()
            .starts_with("https://")
    {
        return Err("default-model.json: the download URL must be https".into());
    }
    if !model.sha256.trim().is_empty() && !is_sha256(&model.sha256) {
        return Err("default-model.json: sha256 must be 64 hex characters".into());
    }
    Ok(model)
}

/// A pinned digest is 64 hexadecimal characters.
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl BundledModel {
    /// The packaging script pins the digest; a development build may not.
    pub fn has_pinned_checksum(&self) -> bool {
        is_sha256(&self.sha256)
    }

    /// Verify `path` against this pin, hashing only the first time (or after
    /// the file changed). Blocking on a first load (hundreds of megabytes):
    /// call it from a worker thread.
    pub fn verify_once(&self, path: &Path, stamps: &Path) -> Result<(), String> {
        use munrel_model_install::pinned::{Pin, Verified, verify_once};
        let pin = Pin {
            sha256: &self.sha256,
            size_bytes: self.size_bytes,
        };
        match verify_once(path, pin, stamps, sha256_file) {
            Ok(Verified::Hashed) => {
                tracing::info!(file = %self.file, "bundled file verified (SHA-256)");
                Ok(())
            }
            Ok(Verified::FromStamp) => Ok(()),
            Err(error) => Err(format!("{} : {error}", self.file)),
        }
    }
}

/// Whether `path` is plausibly the complete model: it exists and is at least
/// the announced size (within 2%, to tolerate a different quantised copy) or,
/// when no size is pinned, above [`MIN_USABLE_BYTES`].
pub fn looks_complete(path: &Path, expected_bytes: u64) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let size = metadata.len();
    if expected_bytes > 0 {
        size >= expected_bytes.saturating_sub(expected_bytes / 50)
    } else {
        size >= MIN_USABLE_BYTES
    }
}

/// Streaming SHA-256, lowercase hex. Used to verify an imported file and, when
/// the package pins it, the bundled model.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// `Ok(())` when the file's digest matches `expected` (case-insensitive).
pub fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    if !is_sha256(expected) {
        return Err("empreinte SHA-256 invalide".into());
    }
    let actual = sha256_file(path).map_err(|e| format!("lecture impossible : {e}"))?;
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "empreinte différente (attendu {expected}, obtenu {actual})"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = r#"{
        "id": "builtin-whisper-base",
        "name": "Whisper base",
        "file": "ggml-base-q5_1.bin",
        "url": "https://example.com/ggml-base-q5_1.bin",
        "sha256": "",
        "size_bytes": 0,
        "license": "MIT",
        "license_url": "https://example.com/LICENSE",
        "languages": ["auto", "fr", "en"]
    }"#;

    #[test]
    fn the_compiled_specification_parses() {
        let model = spec().expect("the shipped default-model.json must parse");
        assert!(!model.id.is_empty());
        assert!(model.file.ends_with(".bin") || model.file.ends_with(".gguf"));
    }

    #[test]
    fn the_bundled_model_is_parakeet_v3_pinned_with_its_attribution() {
        let model = spec().unwrap();
        assert_eq!(
            model.file, "parakeet-tdt-0.6b-v3-Q8_0.gguf",
            "the file munrel-stt-v2 registers"
        );
        assert!(model.has_pinned_checksum());
        assert!(model.size_bytes > 700_000_000);
        assert_eq!(model.license, "CC-BY-4.0");
        assert!(model.attribution.contains("NVIDIA") && model.attribution.contains("CC BY 4.0"));
        assert_eq!(model.languages.len(), 25, "25 European languages");
        // Pinned to a commit, not to a moving branch.
        assert!(!model.url.contains("/resolve/main/"), "{}", model.url);
    }

    #[test]
    fn the_bundled_vad_is_pinned_and_only_an_onnx_file() {
        let vad = vad_spec().unwrap();
        assert_eq!(vad.file, "silero_vad.onnx");
        assert!(vad.has_pinned_checksum());
        assert!(vad.size_bytes > 2_000_000);
        assert_eq!(vad.license, "MIT");
        // The speech-model parser refuses an .onnx file name.
        assert!(parse(crate::core::paths::VAD_MODEL_SPEC).is_err());
    }

    #[test]
    fn a_shipped_file_is_verified_against_its_pin_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        std::fs::write(&path, b"hello").unwrap();
        let stamps = dir.path().join("verified-files.json");
        let mut model = parse(SPEC).unwrap();
        model.size_bytes = 5;
        model.sha256 = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into();
        model.verify_once(&path, &stamps).unwrap();
        assert!(stamps.is_file(), "the verification is remembered");
        model.verify_once(&path, &stamps).unwrap();

        model.sha256 = "0".repeat(64);
        assert!(
            model
                .verify_once(&path, &stamps)
                .unwrap_err()
                .contains("SHA-256")
        );
        model.sha256.clear();
        assert!(
            model.verify_once(&path, &stamps).is_err(),
            "no pin = refused"
        );
    }

    #[test]
    fn an_unpinned_checksum_is_allowed_for_development() {
        let model = parse(SPEC).unwrap();
        assert!(!model.has_pinned_checksum());
        assert_eq!(model.languages, ["auto", "fr", "en"]);
    }

    #[test]
    fn an_invalid_checksum_or_file_name_is_rejected() {
        let bad_sum = SPEC.replace("\"sha256\": \"\"", "\"sha256\": \"abc\"");
        assert!(parse(&bad_sum).unwrap_err().contains("sha256"));
        let bad_file = SPEC.replace("ggml-base-q5_1.bin", "../escape.bin");
        assert!(parse(&bad_file).unwrap_err().contains("file name"));
        let bad_url = SPEC.replace("https://example.com/ggml", "http://example.com/ggml");
        assert!(parse(&bad_url).unwrap_err().contains("https"));
    }

    #[test]
    fn sha256_matches_the_known_digest_of_hello() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.bin");
        std::fs::write(&path, b"hello").unwrap();
        let digest = sha256_file(&path).unwrap();
        assert_eq!(
            digest,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        verify_sha256(&path, &digest.to_uppercase()).unwrap();
        assert!(verify_sha256(&path, &"0".repeat(64)).is_err());
        assert!(verify_sha256(&path, "nope").is_err());
    }

    #[test]
    fn completeness_uses_the_pinned_size_when_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.bin");
        std::fs::write(&path, vec![0u8; 2_000_000]).unwrap();
        assert!(looks_complete(&path, 2_000_000));
        assert!(looks_complete(&path, 0));
        assert!(!looks_complete(&path, 10_000_000));
        assert!(!looks_complete(&dir.path().join("missing.bin"), 0));
    }
}
