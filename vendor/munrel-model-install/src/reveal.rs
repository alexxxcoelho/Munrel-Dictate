// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! "Show me the file" — open the OS file manager on a path.
//!
//! Deliberately `std::process::Command` rather than a plugin: revealing a
//! file is three one-line invocations, and a dependency for that would leak
//! into every consumer of this crate.
//!
//! The path is an *operand*, never a flag. It must be absolute (a relative
//! path would be resolved against the process's working directory, which for
//! a desktop app is nowhere in particular), it may not start with `-`, and
//! `--` is passed before it so the file manager cannot read it as an option
//! whatever it contains.

use std::path::Path;

use munrel_download::{DownloadItem, DownloadStatus};
use munrel_paths::process::NoConsole;

/// What a download row is allowed to show in the file manager.
///
/// Only a `Completed` download has written its destination; for every other
/// status that path is either absent (and [`reveal`] would fall back to
/// opening the parent — the user's whole models directory) or holds something
/// this download did not put there. The parent fallback stays available for a
/// completed download whose file has since been moved or deleted.
pub fn download_reveal_target(item: &DownloadItem) -> Result<&Path, String> {
    if item.status != DownloadStatus::Completed {
        return Err(format!(
            "download {} is {} — there is nothing to reveal until it completes",
            item.id, item.status
        ));
    }
    Ok(item.destination.as_path())
}

fn refuse(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

/// Select `path` in the platform's file manager (or, failing that, open its
/// parent directory).
///
/// Errors — rather than launching anything — for a relative path, a path
/// starting with `-`, and a path with no existing ancestor.
pub fn reveal(path: &Path) -> std::io::Result<()> {
    if !path.is_absolute() {
        return Err(refuse(format!(
            "refusing to reveal the relative path {}",
            path.display()
        )));
    }
    if path.to_string_lossy().starts_with('-') {
        return Err(refuse(format!(
            "refusing to reveal {} : a path starting with '-' would be read as an option",
            path.display()
        )));
    }

    // A path that no longer exists still has a parent worth opening.
    let target = if path.exists() {
        path.to_path_buf()
    } else {
        match path.parent() {
            Some(parent) if parent.exists() => parent.to_path_buf(),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("nothing to reveal at {}", path.display()),
                ))
            }
        }
    };

    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("open");
        c.no_console().arg("-R").arg("--").arg(&target);
        c
    };

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut c = std::process::Command::new("explorer");
        c.no_console();
        // `explorer /select,<path>` takes the selector and the path as ONE
        // argument; splitting them opens the user's Documents folder instead.
        // There is no `--` convention here — the guards above are what keeps
        // the operand from being read as anything else.
        c.arg(format!("/select,{}", target.display()));
        c
    };

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut command = {
        // No portable "select this file" on Linux: open the containing folder.
        let folder = if target.is_dir() {
            target.clone()
        } else {
            target.parent().unwrap_or(&target).to_path_buf()
        };
        let mut c = std::process::Command::new("xdg-open");
        c.no_console().arg("--").arg(folder);
        c
    };

    command.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revealing_a_path_with_no_existing_ancestor_is_an_error_not_a_launch() {
        let error =
            reveal(Path::new("/definitely/not/here/model.bin")).expect_err("nothing to reveal");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_relative_path_is_refused_before_anything_is_spawned() {
        let error = reveal(Path::new("models/stt/x.bin")).expect_err("relative");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    fn item(status: &str) -> DownloadItem {
        serde_json::from_value(serde_json::json!({
            "id": "job-1",
            "source": { "url": "https://example.com/x.bin", "headers": [] },
            "destination": "/models/stt/x.bin",
            "file_name": "x.bin",
            "priority": "normal",
            "status": status,
            "queued_at": "2026-01-01T00:00:00Z",
        }))
        .expect("a download item")
    }

    #[test]
    fn only_a_completed_download_has_something_to_reveal() {
        assert_eq!(
            download_reveal_target(&item("completed")).expect("completed"),
            Path::new("/models/stt/x.bin")
        );
        for status in [
            "queued",
            "preparing",
            "downloading",
            "paused",
            "waiting_retry",
            "verifying",
            "finalizing",
            "failed",
            "cancelled",
        ] {
            assert!(
                download_reveal_target(&item(status)).is_err(),
                "a {status} download must reveal nothing"
            );
        }
    }

    #[test]
    fn a_path_that_would_read_as_an_option_is_refused() {
        let error = reveal(Path::new("-R")).expect_err("leading dash");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        let error = reveal(Path::new("--version")).expect_err("leading dashes");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
