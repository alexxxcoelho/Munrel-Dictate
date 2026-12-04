// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Staging layout and lifecycle.
//!
//! ```text
//! <staging_root>/<installation-id>/
//!     artifacts/   downloads land here — kept on failure so `retry` can skip the transfer
//!     work/        scratch for plan steps and custom installers — wiped before every run
//!     commit/      the transactional target — wiped before every run, renamed onto the
//!                  final path on success
//! ```

use std::path::{Path, PathBuf};

use crate::{fsutil, paths, InstallError, InstallTarget, InstallTargetKind, InstallationId};

pub(crate) const ARTIFACTS: &str = "artifacts";
pub(crate) const WORK: &str = "work";
pub(crate) const COMMIT: &str = "commit";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagingLayout {
    pub root: PathBuf,
    pub artifacts: PathBuf,
    pub work: PathBuf,
    pub commit: PathBuf,
}

impl StagingLayout {
    /// `commit/<final target basename>` — what the commit renames onto the
    /// final path, and what a custom installer is asked to produce.
    pub fn commit_target(&self, target: &InstallTarget) -> Result<PathBuf, InstallError> {
        let name = target_basename(target)?;
        Ok(self.commit.join(name))
    }
}

/// The basename the target is committed under. A target path without a file
/// name (`/`, `.`) is not installable.
pub(crate) fn target_basename(target: &InstallTarget) -> Result<PathBuf, InstallError> {
    target.path.file_name().map(PathBuf::from).ok_or_else(|| {
        InstallError::InvalidDescriptor(format!(
            "target '{}' has no file name component",
            target.path.display()
        ))
    })
}

/// The sandboxed layout of one installation. The id is resolved through
/// [`paths::resolve_within`] so a tampered `installations.json` cannot point
/// staging outside its root.
pub(crate) fn layout(
    staging_root: &Path,
    id: &InstallationId,
) -> Result<StagingLayout, InstallError> {
    let root = paths::resolve_within(staging_root, id.as_str())?;
    if root == staging_root {
        return Err(InstallError::PathEscape(id.to_string()));
    }
    Ok(StagingLayout {
        artifacts: root.join(ARTIFACTS),
        work: root.join(WORK),
        commit: root.join(COMMIT),
        root,
    })
}

/// Create `artifacts/`, `work/` and `commit/` (idempotent).
pub(crate) async fn create(layout: &StagingLayout) -> Result<(), InstallError> {
    for dir in [&layout.artifacts, &layout.work, &layout.commit] {
        fsutil::create_dir_all(dir).await?;
    }
    Ok(())
}

/// Drop everything the previous attempt produced, keeping the downloaded
/// artifacts. Called before every executor run, which is what makes a run
/// idempotent: the commit directory is always rebuilt from the artifacts.
pub(crate) async fn reset_work_and_commit(layout: &StagingLayout) -> Result<(), InstallError> {
    fsutil::remove_path(&layout.work).await?;
    fsutil::remove_path(&layout.commit).await?;
    fsutil::create_dir_all(&layout.work).await?;
    fsutil::create_dir_all(&layout.commit).await?;
    Ok(())
}

/// Failure path: the artifacts stay so `retry` can re-run from staging.
pub(crate) async fn drop_work_and_commit(layout: &StagingLayout) -> Result<(), InstallError> {
    fsutil::remove_path(&layout.work).await?;
    fsutil::remove_path(&layout.commit).await?;
    Ok(())
}

pub(crate) async fn remove(layout: &StagingLayout) -> Result<(), InstallError> {
    fsutil::remove_path(&layout.root).await
}

/// Where an artifact's bytes live once downloaded.
pub(crate) fn artifact_path(
    layout: &StagingLayout,
    file_name: &str,
) -> Result<PathBuf, InstallError> {
    let path = paths::resolve_within(&layout.artifacts, file_name)?;
    if path == layout.artifacts {
        return Err(InstallError::InvalidDescriptor(
            "artifact file_name is empty".into(),
        ));
    }
    Ok(path)
}

/// Whether a committed target of this kind is what the final path expects.
pub(crate) async fn kind_matches(path: &Path, kind: InstallTargetKind) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => match kind {
            InstallTargetKind::File => meta.is_file(),
            InstallTargetKind::Directory => meta.is_dir(),
        },
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_hangs_the_three_directories_off_the_installation_id() {
        let root = Path::new("/staging");
        let l = layout(root, &InstallationId::from("abc")).expect("layout");
        assert_eq!(l.root, PathBuf::from("/staging/abc"));
        assert_eq!(l.artifacts, PathBuf::from("/staging/abc/artifacts"));
        assert_eq!(l.work, PathBuf::from("/staging/abc/work"));
        assert_eq!(l.commit, PathBuf::from("/staging/abc/commit"));
    }

    #[test]
    fn a_tampered_installation_id_cannot_escape_the_staging_root() {
        let root = Path::new("/staging");
        assert!(layout(root, &InstallationId::from("../evil")).is_err());
        assert!(layout(root, &InstallationId::from("/etc")).is_err());
        assert!(layout(root, &InstallationId::from("")).is_err());
    }

    #[test]
    fn commit_target_is_the_final_basename_inside_the_commit_dir() {
        let l = layout(Path::new("/staging"), &InstallationId::from("abc")).expect("layout");
        let file = InstallTarget::file("/models/stt/ggml-base.bin");
        assert_eq!(
            l.commit_target(&file).expect("target"),
            PathBuf::from("/staging/abc/commit/ggml-base.bin")
        );
        let dir = InstallTarget::directory("/models/tts/pocket");
        assert_eq!(
            l.commit_target(&dir).expect("target"),
            PathBuf::from("/staging/abc/commit/pocket")
        );
        assert!(l.commit_target(&InstallTarget::file("/")).is_err());
    }

    #[test]
    fn artifact_paths_are_sandboxed_and_may_be_nested() {
        let l = layout(Path::new("/staging"), &InstallationId::from("abc")).expect("layout");
        assert_eq!(
            artifact_path(&l, "onnx/model.onnx").expect("path"),
            PathBuf::from("/staging/abc/artifacts/onnx/model.onnx")
        );
        assert!(artifact_path(&l, "../../etc/passwd").is_err());
        assert!(artifact_path(&l, "").is_err());
    }

    #[tokio::test]
    async fn reset_keeps_artifacts_and_recreates_work_and_commit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let l = layout(tmp.path(), &InstallationId::from("abc")).expect("layout");
        create(&l).await.expect("create");
        tokio::fs::write(l.artifacts.join("a.bin"), b"keep")
            .await
            .expect("write");
        tokio::fs::write(l.work.join("scratch"), b"drop")
            .await
            .expect("write");
        tokio::fs::write(l.commit.join("half"), b"drop")
            .await
            .expect("write");

        reset_work_and_commit(&l).await.expect("reset");

        assert!(l.artifacts.join("a.bin").exists());
        assert!(l.work.exists() && !l.work.join("scratch").exists());
        assert!(l.commit.exists() && !l.commit.join("half").exists());

        drop_work_and_commit(&l).await.expect("drop");
        assert!(!l.work.exists());
        assert!(!l.commit.exists());
        assert!(l.artifacts.join("a.bin").exists());

        remove(&l).await.expect("remove");
        assert!(!l.root.exists());
    }
}
