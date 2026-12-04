// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The one memory search engine: **EmbeddingGemma 2** (Q8_0 GGUF, 768-d) and
//! its optional image encoder (mmproj). Same ids, URLs, target files and
//! truncation guards as the host app's own search engine, so a file installed
//! by either is the file the other sees.
//!
//! Also the read side a settings page needs without running the engine: where
//! each file stands on disk and in either download queue ([`status`]), the
//! row state derived from it plus the stored memory choices ([`engine_state`]),
//! and the explicit redownload of a broken file ([`redownload`]).
//!
//! Plain data only; wording belongs to the caller.

use std::path::PathBuf;

use munrel_install::{
    ArtifactDescriptor, InstallPlan, InstallStep, InstallTarget, InstallationStatus,
    InstallationStrategy, PathRef, ResourceDescriptor,
};
use munrel_models::{
    ModelCapability, ModelDescriptor, ModelInstallState, ModelKind, RuntimeDescriptor,
};

use crate::peer::{InstallOutcome, PeerError, PrimaryView};
use crate::{ModelRoots, ModelService};

/// Id of the text model.
pub const MODEL_ID: &str = "embeddinggemma-2";
pub const DISPLAY_NAME: &str = "EmbeddingGemma 2 (Q8_0)";
/// Embedding width of the text model.
pub const DIMENSION: usize = 768;
pub const FILE_NAME: &str = "embeddinggemma-2-Q8_0.gguf";
pub const URL: &str =
    "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/main/embeddinggemma-2-Q8_0.gguf";
/// Truncation guard: a smaller file is a broken download.
pub const MIN_BYTES: u64 = 250_000_000;
/// Published size, shown before the download (about 296 MB).
pub const APPROX_BYTES: u64 = 296_000_000;

pub const MMPROJ_ID: &str = "embeddinggemma-2-mmproj";
pub const MMPROJ_DISPLAY_NAME: &str = "EmbeddingGemma 2 image encoder (Q8_0)";
pub const MMPROJ_FILE_NAME: &str = "mmproj-embeddinggemma-2-Q8_0.gguf";
pub const MMPROJ_URL: &str =
    "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/main/mmproj-embeddinggemma-2-Q8_0.gguf";
/// Truncation guard: a smaller file is a broken download.
pub const MMPROJ_MIN_BYTES: u64 = 450_000_000;
/// Published size (about 529 MB).
pub const MMPROJ_APPROX_BYTES: u64 = 529_000_000;

/// Builds the descriptor of one GGUF file in the embedding family directory.
fn gguf_descriptor(
    id: &str,
    display_name: &str,
    file_name: &str,
    url: &str,
    min_size: u64,
    roots: &ModelRoots,
) -> ModelDescriptor {
    let target = roots.family_dir(ModelKind::Embedding).join(file_name);
    ModelDescriptor {
        id: id.to_string(),
        display_name: display_name.to_string(),
        kind: ModelKind::Embedding,
        provider: None,
        family: Some("embed".to_string()),
        capabilities: vec![ModelCapability::Cpu],
        resource: ResourceDescriptor {
            resource_id: id.to_string(),
            display_name: display_name.to_string(),
            artifacts: vec![ArtifactDescriptor::new("model", url, file_name)],
            target: InstallTarget::file(target),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![
                    InstallStep::Move {
                        from: PathRef::artifact("model"),
                        to: PathRef::target_root(),
                    },
                    InstallStep::VerifyFile {
                        path: PathRef::target_root(),
                        min_size: Some(min_size),
                        checksum: None,
                    },
                ]),
            },
            metadata: serde_json::json!({
                "kind": ModelKind::Embedding,
                "family": "embed",
                "modelId": id,
                "dimension": DIMENSION,
            }),
        },
        runtime: RuntimeDescriptor::new("embed"),
        size_bytes: None,
        companion_ids: Vec::new(),
    }
}

/// The text model (the search engine itself).
pub fn gemma2_descriptor(roots: &ModelRoots) -> ModelDescriptor {
    gguf_descriptor(MODEL_ID, DISPLAY_NAME, FILE_NAME, URL, MIN_BYTES, roots)
}

/// The multimodal projector (only needed to index images / audio).
pub fn mmproj_descriptor(roots: &ModelRoots) -> ModelDescriptor {
    gguf_descriptor(
        MMPROJ_ID,
        MMPROJ_DISPLAY_NAME,
        MMPROJ_FILE_NAME,
        MMPROJ_URL,
        MMPROJ_MIN_BYTES,
        roots,
    )
}

