// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Account-scoped storage. Only this module knows the stored directory names.
//!
//! A process pins one profile before opening any database, watcher or log.
//! Changing identity requires closing that process; paths never switch underneath
//! open handles. Models and login bootstrap files are machine-scoped.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

static PROFILE: OnceLock<Layout> = OnceLock::new();

/// Root entries that are machine-wide, never rebased into an account.
/// `agent-hub` holds a machine-wide socket at a fixed path that other processes
/// connect to, so it must stay put while it listens. `.DS_Store` is Finder
/// metadata, recreated at will.
const RESERVED_ROOT_ENTRIES: &[&str] = &["users", "_system", "agent-hub", ".DS_Store"];

fn is_reserved_root_entry(name: &std::ffi::OsStr) -> bool {
    RESERVED_ROOT_ENTRIES
        .iter()
        .any(|reserved| name == *reserved)
}

#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
    uid: Option<String>,
}

impl Layout {
    pub fn new(root: PathBuf, uid: Option<&str>) -> io::Result<Self> {
        if let Some(uid) = uid {
            // IDs come from the locally stored account token. Never let a claim
            // become a path separator, Windows drive/ADS, or traversal.
            if uid.is_empty()
                || uid.len() > 200
                || !uid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid storage user ID",
                ));
            }
        }
        Ok(Self {
            root,
            uid: uid.map(str::to_owned),
        })
    }

    pub fn user_root(&self) -> PathBuf {
        match &self.uid {
            Some(uid) => self.root.join("users").join(uid),
            // No account data is ever opened from a signed-out process. Its
            // temporary settings live apart from every authenticated profile.
            None => self
                .root
                .join("_system/login")
                .join(std::process::id().to_string()),
        }
    }

    pub fn path(&self, logical: impl AsRef<Path>) -> PathBuf {
        let logical = logical.as_ref();
        assert!(
            logical
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "storage paths must be relative and traversal-free"
        );
        let mut parts = logical.iter();
        let first = parts.next().and_then(|s| s.to_str()).unwrap_or("");
        let tail: PathBuf = parts.collect();
        match first {
            "models" => self.root.join("_system/models").join(tail),
            "service" => {
                let name = tail.iter().next().and_then(|s| s.to_str()).unwrap_or("");
                match name {
                    "tokens" | "master.key" | "auth_gateway" => {
                        self.root.join("_system/auth").join(tail)
                    }
                    "bin" | "installed.json" => self.root.join("_system/service").join(tail),
                    _ => self.user_root().join("settings").join(tail),
                }
            }
            "echo" => {
                let mut parts = tail.iter();
                let name = parts.next().and_then(|s| s.to_str()).unwrap_or("");
                let rest: PathBuf = parts.collect();
                let base = match name {
                    "models" => self.root.join("_system/models/stt"),
                    "downloads" | "staging" => self.user_root().join("capture").join(name),
                    "cli-token" => self.root.join("_system/auth/cli-token"),
                    "attachments" | "export-build" | "workspace-assets" | "reader" => {
                        self.user_root().join("work").join(name)
                    }
                    n if n.starts_with("documents.db") => self.user_root().join("work").join(n),
                    "exports" if rest.starts_with("memory-corpus") => {
                        self.user_root().join("remember/exports")
                    }
                    "snippets" => self.user_root().join("automate/workflows"),
                    n if n.starts_with("workflow_state.db") => {
                        self.user_root().join("automate").join(n)
                    }
                    "snippets-archive"
                    | "workflow_store.json"
                    | "constants.json"
                    | "scheduled_tasks.json"
                    | "workflow_approvals.json" => self.user_root().join("automate").join(name),
                    "assistant-rules.json" => self.user_root().join("agents/approvals.json"),
                    "lan_sync"
                    | "teams_sync.json"
                    | "connections.json"
                    | "connectors-idempotency.json"
                    | "conversation-voice"
                    | "device-id" => self.user_root().join("collaborate").join(name),
                    "catalog_sync.json" | "recipe_provenance.json" => {
                        self.user_root().join("marketplace").join(name)
                    }
                    "logs" => self.user_root().join("logs"),
                    _ => self.user_root().join("capture").join(name),
                };
                if rest.as_os_str().is_empty() {
                    base
                } else {
                    base.join(rest)
                }
            }
            "assistant" => self.user_root().join("agents").join(tail),
            "agent" => {
                // Older transcripts can share UUIDs with current ones: keep them
                // apart rather than overwrite either conversation.
                if tail.starts_with("sessions") {
                    self.user_root().join("agents/legacy-v1").join(tail)
                } else {
                    self.user_root().join("agents").join(tail)
                }
            }
            "credentials" => self.user_root().join("agents/credentials").join(tail),
            "sync" => self.user_root().join("collaborate/sync").join(tail),
            "skills" => self.user_root().join("agents/skills").join(tail),
            "custom_api_keys.json" | "mcp.json" | "mcp-state.json" => {
                self.user_root().join("agents").join(logical)
            }
            "memory" => self.user_root().join("remember").join(tail),
            // Retention rules and switches: settings, beside the rest of them.
            "retention" => self.user_root().join("settings").join(logical),
            "recordings" => self.user_root().join("capture/recordings").join(tail),
            "brain" => self.user_root().join("remember/legacy-brain").join(tail),
            n if n.starts_with("files_index.db") => self.user_root().join("remember").join(logical),
            "code-index-ignore" => self.user_root().join("remember").join(logical),
            "capture" => self.user_root().join("capture/screen").join(tail),
            "logs" => self.user_root().join("logs").join(tail),
            "bench-data" | "tts-studio" => self.user_root().join("capture").join(logical),
            _ => self.user_root().join("legacy").join(logical),
        }
    }

    /// Rebase only owned old absolute paths. Already migrated, foreign-account,
    /// and external user paths are unchanged. Never fall back to another UID.
    pub fn resolve_saved(&self, path: &Path) -> PathBuf {
        let expanded;
        let path = if let Ok(rest) = path.strip_prefix("~") {
            expanded = self.root.parent().unwrap_or(&self.root).join(rest);
            &expanded
        } else {
            path
        };
        for root in [self.root.clone(), self.root.with_file_name(".budgie")] {
            if let Ok(relative) = path.strip_prefix(&root) {
                if relative.as_os_str().is_empty() {
                    return self.user_root();
                }
                if relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                    && !relative
                        .components()
                        .next()
                        .is_some_and(|c| is_reserved_root_entry(c.as_os_str()))
                {
                    return self.path(relative);
                }
            }
        }
        path.to_owned()
    }
}

