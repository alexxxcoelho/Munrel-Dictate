// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The one moment the final target changes.
//!
//! ```text
//! staging/<id>/commit/<basename>   ──rename──▶   <final target>
//!                                                       │
//!            <final target>.replaced-<id>  ◀──rename─────┘  (only if something was there)
//! ```
//!
//! The previous target is moved aside *before* the new one lands, and put
//! back if anything goes wrong — so a failed commit leaves the user exactly
//! what they had before, never a half-installed resource.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::manager::Inner;
use crate::{fsutil, paths, InstallError, InstallTarget, InstallationId, InstallationStatus};

/// Where an existing target is parked during the commit.
pub(crate) fn aside_path(target: &Path, id: &InstallationId) -> Option<PathBuf> {
    let name = target.file_name()?.to_str()?;
    let parent = target.parent()?;
    Some(parent.join(format!("{name}.replaced-{id}")))
}

/// Where a cross-device commit assembles the new target before publishing it.
fn incoming_path(target: &Path, id: &InstallationId) -> Option<PathBuf> {
    let name = target.file_name()?.to_str()?;
    let parent = target.parent()?;
    Some(parent.join(format!("{name}.incoming-{id}")))
}

/// Put the committed tree at the final path, atomically *from a reader's
/// point of view*.
///
/// A plain rename is the whole operation when staging and the target share a
/// volume. When it cannot be (different devices, typically a staging root on
/// another filesystem), the copy goes to a sibling `<name>.incoming-<id>`
/// first and a single rename publishes it — never a copy straight onto the
/// final path, which is a directory tree growing file by file under the name
/// readers are watching.
pub(crate) async fn publish(
    commit_target: &Path,
    final_path: &Path,
    id: &InstallationId,
) -> Result<(), InstallError> {
    fsutil::ensure_parent(final_path).await?;
    match tokio::fs::rename(commit_target, final_path).await {
        Ok(()) => return Ok(()),
        Err(err) => tracing::debug!(
            installation_id = %id,
            from = %commit_target.display(),
            to = %final_path.display(),
            error = %err,
            "rename failed, publishing through a sibling copy"
        ),
    }
    publish_by_copy(commit_target, final_path, id).await
}

/// The slow half of [`publish`], separated so it can be exercised on its own:
/// stage into `<name>.incoming-<id>`, fsync, then one rename.
pub(crate) async fn publish_by_copy(
    commit_target: &Path,
    final_path: &Path,
    id: &InstallationId,
) -> Result<(), InstallError> {
    let incoming = incoming_path(final_path, id).ok_or_else(|| {
        InstallError::Commit(format!("target '{}' has no parent", final_path.display()))
    })?;
    fsutil::remove_path(&incoming).await?;
    if let Err(err) = fsutil::copy_path(commit_target, &incoming).await {
        let _ = fsutil::remove_path(&incoming).await;
        return Err(err);
    }
    fsutil::fsync_path(&incoming).await;
    if let Err(err) = tokio::fs::rename(&incoming, final_path).await {
        let _ = fsutil::remove_path(&incoming).await;
        return Err(InstallError::Commit(format!(
            "cannot publish '{}': {err}",
            final_path.display()
        )));
    }
    let _ = fsutil::remove_path(commit_target).await;
    Ok(())
}

/// Rename the committed tree onto the final target, restoring the previous
/// content if that fails.
pub(crate) async fn commit(
    inner: &Arc<Inner>,
    id: &InstallationId,
    commit_target: &Path,
    target: &InstallTarget,
    roots: &[PathBuf],
) -> Result<(), InstallError> {
    let final_path = target.path.as_path();
    let aside = aside_path(final_path, id).ok_or_else(|| {
        InstallError::Commit(format!("target '{}' has no parent", final_path.display()))
    })?;

    fsutil::ensure_parent(final_path).await.map_err(|e| {
        InstallError::Commit(format!(
            "cannot create the parent of '{}': {e}",
            final_path.display()
        ))
    })?;

    // The descriptor was validated when the installation was requested, but a
    // whole plan has run since. Re-derive the answer from what is on disk
    // *now*, with the parent freshly created, immediately before anything at
    // the final path moves.
    ensure_target_allowed(final_path, roots)?;
    ensure_target_allowed(&aside, roots)?;

    let replaced = if fsutil::exists(final_path).await {
        fsutil::remove_path(&aside).await.ok();
        tokio::fs::rename(final_path, &aside).await.map_err(|e| {
            InstallError::Commit(format!(
                "cannot move the existing target '{}' aside: {e}",
                final_path.display()
            ))
        })?;
        true
    } else {
        false
    };

    match publish(commit_target, final_path, id).await {
        Ok(()) => {
            fsutil::fsync_path(final_path).await;
            if replaced {
                if let Err(err) = fsutil::remove_path(&aside).await {
                    tracing::warn!(
                        installation_id = %id,
                        path = %aside.display(),
                        error = %err,
                        "could not delete the replaced target"
                    );
                }
            }
            Ok(())
        }
        Err(err) => {
            if replaced {
                tracing::warn!(
                    installation_id = %id,
                    target = %final_path.display(),
                    error = %err,
                    "rollback: restoring the previous target"
                );
                inner
                    .set_status(id, InstallationStatus::RollingBack, None)
                    .await;
                restore(&aside, final_path).await;
            }
            Err(InstallError::Commit(format!(
                "cannot install '{}': {err}",
                final_path.display()
            )))
        }
    }
}

