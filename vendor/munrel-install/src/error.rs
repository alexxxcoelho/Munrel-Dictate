// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Errors of the installation engine.

use crate::InstallationId;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    #[error("unknown installation {0}")]
    NotFound(InstallationId),
    #[error("resource '{0}' is already installed")]
    AlreadyInstalled(String),
    #[error("resource '{0}' is not installed")]
    NotInstalled(String),
    #[error("installation {0} is {1}; operation not allowed")]
    IllegalState(InstallationId, crate::InstallationStatus),
    #[error("invalid descriptor: {0}")]
    InvalidDescriptor(String),
    /// A path escaped its sandbox root (`..`, absolute path, symlink).
    #[error("path escapes its root: {0}")]
    PathEscape(String),
    #[error("unknown installer '{0}'")]
    UnknownInstaller(String),
    #[error("unknown validator '{0}'")]
    UnknownValidator(String),
    #[error("step {step} ({label}) failed: {message}")]
    StepFailed {
        step: usize,
        label: String,
        message: String,
    },
    #[error("validation failed: {0}")]
    ValidationFailed(String),
    #[error("download failed for artifact '{artifact}': {message}")]
    DownloadFailed { artifact: String, message: String },
    #[error("archive error: {0}")]
    Archive(String),
    #[error("commit failed: {0}")]
    Commit(String),
    #[error("cancelled")]
    Cancelled,
    #[error("I/O error: {0}")]
    Io(String),
    #[error("persistence error: {0}")]
    Persistence(String),
    #[error("download manager error: {0}")]
    Download(#[from] munrel_download::DownloadError),
}

impl InstallError {
    pub fn io(context: &str, err: &std::io::Error) -> Self {
        Self::Io(format!("{context}: {err}"))
    }
}
