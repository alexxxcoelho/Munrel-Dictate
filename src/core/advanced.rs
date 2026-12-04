// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Advanced import: a local model file, or a direct Hugging Face link.
//!
//! This mode is off by default and warns before it opens. It accepts only what
//! the bundled engines can actually load — GGML/GGUF weights, a plausible size,
//! a real magic number — and it refuses everything else with a sentence the UI
//! can show. The authoritative compatibility check is still the engine load
//! (backend/models.rs stages the file, loads it, and only then adopts it).

use std::fmt;
use std::path::Path;

/// Below this, a file cannot be a speech model.
pub const MIN_IMPORT_BYTES: u64 = 1_000_000;
/// Above this, refuse rather than fill the disk (a full large-v3 is ~3 GB).
pub const MAX_IMPORT_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// The two weight containers the shipped engines read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// whisper.cpp `.bin` (magic `ggml`, `ggmf`, `ggjt` or `ggla`).
    Ggml,
    /// transcribe.cpp `.gguf` (magic `GGUF`).
    Gguf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    MissingFile,
    UnsupportedExtension(String),
    FileTooSmall(u64),
    FileTooLarge(u64),
    NotAModel,
    InsecureUrl,
    UnsupportedHost(String),
    UnusableUrl(String),
    UnusableFileName,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::MissingFile => write!(f, "Fichier introuvable."),
            ImportError::UnsupportedExtension(ext) => write!(
                f,
                "Format non pris en charge ({ext}). Munrel Dictate lit les fichiers .bin (whisper.cpp) et .gguf (transcribe.cpp)."
            ),
            ImportError::FileTooSmall(bytes) => write!(
                f,
                "Fichier trop petit ({} octets) pour être un modèle de reconnaissance vocale.",
                bytes
            ),
            ImportError::FileTooLarge(bytes) => write!(
                f,
                "Fichier trop volumineux ({} octets) : la limite est de {} Go.",
                bytes,
                MAX_IMPORT_BYTES / (1024 * 1024 * 1024)
            ),
            ImportError::NotAModel => write!(
                f,
                "Ce fichier n'est pas un modèle GGML ou GGUF (en-tête inconnu)."
            ),
            ImportError::InsecureUrl => write!(f, "Le lien doit commencer par https://."),
            ImportError::UnsupportedHost(host) => {
                write!(
                    f,
                    "Hôte non autorisé ({host}) : seuls les liens huggingface.co sont acceptés."
                )
            }
            ImportError::UnusableUrl(detail) => write!(f, "Lien inutilisable ({detail})."),
            ImportError::UnusableFileName => write!(f, "Nom de fichier inutilisable."),
        }
    }
}

impl std::error::Error for ImportError {}

/// Recognise a weight file from its first bytes. `None` is a refusal, not a
/// guess: an unknown container might load as garbage and crash the engine.
pub fn sniff_format(head: &[u8]) -> Option<Format> {
    if head.starts_with(b"GGUF") || head.starts_with(b"gguf") {
        return Some(Format::Gguf);
    }
    for magic in [
        b"ggml".as_slice(),
        b"ggmf".as_slice(),
        b"ggjt".as_slice(),
        b"ggla".as_slice(),
    ] {
        if head.starts_with(magic) {
            return Some(Format::Ggml);
        }
    }
    None
}

/// Extension rule (the magic number is checked separately).
pub fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
}

/// Validate a candidate file: exists, extension, size, magic header.
pub fn validate_model_file(path: &Path) -> Result<Format, ImportError> {
    let metadata = std::fs::metadata(path).map_err(|_| ImportError::MissingFile)?;
    if !metadata.is_file() {
        return Err(ImportError::MissingFile);
    }
    let extension = extension_of(path).unwrap_or_default();
    if extension != "bin" && extension != "gguf" {
        return Err(ImportError::UnsupportedExtension(if extension.is_empty() {
            "(aucune)".to_owned()
        } else {
            extension
        }));
    }
    let size = metadata.len();
    if size < MIN_IMPORT_BYTES {
        return Err(ImportError::FileTooSmall(size));
    }
    if size > MAX_IMPORT_BYTES {
        return Err(ImportError::FileTooLarge(size));
    }
    let head = read_head(path)?;
    sniff_format(&head).ok_or(ImportError::NotAModel)
}

fn read_head(path: &Path) -> Result<[u8; 8], ImportError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|_| ImportError::MissingFile)?;
    let mut head = [0u8; 8];
    let read = file.read(&mut head).map_err(|_| ImportError::NotAModel)?;
    if read < 4 {
        return Err(ImportError::NotAModel);
    }
    Ok(head)
}

/// Normalise a Hugging Face link to its direct-download form.
///
/// Accepted shapes (HTTPS, host `huggingface.co`):
/// `https://huggingface.co/<owner>/<repo>/resolve/<rev>/<file>`
/// `https://huggingface.co/<owner>/<repo>/blob/<rev>/<file>`
/// A `blob` link is rewritten to `resolve` (the bytes, not the HTML page).
pub fn normalize_hugging_face_url(raw: &str) -> Result<String, ImportError> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if !lower.starts_with("https://") {
        return Err(ImportError::InsecureUrl);
    }
    let rest = &raw["https://".len()..];
    let mut parts = rest.splitn(2, '/');
    let host = parts.next().unwrap_or_default().to_ascii_lowercase();
    let path = parts.next().unwrap_or_default();
    if host != "huggingface.co" && host != "www.huggingface.co" {
        return Err(ImportError::UnsupportedHost(host));
    }
    if path.contains('?') || path.contains('#') || path.contains('\\') {
        return Err(ImportError::UnusableUrl(
            "paramètres ou caractères interdits".into(),
        ));
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // owner / repo / resolve|blob / revision / file…
    if segments.len() < 5 {
        return Err(ImportError::UnusableUrl("chemin incomplet".into()));
    }
    if segments
        .iter()
        .any(|segment| *segment == ".." || *segment == ".")
    {
        return Err(ImportError::UnusableUrl("chemin relatif".into()));
    }
    let verb = segments[2];
    if verb != "resolve" && verb != "blob" {
        return Err(ImportError::UnusableUrl(format!(
            "attendu resolve ou blob, trouvé {verb}"
        )));
    }
    let file = segments[segments.len() - 1];
    let extension = Path::new(file)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if extension != "bin" && extension != "gguf" {
        return Err(ImportError::UnsupportedExtension(extension));
    }
    if file_name_from_url(raw).is_none() {
        return Err(ImportError::UnusableFileName);
    }
    let mut normalized = segments.clone();
    normalized[2] = "resolve";
    Ok(format!("https://{host}/{}", normalized.join("/")))
}

