// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! `installations.json` — the single durable record of this manager.
//!
//! ```json
//! { "version": 1, "installations": [ … ], "installed": [ … ] }
//! ```
//!
//! It is rewritten atomically (temporary file, `fsync`, `rename`, `fsync` of
//! the directory) on every state transition, so a crash can only ever leave
//! the previous consistent snapshot behind — never a half-written file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{InstallError, Installation, InstalledResource};

pub(crate) const STATE_FILE: &str = "installations.json";
pub(crate) const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PersistedState {
    pub version: u32,
    #[serde(default)]
    pub installations: Vec<Installation>,
    #[serde(default)]
    pub installed: Vec<InstalledResource>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            installations: Vec::new(),
            installed: Vec::new(),
        }
    }
}

impl PersistedState {
    pub fn installation(&self, id: &crate::InstallationId) -> Option<&Installation> {
        self.installations.iter().find(|i| &i.id == id)
    }

    pub fn installation_mut(&mut self, id: &crate::InstallationId) -> Option<&mut Installation> {
        self.installations.iter_mut().find(|i| &i.id == id)
    }

    pub fn installed_resource(&self, resource_id: &str) -> Option<&InstalledResource> {
        self.installed.iter().find(|r| r.resource_id == resource_id)
    }
}

pub(crate) fn state_path(staging_root: &Path) -> PathBuf {
    staging_root.join(STATE_FILE)
}

/// Read the state file. A missing file is an empty state; a *corrupt* file is
/// moved aside (`installations.json.corrupt-<n>`) and reported, rather than
/// bricking the manager on every start.
pub(crate) async fn load(staging_root: &Path) -> Result<PersistedState, InstallError> {
    let path = state_path(staging_root);
    let raw = match tokio::fs::read(&path).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PersistedState::default())
        }
        Err(err) => {
            return Err(InstallError::Persistence(format!(
                "read {}: {err}",
                path.display()
            )))
        }
    };
    let quarantine = |reason: String| async move {
        let backup = path.with_extension(format!("corrupt-{}", chrono::Utc::now().timestamp()));
        tracing::error!(
            path = %path.display(),
            backup = %backup.display(),
            reason,
            "installations.json cannot be trusted; starting from an empty registry"
        );
        let _ = tokio::fs::rename(&path, &backup).await;
        Ok(PersistedState::default())
    };
    match serde_json::from_slice::<PersistedState>(&raw) {
        Ok(state) if state.version == STATE_VERSION => Ok(state),
        // A file from a *newer* schema deserializes into today's shape by
        // dropping whatever it does not know — including, potentially, the
        // paths that make an entry safe to act on. Treat it exactly like a
        // corrupt one rather than half-reading it.
        Ok(state) => {
            quarantine(format!(
                "unknown schema version {} (this build writes {STATE_VERSION})",
                state.version
            ))
            .await
        }
        Err(err) => quarantine(err.to_string()).await,
    }
}

/// Atomic write: temp file in the same directory, `fsync`, `rename`, `fsync`
/// of the directory.
pub(crate) async fn save(staging_root: &Path, state: &PersistedState) -> Result<(), InstallError> {
    tokio::fs::create_dir_all(staging_root).await.map_err(|e| {
        InstallError::Persistence(format!("create {}: {e}", staging_root.display()))
    })?;
    let path = state_path(staging_root);
    let tmp = staging_root.join(format!(".{STATE_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| InstallError::Persistence(format!("serialize state: {e}")))?;

    let write = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&tmp, &path).await
    };
    if let Err(err) = write.await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(InstallError::Persistence(format!(
            "write {}: {err}",
            path.display()
        )));
    }
    crate::fsutil::fsync_path(staging_root).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArtifactDescriptor, InstallPlan, InstallTarget, Installation, InstallationId,
        InstallationStatus, InstallationStrategy, ResourceDescriptor,
    };

    fn descriptor() -> ResourceDescriptor {
        ResourceDescriptor {
            resource_id: "r1".into(),
            display_name: "Resource 1".into(),
            artifacts: vec![ArtifactDescriptor::new("a", "http://x/a", "a.bin")],
            target: InstallTarget::file("/roots/r1.bin"),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::default(),
            },
            metadata: serde_json::json!({ "kind": "test" }),
        }
    }

    #[tokio::test]
    async fn round_trips_installations_and_the_installed_registry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let id = InstallationId::new();
        let state = PersistedState {
            version: STATE_VERSION,
            installations: vec![Installation {
                id: id.clone(),
                descriptor: descriptor(),
                status: InstallationStatus::WaitingForDownloads,
                progress: None,
                downloads: Vec::new(),
                error: None,
                requested_at: chrono::Utc::now(),
                started_at: None,
                finished_at: None,
            }],
            installed: vec![InstalledResource {
                resource_id: "r1".into(),
                display_name: "Resource 1".into(),
                target: InstallTarget::file("/roots/r1.bin"),
                installed_at: chrono::Utc::now(),
                installation_id: id.clone(),
                metadata: serde_json::Value::Null,
                artifact_checksums: Default::default(),
            }],
        };
        save(tmp.path(), &state).await.expect("save");

        let raw = tokio::fs::read_to_string(state_path(tmp.path()))
            .await
            .expect("read");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(json["version"], 1);
        assert_eq!(json["installations"][0]["status"], "waiting_for_downloads");

        let back = load(tmp.path()).await.expect("load");
        assert_eq!(back, state);
        assert!(back.installed_resource("r1").is_some());
        assert!(back.installation(&id).is_some());
    }

    #[tokio::test]
    async fn a_missing_file_loads_as_an_empty_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = load(tmp.path()).await.expect("load");
        assert_eq!(state, PersistedState::default());
    }

    #[tokio::test]
    async fn a_corrupt_file_is_moved_aside_instead_of_failing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(state_path(tmp.path()), b"{ not json")
            .await
            .expect("write");
        let state = load(tmp.path()).await.expect("load");
        assert!(state.installations.is_empty());
        assert!(!state_path(tmp.path()).exists());
        let entries = crate::fsutil::read_dir_names(tmp.path()).await.expect("ls");
        assert_eq!(entries.len(), 1, "the corrupt file is kept for diagnosis");
    }

    #[tokio::test]
    async fn a_state_file_from_an_unknown_schema_version_is_quarantined() {
        let tmp = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(
            state_path(tmp.path()),
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "installations": [],
                "installed": [{
                    "resource_id": "r1",
                    "display_name": "R1",
                    "target": { "path": "/etc", "kind": "directory" },
                    "installed_at": "2026-01-01T00:00:00Z",
                    "installation_id": "i1",
                    "metadata": null,
                }],
            }))
            .expect("json"),
        )
        .await
        .expect("write");

        let state = load(tmp.path()).await.expect("load");
        assert_eq!(state, PersistedState::default());
        assert!(!state_path(tmp.path()).exists());
        let entries = crate::fsutil::read_dir_names(tmp.path()).await.expect("ls");
        assert_eq!(entries.len(), 1, "the file is kept for diagnosis");
    }

    #[tokio::test]
    async fn no_temporary_file_survives_a_successful_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        save(tmp.path(), &PersistedState::default())
            .await
            .expect("save");
        save(tmp.path(), &PersistedState::default())
            .await
            .expect("save");
        let entries = crate::fsutil::read_dir_names(tmp.path()).await.expect("ls");
        assert_eq!(entries.len(), 1);
    }
}
