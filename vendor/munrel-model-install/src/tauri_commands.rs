// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Shared Tauri commands for downloads, installations and models.
//!
//! Register them in an app's `invoke_handler`, put a [`ModelService`] in
//! managed state, and call [`spawn_model_event_bridge`] once at setup:
//!
//! ```ignore
//! app.manage(service.clone());
//! munrel_model_install::tauri_commands::spawn_model_event_bridge(service, app.handle().clone());
//! ```
//!
//! Errors are stringified: Tauri's IPC has no room for the layered error
//! enums, and the frontend renders messages, not variants.

use std::path::PathBuf;

use munrel_download::{
    DownloadId, DownloadItem, DownloadManagerConfig, DownloadPriority, DownloadRequest,
};
use munrel_install::{Installation, InstallationId};
use munrel_models::ModelState;
use tauri::{AppHandle, Emitter, Runtime, State};
use tokio::sync::broadcast;

use crate::reveal::{download_reveal_target, reveal};
use crate::service::{ModelEvent, ModelService};

/// Tauri event names. One per layer, so a UI can subscribe to exactly what it
/// renders.
pub const DOWNLOAD_EVENT: &str = "download:event";
pub const INSTALLATION_EVENT: &str = "installation:event";
pub const MODEL_STATE_EVENT: &str = "model:state";

// ---------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------

/// Queue an arbitrary download on behalf of the webview.
///
/// **Only safe when the app built its `DownloadManager` with at least one
/// [`allowed_root`](munrel_download::DownloadManagerBuilder::allowed_root).**
/// The `request` comes from the frontend and names its own destination path,
/// so without a configured bound this command is a "write any file anywhere"
/// primitive for anything that can reach the IPC bridge. It therefore refuses
/// outright while `downloads().allowed_roots()` is empty, rather than trusting
/// every caller to have remembered.
#[tauri::command]
pub async fn queue_download(
    state: State<'_, ModelService>,
    request: DownloadRequest,
) -> Result<DownloadId, String> {
    let downloads = state.downloads();
    if downloads.allowed_roots().is_empty() {
        return Err(
            "queue_download is disabled: this app's DownloadManager was built without any \
             allowed_root, so a destination chosen by the webview could name any path on disk"
                .to_string(),
        );
    }
    downloads.queue(request).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_download(
    state: State<'_, ModelService>,
    id: DownloadId,
) -> Result<Option<DownloadItem>, String> {
    Ok(state.downloads().get(&id))
}

#[tauri::command]
pub async fn list_downloads(state: State<'_, ModelService>) -> Result<Vec<DownloadItem>, String> {
    Ok(state.downloads().list())
}

#[tauri::command]
pub async fn pause_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .pause(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn resume_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .resume(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .cancel(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn retry_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .retry(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_download_priority(
    state: State<'_, ModelService>,
    id: DownloadId,
    priority: DownloadPriority,
) -> Result<(), String> {
    state
        .downloads()
        .set_priority(&id, priority)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn force_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .force(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remove_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    state
        .downloads()
        .remove(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn clear_finished_downloads(state: State<'_, ModelService>) -> Result<usize, String> {
    Ok(state.downloads().clear_finished().await)
}

#[tauri::command]
pub async fn get_download_manager_config(
    state: State<'_, ModelService>,
) -> Result<DownloadManagerConfig, String> {
    Ok(state.downloads().config())
}

#[tauri::command]
pub async fn update_download_manager_config(
    state: State<'_, ModelService>,
    config: DownloadManagerConfig,
) -> Result<(), String> {
    state
        .downloads()
        .update_config(config)
        .await
        .map_err(|e| e.to_string())
}

/// Show a *completed* download's destination in the OS file manager.
///
/// Only `Completed` qualifies: for every other status the destination is a
/// path the manager has not written yet, and revealing it would open whatever
/// happens to be there — or the user's home directory, by way of the parent
/// fallback. When the file has since been moved or deleted, its parent
/// directory is opened instead.
#[tauri::command]
pub async fn reveal_download(state: State<'_, ModelService>, id: DownloadId) -> Result<(), String> {
    let item = state
        .downloads()
        .get(&id)
        .ok_or_else(|| format!("unknown download {id}"))?;
    reveal(download_reveal_target(&item)?).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Installations
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn list_installations(
    state: State<'_, ModelService>,
) -> Result<Vec<Installation>, String> {
    Ok(state.installations().list())
}

#[tauri::command]
pub async fn get_installation(
    state: State<'_, ModelService>,
    id: InstallationId,
) -> Result<Option<Installation>, String> {
    Ok(state.installations().get(&id))
}

#[tauri::command]
pub async fn retry_installation(
    state: State<'_, ModelService>,
    id: InstallationId,
) -> Result<(), String> {
    state
        .retry_installation(&id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancel_installation(
    state: State<'_, ModelService>,
    id: InstallationId,
) -> Result<(), String> {
    state
        .cancel_installation(&id)
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

/// Install a model and its companions. Returns the installation id so the UI
/// can address retry/cancel without waiting for an event.
#[tauri::command]
pub async fn install_model(
    state: State<'_, ModelService>,
    model_id: String,
    reinstall: Option<bool>,
) -> Result<InstallationId, String> {
    state
        .install_model_with(&model_id, reinstall.unwrap_or(false))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remove_model(state: State<'_, ModelService>, model_id: String) -> Result<(), String> {
    state
        .remove_model(&model_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_model_state(
    state: State<'_, ModelService>,
    model_id: String,
) -> Result<ModelState, String> {
    Ok(state.state_of(&model_id))
}

#[tauri::command]
pub async fn list_model_states(state: State<'_, ModelService>) -> Result<Vec<ModelState>, String> {
    Ok(state.states())
}

/// Show an **installed** model's target in the OS file manager.
///
/// Falling back to the descriptor's target for a model that is not installed
/// would reveal a path nothing has written — in practice its parent, i.e. the
/// whole `models/<family>/` directory — for any id the webview cares to name.
/// A model that is not installed has nothing to show.
#[tauri::command]
pub async fn reveal_model(state: State<'_, ModelService>, model_id: String) -> Result<(), String> {
    let path: PathBuf = state
        .installed_path(&model_id)
        .ok_or_else(|| format!("model {model_id} is not installed"))?;
    reveal(&path).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Event bridge
// ---------------------------------------------------------------------------

/// Forward the three event streams to the webview.
///
/// Payloads are the serialized enums themselves — `DownloadEvent`,
/// `InstallationEvent`, [`ModelEvent`] — so the TypeScript types mirror the
/// Rust ones with no translation layer in between.
pub fn spawn_model_event_bridge<R: Runtime>(service: ModelService, app: AppHandle<R>) {
    let downloads = service.downloads().clone();
    let installations = service.installations().clone();

    // A lagging webview must not tear the bridge down: dropped events are
    // recoverable (the UI re-reads `list_downloads` / `list_model_states`),
    // a closed channel is not.
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut events = downloads.subscribe();
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let _ = app.emit(DOWNLOAD_EVENT, &event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut events = installations.subscribe();
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let _ = app.emit(INSTALLATION_EVENT, &event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    tauri::async_runtime::spawn(async move {
        let mut events = service.subscribe();
        loop {
            match events.recv().await {
                // The payload IS the `ModelState` (it carries `model_id`):
                // the same shape `list_model_states` returns, so the frontend
                // folds snapshot and events with one type.
                Ok(ModelEvent::StateChanged { state, .. }) => {
                    let _ = app.emit(MODEL_STATE_EVENT, &state);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}