/// Refuse a final path that is not (still) inside an installation root, with
/// the deepest existing ancestor canonicalized so a symlinked parent cannot
/// redirect the rename.
pub(crate) fn ensure_target_allowed(path: &Path, roots: &[PathBuf]) -> Result<(), InstallError> {
    if paths::is_within_any_canonical(path, roots) {
        Ok(())
    } else {
        Err(InstallError::PathEscape(path.display().to_string()))
    }
}

/// Put a parked target back where it belongs. Best effort by construction:
/// if even this fails the resource is only reachable at the `.replaced-*`
/// path, and the error message says so.
pub(crate) async fn restore(aside: &Path, target: &Path) {
    if !fsutil::exists(aside).await {
        return;
    }
    if let Err(err) = fsutil::move_path(aside, target).await {
        tracing::error!(
            aside = %aside.display(),
            target = %target.display(),
            error = %err,
            "could not restore the previous target; it is kept at the aside path"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_aside_path_is_a_sibling_carrying_the_installation_id() {
        let id = InstallationId::from("i1");
        assert_eq!(
            aside_path(Path::new("/models/stt/ggml.bin"), &id).expect("aside"),
            PathBuf::from("/models/stt/ggml.bin.replaced-i1")
        );
        assert_eq!(aside_path(Path::new("/"), &id), None);
    }

    #[tokio::test]
    async fn a_rename_that_cannot_work_publishes_through_one_atomic_step() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let id = InstallationId::from("i1");
        let source = tmp.path().join("commit").join("bundle");
        std::fs::create_dir_all(source.join("nested")).expect("mkdir");
        std::fs::write(source.join("a.txt"), b"a").expect("a");
        std::fs::write(source.join("nested").join("b.txt"), b"b").expect("b");
        let destination = tmp.path().join("resources").join("bundle");

        publish_by_copy(&source, &destination, &id)
            .await
            .expect("published");

        assert_eq!(
            std::fs::read_to_string(destination.join("nested").join("b.txt")).expect("read"),
            "b"
        );
        assert!(std::fs::read_to_string(destination.join("a.txt")).is_ok());
        let siblings: Vec<String> = std::fs::read_dir(destination.parent().expect("parent"))
            .expect("ls")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            siblings,
            vec!["bundle".to_string()],
            "no .incoming-* staging copy may survive a successful publish"
        );
    }

    /// A publish that cannot land leaves the destination directory exactly as
    /// it was — no half-copied tree under the final name, no leftover
    /// `.incoming-*`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_publish_leaves_no_partial_target_and_no_staging_copy() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let id = InstallationId::from("i1");
        let source = tmp.path().join("commit").join("bundle");
        std::fs::create_dir_all(&source).expect("mkdir");
        std::fs::write(source.join("a.txt"), b"a").expect("a");

        let parent = tmp.path().join("resources");
        std::fs::create_dir_all(&parent).expect("parent");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o500)).expect("chmod");

        let destination = parent.join("bundle");
        let error = publish_by_copy(&source, &destination, &id)
            .await
            .expect_err("a read-only parent cannot receive the tree");
        assert!(matches!(
            error,
            InstallError::Io(_) | InstallError::Commit(_)
        ));

        let leftovers: Vec<String> = std::fs::read_dir(&parent)
            .expect("ls")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            leftovers.is_empty(),
            "the destination directory must be untouched, found {leftovers:?}"
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[tokio::test]
    async fn restoring_a_missing_aside_is_a_no_op() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("t");
        restore(&tmp.path().join("nope"), &target).await;
        assert!(!target.exists());
    }
}
