// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Munrel model collections — the single vocabulary for every model/voice
//! catalog surface in the host application (settings, import, onboarding,
//! editors).
//!
//! # Boundary
//!
//! This crate owns the **types and the sourcing policy**:
//! - [`ModelKind`] — the collection kinds,
//! - [`SourcePolicy`] — which sources (local / cloud / BYO key / BYO endpoint)
//!   a kind may use, resolved from *static product decision × license
//!   entitlements × user config* (see [`SourcePolicy::resolve`]),
//! - [`ModelEntry`] / [`ModelCatalog`] — the one wire shape every UI consumes,
//! - [`merge_local_catalog`] — the downloadables/downloaded fusion,
//! - [`ModelDescriptor`] — how a model becomes files on disk, expressed in
//!   `munrel-install`'s vocabulary (artifacts, target, install plan),
//! - [`ModelState`] — the live projection (installed / installing / corrupted
//!   + download progress + runtime status) every model row renders.
//!
//! What this crate still does NOT own: turning a gateway catalog row into a
//! descriptor, and driving downloads/installations. Both live one layer up in
//! `munrel-model-install`, which consumes these types.

pub mod catalog;
pub mod descriptor;
pub mod dictation_language;
/// The gateway client's `LocalModel` → [`CatalogRow`], behind the `gateway`
/// feature.
#[cfg(feature = "gateway")]
pub mod gateway;
pub mod pocket;
pub mod policy;
pub mod state;
pub mod thinking;

pub use munrel_install;

pub use catalog::{ModelCatalog, ModelEntry, ModelSource};
pub use descriptor::{CatalogRow, ModelCapability, ModelDescriptor, RuntimeDescriptor};
pub use policy::{Entitlements, SourcePolicy, UserSourceConfig};
pub use state::{DownloadSummary, ModelInstallState, ModelState, RuntimeStatus};

use serde::{Deserialize, Serialize};

/// The model collections of the Munrel suite.
///
/// Serialized in kebab-case (`stt`, `tts-voice`, `llm`, `embedding`) — this is
/// the `kind` argument of the `get_model_catalog(kind)` Tauri command and the
/// payload of the `model-catalog-changed` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelKind {
    Stt,
    TtsVoice,
    Llm,
    Embedding,
    PostProcessing,
}

impl ModelKind {
    pub const ALL: [ModelKind; 5] = [
        ModelKind::Stt,
        ModelKind::TtsVoice,
        ModelKind::Llm,
        ModelKind::Embedding,
        ModelKind::PostProcessing,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ModelKind::Stt => "stt",
            ModelKind::TtsVoice => "tts-voice",
            ModelKind::Llm => "llm",
            ModelKind::Embedding => "embedding",
            ModelKind::PostProcessing => "post-processing",
        }
    }
}

impl std::str::FromStr for ModelKind {
    type Err = UnknownModelKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "post-processing" => Ok(ModelKind::PostProcessing),
            "stt" => Ok(ModelKind::Stt),
            "tts-voice" => Ok(ModelKind::TtsVoice),
            "llm" => Ok(ModelKind::Llm),
            // Accept the plan's short spelling too — the canonical wire form
            // stays "embedding" (what `as_str`/serde emit).
            "embedding" | "embed" => Ok(ModelKind::Embedding),
            other => Err(UnknownModelKind(other.to_string())),
        }
    }
}

impl std::fmt::Display for ModelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for an unrecognized `kind` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownModelKind(pub String);

impl std::fmt::Display for UnknownModelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown model kind '{}' (expected stt | tts-voice | llm | embedding | post-processing)",
            self.0
        )
    }
}

impl std::error::Error for UnknownModelKind {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn kind_round_trips_through_serde_in_kebab_case() {
        for kind in ModelKind::ALL {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            let back: ModelKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
        assert_eq!(
            serde_json::to_string(&ModelKind::TtsVoice).unwrap(),
            "\"tts-voice\""
        );
    }

    #[test]
    fn kind_parses_from_wire_strings_including_the_short_embed_spelling() {
        assert_eq!(ModelKind::from_str("stt").unwrap(), ModelKind::Stt);
        assert_eq!(
            ModelKind::from_str("tts-voice").unwrap(),
            ModelKind::TtsVoice
        );
        assert_eq!(ModelKind::from_str("llm").unwrap(), ModelKind::Llm);
        assert_eq!(
            ModelKind::from_str("embedding").unwrap(),
            ModelKind::Embedding
        );
        assert_eq!(ModelKind::from_str("embed").unwrap(), ModelKind::Embedding);
        assert!(ModelKind::from_str("voice").is_err());
    }
}