/// Registers both descriptors on `service` (idempotent upsert).
pub fn register(service: &ModelService) {
    let roots = service.roots().clone();
    service.upsert_descriptor(gemma2_descriptor(&roots));
    service.upsert_descriptor(mmproj_descriptor(&roots));
}

fn min_bytes(model_id: &str) -> u64 {
    if model_id == MMPROJ_ID {
        MMPROJ_MIN_BYTES
    } else {
        MIN_BYTES
    }
}

/// Where a file stands on disk, against its truncation guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Missing,
    /// On disk but below the truncation guard.
    Truncated,
    Ok,
}

pub fn file_status(size: Option<u64>, min: u64) -> FileStatus {
    match size {
        None => FileStatus::Missing,
        Some(n) if n < min => FileStatus::Truncated,
        Some(_) => FileStatus::Ok,
    }
}

/// Where one of the two files stands, here and in the primary app.
#[derive(Debug, Clone, PartialEq)]
pub struct FileView {
    pub model_id: String,
    pub path: PathBuf,
    pub file: FileStatus,
    /// Size on disk (0 when missing).
    pub size_bytes: u64,
    /// Being installed: `Some(percent)` (percent unknown = `None`).
    pub busy: Option<Option<f32>>,
    /// The download runs in the primary app (its queue, read-only here).
    pub by_primary: bool,
    /// Our last install of it failed (the error text).
    pub failed: Option<String>,
}

/// Disk + both queues for `model_id` ([`MODEL_ID`] or [`MMPROJ_ID`]). Blocking (stat).
pub fn status(
    service: Option<&ModelService>,
    primary: &PrimaryView,
    roots: &ModelRoots,
    model_id: &str,
) -> FileView {
    let file_name = if model_id == MMPROJ_ID {
        MMPROJ_FILE_NAME
    } else {
        FILE_NAME
    };
    let path = roots.family_dir(ModelKind::Embedding).join(file_name);
    let size = std::fs::metadata(&path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    let ours = service.map(|s| s.state_of(model_id));
    let (mut busy, mut by_primary, mut failed) = (None, false, None);
    if let Some(state) = ours.as_ref() {
        if state.installation.is_busy() {
            let from_step = match &state.installation {
                ModelInstallState::Installation {
                    progress: Some(p), ..
                } => p.percent,
                _ => None,
            };
            busy = Some(
                state
                    .download
                    .as_ref()
                    .and_then(|d| d.percent())
                    .or(from_step),
            );
        } else if let ModelInstallState::Installation {
            status: InstallationStatus::Failed,
            ..
        } = &state.installation
        {
            failed = Some(state.error.clone().unwrap_or_default());
        }
    }
    if busy.is_none() {
        if let Some(percent) = primary.busy(model_id) {
            busy = Some(percent);
            by_primary = true;
        }
    }
    FileView {
        model_id: model_id.to_string(),
        path,
        file: file_status(size, min_bytes(model_id)),
        size_bytes: size.unwrap_or(0),
        busy,
        by_primary,
        failed,
    }
}

/// The engine row's one state, seen from outside the memory service's process:
/// "active" = file verified, not switched off, and the stored selection is
/// Gemma 2 — what the service serves at start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EngineState {
    NotDownloaded,
    Downloading {
        percent: Option<f32>,
    },
    /// File verified, but switched off or not selected yet.
    Downloaded,
    Active,
    /// The file is there but truncated: only a redownload fixes it.
    Broken,
    /// Our download failed (retry = download again).
    Failed,
}

/// `enabled`: `memory/embedding_enabled` (None = never chosen, automatic setup).
/// `selected`: `memory/embedding_active_config` is the Gemma 2 selection.
pub fn engine_state(view: &FileView, enabled: Option<bool>, selected: bool) -> EngineState {
    if let Some(percent) = view.busy {
        return EngineState::Downloading { percent };
    }
    match view.file {
        FileStatus::Ok if enabled != Some(false) && selected => EngineState::Active,
        FileStatus::Ok => EngineState::Downloaded,
        FileStatus::Truncated => EngineState::Broken,
        FileStatus::Missing if view.failed.is_some() => EngineState::Failed,
        FileStatus::Missing => EngineState::NotDownloaded,
    }
}

