// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Canonical hotkey grammar — the one spelling shared by the Rust registrars
//! and the `HotkeyInput` widget.
//!
//! A hotkey is `+`-joined tokens in this order: the four *right-hand*
//! modifiers (`RightCtrl`, `RightShift`, `RightOption`, `RightCmd` — that
//! physical key only; they anchor a chord, so they read first), the four
//! *generic* ones (`Ctrl`, `Shift`, `Alt`, `Cmd` — either side), then at most
//! one main key (`Space`, `A`, `F3`, `Up`…). Aliases (`Control`, `AltGr`, `Meta`, `↑`…) are accepted on input
//! and rewritten; `canonical_hotkey` is what gets persisted and compared.
//!
//! Three shapes fall out of the grammar, and the dispatcher treats them
//! differently (see `chord_dispatch.rs`):
//!
//! - **Solo** — one token that can stand alone: a right-hand modifier or an
//!   F-key. A left-hand modifier alone is refused: binding bare `Ctrl` would
//!   swallow the first half of every `Ctrl+…` shortcut on the machine.
//! - **ModifierChord** — modifiers only, no main key (`RightCtrl+RightCmd`).
//!   Allowed only when at least one token is right-hand, for the same reason.
//! - **KeyChord** — modifiers (possibly none) plus a main key (`Ctrl+Shift+Space`).

#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
use super::global_input_hook::str_to_rdev_key;
use super::parser::{is_mouse_binding, parse_binding};
use super::types::{InputBinding, Modifier};

/// Which physical key a modifier token asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// Either the left or the right key (`Ctrl`).
    Any,
    /// The right-hand key only (`RightCtrl`).
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModifierReq {
    pub modifier: Modifier,
    pub side: Side,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChordShape {
    Solo,
    ModifierChord,
    KeyChord,
}

/// A parsed keyboard hotkey at the string level — no OS key codes, so it is
/// available on every build (the App Store build has no rdev). This is what
/// validation and uniqueness work on; the dispatcher wants [`ChordSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChordTokens {
    /// Canonical order, no duplicates.
    pub modifiers: Vec<ModifierReq>,
    /// Canonical spelling of the main key (`Space`, `A`, `F3`, `Up`…).
    pub main_key: Option<String>,
    pub shape: ChordShape,
}

impl ChordTokens {
    /// The canonical `+`-joined spelling.
    pub fn spelling(&self) -> String {
        let mut tokens: Vec<String> = self
            .modifiers
            .iter()
            .map(|m| modifier_token(m).to_string())
            .collect();
        if let Some(main) = &self.main_key {
            tokens.push(main.clone());
        }
        tokens.join("+")
    }
}

/// A parsed keyboard hotkey, ready for the dispatcher.
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChordSpec {
    /// Canonical order, no duplicates.
    pub modifiers: Vec<ModifierReq>,
    pub main_key: Option<rdev::Key>,
    pub shape: ChordShape,
}

#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
impl ChordSpec {
    /// The physical key whose press/release drives a Solo (the lone right
    /// modifier or F-key) — `None` for chords.
    pub fn solo_key(&self) -> Option<rdev::Key> {
        if self.shape != ChordShape::Solo {
            return None;
        }
        self.main_key
            .or_else(|| self.modifiers.first().map(|m| right_key_for(m.modifier)))
    }
}

/// The rdev key a right-hand modifier token names.
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub fn right_key_for(modifier: Modifier) -> rdev::Key {
    match modifier {
        Modifier::Ctrl => rdev::Key::ControlRight,
        Modifier::Shift => rdev::Key::ShiftRight,
        Modifier::Alt => rdev::Key::AltGr,
        Modifier::Meta => rdev::Key::MetaRight,
    }
}

/// The rdev key a left-hand modifier maps to.
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub fn left_key_for(modifier: Modifier) -> rdev::Key {
    match modifier {
        Modifier::Ctrl => rdev::Key::ControlLeft,
        Modifier::Shift => rdev::Key::ShiftLeft,
        Modifier::Alt => rdev::Key::Alt,
        Modifier::Meta => rdev::Key::MetaLeft,
    }
}

