// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Errors of the model layer. Thin: almost everything that can go wrong is
//! already classified by the download or installation layer, and is passed
//! through rather than re-worded.

use munrel_download::DownloadError;
use munrel_install::InstallError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    /// No descriptor with that id in the registry — the catalog has not been
    /// loaded yet, or the id is stale.
    #[error("unknown model '{0}'")]
    UnknownModel(String),
    /// A `ModelService` was built without one of its required dependencies.
    #[error("ModelService requires {0}")]
    MissingDependency(&'static str),
    #[error("installation failed: {0}")]
    InstallationFailed(String),
    #[error("installation was cancelled")]
    InstallationCancelled,
    /// The manager shut down while we were awaiting a terminal event.
    #[error("the installation event stream closed")]
    EventStreamClosed,
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    Download(#[from] DownloadError),
}
