// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-updater — self-update for an app distributed outside the stores
//!
//! The app names its own **channel** ([`Channel`]): the address of its update
//! manifest, the minisign public key its archives are signed with, and the
//! arguments its Windows installer takes. Nothing in this crate knows which app
//! it updates.
//!
//! Steps (each callable on its own; the app decides how to chain them):
//!
//! 1. [`Updater::check`] reads the manifest and compares versions (semver);
//! 2. [`Updater::download`] downloads the archive and **verifies its
//!    signature** before handing it back: nothing unsigned is ever written to
//!    disk;
//! 3. [`stage`] unpacks it next to the app under another name (macOS
//!    `.<App>.app.update-<version>/<App>.app`; Windows the installer in a
//!    temporary folder), refusing an archive that is not this app;
//! 4. [`hand_over`] starts the helper shipped next to the executable
//!    (`munrel-update-helper`, crate of the same name), and the app quits at
//!    once: the helper waits for it (stops it if it lingers), swaps the app —
//!    or runs the Windows installer with the channel's arguments — starts it
//!    again, and puts the old one back on any failure.
//!
//! [`Flow`] chains them the way every Munrel app does: found and downloaded in
//! the background, applied when the user restarts.
//!
//! The manifest and signature formats are the ones of `tauri-plugin-updater`
//! (minisign, Ed25519; key and signature as base64 of their text files), so an
//! existing release pipeline keeps working.
//!
//! [`distribution`] says whether self-update makes sense at all: a store build
//! (feature `store`, Mac App Store sandbox, MSIX package) or a platform with no
//! published package (Linux, mobile) does not offer it.

mod flow;
mod install;
mod manifest;
mod verify;

pub use flow::{Flow, FlowState};
pub use install::{apply_on_quit, hand_over, helper_path, stage, Staged, HELPER_NAME};
pub use manifest::{Manifest, PlatformEntry};
pub use verify::verify_signature;

use std::time::Duration;

/// Where an app's updates come from. Built by the app; see the crate docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    /// Manifest address. `{{target}}` (`darwin`, `windows`…), `{{arch}}`
    /// (`aarch64`, `x86_64`…) and `{{current_version}}` are filled in.
    pub endpoint: String,
    /// Minisign public key, base64 of the whole `.pub` file.
    pub pubkey: String,
    /// Arguments given to the Windows installer when it replaces the app.
    pub windows_installer_args: Vec<String>,
}

impl Channel {
    /// A channel whose Windows installer runs silently (`/S`, the NSIS
    /// convention); see [`Channel::windows_installer_args`] to change it.
    pub fn new(endpoint: impl Into<String>, pubkey: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            pubkey: pubkey.into(),
            windows_installer_args: vec!["/S".to_owned()],
        }
    }

    /// Replace the Windows installer arguments.
    pub fn windows_installer_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.windows_installer_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Use the address held by the environment variable `var` instead of the
    /// built-in one when it is set and not blank (staging, tests).
    pub fn endpoint_from_env(mut self, var: &str) -> Self {
        if let Some(endpoint) = std::env::var(var).ok().filter(|s| !s.trim().is_empty()) {
            self.endpoint = endpoint;
        }
        self
    }
}

/// Largest update archive accepted.
const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    #[error("mise à jour intégrée indisponible : {0}")]
    Unavailable(String),
    #[error("serveur de mise à jour injoignable : {0}")]
    Network(String),
    #[error("manifeste de mise à jour invalide : {0}")]
    Manifest(String),
    #[error("signature de la mise à jour refusée : {0}")]
    Signature(String),
    #[error("installation impossible : {0}")]
    Install(String),
}

impl UpdateError {
    /// Code court et stable pour l'UI (clé de traduction côté app).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "update_unavailable",
            Self::Network(_) => "update_network",
            Self::Manifest(_) => "update_manifest",
            Self::Signature(_) => "update_signature",
            Self::Install(_) => "update_install",
        }
    }
}

