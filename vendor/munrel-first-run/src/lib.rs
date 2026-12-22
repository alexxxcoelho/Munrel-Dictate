// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-first-run — the sign-in and onboarding windows of the Munrel apps
//!
//! The windows themselves are Slint sources under `ui/` (`windows/login.slint`,
//! `windows/onboarding.slint`, their parts and the theme tokens, atoms and
//! molecules they draw with), with their translations under `lang/` and their
//! pictures under `assets/`. `ui/` also holds the parts of the dictation
//! surface (`secondary/bubble-parts.slint`: notch and pill shapes, controls,
//! take dot and clock, result line) and the audio player pill
//! (`munrel/molecules/voice-note.slint`), which both apps compose into their
//! own windows. An app compiles them into its own interface:
//!
//! ```text
//! // build.rs
//! let lang = munrel_first_run::build::merge_catalogs(&app_lang, &out_dir, "my-app")?;
//! let config = slint_build::CompilerConfiguration::new()
//!     .with_library_paths([(munrel_first_run::LIBRARY.into(), munrel_first_run::ui_dir())].into())
//!     .with_bundled_translations(lang);
//! // app.slint
//! export { LoginWindow } from "@munrel-first-run/windows/login.slint";
//! ```
//!
//! Each app gives the onboarding window its own list of steps ([`steps::Flow`],
//! pushed into the window's `flow` property) and its own storage
//! ([`config::OnboardingSettings`]); both apps share everything else.
//!
//! * [`steps`] — the known steps and an app's ordered flow;
//! * [`config`] — the settings trait, the value cache and the window actions;
//! * [`permissions`] — microphone and Accessibility checks behind the steps;
//! * [`hotkey`] — the shortcut capture (key events → chord, checked);
//! * [`account`] — the sign-in trait, attempts, and its account-core version;
//! * [`picker`] — the picker list layout and letter roll (`PickerText`);
//! * [`i18n`] — the translation catalogs (`.po`) and the text of this crate;
//! * [`build`] — the build-script helpers (library path, merged catalogs);
//! * [`notch`] — what the dictation notch shows for a take (faces, clock, pasted card);
//! * [`capture`] — a history record as the shared record page shows it;
//! * [`dashboard`] — the texts of the weekly dashboard (figures, week);
//! * [`mobile_text`] — the pure rules behind the phone screens (`ui/mobile/`);
//! * [`model_plan`] — the models ticked in the onboarding, their download and
//!   when the app is released;
//! * [`tour`] — the feature tips: anchors, step on screen, window glue;
//! * `chrome` (feature `chrome`) — the window frame drawn where the OS draws
//!   none (Windows): drag, « – » « □ » « × », native window attributes;
//! * `host` (feature `host`) — the onboarding glue every app runs (views,
//!   writes, permissions, devices, account step) and its macros.

pub mod build;
pub mod i18n;
pub mod picker;

pub mod account;
#[cfg(feature = "ai-models")]
pub mod ai_models;
pub mod capture;
pub mod capture_text;
#[cfg(feature = "chrome")]
pub mod chrome;
pub mod config;
pub mod dashboard;
#[cfg(feature = "host")]
pub mod host;
pub mod hotkey;
pub mod mobile_text;
pub mod model_plan;
pub mod notch;
pub mod permissions;
pub mod preset_quick_ask;
#[cfg(feature = "presets")]
pub mod presets;
pub mod steps;
pub mod tour;

use std::path::PathBuf;

/// The Slint library name: imports read `@munrel-first-run/windows/login.slint`.
pub const LIBRARY: &str = "munrel-first-run";

/// The Slint sources (the library path of [`LIBRARY`]).
pub fn ui_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/ui"))
}

/// The translation catalogs: `lang/<folder>/LC_MESSAGES/munrel-first-run.po`.
pub fn lang_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/lang"))
}
