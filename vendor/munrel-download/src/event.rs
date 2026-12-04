// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Events broadcast by the manager. `Completed` is the hand-off point: it
//! carries everything a caller needs (destination, opaque metadata, size)
//! and the manager does nothing further with the file.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{DownloadError, DownloadId, DownloadManagerConfig, DownloadProgress};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadEvent {
    Queued {
        id: DownloadId,
    },
    Started {
        id: DownloadId,
    },
    Progress {
        id: DownloadId,
        progress: DownloadProgress,
    },
    Paused {
        id: DownloadId,
    },
    Resumed {
        id: DownloadId,
    },
    Retrying {
        id: DownloadId,
        attempt: u32,
        delay_seconds: u64,
        error: DownloadError,
    },
    Completed {
        id: DownloadId,
        destination: PathBuf,
        metadata: serde_json::Value,
        size: u64,
        finished_at: DateTime<Utc>,
    },
    Failed {
        id: DownloadId,
        error: DownloadError,
    },
    Cancelled {
        id: DownloadId,
    },
    /// A history entry was removed (`remove` / `clear_finished`).
    Removed {
        id: DownloadId,
    },
    ConfigChanged {
        config: DownloadManagerConfig,
    },
}

impl DownloadEvent {
    /// The job this event is about, if any.
    pub fn download_id(&self) -> Option<&DownloadId> {
        match self {
            Self::Queued { id }
            | Self::Started { id }
            | Self::Progress { id, .. }
            | Self::Paused { id }
            | Self::Resumed { id }
            | Self::Retrying { id, .. }
            | Self::Completed { id, .. }
            | Self::Failed { id, .. }
            | Self::Cancelled { id }
            | Self::Removed { id } => Some(id),
            Self::ConfigChanged { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_tagged_by_type_in_snake_case() {
        let event = DownloadEvent::Completed {
            id: DownloadId::from("abc"),
            destination: PathBuf::from("/tmp/x"),
            metadata: serde_json::json!({ "resourceId": "m" }),
            size: 3,
            finished_at: Utc::now(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "completed");
        assert_eq!(json["id"], "abc");
        assert_eq!(json["metadata"]["resourceId"], "m");
        assert_eq!(event.download_id().map(|i| i.as_str()), Some("abc"));
    }
}