/// Comment ce build est distribué.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Distribution {
    /// Téléchargé depuis le site : la mise à jour intégrée est active.
    Direct,
    /// Distribué par un store : c'est lui qui met l'app à jour.
    Store,
    /// Aucun paquet de mise à jour n'est publié pour cette plateforme.
    Unsupported,
}

/// Distribution de ce build (lue une fois, sans réseau).
pub fn distribution() -> Distribution {
    if cfg!(feature = "store") || cfg!(any(target_os = "ios", target_os = "android")) {
        return Distribution::Store;
    }
    platform_distribution()
}

#[cfg(target_os = "macos")]
fn platform_distribution() -> Distribution {
    // Toute app du Mac App Store tourne dans le bac à sable.
    if std::env::var_os("APP_SANDBOX_CONTAINER_ID").is_some() {
        Distribution::Store
    } else {
        Distribution::Direct
    }
}

#[cfg(windows)]
fn platform_distribution() -> Distribution {
    // Un paquet MSIX (Microsoft Store) est installé sous WindowsApps.
    let packaged = std::env::current_exe()
        .map(|p| {
            p.to_string_lossy()
                .to_ascii_lowercase()
                .contains("\\windowsapps\\")
        })
        .unwrap_or(false);
    if packaged {
        Distribution::Store
    } else {
        Distribution::Direct
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_distribution() -> Distribution {
    Distribution::Unsupported
}

/// Segment `{{target}}` du manifeste (vocabulaire de tauri-plugin-updater).
pub fn target_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// Segment `{{arch}}` du manifeste.
pub fn target_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        "x86" => "i686",
        "arm" => "armv7",
        _ => "x86_64",
    }
}

/// Une version plus récente que celle qui tourne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub current_version: String,
    pub version: String,
    pub notes: Option<String>,
    pub date: Option<String>,
    pub url: String,
    /// Signature minisign (base64 du fichier `.sig`).
    pub signature: String,
}

/// Archive téléchargée et dont la signature est vérifiée.
pub struct VerifiedPackage {
    pub(crate) bytes: Vec<u8>,
    /// The channel's Windows installer arguments, carried to [`stage`].
    pub(crate) installer_args: Vec<String>,
}

impl VerifiedPackage {
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

pub struct Updater {
    channel: Channel,
    current: semver::Version,
    client: reqwest::Client,
}

impl Updater {
    /// An updater for `channel`. `current_version` = the app's
    /// `env!("CARGO_PKG_VERSION")`.
    pub fn for_channel(current_version: &str, channel: Channel) -> Result<Self, UpdateError> {
        let current = parse_version(current_version).ok_or_else(|| {
            UpdateError::Manifest(format!("version courante illisible « {current_version} »"))
        })?;
        if channel.pubkey.trim().is_empty() {
            return Err(UpdateError::Unavailable(
                "aucune clé de signature pour ce canal".into(),
            ));
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(format!("munrel-updater/{current}"))
            .build()
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        Ok(Self {
            channel,
            current,
            client,
        })
    }

    /// Shorthand for [`Updater::for_channel`] with [`Channel::new`].
    pub fn with(current_version: &str, endpoint: &str, pubkey: &str) -> Result<Self, UpdateError> {
        Self::for_channel(current_version, Channel::new(endpoint, pubkey))
    }

    pub fn current_version(&self) -> String {
        self.current.to_string()
    }

    /// Adresse du manifeste pour cette plateforme.
    pub fn manifest_url(&self) -> String {
        self.channel
            .endpoint
            .replace("{{target}}", target_os())
            .replace("{{arch}}", target_arch())
            .replace("{{current_version}}", &self.current.to_string())
    }

    /// Lit le manifeste ; `None` = déjà à jour.
    pub async fn check(&self) -> Result<Option<Update>, UpdateError> {
        if distribution() != Distribution::Direct {
            return Err(UpdateError::Unavailable(format!("{:?}", distribution())));
        }
        let resp = self
            .client
            .get(self.manifest_url())
            .header("Accept", "application/json")
            .header("Cache-Control", "no-cache")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        let status = resp.status();
        // Aucun manifeste publié pour cette plateforme : rien à proposer.
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(UpdateError::Network(format!("HTTP {status}")));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        let manifest: Manifest =
            serde_json::from_str(&text).map_err(|e| UpdateError::Manifest(e.to_string()))?;
        manifest.newer_than(&self.current, &format!("{}-{}", target_os(), target_arch()))
    }

    /// Télécharge l'archive de `update` et vérifie sa signature.
    /// `progress(reçus, total)` est appelé à chaque morceau.
    pub async fn download(
        &self,
        update: &Update,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<VerifiedPackage, UpdateError> {
        let mut resp = self
            .client
            .get(&update.url)
            .header("Accept", "application/octet-stream")
            .send()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(UpdateError::Network(format!("HTTP {}", resp.status())));
        }
        let total = resp.content_length();
        if total.is_some_and(|t| t > MAX_DOWNLOAD_BYTES) {
            return Err(UpdateError::Install("archive trop volumineuse".into()));
        }
        let mut bytes = Vec::with_capacity(total.unwrap_or(0).min(MAX_DOWNLOAD_BYTES) as usize);
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| UpdateError::Network(e.to_string()))?
        {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
                return Err(UpdateError::Install("archive trop volumineuse".into()));
            }
            progress(bytes.len() as u64, total);
        }
        verify_signature(&bytes, &update.signature, &self.channel.pubkey)?;
        tracing::info!(version = %update.version, size = bytes.len(), "update downloaded and verified");
        Ok(VerifiedPackage {
            bytes,
            installer_args: self.channel.windows_installer_args.clone(),
        })
    }
}

