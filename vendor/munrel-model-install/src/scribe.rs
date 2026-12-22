// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Strict conversion for the gateway-served Scribe companion.

use crate::ModelRoots;
use munrel_install::{
    ArtifactDescriptor, Checksum, InstallPlan, InstallStep, InstallTarget, InstallationStrategy,
    PathRef, ResourceDescriptor,
};
use munrel_models::{CatalogRow, ModelCapability, ModelDescriptor, ModelKind, RuntimeDescriptor};

pub const SCRIBE_FAMILY: &str = "BudgieScribe";
pub fn from_catalog_row(row: &CatalogRow, roots: &ModelRoots) -> Option<ModelDescriptor> {
    if row.family.as_deref() != Some(SCRIBE_FAMILY)
        || !is_safe_gguf_name(&row.name)
        || row.id.trim().is_empty()
        || row.size_bytes == 0
    {
        return None;
    }
    let url = row.download_url.as_deref()?.trim();
    if !is_allowed_url(url) {
        return None;
    }
    let url = crate::descriptor::normalize_download_url(url);
    let digest = row.sha256.as_deref()?.trim();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let checksum = Checksum::sha256(digest)?;
    let language = catalog_language(row.languages.as_deref()?)?;
    let display_name = row
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&row.name)
        .to_string();
    let target = roots
        .family_dir(ModelKind::PostProcessing)
        .join(&language)
        .join(&row.name);
    Some(ModelDescriptor {
        id: row.id.clone(),
        display_name: display_name.clone(),
        kind: ModelKind::PostProcessing,
        provider: None,
        family: row.family.clone(),
        capabilities: vec![ModelCapability::Cpu],
        resource: ResourceDescriptor {
            resource_id: row.id.clone(),
            display_name,
            artifacts: vec![ArtifactDescriptor::new("model", url, &row.name)
                .with_expected_size(row.size_bytes)
                .with_checksum(checksum.clone())],
            target: InstallTarget::file(target),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![
                    InstallStep::Move {
                        from: PathRef::artifact("model"),
                        to: PathRef::target_root(),
                    },
                    InstallStep::VerifyFile {
                        path: PathRef::target_root(),
                        min_size: Some(row.size_bytes),
                        checksum: Some(checksum),
                    },
                ]),
            },
            metadata: serde_json::json!({"kind": ModelKind::PostProcessing, "family": SCRIBE_FAMILY, "modelId": row.id, "languages": [language]}),
        },
        runtime: RuntimeDescriptor::new("budgie-scribe"),
        size_bytes: Some(row.size_bytes),
        companion_ids: Vec::new(),
    })
}

