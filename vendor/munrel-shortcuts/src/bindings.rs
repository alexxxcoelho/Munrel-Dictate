// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What can be bound, the shipped defaults, validation and the uniqueness
//! ledger. Pure: no rdev, no OS — compiled on every target.

use crate::hotkey::{parse_binding, ActivationMode, InputBinding};

/// Where a global shortcut is bound. One slot, one chord.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Slot {
    /// `echo.hotkey` — start/stop a recording (toggle or push-to-talk per
    /// `echo.activation_mode`).
    Record,
    /// `echo.mode_hotkey` — open the mode menu (`toggle-mode`).
    ModeMenu,
    /// `echo.ask_ai_hotkey` — open the Ask card and dictate there.
    Ask,
    /// `echo.annotation_hotkey` — start/stop a screen annotation.
    Annotation,
    /// `echo.snip_hotkey` — capture a screen region with a spoken comment,
    /// pasted into the app in front.
    Snip,
    /// `echo.assistant_dictation_last_hotkey` — push-to-talk into the last
    /// assistant conversation.
    DictationLast,
    /// `echo.assistant_dictation_new_hotkey` — push-to-talk into a new one.
    DictationNew,
    /// `echo.converse_hotkey` — start/end a spoken conversation from the notch.
    Converse,
    /// A per-mode shortcut, stored on the mode — switch to that mode.
    Mode(String),
    /// `echo.pause_hotkey` — pause / resume the take in progress. Live only
    /// while a take runs ([`crate::ShortcutEngine::set_pause_armed`]); it is
    /// scoped to the recording window rather than registered globally.
    /// Not in [`Slot::FIXED`] nor [`Slot::from_config_key`]: its write is a
    /// window-scoped shortcut effect, not a rebind.
    Pause,
}

impl Slot {
    /// The fixed slots, in the order Settings lists them.
    pub const FIXED: [Slot; 8] = [
        Slot::Record,
        Slot::ModeMenu,
        Slot::Ask,
        Slot::Annotation,
        Slot::Snip,
        Slot::DictationLast,
        Slot::DictationNew,
        Slot::Converse,
    ];

    /// Full settings key (`namespace.key`) holding this slot's chord; `None`
    /// for per-mode shortcuts (they live on the mode itself).
    pub fn config_key(&self) -> Option<&'static str> {
        Some(match self {
            Slot::Record => "echo.hotkey",
            Slot::ModeMenu => "echo.mode_hotkey",
            Slot::Ask => "echo.ask_ai_hotkey",
            Slot::Annotation => "echo.annotation_hotkey",
            Slot::Snip => "echo.snip_hotkey",
            Slot::DictationLast => "echo.assistant_dictation_last_hotkey",
            Slot::DictationNew => "echo.assistant_dictation_new_hotkey",
            Slot::Converse => "echo.converse_hotkey",
            Slot::Pause => PAUSE_KEY,
            Slot::Mode(_) => return None,
        })
    }

    /// Inverse of [`Slot::config_key`] (accepts the bare `echo` key too).
    pub fn from_config_key(key: &str) -> Option<Slot> {
        let bare = key.strip_prefix("echo.").unwrap_or(key);
        Some(match bare {
            "hotkey" => Slot::Record,
            "mode_hotkey" => Slot::ModeMenu,
            "ask_ai_hotkey" => Slot::Ask,
            "annotation_hotkey" => Slot::Annotation,
            "snip_hotkey" => Slot::Snip,
            "assistant_dictation_last_hotkey" => Slot::DictationLast,
            "assistant_dictation_new_hotkey" => Slot::DictationNew,
            "converse_hotkey" => Slot::Converse,
            _ => return None,
        })
    }

    /// How a refusal names the holder.
    pub fn label(&self) -> String {
        match self {
            Slot::Record => "recording hotkey".into(),
            Slot::ModeMenu => "mode hotkey".into(),
            Slot::Ask => "Assistant hotkey".into(),
            Slot::Annotation => "screen annotation shortcut".into(),
            Slot::Snip => "screen capture shortcut".into(),
            Slot::DictationLast => "'last conversation' dictation shortcut".into(),
            Slot::DictationNew => "'new conversation' dictation shortcut".into(),
            Slot::Converse => "voice conversation shortcut".into(),
            Slot::Pause => "pause shortcut".into(),
            Slot::Mode(id) => format!("shortcut of mode '{id}'"),
        }
    }

    /// Push-to-talk slots see both edges and are never consumed nor debounced.
    pub fn is_push_to_talk(&self) -> bool {
        matches!(self, Slot::DictationLast | Slot::DictationNew)
    }
}