/// Is the stored `memory/embedding_active_config` the Gemma 2 selection
/// (an older `model_type` field included)?
pub fn is_gemma2_selection(stored: Option<&serde_json::Value>) -> bool {
    let Some(v) = stored else { return false };
    let local = match v.get("provider").and_then(|p| p.as_str()) {
        Some(p) => p == "local",
        None => v.get("model_type").and_then(|p| p.as_str()) == Some("local"),
    };
    local
        && v.get("model_id").and_then(|m| m.as_str()) == Some(MODEL_ID)
        && v.get("dimension").and_then(|d| d.as_u64()) == Some(DIMENSION as u64)
}

/// Downloads `model_id` (guarded against the primary's queue; a file already on
/// disk is adopted, never fetched again).
pub async fn download(
    service: &ModelService,
    primary: &PrimaryView,
    model_id: &str,
) -> Result<InstallOutcome, PeerError> {
    register(service);
    crate::peer::install_guarded(service, primary, model_id).await
}

/// Explicit redownload: the only path that deletes the file and fetches it
/// again. Refused while the primary downloads it.
pub async fn redownload(
    service: &ModelService,
    primary: &PrimaryView,
    model_id: &str,
) -> Result<(), PeerError> {
    register(service);
    let descriptor = service
        .descriptor(model_id)
        .ok_or_else(|| PeerError::UnknownModel(model_id.into()))?;
    if primary.busy(model_id).is_some() {
        return Err(PeerError::PrimaryBusy(descriptor.display_name));
    }
    let state = service.state_of(model_id);
    if state.installation.is_busy() {
        return Ok(());
    }
    if state.is_installed() {
        service.remove_model(model_id).await?;
    }
    let path = descriptor.resource.target.path.clone();
    if path.is_file() {
        std::fs::remove_file(&path)
            .map_err(|e| PeerError::Failed(format!("{}: {e}", path.display())))?;
    }
    service.install_model(model_id).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(file: FileStatus) -> FileView {
        FileView {
            model_id: MODEL_ID.into(),
            path: PathBuf::from("/m/embed/x.gguf"),
            file,
            size_bytes: 0,
            busy: None,
            by_primary: false,
            failed: None,
        }
    }

    #[test]
    fn file_status_guards_truncation() {
        assert_eq!(file_status(None, MIN_BYTES), FileStatus::Missing);
        assert_eq!(file_status(Some(10), MIN_BYTES), FileStatus::Truncated);
        assert_eq!(file_status(Some(MIN_BYTES), MIN_BYTES), FileStatus::Ok);
    }

    #[test]
    fn states() {
        assert_eq!(
            engine_state(&view(FileStatus::Missing), None, false),
            EngineState::NotDownloaded
        );
        assert_eq!(
            engine_state(&view(FileStatus::Ok), None, true),
            EngineState::Active
        );
        assert_eq!(
            engine_state(&view(FileStatus::Ok), Some(false), true),
            EngineState::Downloaded
        );
        assert_eq!(
            engine_state(&view(FileStatus::Ok), Some(true), false),
            EngineState::Downloaded
        );
        assert_eq!(
            engine_state(&view(FileStatus::Truncated), None, true),
            EngineState::Broken
        );
        let mut busy = view(FileStatus::Missing);
        busy.busy = Some(Some(40.0));
        assert_eq!(
            engine_state(&busy, None, false),
            EngineState::Downloading {
                percent: Some(40.0)
            }
        );
        let mut failed = view(FileStatus::Missing);
        failed.failed = Some("x".into());
        assert_eq!(engine_state(&failed, None, false), EngineState::Failed);
    }

    #[test]
    fn gemma2_selection() {
        let ok = serde_json::json!({"provider": "local", "model_id": MODEL_ID, "dimension": 768});
        assert!(is_gemma2_selection(Some(&ok)));
        let legacy =
            serde_json::json!({"model_type": "local", "model_id": MODEL_ID, "dimension": 768});
        assert!(is_gemma2_selection(Some(&legacy)));
        assert!(!is_gemma2_selection(Some(
            &serde_json::json!({"provider": "managed"})
        )));
        assert!(!is_gemma2_selection(None));
    }

    #[test]
    fn descriptors_land_in_embed() {
        let roots = ModelRoots::new("/models");
        let d = gemma2_descriptor(&roots);
        assert_eq!(
            d.resource.target,
            InstallTarget::file("/models/embed/embeddinggemma-2-Q8_0.gguf")
        );
        assert_eq!(mmproj_descriptor(&roots).id, MMPROJ_ID);
    }
}
