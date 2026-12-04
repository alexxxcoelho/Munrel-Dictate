// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Catalog types — the one wire shape all frontend surfaces consume — and the
//! local downloadables/downloaded fusion.

use crate::{ModelKind, SourcePolicy};
use serde::{Deserialize, Serialize};

/// Where a catalog entry is sourced from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSource {
    /// Downloadable artifact on disk (or an on-device voice already present).
    Local,
    /// Gateway-provided cloud model.
    Cloud,
    /// User-configured custom endpoint.
    Custom,
}

/// One row of a model catalog. A single flat shape serves every kind — STT
/// models, TTS voices, LLMs — with kind-specific fields left `None`/empty
/// where they do not apply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    /// Display name.
    pub name: String,
    pub kind: ModelKind,
    pub source: ModelSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Artifact filename on disk (`ggml-….bin`, bundle dir name) — what the
    /// app-side downloader keys installation checks on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Engine family (`WhisperCPP`, `Parakeet`, `Diarization`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Legacy grouping used by Settings (`stt` | `diarization` | `other` …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Voice provider (`system` | `pocket` | …) — TTS voices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Voice quality (`default` | `enhanced` | `premium` | `neural`) — TTS voices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Shared download unit when several selectable rows use the same files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_formatted: Option<String>,
    /// Progress-bar fill, 0-100: how accurate this model is, derived from its
    /// Open ASR Leaderboard word error rate.
    ///
    /// `None` means "not rated" — the model is not an engine, or is absent from
    /// the leaderboard — and MUST render as no bar rather than an empty one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<u8>,
    /// Progress-bar fill, 0-100: how fast this model is, derived logarithmically
    /// from its leaderboard inverse real-time factor. Same `None` rule as
    /// [`Self::accuracy`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<u8>,
    #[serde(default)]
    pub recommended: bool,
    /// What reasoning control this model offers — LLM entries only.
    ///
    /// Not one shared "thinking effort" slider: Anthropic takes
    /// `output_config.effort`, OpenAI a top-level `reasoning_effort`, older
    /// Claude a `budget_tokens` count, and some models reason
    /// unconditionally. See [`crate::thinking`].
    #[serde(
        default,
        skip_serializing_if = "crate::thinking::ThinkingControl::is_none"
    )]
    pub thinking: crate::thinking::ThinkingControl,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Present on disk (local sources) / installed voice pack.
    #[serde(default)]
    pub installed: bool,
    /// Currently the active model/voice for its kind.
    #[serde(default)]
    pub active: bool,
    /// Can THIS build actually load it?
    ///
    /// Which engine adapters were compiled in differs per platform (iOS links
    /// transcribe.cpp without the ort/silero subtree; Linux links no
    /// transcribe.cpp backend yet), so the same catalog row is usable on one
    /// machine and not another. Reporting it here keeps every surface from
    /// restating the rule in its own language and drifting from the loader.
    ///
    /// Defaults to `true`: a kind whose producer has no opinion (TTS voices,
    /// LLM entries) must not read as unusable.
    #[serde(default = "default_true")]
    pub runnable: bool,
    /// Live installation/download/runtime state, when the caller has a
    /// `ModelService` to project it from.
    ///
    /// `installed`/`active` above stay for compatibility with the surfaces
    /// that predate it: `installed` is exactly
    /// `state.installation == Installed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::state::ModelState>,
}

fn default_true() -> bool {
    true
}

impl ModelEntry {
    /// Minimal constructor; fill the optional fields with struct update
    /// syntax at the call site.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        kind: ModelKind,
        source: ModelSource,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            source,
            description: None,
            file_name: None,
            family: None,
            category: None,
            provider: None,
            quality: None,
            size_bytes: None,
            install_id: None,
            size_formatted: None,
            accuracy: None,
            speed: None,
            recommended: false,
            // Derived from the name: an LLM entry gets its real control in
            // `with_thinking_from_name`, everything else stays `None`.
            thinking: crate::thinking::ThinkingControl::None,
            languages: Vec::new(),
            tags: Vec::new(),
            installed: false,
            active: false,
            // Usable unless the producer says otherwise — the STT catalog is
            // the only one with a per-platform engine story to tell.
            runnable: true,
            state: None,
        }
    }
}

/// The resolved catalog for one kind: policy + entries. This is the response
/// of the `get_model_catalog(kind)` command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub kind: ModelKind,
    pub policy: SourcePolicy,
    pub models: Vec<ModelEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, file_name: Option<&str>) -> ModelEntry {
        ModelEntry {
            file_name: file_name.map(str::to_string),
            ..ModelEntry::new(id, id, ModelKind::Stt, ModelSource::Local)
        }
    }

    #[test]
    fn catalog_serializes_with_kebab_case_kind_and_policy() {
        let catalog = ModelCatalog {
            kind: ModelKind::TtsVoice,
            policy: SourcePolicy::product(ModelKind::TtsVoice),
            models: vec![entry("pocket:fr-estelle", None)],
        };
        let json = serde_json::to_value(&catalog).unwrap();
        assert_eq!(json["kind"], "tts-voice");
        assert_eq!(json["policy"]["local"], true);
        assert_eq!(json["policy"]["cloud"], false);
        assert_eq!(json["models"][0]["id"], "pocket:fr-estelle");
    }
}
