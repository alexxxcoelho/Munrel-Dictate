// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Pure keyboard-chord state machine — decides WHICH bindings fire on a key
//! event, and on which edge. No rdev thread, no callbacks: `GlobalInputHook`
//! feeds it raw presses/releases and runs the callbacks it hands back, so the
//! whole arbitration below is unit-testable.
//!
//! What it arbitrates:
//!
//! - **Side-aware modifiers.** `RightCtrl+RightOption` needs those two physical
//!   keys; `RightCtrl+Shift` takes either Shift. A chord matches only when the
//!   modifier state is *exactly* what it asks for — no extra modifier held.
//! - **Solo keys tap, chords win.** A lone right-hand modifier bound as a
//!   toggle (the recording key) fires on *release*, and only if nothing else
//!   was pressed while it was held. `RightCtrl↓ RightCmd↓` therefore fires the
//!   recipe chord and never the recording toggle — the macOS Globe/Fn rule.
//! - **Push-to-talk solos cancel on combo.** A solo bound as push-to-talk
//!   must start on press (that is the point of PTT); if a chord then forms on
//!   top of it, the PTT gets `Cancel` and the chord gets `Press`.
//! - **OS key repeat is dropped.** A key already down cannot press again.

use std::collections::{BTreeMap, HashSet};

use super::chord::{left_key_for, modifier_of_key, right_key_for, ChordShape, ChordSpec, Side};
use super::types::Modifier;

pub type BindingId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Fires `Press` once per activation. Solos fire on tap-release.
    Toggle,
    /// Fires `Press` when the chord forms and `Release` when it breaks; a solo
    /// gets `Cancel` instead of `Release` if a chord formed on top of it.
    PushToTalk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Press,
    Release,
    Cancel,
}

struct Binding {
    spec: ChordSpec,
    policy: Policy,
}

#[derive(Default)]
pub struct ChordDispatcher {
    /// Physical keys currently down.
    held: HashSet<rdev::Key>,
    /// `BTreeMap` so evaluation order (and therefore callback order) is the
    /// registration order — deterministic, and what the tests assert.
    bindings: BTreeMap<BindingId, Binding>,
    next_id: BindingId,
    /// A Toggle solo whose key went down alone, waiting for its tap-release.
    armed_solo: Option<BindingId>,
    /// Whether any other key went down while `armed_solo` was held.
    combo_seen: bool,
    /// PushToTalk bindings that fired `Press` and still owe a `Release`.
    active_ptt: HashSet<BindingId>,
}