/// Every catalogue row this conversion accepts, as descriptors, ordered by
/// target path then id.
pub fn descriptors(rows: &[CatalogRow], roots: &ModelRoots) -> Vec<ModelDescriptor> {
    let mut out: Vec<ModelDescriptor> = rows
        .iter()
        .filter_map(|row| from_catalog_row(row, roots))
        .collect();
    out.sort_by(|a, b| {
        a.resource
            .target
            .path
            .cmp(&b.resource.target.path)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// `fr-CH` / `fr_CH` / `FR` → `fr`.
pub fn canonical_language(language: &str) -> String {
    language
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// First catalogue language of a Scribe descriptor.
pub fn descriptor_language(descriptor: &ModelDescriptor) -> Option<String> {
    descriptor
        .resource
        .metadata
        .get("languages")?
        .as_array()?
        .first()?
        .as_str()
        .map(canonical_language)
}

/// The language model to install when Scribe is on and none is installed:
/// the dictation language, else French, else the first.
pub fn preferred<'a>(
    descriptors: &'a [ModelDescriptor],
    language: &str,
) -> Option<&'a ModelDescriptor> {
    let language = canonical_language(language);
    descriptors
        .iter()
        .find(|d| descriptor_language(d).as_deref() == Some(language.as_str()))
        .or_else(|| {
            descriptors
                .iter()
                .find(|d| descriptor_language(d).as_deref() == Some("fr"))
        })
        .or_else(|| descriptors.first())
}

/// Registers the Scribe catalogue (replacing every post-processing row: an
/// empty answer revokes stale ones) and adopts the languages
/// already on disk. Returns the registered descriptors.
pub async fn publish_catalog(
    service: &crate::ModelService,
    rows: &[CatalogRow],
) -> Vec<ModelDescriptor> {
    let list = descriptors(rows, service.roots());
    service.replace_catalog(ModelKind::PostProcessing, list.clone());
    service.adopt_all_present().await;
    service.verify_installed_checksums().await;
    list
}

/// The cleanup-language rows of a peer app (installed first): the
/// catalogue rows this conversion accepts with their install state, or with no
/// catalogue the languages the primary installed. `languages` holds the one
/// language of each model (catalogue rows carry a plain `fr`, which the
/// generic row reader does not parse).
pub fn peer_rows(
    service: Option<&crate::ModelService>,
    primary: &crate::peer::PrimaryView,
    catalog: &[CatalogRow],
) -> Vec<crate::peer::ModelRow> {
    let roots = service.map(|s| s.roots().clone()).unwrap_or_default();
    let dir = roots.family_dir(ModelKind::PostProcessing);
    let mut rows = crate::peer::model_rows(
        service,
        primary,
        catalog,
        |row| from_catalog_row(row, &roots).is_some(),
        &dir,
    );
    for row in &mut rows {
        if !row.languages.is_empty() {
            continue;
        }
        let from_catalog = catalog
            .iter()
            .find(|c| c.id == row.id)
            .and_then(|c| from_catalog_row(c, &roots))
            .and_then(|d| descriptor_language(&d));
        let from_disk = || {
            primary
                .installed
                .iter()
                .find(|r| r.resource_id == row.id)
                .and_then(|r| {
                    r.target
                        .path
                        .strip_prefix(&dir)
                        .ok()
                        .map(|p| p.to_path_buf())
                })
                .and_then(|p| {
                    p.components()
                        .next()
                        .map(|c| canonical_language(&c.as_os_str().to_string_lossy()))
                })
        };
        if let Some(code) = from_catalog.or_else(from_disk) {
            row.languages = vec![code];
        }
    }
    rows
}

fn is_safe_gguf_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains(['/', '\\', '\0'])
        && name != "."
        && name != ".."
        && name.to_ascii_lowercase().ends_with(".gguf")
        && std::path::Path::new(name)
            .file_name()
            .is_some_and(|part| part == name)
}

fn catalog_language(raw: &str) -> Option<String> {
    // Current gateway rows carry a plain ISO code (`fr`). Keep accepting the
    // older JSON-array representation used by existing catalog fixtures.
    let code = match serde_json::from_str::<Vec<String>>(raw) {
        Ok(codes) if codes.len() == 1 => codes.into_iter().next()?,
        Ok(_) => return None,
        Err(_) => raw.to_string(),
    };
    let normalized = code.trim().replace('_', "-").to_ascii_lowercase();
    let mut parts = normalized.split('-');
    let primary = parts.next()?;
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if let Some(region) = parts.next() {
        if region.len() != 2 || !region.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
    }
    if parts.next().is_some() {
        return None;
    }
    Some(normalized)
}

fn is_allowed_url(url: &str) -> bool {
    url.starts_with("https://")
        || (cfg!(test)
            && (url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row() -> CatalogRow {
        CatalogRow {
            id: "gateway-row-id".into(),
            name: "scribe-v8-Q4_K_M.gguf".into(),
            title: Some("BudgieScribe V8".into()),
            family: Some(SCRIBE_FAMILY.into()),
            download_url: Some("https://downloads.example/scribe-v8.gguf".into()),
            sha256: Some("35b440ee60a465deab81dda71dc67b419175e76b0efbc702079fbd226827afe9".into()),
            size_bytes: 396_704_576,
            languages: Some(r#"["fr"]"#.into()),
            ..CatalogRow::default()
        }
    }
    #[test]
    fn gateway_identity_and_delivery_metadata_pass_through() {
        let row = row();
        let d = from_catalog_row(&row, &ModelRoots::new("/models")).unwrap();
        assert_eq!(d.id, row.id);
        assert_eq!(d.resource.resource_id, row.id);
        assert_eq!(d.resource.artifacts[0].url, row.download_url.unwrap());
        assert_eq!(d.resource.artifacts[0].expected_size, Some(row.size_bytes));
        assert_eq!(
            d.resource.artifacts[0].checksum,
            Checksum::sha256(row.sha256.as_deref().unwrap())
        );
    }
    #[test]
    fn changed_gateway_checksum_changes_the_descriptor() {
        let mut row = row();
        row.sha256 =
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
        let d = from_catalog_row(&row, &ModelRoots::new("/models")).unwrap();
        assert_eq!(
            d.resource.artifacts[0].checksum,
            Checksum::sha256(row.sha256.as_deref().unwrap())
        );
    }
    #[test]
    fn multilingual_rows_have_distinct_language_targets() {
        let french = from_catalog_row(&row(), &ModelRoots::new("/models")).unwrap();
        let mut german_row = row();
        german_row.id = "german-row".into();
        german_row.languages = Some(r#"["de"]"#.into());
        let german = from_catalog_row(&german_row, &ModelRoots::new("/models")).unwrap();
        assert!(french
            .resource
            .target
            .path
            .ends_with("post-processing/fr/scribe-v8-Q4_K_M.gguf"));
        assert!(german
            .resource
            .target
            .path
            .ends_with("post-processing/de/scribe-v8-Q4_K_M.gguf"));
        assert_eq!(
            german.resource.metadata["languages"],
            serde_json::json!(["de"])
        );
    }
    #[test]
    fn plain_gateway_language_and_legacy_json_array_are_supported() {
        let mut plain = row();
        plain.languages = Some("fr".into());
        let plain = from_catalog_row(&plain, &ModelRoots::new("/models")).unwrap();
        assert_eq!(
            plain.resource.metadata["languages"],
            serde_json::json!(["fr"])
        );

        let legacy = from_catalog_row(&row(), &ModelRoots::new("/models")).unwrap();
        assert_eq!(
            legacy.resource.metadata["languages"],
            serde_json::json!(["fr"])
        );
    }
    #[test]
    fn preferred_language_falls_back_to_french_then_first() {
        let roots = ModelRoots::new("/models");
        let mut german = row();
        german.id = "de-row".into();
        german.languages = Some("de".into());
        let list = descriptors(&[german, row()], &roots);
        assert_eq!(list.len(), 2);
        assert_eq!(
            preferred(&list, "de-CH").map(|d| d.id.as_str()),
            Some("de-row")
        );
        assert_eq!(
            preferred(&list, "it").map(|d| d.id.as_str()),
            Some("gateway-row-id")
        );
        assert_eq!(descriptor_language(&list[0]).as_deref(), Some("de"));
    }
    #[test]
    fn unsafe_or_unverified_rows_are_rejected() {
        let mut unsafe_name = row();
        unsafe_name.name = "../private.gguf".into();
        assert!(from_catalog_row(&unsafe_name, &ModelRoots::new("/models")).is_none());
        let mut invalid_language = row();
        invalid_language.languages = Some(r#"["../../fr"]"#.into());
        assert!(from_catalog_row(&invalid_language, &ModelRoots::new("/models")).is_none());
        let mut unhashed = row();
        unhashed.sha256 = None;
        assert!(from_catalog_row(&unhashed, &ModelRoots::new("/models")).is_none());
    }

    #[tokio::test]
    async fn changed_catalog_checksum_flags_update_available_and_backfills_legacy() {
        let temp = tempfile::tempdir().unwrap();
        let roots = ModelRoots::new(temp.path().join("models"));
        let downloads = munrel_download::DownloadManager::builder()
            .work_dir(temp.path().join("downloads"))
            .build()
            .await
            .unwrap();
        let installs = munrel_install::InstallationManager::builder()
            .staging_root(temp.path().join("staging"))
            .installation_root(roots.root())
            .downloads(downloads.clone())
            .build()
            .await
            .unwrap();
        let service = crate::ModelService::builder()
            .downloads(downloads)
            .installations(installs)
            .roots(roots.clone())
            .build()
            .unwrap();

        let bytes = b"hello";
        // sha256("hello")
        let actual_sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let mut r = row();
        r.size_bytes = bytes.len() as u64;
        r.languages = Some("fr".into());
        r.sha256 = Some(actual_sha.into());
        let d = from_catalog_row(&r, &roots).unwrap();
        std::fs::create_dir_all(d.resource.target.path.parent().unwrap()).unwrap();
        std::fs::write(&d.resource.target.path, bytes).unwrap();

        // Publish with matching checksum -> adopted and up to date.
        publish_catalog(&service, &[r.clone()]).await;
        assert!(!service.has_update(&r.id));
        let rows_ok = peer_rows(
            Some(&service),
            &crate::peer::PrimaryView::default(),
            &[r.clone()],
        );
        assert_eq!(rows_ok[0].state, crate::peer::RowState::Installed);
        assert!(rows_ok[0].is_installed());
        assert!(rows_ok[0].removable);

        // Publish with a new checksum -> update available.
        let mut updated = r.clone();
        updated.sha256 = Some("1".repeat(64));
        publish_catalog(&service, &[updated.clone()]).await;
        assert!(service.has_update(&updated.id));
        let rows_upd = peer_rows(
            Some(&service),
            &crate::peer::PrimaryView::default(),
            &[updated.clone()],
        );
        assert_eq!(rows_upd[0].state, crate::peer::RowState::UpdateAvailable);
        assert!(rows_upd[0].is_installed());
        assert!(rows_upd[0].removable);

        // Calling peer::update triggers a reinstall attempt (fails here since URL is unreachable,
        // or starts a download job). Verify it does not return AlreadyInstalled.
        let outcome = crate::peer::update(&service, &updated.id).await;
        assert!(!matches!(
            outcome,
            Ok(crate::peer::InstallOutcome::AlreadyInstalled)
        ));
    }
}
