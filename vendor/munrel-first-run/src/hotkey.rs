// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Shortcut capture: the keys the user presses become a chord in the
//! `munrel-shortcuts` grammar (never a text field to type into).
//!
//! The capture field feeds [`KeyCapture::feed`] with its key-down / key-up
//! events (the Slint key text, [`CaptureKey::from_slint`]). A main key ends
//! the capture with the modifiers held (`Cmd+Shift+K`); releasing every
//! modifier without a main key captures a modifier-only chord
//! (`RightCtrl`, `RightCmd+Shift`). The capture policy: only a right-hand
//! modifier (⇧ ⌘ ⌥ ⌃ on the right) may stand alone; every other key needs at
//! least one modifier held (`Cmd+K`, `Ctrl+F10`, `RightShift+Space`), and
//! left-hand modifiers alone are refused (they would shadow every other
//! shortcut). Escape alone cancels. [`check`] then validates the chord for its slot and
//! against the shortcuts already taken.

use std::cell::Cell;

use munrel_shortcuts::hotkey::canonical_hotkey;
use munrel_shortcuts::{validate, HotkeyLedger, ShortcutError, Slot};

use crate::i18n::tr;

/// A modifier family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    /// ⌘ on macOS, the Windows key elsewhere.
    Cmd,
}

/// One key of a capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureKey {
    /// A modifier, `right` = the right-hand key.
    Modifier {
        modifier: Modifier,
        right: bool,
    },
    Escape,
    /// Any other key, in its grammar spelling (`K`, `Space`, `F5`, `Up`…).
    Main(String),
}

impl CaptureKey {
    /// A Slint `KeyEvent.text`. On macOS Slint reports ⌘ as `Control` and the
    /// control key as `Meta`: `mac` swaps them back. `None` for keys a
    /// shortcut cannot use (Caps Lock, Tab…).
    pub fn from_slint(text: &str, mac: bool) -> Option<CaptureKey> {
        let (cmd, ctrl) = if mac {
            (Modifier::Ctrl, Modifier::Cmd)
        } else {
            (Modifier::Cmd, Modifier::Ctrl)
        };
        let m = |modifier, right| Some(CaptureKey::Modifier { modifier, right });
        let mut chars = text.chars();
        let c = chars.next()?;
        if chars.next().is_some() {
            return None;
        }
        match c {
            '\u{0010}' => m(Modifier::Shift, false),
            '\u{0015}' => m(Modifier::Shift, true),
            '\u{0011}' => m(ctrl, false),
            '\u{0016}' => m(ctrl, true),
            '\u{0012}' => m(Modifier::Alt, false),
            '\u{0013}' => m(Modifier::Alt, true),
            '\u{0017}' => m(cmd, false),
            '\u{0018}' => m(cmd, true),
            '\u{001b}' => Some(CaptureKey::Escape),
            ' ' => Some(CaptureKey::Main("Space".into())),
            '\u{000a}' => Some(CaptureKey::Main("Enter".into())),
            '\u{0008}' => Some(CaptureKey::Main("Backspace".into())),
            '\u{007f}' => Some(CaptureKey::Main("Delete".into())),
            '\u{F700}' => Some(CaptureKey::Main("Up".into())),
            '\u{F701}' => Some(CaptureKey::Main("Down".into())),
            '\u{F702}' => Some(CaptureKey::Main("Left".into())),
            '\u{F703}' => Some(CaptureKey::Main("Right".into())),
            '\u{F704}'..='\u{F71B}' => {
                Some(CaptureKey::Main(format!("F{}", c as u32 - 0xF704 + 1)))
            }
            '\u{F729}' => Some(CaptureKey::Main("Home".into())),
            '\u{F72B}' => Some(CaptureKey::Main("End".into())),
            '\u{F72C}' => Some(CaptureKey::Main("PageUp".into())),
            '\u{F72D}' => Some(CaptureKey::Main("PageDown".into())),
            c if c.is_ascii_alphanumeric() => {
                Some(CaptureKey::Main(c.to_ascii_uppercase().to_string()))
            }
            _ => None,
        }
    }
}

