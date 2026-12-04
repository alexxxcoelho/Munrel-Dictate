// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Filesystem primitives shared by the executor, the commit and the staging
//! sweep. Everything that can block for a long time (tree copies, hashing)
//! runs on `spawn_blocking`; nothing here interprets a path — callers hand
//! over paths already resolved through [`crate::paths`].

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{Checksum, InstallError};

fn join_err(what: &str, err: tokio::task::JoinError) -> InstallError {
    InstallError::Io(format!("{what}: background task failed: {err}"))
}

/// `create_dir_all` on the parent of `path` (no-op at the filesystem root).
pub(crate) async fn ensure_parent(path: &Path) -> Result<(), InstallError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| InstallError::io(&format!("create {}", parent.display()), &e))?;
        }
    }
    Ok(())
}

pub(crate) async fn create_dir_all(path: &Path) -> Result<(), InstallError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| InstallError::io(&format!("create {}", path.display()), &e))
}

/// Whether `path` exists, following no symlink (a dangling symlink counts).
pub(crate) async fn exists(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok()
}

/// Remove a file, a symlink or a whole directory tree. A missing path is a
/// success — removal is idempotent everywhere in this crate.
pub(crate) async fn remove_path(path: &Path) -> Result<(), InstallError> {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(InstallError::io(&format!("stat {}", path.display()), &err)),
    };
    let result = if meta.is_dir() {
        tokio::fs::remove_dir_all(path).await
    } else {
        tokio::fs::remove_file(path).await
    };
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InstallError::io(
            &format!("remove {}", path.display()),
            &err,
        )),
    }
}

/// Recursive copy preserving symlinks (as symlinks) on unix.
fn copy_tree_blocking(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let link = std::fs::read_link(from)?;
            let _ = std::fs::remove_file(to);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(link, to)?;
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            std::fs::copy(from, to)?;
            return Ok(());
        }
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree_blocking(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to)?;
    Ok(())
}

/// Copy a file, a symlink or a directory tree onto `to`, replacing whatever
/// is there.
pub(crate) async fn copy_path(from: &Path, to: &Path) -> Result<(), InstallError> {
    if !exists(from).await {
        return Err(InstallError::Io(format!(
            "missing source {}",
            from.display()
        )));
    }
    remove_path(to).await?;
    ensure_parent(to).await?;
    let (src, dst) = (from.to_path_buf(), to.to_path_buf());
    let display = to.display().to_string();
    tokio::task::spawn_blocking(move || copy_tree_blocking(&src, &dst))
        .await
        .map_err(|e| join_err("copy", e))?
        .map_err(|e| InstallError::io(&format!("copy to {display}"), &e))
}

/// Rename `from` onto `to`, falling back to copy + delete when the rename
/// cannot work (cross-device, or `to` being a non-empty directory).
pub(crate) async fn move_path(from: &Path, to: &Path) -> Result<(), InstallError> {
    if !exists(from).await {
        return Err(InstallError::Io(format!(
            "missing source {}",
            from.display()
        )));
    }
    remove_path(to).await?;
    ensure_parent(to).await?;
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            tracing::debug!(
                from = %from.display(),
                to = %to.display(),
                error = %rename_err,
                "rename failed, falling back to copy + delete"
            );
            copy_path(from, to).await?;
            fsync_path(to).await;
            remove_path(from).await
        }
    }
}

fn fsync_blocking(path: &Path) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return,
    };
    if meta.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                fsync_blocking(&entry.path());
            }
        }
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(path) {
            let _ = dir.sync_all();
        }
        return;
    }
    if meta.file_type().is_symlink() {
        return;
    }
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.sync_all();
    }
}

/// Best-effort durability barrier: never fails the installation, because a
/// filesystem that refuses `fsync` on a directory (or a platform that has no
/// notion of it) must not break an otherwise valid install.
pub(crate) async fn fsync_path(path: &Path) {
    let owned = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || fsync_blocking(&owned)).await;
}

pub(crate) async fn file_size(path: &Path) -> Result<u64, InstallError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| InstallError::io(&format!("stat {}", path.display()), &e))?;
    Ok(meta.len())
}

