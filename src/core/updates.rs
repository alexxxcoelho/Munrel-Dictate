// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Munrel Dictate's own update channel, and when it may be asked.
//!
//! * **Channel**: the manifest `latest.json` attached to the newest GitHub
//!   release (written and signed by `.github/workflows/release.yml`), checked
//!   against this app's minisign public key. The key is injected at build time
//!   (`MUNREL_DICTATE_UPDATE_PUBKEY`); a build without
//!   it (a fork, a local build) has no self-update, and says so.
//! * **When**: on request (« Vérifier les mises à jour »), always; and on its
//!   own shortly after launch, then every few hours while the app runs, unless
//!   the user turned the automatic check off (Réglages › À propos).
//! * **Download**: an automatic check downloads what it finds, in silence, and
//!   only then says so ([`UpdateState::Ready`]); a check on request offers it.
//! * **Install**: from a signed archive, when the user restarts the app (or, on
//!   macOS, quits it). Never under a running app, never by itself.

use std::time::Duration;

use munrel_updater::Channel;

/// The newest release's manifest. GitHub redirects `latest/download` to the
/// asset of the most recent non-prerelease release.
pub const MANIFEST_URL: &str =
    "https://github.com/alexxxcoelho/Munrel-Dictate/releases/latest/download/latest.json";

/// Manifest address override (staging, tests). The signature is still checked
/// against the built-in key.
pub const MANIFEST_URL_ENV: &str = "MUNREL_DICTATE_UPDATE_ENDPOINT";

/// The Windows installer replaces the app silently and starts it again.
pub const WINDOWS_INSTALLER_ARGS: [&str; 2] = ["/S", "/R"];

/// First automatic check after launch (never in the way of the start).
pub const AUTO_CHECK_DELAY: Duration = Duration::from_secs(30);

/// Then this often while the app runs: it lives in the menu bar for days.
pub const AUTO_CHECK_EVERY: Duration = Duration::from_secs(3 * 60 * 60);

/// The minisign public key (base64 of the `.pub` file) this build trusts.
pub fn public_key() -> Option<&'static str> {
    key_from(option_env!("MUNREL_DICTATE_UPDATE_PUBKEY"))
}

fn key_from(compiled: Option<&'static str>) -> Option<&'static str> {
    compiled
        .map(str::trim)
        .filter(|key| !key.is_empty() && key.len() <= 512)
}

/// This app's channel, or `None` when the build carries no key.
pub fn channel() -> Option<Channel> {
    channel_with(public_key())
}

fn channel_with(key: Option<&str>) -> Option<Channel> {
    let key = key?;
    Some(
        Channel::new(MANIFEST_URL, key)
            .endpoint_from_env(MANIFEST_URL_ENV)
            .windows_installer_args(WINDOWS_INSTALLER_ARGS),
    )
}

/// The version that ran before, when this launch is the first of a new one
/// (an update was installed). `None` on the very first launch and on an
/// ordinary one.
pub fn updated_from(last_run: &str, current: &str) -> Option<String> {
    let last_run = last_run.trim();
    (!last_run.is_empty() && last_run != current.trim()).then(|| last_run.to_owned())
}

/// What the window shows about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// Nothing asked yet in this launch.
    Idle,
    /// This build has no update channel (no key, store build, Linux).
    Unavailable,
    Checking,
    UpToDate,
    /// A newer version waits for the user's confirmation.
    Available {
        version: String,
        notes: Option<String>,
    },
    /// Download and signature check, `percent` 0–100 (`None`: size unknown).
    Downloading {
        version: String,
        percent: Option<u8>,
    },
    /// Downloaded, verified and unpacked: a restart applies it.
    Ready {
        version: String,
        notes: Option<String>,
    },
    /// Installed: the app quits and starts again.
    Restarting {
        version: String,
    },
    /// `code` = `munrel_updater::UpdateError::code`.
    Failed {
        code: String,
    },
}

impl UpdateState {
    /// The discreet banner is shown for these states only.
    pub fn wants_banner(&self) -> bool {
        matches!(
            self,
            Self::Available { .. }
                | Self::Downloading { .. }
                | Self::Ready { .. }
                | Self::Restarting { .. }
        )
    }

