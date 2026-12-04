// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Per-mode shortcuts (`Slot::Mode`) without the host's mode model.
//!
//! * [`mode_shortcuts`] — builds the input for `ShortcutEngine::set_modes`:
//!   every mode with a non-empty hotkey, first one wins on a duplicate id.
//! * [`OneShot`] — a one-shot mode shortcut switches the mode for the NEXT
//!   take only, then the previous mode comes back when that take ends; a plain
//!   switch (or any later switch) clears the pending restore.

use crate::bindings::ModeShortcut;

/// `(mode id, hotkey, one_shot)` per mode, as the host stores them →
/// what `ShortcutEngine::set_modes` arms. Blank hotkeys and repeated ids are
/// dropped; chord conflicts are the engine's job (it reports them).
pub fn mode_shortcuts<I, S>(modes: I) -> Vec<ModeShortcut>
where
    I: IntoIterator<Item = (S, Option<S>, bool)>,
    S: AsRef<str>,
{
    let mut out: Vec<ModeShortcut> = Vec::new();
    for (id, hotkey, one_shot) in modes {
        let id = id.as_ref().trim();
        let Some(chord) = hotkey
            .as_ref()
            .map(|h| h.as_ref().trim())
            .filter(|h| !h.is_empty())
        else {
            continue;
        };
        if id.is_empty() || out.iter().any(|m| m.mode_id == id) {
            continue;
        }
        out.push(ModeShortcut {
            mode_id: id.to_string(),
            chord: chord.to_string(),
            one_shot,
        });
    }
    out
}

/// The pending « one shot » restore.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OneShot {
    /// The mode to restore, once the take that uses the one-shot mode ends.
    previous: Option<String>,
    /// That take started.
    take_seen: bool,
}

impl OneShot {
    /// Nothing pending (usable in a `static`).
    pub const fn new() -> Self {
        Self {
            previous: None,
            take_seen: false,
        }
    }

    /// A mode shortcut fired while `current` is the mode. Returns the mode to
    /// store now (always `target`).
    pub fn switch(&mut self, current: &str, target: &str, one_shot: bool) -> String {
        if one_shot {
            // A second one-shot before any take keeps the ORIGINAL mode to come back to.
            let previous = self.previous.take().unwrap_or_else(|| current.to_string());
            *self = Self {
                previous: (previous != target).then_some(previous),
                take_seen: false,
            };
        } else {
            *self = Self::default();
        }
        target.to_string()
    }

    /// Feed the host's « a take is in flight » flag (polled, or at each edge).
    /// Returns the mode to restore when the one-shot take just ended.
    pub fn observe(&mut self, recording: bool) -> Option<String> {
        self.previous.as_ref()?;
        if recording {
            self.take_seen = true;
            return None;
        }
        if self.take_seen {
            self.take_seen = false;
            return self.previous.take();
        }
        None
    }

    pub fn pending(&self) -> bool {
        self.previous.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_from_modes() {
        let modes = vec![
            ("voice-only", None, false),
            ("mail", Some("Ctrl+Alt+M"), false),
            ("mail", Some("Ctrl+Alt+K"), true),
            ("notes", Some("  "), true),
            ("todo", Some(" Ctrl+Alt+T "), true),
        ];
        let out = mode_shortcuts(modes);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0],
            ModeShortcut {
                mode_id: "mail".into(),
                chord: "Ctrl+Alt+M".into(),
                one_shot: false
            }
        );
        assert_eq!(out[1].chord, "Ctrl+Alt+T");
        assert!(out[1].one_shot);
    }

    #[test]
    fn one_shot_restores_after_the_next_take() {
        let mut s = OneShot::default();
        assert_eq!(s.switch("voice", "mail", true), "mail");
        assert_eq!(s.observe(false), None, "no take yet");
        assert_eq!(s.observe(true), None);
        assert_eq!(s.observe(true), None);
        assert_eq!(s.observe(false), Some("voice".into()));
        assert!(!s.pending());
        assert_eq!(s.observe(true), None);
        assert_eq!(s.observe(false), None);
    }

    #[test]
    fn switch_clears_and_double_one_shot_keeps_the_original() {
        let mut s = OneShot::default();
        s.switch("voice", "mail", true);
        s.switch("mail", "todo", true);
        s.observe(true);
        assert_eq!(s.observe(false), Some("voice".into()));
        s.switch("voice", "mail", true);
        s.switch("mail", "todo", false);
        assert!(!s.pending());
        s.switch("voice", "voice", true);
        assert!(
            !s.pending(),
            "one-shot onto the current mode restores nothing"
        );
    }
}