/// Settings key of [`Slot::Pause`].
pub const PAUSE_KEY: &str = "echo.pause_hotkey";
/// Default pause key.
pub const DEFAULT_PAUSE: &str = "Pause";

/// Defaults, direct-distribution build: one right-hand anchor, `RightCtrl`
/// + Shift / RightOption.
pub const DEFAULT_RECORD: &str = "RightCtrl";
pub const DEFAULT_MODE_MENU: &str = "Ctrl+Shift+M";
pub const DEFAULT_ASK: &str = "Ctrl+Shift+A";
pub const DEFAULT_ANNOTATION: &str = "";
pub const DEFAULT_SNIP: &str = "";
pub const DEFAULT_DICTATION_LAST: &str = "RightCtrl+RightOption";
pub const DEFAULT_DICTATION_NEW: &str = "RightCtrl+Shift";
pub const DEFAULT_CONVERSE: &str = "Ctrl+Shift+P";
/// App Store (Carbon, no event tap): no right-hand solo, no push-to-talk.
pub const APP_STORE_DEFAULT_RECORD: &str = "Ctrl+Shift+Space";

/// Every global binding the host wants live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bindings {
    pub record: String,
    pub activation_mode: ActivationMode,
    pub mode_menu: String,
    pub ask: String,
    pub annotation: String,
    /// [`Slot::Snip`] (`""` = unbound, the default).
    pub snip: String,
    pub dictation_last: String,
    pub dictation_new: String,
    /// [`Slot::Converse`].
    pub converse: String,
    /// [`Slot::Pause`]: in the ledger always, live only during a take.
    pub pause: String,
    /// `(mode_id, chord, one_shot)` per user mode with a shortcut.
    pub modes: Vec<ModeShortcut>,
}

/// A per-mode shortcut: the mode id, its chord, and whether it is a one-shot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeShortcut {
    pub mode_id: String,
    pub chord: String,
    /// One-shot (next recording only) vs a plain switch.
    pub one_shot: bool,
}

impl Default for Bindings {
    fn default() -> Self {
        Self {
            record: DEFAULT_RECORD.into(),
            activation_mode: ActivationMode::Toggle,
            mode_menu: DEFAULT_MODE_MENU.into(),
            ask: DEFAULT_ASK.into(),
            annotation: DEFAULT_ANNOTATION.into(),
            snip: DEFAULT_SNIP.into(),
            dictation_last: DEFAULT_DICTATION_LAST.into(),
            dictation_new: DEFAULT_DICTATION_NEW.into(),
            converse: DEFAULT_CONVERSE.into(),
            pause: DEFAULT_PAUSE.into(),
            modes: Vec::new(),
        }
    }
}

impl Bindings {
    /// Defaults of the App Store build.
    pub fn app_store_defaults() -> Self {
        Self {
            record: APP_STORE_DEFAULT_RECORD.into(),
            dictation_last: String::new(),
            dictation_new: String::new(),
            ..Self::default()
        }
    }

