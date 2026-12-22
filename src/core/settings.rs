// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Settings, as one file of the app root, and who is signed in.
//!
//! The settings file is boring on purpose: one JSON object, atomically
//! replaced on every write, mode `0600` on Unix (nothing secret in it: the
//! account's tokens live in the OS secret store, see `backend::cloud`). A
//! corrupt file never
//! blocks the app — it is moved aside and the defaults take over, and the UI
//! can tell the user where the old file went.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::paths;

/// Current settings schema. Bumping it is only needed for a destructive
/// migration; unknown fields are ignored and missing ones default.
pub const SCHEMA_VERSION: u32 = 1;

/// Production gateway (release builds).
pub const DEFAULT_GATEWAY_URL: &str = "https://api.munrel.com";
/// Local gateway (debug builds, `MUNREL_ENV=dev`), as the rest of the suite.
pub const DEV_GATEWAY_URL: &str = "http://localhost:3080";

/// The gateway this run talks to, chosen like the rest of the Munrel suite:
/// `MUNREL_GATEWAY_URL` if set, else `MUNREL_ENV` (`dev`, `development`,
/// `staging`, `local` → local gateway; anything else → production), else the
/// build (debug → local gateway, release → production). Never stored: a
/// `cargo run` must not sign in against production, and a one-off override
/// must not stick.
pub fn gateway_for(env_url: Option<&str>, env_kind: Option<&str>, debug: bool) -> String {
    if let Some(url) = env_url.filter(|url| !url.trim().is_empty()) {
        return normalize_gateway(url);
    }
    if let Some(kind) = env_kind
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
    {
        return match kind.as_str() {
            "dev" | "development" | "staging" | "local" => DEV_GATEWAY_URL,
            _ => DEFAULT_GATEWAY_URL,
        }
        .to_owned();
    }
    if debug {
        DEV_GATEWAY_URL
    } else {
        DEFAULT_GATEWAY_URL
    }
    .to_owned()
}

/// [`gateway_for`] with this process's environment and build.
///
/// Mobile targets default to production even in debug builds because
/// `localhost:3080` is unreachable from a device or Android emulator.
pub fn resolved_gateway() -> String {
    let default_to_dev =
        cfg!(debug_assertions) && !cfg!(any(target_os = "ios", target_os = "android"));
    gateway_for(
        std::env::var("MUNREL_GATEWAY_URL").ok().as_deref(),
        std::env::var("MUNREL_ENV").ok().as_deref(),
        default_to_dev,
    )
}

pub fn settings_path() -> PathBuf {
    paths::state_dir().join("settings.json")
}

/// Where earlier builds kept the session in plain text. Read once at launch
/// to move it into the OS secret store, then deleted.
pub fn session_path() -> PathBuf {
    paths::state_dir().join("session.json")
}

pub fn history_path() -> PathBuf {
    paths::state_dir().join("history.jsonl")
}

