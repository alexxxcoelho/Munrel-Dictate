// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Pinned offline descriptors for local speech and recognition models.

use munrel_install::{
    ArtifactDescriptor, Checksum, InstallPlan, InstallStep, InstallTarget, InstallationStrategy,
    PathRef, ResourceDescriptor,
};
use munrel_models::{ModelCapability, ModelDescriptor, ModelKind, RuntimeDescriptor};

pub use crate::pocket::pocket_language_packs;
use crate::roots::ModelRoots;

// --- Silero VAD -------------------------------------------------------------

/// Stable id of the voice-activity detector every STT pipeline gates on.
pub const SILERO_VAD_ID: &str = "silero-vad";
pub const SILERO_VAD_FILE_NAME: &str = "silero_vad.onnx";
/// Immutable v5 release tag of the official repo (master carries v6+, whose
/// bytes — and hash — differ).
const SILERO_VAD_URL: &str =
    "https://github.com/snakers4/silero-vad/raw/v5.1.2/src/silero_vad/data/silero_vad.onnx";
const SILERO_VAD_SHA256: &str = "2623a2953f6ff3d2c1e61740c6cdb7168133479b267dfef114a4a3cc5bdd788f";
/// Guard against truncated downloads: the real file is ~2.3 MB.
pub const SILERO_VAD_MIN_BYTES: u64 = 2_000_000;

// --- Sortformer diarizer ----------------------------------------------------

/// Stable id of the built-in diarizer. A `Diarization` catalog row keeps its
/// own row id but installs to the same target file — see
/// `ModelService::installed_by_target`.
pub const SORTFORMER_DIARIZER_ID: &str = "sortformer-diarizer";
pub const SORTFORMER_FILE_NAME: &str = "diar_streaming_sortformer_4spk-v2.1-Q8_0.gguf";
const SORTFORMER_URL: &str = "https://huggingface.co/handy-computer/diar_streaming_sortformer_4spk-v2.1-gguf/resolve/main/diar_streaming_sortformer_4spk-v2.1-Q8_0.gguf";
const SORTFORMER_SHA256: &str = "a5dacdc650790266c7a362e54e6bf51952015487edaa606c4e11632bc32442a9";
/// Exact published size.
const SORTFORMER_BYTES: u64 = 139_310_336;
/// Guard against truncated downloads.
pub const SORTFORMER_MIN_BYTES: u64 = 130_000_000;

/// The voice-activity detector. Small (~2.3 MB) and hash-pinned, so a
/// truncated or replaced file is caught before it is committed.
pub fn silero_vad(roots: &ModelRoots) -> ModelDescriptor {
    let target = roots.family_dir(ModelKind::Stt).join(SILERO_VAD_FILE_NAME);
    let checksum = Checksum::sha256(SILERO_VAD_SHA256);
    let mut artifact = ArtifactDescriptor::new("model", SILERO_VAD_URL, SILERO_VAD_FILE_NAME);
    if let Some(checksum) = checksum.clone() {
        artifact = artifact.with_checksum(checksum);
    }

    ModelDescriptor {
        id: SILERO_VAD_ID.to_string(),
        display_name: "Silero VAD".to_string(),
        kind: ModelKind::Stt,
        provider: None,
        family: Some("SileroVAD".to_string()),
        capabilities: vec![ModelCapability::Companion, ModelCapability::Cpu],
        resource: ResourceDescriptor {
            resource_id: SILERO_VAD_ID.to_string(),
            display_name: "Silero VAD".to_string(),
            artifacts: vec![artifact],
            target: InstallTarget::file(target),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![
                    InstallStep::Move {
                        from: PathRef::artifact("model"),
                        to: PathRef::target_root(),
                    },
                    InstallStep::VerifyFile {
                        path: PathRef::target_root(),
                        min_size: Some(SILERO_VAD_MIN_BYTES),
                        checksum,
                    },
                ]),
            },
            metadata: serde_json::json!({
                "kind": ModelKind::Stt,
                "family": "SileroVAD",
                "modelId": SILERO_VAD_ID,
            }),
        },
        runtime: RuntimeDescriptor::new("silero-vad"),
        size_bytes: None,
        companion_ids: Vec::new(),
    }
}

