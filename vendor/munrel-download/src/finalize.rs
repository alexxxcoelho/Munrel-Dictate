// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Verification and the atomic hand-over to the destination.
//!
//! Nothing ever appears at the destination path before this module runs, and
//! what appears is always complete: the `.part` is checked (size, then
//! SHA-256) and only then *renamed* onto the destination. On a cross-device
//! move — a work directory and a destination on different volumes — the file
//! is copied to a sibling temporary of the destination, fsynced, and renamed
//! from there, so the last step stays a single atomic rename either way.
//!
//! A checksum mismatch deletes the `.part`: the next attempt restarts from a
//! clean slate rather than resuming corrupt bytes.

use std::path::{Path, PathBuf};

use crate::manager::Inner;
use crate::state::JobHandle;
use crate::worker::{advance, advance_committed, Completion, Transfer, WorkerStop};
use crate::{Checksum, DownloadError, DownloadErrorKind, DownloadId, DownloadItem, DownloadStatus};

/// `EXDEV` on unix, `ERROR_NOT_SAME_DEVICE` on Windows.
const EXDEV: i32 = 18;
const ERROR_NOT_SAME_DEVICE: i32 = 17;

pub(crate) async fn commit(
    inner: &Inner,
    id: &DownloadId,
    handle: &JobHandle,
    item: &DownloadItem,
    part: &Path,
    transfer: Transfer,
) -> Result<Completion, WorkerStop> {
    advance(inner, id, handle, DownloadStatus::Verifying)?;
    inner.persist_logged().await;

    verify(item, part, &transfer).await?;

    advance(inner, id, handle, DownloadStatus::Finalizing)?;
    inner.persist_logged().await;

    if let Some(parent) = item.destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| DownloadError::from_io(&e, "creating the destination directory"))?;
    }
    // The destination was checked at `queue()` time, but the parent directory
    // may have been swapped for a symlink since. Re-check now that everything
    // on the path exists, immediately before the rename.
    crate::sandbox::ensure_destination_allowed(&item.destination, &inner.allowed_roots)?;
    publish(part, &item.destination, id).await?;

    // Past this point the destination holds the verified file. A pause or a
    // cancel that arrived during the rename describes a request the manager
    // could not honour any more — the job is complete, and saying otherwise
    // would leave a `Cancelled` job whose file is on disk.
    advance_committed(inner, id, DownloadStatus::Completed)?;
    inner.remove_job_dir(id).await;

    let finished_at = inner
        .snapshot(id)
        .and_then(|i| i.finished_at)
        .unwrap_or_else(chrono::Utc::now);
    Ok(Completion {
        destination: item.destination.clone(),
        metadata: item.metadata.clone(),
        size: transfer.bytes,
        finished_at,
    })
}

async fn verify(item: &DownloadItem, part: &Path, transfer: &Transfer) -> Result<(), WorkerStop> {
    if let Some(expected) = item.expected_size {
        if transfer.bytes != expected {
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::SizeMismatch,
                format!("expected {expected} bytes, received {}", transfer.bytes),
            )));
        }
    }
    if let Some(announced) = transfer.announced_total {
        if transfer.bytes != announced {
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::SizeMismatch,
                format!(
                    "the server announced {announced} bytes, received {}",
                    transfer.bytes
                ),
            )));
        }
    }
    if let Some(Checksum::Sha256(expected)) = &item.checksum {
        // `digest` is `None` only if the job started without a checksum,
        // which cannot happen here; recompute defensively rather than trust.
        let digest = match &transfer.digest {
            Some(digest) => digest.clone(),
            None => crate::worker::hash_file(part.to_path_buf(), u64::MAX).await?,
        };
        if &digest != expected {
            let _ = tokio::fs::remove_file(part).await;
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::ChecksumMismatch,
                format!("expected sha256 {expected}, computed {digest}"),
            )));
        }
    }
    Ok(())
}

/// Move `part` onto `destination`, atomically from the reader's point of view.
async fn publish(part: &Path, destination: &Path, id: &DownloadId) -> Result<(), DownloadError> {
    match tokio::fs::rename(part, destination).await {
        Ok(()) => return Ok(()),
        Err(err) if is_cross_device(&err) => {
            tracing::debug!(
                download_id = %id,
                "destination is on another volume, copying instead of renaming"
            );
        }
        Err(err) => return Err(DownloadError::from_io(&err, "moving the file into place")),
    }

    let staging = sibling_temp(destination, id);
    tokio::fs::copy(part, &staging)
        .await
        .map_err(|e| DownloadError::from_io(&e, "copying the file next to its destination"))?;
    {
        let file = tokio::fs::File::open(&staging)
            .await
            .map_err(|e| DownloadError::from_io(&e, "reopening the copied file"))?;
        file.sync_all()
            .await
            .map_err(|e| DownloadError::from_io(&e, "fsyncing the copied file"))?;
    }
    if let Err(err) = tokio::fs::rename(&staging, destination).await {
        let _ = tokio::fs::remove_file(&staging).await;
        return Err(DownloadError::from_io(&err, "publishing the copied file"));
    }
    let _ = tokio::fs::remove_file(part).await;
    Ok(())
}

fn sibling_temp(destination: &Path, id: &DownloadId) -> PathBuf {
    let mut name = destination
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    name.push('.');
    name.push_str(id.as_str());
    name.push_str(".tmp");
    match destination.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

fn is_cross_device(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code) if code == EXDEV || (cfg!(windows) && code == ERROR_NOT_SAME_DEVICE)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cross_device_staging_file_is_a_sibling_of_the_destination() {
        let path = sibling_temp(
            Path::new("/models/whisper/base.bin"),
            &DownloadId::from("abc"),
        );
        assert_eq!(
            path,
            PathBuf::from("/models/whisper/base.bin.abc.tmp"),
            "the staging file must live on the destination volume"
        );
    }

    #[test]
    fn only_exdev_triggers_the_copy_fallback() {
        assert!(is_cross_device(&std::io::Error::from_raw_os_error(EXDEV)));
        assert!(!is_cross_device(&std::io::Error::from_raw_os_error(2)));
    }

    #[tokio::test]
    async fn a_checksum_mismatch_deletes_the_partial_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let part = dir.path().join("payload.part");
        tokio::fs::write(&part, b"hello").await.expect("write");
        let mut item = crate::state::item_from_request(
            DownloadId::from("job"),
            crate::DownloadRequest::new("http://x/y", dir.path().join("y")),
            "y".into(),
        );
        item.checksum = Checksum::sha256(&"a".repeat(64));
        let transfer = Transfer {
            bytes: 5,
            digest: Some("b".repeat(64)),
            announced_total: None,
        };
        let error = verify(&item, &part, &transfer).await;
        assert!(matches!(
            error,
            Err(WorkerStop::Failed(ref e)) if e.kind == DownloadErrorKind::ChecksumMismatch
        ));
        assert!(!part.exists(), "the .part must be gone after a mismatch");
    }
}
