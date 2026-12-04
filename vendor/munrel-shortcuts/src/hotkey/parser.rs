// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Bidirectional parser for input binding strings.
//!
//! Converts between human-readable strings like "Ctrl+Mouse4" and `InputBinding` enums.
//! Backward-compatible: all existing keyboard shortcut strings parse as `InputBinding::Keyboard`.

use super::types::{InputBinding, Modifier, MouseButton};

/// Known modifier key names (case-insensitive matching).
const MODIFIER_NAMES: &[(&str, Modifier)] = &[
    ("ctrl", Modifier::Ctrl),
    ("control", Modifier::Ctrl),
    ("alt", Modifier::Alt),
    ("shift", Modifier::Shift),
    ("meta", Modifier::Meta),
    ("super", Modifier::Meta),
    ("win", Modifier::Meta),
    ("command", Modifier::Meta),
    ("cmd", Modifier::Meta),
];

/// Known mouse button names (case-insensitive matching).
const MOUSE_BUTTON_NAMES: &[(&str, MouseButton)] = &[
    ("mouse3", MouseButton::Middle),
    ("mouse4", MouseButton::Back),
    ("mouse5", MouseButton::Forward),
    ("mousemiddle", MouseButton::Middle),
    ("mouseback", MouseButton::Back),
    ("mouseforward", MouseButton::Forward),
    ("middleclick", MouseButton::Middle),
];

/// Parse an input binding string into an `InputBinding`.
///
/// # Format
///
/// - `"Ctrl+Shift+Space"` → `InputBinding::Keyboard("Ctrl+Shift+Space")`
/// - `"Mouse4"` → `InputBinding::Mouse { button: Back, modifiers: [] }`
/// - `"Ctrl+Mouse4"` → `InputBinding::Mouse { button: Back, modifiers: [Ctrl] }`
///
/// # Rules
///
/// Split on `+`, extract modifiers from the left, then check if the final
/// part is a mouse button name. If yes → `Mouse` variant. Otherwise → `Keyboard`.
pub fn parse_binding(input: &str) -> Result<InputBinding, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Empty binding string".to_string());
    }

    let parts: Vec<&str> = input.split('+').collect();
    if parts.is_empty() {
        return Err("Empty binding string".to_string());
    }

    // The last part is the "key" — everything before it may be modifiers
    let key_part = parts.last().unwrap().trim();
    let modifier_parts = &parts[..parts.len() - 1];

    // Check if the key part is a mouse button
    let key_lower = key_part.to_lowercase();
    if let Some(mouse_button) = lookup_mouse_button(&key_lower) {
        // Parse modifiers
        let mut modifiers = Vec::new();
        for part in modifier_parts {
            let part_lower = part.trim().to_lowercase();
            match lookup_modifier(&part_lower) {
                Some(m) => modifiers.push(m),
                None => {
                    return Err(format!(
                        "Unknown modifier '{}' in mouse binding '{}'",
                        part, input
                    ));
                }
            }
        }

        // Deduplicate modifiers preserving order
        let mut seen = std::collections::HashSet::new();
        modifiers.retain(|m| seen.insert(*m));

        Ok(InputBinding::Mouse {
            button: mouse_button,
            modifiers,
        })
    } else {
        // It's a keyboard binding — pass through the original string
        Ok(InputBinding::Keyboard(input.to_string()))
    }
}

/// Format an `InputBinding` back to its string representation.
///
/// This is equivalent to `InputBinding::to_string()` but provided as a
/// standalone function for symmetry with `parse_binding`.
pub fn format_binding(binding: &InputBinding) -> String {
    binding.to_string()
}

/// Validate a binding string without constructing the full type.
///
/// Returns `Ok(())` if the string is parseable, `Err(reason)` otherwise.
/// For keyboard bindings, this only checks that it's non-empty (actual
/// validation is deferred to `tauri-plugin-global-shortcut`).
pub fn validate_binding(input: &str) -> Result<(), String> {
    parse_binding(input).map(|_| ())
}

/// Check if a binding string represents a mouse binding.
pub fn is_mouse_binding(input: &str) -> bool {
    let parts: Vec<&str> = input.split('+').collect();
    if let Some(last) = parts.last() {
        lookup_mouse_button(&last.trim().to_lowercase()).is_some()
    } else {
        false
    }
}

fn lookup_modifier(name: &str) -> Option<Modifier> {
    MODIFIER_NAMES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, m)| *m)
}