pub fn catalog_cache_path() -> PathBuf {
    paths::state_dir().join("catalog-cache.json")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub schema_version: u32,
    /// Global chord that starts and stops a dictation (`Ctrl+Shift+Space`).
    pub hotkey: String,
    /// Chord that pauses a take while it runs.
    pub pause_hotkey: String,
    /// `toggle` or `push_to_talk`.
    pub activation_mode: String,
    /// `auto` or an ISO code; negotiated against the model's language list.
    pub language: String,
    /// Last spoken dictation language remembered across takes (used as initial
    /// Cohere language when `language == "auto"`).
    pub last_spoken_language: Option<String>,
    /// « Nettoyage Scribe »: the local Scribe pass on every finished
    /// dictation, with the one fixed control line
    /// (`munrel_scribe_runtime::DICTATION_CONTROL`). Enabled by default; takes
    /// ignore it safely until a Scribe runtime and model are installed.
    /// Settings written by earlier versions may still carry a `preset` key:
    /// it is ignored.
    pub scribe_enabled: bool,
    /// Put the result on the clipboard.
    pub auto_copy: bool,
    /// Paste the result into the app that was in front.
    pub auto_paste: bool,
    /// Start / stop / done clicks.
    pub sound_effects: bool,
    /// Silence the other apps (music, video) while a take records.
    pub mute_other_apps: bool,
    /// The microphone a take records from (a device name); `None` = the
    /// system default.
    pub input_device: Option<String>,
    /// Général › « Indicateur d'enregistrement » (Munrel's `echo.bubble_type`):
    /// `notch` (glued under the menu bar), `bubble` (floating, moved by hand)
    /// or `none`.
    pub indicator: String,
    /// Réglages › Dictée › Sortie: the output device id; `None` = the system
    /// default (shared panel, key `echo.default_audio_output_device`).
    pub output_device: Option<String>,
    /// Avancé › « Décharger le modèle après », in minutes (0 = at once).
    pub model_ttl_minutes: u32,
    /// Avancé › « Ignorer les blancs » / « Filtrer ce qui n'est pas de la
    /// parole »: stored like Munrel's (the engine does not read them yet).
    pub stt_suppress_blank: bool,
    pub stt_suppress_non_speech_tokens: bool,
    /// Avancé › « Appareil de calcul »: `auto`, `cpu` or a device id.
    pub stt_gpu_device: String,
    /// Avancé › « Silence maximal conservé (s) »; 0 = keep every silence.
    pub silence_trim_secs: f32,
    /// Installed catalogue model id; `None` = the bundled model.
    pub model_id: Option<String>,
    /// A model adopted through the advanced import (mutually exclusive with
    /// `model_id`; both are cleared in favour of one another).
    pub imported_model: Option<ImportedModel>,
    /// Resolved at each launch ([`resolved_gateway`]), never written: a
    /// `gateway_url` key left by an earlier version is ignored.
    #[serde(skip, default = "resolved_gateway")]
    pub gateway_url: String,
    /// Advanced model import (local file / Hugging Face link). Off by default.
    pub advanced_mode: bool,
    /// PostHog EU telemetry. Off by default; the UI asks explicitly.
    pub telemetry_opt_in: bool,
    /// Feature tips switched off (Réglages › Général).
    pub tips_off: bool,
    /// The feature tips already shown, by id.
    pub tips_seen: Vec<String>,
    /// First-run tour already seen.
    pub onboarded: bool,
    /// The onboarding step on screen last (its slug), to reopen there.
    pub onboarding_step: String,
    /// Anonymous install id, generated the first time telemetry is enabled
    /// and erased as soon as it is turned off (see [`Settings::sanitize`]).
    pub install_id: String,
    /// The anonymous install count (`backend::install_count`): the user's
    /// choice, `None` while it was never put to them. A new install is asked
    /// at the end of the onboarding, where the switch is on; one from before
    /// the count existed stays off unless the user turns it on.
    pub install_count: Option<bool>,
    /// Random id of the install count, unrelated to `install_id` and to the
    /// account; erased as soon as the count is turned off.
    pub install_count_id: String,
    /// The day (UTC, `YYYY-MM-DD`) of the last report.
    pub install_count_day: String,
    /// The install count was announced to an install older than it.
    pub install_count_announced: bool,
    /// Finished dictations (drives the upsell card cadence and nothing else).
    pub usage_count: u32,
    /// The « Passer à Munrel » card was refused (its « × »): it never comes
    /// back. The popover's link stays.
    pub upsell_off: bool,
    /// `usage_count` when the card last appeared (`core::upsell` cadence).
    pub upsell_shown_at: Option<u32>,
    /// Look for a new version after launch, then every few hours
    /// (`core::updates`). On by default. Earlier versions wrote another key,
    /// `update_check_auto`, always `false` as no screen offered the choice: it
    /// is ignored, so that it does not pass for a refusal.
    pub auto_update_check: bool,
    /// When updates were last looked for (RFC 3339), automatically or not.
    pub update_checked_at: Option<String>,
    /// The version that ran last; a different one at launch means an update
    /// was installed (`core::updates::updated_from`).
    pub last_run_version: String,
    /// When the account's separate marketing consent was given (RFC 3339).
    pub marketing_consent_at: Option<String>,
    /// Interface language (`fr`, `en`…); empty = the system's.
    pub ui_language: String,
    /// Start the app when the user logs in.
    pub launch_at_login: bool,
    /// Even out the microphone level (automatic gain).
    pub normalize_level: bool,
    /// After an automatic paste, put the previous clipboard back.
    pub restore_clipboard: bool,
    /// Active formatting transform (`"local_clean"` by default: 100% local
    /// Scribe cleanup, offline, zero cost). Online AI transforms are OFF by
    /// default.
    pub ai_transform: String,
    /// Target language code for the Translation transform (`"en"`, `"fr"`, …).
    pub ai_translation_lang: String,
    /// The AI providers and the model in use, under the keys of
    /// `munrel-providers`. Never holds a key.
    pub ai_store: std::collections::BTreeMap<String, String>,
    /// Optional global shortcut that cycles through transforms.
    pub ai_transform_hotkey: String,
    /// Voice selection editing (Speak to Edit): opt-in, off by default.
    pub speak_to_edit_enabled: bool,
    /// Read the active application, window title and accessibility text when a
    /// dictation starts, so the decision model can suggest the right preset.
    pub transcription_context_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            hotkey: munrel_shortcuts::APP_STORE_DEFAULT_RECORD.to_owned(),
            pause_hotkey: munrel_shortcuts::DEFAULT_PAUSE.to_owned(),
            activation_mode: "toggle".to_owned(),
            language: "auto".to_owned(),
            last_spoken_language: None,
            scribe_enabled: true,
            auto_copy: true,
            auto_paste: true,
            sound_effects: true,
            mute_other_apps: false,
            input_device: None,
            output_device: None,
            indicator: "notch".to_owned(),
            model_ttl_minutes: 60,
            stt_suppress_blank: true,
            stt_suppress_non_speech_tokens: true,
            stt_gpu_device: "auto".to_owned(),
            silence_trim_secs: 2.0,
            model_id: None,
            imported_model: None,
            gateway_url: resolved_gateway(),
            advanced_mode: false,
            telemetry_opt_in: false,
            tips_off: false,
            tips_seen: Vec::new(),
            onboarded: false,
            onboarding_step: String::new(),
            install_id: String::new(),
            install_count: None,
            install_count_id: String::new(),
            install_count_day: String::new(),
            install_count_announced: false,
            usage_count: 0,
            upsell_off: false,
            upsell_shown_at: None,
            auto_update_check: true,
            update_checked_at: None,
            last_run_version: String::new(),
            marketing_consent_at: None,
            ui_language: String::new(),
            launch_at_login: false,
            normalize_level: true,
            restore_clipboard: true,
            ai_transform: munrel_live::presets::LOCAL_CLEAN_PRESET_ID.to_owned(),
            ai_translation_lang: "en".to_owned(),
            ai_store: std::collections::BTreeMap::new(),
            ai_transform_hotkey: String::new(),
            speak_to_edit_enabled: false,
            transcription_context_enabled: true,
        }
    }
}