/// `(modifier, side)` for a physical modifier key, `None` for any other key.
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub fn modifier_of_key(key: &rdev::Key) -> Option<(Modifier, Side)> {
    Some(match key {
        rdev::Key::ControlLeft => (Modifier::Ctrl, Side::Any),
        rdev::Key::ControlRight => (Modifier::Ctrl, Side::Right),
        rdev::Key::ShiftLeft => (Modifier::Shift, Side::Any),
        rdev::Key::ShiftRight => (Modifier::Shift, Side::Right),
        rdev::Key::Alt => (Modifier::Alt, Side::Any),
        rdev::Key::AltGr => (Modifier::Alt, Side::Right),
        rdev::Key::MetaLeft => (Modifier::Meta, Side::Any),
        rdev::Key::MetaRight => (Modifier::Meta, Side::Right),
        _ => return None,
    })
}

/// Canonical spelling of a modifier token.
fn modifier_token(req: &ModifierReq) -> &'static str {
    match (req.modifier, req.side) {
        (Modifier::Ctrl, Side::Any) => "Ctrl",
        (Modifier::Shift, Side::Any) => "Shift",
        (Modifier::Alt, Side::Any) => "Alt",
        (Modifier::Meta, Side::Any) => "Cmd",
        (Modifier::Ctrl, Side::Right) => "RightCtrl",
        (Modifier::Shift, Side::Right) => "RightShift",
        (Modifier::Alt, Side::Right) => "RightOption",
        (Modifier::Meta, Side::Right) => "RightCmd",
    }
}

/// Rank used to sort modifiers into canonical order.
fn modifier_rank(req: &ModifierReq) -> u8 {
    let base = match req.modifier {
        Modifier::Ctrl => 0,
        Modifier::Shift => 1,
        Modifier::Alt => 2,
        Modifier::Meta => 3,
    };
    match req.side {
        Side::Right => base,
        Side::Any => 4 + base,
    }
}

/// Resolve a modifier token (any alias, any case), or `None` if the token is
/// not a modifier at all.
fn parse_modifier_token(token: &str) -> Option<ModifierReq> {
    let (modifier, side) = match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => (Modifier::Ctrl, Side::Any),
        "shift" => (Modifier::Shift, Side::Any),
        "alt" | "option" => (Modifier::Alt, Side::Any),
        "cmd" | "command" | "meta" | "super" | "win" => (Modifier::Meta, Side::Any),
        "rightctrl" | "rightcontrol" => (Modifier::Ctrl, Side::Right),
        "rightshift" => (Modifier::Shift, Side::Right),
        "rightalt" | "rightoption" | "altgr" => (Modifier::Alt, Side::Right),
        "rightcmd" | "rightcommand" | "rightmeta" | "rightsuper" | "rightwin" => {
            (Modifier::Meta, Side::Right)
        }
        _ => return None,
    };
    Some(ModifierReq { modifier, side })
}

/// Canonical spelling of a main-key token. The spelling is what the UI shows
/// and what gets persisted; the rdev backend resolves it to a key code.
fn canonical_main_key(token: &str) -> Result<String, String> {
    let lowered = token.to_ascii_lowercase();
    Ok(match lowered.as_str() {
        "↑" | "up" | "arrowup" => "Up".into(),
        "↓" | "down" | "arrowdown" => "Down".into(),
        "←" | "left" | "arrowleft" => "Left".into(),
        "→" | "right" | "arrowright" => "Right".into(),
        "space" => "Space".into(),
        "enter" | "return" => "Enter".into(),
        "tab" => "Tab".into(),
        "escape" | "esc" => "Escape".into(),
        "backspace" => "Backspace".into(),
        "delete" | "del" => "Delete".into(),
        "insert" | "ins" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "capslock" => "CapsLock".into(),
        "numlock" => "NumLock".into(),
        "scrolllock" => "ScrollLock".into(),
        "printscreen" | "prtsc" => "PrintScreen".into(),
        "pause" | "break" => "Pause".into(),
        other if other.len() == 1 && other.as_bytes()[0].is_ascii_alphanumeric() => {
            other.to_ascii_uppercase()
        }
        other
            if other.starts_with('f')
                && other[1..]
                    .parse::<u8>()
                    .is_ok_and(|n| (1..=24).contains(&n)) =>
        {
            format!("F{}", &other[1..])
        }
        _ => return Err(format!("Unknown key: {token}")),
    })
}