/// `1.2.3`, `v1.2.3` ; `None` si illisible.
pub(crate) fn parse_version(text: &str) -> Option<semver::Version> {
    semver::Version::parse(text.trim().trim_start_matches(['v', 'V'])).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::tests::TEST_PUBKEY;

    #[test]
    fn manifest_url_fills_placeholders() {
        let u = Updater::with(
            "0.8.0",
            "https://x/{{target}}-{{arch}}-{{current_version}}.json",
            TEST_PUBKEY,
        )
        .unwrap();
        let url = u.manifest_url();
        assert!(url.starts_with("https://x/"));
        assert!(url.ends_with("-0.8.0.json"));
        assert!(!url.contains("{{"));
    }

    #[test]
    fn a_channel_carries_its_own_endpoint_key_and_installer_args() {
        let channel = Channel::new("https://example.invalid/latest.json", TEST_PUBKEY);
        assert_eq!(channel.windows_installer_args, ["/S"]);
        let channel = channel.windows_installer_args(["/P", "/R"]);
        assert_eq!(channel.windows_installer_args, ["/P", "/R"]);
        let u = Updater::for_channel("1.0.0", channel).unwrap();
        assert_eq!(u.manifest_url(), "https://example.invalid/latest.json");
    }

    #[test]
    fn a_channel_without_a_key_is_unavailable() {
        let err = Updater::for_channel("1.0.0", Channel::new("https://x/m.json", "  "))
            .err()
            .unwrap();
        assert_eq!(err.code(), "update_unavailable");
    }

    #[test]
    fn the_endpoint_override_needs_a_non_blank_variable() {
        let base = Channel::new("https://x/m.json", TEST_PUBKEY);
        let unset = base
            .clone()
            .endpoint_from_env("MUNREL_UPDATER_TEST_UNSET_VARIABLE");
        assert_eq!(unset.endpoint, "https://x/m.json");
    }

    #[test]
    fn versions_accept_a_v_prefix() {
        assert_eq!(
            parse_version("v1.2.3").unwrap(),
            semver::Version::new(1, 2, 3)
        );
        assert!(parse_version("nope").is_none());
    }

    #[test]
    fn versions_compare_as_semver() {
        assert!(parse_version("0.10.0").unwrap() > parse_version("0.9.9").unwrap());
        assert!(parse_version("1.0.0").unwrap() > parse_version("1.0.0-beta.2").unwrap());
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            UpdateError::Signature("x".into()).code(),
            "update_signature"
        );
        assert_eq!(UpdateError::Network("x".into()).code(), "update_network");
    }
}
