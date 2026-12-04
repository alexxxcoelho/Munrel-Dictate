// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Where installed models live.
//!
//! One shared tree under `~/.munrel/models`, split by family directory. The
//! layout is the one earlier installers wrote, because descriptors must
//! reproduce existing installs byte-for-byte at the same paths.
//!
//! ```text
//! ~/.munrel/models/
//!     stt/    ggml-large-v3-turbo.bin, silero_vad.onnx, cohere-bundle/, …
//!     tts/    pocket/fr/, pocket/en/
//!     embed/  embeddinggemma-2-Q8_0.gguf
//!     llm/    (no local install today — see `descriptor::from_catalog_row`)
//! ```

use std::path::{Path, PathBuf};

use munrel_models::ModelKind;

use crate::error::ModelError;

/// The OS a descriptor is being built for. Passed explicitly rather than read
/// from `cfg!` so the platform-specific rules (the macOS CoreML companion)
/// are testable on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
}

impl Platform {
    /// The platform this binary runs on. Anything that is not macOS or
    /// Windows is treated as Linux: the only platform-dependent rule today
    /// (CoreML) is macOS-only.
    pub fn current() -> Self {
        match std::env::consts::OS {
            "macos" => Self::MacOs,
            "windows" => Self::Windows,
            _ => Self::Linux,
        }
    }
}

/// The installation roots handed to descriptors and to
/// `InstallationManager::installation_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoots {
    pub models_root: PathBuf,
}

impl ModelRoots {
    pub fn new(models_root: impl Into<PathBuf>) -> Self {
        Self {
            models_root: models_root.into(),
        }
    }

    /// The directory name one kind's artifacts live in. Note `Embedding` maps
    /// to `embed` and `TtsVoice` to `tts`: these are the directory names on
    /// disk today, not the kind's wire spelling.
    pub fn family_segment(kind: ModelKind) -> &'static str {
        match kind {
            ModelKind::Stt => "stt",
            ModelKind::TtsVoice => "tts",
            ModelKind::Embedding => "embed",
            ModelKind::Llm => "llm",
            ModelKind::PostProcessing => "post-processing",
        }
    }

    pub fn family_dir(&self, kind: ModelKind) -> PathBuf {
        self.models_root.join(Self::family_segment(kind))
    }

    pub fn root(&self) -> &Path {
        &self.models_root
    }
}

impl ModelRoots {
    /// `~/.munrel/models`, or an error when the home directory cannot be
    /// resolved.
    ///
    /// Prefer this to [`ModelRoots::default`] wherever the failure can be
    /// reported: the roots are what bounds every install, and a *relative*
    /// root would be interpreted against the process's working directory —
    /// which for a desktop app is `/` on macOS and wherever the launcher
    /// happened to be on Linux.
    pub fn try_default() -> Result<Self, ModelError> {
        let home = dirs::home_dir().ok_or(ModelError::MissingDependency("a home directory"))?;
        if !home.is_absolute() {
            return Err(ModelError::MissingDependency("an absolute home directory"));
        }
        Ok(Self::new(munrel_paths::data_path("models")))
    }
}

impl Default for ModelRoots {
    /// `~/.munrel/models`.
    ///
    /// When the home directory cannot be resolved this falls back to an
    /// **absolute** path under the system temporary directory and logs an
    /// error — never a relative one, which would silently root every install
    /// at the process's working directory. Callers that can surface the
    /// failure should use [`ModelRoots::try_default`] instead.
    fn default() -> Self {
        match Self::try_default() {
            Ok(roots) => roots,
            Err(error) => {
                let fallback = std::env::temp_dir().join("munrel-models");
                tracing::error!(
                    %error,
                    fallback = %fallback.display(),
                    "no usable home directory: models will be installed under the temporary \
                     directory; set the roots explicitly"
                );
                Self::new(fallback)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_maps_to_its_on_disk_directory_name() {
        let roots = ModelRoots::new("/models");
        assert_eq!(
            roots.family_dir(ModelKind::Stt),
            PathBuf::from("/models/stt")
        );
        assert_eq!(
            roots.family_dir(ModelKind::TtsVoice),
            PathBuf::from("/models/tts")
        );
        assert_eq!(
            roots.family_dir(ModelKind::Embedding),
            PathBuf::from("/models/embed")
        );
        assert_eq!(
            roots.family_dir(ModelKind::Llm),
            PathBuf::from("/models/llm")
        );
    }

    #[test]
    fn the_default_root_is_the_shared_munrel_models_tree() {
        let roots = ModelRoots::default();
        assert!(roots.root().ends_with("models"));
        assert!(roots
            .root()
            .parent()
            .map(|p| p.ends_with("_system"))
            .unwrap_or(false));
    }

    /// A relative root would be resolved against the process's working
    /// directory — a different tree for every launcher, and one an install
    /// must never be bounded by.
    #[test]
    fn the_default_root_is_always_absolute() {
        assert!(
            ModelRoots::default().root().is_absolute(),
            "the fallback root must be absolute"
        );
        if let Ok(roots) = ModelRoots::try_default() {
            assert!(roots.root().is_absolute());
        }
    }
}
