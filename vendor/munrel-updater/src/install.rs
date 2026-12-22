// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Hand-over to the update helper (`munrel-update-helper`, shipped next to
//! the app's executable).
//!
//! The app cannot replace itself while it runs, so the work is split:
//!
//! 1. [`stage`] (the app, after the signature check): the verified archive is
//!    unpacked **next to the app under another name** —
//!    macOS `<folder>/.<App>.app.update-<version>/<App>.app` (same volume:
//!    the swap is a `rename`), Windows the installer in a temporary folder;
//!    an archive that does not hold this very executable is refused;
//! 2. [`hand_over`] starts the helper, detached, with this process's id;
//! 3. the app quits at once. The helper waits for it (stops it after 10 s),
//!    swaps the app, starts it again and cleans up — the old app comes back
//!    on any failure.
//!
//! Outside a bundle (a binary started from `target/`) nothing is staged: there
//! is nothing to replace, and overwriting a development build would be wrong.

// `Path` only serves the macOS bundle code: a plain import is "unused" on
// Windows and clippy --fix removed it once, breaking the macOS build (v0.2.2).
#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use crate::{UpdateError, VerifiedPackage};

/// The helper's file name, next to the app's executable.
#[cfg(windows)]
pub const HELPER_NAME: &str = "munrel-update-helper.exe";
#[cfg(not(windows))]
pub const HELPER_NAME: &str = "munrel-update-helper";

/// An update unpacked and ready for the helper ([`hand_over`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staged {
    /// macOS: the new `.app` (`app`) to put in place of `target`.
    App { app: PathBuf, target: PathBuf },
    /// Windows: the installer, and the channel's arguments for it.
    Installer {
        installer: PathBuf,
        args: Vec<String>,
    },
}

fn err(context: &str, e: impl std::fmt::Display) -> UpdateError {
    UpdateError::Install(format!("{context} : {e}"))
}

/// Unpacks `package` (version `version`) next to the app, for the helper.
pub fn stage(package: &VerifiedPackage, version: &str) -> Result<Staged, UpdateError> {
    helper_path()?;
    platform_stage(&package.bytes, version, &package.installer_args)
}

/// Starts the helper on `staged`, detached from this process. The caller
/// quits right after: the helper waits for it, then swaps and relaunches.
pub fn hand_over(staged: &Staged) -> Result<(), UpdateError> {
    start_helper(staged, true)
}

/// The user is quitting for good: swaps the app without starting it again.
/// macOS only (two renames). A Windows installer takes long enough to collide
/// with an app reopened at once: `Ok(false)`, nothing is done there.
pub fn apply_on_quit(staged: &Staged) -> Result<bool, UpdateError> {
    match staged {
        Staged::App { .. } => start_helper(staged, false).map(|()| true),
        Staged::Installer { .. } => Ok(false),
    }
}

fn start_helper(staged: &Staged, relaunch: bool) -> Result<(), UpdateError> {
    let mut helper = helper_path()?;
    // Windows: the installer rewrites the app's folder, helper included, and a
    // running .exe is locked — the helper runs from a copy beside the installer.
    if let Staged::Installer { installer, .. } = staged {
        if let Some(dir) = installer.parent() {
            let copy = dir.join(HELPER_NAME);
            std::fs::copy(&helper, &copy).map_err(|e| err("copie de munrel-update-helper", e))?;
            helper = copy;
        }
    }
    let mut command = Command::new(&helper);
    command.arg("--pid").arg(std::process::id().to_string());
    if !relaunch {
        command.arg("--no-relaunch");
    }
    match staged {
        Staged::App { app, target } => {
            command.arg("--staged").arg(app).arg("--target").arg(target);
        }
        Staged::Installer { installer, args } => {
            command.arg("--staged").arg(installer);
            for arg in args {
                command.arg("--arg").arg(arg);
            }
        }
    }
    detach(&mut command);
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| err("lancement de munrel-update-helper", e))
}

/// The helper next to the running executable.
pub fn helper_path() -> Result<PathBuf, UpdateError> {
    let exe = std::env::current_exe().map_err(|e| err("exécutable", e))?;
    let helper = exe.with_file_name(HELPER_NAME);
    if helper.is_file() {
        Ok(helper)
    } else {
        Err(UpdateError::Unavailable(format!(
            "{HELPER_NAME} absent à côté de l'app ({})",
            helper.display()
        )))
    }
}

/// The helper must outlive the app: its own process group (Unix), no console
/// and detached (Windows).
#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut Command) {}

/// A version as a file-name piece (`1.2.3` stays, anything odd becomes `_`).
fn file_safe(version: &str) -> String {
    version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Removes what earlier versions left staged in `dir` (downloaded, never
/// applied): the entries whose name starts with `prefix`.
#[cfg(any(target_os = "macos", windows))]
fn remove_stale(dir: &std::path::Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
fn current_bundle() -> Result<PathBuf, UpdateError> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| err("exécutable", e))?;
    // …/Munrel.app/Contents/MacOS/<binaire>
    let macos = exe
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "MacOS"));
    let contents = macos
        .and_then(Path::parent)
        .filter(|p| p.file_name().is_some_and(|n| n == "Contents"));
    let bundle = contents
        .and_then(Path::parent)
        .filter(|p| p.extension().is_some_and(|e| e == "app"));
    bundle
        .map(Path::to_path_buf)
        .ok_or_else(|| UpdateError::Unavailable("l'app ne tourne pas depuis un bundle .app".into()))
}