    /// Build from a settings reader (plain text, strings unquoted). A missing key keeps its default; a JSON-quoted value
    /// (`"\"RightCtrl\""`) is unquoted, so raw `config_entries` text works too.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut b = Self::default();
        for slot in Slot::FIXED {
            let key = slot.config_key().expect("fixed slot");
            if let Some(v) = get(key) {
                b.set(&slot, &unquote(&v));
            }
        }
        if let Some(mode) = get("echo.activation_mode").and_then(|v| unquote(&v).parse().ok()) {
            b.activation_mode = mode;
        }
        if let Some(v) = get(PAUSE_KEY) {
            b.pause = unquote(&v).trim().to_string();
        }
        b
    }

    /// The chord bound to `slot` (`""` = unbound).
    pub fn get(&self, slot: &Slot) -> &str {
        match slot {
            Slot::Record => &self.record,
            Slot::ModeMenu => &self.mode_menu,
            Slot::Ask => &self.ask,
            Slot::Annotation => &self.annotation,
            Slot::Snip => &self.snip,
            Slot::DictationLast => &self.dictation_last,
            Slot::DictationNew => &self.dictation_new,
            Slot::Converse => &self.converse,
            Slot::Pause => &self.pause,
            Slot::Mode(id) => self
                .modes
                .iter()
                .find(|m| &m.mode_id == id)
                .map(|m| m.chord.as_str())
                .unwrap_or(""),
        }
    }

    /// Replace `slot`'s chord (trimmed). A per-mode slot is added if missing
    /// (as `Switch`), removed when `chord` is empty.
    pub fn set(&mut self, slot: &Slot, chord: &str) {
        let chord = chord.trim().to_string();
        match slot {
            Slot::Record => self.record = chord,
            Slot::ModeMenu => self.mode_menu = chord,
            Slot::Ask => self.ask = chord,
            Slot::Annotation => self.annotation = chord,
            Slot::Snip => self.snip = chord,
            Slot::DictationLast => self.dictation_last = chord,
            Slot::DictationNew => self.dictation_new = chord,
            Slot::Converse => self.converse = chord,
            Slot::Pause => self.pause = chord,
            Slot::Mode(id) => {
                if chord.is_empty() {
                    self.modes.retain(|m| &m.mode_id != id);
                } else if let Some(m) = self.modes.iter_mut().find(|m| &m.mode_id == id) {
                    m.chord = chord;
                } else {
                    self.modes.push(ModeShortcut {
                        mode_id: id.clone(),
                        chord,
                        one_shot: false,
                    });
                }
            }
        }
    }

    /// Every bound slot with its chord (empty chords skipped).
    pub fn entries(&self) -> Vec<(Slot, String)> {
        let mut out: Vec<(Slot, String)> = Slot::FIXED
            .iter()
            .map(|s| (s.clone(), self.get(s).to_string()))
            .collect();
        out.push((Slot::Pause, self.pause.clone()));
        out.extend(
            self.modes
                .iter()
                .map(|m| (Slot::Mode(m.mode_id.clone()), m.chord.clone())),
        );
        out.retain(|(_, c)| !c.trim().is_empty());
        out
    }

    /// The uniqueness ledger over these bindings.
    pub fn ledger(&self) -> HotkeyLedger {
        HotkeyLedger {
            entries: self.entries(),
        }
    }
}

fn unquote(v: &str) -> String {
    let t = v.trim();
    match serde_json::from_str::<String>(t) {
        Ok(s) if t.starts_with('"') => s,
        _ => t.to_string(),
    }
}

/// Why a chord cannot be bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutError {
    /// Unparsable, or a shape the grammar refuses (bare left `Ctrl`…).
    Invalid(String),
    /// Already held by another slot (canonical comparison).
    Taken { chord: String, holder: Slot },
    /// This build/target has no global hook (feature `hook` off, mobile) or
    /// the slot needs something it lacks (push-to-talk on mouse…).
    Unavailable(String),
}

impl std::fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Unavailable(m) => f.write_str(m),
            Self::Taken { chord, holder } => {
                write!(
                    f,
                    "{chord} is already the {} — pick a different shortcut",
                    holder.label()
                )
            }
        }
    }
}

impl std::error::Error for ShortcutError {}