fn current() -> &'static Layout {
    {
        static LOGIN: OnceLock<Layout> = OnceLock::new();
        PROFILE.get().unwrap_or_else(|| {
            LOGIN.get_or_init(|| {
                Layout::new(super::base_dir().expect("home directory unavailable"), None)
                    .expect("login storage layout")
            })
        })
    }
}

/// Resolve a logical resource name to its current domain. Disk
/// layout and release/bundle identifiers are independent contracts.
pub fn data_path(logical: impl AsRef<Path>) -> PathBuf {
    current().path(logical)
}
pub fn machine_path(relative: impl AsRef<Path>) -> PathBuf {
    let relative = relative.as_ref();
    assert!(relative
        .components()
        .all(|c| matches!(c, Component::Normal(_))));
    super::base_dir()
        .expect("home directory unavailable")
        .join("_system")
        .join(relative)
}
pub fn user_root() -> PathBuf {
    current().user_root()
}
pub fn profile_is_initialized() -> bool {
    PROFILE.get().is_some()
}
pub fn matches_user(uid: Option<&str>) -> bool {
    PROFILE.get().is_none_or(|p| p.uid.as_deref() == uid)
}
pub fn active_user_id() -> Option<&'static str> {
    current().uid.as_deref()
}
pub fn resolve_saved_path(path: impl AsRef<Path>) -> PathBuf {
    current().resolve_saved(path.as_ref())
}

