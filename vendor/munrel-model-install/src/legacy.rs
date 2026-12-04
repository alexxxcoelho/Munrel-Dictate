// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! "Was this already installed by an earlier installer?"
//!
//! Models installed by an earlier downloader are invisible to `munrel-install`'s
//! registry: the truth was a marker file, a file extension or an
//! engine-specific layout, with a different check for each. Re-downloading
//! gigabytes on first launch after an update is not an option, so adoption
//! reads those legacy markers once and hands the resource to
//! `InstallationManager::adopt`.
//!
//! This module is deliberately the only place that still knows about
//! `.download_complete`. The registry owns install state after adoption.

use std::path::Path;

use munrel_install::{InstallStep, InstallTargetKind, InstallationStrategy};
use munrel_models::ModelDescriptor;

/// Written by the old multi-file downloader once every file had landed.
pub const LEGACY_DOWNLOAD_MARKER: &str = ".download_complete";

/// Whether an earlier installer would have called this resource installed.
///
/// The layout is read off the descriptor itself — target kind and plan
/// shape — so a new descriptor gets the right check without this
/// function learning about its family.
pub fn legacy_presence(descriptor: &ModelDescriptor) -> bool {
    let target = &descriptor.resource.target;
    match target.kind {
        // Single file (a GGUF, the VAD or the diarizer):
        // present and non-empty, and at least as large as the plan's own
        // truncation guard when it declares one.
        InstallTargetKind::File => match std::fs::metadata(&target.path) {
            Ok(meta) => meta.is_file() && meta.len() >= min_size(descriptor).unwrap_or(1).max(1),
            Err(_) => false,
        },
        InstallTargetKind::Directory => {
            if !target.path.is_dir() {
                return false;
            }
            if extracts_an_archive(descriptor) {
                // Extracted bundles (CoreML encoders, zipped models) never had
                // a marker — the directory being there IS the earlier check.
                return true;
            }
            has_download_marker(&target.path) || nested_marker(&target.path)
        }
    }
}

/// A multi-file bundle whose remote paths are all prefixed with the artifact
/// name lands as `<target>/<name>/…`, and the old downloader wrote its marker
/// to whichever directory it created — check both.
fn nested_marker(target: &Path) -> bool {
    target
        .file_name()
        .map(|name| has_download_marker(&target.join(name)))
        .unwrap_or(false)
}

fn has_download_marker(dir: &Path) -> bool {
    dir.join(LEGACY_DOWNLOAD_MARKER).exists()
}

fn plan_steps(descriptor: &ModelDescriptor) -> &[InstallStep] {
    match &descriptor.resource.strategy {
        InstallationStrategy::Plan { plan } => &plan.steps,
        InstallationStrategy::Custom { .. } => &[],
    }
}

fn min_size(descriptor: &ModelDescriptor) -> Option<u64> {
    plan_steps(descriptor).iter().find_map(|step| match step {
        InstallStep::VerifyFile { min_size, .. } => *min_size,
        _ => None,
    })
}

fn extracts_an_archive(descriptor: &ModelDescriptor) -> bool {
    plan_steps(descriptor)
        .iter()
        .any(|step| matches!(step, InstallStep::Extract { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::from_catalog_row;
    use crate::roots::{ModelRoots, Platform};
    use crate::{builtin, tests_support::row};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, b"x").expect("write");
    }

    #[test]
    fn a_single_file_counts_only_when_it_is_present_and_big_enough() {
        let temp = tempfile::tempdir().expect("tempdir");
        let roots = ModelRoots::new(temp.path());
        let descriptor = from_catalog_row(
            &row(
                "whisper",
                "ggml-base.bin",
                "WhisperCPP",
                "https://h/ggml-base.bin",
            ),
            &roots,
            Platform::Linux,
        )
        .expect("descriptor");

        assert!(!legacy_presence(&descriptor), "nothing on disk yet");
        touch(&descriptor.resource.target.path);
        assert!(legacy_presence(&descriptor), "a non-empty file is present");
    }

    #[test]
    fn an_empty_file_is_not_an_install() {
        let temp = tempfile::tempdir().expect("tempdir");
        let roots = ModelRoots::new(temp.path());
        let descriptor = from_catalog_row(
            &row(
                "whisper",
                "ggml-base.bin",
                "WhisperCPP",
                "https://h/ggml-base.bin",
            ),
            &roots,
            Platform::Linux,
        )
        .expect("descriptor");
        std::fs::create_dir_all(temp.path().join("stt")).expect("mkdir");
        std::fs::write(&descriptor.resource.target.path, b"").expect("write");
        assert!(!legacy_presence(&descriptor));
    }

    #[test]
    fn the_vad_must_clear_its_own_truncation_guard() {
        let temp = tempfile::tempdir().expect("tempdir");
        let descriptor = builtin::silero_vad(&ModelRoots::new(temp.path()));
        touch(&descriptor.resource.target.path);
        assert!(
            !legacy_presence(&descriptor),
            "a 1-byte file must not pass the 2 MB guard the old check applied"
        );
        std::fs::write(&descriptor.resource.target.path, vec![0u8; 2_000_000]).expect("write");
        assert!(legacy_presence(&descriptor));
    }

    #[test]
    fn a_multi_file_bundle_needs_its_download_complete_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let roots = ModelRoots::new(temp.path());
        let mut catalog_row = row("cohere", "cohere-bundle", "Cohere", "https://hf/owner/repo");
        catalog_row.context = Some(r#"["config.json","model.gguf"]"#.to_string());
        let descriptor =
            from_catalog_row(&catalog_row, &roots, Platform::Linux).expect("descriptor");

        std::fs::create_dir_all(&descriptor.resource.target.path).expect("mkdir");
        assert!(
            !legacy_presence(&descriptor),
            "an unfinished bundle directory is not an install"
        );
        touch(&descriptor.resource.target.path.join(LEGACY_DOWNLOAD_MARKER));
        assert!(legacy_presence(&descriptor));
    }

    #[test]
    fn a_nested_bundle_marker_is_found_one_level_down() {
        let temp = tempfile::tempdir().expect("tempdir");
        let roots = ModelRoots::new(temp.path());
        let mut catalog_row = row("nemo", "nemo-bundle", "Nemotron", "https://hf/owner/repo");
        catalog_row.context = Some(r#"["nemo-bundle/model.gguf"]"#.to_string());
        let descriptor =
            from_catalog_row(&catalog_row, &roots, Platform::Linux).expect("descriptor");

        let outer = &descriptor.resource.target.path;
        std::fs::create_dir_all(outer.join("nemo-bundle")).expect("mkdir");
        assert!(!legacy_presence(&descriptor));
        touch(&outer.join("nemo-bundle").join(LEGACY_DOWNLOAD_MARKER));
        assert!(legacy_presence(&descriptor));
    }

    #[test]
    fn an_extracted_coreml_encoder_counts_as_soon_as_its_directory_exists() {
        let temp = tempfile::tempdir().expect("tempdir");
        let roots = ModelRoots::new(temp.path());
        let descriptor = crate::descriptor::companion_descriptor_coreml(
            &row(
                "whisper",
                "ggml-base.bin",
                "WhisperCPP",
                "https://example.com/models/ggml-base.bin",
            ),
            &roots,
        )
        .expect("coreml companion");

        assert!(!legacy_presence(&descriptor));
        std::fs::create_dir_all(&descriptor.resource.target.path).expect("mkdir");
        assert!(legacy_presence(&descriptor));
    }
}