fn lookup_mouse_button(name: &str) -> Option<MouseButton> {
    MOUSE_BUTTON_NAMES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, b)| *b)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Keyboard bindings (pass-through) ──

    #[test]
    fn test_parse_keyboard_simple() {
        let b = parse_binding("F9").unwrap();
        assert_eq!(b, InputBinding::Keyboard("F9".to_string()));
    }

    #[test]
    fn test_parse_keyboard_with_modifiers() {
        let b = parse_binding("Ctrl+Shift+Space").unwrap();
        assert_eq!(b, InputBinding::Keyboard("Ctrl+Shift+Space".to_string()));
    }

    #[test]
    fn test_parse_keyboard_alt_combo() {
        let b = parse_binding("Alt+R").unwrap();
        assert_eq!(b, InputBinding::Keyboard("Alt+R".to_string()));
    }

    // ── Mouse bindings ──

    #[test]
    fn test_parse_mouse3() {
        let b = parse_binding("Mouse3").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Middle,
                modifiers: vec![],
            }
        );
    }

    #[test]
    fn test_parse_mouse4() {
        let b = parse_binding("Mouse4").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![],
            }
        );
    }

    #[test]
    fn test_parse_mouse5() {
        let b = parse_binding("Mouse5").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Forward,
                modifiers: vec![],
            }
        );
    }

    #[test]
    fn test_parse_mouse_with_modifier() {
        let b = parse_binding("Ctrl+Mouse4").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![Modifier::Ctrl],
            }
        );
    }

    #[test]
    fn test_parse_mouse_with_multiple_modifiers() {
        let b = parse_binding("Ctrl+Shift+Mouse5").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Forward,
                modifiers: vec![Modifier::Ctrl, Modifier::Shift],
            }
        );
    }

    #[test]
    fn test_parse_mouse_case_insensitive() {
        let b = parse_binding("ctrl+mouse4").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![Modifier::Ctrl],
            }
        );
    }

    #[test]
    fn test_parse_mouse_aliases() {
        // "MouseBack" alias
        let b = parse_binding("MouseBack").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![],
            }
        );

        // "MiddleClick" alias
        let b = parse_binding("MiddleClick").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Middle,
                modifiers: vec![],
            }
        );
    }

    #[test]
    fn test_parse_modifier_aliases() {
        // "Win" → Meta
        let b = parse_binding("Win+Mouse4").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![Modifier::Meta],
            }
        );

        // "Command" → Meta
        let b = parse_binding("Command+Mouse3").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Middle,
                modifiers: vec![Modifier::Meta],
            }
        );
    }

    // ── Roundtrip ──

    #[test]
    fn test_roundtrip_keyboard() {
        let original = "Ctrl+Shift+Space";
        let parsed = parse_binding(original).unwrap();
        assert_eq!(format_binding(&parsed), original);
    }

    #[test]
    fn test_roundtrip_mouse() {
        let original = "Ctrl+Mouse4";
        let parsed = parse_binding(original).unwrap();
        assert_eq!(format_binding(&parsed), original);
    }

    #[test]
    fn test_roundtrip_mouse_no_mod() {
        let original = "Mouse5";
        let parsed = parse_binding(original).unwrap();
        assert_eq!(format_binding(&parsed), original);
    }

    // ── Validation ──

    #[test]
    fn test_validate_valid() {
        assert!(validate_binding("Ctrl+Shift+Space").is_ok());
        assert!(validate_binding("Mouse4").is_ok());
        assert!(validate_binding("Ctrl+Mouse3").is_ok());
    }

    #[test]
    fn test_validate_empty() {
        assert!(validate_binding("").is_err());
        assert!(validate_binding("   ").is_err());
    }

    #[test]
    fn test_validate_bad_modifier_on_mouse() {
        assert!(validate_binding("FooBar+Mouse4").is_err());
    }

    // ── is_mouse_binding ──

    #[test]
    fn test_is_mouse_binding() {
        assert!(is_mouse_binding("Mouse4"));
        assert!(is_mouse_binding("Ctrl+Mouse3"));
        assert!(!is_mouse_binding("Ctrl+Shift+Space"));
        assert!(!is_mouse_binding("F9"));
    }

    // ── Dedup modifiers ──

    #[test]
    fn test_dedup_modifiers() {
        let b = parse_binding("Ctrl+Ctrl+Mouse4").unwrap();
        assert_eq!(
            b,
            InputBinding::Mouse {
                button: MouseButton::Back,
                modifiers: vec![Modifier::Ctrl],
            }
        );
    }
}