/// A key event of the capture field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    Down(CaptureKey),
    Up(CaptureKey),
}

/// Where the capture is after an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capture {
    /// Still listening.
    Listening,
    /// Escape: keep the previous shortcut.
    Cancelled,
    /// A chord, canonical spelling.
    Chord(String),
    /// The keys make no valid chord (only left-hand modifiers…): keep listening.
    Rejected(String),
}

/// One capture session (create one per click on the field).
#[derive(Clone, Debug, Default)]
pub struct KeyCapture {
    held: Vec<(Modifier, bool)>,
    /// The last modifier-only combination that was valid when a key went
    /// down (it holds a right-hand modifier): kept when every key is released.
    last_valid: Option<Vec<(Modifier, bool)>>,
    /// A modifier went down since the last chord (else a release is nothing).
    pressed: bool,
}

fn token(modifier: Modifier, right: bool) -> &'static str {
    match (modifier, right) {
        (Modifier::Ctrl, false) => "Ctrl",
        (Modifier::Shift, false) => "Shift",
        (Modifier::Alt, false) => "Alt",
        (Modifier::Cmd, false) => "Cmd",
        (Modifier::Ctrl, true) => "RightCtrl",
        (Modifier::Shift, true) => "RightShift",
        (Modifier::Alt, true) => "RightOption",
        (Modifier::Cmd, true) => "RightCmd",
    }
}

impl KeyCapture {
    pub fn new() -> Self {
        Self::default()
    }

    fn chord(mods: &[(Modifier, bool)], main: Option<&str>) -> Capture {
        // A key alone (letter, Space, F10…) would fire while typing: one
        // modifier at least. Only a right-hand modifier may stand alone.
        if main.is_some() && mods.is_empty() {
            return Capture::Rejected(if cfg!(target_os = "macos") {
                tr!("Ajoutez une touche de modification (Ctrl, ⌘, ⌥ ou ⇧) : seules les touches de droite peuvent servir seules.")
            } else {
                tr!("Ajoutez une touche de modification (Ctrl, Win, Alt ou Shift) : seules les touches de droite peuvent servir seules.")
            });
        }
        if main.is_none() && !mods.iter().any(|(_, right)| *right) {
            return Capture::Rejected(tr!(
                "Une touche de modification de gauche ne peut pas servir seule : ajoutez une autre touche, ou utilisez celle de droite."
            ));
        }
        let mut tokens: Vec<&str> = mods.iter().map(|(m, r)| token(*m, *r)).collect();
        if let Some(main) = main {
            tokens.push(main);
        }
        match canonical_hotkey(&tokens.join("+")) {
            Ok(chord) => Capture::Chord(chord),
            Err(e) => Capture::Rejected(e),
        }
    }

    pub fn feed(&mut self, event: KeyEvent) -> Capture {
        match event {
            KeyEvent::Down(CaptureKey::Escape) if self.held.is_empty() => Capture::Cancelled,
            KeyEvent::Down(CaptureKey::Modifier { modifier, right }) => {
                // One side per family: the last one pressed counts. The keys
                // held right now are the combination; a valid one replaces
                // the previous (Shift, then Ctrl, Shift released, then ⌥ + A
                // gives Ctrl+Alt+A: what is held when the last key goes down).
                self.held.retain(|(m, _)| *m != modifier);
                self.held.push((modifier, right));
                self.pressed = true;
                if self.held.iter().any(|(_, right)| *right) {
                    self.last_valid = Some(self.held.clone());
                }
                Capture::Listening
            }
            KeyEvent::Down(CaptureKey::Main(key)) => {
                let result = Self::chord(&self.held, Some(&key));
                if matches!(result, Capture::Chord(_)) {
                    self.last_valid = None;
                    self.pressed = false;
                }
                result
            }
            KeyEvent::Down(CaptureKey::Escape) => Self::chord(&self.held, Some("Escape")),
            KeyEvent::Up(CaptureKey::Modifier { modifier, .. }) => {
                // Releasing a key never makes a new combination.
                self.held.retain(|(m, _)| *m != modifier);
                if self.held.is_empty() && self.pressed {
                    self.pressed = false;
                    return match self.last_valid.take() {
                        Some(chord) => Self::chord(&chord, None),
                        None => Self::chord(&[], None),
                    };
                }
                Capture::Listening
            }
            KeyEvent::Up(_) => Capture::Listening,
        }
    }
}