/// Validate a binding string (keyboard chord or mouse button) for `slot`.
/// Empty = "unbind", always valid. Push-to-talk slots accept keyboard chords
/// only.
pub fn validate(slot: &Slot, chord: &str) -> Result<(), ShortcutError> {
    let chord = chord.trim();
    if chord.is_empty() {
        return Ok(());
    }
    let binding = parse_binding(chord)
        .map_err(|e| ShortcutError::Invalid(format!("Invalid binding '{chord}': {e}")))?;
    match binding {
        InputBinding::Keyboard(ref s) => {
            #[cfg(all(feature = "hook", not(any(target_os = "ios", target_os = "android"))))]
            crate::hotkey::parse_chord(s)
                .map_err(|e| ShortcutError::Invalid(format!("Invalid hotkey format '{s}': {e}")))?;
            #[cfg(not(all(
                feature = "hook",
                not(any(target_os = "ios", target_os = "android"))
            )))]
            crate::hotkey::parse_chord_tokens(s)
                .map_err(|e| ShortcutError::Invalid(format!("Invalid hotkey format '{s}': {e}")))?;
            Ok(())
        }
        InputBinding::Mouse { .. } if slot.is_push_to_talk() => Err(ShortcutError::Invalid(
            format!("'{chord}' is not a valid dictation shortcut: push-to-talk needs a key"),
        )),
        InputBinding::Mouse { .. } => Ok(()),
    }
}

/// Every chord currently bound, with its slot.
#[derive(Debug, Default, Clone)]
pub struct HotkeyLedger {
    pub entries: Vec<(Slot, String)>,
}

impl HotkeyLedger {
    /// The slot already holding `candidate`, if any. `asking` itself is skipped
    /// (re-saving your own shortcut is not a conflict); an empty candidate
    /// never collides; anything unparsable equals nothing.
    pub fn find_conflict(&self, candidate: &str, asking: &Slot) -> Option<&Slot> {
        if candidate.trim().is_empty() {
            return None;
        }
        self.entries
            .iter()
            .filter(|(holder, _)| holder != asking)
            .find(|(_, held)| same_binding(candidate, held))
            .map(|(holder, _)| holder)
    }

    pub fn assert_free(&self, candidate: &str, asking: &Slot) -> Result<(), ShortcutError> {
        match self.find_conflict(candidate, asking) {
            None => Ok(()),
            Some(holder) => Err(ShortcutError::Taken {
                chord: candidate.trim().to_string(),
                holder: holder.clone(),
            }),
        }
    }
}