impl Settings {
    /// Read `path`, or the defaults when it does not exist. A corrupt file is
    /// renamed to `<name>.corrupt` and the returned warning names it.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return (Self::default(), None);
            }
            Err(error) => {
                return (
                    Self::default(),
                    Some(format!(
                        "réglages illisibles ({}), valeurs par défaut utilisées",
                        error
                    )),
                );
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(mut settings) => {
                settings.sanitize();
                (settings, None)
            }
            Err(error) => {
                let backup = path.with_extension("json.corrupt");
                let _ = fs::rename(path, &backup);
                (
                    Self::default(),
                    Some(format!(
                        "réglages invalides ({}), valeurs par défaut utilisées ; ancien fichier : {}",
                        error,
                        backup.display()
                    )),
                )
            }
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_private(path, &bytes)
    }

    /// Clamp every free-form field to a value the rest of the code accepts.
    /// Called on load and before every save, so a hand-edited file cannot make
    /// the app write outside its roots or call an unexpected host.
    pub fn sanitize(&mut self) {
        self.schema_version = SCHEMA_VERSION;
        self.hotkey = self.hotkey.trim().trim_matches('"').to_owned();
        if self.hotkey.is_empty() {
            self.hotkey = munrel_shortcuts::APP_STORE_DEFAULT_RECORD.to_owned();
        }
        self.pause_hotkey = self.pause_hotkey.trim().trim_matches('"').to_owned();
        if self.pause_hotkey.is_empty() {
            self.pause_hotkey = munrel_shortcuts::DEFAULT_PAUSE.to_owned();
        }
        self.activation_mode = match self.activation_mode.trim() {
            "push_to_talk" | "push-to-talk" | "ptt" => "push_to_talk".to_owned(),
            _ => "toggle".to_owned(),
        };
        self.language = normalize_language(&self.language);
        self.last_spoken_language = self
            .last_spoken_language
            .take()
            .map(|lang| normalize_language(&lang))
            .filter(|lang| lang != "auto");
        self.model_id = self
            .model_id
            .take()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty() && id.len() <= 255);
        self.imported_model = self
            .imported_model
            .take()
            .and_then(|imported| imported.sanitized());
        // One active model: an adopted file wins over a catalogue id.
        if self.imported_model.is_some() {
            self.model_id = None;
        }
        self.gateway_url = normalize_gateway(&self.gateway_url);
        self.install_id = self.install_id.trim().to_owned();
        if self.install_id.len() > 64
            || !self
                .install_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            self.install_id.clear();
        }
        // Withdrawing consent erases the install id: nothing can tie a later
        // opt-in to the events sent before.
        if !self.telemetry_opt_in {
            self.install_id.clear();
        }
        if self.install_count != Some(true) {
            self.install_count_id.clear();
            self.install_count_day.clear();
        }
        if uuid::Uuid::parse_str(&self.install_count_id).is_err() {
            self.install_count_id.clear();
        }
        self.update_checked_at = self
            .update_checked_at
            .take()
            .map(|at| at.trim().to_owned())
            .filter(|at| !at.is_empty() && at.len() <= 64);
        self.last_run_version = self.last_run_version.trim().to_owned();
        if self.last_run_version.len() > 32 {
            self.last_run_version.clear();
        }
        self.marketing_consent_at = self
            .marketing_consent_at
            .take()
            .map(|at| at.trim().to_owned())
            .filter(|at| !at.is_empty() && at.len() <= 64);
        self.ai_transform = self.ai_transform.trim().chars().take(80).collect();
        if self.ai_transform.is_empty() {
            self.ai_transform = munrel_live::presets::LOCAL_CLEAN_PRESET_ID.to_owned();
        }
        self.ai_translation_lang =
            munrel_live::presets::normalize_target_language(&self.ai_translation_lang);
        self.ai_transform_hotkey = self
            .ai_transform_hotkey
            .trim()
            .trim_matches('"')
            .chars()
            .take(64)
            .collect();
    }

    /// What the install count's switch shows.
    pub fn install_count_shown(&self) -> bool {
        self.install_count.unwrap_or(!self.onboarded)
    }

    /// The onboarding ended: its last step showed the install count's switch,
    /// so what it showed becomes the choice.
    pub fn complete_onboarding(&mut self) {
        if !self.onboarded && self.install_count.is_none() {
            self.install_count = Some(true);
        }
        self.onboarded = true;
    }

    /// The id to report on `today`, or `None` when nothing is to be sent. The
    /// day is taken at once: a report that fails is not sent again.
    pub fn take_install_report(&mut self, today: &str) -> Option<String> {
        if !self.onboarded || self.install_count != Some(true) || self.install_count_day == today {
            return None;
        }
        if self.install_count_id.is_empty() {
            self.install_count_id = uuid::Uuid::new_v4().to_string();
        }
        self.install_count_day = today.to_owned();
        Some(self.install_count_id.clone())
    }

    /// The anonymous install id, created on first use (telemetry only).
    pub fn ensure_install_id(&mut self) -> String {
        if self.install_id.is_empty() {
            self.install_id = uuid::Uuid::new_v4().to_string();
        }
        self.install_id.clone()
    }
}