fn is_function_key(token: &str) -> bool {
    token
        .strip_prefix('F')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
}

/// String-level parse of a keyboard hotkey — see the module doc for the grammar.
pub fn parse_chord_tokens(input: &str) -> Result<ChordTokens, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Empty hotkey".into());
    }

    let mut modifiers: Vec<ModifierReq> = Vec::new();
    let mut main: Option<String> = None;

    for raw in trimmed.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            return Err(format!("Malformed hotkey: {input}"));
        }
        if let Some(req) = parse_modifier_token(token) {
            if modifiers.iter().any(|m| m.modifier == req.modifier) {
                return Err(format!(
                    "{} appears twice (once generic, once right-hand) in: {input}",
                    modifier_token(&req)
                ));
            }
            modifiers.push(req);
        } else {
            if main.is_some() {
                return Err(format!("Multiple main keys found in hotkey: {input}"));
            }
            main = Some(canonical_main_key(token)?);
        }
    }

    modifiers.sort_by_key(modifier_rank);
    let has_right = modifiers.iter().any(|m| m.side == Side::Right);

    let shape = match (&main, modifiers.len()) {
        (Some(spelling), 0) if is_function_key(spelling) => ChordShape::Solo,
        (Some(_), _) => ChordShape::KeyChord,
        (None, 1) if has_right => ChordShape::Solo,
        (None, _) if has_right => ChordShape::ModifierChord,
        (None, _) => {
            return Err(format!(
                "A shortcut made only of left-hand modifiers would shadow every other shortcut: {input}"
            ))
        }
    };

    Ok(ChordTokens {
        modifiers,
        main_key: main,
        shape,
    })
}

/// Parsed form of a keyboard hotkey with its rdev key, ready for the dispatcher.
#[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
pub fn parse_chord(input: &str) -> Result<ChordSpec, String> {
    let tokens = parse_chord_tokens(input)?;
    let main_key = match &tokens.main_key {
        Some(spelling) => Some(str_to_rdev_key(spelling)?),
        None => None,
    };
    Ok(ChordSpec {
        modifiers: tokens.modifiers,
        main_key,
        shape: tokens.shape,
    })
}

/// The canonical spelling of any binding — keyboard or mouse. This is what
/// gets persisted and what uniqueness is decided on.
pub fn canonical_hotkey(input: &str) -> Result<String, String> {
    if is_mouse_binding(input) {
        // Mouse bindings keep the existing generic-modifier grammar.
        return match parse_binding(input)? {
            InputBinding::Mouse { button, modifiers } => {
                let mut reqs: Vec<ModifierReq> = modifiers
                    .into_iter()
                    .map(|modifier| ModifierReq {
                        modifier,
                        side: Side::Any,
                    })
                    .collect();
                reqs.sort_by_key(modifier_rank);
                reqs.dedup();
                let mut tokens: Vec<String> =
                    reqs.iter().map(|m| modifier_token(m).to_string()).collect();
                tokens.push(button.to_string());
                Ok(tokens.join("+"))
            }
            InputBinding::Keyboard(s) => Err(format!("not a mouse binding: {s}")),
        };
    }
    parse_chord_tokens(input).map(|tokens| tokens.spelling())
}