fn sha256_blocking(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Streaming SHA-256 of a file (constant memory, whatever the file size).
pub(crate) async fn sha256_file(path: &Path) -> Result<String, InstallError> {
    let owned = path.to_path_buf();
    let display = path.display().to_string();
    tokio::task::spawn_blocking(move || sha256_blocking(&owned))
        .await
        .map_err(|e| join_err("sha256", e))?
        .map_err(|e| InstallError::io(&format!("hash {display}"), &e))
}

/// Verify a file against an optional minimum size and an optional checksum.
pub(crate) async fn verify_file(
    path: &Path,
    min_size: Option<u64>,
    checksum: Option<&Checksum>,
) -> Result<(), InstallError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| InstallError::io(&format!("stat {}", path.display()), &e))?;
    if !meta.is_file() {
        return Err(InstallError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if let Some(min) = min_size {
        if meta.len() < min {
            return Err(InstallError::Io(format!(
                "{} is {} bytes, expected at least {min}",
                path.display(),
                meta.len()
            )));
        }
    }
    if let Some(Checksum::Sha256(expected)) = checksum {
        let actual = sha256_file(path).await?;
        if &actual != expected {
            return Err(InstallError::Io(format!(
                "{}: sha256 {actual} does not match expected {expected}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Verify a downloaded artifact: the declared size is **exact** and the
/// checksum, when declared, must match.
///
/// This is deliberately stricter than [`verify_file`], whose `min_size` is a
/// lower bound because plan steps use it to assert "not empty". A descriptor
/// that says an artifact weighs N bytes is describing the file it wants, and
/// N + 1 bytes is not it.
pub(crate) async fn verify_artifact(
    path: &Path,
    expected_size: Option<u64>,
    checksum: Option<&Checksum>,
) -> Result<(), InstallError> {
    verify_file(path, expected_size, checksum).await?;
    if let Some(expected) = expected_size {
        let size = file_size(path).await?;
        if size != expected {
            return Err(InstallError::Io(format!(
                "{} is {size} bytes, expected exactly {expected}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Directory entries, sorted, empty when the directory does not exist.
pub(crate) async fn read_dir_names(dir: &Path) -> Result<Vec<PathBuf>, InstallError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(InstallError::io(&format!("read {}", dir.display()), &err)),
    };
    let mut out = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| InstallError::io(&format!("read {}", dir.display()), &e))?
    {
        out.push(entry.path());
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn removing_a_missing_path_succeeds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(remove_path(&tmp.path().join("nope")).await.is_ok());
    }

    #[tokio::test]
    async fn move_replaces_an_existing_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        tokio::fs::create_dir_all(from.join("nested"))
            .await
            .expect("mkdir");
        tokio::fs::write(from.join("nested/a.txt"), b"new")
            .await
            .expect("write");
        tokio::fs::create_dir_all(&to).await.expect("mkdir");
        tokio::fs::write(to.join("stale.txt"), b"old")
            .await
            .expect("write");

        move_path(&from, &to).await.expect("move");

        assert!(!to.join("stale.txt").exists());
        assert_eq!(
            tokio::fs::read_to_string(to.join("nested/a.txt"))
                .await
                .expect("read"),
            "new"
        );
        assert!(!from.exists());
    }

    #[tokio::test]
    async fn sha256_matches_the_reference_digest_of_abc() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("abc");
        tokio::fs::write(&file, b"abc").await.expect("write");
        assert_eq!(
            sha256_file(&file).await.expect("hash"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify_file(&file, Some(3), None).await.is_ok());
        assert!(verify_file(&file, Some(4), None).await.is_err());
        let wrong = Checksum::Sha256("0".repeat(64));
        assert!(verify_file(&file, None, Some(&wrong)).await.is_err());
    }

    /// An artifact's declared size is exact; a plan step's `min_size` is not.
    #[tokio::test]
    async fn an_artifact_size_is_exact_where_a_step_size_is_a_minimum() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("abc");
        tokio::fs::write(&file, b"abc").await.expect("write");
        assert!(verify_file(&file, Some(2), None).await.is_ok());
        assert!(verify_artifact(&file, Some(2), None).await.is_err());
        assert!(verify_artifact(&file, Some(3), None).await.is_ok());
        assert!(verify_artifact(&file, None, None).await.is_ok());
    }
}
