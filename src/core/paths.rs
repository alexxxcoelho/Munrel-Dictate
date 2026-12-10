// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Where Munrel Dictate reads and writes.
//!
//! Two roots, deliberately separate:
//!
//! * **the app root** (`~/.munrel-dictate`) holds the app's own state —
//!   `settings.json`, `session.json`, `history.jsonl`, `catalog-cache.json`,
//!   the download/installation work area. Removing that folder resets the app
//!   without touching the models (that is what a clean uninstall removes).
//! * **the models root** (`~/.munrel/_system/models`) is the machine-wide tree
//!   the rest of the Munrel suite already uses, so a model downloaded by another
//!   Munrel application is not downloaded twice.
//!
//! Every path can be moved with an absolute environment variable
//! (`MUNREL_DICTATE_HOME`, `MUNREL_DICTATE_MODELS`, `MUNREL_HOME`) — used by
//! the tests and by isolated development runs, never by the product itself.

use std::path::{Path, PathBuf};

/// The app root's files (defined beside their formats).
pub use crate::core::settings::{catalog_cache_path, history_path, session_path, settings_path};

/// Folder name under `$HOME` when nothing overrides it.
pub const APP_DIR_NAME: &str = ".munrel-dictate";
/// Absolute override of the app root.
pub const HOME_ENV: &str = "MUNREL_DICTATE_HOME";
/// Absolute override of the shared models root.
pub const MODELS_ENV: &str = "MUNREL_DICTATE_MODELS";
/// Absolute override of the shared Munrel data root (`munrel_paths`).
pub const MUNREL_HOME_ENV: &str = "MUNREL_HOME";

/// The bundled model's metadata, compiled into the binary.
pub const DEFAULT_MODEL_SPEC: &str = include_str!("../../assets/models/default-model.json");
/// The bundled voice-activity detector's metadata, compiled into the binary.
pub const VAD_MODEL_SPEC: &str = include_str!("../../assets/models/vad-model.json");

/// Extensions a speech model file may have.
pub const MODEL_EXTENSIONS: &[&str] = &[".bin", ".gguf"];
/// Extensions the bundled voice-activity detector may have.
pub const VAD_EXTENSIONS: &[&str] = &[".onnx"];

/// The app root, honouring [`HOME_ENV`] when it is absolute.
/// On iOS, the sandbox container root is read-only on physical devices, so the
/// writable `Library/Application Support` directory is used as the home base.
pub fn app_root() -> PathBuf {
    let override_dir = std::env::var_os(HOME_ENV).map(PathBuf::from);
    let home = dirs::home_dir().map(|home| {
        #[cfg(target_os = "ios")]
        let home = home.join("Library").join("Application Support");
        home
    });
    resolve_app_root(override_dir.as_deref(), home.as_deref())
}

/// The rule behind [`app_root`], without the environment (testable).
///
/// A relative override is ignored rather than resolved against the current
/// directory: a desktop app's cwd is `/` on macOS and wherever the launcher
/// ran on Windows, so a relative root would scatter files invisibly.
pub fn resolve_app_root(override_dir: Option<&Path>, home: Option<&Path>) -> PathBuf {
    match (override_dir, home) {
        (Some(dir), _) if dir.is_absolute() => dir.to_path_buf(),
        (_, Some(home)) if home.is_absolute() => home.join(APP_DIR_NAME),
        // No home directory: never fall back to a relative path.
        _ => std::env::temp_dir().join("munrel-dictate"),
    }
}

/// The shared speech-model tree (`~/.munrel/_system/models` by default).
pub fn models_root() -> PathBuf {
    let override_dir = std::env::var_os(MODELS_ENV).map(PathBuf::from);
    resolve_models_root(override_dir.as_deref(), munrel_paths::base_dir().as_deref())
}

/// The rule behind [`models_root`], without the environment (testable).
pub fn resolve_models_root(override_dir: Option<&Path>, munrel_root: Option<&Path>) -> PathBuf {
    match (override_dir, munrel_root) {
        (Some(dir), _) if dir.is_absolute() => dir.to_path_buf(),
        (_, Some(root)) if root.is_absolute() => root.join("_system").join("models"),
        _ => std::env::temp_dir().join("munrel-models"),
    }
}

/// The app's own state folder (settings, session, history, cache).
pub fn state_dir() -> PathBuf {
    app_root()
}

