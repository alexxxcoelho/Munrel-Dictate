// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Core types for the unified hotkey system.
//!
//! Supports both keyboard shortcuts (via tauri-plugin-global-shortcut)
//! and mouse button bindings (via rdev).

use serde::{Deserialize, Serialize};
use std::fmt;

/// A unified input binding — keyboard shortcut OR mouse button.
///
/// Keyboard bindings are routed to `tauri-plugin-global-shortcut`.
/// Mouse bindings are routed to the `GlobalMouseListener` (rdev-based).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum InputBinding {
    /// Keyboard shortcut string, e.g. "Ctrl+Shift+Space"
    Keyboard(String),
    /// Mouse button with optional modifier keys
    Mouse {
        button: MouseButton,
        modifiers: Vec<Modifier>,
    },
}

impl InputBinding {
    /// Returns true if this is a mouse binding.
    pub fn is_mouse(&self) -> bool {
        matches!(self, InputBinding::Mouse { .. })
    }

    /// Returns true if this is a keyboard binding.
    pub fn is_keyboard(&self) -> bool {
        matches!(self, InputBinding::Keyboard(_))
    }

    /// Get the keyboard shortcut string, if this is a keyboard binding.
    pub fn keyboard_str(&self) -> Option<&str> {
        match self {
            InputBinding::Keyboard(s) => Some(s),
            _ => None,
        }
    }
}

/// Supported mouse buttons for global bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// Middle click (Mouse3 / scroll wheel click)
    Middle,
    /// Side button back (Mouse4 / XButton1)
    Back,
    /// Side button forward (Mouse5 / XButton2)
    Forward,
}

impl fmt::Display for MouseButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MouseButton::Middle => write!(f, "Mouse3"),
            MouseButton::Back => write!(f, "Mouse4"),
            MouseButton::Forward => write!(f, "Mouse5"),
        }
    }
}

/// Keyboard modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Meta, // Win on Windows, Cmd on macOS
}

impl fmt::Display for Modifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Modifier::Ctrl => write!(f, "Ctrl"),
            Modifier::Alt => write!(f, "Alt"),
            Modifier::Shift => write!(f, "Shift"),
            Modifier::Meta => write!(f, "Meta"),
        }
    }
}

/// Activation mode for hotkey triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    /// Press to start, press again to stop
    #[default]
    Toggle,
    /// Hold to activate, release to stop
    PushToTalk,
}

impl fmt::Display for ActivationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActivationMode::Toggle => write!(f, "toggle"),
            ActivationMode::PushToTalk => write!(f, "push_to_talk"),
        }
    }
}

impl std::str::FromStr for ActivationMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "toggle" => Ok(ActivationMode::Toggle),
            "push_to_talk" | "ptt" => Ok(ActivationMode::PushToTalk),
            _ => Err(format!("Invalid activation mode: '{}'", s)),
        }
    }
}

/// Display format for InputBinding (round-trips with parser).
impl fmt::Display for InputBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputBinding::Keyboard(s) => write!(f, "{}", s),
            InputBinding::Mouse { button, modifiers } => {
                for m in modifiers {
                    write!(f, "{}+", m)?;
                }
                write!(f, "{}", button)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_activation_mode_default() {
        assert_eq!(ActivationMode::default(), ActivationMode::Toggle);
    }

    #[test]
    fn test_activation_mode_from_str() {
        assert_eq!(
            "toggle".parse::<ActivationMode>().unwrap(),
            ActivationMode::Toggle
        );
        assert_eq!(
            "push_to_talk".parse::<ActivationMode>().unwrap(),
            ActivationMode::PushToTalk
        );
        assert_eq!(
            "ptt".parse::<ActivationMode>().unwrap(),
            ActivationMode::PushToTalk
        );
        assert!("invalid".parse::<ActivationMode>().is_err());
    }

    #[test]
    fn test_activation_mode_display() {
        assert_eq!(ActivationMode::Toggle.to_string(), "toggle");
        assert_eq!(ActivationMode::PushToTalk.to_string(), "push_to_talk");
    }

    #[test]
    fn test_mouse_button_display() {
        assert_eq!(MouseButton::Middle.to_string(), "Mouse3");
        assert_eq!(MouseButton::Back.to_string(), "Mouse4");
        assert_eq!(MouseButton::Forward.to_string(), "Mouse5");
    }

    #[test]
    fn test_modifier_display() {
        assert_eq!(Modifier::Ctrl.to_string(), "Ctrl");
        assert_eq!(Modifier::Alt.to_string(), "Alt");
        assert_eq!(Modifier::Shift.to_string(), "Shift");
        assert_eq!(Modifier::Meta.to_string(), "Meta");
    }

    #[test]
    fn test_input_binding_display() {
        let kb = InputBinding::Keyboard("Ctrl+Shift+Space".to_string());
        assert_eq!(kb.to_string(), "Ctrl+Shift+Space");

        let mouse = InputBinding::Mouse {
            button: MouseButton::Back,
            modifiers: vec![Modifier::Ctrl],
        };
        assert_eq!(mouse.to_string(), "Ctrl+Mouse4");

        let mouse_no_mod = InputBinding::Mouse {
            button: MouseButton::Middle,
            modifiers: vec![],
        };
        assert_eq!(mouse_no_mod.to_string(), "Mouse3");
    }

    #[test]
    fn test_input_binding_helpers() {
        let kb = InputBinding::Keyboard("F9".to_string());
        assert!(kb.is_keyboard());
        assert!(!kb.is_mouse());
        assert_eq!(kb.keyboard_str(), Some("F9"));

        let mouse = InputBinding::Mouse {
            button: MouseButton::Forward,
            modifiers: vec![],
        };
        assert!(mouse.is_mouse());
        assert!(!mouse.is_keyboard());
        assert_eq!(mouse.keyboard_str(), None);
    }

    #[test]
    fn test_input_binding_serde_roundtrip() {
        let kb = InputBinding::Keyboard("Ctrl+A".to_string());
        let json = serde_json::to_string(&kb).unwrap();
        let parsed: InputBinding = serde_json::from_str(&json).unwrap();
        assert_eq!(kb, parsed);

        let mouse = InputBinding::Mouse {
            button: MouseButton::Back,
            modifiers: vec![Modifier::Ctrl, Modifier::Shift],
        };
        let json = serde_json::to_string(&mouse).unwrap();
        let parsed: InputBinding = serde_json::from_str(&json).unwrap();
        assert_eq!(mouse, parsed);
    }
}