/// `auto`, or a lowercase BCP-47-ish tag (`fr`, `en-us`) of at most 12 chars.
pub fn normalize_language(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase().replace('_', "-");
    if value.is_empty() || value == "auto" {
        return "auto".to_owned();
    }
    let valid = value.len() <= 12
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !value.starts_with('-')
        && !value.ends_with('-');
    if valid { value } else { "auto".to_owned() }
}

/// `https://…`, or `http://` for a loopback staging gateway only. Anything
/// else falls back to production rather than letting a typo exfiltrate a
/// bearer token to an arbitrary scheme.
pub fn normalize_gateway(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_GATEWAY_URL.to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return trimmed.to_owned();
    }
    if let Some(rest) = lower.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or_default();
        let host = host.split(':').next().unwrap_or_default();
        if matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1") {
            return trimmed.to_owned();
        }
    }
    DEFAULT_GATEWAY_URL.to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedModel {
    /// Absolute path to the copied weights (inside the models root).
    pub path: String,
    pub name: String,
    /// Engine family; `None` lets the loader read the GGUF architecture.
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    /// Where it came from (`local` or the Hugging Face URL).
    #[serde(default)]
    pub source: String,
}

impl ImportedModel {
    /// Keep only what the loader can use: an absolute path inside the models
    /// root, a known family, a plausible size.
    pub fn sanitized(self) -> Option<Self> {
        let path = std::path::PathBuf::from(self.path.trim());
        if !path.is_absolute() {
            return None;
        }
        let name = self.name.trim().to_owned();
        if name.is_empty() || name.len() > 255 || name.contains(['/', '\\']) {
            return None;
        }
        let family = match self.family.as_deref().map(str::trim) {
            Some("WhisperCPP") => Some("WhisperCPP".to_owned()),
            _ => None,
        };
        let sha256 =
            if self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                self.sha256.to_ascii_lowercase()
            } else {
                String::new()
            };
        Some(Self {
            path: path.to_string_lossy().into_owned(),
            name,
            family,
            sha256,
            size_bytes: self.size_bytes,
            source: self.source.chars().take(500).collect(),
        })
    }
}

