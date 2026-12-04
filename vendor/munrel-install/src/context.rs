// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What custom installers and validators receive: sandboxed directories, the
//! descriptor, cancellation and a progress reporter. They get no handle on
//! the download manager and no path outside the installation's roots
//! (except the final target, read-only, for validators that must inspect a
//! previously installed resource).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{InstallError, InstallTarget, InstallationId, ResourceDescriptor};

/// Callback used by long steps to report intra-step progress (0–100) and an
/// optional label override.
pub type ProgressReporter = Arc<dyn Fn(Option<f32>, Option<&str>) + Send + Sync>;

pub struct InstallContext {
    pub installation_id: InstallationId,
    pub resource: ResourceDescriptor,
    /// `staging/<id>/artifacts` — downloaded files, read/write.
    pub artifacts_dir: PathBuf,
    /// `staging/<id>/work` — scratch space, read/write.
    pub work_dir: PathBuf,
    /// `staging/<id>/commit/<target basename>` — the transactional target.
    /// Whatever ends up here is atomically committed to `final_target` when
    /// the strategy succeeds. For a `File` target this is the file path; for
    /// a `Directory` target, the directory.
    pub commit_target: PathBuf,
    /// The real destination. Read-only for installers (validators may inspect
    /// it; custom installers that must patch an already-installed resource
    /// in place — e.g. adding a voice to an installed voice pack — may write
    /// to it, and document that they do).
    pub final_target: InstallTarget,
    /// `InstallationStrategy::Custom::params` or `InstallStep::Validate::params`.
    pub params: serde_json::Value,
    pub cancel: CancellationToken,
    pub progress: ProgressReporter,
}

impl InstallContext {
    /// The staged path of an artifact by id (`Err` when the id is unknown;
    /// `Ok` even if the optional artifact's download failed — check
    /// existence).
    pub fn artifact_path(&self, id: &str) -> Result<PathBuf, InstallError> {
        let artifact = self
            .resource
            .artifact(id)
            .ok_or_else(|| InstallError::InvalidDescriptor(format!("unknown artifact '{id}'")))?;
        crate::paths::resolve_within(&self.artifacts_dir, &artifact.file_name)
    }

    /// A scratch path, sandboxed inside `work_dir`.
    pub fn work_path(&self, relative: &str) -> Result<PathBuf, InstallError> {
        crate::paths::resolve_within(&self.work_dir, relative)
    }

    /// Fail fast if cancellation was requested.
    pub fn check_cancelled(&self) -> Result<(), InstallError> {
        if self.cancel.is_cancelled() {
            Err(InstallError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn report(&self, percent: Option<f32>, label: Option<&str>) {
        (self.progress)(percent, label);
    }

    pub fn final_path(&self) -> &Path {
        &self.final_target.path
    }
}

/// Level 2 of the installation model: arbitrary logic for resources the
/// declarative plan cannot express. Registered by name; selected by
/// `InstallationStrategy::Custom { installer }`.
#[async_trait]
pub trait ResourceInstaller: Send + Sync {
    /// Produce the resource under `ctx.commit_target` (or, for in-place
    /// patches, under `ctx.final_target` — see `InstallContext`). Returning
    /// `Ok` commits; returning `Err` rolls back and keeps staging for retry.
    async fn install(&self, ctx: &InstallContext) -> Result<(), InstallError>;

    /// Undo an installation this installer performed in place (see
    /// `InstallContext::final_target`). Return `Ok(true)` when handled;
    /// the default `Ok(false)` lets the manager delete the target
    /// generically.
    async fn remove(&self, installed: &crate::InstalledResource) -> Result<bool, InstallError> {
        let _ = installed;
        Ok(false)
    }
}

/// A functional check run by `InstallStep::Validate { validator }`: "can
/// this resource actually be used?" — e.g. load it with its runtime.
#[async_trait]
pub trait ResourceValidator: Send + Sync {
    async fn validate(&self, ctx: &InstallContext) -> Result<(), InstallError>;
}

/// Name → implementation tables for custom installers and validators.
#[derive(Default, Clone)]
pub struct InstallerRegistry {
    installers: std::collections::HashMap<String, Arc<dyn ResourceInstaller>>,
    validators: std::collections::HashMap<String, Arc<dyn ResourceValidator>>,
}

impl InstallerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_installer(
        mut self,
        name: impl Into<String>,
        installer: Arc<dyn ResourceInstaller>,
    ) -> Self {
        self.installers.insert(name.into(), installer);
        self
    }

    pub fn register_validator(
        mut self,
        name: impl Into<String>,
        validator: Arc<dyn ResourceValidator>,
    ) -> Self {
        self.validators.insert(name.into(), validator);
        self
    }

    pub fn installer(&self, name: &str) -> Result<Arc<dyn ResourceInstaller>, InstallError> {
        self.installers
            .get(name)
            .cloned()
            .ok_or_else(|| InstallError::UnknownInstaller(name.to_string()))
    }

    pub fn validator(&self, name: &str) -> Result<Arc<dyn ResourceValidator>, InstallError> {
        self.validators
            .get(name)
            .cloned()
            .ok_or_else(|| InstallError::UnknownValidator(name.to_string()))
    }

    pub fn has_installer(&self, name: &str) -> bool {
        self.installers.contains_key(name)
    }

    pub fn has_validator(&self, name: &str) -> bool {
        self.validators.contains_key(name)
    }
}

impl std::fmt::Debug for InstallerRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallerRegistry")
            .field("installers", &self.installers.keys().collect::<Vec<_>>())
            .field("validators", &self.validators.keys().collect::<Vec<_>>())
            .finish()
    }
}