/// Whether two spellings name the same binding. Unparseable input never
/// equals anything — a garbage value must not block a valid one.
pub fn same_hotkey(a: &str, b: &str) -> bool {
    match (canonical_hotkey(a), canonical_hotkey(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_reorders_and_rewrites_aliases() {
        assert_eq!(
            canonical_hotkey("space+control+shift").unwrap(),
            "Ctrl+Shift+Space"
        );
        assert_eq!(
            canonical_hotkey("AltGr+RightControl").unwrap(),
            "RightCtrl+RightOption"
        );
        assert_eq!(canonical_hotkey("rightcmd").unwrap(), "RightCmd");
        assert_eq!(
            canonical_hotkey("Shift+RightCtrl").unwrap(),
            "RightCtrl+Shift"
        );
        assert_eq!(canonical_hotkey("Ctrl+Mouse4").unwrap(), "Ctrl+Mouse4");
        assert_eq!(canonical_hotkey("cmd+↑").unwrap(), "Cmd+Up");
        assert_eq!(canonical_hotkey("f3").unwrap(), "F3");
        assert_eq!(canonical_hotkey(" Option + a ").unwrap(), "Alt+A");
    }

    #[test]
    fn shapes() {
        let shape = |s: &str| parse_chord_tokens(s).unwrap().shape;
        assert_eq!(shape("RightCtrl"), ChordShape::Solo);
        assert_eq!(shape("F3"), ChordShape::Solo);
        assert_eq!(shape("RightCtrl+Shift"), ChordShape::ModifierChord);
        assert_eq!(shape("RightCtrl+Space"), ChordShape::KeyChord);
        // A bare letter is a KeyChord with no modifiers — the pre-existing
        // "A" / "Space" bindings keep working.
        assert_eq!(shape("A"), ChordShape::KeyChord);
    }

    #[test]
    fn rejects() {
        assert!(parse_chord_tokens("Ctrl+Shift").is_err()); // no right-hand token
        assert!(parse_chord_tokens("Ctrl+RightCtrl+A").is_err()); // generic + right of the same modifier
        assert!(parse_chord_tokens("Ctrl+A+B").is_err()); // two main keys
        assert!(parse_chord_tokens("Ctrl").is_err()); // left modifier alone
        assert!(parse_chord_tokens("").is_err());
        assert!(parse_chord_tokens("Ctrl++A").is_err());
        assert!(parse_chord_tokens("Ctrl+Bogus").is_err());
        assert!(parse_chord_tokens("Ctrl+é").is_err()); // not an ASCII key
    }

    #[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
    #[test]
    fn spec_carries_sides_and_keys() {
        let spec = parse_chord("RightCtrl+Shift+Space").unwrap();
        assert_eq!(
            spec.modifiers,
            vec![
                ModifierReq {
                    modifier: Modifier::Ctrl,
                    side: Side::Right
                },
                ModifierReq {
                    modifier: Modifier::Shift,
                    side: Side::Any
                },
            ]
        );
        assert_eq!(spec.main_key, Some(rdev::Key::Space));

        let solo = parse_chord("RightOption").unwrap();
        assert_eq!(solo.solo_key(), Some(rdev::Key::AltGr));
        assert_eq!(parse_chord("F12").unwrap().solo_key(), Some(rdev::Key::F12));
        assert_eq!(parse_chord("RightCtrl+RightCmd").unwrap().solo_key(), None);
    }

    #[test]
    fn same_hotkey_is_canonical() {
        assert!(same_hotkey("RightCtrl+RightOption", "AltGr + rightctrl"));
        assert!(!same_hotkey("RightCtrl+Shift", "Ctrl+Shift+RightShift"));
        assert!(!same_hotkey("garbage++", "garbage++"));
        assert!(same_hotkey("Mouse4", "mouse4"));
    }

    #[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
    #[test]
    fn modifier_of_key_covers_both_sides() {
        assert_eq!(
            modifier_of_key(&rdev::Key::ControlRight),
            Some((Modifier::Ctrl, Side::Right))
        );
        assert_eq!(
            modifier_of_key(&rdev::Key::MetaLeft),
            Some((Modifier::Meta, Side::Any))
        );
        assert_eq!(modifier_of_key(&rdev::Key::Space), None);
    }
}