impl ChordDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, spec: ChordSpec, policy: Policy) -> BindingId {
        let id = self.next_id;
        self.next_id += 1;
        self.bindings.insert(id, Binding { spec, policy });
        id
    }

    pub fn unregister(&mut self, id: BindingId) {
        self.bindings.remove(&id);
        self.active_ptt.remove(&id);
        if self.armed_solo == Some(id) {
            self.armed_solo = None;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Forget every held key — for when events were not observed for a while
    /// (the hook was paused) and the held set may be stale.
    pub fn reset_held(&mut self) {
        self.held.clear();
        self.armed_solo = None;
        self.combo_seen = false;
        self.active_ptt.clear();
    }

    /// Drop every held key that `is_down` says is in fact up, except `incoming`
    /// (the key being pressed right now). Returns the keys dropped.
    ///
    /// The held set is built from tap events, and a tap never sees some
    /// key-ups — lock screen, secure input, sleep. One stale key is enough to
    /// break a solo for good: `held.len() == 1` never holds again, so the solo
    /// cannot arm, until the user happens to press and release that very key.
    /// Asking the OS before each press heals that on the next keystroke.
    /// `is_down` returns `None` for keys the OS cannot answer for; those stay.
    pub fn prune_released(
        &mut self,
        incoming: rdev::Key,
        is_down: impl Fn(rdev::Key) -> Option<bool>,
    ) -> Vec<rdev::Key> {
        let stale: Vec<rdev::Key> = self
            .held
            .iter()
            .copied()
            .filter(|k| *k != incoming && is_down(*k) == Some(false))
            .collect();
        if stale.is_empty() {
            return stale;
        }
        for key in &stale {
            self.held.remove(key);
        }
        // A stale key can only have poisoned the in-flight solo/PTT state:
        // its release, the edge that would have closed them, is what we missed.
        if let Some(solo_id) = self.armed_solo {
            if self
                .solo_key_of(solo_id)
                .is_some_and(|k| stale.contains(&k))
            {
                self.armed_solo = None;
            }
        }
        if self.held.is_empty() {
            self.armed_solo = None;
            self.combo_seen = false;
        }
        stale
    }

    /// Add any physical modifier key that the native event flags report as
    /// currently down (`is_down(k) == Some(true)`), healing missed modifier
    /// press events before evaluating a `KeyChord`.
    pub fn sync_modifiers(&mut self, is_down: impl Fn(rdev::Key) -> Option<bool>) {
        const MODIFIERS: [rdev::Key; 8] = [
            rdev::Key::ControlLeft,
            rdev::Key::ControlRight,
            rdev::Key::ShiftLeft,
            rdev::Key::ShiftRight,
            rdev::Key::Alt,
            rdev::Key::AltGr,
            rdev::Key::MetaLeft,
            rdev::Key::MetaRight,
        ];
        for key in MODIFIERS {
            if is_down(key) == Some(true) {
                self.held.insert(key);
            }
        }
    }

    pub fn held_keys(&self) -> Vec<rdev::Key> {
        self.held.iter().copied().collect()
    }

    pub fn has_key_chord_for(&self, key: rdev::Key) -> bool {
        self.bindings
            .values()
            .any(|b| b.spec.shape == ChordShape::KeyChord && b.spec.main_key == Some(key))
    }

    /// Side-insensitive 4-bit mask (Ctrl=1, Alt=2, Shift=4, Meta=8) of the
    /// modifiers currently held — what the mouse bindings match on.
    pub fn modifier_mask(&self) -> u8 {
        let mut mask = 0u8;
        for key in &self.held {
            if let Some((modifier, _)) = modifier_of_key(key) {
                mask |= match modifier {
                    Modifier::Ctrl => 1,
                    Modifier::Alt => 2,
                    Modifier::Shift => 4,
                    Modifier::Meta => 8,
                };
            }
        }
        mask
    }

    pub fn key_press(&mut self, key: rdev::Key) -> Vec<(BindingId, Edge)> {
        // OS auto-repeat: the key is already down, nothing changed.
        if self.held.contains(&key) {
            return Vec::new();
        }
        // Generic modifiers accept either side. Pressing the other side of
        // an already satisfied modifier chord is not a second activation.
        let already_satisfied: HashSet<BindingId> = self
            .bindings
            .iter()
            .filter(|(_, binding)| {
                binding.spec.shape == ChordShape::ModifierChord && self.satisfied(&binding.spec)
            })
            .map(|(id, _)| *id)
            .collect();
        self.held.insert(key);

        let mut fired = Vec::new();

        // Anything joining an armed/active solo turns it into a combo.
        if let Some(solo_id) = self.armed_solo {
            if self.solo_key_of(solo_id) != Some(key) {
                self.combo_seen = true;
            }
        }
        let cancelled: Vec<BindingId> = self
            .active_ptt
            .iter()
            .copied()
            .filter(|id| {
                self.bindings.get(id).is_some_and(|b| {
                    b.spec.shape == ChordShape::Solo && b.spec.solo_key() != Some(key)
                })
            })
            .collect();
        for id in cancelled {
            self.active_ptt.remove(&id);
            fired.push((id, Edge::Cancel));
        }

        // Chords: the key that completes one fires it.
        let mut chord_fired = false;
        for (id, binding) in &self.bindings {
            let completes = match binding.spec.shape {
                ChordShape::KeyChord => binding.spec.main_key == Some(key),
                ChordShape::ModifierChord => {
                    Self::is_member(&binding.spec, &key) && !already_satisfied.contains(id)
                }
                ChordShape::Solo => false,
            };
            if completes && self.satisfied(&binding.spec) {
                chord_fired = true;
                fired.push((*id, Edge::Press));
                if binding.policy == Policy::PushToTalk {
                    self.active_ptt.insert(*id);
                }
            }
        }
        if chord_fired {
            return fired;
        }

        // Solos: only when the key went down on its own.
        if self.held.len() == 1 {
            let solo = self
                .bindings
                .iter()
                .find(|(_, b)| b.spec.shape == ChordShape::Solo && b.spec.solo_key() == Some(key))
                .map(|(id, b)| (*id, b.policy));
            match solo {
                Some((id, Policy::Toggle)) => {
                    self.armed_solo = Some(id);
                    self.combo_seen = false;
                }
                Some((id, Policy::PushToTalk)) => {
                    self.active_ptt.insert(id);
                    fired.push((id, Edge::Press));
                }
                None => {}
            }
        }

        fired
    }

    pub fn key_release(&mut self, key: rdev::Key) -> Vec<(BindingId, Edge)> {
        let mut fired = Vec::new();

        if let Some(solo_id) = self.armed_solo {
            if self.solo_key_of(solo_id) == Some(key) {
                if !self.combo_seen {
                    fired.push((solo_id, Edge::Press));
                }
                self.armed_solo = None;
            }
        }

        self.held.remove(&key);
        let released: Vec<BindingId> = self
            .active_ptt
            .iter()
            .copied()
            .filter(|id| {
                self.bindings.get(id).is_some_and(|b| match b.spec.shape {
                    ChordShape::Solo => b.spec.solo_key() == Some(key),
                    ChordShape::KeyChord => b.spec.main_key == Some(key),
                    ChordShape::ModifierChord => {
                        Self::is_member(&b.spec, &key) && !self.satisfied(&b.spec)
                    }
                })
            })
            .collect();
        for id in released {
            self.active_ptt.remove(&id);
            fired.push((id, Edge::Release));
        }

        if self.held.is_empty() {
            self.armed_solo = None;
            self.combo_seen = false;
        }

        fired
    }

    fn solo_key_of(&self, id: BindingId) -> Option<rdev::Key> {
        self.bindings.get(&id).and_then(|b| b.spec.solo_key())
    }

    /// Whether `key` is one of the physical keys a chord's modifier list asks for.
    fn is_member(spec: &ChordSpec, key: &rdev::Key) -> bool {
        let Some((modifier, side)) = modifier_of_key(key) else {
            return false;
        };
        spec.modifiers.iter().any(|req| {
            req.modifier == modifier
                && match req.side {
                    Side::Any => true,
                    Side::Right => side == Side::Right,
                }
        })
    }

    /// Exact modifier match: every required modifier is held on an acceptable
    /// side, and no modifier the chord does not name is held.
    fn satisfied(&self, spec: &ChordSpec) -> bool {
        [
            Modifier::Ctrl,
            Modifier::Shift,
            Modifier::Alt,
            Modifier::Meta,
        ]
        .into_iter()
        .all(|modifier| {
            let left = self.held.contains(&left_key_for(modifier));
            let right = self.held.contains(&right_key_for(modifier));
            match spec.modifiers.iter().find(|r| r.modifier == modifier) {
                None => !left && !right,
                Some(req) => match req.side {
                    Side::Any => left || right,
                    Side::Right => right && !left,
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::chord::parse_chord;
    use rdev::Key::*;

    fn d(specs: &[(&str, Policy)]) -> (ChordDispatcher, Vec<BindingId>) {
        let mut dispatcher = ChordDispatcher::new();
        let ids = specs
            .iter()
            .map(|(s, policy)| dispatcher.register(parse_chord(s).unwrap(), *policy))
            .collect();
        (dispatcher, ids)
    }

    #[test]
    fn modifier_chord_does_not_refire_for_the_other_generic_side() {
        let (mut d, ids) = d(&[("RightOption+Shift", Policy::Toggle)]);
        assert!(d.key_press(AltGr).is_empty());
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
        // The chord never broke: both physical Shift keys satisfy generic Shift.
        assert!(d.key_press(ShiftLeft).is_empty());
        assert!(d.key_release(ShiftRight).is_empty());
        assert!(d.key_press(ShiftRight).is_empty());
        d.key_release(ShiftLeft);
        d.key_release(ShiftRight);
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
    }

    #[test]
    fn modifier_chord_ptt_stays_active_until_the_generic_modifier_really_breaks() {
        let (mut d, ids) = d(&[("RightOption+Shift", Policy::PushToTalk)]);
        d.key_press(AltGr);
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
        assert!(d.key_press(ShiftLeft).is_empty());
        assert!(d.key_release(ShiftRight).is_empty());
        assert!(d.key_press(ShiftRight).is_empty());
        assert!(d.key_release(ShiftLeft).is_empty());
        assert_eq!(d.key_release(ShiftRight), vec![(ids[0], Edge::Release)]);
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
    }

    #[test]
    fn right_option_right_shift_is_exact_order_independent_and_rearms() {
        for chord in ["RightOption+RightShift", "RightShift+AltGr"] {
            for (first, second) in [(AltGr, ShiftRight), (ShiftRight, AltGr)] {
                let (mut d, ids) = d(&[(chord, Policy::Toggle), ("RightOption", Policy::Toggle)]);
                assert!(d.key_press(first).is_empty());
                assert_eq!(d.key_press(second), vec![(ids[0], Edge::Press)]);
                assert!(d.key_press(second).is_empty());
                assert!(d.key_release(second).is_empty());
                // No clock-based debounce: a real release/repress is another activation.
                assert_eq!(d.key_press(second), vec![(ids[0], Edge::Press)]);
                assert!(d.key_release(first).is_empty());
                assert!(d.key_release(second).is_empty());
            }
        }
        for keys in [[Alt, ShiftRight], [AltGr, ShiftLeft], [Alt, ShiftLeft]] {
            let (mut d, _) = d(&[("RightOption+RightShift", Policy::Toggle)]);
            assert!(d.key_press(keys[0]).is_empty());
            assert!(d.key_press(keys[1]).is_empty());
        }
        for extra in [Alt, ShiftLeft, ControlLeft, MetaRight] {
            let (mut d, _) = d(&[("RightOption+RightShift", Policy::Toggle)]);
            d.key_press(extra);
            assert!(d.key_press(AltGr).is_empty());
            assert!(d.key_press(ShiftRight).is_empty());
        }
    }

    #[test]
    fn right_modifier_chord_reset_and_pruning_allow_a_fresh_activation() {
        let (mut d, ids) = d(&[("RightOption+RightShift", Policy::Toggle)]);
        d.key_press(AltGr);
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
        d.reset_held(); // capture suspension resumes with an empty held set
        assert!(d.key_release(ShiftRight).is_empty());
        assert!(d.key_release(AltGr).is_empty());
        d.key_press(AltGr);
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
        // A release lost behind secure input must not swallow the next press.
        assert_eq!(
            d.prune_released(AltGr, |key| Some(key != ShiftRight)),
            vec![ShiftRight]
        );
        assert_eq!(d.key_press(ShiftRight), vec![(ids[0], Edge::Press)]);
    }

    #[test]
    fn solo_toggle_fires_on_tap_release_only() {
        let (mut d, ids) = d(&[("RightCtrl", Policy::Toggle)]);
        assert!(d.key_press(ControlRight).is_empty());
        assert_eq!(d.key_release(ControlRight), vec![(ids[0], Edge::Press)]);
    }

    #[test]
    fn solo_toggle_is_disarmed_by_a_chord() {
        let (mut d, ids) = d(&[
            ("RightCtrl", Policy::Toggle),
            ("RightCtrl+RightCmd", Policy::Toggle),
        ]);
        assert!(d.key_press(ControlRight).is_empty());
        assert_eq!(d.key_press(MetaRight), vec![(ids[1], Edge::Press)]);
        assert!(d.key_release(MetaRight).is_empty());
        assert!(d.key_release(ControlRight).is_empty()); // no recording toggle
    }

    #[test]
    fn solo_toggle_is_disarmed_by_any_other_key() {
        let (mut d, _) = d(&[("RightCtrl", Policy::Toggle)]);
        d.key_press(ControlRight);
        d.key_press(KeyA);
        d.key_release(KeyA);
        assert!(d.key_release(ControlRight).is_empty());
    }

    #[test]
    fn solo_does_not_arm_when_another_key_is_already_held() {
        let (mut d, _) = d(&[("RightCtrl", Policy::Toggle)]);
        d.key_press(ShiftLeft);
        d.key_press(ControlRight);
        assert!(d.key_release(ControlRight).is_empty());
        d.key_release(ShiftLeft);
    }

    #[test]
    fn modifier_chord_ignores_order_and_fires_once() {
        let (mut d, ids) = d(&[("RightCtrl+RightCmd", Policy::Toggle)]);
        assert!(d.key_press(MetaRight).is_empty());
        assert_eq!(d.key_press(ControlRight), vec![(ids[0], Edge::Press)]);
        assert!(d.key_release(ControlRight).is_empty());
        assert!(d.key_release(MetaRight).is_empty());
    }

    #[test]
    fn side_any_accepts_either_shift_but_right_requires_right() {
        let (mut d, ids) = d(&[
            ("RightCtrl+Shift", Policy::PushToTalk),
            ("RightCtrl+RightOption", Policy::PushToTalk),
        ]);
        d.key_press(ControlRight);
        assert_eq!(d.key_press(ShiftLeft), vec![(ids[0], Edge::Press)]);
        assert_eq!(d.key_release(ShiftLeft), vec![(ids[0], Edge::Release)]);
        d.key_release(ControlRight);

        d.key_press(ControlLeft);
        assert!(d.key_press(AltGr).is_empty()); // LeftCtrl ≠ RightCtrl
        d.key_release(AltGr);
        d.key_release(ControlLeft);

        d.key_press(ControlRight);
        assert_eq!(d.key_press(AltGr), vec![(ids[1], Edge::Press)]);
        // Releasing the OTHER member breaks the chord too.
        assert_eq!(d.key_release(ControlRight), vec![(ids[1], Edge::Release)]);
        assert!(d.key_release(AltGr).is_empty());
    }

    #[test]
    fn solo_ptt_starts_on_press_and_cancels_on_combo() {
        let (mut d, ids) = d(&[
            ("RightCtrl", Policy::PushToTalk),
            ("RightCtrl+RightOption", Policy::PushToTalk),
        ]);
        assert_eq!(d.key_press(ControlRight), vec![(ids[0], Edge::Press)]);
        assert_eq!(
            d.key_press(AltGr),
            vec![(ids[0], Edge::Cancel), (ids[1], Edge::Press)]
        );
        assert_eq!(d.key_release(AltGr), vec![(ids[1], Edge::Release)]);
        assert!(d.key_release(ControlRight).is_empty()); // already cancelled
    }

    #[test]
    fn solo_ptt_plain_hold_releases() {
        let (mut d, ids) = d(&[("RightCtrl", Policy::PushToTalk)]);
        assert_eq!(d.key_press(ControlRight), vec![(ids[0], Edge::Press)]);
        assert_eq!(d.key_release(ControlRight), vec![(ids[0], Edge::Release)]);
    }

    #[test]
    fn key_chord_requires_exact_modifiers() {
        let (mut d, ids) = d(&[("Ctrl+Shift+Space", Policy::Toggle)]);
        d.key_press(ControlLeft);
        d.key_press(ShiftRight);
        assert_eq!(d.key_press(Space), vec![(ids[0], Edge::Press)]);
        d.key_release(Space);
        d.key_press(Alt);
        assert!(d.key_press(Space).is_empty()); // Alt is extra
    }

    #[test]
    fn key_chord_ptt_releases_on_main_key() {
        let (mut d, ids) = d(&[("RightCtrl+Space", Policy::PushToTalk)]);
        d.key_press(ControlRight);
        assert_eq!(d.key_press(Space), vec![(ids[0], Edge::Press)]);
        assert_eq!(d.key_release(Space), vec![(ids[0], Edge::Release)]);
        assert!(d.key_release(ControlRight).is_empty());
    }

    #[test]
    fn os_key_repeat_is_ignored() {
        let (mut d, ids) = d(&[
            ("Ctrl+Shift+Space", Policy::Toggle),
            ("F3", Policy::PushToTalk),
        ]);
        d.key_press(ControlLeft);
        d.key_press(ShiftLeft);
        assert_eq!(d.key_press(Space).len(), 1);
        assert!(d.key_press(Space).is_empty());
        d.key_release(Space);
        d.key_release(ShiftLeft);
        d.key_release(ControlLeft);
        assert_eq!(d.key_press(F3), vec![(ids[1], Edge::Press)]);
        assert!(d.key_press(F3).is_empty());
        assert_eq!(d.key_release(F3), vec![(ids[1], Edge::Release)]);
    }

    #[test]
    fn modifier_mask_is_side_insensitive() {
        let (mut d, _) = d(&[]);
        d.key_press(ControlRight);
        d.key_press(MetaLeft);
        assert_eq!(d.modifier_mask(), 1 | 8);
        d.key_release(ControlRight);
        assert_eq!(d.modifier_mask(), 8);
    }

    #[test]
    fn unregister_and_reset_clear_state() {
        let (mut d, ids) = d(&[("RightCtrl", Policy::PushToTalk)]);
        d.key_press(ControlRight);
        d.unregister(ids[0]);
        assert!(d.key_release(ControlRight).is_empty());
        assert!(d.is_empty());
        d.key_press(ShiftLeft);
        d.reset_held();
        assert_eq!(d.modifier_mask(), 0);
    }

    /// A lost key-up: Cmd went down before the screen locked and its key-up
    /// went to the lock screen, so the RightOption solo never armed again
    /// (`held.len() == 1` could not hold) until Cmd was tapped by chance.
    #[test]
    fn stale_held_key_no_longer_blocks_a_solo_once_pruned() {
        let (mut d, ids) = d(&[("RightOption", Policy::Toggle)]);
        d.key_press(MetaLeft); // its release is never seen

        // Without pruning the solo is dead.
        d.key_press(AltGr);
        assert!(d.key_release(AltGr).is_empty());

        // The OS says Cmd is up: it is dropped and the tap fires again.
        let dropped = d.prune_released(AltGr, |k| Some(k == AltGr));
        assert_eq!(dropped, vec![MetaLeft]);
        d.key_press(AltGr);
        assert_eq!(d.key_release(AltGr), vec![(ids[0], Edge::Press)]);
    }

    #[test]
    fn prune_keeps_keys_really_down_and_keys_the_os_cannot_answer_for() {
        let (mut d, _) = d(&[("RightOption", Policy::Toggle)]);
        d.key_press(ShiftLeft);
        d.key_press(ControlLeft);
        let dropped = d.prune_released(AltGr, |k| match k {
            ShiftLeft => Some(true),
            _ => None,
        });
        assert!(dropped.is_empty());
        assert_eq!(d.modifier_mask(), 1 | 4);
    }

    #[test]
    fn prune_never_drops_the_incoming_key() {
        let (mut d, _) = d(&[("RightOption", Policy::Toggle)]);
        d.key_press(AltGr);
        // OS auto-repeat of a key the HID state already reports up must stay
        // a no-op, not re-arm the solo.
        assert!(d.prune_released(AltGr, |_| Some(false)).is_empty());
    }

    #[test]
    fn sync_modifiers_heals_missed_modifier_press_for_key_chord() {
        let (mut d, ids) = d(&[("Ctrl+Cmd+A", Policy::Toggle)]);
        assert!(d.has_key_chord_for(KeyA));
        assert!(!d.has_key_chord_for(KeyB));

        // Ambiguous None never invents a key.
        d.sync_modifiers(|_| None);
        assert!(d.held_keys().is_empty());

        // Native flags report ControlLeft and MetaLeft down even though their
        // FlagsChanged press events were never delivered.
        d.sync_modifiers(|k| match k {
            ControlLeft | MetaLeft => Some(true),
            _ => Some(false),
        });
        assert_eq!(d.key_press(KeyA), vec![(ids[0], Edge::Press)]);
    }
}