/// Canonical equality for keyboard chords (`same_hotkey`), plus mouse
/// bindings (which the chord grammar does not parse) compared by their
/// parsed form.
fn same_binding(a: &str, b: &str) -> bool {
    if crate::hotkey::same_hotkey(a, b) {
        return true;
    }
    match (parse_binding(a.trim()), parse_binding(b.trim())) {
        (
            Ok(InputBinding::Mouse {
                button: ba,
                modifiers: ma,
            }),
            Ok(InputBinding::Mouse {
                button: bb,
                modifiers: mb,
            }),
        ) => {
            let (mut ma, mut mb) = (ma, mb);
            ma.sort_by_key(|m| *m as u8);
            mb.sort_by_key(|m| *m as u8);
            ba == bb && ma == mb
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_two_default_hotkeys_share_a_chord() {
        for b in [Bindings::default(), Bindings::app_store_defaults()] {
            let bound = b.entries();
            for (i, (slot, chord)) in bound.iter().enumerate() {
                let rest = HotkeyLedger {
                    entries: bound[i + 1..].to_vec(),
                };
                assert!(
                    rest.find_conflict(chord, slot).is_none(),
                    "{chord} collides"
                );
            }
        }
    }

    #[test]
    fn conflict_is_canonical_and_ignores_self() {
        let l = HotkeyLedger {
            entries: vec![
                (Slot::Record, "RightCtrl".into()),
                (Slot::Ask, "Alt+E".into()),
                (Slot::DictationNew, "".into()),
            ],
        };
        assert_eq!(
            l.find_conflict("rightcontrol", &Slot::DictationLast),
            Some(&Slot::Record)
        );
        assert_eq!(l.find_conflict("RightCtrl", &Slot::Record), None);
        assert_eq!(l.find_conflict("", &Slot::ModeMenu), None);
        assert_eq!(l.find_conflict("   ", &Slot::ModeMenu), None);
        assert_eq!(l.find_conflict("F9", &Slot::ModeMenu), None);
        let err = l
            .assert_free("alt + e", &Slot::ModeMenu)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Assistant hotkey"), "{err}");
        assert!(l.assert_free("Alt+E", &Slot::Ask).is_ok());
        assert!(l.assert_free("Alt+E", &Slot::DictationNew).is_err());
    }

    #[test]
    fn right_hand_chords_are_compared_side_aware() {
        let l = HotkeyLedger {
            entries: vec![(Slot::DictationLast, "RightCtrl+RightOption".into())],
        };
        assert!(l.find_conflict("AltGr+RightCtrl", &Slot::Record).is_some());
        assert!(l.find_conflict("Ctrl+RightOption", &Slot::Record).is_none());
    }

    #[test]
    fn mouse_bindings_collide_too() {
        let l = HotkeyLedger {
            entries: vec![(Slot::Record, "Ctrl+Mouse4".into())],
        };
        assert!(l.find_conflict("Ctrl+Mouse4", &Slot::Ask).is_some());
        assert!(l.find_conflict("Mouse4", &Slot::Ask).is_none());
    }

    #[test]
    fn validation_follows_the_grammar() {
        assert!(validate(&Slot::Record, "RightCtrl").is_ok());
        assert!(validate(&Slot::Record, "RightCtrl+Shift").is_ok());
        assert!(validate(&Slot::Record, "Ctrl+Shift+Space").is_ok());
        assert!(validate(&Slot::Record, "F9").is_ok());
        assert!(validate(&Slot::Record, "Mouse4").is_ok());
        assert!(validate(&Slot::Record, "").is_ok());
        assert!(validate(&Slot::Record, "Ctrl").is_err());
        assert!(validate(&Slot::Record, "Ctrl+Shift").is_err());
        assert!(validate(&Slot::DictationLast, "Mouse4").is_err());
    }

    #[test]
    fn from_lookup_reads_plain_and_quoted_values() {
        let b = Bindings::from_lookup(|k| match k {
            "echo.hotkey" => Some("F9".into()),
            "echo.ask_ai_hotkey" => Some("\"Alt+E\"".into()),
            "echo.activation_mode" => Some("push_to_talk".into()),
            "echo.annotation_hotkey" => Some("".into()),
            _ => None,
        });
        assert_eq!(b.record, "F9");
        assert_eq!(b.ask, "Alt+E");
        assert_eq!(b.activation_mode, ActivationMode::PushToTalk);
        assert_eq!(b.mode_menu, DEFAULT_MODE_MENU);
        assert_eq!(b.dictation_last, DEFAULT_DICTATION_LAST);
        assert_eq!(b.annotation, "");
        assert_eq!(b.snip, "", "the capture shortcut ships unbound");
    }

    #[test]
    fn config_keys_round_trip() {
        for slot in Slot::FIXED {
            assert_eq!(
                Slot::from_config_key(slot.config_key().unwrap()),
                Some(slot.clone())
            );
        }
        assert_eq!(Slot::from_config_key("pause_hotkey"), None);
    }

    #[test]
    fn mode_slots_add_update_remove() {
        let mut b = Bindings::default();
        let s = Slot::Mode("m1".into());
        b.set(&s, "Ctrl+Alt+K");
        assert_eq!(b.get(&s), "Ctrl+Alt+K");
        b.set(&s, "Ctrl+Alt+J");
        assert_eq!(b.modes.len(), 1);
        b.set(&s, "");
        assert!(b.modes.is_empty());
    }
}
