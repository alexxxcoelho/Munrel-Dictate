// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Events broadcast by the installation manager. They speak about
//! installations and resources — never about downloads (the download layer
//! has its own event stream).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{InstallationError, InstallationId, InstallationProgress, InstallationStatus};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InstallationEvent {
    Requested {
        id: InstallationId,
        resource_id: String,
    },
    StatusChanged {
        id: InstallationId,
        resource_id: String,
        status: InstallationStatus,
        #[serde(default)]
        progress: Option<InstallationProgress>,
    },
    Installed {
        id: InstallationId,
        resource_id: String,
        target: PathBuf,
    },
    Failed {
        id: InstallationId,
        resource_id: String,
        error: InstallationError,
    },
    Cancelled {
        id: InstallationId,
        resource_id: String,
    },
    /// The installed resource was deleted (`remove_resource`).
    ResourceRemoved { resource_id: String },
}

impl InstallationEvent {
    pub fn resource_id(&self) -> &str {
        match self {
            Self::Requested { resource_id, .. }
            | Self::StatusChanged { resource_id, .. }
            | Self::Installed { resource_id, .. }
            | Self::Failed { resource_id, .. }
            | Self::Cancelled { resource_id, .. }
            | Self::ResourceRemoved { resource_id } => resource_id,
        }
    }

    pub fn installation_id(&self) -> Option<&InstallationId> {
        match self {
            Self::Requested { id, .. }
            | Self::StatusChanged { id, .. }
            | Self::Installed { id, .. }
            | Self::Failed { id, .. }
            | Self::Cancelled { id, .. } => Some(id),
            Self::ResourceRemoved { .. } => None,
        }
    }
}
