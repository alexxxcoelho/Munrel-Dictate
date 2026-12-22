// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Vocabulary of the installation engine: what a resource is made of
//! (artifacts), where it goes (target), how staged artifacts become the
//! installed resource (strategy: a declarative plan or a named custom
//! installer), and the installation state machine.
//!
//! Nothing here is model-specific. A "resource" is any set of files that
//! must be fetched and then turned into a final on-disk layout.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use munrel_download::Checksum;
use munrel_download::DownloadId;

/// Opaque identifier of one installation attempt (a UUID v4 string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstallationId(pub String);

impl InstallationId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for InstallationId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for InstallationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for InstallationId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// One file the resource needs, fetched into `staging/<id>/artifacts/<file_name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDescriptor {
    /// Unique inside the descriptor; the key used by [`PathRef::Artifact`].
    pub id: String,
    pub url: String,
    /// Relative path inside the staging `artifacts/` directory. May contain
    /// `/` for nested layouts; never `..`, never absolute.
    pub file_name: String,
    #[serde(default)]
    pub expected_size: Option<u64>,
    #[serde(default)]
    pub checksum: Option<Checksum>,
    /// `false`: the installation proceeds even if this download fails (the
    /// artifact is then simply absent from staging).
    #[serde(default = "default_true")]
    pub required: bool,
}

fn default_true() -> bool {
    true
}

impl ArtifactDescriptor {
    pub fn new(
        id: impl Into<String>,
        url: impl Into<String>,
        file_name: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            url: url.into(),
            file_name: file_name.into(),
            expected_size: None,
            checksum: None,
            required: true,
        }
    }

    pub fn with_expected_size(mut self, size: u64) -> Self {
        self.expected_size = Some(size);
        self
    }

    pub fn with_checksum(mut self, checksum: Checksum) -> Self {
        self.checksum = Some(checksum);
        self
    }

    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

/// Whether the installed resource is a single file or a directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallTargetKind {
    File,
    Directory,
}

/// The final location. Must resolve inside one of the manager's
/// installation roots (checked at request time).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallTarget {
    pub path: PathBuf,
    pub kind: InstallTargetKind,
}

impl InstallTarget {
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            kind: InstallTargetKind::File,
        }
    }

    pub fn directory(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            kind: InstallTargetKind::Directory,
        }
    }
}

/// A path inside one of the three sandboxed roots of an installation.
///
/// - `Artifact { id }` — the downloaded file for that artifact id;
/// - `Work { path }` — scratch space `staging/<id>/work/<path>`;
/// - `Target { path }` — the *transactional* copy of the final target,
///   `staging/<id>/commit/<path>` (`""` = the target itself). Steps never
///   see the real final path; the commit happens once, after the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PathRef {
    Artifact { id: String },
    Work { path: String },
    Target { path: String },
}

impl PathRef {
    pub fn artifact(id: impl Into<String>) -> Self {
        Self::Artifact { id: id.into() }
    }

    pub fn work(path: impl Into<String>) -> Self {
        Self::Work { path: path.into() }
    }

    pub fn target(path: impl Into<String>) -> Self {
        Self::Target { path: path.into() }
    }