/// NVIDIA Sortformer v2 on transcribe.cpp's GGUF container — who is speaking,
/// which Whisper cannot tell us.
pub fn sortformer_diarizer(roots: &ModelRoots) -> ModelDescriptor {
    let target = roots.family_dir(ModelKind::Stt).join(SORTFORMER_FILE_NAME);
    let checksum = Checksum::sha256(SORTFORMER_SHA256);
    let mut artifact = ArtifactDescriptor::new("model", SORTFORMER_URL, SORTFORMER_FILE_NAME)
        .with_expected_size(SORTFORMER_BYTES);
    if let Some(checksum) = checksum.clone() {
        artifact = artifact.with_checksum(checksum);
    }

    ModelDescriptor {
        id: SORTFORMER_DIARIZER_ID.to_string(),
        display_name: "Sortformer speaker diarization".to_string(),
        kind: ModelKind::Stt,
        provider: None,
        family: Some("Diarization".to_string()),
        capabilities: vec![
            ModelCapability::Companion,
            ModelCapability::SpeakerDiarization,
            ModelCapability::Gpu,
            ModelCapability::Cpu,
        ],
        resource: ResourceDescriptor {
            resource_id: SORTFORMER_DIARIZER_ID.to_string(),
            display_name: "Sortformer speaker diarization".to_string(),
            artifacts: vec![artifact],
            target: InstallTarget::file(target),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![
                    InstallStep::Move {
                        from: PathRef::artifact("model"),
                        to: PathRef::target_root(),
                    },
                    InstallStep::VerifyFile {
                        path: PathRef::target_root(),
                        min_size: Some(SORTFORMER_MIN_BYTES),
                        checksum,
                    },
                ]),
            },
            metadata: serde_json::json!({
                "kind": ModelKind::Stt,
                "family": "Diarization",
                "modelId": SORTFORMER_DIARIZER_ID,
            }),
        },
        runtime: RuntimeDescriptor::new("Diarization"),
        size_bytes: Some(SORTFORMER_BYTES),
        companion_ids: Vec::new(),
    }
}

/// The built-ins every app should register before serving model states, so
/// companions resolve and adoption can see them.
pub fn defaults(roots: &ModelRoots) -> Vec<ModelDescriptor> {
    let mut descriptors = vec![silero_vad(roots), sortformer_diarizer(roots)];
    descriptors.extend(pocket_language_packs(roots));
    descriptors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scribe_is_not_a_builtin_default() {
        assert!(defaults(&ModelRoots::new("/models"))
            .iter()
            .all(|descriptor| {
                descriptor.family.as_deref() != Some(crate::scribe::SCRIBE_FAMILY)
            }));
    }

    #[test]
    fn the_vad_lands_at_the_path_the_old_downloader_used() {
        let descriptor = silero_vad(&ModelRoots::new("/models"));
        assert_eq!(
            descriptor.resource.target,
            InstallTarget::file("/models/stt/silero_vad.onnx")
        );
        assert!(descriptor.is_companion());
        // Truncation guard and digest both survive into the plan.
        let InstallationStrategy::Plan { plan } = &descriptor.resource.strategy else {
            panic!("the VAD installs through a plan");
        };
        assert!(matches!(
            plan.steps.last(),
            Some(InstallStep::VerifyFile {
                min_size: Some(2_000_000),
                checksum: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn the_diarizer_keeps_its_pinned_size_and_digest() {
        let descriptor = sortformer_diarizer(&ModelRoots::new("/models"));
        assert_eq!(descriptor.id, SORTFORMER_DIARIZER_ID);
        assert_eq!(
            descriptor.resource.target,
            InstallTarget::file("/models/stt/diar_streaming_sortformer_4spk-v2.1-Q8_0.gguf")
        );
        let artifact = &descriptor.resource.artifacts[0];
        assert_eq!(artifact.expected_size, Some(139_310_336));
        assert!(artifact.checksum.is_some());
    }
}
