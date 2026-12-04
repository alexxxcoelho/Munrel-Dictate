// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Path containment for everything the manager writes.
//!
//! Two independent surfaces are guarded here:
//!
//! * **The destination** a caller asks for. When the manager was built with
//!   at least one [`DownloadManagerBuilder::allowed_root`](crate::DownloadManagerBuilder::allowed_root),
//!   a destination must be *lexically* inside one of them — with no `.` or
//!   `..` component anywhere — **and** its deepest existing ancestor must
//!   still be inside one of them once canonicalized, which is what catches a
//!   symlinked intermediate directory pointing out of the tree.
//! * **The job directory** derived from a [`DownloadId`]. An id is only ever
//!   accepted as a *single normal path component*, so `jobs/<id>` can never
//!   name anything but a direct child of `jobs/` — a persisted state file
//!   carrying `../../..` cannot make `cancel` delete an unrelated tree.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::{DownloadError, DownloadErrorKind, DownloadId};

fn conflict(message: String) -> DownloadError {
    DownloadError::new(DownloadErrorKind::DestinationConflict, message)
}

/// A download id is usable as a path component: exactly one `Normal`
/// component, no separator, no `.`/`..`, not empty and no leading `-` (which
/// would be read as a flag by anything that shells out).
pub(crate) fn validate_download_id(id: &DownloadId) -> Result<(), DownloadError> {
    let raw = id.as_str();
    let refuse = || DownloadError::internal(format!("invalid download id {raw:?}"));
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains('\0')
    {
        return Err(refuse());
    }
    let mut components = Path::new(raw).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == OsStr::new(raw) => Ok(()),
        _ => Err(refuse()),
    }
}

/// `<jobs_dir>/<id>`, refusing any id that is not a single path component.
pub(crate) fn job_dir_for(jobs_dir: &Path, id: &DownloadId) -> Result<PathBuf, DownloadError> {
    validate_download_id(id)?;
    Ok(jobs_dir.join(id.as_str()))
}

/// The deepest ancestor of `path` (itself included) that can be canonicalized.
fn canonical_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.as_os_str().is_empty() {
            return None;
        }
        if let Ok(canonical) = candidate.canonicalize() {
            return Some(canonical);
        }
        current = candidate.parent();
    }
    None
}

/// Refuse a destination that is not inside one of `roots`.
///
/// An empty `roots` disables the check entirely (the manager was built
/// without any bound — see the crate docs: applications MUST configure one).
pub(crate) fn ensure_destination_allowed(
    destination: &Path,
    roots: &[PathBuf],
) -> Result<(), DownloadError> {
    if roots.is_empty() {
        return Ok(());
    }
    // `Path::components()` silently swallows `.`, so the raw segments are
    // what has to be inspected: the destination must be spelled out, with no
    // relative step of any kind for a reviewer (or this code) to reason about.
    let raw = destination.to_string_lossy();
    if raw
        .split(['/', '\\'])
        .any(|segment| segment == "." || segment == "..")
        || destination
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(conflict(format!(
            "destination {} contains a '.' or '..' component; a download destination must be \
             spelled out inside an allowed root",
            destination.display()
        )));
    }
    if !destination.is_absolute() {
        return Err(conflict(format!(
            "destination {} is relative; a download destination must be absolute",
            destination.display()
        )));
    }
    if !roots
        .iter()
        .any(|root| destination.starts_with(root) && destination != root)
    {
        return Err(conflict(format!(
            "destination {} is outside every allowed download root",
            destination.display()
        )));
    }

    // Symlink guard: whatever already exists on the way to the destination
    // must still resolve inside a root.
    let canonical_roots: Vec<PathBuf> =
        roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    if canonical_roots.is_empty() {
        return Ok(());
    }
    let Some(anchor) = canonical_existing_ancestor(destination) else {
        return Ok(());
    };
    // `root.starts_with(anchor)` covers the root not existing yet: the anchor
    // is then an ancestor of the root, which is fine.
    let inside = canonical_roots
        .iter()
        .any(|root| anchor.starts_with(root) || root.starts_with(&anchor));
    if !inside {
        return Err(conflict(format!(
            "destination {} resolves outside every allowed download root",
            destination.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_accepted_only_as_a_single_path_component() {
        for good in ["abc", "3f2b-9c", "a.bin", "..hidden"] {
            validate_download_id(&DownloadId::from(good)).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in ["", "..", ".", "../../x", "a/b", "a\\b", "-rf", "/abs"] {
            assert!(
                validate_download_id(&DownloadId::from(bad)).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn a_job_dir_is_always_a_direct_child_of_jobs() {
        let jobs = Path::new("/work/jobs");
        assert_eq!(
            job_dir_for(jobs, &DownloadId::from("abc")).expect("ok"),
            PathBuf::from("/work/jobs/abc")
        );
        assert!(job_dir_for(jobs, &DownloadId::from("../../etc")).is_err());
    }

    #[test]
    fn no_roots_means_no_destination_check() {
        assert!(ensure_destination_allowed(Path::new("/etc/passwd"), &[]).is_ok());
    }

    #[test]
    fn a_destination_must_be_lexically_inside_a_root_without_dot_components() {
        let roots = vec![PathBuf::from("/data/models")];
        assert!(ensure_destination_allowed(Path::new("/data/models/a/b.bin"), &roots).is_ok());
        assert!(ensure_destination_allowed(Path::new("/data/models"), &roots).is_err());
        assert!(ensure_destination_allowed(Path::new("/data/other/b.bin"), &roots).is_err());
        assert!(ensure_destination_allowed(Path::new("/data/models/../x"), &roots).is_err());
        assert!(ensure_destination_allowed(Path::new("/data/models/./x"), &roots).is_err());
        assert!(ensure_destination_allowed(Path::new("relative/x"), &roots).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_intermediate_directory_cannot_smuggle_the_destination_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, root.join("escape")).expect("symlink");

        let roots = vec![root.clone()];
        assert!(ensure_destination_allowed(&root.join("ok").join("x.bin"), &roots).is_ok());
        let error = ensure_destination_allowed(&root.join("escape").join("x.bin"), &roots)
            .expect_err("the symlink must be caught");
        assert_eq!(error.kind, DownloadErrorKind::DestinationConflict);
    }
}