    /// The target root itself.
    pub fn target_root() -> Self {
        Self::Target {
            path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArchiveFormat {
    /// Detected from the file name (`.zip`, `.tar.gz`/`.tgz`, `.tar`).
    Auto,
    Zip,
    TarGz,
    Tar,
}

/// One declarative operation of an [`InstallPlan`]. The set is deliberately
/// small.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum InstallStep {
    /// Rename (or copy+delete across devices). Parent directories are created.
    Move {
        from: PathRef,
        to: PathRef,
    },
    Copy {
        from: PathRef,
        to: PathRef,
    },
    /// Unpack an archive; entries escaping `into` are rejected.
    Extract {
        archive: PathRef,
        into: PathRef,
        #[serde(default = "ArchiveFormat::auto")]
        format: ArchiveFormat,
        /// Leading path components dropped from every entry (like `tar --strip-components`).
        #[serde(default)]
        strip_components: u32,
    },
    CreateDirectory {
        path: PathRef,
    },
    Delete {
        path: PathRef,
    },
    VerifyFile {
        path: PathRef,
        #[serde(default)]
        min_size: Option<u64>,
        #[serde(default)]
        checksum: Option<Checksum>,
    },
    VerifyDirectory {
        path: PathRef,
        /// Relative entries that must exist under `path`.
        required_entries: Vec<String>,
    },
    WriteFile {
        path: PathRef,
        contents: String,
    },
    /// Run a validator registered by name (see `InstallerRegistry`). The
    /// installation is `Validating` while it runs.
    Validate {
        validator: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

impl ArchiveFormat {
    fn auto() -> Self {
        Self::Auto
    }
}

impl InstallStep {
    /// Short human label used for progress (`"Extracting"`, …).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Move { .. } => "Moving",
            Self::Copy { .. } => "Copying",
            Self::Extract { .. } => "Extracting",
            Self::CreateDirectory { .. } => "Preparing",
            Self::Delete { .. } => "Cleaning",
            Self::VerifyFile { .. } | Self::VerifyDirectory { .. } => "Verifying",
            Self::WriteFile { .. } => "Configuring",
            Self::Validate { .. } => "Validating",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    pub steps: Vec<InstallStep>,
}

impl InstallPlan {
    pub fn new(steps: Vec<InstallStep>) -> Self {
        Self { steps }
    }
}

/// How staged artifacts become the installed resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum InstallationStrategy {
    /// The declarative path — covers the common cases.
    Plan { plan: InstallPlan },
    /// A `ResourceInstaller` registered under `installer` runs with `params`.
    Custom {
        installer: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

/// Everything the engine needs to install one resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDescriptor {
    /// Stable, unique per resource. Two installations of the same id never
    /// run concurrently.
    pub resource_id: String,
    pub display_name: String,
    pub artifacts: Vec<ArtifactDescriptor>,
    pub target: InstallTarget,
    pub strategy: InstallationStrategy,
    /// Opaque for this crate; echoed on `InstalledResource` and events.
    #[serde(default)]
    pub metadata: serde_json::Value,
}

impl ResourceDescriptor {
    pub fn artifact(&self, id: &str) -> Option<&ArtifactDescriptor> {
        self.artifacts.iter().find(|a| a.id == id)
    }

    pub fn required_artifact_ids(&self) -> impl Iterator<Item = &str> {
        self.artifacts
            .iter()
            .filter(|a| a.required)
            .map(|a| a.id.as_str())
    }

    /// Lowercase SHA-256 checksums declared on this descriptor's artifacts.
    pub fn declared_checksums(&self) -> std::collections::BTreeMap<String, String> {
        self.artifacts
            .iter()
            .filter_map(|a| match &a.checksum {
                Some(Checksum::Sha256(hex)) => Some((a.id.clone(), hex.to_ascii_lowercase())),
                None => None,
            })
            .collect()
    }
}

/// The installation state machine. Distinct from `DownloadStatus`: an
/// installation waits on N downloads, then runs steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallationStatus {
    /// Request accepted; downloads not yet queued.
    Planning,
    /// At least one required artifact is still downloading.
    WaitingForDownloads,
    /// Every required artifact is in staging.
    Staged,
    Installing,
    Validating,
    /// Terminal: the target holds the resource.
    Installed,
    /// Terminal: see `Installation::error`; staged artifacts may allow `retry`.
    Failed,
    /// Undoing a partially committed target.
    RollingBack,
    /// Terminal: cancelled by the caller; staging removed.
    Cancelled,
}

impl InstallationStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Installed | Self::Failed | Self::Cancelled)
    }

    /// The single source of truth for legal transitions.
    pub fn can_transition_to(&self, next: InstallationStatus) -> bool {
        use InstallationStatus::*;
        match (self, next) {
            (Planning, WaitingForDownloads)
            | (Planning, Staged)
            | (Planning, Failed)
            | (Planning, Cancelled) => true,
            (WaitingForDownloads, Staged)
            | (WaitingForDownloads, Failed)
            | (WaitingForDownloads, Cancelled) => true,
            (Staged, Installing) | (Staged, Failed) | (Staged, Cancelled) => true,
            (Installing, Validating)
            | (Installing, Installed)
            | (Installing, RollingBack)
            | (Installing, Failed)
            | (Installing, Cancelled) => true,
            (Validating, Installing)
            | (Validating, Installed)
            | (Validating, RollingBack)
            | (Validating, Failed)
            | (Validating, Cancelled) => true,
            (RollingBack, Failed) | (RollingBack, Cancelled) => true,
            // `retry` re-enters the pipeline from a failure.
            (Failed, WaitingForDownloads) | (Failed, Staged) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for InstallationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Planning => "planning",
            Self::WaitingForDownloads => "waiting_for_downloads",
            Self::Staged => "staged",
            Self::Installing => "installing",
            Self::Validating => "validating",
            Self::Installed => "installed",
            Self::Failed => "failed",
            Self::RollingBack => "rolling_back",
            Self::Cancelled => "cancelled",
        };
        f.write_str(s)
    }
}

/// Where the executor is inside the plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallationProgress {
    /// 0-based index of the running step.
    pub step_index: usize,
    pub step_count: usize,
    /// `InstallStep::label()` or a custom installer's own label.
    pub step_label: String,
    /// Optional 0–100 inside the step (extraction, custom installers).
    #[serde(default)]
    pub percent: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationError {
    /// The status the installation was in when it failed.
    pub stage: InstallationStatus,
    pub message: String,
    /// `true` when every required artifact is still valid in staging, so
    /// `retry` can skip the downloads.
    pub retryable_from_staging: bool,
}