thread_local! {
    /// Whether the latest keyboard event from winit was the right-hand Alt / Option key.
    /// Slint maps both left and right `NamedKey::Alt` to `\u{0012}` (`Key.Alt`), dropping
    /// `KeyLocation::Right`; [`track_right_alt`] records the side right before Slint
    /// dispatches the key event so [`HotkeyField::key`] can restore `\u{0013}` (`RightOption`).
    static NEXT_ALT_IS_RIGHT: Cell<bool> = const { Cell::new(false) };
}

/// Records whether each incoming winit `KeyboardInput` is the right-hand Alt / Option key
/// (`KeyCode::AltRight` or `NamedKey::Alt` at `KeyLocation::Right`).
///
/// Call once per window that hosts a shortcut capture field.
#[cfg(feature = "chrome")]
pub fn track_right_alt(window: &slint::Window) {
    use slint::winit_030::{
        winit::{
            event::WindowEvent,
            keyboard::{Key, KeyCode, KeyLocation, NamedKey, PhysicalKey},
        },
        EventResult, WinitWindowAccessor,
    };
    window.on_winit_window_event(|_, event| {
        if let WindowEvent::KeyboardInput { event, .. } = event {
            let is_right_alt = event.physical_key == PhysicalKey::Code(KeyCode::AltRight)
                || (matches!(event.logical_key, Key::Named(NamedKey::Alt))
                    && event.location == KeyLocation::Right);
            NEXT_ALT_IS_RIGHT.with(|c| c.set(is_right_alt));
        }
        EventResult::Propagate
    });
}

/// The shortcut field of a window (`OnboardingConfig.hotkey-start` /
/// `hotkey-key`): one [`KeyCapture`] per click, fed with the Slint key texts.
/// Both apps keep one per window and act on what [`HotkeyField::key`] returns:
/// a [`Capture::Chord`] is stored (then the field stops listening), a
/// [`Capture::Cancelled`] stops it, a [`Capture::Rejected`] is shown while it
/// keeps listening.
#[derive(Clone, Debug, Default)]
pub struct HotkeyField {
    capture: KeyCapture,
}

impl HotkeyField {
    /// A click on the field: a new capture.
    pub fn start(&mut self) {
        NEXT_ALT_IS_RIGHT.with(|c| c.set(false));
        self.capture = KeyCapture::new();
    }

    /// One key down / up. `mac`: Slint's ⌘ / ⌃ swap (see [`CaptureKey::from_slint`]).
    pub fn key(&mut self, text: &str, down: bool, mac: bool) -> Capture {
        let alt_is_right = NEXT_ALT_IS_RIGHT.with(|c| c.replace(false));
        let text = if alt_is_right && text == "\u{0012}" {
            "\u{0013}"
        } else {
            text
        };
        let Some(key) = CaptureKey::from_slint(text, mac) else {
            return Capture::Listening;
        };
        let result = self.capture.feed(if down {
            KeyEvent::Down(key)
        } else {
            KeyEvent::Up(key)
        });
        if matches!(result, Capture::Chord(_) | Capture::Cancelled) {
            self.capture = KeyCapture::new();
        }
        result
    }
}

