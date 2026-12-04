// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What a model *is*, expressed in the installation layer's vocabulary.
//!
//! A [`ModelDescriptor`] is the complete answer to "how does this model get
//! onto disk, and where does its runtime find it?". It carries a
//! [`munrel_install::ResourceDescriptor`] — artifacts, target, installation
//! strategy — so nothing downstream ever has to branch on the model's kind or
//! family to install it. Producing a descriptor from a gateway catalog row is
//! the job of `munrel-model-install`; this crate only defines the shape.

use munrel_install::ResourceDescriptor;
use serde::{Deserialize, Serialize};

use crate::ModelKind;

/// Neutral catalog row — the shape the gateway's `/api/local-models` serves.
///
/// Apps convert their gateway client's `LocalModel` (or an equivalent row
/// type) into this; the model layer never imports the gateway client, so the
/// catalog transport stays replaceable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRow {
    pub id: String,
    /// Artifact key: the file name on disk for single-file models, the bundle
    /// directory name for multi-file ones.
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Engine family (`WhisperCPP`, `Cohere`, `Diarization`, `tts`, `embed`…).
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size_bytes: u64,
    /// Either a JSON array of repo-relative paths, or a JSON array of
    /// `{url,name,sha256?}` objects. Anything else is ignored.
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// JSON array of language codes, as a string. Absent = no restriction.
    #[serde(default)]
    pub languages: Option<String>,
    #[serde(default)]
    pub speed: Option<u8>,
    #[serde(default)]
    pub accuracy: Option<u8>,
    #[serde(default)]
    pub recommended: Option<bool>,
    #[serde(default)]
    pub size_formatted: Option<String>,
}

/// What a model can do. Purely descriptive: nothing here changes how the
/// model is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelCapability {
    Multilingual,
    Timestamps,
    Streaming,
    SpeakerDiarization,
    VoiceCloning,
    Gpu,
    Cpu,
    /// Installed alongside another model (VAD, diarizer, CoreML encoder) and
    /// never offered to the user as a choice of its own.
    Companion,
}

/// How the app's runtime loads the installed target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDescriptor {
    /// The engine key the app maps to an implementation (`WhisperCPP`,
    /// `pocket`, `embed`…). Descriptors carry the catalog's raw family here;
    /// resolving it to an engine is the app's business.
    pub engine: String,
    /// Path relative to the installed target when the loadable entry is not
    /// the target itself (nested HuggingFace bundles).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

impl RuntimeDescriptor {
    pub fn new(engine: impl Into<String>) -> Self {
        Self {
            engine: engine.into(),
            entry: None,
        }
    }

    pub fn with_entry(mut self, entry: impl Into<String>) -> Self {
        self.entry = Some(entry.into());
        self
    }
}

/// One installable model: identity and UI metadata, plus the resource that
/// puts it on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelDescriptor {
    /// Stable model id — what the UI and `ModelService` address. Usually the
    /// catalog row id; pinned for built-ins (`silero-vad`, `pocket`).
    pub id: String,
    pub display_name: String,
    /// UI category. Companions of an STT model are `Stt` too.
    pub kind: ModelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
    /// Artifacts + target + strategy: the whole installation procedure.
    pub resource: ResourceDescriptor,
    pub runtime: RuntimeDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Resource ids installed alongside this model (VAD, diarizer, CoreML
    /// encoder). They are separate descriptors, requested *after* the model,
    /// their failures are non-fatal, and they are never user-selectable.
    #[serde(default)]
    pub companion_ids: Vec<String>,
}

impl ModelDescriptor {
    pub fn has_capability(&self, capability: ModelCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// A companion is installed on behalf of another model and never shown as
    /// a row of its own.
    pub fn is_companion(&self) -> bool {
        self.has_capability(ModelCapability::Companion)
    }

    /// The id the installation layer knows this model by.
    pub fn resource_id(&self) -> &str {
        &self.resource.resource_id
    }

    /// Installed location of the loadable entry: the target, plus
    /// [`RuntimeDescriptor::entry`] when the target is a bundle directory.
    pub fn entry_path(&self) -> std::path::PathBuf {
        match &self.runtime.entry {
            Some(entry) => self.resource.target.path.join(entry),
            None => self.resource.target.path.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use munrel_install::{
        ArtifactDescriptor, InstallPlan, InstallStep, InstallTarget, InstallationStrategy, PathRef,
    };

    fn descriptor() -> ModelDescriptor {
        ModelDescriptor {
            id: "m".into(),
            display_name: "M".into(),
            kind: ModelKind::Stt,
            provider: None,
            family: Some("WhisperCPP".into()),
            capabilities: vec![ModelCapability::Cpu, ModelCapability::Companion],
            resource: ResourceDescriptor {
                resource_id: "m".into(),
                display_name: "M".into(),
                artifacts: vec![ArtifactDescriptor::new("model", "http://x/m.bin", "m.bin")],
                target: InstallTarget::directory("/models/stt/m"),
                strategy: InstallationStrategy::Plan {
                    plan: InstallPlan::new(vec![InstallStep::Move {
                        from: PathRef::artifact("model"),
                        to: PathRef::target_root(),
                    }]),
                },
                metadata: serde_json::json!({ "kind": "stt" }),
            },
            runtime: RuntimeDescriptor::new("WhisperCPP").with_entry("m"),
            size_bytes: Some(12),
            companion_ids: vec!["silero-vad".into()],
        }
    }

    #[test]
    fn entry_path_joins_the_runtime_entry_onto_the_target() {
        assert_eq!(
            descriptor().entry_path(),
            std::path::PathBuf::from("/models/stt/m/m")
        );
    }

    #[test]
    fn a_descriptor_round_trips_through_serde() {
        let original = descriptor();
        let json = serde_json::to_value(&original).expect("serialize");
        assert_eq!(json["kind"], "stt");
        assert_eq!(json["capabilities"][1], "companion");
        assert_eq!(json["runtime"]["engine"], "WhisperCPP");
        let back: ModelDescriptor = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, original);
        assert!(back.is_companion());
    }
}