/// Download state of one artifact, as tracked by the installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ArtifactDownloadState {
    /// Not yet queued (or queued and not started).
    Pending,
    Downloading,
    /// The file is in staging and passed the download layer's checks.
    Ready,
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDownload {
    pub artifact_id: String,
    #[serde(default)]
    pub download_id: Option<DownloadId>,
    pub state: ArtifactDownloadState,
}

/// One installation attempt with its live state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Installation {
    pub id: InstallationId,
    pub descriptor: ResourceDescriptor,
    pub status: InstallationStatus,
    #[serde(default)]
    pub progress: Option<InstallationProgress>,
    #[serde(default)]
    pub downloads: Vec<ArtifactDownload>,
    #[serde(default)]
    pub error: Option<InstallationError>,
    pub requested_at: DateTime<Utc>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
}

impl Installation {
    pub fn resource_id(&self) -> &str {
        &self.descriptor.resource_id
    }
}

/// A resource that reached `Installed`. This registry entry — not a marker
/// file inside the target — is how "installed?" is answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledResource {
    pub resource_id: String,
    pub display_name: String,
    pub target: InstallTarget,
    pub installed_at: DateTime<Utc>,
    pub installation_id: InstallationId,
    #[serde(default)]
    pub metadata: serde_json::Value,
    /// SHA-256 hex digests of the artifacts recorded when this resource was
    /// installed or verified (`artifact_id -> lowercase hex`), when declared.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub artifact_checksums: std::collections::BTreeMap<String, String>,
}

/// Staging lifecycle policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingPolicy {
    /// Remove `staging/<id>` once the resource is installed.
    pub cleanup_on_success: bool,
    /// Staging of terminal installations older than this is swept at startup
    /// and by `cleanup_staging`. Seconds.
    pub abandoned_after_seconds: u64,
}

impl Default for StagingPolicy {
    fn default() -> Self {
        Self {
            cleanup_on_success: true,
            abandoned_after_seconds: 7 * 24 * 3600,
        }
    }
}

/// Options for `InstallationManager::request_with`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestOptions {
    /// Install even if the registry already lists the resource; the previous
    /// target is replaced atomically at commit.
    pub reinstall: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_serialize_with_an_op_tag() {
        let step = InstallStep::Extract {
            archive: PathRef::artifact("bundle"),
            into: PathRef::target_root(),
            format: ArchiveFormat::Auto,
            strip_components: 0,
        };
        let json = serde_json::to_value(&step).unwrap();
        assert_eq!(json["op"], "extract");
        assert_eq!(json["archive"]["kind"], "artifact");
        assert_eq!(json["into"]["path"], "");
        let back: InstallStep = serde_json::from_value(json).unwrap();
        assert_eq!(back, step);
    }

    #[test]
    fn extract_defaults_are_optional_on_the_wire() {
        let json = serde_json::json!({
            "op": "extract",
            "archive": { "kind": "artifact", "id": "a" },
            "into": { "kind": "target", "path": "" }
        });
        let step: InstallStep = serde_json::from_value(json).unwrap();
        assert!(matches!(
            step,
            InstallStep::Extract {
                format: ArchiveFormat::Auto,
                strip_components: 0,
                ..
            }
        ));
    }

    #[test]
    fn strategy_serializes_by_kind() {
        let custom = InstallationStrategy::Custom {
            installer: "test-installer".into(),
            params: serde_json::json!({ "channel": "stable" }),
        };
        let json = serde_json::to_value(&custom).unwrap();
        assert_eq!(json["kind"], "custom");
        assert_eq!(json["installer"], "test-installer");
        let plan = InstallationStrategy::Plan {
            plan: InstallPlan::default(),
        };
        assert_eq!(serde_json::to_value(&plan).unwrap()["kind"], "plan");
    }

    #[test]
    fn installed_is_terminal_and_failed_can_retry() {
        use InstallationStatus::*;
        assert!(Installed.is_terminal());
        assert!(Failed.is_terminal());
        assert!(Cancelled.is_terminal());
        assert!(!Staged.is_terminal());
        assert!(Failed.can_transition_to(Staged));
        assert!(Failed.can_transition_to(WaitingForDownloads));
        assert!(!Installed.can_transition_to(Installing));
        assert!(!Cancelled.can_transition_to(Staged));
    }

    #[test]
    fn artifacts_are_required_by_default() {
        let a = ArtifactDescriptor::new("a", "http://x/a", "a.bin");
        assert!(a.required);
        assert!(!a.optional().required);
        let json = serde_json::json!({ "id": "b", "url": "u", "file_name": "b" });
        let b: ArtifactDescriptor = serde_json::from_value(json).unwrap();
        assert!(b.required);
    }
}
