// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Global input primitives: chord grammar, dispatcher, debounce, rdev hook.
//!
//! The legacy keyboard and mouse hook modules are not included: every binding
//! goes through [`GlobalInputHook`].
//!
//! The rdev hook needs a patched rdev (see the workspace `[patch]` section):
//! `TAP_REENABLE_COUNT`, `tap_status`, `tap_force_enable` and
//! `event_modifier_state` do not exist upstream.

mod chord;
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
mod chord_dispatch;
mod debounce;
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
mod global_input_hook;
mod parser;
mod types;

pub use chord::{
    canonical_hotkey, parse_chord_tokens, same_hotkey, ChordShape, ChordTokens, ModifierReq, Side,
};
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub use chord::{left_key_for, modifier_of_key, parse_chord, right_key_for, ChordSpec};
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub use chord_dispatch::{BindingId, ChordDispatcher, Edge, Policy};
pub use debounce::{Debouncer, DEFAULT_DEBOUNCE_MS};
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
#[allow(deprecated)]
pub use global_input_hook::parse_hotkey_to_rdev;
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub use global_input_hook::{parse_mouse_binding, ChordCallbacks, GlobalInputHook};
pub use parser::{format_binding, is_mouse_binding, parse_binding, validate_binding};
pub use types::{ActivationMode, InputBinding, Modifier, MouseButton};
