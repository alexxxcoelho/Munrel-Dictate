// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! User-data root of the Munrel apps (`~/.munrel`). Per-account folders are
//! resolved by [`profile`]; nothing here moves or copies data.

pub mod process;
pub mod profile;
pub use profile::{active_user_id, data_path, resolve_saved_path};

use std::path::PathBuf;

/// Directory name of the user-data root under `$HOME`.
pub const DIR_NAME: &str = ".munrel";

/// Environment variable that relocates the user-data root (an absolute path).
/// Unset (the normal case) → `~/.munrel`. Used by tools and prototypes that run
/// the real crates against another data root.
pub const HOME_ENV: &str = "MUNREL_HOME";

/// `$MUNREL_HOME` when it is set to an absolute path, else `~/.munrel` (or
/// `Library/Application Support/.munrel` on iOS, where the container root is
/// read-only), or `None` when the home directory cannot be resolved.
pub fn base_dir() -> Option<PathBuf> {
    override_dir(std::env::var_os(HOME_ENV)).or_else(|| {
        dirs::home_dir().map(|home| {
            #[cfg(target_os = "ios")]
            let home = home.join("Library").join("Application Support");
            home.join(DIR_NAME)
        })
    })
}

/// The `MUNREL_HOME` value when usable: non-empty and absolute.
fn override_dir(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(value?);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod home_env_tests {
    use super::override_dir;
    use std::path::PathBuf;

    #[test]
    fn override_needs_an_absolute_path() {
        assert_eq!(override_dir(None), None);
        assert_eq!(override_dir(Some("".into())), None);
        assert_eq!(override_dir(Some("relative/dir".into())), None);
        assert_eq!(
            override_dir(Some("/tmp/munrel-home".into())),
            Some(PathBuf::from("/tmp/munrel-home"))
        );
    }
}
