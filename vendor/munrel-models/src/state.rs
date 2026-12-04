// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The live state of a model: is it on disk, is something downloading it, is
//! its runtime loaded.
//!
//! This is a *projection*, never a source of truth. Installation truth lives
//! in `munrel-install`'s registry, transfer truth in `munrel-download`'s job
//! list, runtime truth in the app. [`ModelState`] is what the UI renders, and
//! it is recomputed from those three whenever any of them moves.

use munrel_install::munrel_download::DownloadStatus;
use munrel_install::{InstallationId, InstallationProgress, InstallationStatus};
use serde::{Deserialize, Serialize};

/// Whether the app's runtime currently holds the model in memory. Reported by
/// the app — the model layer never loads anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatus {
    #[default]
    Unloaded,
    Loading,
    Loaded,
    /// Loaded *and* selected as the active model for its kind.
    Active,
    Error,
}

/// Where a model stands with respect to installation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelInstallState {
    /// Nothing on disk and nothing in flight.
    NotInstalled,
    /// An installation is under way (or has failed and can be retried).
    Installation {
        status: InstallationStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<InstallationProgress>,
    },
    /// The installed registry lists it and the target is there.
    Installed,
    /// The registry lists it but the target vanished from disk.
    Corrupted,
}

impl ModelInstallState {
    /// The compatibility flag `ModelEntry::installed` derives from.
    pub fn is_installed(&self) -> bool {
        matches!(self, Self::Installed)
    }

    /// Something is happening right now (a spinner is warranted).
    pub fn is_busy(&self) -> bool {
        match self {
            Self::Installation { status, .. } => !status.is_terminal(),
            _ => false,
        }
    }
}

/// The downloads of one installation, collapsed into a single progress bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub status: DownloadStatus,
    pub bytes_received: u64,
    /// `None` as long as any job of the installation has no announced total —
    /// a partial sum would make the bar jump backwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<u64>,
}

impl DownloadSummary {
    /// 0–100, `None` when the total is unknown.
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes?;
        if total == 0 {
            return Some(100.0);
        }
        Some((self.bytes_received as f64 / total as f64 * 100.0).min(100.0) as f32)
    }
}

/// Everything the UI needs to render one model row's status.
///
/// Wire shape is snake_case like every other catalog/download payload
/// (`ModelEntry`, `DownloadItem`) — one convention across the model surfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelState {
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<DownloadSummary>,
    pub installation: ModelInstallState,
    #[serde(default)]
    pub runtime: RuntimeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<InstallationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ModelState {
    /// The state of a model nothing has ever touched.
    pub fn not_installed(model_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            download: None,
            installation: ModelInstallState::NotInstalled,
            runtime: RuntimeStatus::Unloaded,
            installation_id: None,
            error: None,
        }
    }

    pub fn is_installed(&self) -> bool {
        self.installation.is_installed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_state_serializes_with_a_state_tag() {
        let json = serde_json::to_value(ModelInstallState::NotInstalled).expect("serialize");
        assert_eq!(json["state"], "not_installed");

        let running = ModelInstallState::Installation {
            status: InstallationStatus::WaitingForDownloads,
            progress: None,
        };
        let json = serde_json::to_value(&running).expect("serialize");
        assert_eq!(json["state"], "installation");
        assert_eq!(json["status"], "waiting_for_downloads");
        assert!(running.is_busy());
        assert!(!running.is_installed());

        let back: ModelInstallState = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, running);
    }

    #[test]
    fn a_failed_installation_is_not_busy() {
        let failed = ModelInstallState::Installation {
            status: InstallationStatus::Failed,
            progress: None,
        };
        assert!(!failed.is_busy());
    }

    #[test]
    fn model_state_is_camel_case_on_the_wire() {
        let state = ModelState {
            download: Some(DownloadSummary {
                status: DownloadStatus::Downloading,
                bytes_received: 50,
                total_bytes: Some(200),
                speed_bps: Some(10),
                eta_seconds: Some(15),
            }),
            installation_id: Some(InstallationId::from("inst-1")),
            ..ModelState::not_installed("whisper-large-v3")
        };
        let json = serde_json::to_value(&state).expect("serialize");
        assert_eq!(json["model_id"], "whisper-large-v3");
        assert_eq!(json["installation_id"], "inst-1");
        assert_eq!(json["download"]["status"], "downloading");
        assert_eq!(json["runtime"], "unloaded");
        assert_eq!(
            state.download.as_ref().and_then(DownloadSummary::percent),
            Some(25.0)
        );
    }

    #[test]
    fn an_untouched_model_serializes_without_optional_noise() {
        let json = serde_json::to_value(ModelState::not_installed("m")).expect("serialize");
        assert!(json.get("download").is_none());
        assert!(json.get("error").is_none());
        assert!(json.get("installation_id").is_none());
    }
}