/// The `(state, value)` of a settings store's `HotkeyAnswer` for `capture`:
/// `("listening", "")`, `("cancel", "")`, `("chord", "Cmd+K")` to store, or
/// `("refused", why)` to show while it keeps listening.
pub fn answer(capture: Capture) -> (&'static str, String) {
    match capture {
        Capture::Listening => ("listening", String::new()),
        Capture::Cancelled => ("cancel", String::new()),
        Capture::Chord(chord) => ("chord", chord),
        Capture::Rejected(why) => ("refused", why),
    }
}

/// How a stored canonical token is displayed on `mac` vs Windows/Linux
/// (storage always keeps the canonical grammar: `RightOption`, `Cmd`, `RightCmd`…).
pub fn display_token(token: &str, mac: bool) -> String {
    let trimmed = token.trim();
    if mac {
        return match trimmed.to_ascii_lowercase().as_str() {
            "alt" | "option" => "Option".into(),
            "rightalt" | "rightoption" | "altgr" => "RightOption".into(),
            "cmd" | "command" | "meta" | "super" | "win" => "Cmd".into(),
            "rightcmd" | "rightcommand" | "rightmeta" | "rightsuper" | "rightwin" => {
                "RightCmd".into()
            }
            "ctrl" | "control" => "Ctrl".into(),
            "rightctrl" | "rightcontrol" => "RightCtrl".into(),
            "shift" => "Shift".into(),
            "rightshift" => "RightShift".into(),
            _ => trimmed.to_owned(),
        };
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "win" => "Win".into(),
        "rightcmd" | "rightcommand" | "rightmeta" | "rightsuper" | "rightwin" => "RightWin".into(),
        "alt" | "option" => "Alt".into(),
        "rightalt" | "rightoption" | "altgr" => "AltGr".into(),
        "ctrl" | "control" => "Ctrl".into(),
        "rightctrl" | "rightcontrol" => "RightCtrl".into(),
        "shift" => "Shift".into(),
        "rightshift" => "RightShift".into(),
        _ => trimmed.to_owned(),
    }
}

/// The key caps the field shows for a stored chord on `mac` vs Windows/Linux
/// (`RightOption` → `["AltGr"]` on Windows, `["RightOption"]` on macOS;
/// `RightCmd+K` → `["RightWin", "K"]` on Windows, `["RightCmd", "K"]` on macOS).
pub fn caps_for(chord: &str, mac: bool) -> Vec<String> {
    crate::config::split_keys(chord)
        .into_iter()
        .map(|k| display_token(&k, mac))
        .collect()
}

/// The key caps the field shows for a stored chord on the current platform.
pub fn caps(chord: &str) -> Vec<String> {
    caps_for(chord, cfg!(target_os = "macos"))
}

/// A stored chord formatted for user-facing messages on `mac` vs Windows/Linux.
pub fn display_chord_for(chord: &str, mac: bool) -> String {
    caps_for(chord, mac).join("+")
}

/// A stored chord formatted for user-facing messages on the current platform.
pub fn display_chord(chord: &str) -> String {
    display_chord_for(chord, cfg!(target_os = "macos"))
}

