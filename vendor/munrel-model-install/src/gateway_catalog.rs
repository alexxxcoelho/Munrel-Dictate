// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The STT catalogue from the gateway (`/api/local-models`), without Tauri.
//!
//! One request per family, in family order, deduplicated by id ('Cohere' and
//! 'cohere' match the same rows — the column uses a case-insensitive
//! collation). Behind the `gateway` feature.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use munrel_gateway_client::{
    GatewayClient, InMemoryTokenStore, LocalModel, LocalModelsQuery, TokenPair,
};
use munrel_models::CatalogRow;

pub use crate::families::{COMPANION_FAMILIES, STT_FAMILIES, TTS_FAMILIES};

/// A row the user can pick (as opposed to a companion).
pub fn is_selectable_stt(row: &CatalogRow) -> bool {
    row.family
        .as_deref()
        .is_some_and(|f| STT_FAMILIES.contains(&f))
}

/// A client bound to `access_token` WITHOUT a refresh token: a rejected token
/// surfaces as `Unauthorized` and is never refreshed. For a process that must not
/// rotate another app's session (a failed refresh deletes the stored tokens).
pub async fn read_only_client(base_url: impl Into<String>, access_token: String) -> GatewayClient {
    let tokens = InMemoryTokenStore::new();
    tokens
        .seed(TokenPair {
            access_token,
            refresh_token: String::new(),
            token_type: None,
            expires_in: None,
        })
        .await;
    GatewayClient::new(base_url, Arc::new(tokens))
}

/// Every STT + companion row, in family order, deduplicated by id. Fails as a
/// whole so a partial catalogue never replaces a good cache.
pub async fn fetch_stt_rows(client: Arc<GatewayClient>) -> Result<Vec<CatalogRow>, String> {
    let mut set = tokio::task::JoinSet::new();
    for (index, family) in STT_FAMILIES
        .iter()
        .chain(COMPANION_FAMILIES.iter())
        .enumerate()
    {
        let client = client.clone();
        let family = family.to_string();
        set.spawn(async move {
            let query = LocalModelsQuery {
                family: Some(family),
                ..Default::default()
            };
            (
                index,
                client
                    .local_models(Some(&query))
                    .await
                    .map_err(|e| e.to_string()),
            )
        });
    }
    let mut batches: Vec<(usize, Vec<LocalModel>)> = Vec::new();
    while let Some(joined) = set.join_next().await {
        let (index, result) = joined.map_err(|e| e.to_string())?;
        batches.push((index, result?));
    }
    batches.sort_by_key(|(index, _)| *index);
    Ok(dedupe(batches.into_iter().flat_map(|(_, models)| models)))
}

/// The voice-engine rows, one request per family. Fails as a whole so a
/// partial catalogue never replaces a good cache.
pub async fn fetch_tts_rows(client: &GatewayClient) -> Result<Vec<CatalogRow>, String> {
    let mut models = Vec::new();
    for family in TTS_FAMILIES {
        let query = LocalModelsQuery {
            family: Some(family.to_string()),
            ..Default::default()
        };
        models.extend(
            client
                .local_models(Some(&query))
                .await
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(dedupe(models.into_iter()))
}

/// The Scribe language rows: one request for the family; rows
/// [`crate::scribe::from_catalog_row`] rejects are dropped. A successful empty
/// answer is authoritative (it revokes stale languages).
pub async fn fetch_scribe_rows(
    client: &GatewayClient,
    roots: &crate::ModelRoots,
) -> Result<Vec<CatalogRow>, String> {
    let query = LocalModelsQuery {
        family: Some(crate::scribe::SCRIBE_FAMILY.to_string()),
        ..Default::default()
    };
    let models = client
        .local_models(Some(&query))
        .await
        .map_err(|e| e.to_string())?;
    Ok(dedupe(models.into_iter())
        .into_iter()
        .filter(|row| crate::scribe::from_catalog_row(row, roots).is_some())
        .collect())
}

fn dedupe(models: impl Iterator<Item = LocalModel>) -> Vec<CatalogRow> {
    let mut seen = HashSet::new();
    models
        .filter(|m| seen.insert(m.id.clone()))
        .map(|m| CatalogRow::from(&m))
        .collect()
}

/// Last catalogue seen, for offline starts. `None` when absent or unreadable.
pub fn load_cached_rows(path: &Path) -> Option<Vec<CatalogRow>> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Atomic write (temporary file + rename).
pub fn save_cached_rows(path: &Path, rows: &[CatalogRow]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(rows).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, family: &str) -> CatalogRow {
        CatalogRow {
            id: id.into(),
            name: id.into(),
            family: Some(family.into()),
            ..Default::default()
        }
    }

    #[test]
    fn companions_are_not_selectable() {
        assert!(is_selectable_stt(&row("a", "WhisperCPP")));
        assert!(!is_selectable_stt(&row("v", "VAD")));
        assert!(!is_selectable_stt(&CatalogRow::default()));
    }

    #[test]
    fn cache_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/stt-catalog.json");
        assert!(load_cached_rows(&path).is_none());
        save_cached_rows(&path, &[row("a", "Cohere")]).unwrap();
        assert_eq!(load_cached_rows(&path).unwrap(), vec![row("a", "Cohere")]);
    }
}
