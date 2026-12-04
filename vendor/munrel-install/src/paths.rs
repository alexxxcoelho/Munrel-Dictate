// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Sandboxed path resolution. Every relative path a descriptor or a plan
//! mentions is resolved through here, so `..`, absolute paths and symlink
//! escapes are rejected in one place.

use std::path::{Component, Path, PathBuf};

use crate::InstallError;

/// Resolve `relative` inside `root`, rejecting anything that could leave it.
///
/// `relative` may be empty (the root itself) or contain `/`-separated
/// components; `.` components are ignored; `..`, root/prefix components and
/// backslashes are refused. The result is lexical — no filesystem access —
/// so it also works for paths that do not exist yet. Symlink escapes are
/// caught by [`ensure_inside`] once the path exists.
pub fn resolve_within(root: &Path, relative: &str) -> Result<PathBuf, InstallError> {
    if relative.contains('\\') {
        return Err(InstallError::PathEscape(relative.to_string()));
    }
    let mut out = root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(InstallError::PathEscape(relative.to_string()));
            }
        }
    }
    Ok(out)
}

/// After the fact: canonicalize both and verify containment (symlink guard).
/// `path` must exist.
pub fn ensure_inside(root: &Path, path: &Path) -> Result<(), InstallError> {
    let root = root
        .canonicalize()
        .map_err(|e| InstallError::io("canonicalize root", &e))?;
    let path = path
        .canonicalize()
        .map_err(|e| InstallError::io("canonicalize path", &e))?;
    if path.starts_with(&root) {
        Ok(())
    } else {
        Err(InstallError::PathEscape(path.display().to_string()))
    }
}

/// Lexical containment check for a target path against a list of roots
/// (roots may not exist yet).
///
/// A path carrying a `.` or `..` component is **refused outright** rather
/// than normalized: normalizing makes `<root>/../<root>/x` look contained
/// while the kernel would resolve it through whatever `<root>` happens to be
/// at the time, and a target worth installing to is always spelled out. Only
/// the roots — this crate's own configuration — are normalized.
pub fn is_within_any(path: &Path, roots: &[PathBuf]) -> bool {
    if has_relative_component(path) {
        return false;
    }
    roots
        .iter()
        .map(|r| normalize_lexically(r))
        .any(|root| path.starts_with(&root) && path != root)
}

/// Whether `path` spells out a `.` or `..` step anywhere. The raw segments
/// are inspected too, because `Path::components()` silently drops `.`.
pub fn has_relative_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || path
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|segment| segment == "." || segment == "..")
}

/// The deepest ancestor of `path` (itself included) that canonicalizes.
///
/// This is what makes a containment check symlink-aware for a path that does
/// not exist yet: whatever *does* exist on the way there is resolved, so a
/// symlinked intermediate directory shows its real location.
pub fn canonical_existing_ancestor(path: &Path) -> Option<PathBuf> {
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

/// [`is_within_any`], plus the symlink guard: whatever already exists on the
/// way to `path` must still resolve inside one of the roots.
///
/// A root that does not exist yet cannot be canonicalized; the check then
/// falls back to the lexical one rather than refusing every install on a
/// fresh machine.
pub fn is_within_any_canonical(path: &Path, roots: &[PathBuf]) -> bool {
    if !is_within_any(path, roots) {
        return false;
    }
    let canonical_roots: Vec<PathBuf> =
        roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    if canonical_roots.is_empty() {
        return true;
    }
    let Some(anchor) = canonical_existing_ancestor(path) else {
        return true;
    };
    // `root.starts_with(anchor)` covers a root that does not exist yet: the
    // anchor is then an ancestor of the root, which is fine.
    canonical_roots
        .iter()
        .any(|root| anchor.starts_with(root) || root.starts_with(&anchor))
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_relative_paths() {
        let root = Path::new("/staging/x/artifacts");
        assert_eq!(
            resolve_within(root, "onnx/model.onnx").unwrap(),
            PathBuf::from("/staging/x/artifacts/onnx/model.onnx")
        );
        assert_eq!(resolve_within(root, "").unwrap(), root.to_path_buf());
        assert_eq!(resolve_within(root, "./a").unwrap(), root.join("a"));
    }

    #[test]
    fn rejects_traversal_absolute_and_backslashes() {
        let root = Path::new("/staging/x/artifacts");
        assert!(matches!(
            resolve_within(root, "../secrets"),
            Err(InstallError::PathEscape(_))
        ));
        assert!(matches!(
            resolve_within(root, "a/../../b"),
            Err(InstallError::PathEscape(_))
        ));
        assert!(matches!(
            resolve_within(root, "/etc/passwd"),
            Err(InstallError::PathEscape(_))
        ));
        assert!(matches!(
            resolve_within(root, "a\\b"),
            Err(InstallError::PathEscape(_))
        ));
    }

    #[test]
    fn target_must_be_strictly_inside_a_root() {
        let roots = vec![PathBuf::from("/home/u/.munrel/models")];
        assert!(is_within_any(
            Path::new("/home/u/.munrel/models/stt/x.bin"),
            &roots
        ));
        assert!(!is_within_any(Path::new("/home/u/.munrel/models"), &roots));
        assert!(!is_within_any(
            Path::new("/home/u/.munrel/models/../other"),
            &roots
        ));
        assert!(!is_within_any(Path::new("/tmp/x"), &roots));
    }

    /// A `.`/`..` step is refused rather than normalized away: the kernel
    /// resolves it against whatever is on disk, not against our arithmetic.
    #[test]
    fn a_relative_step_disqualifies_a_target_even_when_it_would_land_inside() {
        let roots = vec![PathBuf::from("/home/u/.munrel/models")];
        assert!(!is_within_any(
            Path::new("/home/u/.munrel/models/stt/../stt/x.bin"),
            &roots
        ));
        assert!(!is_within_any(
            Path::new("/home/u/.munrel/models/./x.bin"),
            &roots
        ));
        assert!(has_relative_component(Path::new("/a/./b")));
        assert!(has_relative_component(Path::new("/a/../b")));
        assert!(!has_relative_component(Path::new("/a/b")));
    }

    #[cfg(unix)]
    #[test]
    fn the_canonical_check_sees_through_a_symlinked_intermediate_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

        let roots = vec![root.clone()];
        assert!(is_within_any_canonical(&root.join("real/x.bin"), &roots));
        assert!(
            is_within_any(&root.join("escape/x.bin"), &roots),
            "the lexical check alone cannot see the symlink"
        );
        assert!(
            !is_within_any_canonical(&root.join("escape/x.bin"), &roots),
            "the canonical check must"
        );
    }

    #[test]
    fn symlink_escape_is_detected_once_the_path_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("ok.txt"), b"x").unwrap();
        assert!(ensure_inside(&root, &root.join("ok.txt")).is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            assert!(matches!(
                ensure_inside(&root, &root.join("link")),
                Err(InstallError::PathEscape(_))
            ));
        }
    }
}