/// Who is signed in, as the window shows it. The tokens are not here: they
/// stay in the OS secret store (`backend::cloud`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub user_id: String,
    pub email: String,
}

impl Session {
    pub fn masked_email(&self) -> String {
        mask_email(&self.email)
    }
}

impl From<munrel_account_core::Profile> for Session {
    fn from(profile: munrel_account_core::Profile) -> Self {
        Self {
            user_id: profile.user_id,
            email: profile.email,
        }
    }
}

/// `jane.doe@example.com` → `j***@example.com` (the UI never needs more).
pub fn mask_email(email: &str) -> String {
    let Some((local, domain)) = email.split_once('@') else {
        return "***".to_owned();
    };
    let first = local.chars().next().unwrap_or('*');
    format!("{first}***@{domain}")
}

/// Write `bytes` to `path` atomically, creating private parents.
///
/// The temporary file is created beside the destination (same filesystem, so
/// `rename` is atomic), given mode `0600` *before* any byte is written, then
/// renamed over the destination.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    secure_dir(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("munrel-dictate")
    ));
    {
        let mut file = fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Restrict a directory to its owner (mode `0700`).
#[cfg(unix)]
pub fn secure_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Windows has no mode bits. The app root lives in the user's profile
/// (`%APPDATA%`), whose default ACL already grants access to that user, the
/// administrators and the system only; nothing is tightened further, so a
/// machine administrator can read the files (documented limit).
#[cfg(not(unix))]
pub fn secure_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn the_unoffered_update_choice_of_earlier_versions_is_ignored() {
        let earlier: Settings =
            serde_json::from_str(r#"{"update_check_auto":false}"#).expect("settings");
        assert!(earlier.auto_update_check);
        let refused: Settings =
            serde_json::from_str(r#"{"auto_update_check":false}"#).expect("settings");
        assert!(!refused.auto_update_check);
    }

    #[test]
    fn the_install_count_waits_for_the_end_of_the_onboarding() {
        let mut settings = Settings::default();
        assert!(settings.install_count_shown());
        assert_eq!(settings.take_install_report("2027-01-01"), None);
        settings.complete_onboarding();
        let id = settings
            .take_install_report("2027-01-01")
            .expect("first report");
        assert_eq!(
            settings.take_install_report("2027-01-01"),
            None,
            "once a day"
        );
        assert_eq!(settings.take_install_report("2027-01-02"), Some(id.clone()));
        settings.install_count = Some(false);
        settings.sanitize();
        assert!(settings.install_count_id.is_empty());
        settings.install_count = Some(true);
        assert_ne!(
            settings.take_install_report("2027-01-02"),
            Some(id),
            "a new id after a refusal"
        );
    }

    #[test]
    fn a_refused_install_count_is_never_sent() {
        let mut settings = Settings {
            install_count: Some(false),
            ..Settings::default()
        };
        settings.complete_onboarding();
        assert_eq!(settings.take_install_report("2027-01-01"), None);
    }

    #[test]
    fn an_install_older_than_the_count_stays_out_of_it() {
        let mut earlier: Settings =
            serde_json::from_str(r#"{"onboarded":true}"#).expect("settings");
        assert!(!earlier.install_count_shown());
        earlier.complete_onboarding();
        assert_eq!(earlier.take_install_report("2027-01-01"), None);
    }

    #[test]
    fn defaults_are_the_offline_ones() {
        let settings = Settings::default();
        assert!(
            settings.scribe_enabled,
            "Scribe cleans takes once its runtime and a model are installed"
        );
        assert!(!settings.mute_other_apps);
        assert!(settings.auto_paste && settings.auto_copy);
        assert!(!settings.telemetry_opt_in, "telemetry must be opt-in");
        assert!(
            settings.auto_update_check,
            "updates are looked for unless turned off"
        );
        assert!(!settings.advanced_mode);
        assert_eq!(settings.model_id, None);
        assert_eq!(settings.gateway_url, resolved_gateway());
        assert_eq!(settings.language, "auto");
        assert_eq!(
            settings.ai_transform,
            munrel_live::presets::LOCAL_CLEAN_PRESET_ID
        );
        assert!(settings.ai_store.is_empty(), "no model until one is chosen");
        assert!(!settings.speak_to_edit_enabled);
    }

    #[test]
    fn the_gateway_follows_the_build_unless_the_environment_says_otherwise() {
        // `cargo run` (debug) talks to the local gateway, a release to production.
        assert_eq!(gateway_for(None, None, true), DEV_GATEWAY_URL);
        assert_eq!(gateway_for(None, None, false), DEFAULT_GATEWAY_URL);
        assert_eq!(gateway_for(None, Some("dev"), false), DEV_GATEWAY_URL);
        assert_eq!(
            gateway_for(None, Some("production"), true),
            DEFAULT_GATEWAY_URL
        );
        assert_eq!(
            gateway_for(Some("https://staging.example.test/"), Some("dev"), false),
            "https://staging.example.test"
        );
        assert_eq!(gateway_for(Some("  "), None, true), DEV_GATEWAY_URL);
        // An override is still sanitised: no plain http off loopback.
        assert_eq!(
            gateway_for(Some("http://evil.example.com"), None, true),
            DEFAULT_GATEWAY_URL
        );
    }

    #[test]
    fn the_gateway_is_never_written_to_the_settings_file() {
        let mut stored = serde_json::to_value(Settings::default()).unwrap();
        assert!(stored.get("gateway_url").is_none());
        stored["gateway_url"] = "https://api.munrel.com".into();
        let read: Settings = serde_json::from_value(stored).unwrap();
        assert_eq!(read.gateway_url, resolved_gateway());
    }

    #[test]
    fn round_trips_and_rewrites_atomically() {
        let dir = temp();
        let path = dir.path().join("settings.json");
        let settings = Settings {
            scribe_enabled: true,
            usage_count: 12,
            model_id: Some("whisper-base".into()),
            ..Settings::default()
        };
        settings.save(&path).unwrap();

        let (loaded, warning) = Settings::load(&path);
        assert_eq!(warning, None);
        assert_eq!(loaded, settings);
        // No temporary file survives a successful write.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_corrupt_file_is_moved_aside_not_lost() {
        let dir = temp();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"{not json").unwrap();
        let (settings, warning) = Settings::load(&path);
        assert_eq!(settings, Settings::default());
        let warning = warning.expect("a warning");
        assert!(warning.contains("json.corrupt"), "{warning}");
        assert!(!path.exists());
        assert!(dir.path().join("settings.json.corrupt").exists());
    }

    #[test]
    fn a_preset_written_by_an_earlier_version_is_ignored() {
        let dir = temp();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            br#"{"preset":"email","scribe_enabled":true,"language":"fr"}"#,
        )
        .unwrap();
        let (settings, warning) = Settings::load(&path);
        assert_eq!(warning, None);
        assert!(settings.scribe_enabled);
        assert_eq!(settings.language, "fr");
        let saved = serde_json::to_string(&settings).unwrap();
        assert!(!saved.contains("preset"), "{saved}");
    }

    #[test]
    fn a_missing_file_is_silently_default() {
        let dir = temp();
        let (settings, warning) = Settings::load(&dir.path().join("nope.json"));
        assert_eq!(warning, None);
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn sanitize_clamps_free_form_values() {
        let mut settings = Settings {
            hotkey: "  ".into(),
            activation_mode: "hold".into(),
            language: "FR_ch!".into(),
            model_id: Some("   ".into()),
            gateway_url: "http://evil.example.com".into(),
            ..Settings::default()
        };
        settings.sanitize();
        assert_eq!(settings.hotkey, munrel_shortcuts::APP_STORE_DEFAULT_RECORD);
        assert_eq!(settings.activation_mode, "toggle");
        assert_eq!(settings.language, "auto");
        assert_eq!(settings.model_id, None);
        assert_eq!(settings.gateway_url, DEFAULT_GATEWAY_URL);
    }

    #[test]
    fn language_and_gateway_rules() {
        assert_eq!(normalize_language(" FR_ch "), "fr-ch");
        assert_eq!(normalize_language("en-US"), "en-us");
        assert_eq!(normalize_language("!!"), "auto");
        assert_eq!(normalize_language(""), "auto");
        assert_eq!(
            normalize_gateway("https://api.munrel.com/"),
            "https://api.munrel.com"
        );
        assert_eq!(
            normalize_gateway("http://localhost:3080/"),
            "http://localhost:3080"
        );
        assert_eq!(
            normalize_gateway("http://127.0.0.1:3080"),
            "http://127.0.0.1:3080"
        );
        assert_eq!(normalize_gateway("http://munrel.com"), DEFAULT_GATEWAY_URL);
        assert_eq!(normalize_gateway("file:///etc/passwd"), DEFAULT_GATEWAY_URL);
    }

    #[test]
    fn the_session_shown_comes_from_the_account_profile() {
        let session = Session::from(munrel_account_core::Profile {
            user_id: "u1".into(),
            email: "jane.doe@example.com".into(),
        });
        assert_eq!(session.user_id, "u1");
        assert_eq!(session.masked_email(), "j***@example.com");
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp();
        let path = dir.path().join("session.json");
        write_private(&path, b"{}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn masked_email_never_leaks_the_local_part() {
        assert_eq!(mask_email("a@b.co"), "a***@b.co");
        assert_eq!(mask_email("not-an-email"), "***");
    }

    #[test]
    fn opting_out_erases_the_install_id() {
        let dir = temp();
        let path = dir.path().join("settings.json");
        let mut settings = Settings {
            telemetry_opt_in: true,
            ..Settings::default()
        };
        let id = settings.ensure_install_id();
        settings.sanitize();
        assert_eq!(settings.install_id, id, "kept while consent stands");

        settings.telemetry_opt_in = false;
        settings.sanitize();
        settings.save(&path).expect("save");
        assert!(settings.install_id.is_empty());
        let text = fs::read_to_string(&path).expect("read");
        assert!(!text.contains(&id), "the id never reaches the disk again");

        // A hand-edited file with an id and no consent loses the id on load.
        let edited = text.replace("\"install_id\": \"\"", &format!("\"install_id\": \"{id}\""));
        fs::write(&path, edited).expect("write");
        let (loaded, _) = Settings::load(&path);
        assert!(loaded.install_id.is_empty());

        // Opting in again creates a new, unrelated id.
        settings.telemetry_opt_in = true;
        assert_ne!(settings.ensure_install_id(), id);
    }
}