/// Serde adapter for saved file references (not user-authored text).
pub fn deserialize_path_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(d)?;
    Ok(resolve_saved_path(&value).to_string_lossy().into_owned())
}

pub fn deserialize_optional_path<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PathBuf>, D::Error> {
    let value = <Option<PathBuf> as serde::Deserialize>::deserialize(d)?;
    Ok(value.map(resolve_saved_path))
}

/// Pin the account whose folders this process reads and writes. Called once,
/// before any database, watcher or log opens; changing identity needs a restart.
pub fn pin_existing_profile(uid: Option<&str>) -> io::Result<()> {
    let layout = Layout::new(
        super::base_dir().ok_or_else(|| io::Error::other("no home directory"))?,
        uid,
    )?;
    fs::create_dir_all(layout.user_root())?;
    PROFILE
        .set(layout)
        .map_err(|_| io::Error::other("storage profile already pinned"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(root: &Path, uid: &str) -> Layout {
        Layout::new(root.to_owned(), Some(uid)).unwrap()
    }

    #[test]
    fn profile_domains_and_models_are_explicit() {
        let tmp = tempfile::tempdir().unwrap();
        let a = layout(tmp.path(), "alice");
        let b = layout(tmp.path(), "bob");
        for (old, new) in [
            ("echo/documents.db-wal", "work/documents.db-wal"),
            (
                "echo/attachments/page/file.png",
                "work/attachments/page/file.png",
            ),
            (
                "echo/recordings/take/audio.flac",
                "capture/recordings/take/audio.flac",
            ),
            (
                "assistant/sessions/session.jsonl",
                "agents/sessions/session.jsonl",
            ),
            (
                "agent/sessions/session.jsonl",
                "agents/legacy-v1/sessions/session.jsonl",
            ),
            ("skills/a/SKILL.md", "agents/skills/a/SKILL.md"),
            ("memory/memory.db", "remember/memory.db"),
            ("files_index.db-wal", "remember/files_index.db-wal"),
            (
                "echo/workflow_state.db-wal",
                "automate/workflow_state.db-wal",
            ),
            (
                "echo/snippets/recipe.yaml",
                "automate/workflows/recipe.yaml",
            ),
            ("echo/lan_sync/peer.json", "collaborate/lan_sync/peer.json"),
            ("echo/catalog_sync.json", "marketplace/catalog_sync.json"),
            ("unknown/.hidden", "legacy/unknown/.hidden"),
        ] {
            assert_eq!(a.path(old), a.user_root().join(new), "{old}");
            assert_ne!(a.path(old), b.path(old), "{old} must be private");
        }
        assert_eq!(a.path("models/stt/model"), b.path("models/stt/model"));
        assert_eq!(
            a.path("models/stt/model"),
            tmp.path().join("_system/models/stt/model")
        );
    }

    #[test]
    fn saved_paths_rebase_owned_data_only_and_never_other_users() {
        let tmp = tempfile::tempdir().unwrap();
        let a = layout(&tmp.path().join(".munrel"), "alice");
        assert_eq!(
            a.resolve_saved(&a.root.join("echo/recordings/a/audio.flac")),
            a.path("echo/recordings/a/audio.flac")
        );
        assert_eq!(
            a.resolve_saved(&tmp.path().join(".budgie/echo/attachments/a/file")),
            a.path("echo/attachments/a/file")
        );
        for p in [
            a.path("echo/recordings/a/audio.flac"),
            a.root.join("users/bob/capture/recordings/b/audio.flac"),
            tmp.path().join("external.wav"),
            a.root.join("echo/../users/bob/file"),
        ] {
            assert_eq!(a.resolve_saved(&p), p);
        }
    }

    #[test]
    fn unsafe_uids_are_rejected() {
        for id in [
            "", "..", ".", "../alice", "a/b", "a\\b", "C:alice", " alice", "é",
        ] {
            assert!(
                Layout::new(PathBuf::from("root"), Some(id)).is_err(),
                "{id}"
            );
        }
    }
}
