// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! # munrel-shortcuts — global shortcuts without Tauri
//!
//! * [`hotkey`] — the chord grammar (`RightCtrl+Shift`, anchor-first canonical
//!   spelling), the `ChordDispatcher` (tap vs. chord arbitration, side-aware
//!   modifiers, push-to-talk cancel) and the rdev `GlobalInputHook`.
//! * [`bindings`] — what can be bound ([`Slot`]), shipped defaults, validation,
//!   the "one shortcut, one owner" ledger. Pure, every target.
//! * [`engine`] (feature `hook`, desktop only) — [`ShortcutEngine`]: registers
//!   every slot on the hook and turns key edges into [`Action`]s for the host.
//!
//! Host contract:
//! ```text
//! let (engine, errors) = ShortcutEngine::start(Bindings::from_lookup(get), |action| …);
//! engine.check(&slot, chord)?;  persist;  engine.rebind(&slot, chord)?;
//! engine.set_activation_mode(mode)?;  engine.set_modes(modes);
//! engine.set_capture_paused(true/false);   // while a shortcut field captures
//! engine.stop();  /* logout */  engine.apply_all(bindings);  /* login */
//! ```
//!
//! Build note: the hook uses functions that only exist in a patched rdev (see
//! the workspace `[patch]` section); any workspace building this crate with
//! `hook` must carry a `[patch.crates-io]` entry for that patched rdev.

pub mod bindings;
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub mod engine;
pub mod hotkey;
pub mod modes;

pub use bindings::{
    validate, Bindings, HotkeyLedger, ModeShortcut, ShortcutError, Slot, APP_STORE_DEFAULT_RECORD,
    DEFAULT_ANNOTATION, DEFAULT_ASK, DEFAULT_CONVERSE, DEFAULT_DICTATION_LAST,
    DEFAULT_DICTATION_NEW, DEFAULT_MODE_MENU, DEFAULT_PAUSE, DEFAULT_RECORD, PAUSE_KEY,
};
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub use engine::{accessibility_trusted, Action, DictationTarget, ShortcutEngine};
pub use hotkey::ActivationMode;
pub use modes::{mode_shortcuts, OneShot};
