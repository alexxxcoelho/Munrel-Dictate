// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where the shipped licence notices live, for the About page.
//!
//! The packaging scripts copy `NOTICE` (with the "Powered by Munrel"
//! attribution required under AGPL-3.0 section 7(b)), `THIRD_PARTY_LICENSES.txt`,
//! `LICENSE`, `LICENSE-MODELS.md` and `COMMERCIAL.md` next to the binary:
//!
//! - macOS: `Munrel Dictate.app/Contents/Resources/`
//!   (the binary is in `Contents/MacOS/`);
//! - Windows: `<install dir>\licenses\` (the binary is in `<install dir>`).
//!
//! A development build has no bundle: the About page then opens the public
//! copy of `NOTICE` instead.

use std::path::{Path, PathBuf};

/// File the About page looks for to recognise the notices folder.
pub const NOTICE_FILE: &str = "NOTICE";

/// Public copy, used when the app does not run from a packaged build.
pub const NOTICE_URL: &str = "https://github.com/alexxxcoelho/Munrel-Dictate/blob/main/NOTICE";

/// Folders that may hold the notices, most specific first.
pub fn candidate_dirs(executable: &Path) -> Vec<PathBuf> {
    let Some(bin_dir) = executable.parent() else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    if let Some(contents) = bin_dir.parent() {
        dirs.push(contents.join("Resources"));
    }
    dirs.push(bin_dir.join("licenses"));
    dirs
}

/// The first candidate folder that contains `NOTICE`, if any.
pub fn notices_dir(executable: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    candidate_dirs(executable)
        .into_iter()
        .find(|dir| exists(&dir.join(NOTICE_FILE)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only(present: &'static str) -> impl Fn(&Path) -> bool {
        move |path: &Path| path == Path::new(present)
    }

    #[test]
    fn finds_the_macos_bundle_resources() {
        let exe = Path::new("/Applications/Munrel Dictate.app/Contents/MacOS/munrel-dictate");
        let found = notices_dir(
            exe,
            only("/Applications/Munrel Dictate.app/Contents/Resources/NOTICE"),
        );
        assert_eq!(
            found,
            Some(PathBuf::from(
                "/Applications/Munrel Dictate.app/Contents/Resources"
            ))
        );
    }

    #[test]
    fn finds_the_windows_licenses_folder() {
        let exe = Path::new("/install/Munrel Dictate/munrel-dictate.exe");
        let found = notices_dir(exe, only("/install/Munrel Dictate/licenses/NOTICE"));
        assert_eq!(
            found,
            Some(PathBuf::from("/install/Munrel Dictate/licenses"))
        );
    }

    #[test]
    fn a_development_build_has_none() {
        let exe = Path::new("/work/target/debug/munrel-dictate");
        assert_eq!(notices_dir(exe, |_| false), None);
        assert!(NOTICE_URL.starts_with("https://"));
    }

    #[test]
    fn a_bare_name_yields_no_candidate() {
        assert!(
            candidate_dirs(Path::new("munrel-dictate"))
                .iter()
                .all(|dir| dir.ends_with("licenses"))
        );
    }
}