    /// One line for the Settings rail and the banner: a French message id
    /// with `{}` placeholders and its arguments, as the translation catalogs
    /// take them (`PO.translate(id, &args)`).
    pub fn message_parts(&self) -> (&'static str, Vec<String>) {
        match self {
            Self::Idle => ("Vérifier les mises à jour", vec![]),
            Self::Unavailable => (UNAVAILABLE, vec![]),
            Self::Checking => ("Recherche d'une mise à jour…", vec![]),
            Self::UpToDate => ("Munrel Dictate est à jour", vec![]),
            Self::Available { version, .. } => ("Version {} disponible", vec![version.clone()]),
            Self::Downloading {
                version,
                percent: Some(p),
            } => (
                "Téléchargement de la version {} ({} %)",
                vec![version.clone(), p.to_string()],
            ),
            Self::Downloading {
                version,
                percent: None,
            } => ("Téléchargement de la version {}…", vec![version.clone()]),
            Self::Ready { version, .. } => ("Version {} prête à installer", vec![version.clone()]),
            Self::Restarting { version } => {
                ("Version {} installée : redémarrage…", vec![version.clone()])
            }
            Self::Failed { code } => (failure(code), vec![]),
        }
    }

    /// [`UpdateState::message_parts`] in French (logs, tests).
    pub fn message(&self) -> String {
        let (template, args) = self.message_parts();
        let mut out = String::new();
        let mut args = args.into_iter();
        let mut rest = template;
        while let Some(at) = rest.find("{}") {
            out.push_str(&rest[..at]);
            out.push_str(&args.next().unwrap_or_default());
            rest = &rest[at + 2..];
        }
        out.push_str(rest);
        out
    }
}

const UNAVAILABLE: &str = "Mises à jour automatiques indisponibles dans cette version";

fn failure(code: &str) -> &'static str {
    match code {
        "update_network" => "Serveur de mise à jour injoignable. Réessayez plus tard.",
        "update_signature" => "La mise à jour n'est pas signée par Munrel : elle a été refusée.",
        "update_install" => "La mise à jour n'a pas pu être installée.",
        "update_unavailable" => UNAVAILABLE,
        _ => "La mise à jour a échoué.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_version_at_launch_is_an_installed_update() {
        assert_eq!(updated_from("", "0.1.0"), None, "first launch");
        assert_eq!(updated_from("0.1.0", "0.1.0"), None);
        assert_eq!(updated_from("0.1.0", "0.2.0").as_deref(), Some("0.1.0"));
    }

    #[test]
    fn no_key_no_channel() {
        assert!(channel_with(None).is_none());
        assert_eq!(key_from(Some("  ")), None);
        assert_eq!(key_from(None), None);
        let channel = channel_with(Some("a2V5")).expect("channel");
        assert_eq!(channel.pubkey, "a2V5");
        assert_eq!(channel.windows_installer_args, WINDOWS_INSTALLER_ARGS);
        assert!(MANIFEST_URL.starts_with("https://github.com/"));
        assert!(MANIFEST_URL.ends_with("/releases/latest/download/latest.json"));
    }

    #[test]
    fn every_state_has_a_message() {
        let states = [
            UpdateState::Idle,
            UpdateState::Unavailable,
            UpdateState::Checking,
            UpdateState::UpToDate,
            UpdateState::Available {
                version: "0.2.0".into(),
                notes: None,
            },
            UpdateState::Downloading {
                version: "0.2.0".into(),
                percent: Some(40),
            },
            UpdateState::Downloading {
                version: "0.2.0".into(),
                percent: None,
            },
            UpdateState::Ready {
                version: "0.2.0".into(),
                notes: None,
            },
            UpdateState::Restarting {
                version: "0.2.0".into(),
            },
            UpdateState::Failed {
                code: "update_signature".into(),
            },
            UpdateState::Failed {
                code: "something_else".into(),
            },
        ];
        for state in &states {
            assert!(!state.message().trim().is_empty(), "{state:?}");
        }
        assert_eq!(
            UpdateState::Downloading {
                version: "0.2.0".into(),
                percent: Some(40)
            }
            .message(),
            "Téléchargement de la version 0.2.0 (40 %)"
        );
        assert_eq!(
            UpdateState::Available {
                version: "0.2.0".into(),
                notes: None
            }
            .message_parts()
            .1,
            ["0.2.0"]
        );
        assert_eq!(
            UpdateState::Failed {
                code: "update_signature".into()
            }
            .message(),
            "La mise à jour n'est pas signée par Munrel : elle a été refusée."
        );
        assert!(
            UpdateState::Available {
                version: "0.2.0".into(),
                notes: None
            }
            .wants_banner()
        );
        assert!(!UpdateState::UpToDate.wants_banner());
        assert!(!UpdateState::Failed { code: "x".into() }.wants_banner());
    }
}