/// The last path segment of an accepted URL, when it is a safe single
/// component.
pub fn file_name_from_url(raw: &str) -> Option<String> {
    let path = raw.split(['?', '#']).next()?;
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    crate::core::paths::single_component(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn magic_numbers_are_recognised_and_nothing_else() {
        assert_eq!(sniff_format(b"GGUF\x03\x00\x00\x00"), Some(Format::Gguf));
        assert_eq!(sniff_format(b"ggml\x00\x00\x00\x00"), Some(Format::Ggml));
        assert_eq!(sniff_format(b"ggjt\x00\x00\x00\x00"), Some(Format::Ggml));
        assert_eq!(sniff_format(b"ggmf\x00\x00\x00\x00"), Some(Format::Ggml));
        assert_eq!(sniff_format(b"PK\x03\x04"), None);
        assert_eq!(sniff_format(b"\x93NUMPY"), None);
    }

    #[test]
    fn validate_rejects_bad_extension_size_and_header() {
        let dir = tempfile::tempdir().unwrap();

        let missing = validate_model_file(&dir.path().join("nope.bin")).unwrap_err();
        assert_eq!(missing, ImportError::MissingFile);

        let wrong_ext = dir.path().join("model.safetensors");
        write(&wrong_ext, b"gguf");
        assert!(matches!(
            validate_model_file(&wrong_ext),
            Err(ImportError::UnsupportedExtension(_))
        ));

        let tiny = dir.path().join("tiny.bin");
        write(&tiny, b"ggml small");
        assert!(matches!(
            validate_model_file(&tiny),
            Err(ImportError::FileTooSmall(_))
        ));

        let fake = dir.path().join("fake.bin");
        let mut bytes = vec![0u8; (MIN_IMPORT_BYTES as usize) + 8];
        bytes[..4].copy_from_slice(b"JUNK");
        write(&fake, &bytes);
        assert_eq!(validate_model_file(&fake), Err(ImportError::NotAModel));

        let real = dir.path().join("real.gguf");
        let mut bytes = vec![0u8; (MIN_IMPORT_BYTES as usize) + 8];
        bytes[..4].copy_from_slice(b"GGUF");
        write(&real, &bytes);
        assert_eq!(validate_model_file(&real), Ok(Format::Gguf));
    }

    #[test]
    fn hugging_face_resolve_links_are_accepted_and_blob_is_rewritten() {
        let resolve =
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin";
        assert_eq!(normalize_hugging_face_url(resolve).unwrap(), resolve);

        let blob = "https://huggingface.co/owner/repo/blob/main/model.Q4_K_M.gguf";
        assert_eq!(
            normalize_hugging_face_url(blob).unwrap(),
            "https://huggingface.co/owner/repo/resolve/main/model.Q4_K_M.gguf"
        );

        let www = "https://www.huggingface.co/owner/repo/resolve/main/model.gguf";
        assert_eq!(
            normalize_hugging_face_url(www).unwrap(),
            "https://www.huggingface.co/owner/repo/resolve/main/model.gguf"
        );
    }

    #[test]
    fn hostile_or_wrong_links_are_refused() {
        assert_eq!(
            normalize_hugging_face_url("http://huggingface.co/a/b/resolve/main/x.bin").unwrap_err(),
            ImportError::InsecureUrl
        );
        assert!(matches!(
            normalize_hugging_face_url("https://evil.example.com/a/b/resolve/main/x.bin"),
            Err(ImportError::UnsupportedHost(_))
        ));
        assert!(matches!(
            normalize_hugging_face_url("https://huggingface.co/a/b/resolve/main/x.safetensors"),
            Err(ImportError::UnsupportedExtension(_))
        ));
        assert!(matches!(
            normalize_hugging_face_url("https://huggingface.co/a/b/raw/main/x.bin"),
            Err(ImportError::UnusableUrl(_))
        ));
        assert!(matches!(
            normalize_hugging_face_url("https://huggingface.co/a/b/resolve/main/../../x.bin"),
            Err(ImportError::UnusableUrl(_))
        ));
        assert!(matches!(
            normalize_hugging_face_url("https://huggingface.co/a/b/resolve/main/x.bin?download=1"),
            Err(ImportError::UnusableUrl(_))
        ));
    }

    #[test]
    fn file_names_come_from_the_url_and_stay_safe() {
        assert_eq!(
            file_name_from_url("https://huggingface.co/a/b/resolve/main/model.gguf").as_deref(),
            Some("model.gguf")
        );
        assert_eq!(
            file_name_from_url("https://huggingface.co/a/b/resolve/main/%2e%2e%2fmodel.gguf"),
            None
        );
        assert_eq!(
            file_name_from_url("https://huggingface.co/a/b/resolve/main/x.zip"),
            None
        );
    }
}