/// Which shipped files were already verified against their pin (so the
/// bundled model is hashed once, not at every launch).
pub fn verified_files_path() -> PathBuf {
    state_dir().join("verified-files.json")
}

/// Download and installation scratch space, kept beside the state.
pub fn work_dir() -> PathBuf {
    app_root().join("work")
}

/// The macOS `Contents/Resources` directory, or the executable's own folder on
/// Windows and Linux. `None` only when the executable path is unreadable.
pub fn resources_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    #[cfg(target_os = "macos")]
    {
        let resources = dir.parent()?.join("Resources");
        if resources.is_dir() {
            return Some(resources);
        }
    }
    Some(dir.to_path_buf())
}

/// The bundled default speech model, when the package ships it.
pub fn bundled_model_path(file: &str) -> Option<PathBuf> {
    bundled_file_path(file, MODEL_EXTENSIONS)
}

/// A file the package ships in `models/` (the speech model, the VAD), when
/// present. `extensions` restricts what the name may end with.
pub fn bundled_file_path(file: &str, extensions: &[&str]) -> Option<PathBuf> {
    let file = single_component_with(file, extensions)?;
    if let Some(resources) = resources_dir() {
        let packed = resources.join("models").join(&file);
        if packed.is_file() {
            return Some(packed);
        }
    }
    // Development runs (a `cargo run` from the repository, where the bundle
    // does not exist). The path is compiled in; on a released binary it simply
    // does not exist and costs one `is_file` check.
    if cfg!(debug_assertions) {
        let dev = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("models")
            .join(&file);
        if dev.is_file() {
            return Some(dev);
        }
    }
    None
}

/// `file` only when it is one ordinary path component ending in `.bin` or
/// `.gguf` — the name comes from a remote catalogue or a user, never trusted.
pub fn single_component(file: &str) -> Option<String> {
    single_component_with(file, MODEL_EXTENSIONS)
}

/// [`single_component`] with the allowed extensions given (lowercase, dot included).
pub fn single_component_with(file: &str, extensions: &[&str]) -> Option<String> {
    let trimmed = file.trim();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !extensions
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path on the running platform (`/home/user` is relative on Windows).
    fn abs(rest: &str) -> PathBuf {
        Path::new(if cfg!(windows) { r"C:\" } else { "/" }).join(rest)
    }

    #[test]
    fn absolute_override_wins_and_relative_is_ignored() {
        let home = &abs("home/user");
        assert_eq!(
            resolve_app_root(Some(&abs("tmp/capture")), Some(home)),
            abs("tmp/capture")
        );
        assert_eq!(
            resolve_app_root(Some(Path::new("relative/dir")), Some(home)),
            home.join(APP_DIR_NAME)
        );
        assert_eq!(resolve_app_root(None, Some(home)), home.join(APP_DIR_NAME));
    }

    #[test]
    fn no_home_never_yields_a_relative_root() {
        let root = resolve_app_root(None, None);
        assert!(root.is_absolute(), "{root:?}");
    }

    #[test]
    fn models_live_under_the_shared_system_tree() {
        assert_eq!(
            resolve_models_root(None, Some(&abs("home/user/.munrel"))),
            abs("home/user/.munrel/_system/models")
        );
        assert_eq!(
            resolve_models_root(Some(&abs("data/models")), Some(&abs("home/user/.munrel"))),
            abs("data/models")
        );
    }

    #[test]
    fn file_names_must_be_one_safe_component() {
        assert_eq!(
            single_component("ggml-base-q5_1.bin").as_deref(),
            Some("ggml-base-q5_1.bin")
        );
        assert_eq!(
            single_component("model.Q4_K_M.gguf").as_deref(),
            Some("model.Q4_K_M.gguf")
        );
        assert_eq!(single_component("../../etc/passwd"), None);
        assert_eq!(single_component("dir/model.bin"), None);
        assert_eq!(single_component("model.safetensors"), None);
        assert_eq!(single_component(""), None);
        assert_eq!(single_component("sp ace.bin"), None);
        assert_eq!(
            single_component("silero_vad.onnx"),
            None,
            "a model is .bin or .gguf"
        );
        assert_eq!(
            single_component_with("silero_vad.onnx", VAD_EXTENSIONS).as_deref(),
            Some("silero_vad.onnx")
        );
        assert_eq!(
            single_component_with("../silero_vad.onnx", VAD_EXTENSIONS),
            None
        );
    }
}
