// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Crash-safe persistence of the job list.
//!
//! Layout of the work directory:
//!
//! ```text
//! <work_dir>/
//!     state.json          { "version": 1, "config": …, "items": [ … ] }
//!     state.json.tmp      transient — written, fsynced, then renamed
//!     jobs/<id>/
//!         payload.part    the in-flight transfer
//!         job.json        cached validators (ETag / Last-Modified) for If-Range
//! ```
//!
//! `state.json` is replaced atomically: the temporary file is fully written
//! and fsynced *before* the rename, so a crash leaves either the previous
//! state or the new one — never a truncated file.
//!
//! Active statuses are persisted as `Queued`. A job that was mid-transfer
//! when the process died (or was shut down) therefore comes back as a queued
//! job pointing at its `.part`, and the scheduler simply resumes it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::DownloadManagerConfig;
use crate::error::DownloadError;
use crate::types::{DownloadItem, DownloadStatus};

/// Schema version of `state.json`.
pub(crate) const STATE_VERSION: u32 = 1;

const STATE_FILE: &str = "state.json";
const TMP_FILE: &str = "state.json.tmp";
pub(crate) const JOBS_DIR: &str = "jobs";
pub(crate) const PART_FILE: &str = "payload.part";
pub(crate) const META_FILE: &str = "job.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedState {
    pub version: u32,
    pub config: DownloadManagerConfig,
    #[serde(default)]
    pub items: Vec<DownloadItem>,
}

/// Per-job cached response validators, used to make a `Range` request safe
/// (`If-Range`). Lives next to the `.part` it describes and dies with it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct JobMeta {
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
}

pub(crate) fn state_path(work_dir: &Path) -> PathBuf {
    work_dir.join(STATE_FILE)
}

pub(crate) fn jobs_dir(work_dir: &Path) -> PathBuf {
    work_dir.join(JOBS_DIR)
}

/// The status written to disk for a job in `status`: everything the manager
/// cannot resume in place comes back as `Queued`.
pub(crate) fn persisted_status(status: DownloadStatus) -> DownloadStatus {
    if status.is_active() || status == DownloadStatus::WaitingRetry {
        DownloadStatus::Queued
    } else {
        status
    }
}

/// Write `state` atomically. Never partially visible.
pub(crate) async fn write_state(
    work_dir: &Path,
    state: &PersistedState,
) -> Result<(), DownloadError> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| DownloadError::internal(format!("serializing state.json: {e}")))?;

    let tmp = work_dir.join(TMP_FILE);
    let final_path = state_path(work_dir);

    tokio::fs::create_dir_all(work_dir)
        .await
        .map_err(|e| DownloadError::from_io(&e, "creating the work directory"))?;

    {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| DownloadError::from_io(&e, "creating state.json.tmp"))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| DownloadError::from_io(&e, "writing state.json.tmp"))?;
        file.flush()
            .await
            .map_err(|e| DownloadError::from_io(&e, "flushing state.json.tmp"))?;
        file.sync_all()
            .await
            .map_err(|e| DownloadError::from_io(&e, "fsyncing state.json.tmp"))?;
    }

    tokio::fs::rename(&tmp, &final_path)
        .await
        .map_err(|e| DownloadError::from_io(&e, "publishing state.json"))?;
    Ok(())
}

/// Read `state.json`. A missing file is `Ok(None)`; a corrupt one is logged
/// and treated as missing rather than bricking the manager.
pub(crate) async fn read_state(work_dir: &Path) -> Result<Option<PersistedState>, DownloadError> {
    let path = state_path(work_dir);
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(DownloadError::from_io(&err, "reading state.json")),
    };
    match serde_json::from_slice::<PersistedState>(&bytes) {
        Ok(state) if state.version == STATE_VERSION => Ok(Some(state)),
        Ok(state) => {
            tracing::warn!(
                found = state.version,
                expected = STATE_VERSION,
                "download state.json has an unknown version, starting fresh"
            );
            Ok(None)
        }
        Err(err) => {
            tracing::warn!(error = %err, "download state.json is unreadable, starting fresh");
            Ok(None)
        }
    }
}

pub(crate) async fn read_job_meta(job_dir: &Path) -> JobMeta {
    match tokio::fs::read(job_dir.join(META_FILE)).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => JobMeta::default(),
    }
}

pub(crate) async fn write_job_meta(job_dir: &Path, meta: &JobMeta) {
    let Ok(bytes) = serde_json::to_vec(meta) else {
        return;
    };
    if let Err(err) = tokio::fs::write(job_dir.join(META_FILE), bytes).await {
        tracing::debug!(error = %err, "could not cache the job's response validators");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_and_waiting_jobs_are_persisted_as_queued() {
        use DownloadStatus::*;
        for status in [Preparing, Downloading, Verifying, Finalizing, WaitingRetry] {
            assert_eq!(persisted_status(status), Queued, "{status}");
        }
        for status in [Queued, Paused, Completed, Failed, Cancelled] {
            assert_eq!(persisted_status(status), status, "{status}");
        }
    }

    #[tokio::test]
    async fn state_round_trips_and_a_missing_file_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(read_state(dir.path()).await.expect("read").is_none());
        let state = PersistedState {
            version: STATE_VERSION,
            config: DownloadManagerConfig::default(),
            items: Vec::new(),
        };
        write_state(dir.path(), &state).await.expect("write");
        let back = read_state(dir.path()).await.expect("read").expect("some");
        assert_eq!(back.version, STATE_VERSION);
        assert_eq!(back.config, DownloadManagerConfig::default());
        assert!(!dir.path().join(TMP_FILE).exists());
    }

    #[tokio::test]
    async fn a_corrupt_state_file_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(state_path(dir.path()), b"{ not json")
            .await
            .expect("write");
        assert!(read_state(dir.path()).await.expect("read").is_none());
    }
}
