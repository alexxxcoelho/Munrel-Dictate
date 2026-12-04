// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! One transactional installation per language. All of its speakers reuse
//! the same model and tokenizer, with a separate precomputed state per voice.

use munrel_install::{
    ArtifactDescriptor, Checksum, InstallPlan, InstallStep, InstallTarget, InstallationStrategy,
    PathRef, ResourceDescriptor,
};
use munrel_models::{
    pocket::{languages, Asset, Language, REVISION},
    ModelCapability, ModelDescriptor, ModelKind, RuntimeDescriptor,
};

use crate::ModelRoots;

const NOTICES: &str = include_str!("../../munrel-models/src/pocket-notices.md");

fn language_pack(language: &Language, roots: &ModelRoots) -> ModelDescriptor {
    let id = language.install_id();
    let title = format!("Kyutai Pocket TTS ({})", language.locale);
    let base = format!("https://huggingface.co/kyutai/pocket-tts-without-voice-cloning/resolve/{REVISION}/languages/{}", language.upstream);
    let mut artifacts = Vec::new();
    let mut steps = Vec::new();
    let mut total_size = 0;
    let mut add = |remote: &str, local: &str, asset: &Asset| {
        let checksum = Checksum::Sha256(asset.sha256.clone());
        artifacts.push(
            ArtifactDescriptor::new(local, format!("{base}/{remote}"), local)
                .with_expected_size(asset.size)
                .with_checksum(checksum.clone()),
        );
        steps.push(InstallStep::Move {
            from: PathRef::artifact(local),
            to: PathRef::target(local),
        });
        steps.push(InstallStep::VerifyFile {
            path: PathRef::target(local),
            min_size: Some(asset.size),
            checksum: Some(checksum),
        });
        total_size += asset.size;
    };
    add("model.safetensors", "model.safetensors", &language.model);
    add("tokenizer.json", "tokenizer.json", &language.tokenizer);
    for voice in &language.voices {
        let file = format!("{}.safetensors", voice.slug);
        add(
            &format!("embeddings/{file}"),
            &format!("voices/{file}"),
            &voice.embedding,
        );
    }
    steps.push(InstallStep::WriteFile {
        path: PathRef::target("NOTICE.md"),
        contents: NOTICES.into(),
    });
    ModelDescriptor {
        id: id.clone(),
        display_name: title.clone(),
        kind: ModelKind::TtsVoice,
        provider: Some("pocket".into()),
        family: Some("tts".into()),
        capabilities: vec![ModelCapability::Cpu],
        resource: ResourceDescriptor {
            resource_id: id.clone(),
            display_name: title,
            artifacts,
            target: InstallTarget::directory(
                roots
                    .family_dir(ModelKind::TtsVoice)
                    .join("pocket")
                    .join(&language.code),
            ),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(steps),
            },
            metadata: serde_json::json!({ "kind": ModelKind::TtsVoice, "family": "tts", "modelId": id, "languages": [&language.locale] }),
        },
        runtime: RuntimeDescriptor::new("pocket"),
        size_bytes: Some(total_size),
        companion_ids: vec![],
    }
}

pub fn pocket_language_packs(roots: &ModelRoots) -> Vec<ModelDescriptor> {
    languages()
        .iter()
        .map(|language| language_pack(language, roots))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_voices_in_a_language_share_one_verified_checkpoint_and_vocabulary() {
        let roots = ModelRoots::new("/models");
        let packs = pocket_language_packs(&roots);
        assert_eq!(packs.len(), 7);
        for (pack, language) in packs.iter().zip(languages()) {
            assert_eq!(pack.id, language.install_id());
            assert_eq!(
                pack.resource.target.path,
                roots.root().join("tts/pocket").join(&language.code)
            );
            let files = &pack.resource.artifacts;
            assert_eq!(files.len(), 2 + language.voices.len());
            assert_eq!(files[0].file_name, "model.safetensors");
            assert_eq!(files[1].file_name, "tokenizer.json");
            assert_eq!(
                pack.size_bytes,
                Some(files.iter().map(|file| file.expected_size.unwrap()).sum())
            );
            for (voice, file) in language.voices.iter().zip(&files[2..]) {
                assert_eq!(file.file_name, format!("voices/{}.safetensors", voice.slug));
                assert!(file.url.ends_with(&format!(
                    "/languages/{}/embeddings/{}.safetensors",
                    language.upstream, voice.slug
                )));
            }
            assert!(files
                .iter()
                .all(|file| file.url.contains(REVISION) && file.checksum.is_some()));
        }
    }
}