/// Validates a captured chord for `slot` and against the shortcuts already
/// bound (`ledger`): the canonical spelling to store, or why not.
pub fn check(chord: &str, slot: &Slot, ledger: &HotkeyLedger) -> Result<String, ShortcutError> {
    let canonical = canonical_hotkey(chord).map_err(ShortcutError::Invalid)?;
    validate(slot, &canonical)?;
    ledger.assert_free(&canonical, slot)?;
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down(text: &str) -> KeyEvent {
        KeyEvent::Down(CaptureKey::from_slint(text, false).unwrap())
    }

    fn up(text: &str) -> KeyEvent {
        KeyEvent::Up(CaptureKey::from_slint(text, false).unwrap())
    }

    #[test]
    fn modifiers_and_a_key_make_a_chord() {
        let mut c = KeyCapture::new();
        assert_eq!(c.feed(down("\u{0011}")), Capture::Listening);
        assert_eq!(c.feed(down("\u{0010}")), Capture::Listening);
        assert_eq!(c.feed(down("k")), Capture::Chord("Ctrl+Shift+K".into()));
    }

    #[test]
    fn a_bare_key_needs_a_modifier() {
        assert!(matches!(
            KeyCapture::new().feed(down("\u{F70D}")),
            Capture::Rejected(_)
        ));
        assert!(matches!(
            KeyCapture::new().feed(down("k")),
            Capture::Rejected(_)
        ));
        let mut c = KeyCapture::new();
        c.feed(down("\u{0011}"));
        assert_eq!(c.feed(down("\u{F70D}")), Capture::Chord("Ctrl+F10".into()));
        let mut c = KeyCapture::new();
        c.feed(down("\u{0015}"));
        assert_eq!(c.feed(down(" ")), Capture::Chord("RightShift+Space".into()));
        let mut c = KeyCapture::new();
        c.feed(down("\u{0012}"));
        assert_eq!(c.feed(down(" ")), Capture::Chord("Alt+Space".into()));
    }

    #[test]
    fn a_right_modifier_alone_is_a_chord_on_release() {
        let mut c = KeyCapture::new();
        assert_eq!(c.feed(down("\u{0016}")), Capture::Listening);
        assert_eq!(c.feed(up("\u{0016}")), Capture::Chord("RightCtrl".into()));
    }

    #[test]
    fn right_and_left_modifiers_together() {
        let mut c = KeyCapture::new();
        c.feed(down("\u{0018}"));
        c.feed(down("\u{0010}"));
        assert_eq!(c.feed(up("\u{0010}")), Capture::Listening);
        assert_eq!(
            c.feed(up("\u{0018}")),
            Capture::Chord("RightCmd+Shift".into())
        );
    }

    #[test]
    fn the_last_valid_combination_pressed_is_kept() {
        // Shift, Ctrl, Shift released, then ⌥ and A: Ctrl+Alt+A.
        let mut c = KeyCapture::new();
        c.feed(down("\u{0010}"));
        c.feed(down("\u{0011}"));
        c.feed(up("\u{0010}"));
        c.feed(down("\u{0012}"));
        assert_eq!(c.feed(down("a")), Capture::Chord("Ctrl+Alt+A".into()));
        // RightCmd + Shift, RightCmd released, Ctrl pressed (not valid alone
        // with Shift), all released: the last valid one, RightCmd+Shift.
        let mut c = KeyCapture::new();
        c.feed(down("\u{0018}"));
        c.feed(down("\u{0010}"));
        c.feed(up("\u{0018}"));
        c.feed(down("\u{0011}"));
        c.feed(up("\u{0011}"));
        assert_eq!(
            c.feed(up("\u{0010}")),
            Capture::Chord("RightCmd+Shift".into())
        );
    }

    #[test]
    fn left_modifiers_alone_are_rejected_and_escape_cancels() {
        let mut c = KeyCapture::new();
        c.feed(down("\u{0011}"));
        assert!(matches!(c.feed(up("\u{0011}")), Capture::Rejected(_)));
        assert_eq!(KeyCapture::new().feed(down("\u{001b}")), Capture::Cancelled);
    }

    #[test]
    fn macos_reports_command_as_control() {
        assert_eq!(
            CaptureKey::from_slint("\u{0011}", true),
            Some(CaptureKey::Modifier {
                modifier: Modifier::Cmd,
                right: false
            })
        );
        assert_eq!(
            CaptureKey::from_slint("\u{0017}", true),
            Some(CaptureKey::Modifier {
                modifier: Modifier::Ctrl,
                right: false
            })
        );
        assert_eq!(CaptureKey::from_slint("\u{0014}", true), None);
    }

    #[test]
    fn checked_against_the_grammar_and_the_taken_shortcuts() {
        let ledger = HotkeyLedger {
            entries: vec![(Slot::Ask, "Cmd+Shift+A".into())],
        };
        assert_eq!(
            check("shift+cmd+k", &Slot::Record, &ledger).unwrap(),
            "Shift+Cmd+K"
        );
        assert!(matches!(
            check("Cmd+Shift+A", &Slot::Record, &ledger),
            Err(ShortcutError::Taken { .. })
        ));
        // Re-saving its own chord is not a conflict.
        assert!(check("Cmd+Shift+A", &Slot::Ask, &ledger).is_ok());
        assert!(matches!(
            check("Ctrl", &Slot::Record, &ledger),
            Err(ShortcutError::Invalid(_))
        ));
        assert_eq!(caps_for("RightCmd+K", true), vec!["RightCmd", "K"]);
        assert_eq!(caps_for("RightCmd+K", false), vec!["RightWin", "K"]);
        assert_eq!(caps_for("RightOption", true), vec!["RightOption"]);
        assert_eq!(caps_for("RightOption", false), vec!["AltGr"]);
        assert_eq!(caps_for("Ctrl+Cmd+A", false), vec!["Ctrl", "Win", "A"]);
        assert_eq!(caps_for("Ctrl+Alt+S", false), vec!["Ctrl", "Alt", "S"]);
        assert_eq!(caps_for("Ctrl+Alt+S", true), vec!["Ctrl", "Option", "S"]);
        assert_eq!(display_chord_for("RightOption", false), "AltGr");
        assert_eq!(display_chord_for("Ctrl+Cmd+A", false), "Ctrl+Win+A");
    }

    #[test]
    fn the_field_takes_a_right_modifier_alone() {
        // ⌥ droite seule : the onboarding refused it as an « Unknown key ».
        let mut field = HotkeyField::default();
        field.start();
        assert_eq!(field.key("\u{0013}", true, true), Capture::Listening);
        assert_eq!(
            field.key("\u{0013}", false, true),
            Capture::Chord("RightOption".into())
        );
        field.start();
        assert_eq!(field.key("\u{0015}", true, true), Capture::Listening);
        assert_eq!(
            field.key("\u{0015}", false, true),
            Capture::Chord("RightShift".into())
        );
    }

    #[test]
    fn the_field_cancels_on_escape_and_ignores_unusable_keys() {
        let mut field = HotkeyField::default();
        field.start();
        assert_eq!(field.key("\t", true, true), Capture::Listening);
        assert_eq!(
            answer(Capture::Chord("RightCmd".into())),
            ("chord", "RightCmd".to_owned())
        );
        assert_eq!(field.key("\u{001b}", true, true), Capture::Cancelled);
        // A new click starts clean: the earlier keys are gone.
        field.start();
        assert_eq!(field.key("\u{0010}", true, false), Capture::Listening);
        field.start();
        assert_eq!(field.key("\u{0011}", true, false), Capture::Listening);
        assert_eq!(field.key("k", true, false), Capture::Chord("Ctrl+K".into()));
    }

    #[test]
    fn winit_right_alt_flag_restores_right_option() {
        let mut field = HotkeyField::default();
        field.start();
        NEXT_ALT_IS_RIGHT.with(|c| c.set(true));
        assert_eq!(field.key("\u{0012}", true, true), Capture::Listening);
        NEXT_ALT_IS_RIGHT.with(|c| c.set(true));
        assert_eq!(
            field.key("\u{0012}", false, true),
            Capture::Chord("RightOption".into())
        );

        // Without the flag (or once consumed), "\u{0012}" stays left Alt.
        field.start();
        NEXT_ALT_IS_RIGHT.with(|c| c.set(false));
        assert_eq!(field.key("\u{0012}", true, true), Capture::Listening);
        assert!(matches!(
            field.key("\u{0012}", false, true),
            Capture::Rejected(_)
        ));

        field.start();
        assert_eq!(field.key("\u{0012}", true, true), Capture::Listening);
        assert_eq!(
            field.key(" ", true, true),
            Capture::Chord("Alt+Space".into())
        );
    }
}