#[cfg(target_os = "macos")]
fn platform_stage(
    bytes: &[u8],
    version: &str,
    _installer_args: &[String],
) -> Result<Staged, UpdateError> {
    let bundle = current_bundle()?;
    let name = bundle
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = bundle
        .parent()
        .ok_or_else(|| UpdateError::Install("bundle sans dossier".into()))?;
    // Next to the app, under another name: same volume, the swap is a rename.
    let prefix = format!(".{name}.update-");
    remove_stale(parent, &prefix);
    let folder = parent.join(format!("{prefix}{}", file_safe(version)));
    std::fs::create_dir_all(&folder).map_err(|e| err("dossier de la mise à jour", e))?;
    let staged = (|| {
        let app = extract_app_tarball(bytes, &folder)?;
        // Same app only: the new bundle must hold this executable (a channel
        // that describes another app is refused).
        let exe = std::env::current_exe().map_err(|e| err("exécutable", e))?;
        let exe_name = exe
            .file_name()
            .ok_or_else(|| UpdateError::Install("exécutable sans nom".into()))?;
        if !app.join("Contents/MacOS").join(exe_name).is_file() {
            return Err(UpdateError::Install(format!(
                "l'archive ne contient pas {} : ce n'est pas cette app",
                exe_name.to_string_lossy()
            )));
        }
        Ok(Staged::App {
            app,
            target: bundle.clone(),
        })
    })();
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(&folder);
    }
    staged
}

/// Extrait l'archive dans `into` et rend le `.app` qu'elle contient.
#[cfg(target_os = "macos")]
fn extract_app_tarball(bytes: &[u8], into: &Path) -> Result<PathBuf, UpdateError> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    for entry in archive.entries().map_err(|e| err("archive", e))? {
        let mut entry = entry.map_err(|e| err("archive", e))?;
        let path = entry.path().map_err(|e| err("archive", e))?.into_owned();
        // Entrées AppleDouble (`._*`) : métadonnées Finder, jamais à extraire.
        if path
            .components()
            .any(|c| c.as_os_str().to_string_lossy().starts_with("._"))
        {
            continue;
        }
        // `unpack_in` refuse toute entrée qui sortirait de `into`.
        entry.unpack_in(into).map_err(|e| err("extraction", e))?;
    }
    let mut apps = std::fs::read_dir(into)
        .map_err(|e| err("extraction", e))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "app") && p.is_dir());
    let app = apps
        .next()
        .ok_or_else(|| UpdateError::Install("l'archive ne contient pas de .app".into()))?;
    if apps.next().is_some() {
        return Err(UpdateError::Install(
            "l'archive contient plusieurs .app".into(),
        ));
    }
    Ok(app)
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
fn platform_stage(
    bytes: &[u8],
    version: &str,
    installer_args: &[String],
) -> Result<Staged, UpdateError> {
    use std::io::Read;

    // Named after the app: two Munrel apps may each have an update waiting.
    let exe = std::env::current_exe().map_err(|e| err("exécutable", e))?;
    let app = exe
        .file_stem()
        .map(|n| file_safe(&n.to_string_lossy()))
        .unwrap_or_default();
    let prefix = format!("munrel-update-{app}-v");
    remove_stale(&std::env::temp_dir(), &prefix);
    let dir = std::env::temp_dir().join(format!("{prefix}{}", file_safe(version)));
    std::fs::create_dir_all(&dir).map_err(|e| err("dossier temporaire", e))?;
    let installer = dir.join("munrel-setup.exe");
    if bytes.starts_with(b"PK") {
        let mut zip =
            zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| err("archive", e))?;
        let index = (0..zip.len())
            .find(|&i| {
                zip.by_index(i)
                    .and_then(|f| f.name().map(|n| n.to_ascii_lowercase().ends_with(".exe")))
                    .unwrap_or(false)
            })
            .ok_or_else(|| UpdateError::Install("l'archive ne contient pas d'installeur".into()))?;
        let mut file = zip.by_index(index).map_err(|e| err("archive", e))?;
        let mut out = Vec::new();
        file.read_to_end(&mut out).map_err(|e| err("archive", e))?;
        std::fs::write(&installer, out).map_err(|e| err("installeur", e))?;
    } else if bytes.starts_with(b"MZ") {
        std::fs::write(&installer, bytes).map_err(|e| err("installeur", e))?;
    } else {
        return Err(UpdateError::Install("format d'archive inconnu".into()));
    }
    Ok(Staged::Installer {
        installer,
        args: installer_args.to_vec(),
    })
}

// ---------------------------------------------------------------- autres

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_stage(
    _bytes: &[u8],
    _version: &str,
    _installer_args: &[String],
) -> Result<Staged, UpdateError> {
    Err(UpdateError::Unavailable(
        "aucun paquet de mise à jour pour cette plateforme".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_become_file_names() {
        assert_eq!(file_safe("1.2.3-beta.1"), "1.2.3-beta.1");
        assert_eq!(file_safe("../x y"), ".._x_y");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn extracts_the_app_and_skips_appledouble() {
        let mut tar_bytes = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::fast());
            let mut builder = tar::Builder::new(gz);
            for (path, body) in [
                ("App.app/Contents/Info.plist", b"plist".as_slice()),
                ("._App.app", b"junk"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, path, body).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        let dir = std::env::temp_dir().join(format!("munrel-updater-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = extract_app_tarball(&tar_bytes, &dir).unwrap();
        assert!(app.ends_with("App.app"));
        assert!(app.join("Contents/Info.plist").is_file());
        assert!(!dir.join("._App.app").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
