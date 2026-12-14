// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The global shortcut engine: one rdev hook, every [`Slot`] bound on it,
//! each edge turned into an [`Action`] for the host.
//!
//! Covered here: recording bindings (toggle and push-to-talk, keyboard and
//! mouse), named bindings (Ask, annotation, mode menu), push-to-talk
//! dictation (both edges, never debounced, never consumed; cancel = stop),
//! per-mode shortcuts (duplicates skipped, mouse not consumed), the capture
//! pause, and the session lifecycle ([`ShortcutEngine::apply_all`] on start,
//! [`ShortcutEngine::stop`] on logout).
//!
//! What the host does inside the callbacks (beep, show a bubble, open a
//! panel, switch mode…) is the host's job: it receives an [`Action`] and
//! decides.
//!
//! Threads: the rdev grab thread runs the binding callbacks while holding the
//! hook's tables, and macOS disables an event tap whose callback is slow. So
//! the callbacks only push the action on a channel; `on_action` runs on the
//! engine's own `munrel-shortcuts` thread, in edge order (a push-to-talk
//! release never overtakes its press). `on_action` may call back into the
//! engine; it should still return quickly (hop to the UI thread for UI work).

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use tracing::{info, warn};

use crate::bindings::{validate, Bindings, HotkeyLedger, ModeShortcut, ShortcutError, Slot};
use crate::hotkey::{
    parse_binding, parse_chord, ActivationMode, ChordCallbacks, ChordShape, Debouncer,
    GlobalInputHook, InputBinding, Policy,
};

/// Which assistant conversation a dictation goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DictationTarget {
    Last,
    New,
}

/// What a shortcut asks the host to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Recording key, toggle mode: start if idle, stop if recording.
    /// Debounced.
    RecordToggle,
    /// Recording key, push-to-talk, pressed: start if not already recording.
    RecordStart,
    /// Recording key, push-to-talk, released: stop if recording.
    RecordStop,
    /// Push-to-talk solo held, then another key joined it and a chord fired:
    /// drop the take, do not transcribe it.
    RecordCancel,
    /// Open the mode menu.
    ModeMenu,
    /// Open the Ask card and dictate there.
    Ask,
    /// Toggle a screen annotation.
    Annotation,
    /// Open the region capture (screenshot + spoken comment).
    Snip,
    /// Start or end a spoken conversation.
    Converse,
    /// Dictation push-to-talk pressed.
    DictationStart(DictationTarget),
    /// Dictation push-to-talk released (or cancelled by a chord on top).
    DictationStop(DictationTarget),
    /// A per-mode shortcut: switch to the given mode.
    SwitchMode { mode_id: String, one_shot: bool },
    /// The pause key during a take (`echo.pause_hotkey`): pause / resume.
    Pause,
}

enum Handle {
    Keyboard(String),
    Mouse(String),
}

struct State {
    /// What the host asked for (= the persisted settings), including slots
    /// whose registration failed — the ledger compares against these.
    bindings: Bindings,
    /// What is live on the hook.
    live: HashMap<Slot, Handle>,
    /// [`Slot::Pause`] is wanted live (a take runs).
    pause_armed: bool,
}

type Emit = Arc<dyn Fn(Action) + Send + Sync>;

/// Global shortcuts on the rdev hook. Dropping it stops the hook thread.
pub struct ShortcutEngine {
    hook: Arc<GlobalInputHook>,
    emit: Emit,
    state: Mutex<State>,
    /// Debounce shared by every arming of the recording key, so a rebind does
    /// not reset it.
    record_debouncer: Arc<Debouncer>,
}

impl ShortcutEngine {
    /// Create the hook and register every non-empty binding. Bindings that
    /// fail (invalid, duplicate) are returned; the others are live. The OS
    /// event tap itself starts lazily on the first registration (on macOS
    /// that is when the Accessibility prompt can appear).
    pub fn start(
        bindings: Bindings,
        on_action: impl Fn(Action) + Send + Sync + 'static,
    ) -> (Self, Vec<(Slot, ShortcutError)>) {
        let (tx, rx) = mpsc::channel::<Action>();
        let handler: Arc<dyn Fn(Action) + Send + Sync> = Arc::new(on_action);
        let _ = std::thread::Builder::new()
            .name("munrel-shortcuts".into())
            .spawn(move || {
                for action in rx {
                    handler(action);
                }
            });
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |action: Action| {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(action);
            }
        });
        let engine = Self {
            hook: Arc::new(GlobalInputHook::start()),
            emit,
            state: Mutex::new(State {
                bindings: Bindings {
                    modes: Vec::new(),
                    ..Bindings::default()
                },
                live: HashMap::new(),
                pause_armed: false,
            }),
            record_debouncer: Arc::new(Debouncer::default_interval()),
        };
        let errors = engine.apply_all(bindings);
        (engine, errors)
    }

    /// Replace every binding (startup, after login). Previous bindings are
    /// unregistered first. Returns the slots that could not be bound.
    pub fn apply_all(&self, bindings: Bindings) -> Vec<(Slot, ShortcutError)> {
        let mut state = self.lock();
        for (_, handle) in state.live.drain() {
            self.unregister(handle);
        }
        state.bindings = Bindings {
            modes: Vec::new(),
            ..bindings.clone()
        };
        let mut errors = Vec::new();
        // One shortcut, one owner even for hand-edited stores: a chord already
        // armed by an earlier slot is refused, not double-registered.
        let mut armed = HotkeyLedger::default();
        for (slot, chord) in bindings.entries() {
            if let Slot::Mode(_) = slot {
                continue;
            }
            // Take-scoped: armed by `set_pause_armed`, but it owns its chord.
            if slot == Slot::Pause && !state.pause_armed {
                armed.entries.push((slot.clone(), chord.clone()));
                continue;
            }
            let result = armed
                .assert_free(&chord, &slot)
                .and_then(|()| self.arm(&mut state, &slot, &chord));
            if result.is_ok() {
                armed.entries.push((slot.clone(), chord.clone()));
            }
            if let Err(e) = result {
                warn!(slot = ?slot, error = %e, "shortcut not registered");
                errors.push((slot, e));
            }
        }
        drop(state);
        errors.extend(self.set_modes(bindings.modes));
        errors
    }

    /// Check a candidate without touching anything: grammar + "one shortcut,
    /// one owner". Call before persisting a new chord.
    pub fn check(&self, slot: &Slot, chord: &str) -> Result<(), ShortcutError> {
        validate(slot, chord)?;
        self.lock().bindings.ledger().assert_free(chord, slot)
    }

    /// Bind `slot` to `chord` (`""` unbinds). On failure the previous chord
    /// stays live and the error says why.
    pub fn rebind(&self, slot: &Slot, chord: &str) -> Result<(), ShortcutError> {
        let chord = chord.trim();
        self.check(slot, chord)?;
        let mut state = self.lock();
        if *slot == Slot::Pause && !state.pause_armed {
            // Not live now: only remembered (and owned) until the next take.
            state.bindings.set(slot, chord);
            return Ok(());
        }
        let previous = state.bindings.get(slot).to_string();
        if let Some(handle) = state.live.remove(slot) {
            self.unregister(handle);
        }
        if let Err(e) = self.arm(&mut state, slot, chord) {
            if !previous.is_empty() && self.arm(&mut state, slot, &previous).is_err() {
                warn!(slot = ?slot, "previous shortcut could not be restored");
            }
            return Err(e);
        }
        state.bindings.set(slot, chord);
        info!(slot = ?slot, chord, "shortcut bound");
        Ok(())
    }

    /// Toggle ↔ push-to-talk for the recording key (re-arms it).
    pub fn set_activation_mode(&self, mode: ActivationMode) -> Result<(), ShortcutError> {
        let mut state = self.lock();
        state.bindings.activation_mode = mode;
        let chord = state.bindings.record.clone();
        if let Some(handle) = state.live.remove(&Slot::Record) {
            self.unregister(handle);
        }
        self.arm(&mut state, &Slot::Record, &chord)
    }

    /// Replace the per-mode shortcuts. A chord already held (by a fixed slot
    /// or an earlier mode) is skipped and reported.
    pub fn set_modes(&self, modes: Vec<ModeShortcut>) -> Vec<(Slot, ShortcutError)> {
        let mut state = self.lock();
        let stale: Vec<Slot> = state
            .live
            .keys()
            .filter(|s| matches!(s, Slot::Mode(_)))
            .cloned()
            .collect();
        for slot in stale {
            if let Some(handle) = state.live.remove(&slot) {
                self.unregister(handle);
            }
        }
        state.bindings.modes.clear();
        let mut errors = Vec::new();
        for mode in modes {
            if mode.chord.trim().is_empty() {
                continue;
            }
            let slot = Slot::Mode(mode.mode_id.clone());
            let checked = validate(&slot, &mode.chord)
                .and_then(|()| state.bindings.ledger().assert_free(&mode.chord, &slot));
            let result = checked.and_then(|()| {
                state.bindings.modes.push(mode.clone());
                self.arm(&mut state, &slot, &mode.chord)
            });
            if let Err(e) = result {
                state.bindings.modes.retain(|m| m.mode_id != mode.mode_id);
                errors.push((slot, e));
            }
        }
        errors
    }

    /// A take started (`true`) or ended (`false`): the pause key is live only
    /// in between, so it never steals the key from other apps otherwise.
    pub fn set_pause_armed(&self, armed: bool) -> Result<(), ShortcutError> {
        let mut state = self.lock();
        if state.pause_armed == armed {
            return Ok(());
        }
        state.pause_armed = armed;
        if let Some(handle) = state.live.remove(&Slot::Pause) {
            self.unregister(handle);
        }
        if armed {
            let chord = state.bindings.pause.clone();
            return self.arm(&mut state, &Slot::Pause, &chord);
        }
        Ok(())
    }

    /// Unregister everything (logout / session end). The hook thread stays up;
    /// [`ShortcutEngine::apply_all`] re-arms.
    pub fn stop(&self) {
        let mut state = self.lock();
        for (_, handle) in state.live.drain() {
            self.unregister(handle);
        }
        info!("all global shortcuts unregistered");
    }

    /// A shortcut field is capturing: let every key through untouched so an
    /// already-bound key can be typed. Always pair with `false`.
    pub fn set_capture_paused(&self, paused: bool) {
        self.hook.set_paused(paused);
    }

    /// The bindings as last requested (persisted view).
    pub fn bindings(&self) -> Bindings {
        self.lock().bindings.clone()
    }

    /// Slots currently live on the hook.
    pub fn is_live(&self, slot: &Slot) -> bool {
        self.lock().live.contains_key(slot)
    }

    /// The OS event tap is known to be down (no Accessibility grant, or macOS
    /// killed it). Show "shortcuts inactive" and offer [`ShortcutEngine::rearm`].
    pub fn is_hook_down(&self) -> bool {
        self.hook.is_hook_down()
    }

    /// Retry the event tap (after the user granted Accessibility).
    pub fn rearm(&self) -> bool {
        self.hook.rearm()
    }

    /// Called when the tap cannot be created. Runs on the grab thread.
    pub fn on_hook_failure(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.hook.set_failure_callback(callback);
    }

    // ── internals ──

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn unregister(&self, handle: Handle) {
        match handle {
            Handle::Keyboard(id) => self.hook.unregister_keyboard(&id),
            Handle::Mouse(id) => self.hook.unregister_mouse(&id),
        }
    }

    /// Register `chord` for `slot` and record its handle. Empty = nothing.
    fn arm(&self, state: &mut State, slot: &Slot, chord: &str) -> Result<(), ShortcutError> {
        let chord = chord.trim();
        if chord.is_empty() {
            return Ok(());
        }
        let binding = parse_binding(chord)
            .map_err(|e| ShortcutError::Invalid(format!("Invalid binding '{chord}': {e}")))?;
        let handle = match slot {
            Slot::Record => self.arm_record(binding, state.bindings.activation_mode)?,
            Slot::DictationLast => self.arm_ptt(binding, DictationTarget::Last)?,
            Slot::DictationNew => self.arm_ptt(binding, DictationTarget::New)?,
            Slot::ModeMenu => self.arm_press(binding, Action::ModeMenu, true)?,
            Slot::Ask => self.arm_press(binding, Action::Ask, true)?,
            Slot::Annotation => self.arm_press(binding, Action::Annotation, true)?,
            Slot::Snip => self.arm_press(binding, Action::Snip, true)?,
            Slot::Converse => self.arm_press(binding, Action::Converse, true)?,
            Slot::Pause => self.arm_press(binding, Action::Pause, true)?,
            Slot::Mode(id) => {
                let one_shot = state
                    .bindings
                    .modes
                    .iter()
                    .any(|m| &m.mode_id == id && m.one_shot);
                // Mode mouse buttons are additive: they are not consumed.
                self.arm_press(
                    binding,
                    Action::SwitchMode {
                        mode_id: id.clone(),
                        one_shot,
                    },
                    false,
                )?
            }
        };
        state.live.insert(slot.clone(), handle);
        Ok(())
    }

    fn fire(&self, action: Action) -> Box<dyn Fn() + Send + 'static> {
        let emit = self.emit.clone();
        Box::new(move || emit(action.clone()))
    }

    fn debounced(
        &self,
        debouncer: Arc<Debouncer>,
        action: Action,
    ) -> Box<dyn Fn() + Send + 'static> {
        let emit = self.emit.clone();
        Box::new(move || {
            if debouncer.should_fire() {
                emit(action.clone());
            }
        })
    }

    fn arm_record(
        &self,
        binding: InputBinding,
        mode: ActivationMode,
    ) -> Result<Handle, ShortcutError> {
        let ptt = mode == ActivationMode::PushToTalk;
        let press = if ptt {
            Action::RecordStart
        } else {
            Action::RecordToggle
        };
        let on_press = self.debounced(self.record_debouncer.clone(), press);
        match binding {
            InputBinding::Keyboard(s) => {
                let spec = parse_chord(&s).map_err(|e| {
                    ShortcutError::Invalid(format!("Invalid hotkey format '{s}': {e}"))
                })?;
                let (policy, on_release, on_cancel) = if ptt {
                    (
                        Policy::PushToTalk,
                        Some(self.fire(Action::RecordStop)),
                        Some(self.fire(Action::RecordCancel)),
                    )
                } else {
                    (Policy::Toggle, None, None)
                };
                let id = self.hook.register_chord(
                    spec,
                    policy,
                    ChordCallbacks {
                        on_press,
                        on_release,
                        on_cancel,
                    },
                    true,
                );
                Ok(Handle::Keyboard(id))
            }
            InputBinding::Mouse { button, modifiers } => {
                let on_release = ptt.then(|| self.fire(Action::RecordStop));
                let id = self
                    .hook
                    .register_mouse(button, &modifiers, on_press, on_release, true);
                Ok(Handle::Mouse(id))
            }
        }
    }

    fn arm_ptt(
        &self,
        binding: InputBinding,
        target: DictationTarget,
    ) -> Result<Handle, ShortcutError> {
        let InputBinding::Keyboard(s) = binding else {
            return Err(ShortcutError::Invalid(
                "push-to-talk needs a key, not a mouse button".into(),
            ));
        };
        let spec = parse_chord(&s)
            .map_err(|e| ShortcutError::Invalid(format!("Invalid push-to-talk key '{s}': {e}")))?;
        let id = self.hook.register_chord(
            spec,
            Policy::PushToTalk,
            ChordCallbacks {
                on_press: self.fire(Action::DictationStart(target)),
                on_release: Some(self.fire(Action::DictationStop(target))),
                on_cancel: Some(self.fire(Action::DictationStop(target))),
            },
            // Never consume: a right-hand modifier used to dictate keeps
            // working as a modifier everywhere else.
            false,
        );
        Ok(Handle::Keyboard(id))
    }

    fn arm_press(
        &self,
        binding: InputBinding,
        action: Action,
        consume_mouse: bool,
    ) -> Result<Handle, ShortcutError> {
        let debouncer = Arc::new(Debouncer::default_interval());
        match binding {
            InputBinding::Keyboard(s) => {
                let spec = parse_chord(&s).map_err(|e| {
                    ShortcutError::Invalid(format!("Invalid hotkey format '{s}': {e}"))
                })?;
                // Modifier-only chords already have edge arbitration: a real
                // release/re-press must fire even inside the debounce window.
                let on_press = if spec.shape == ChordShape::ModifierChord {
                    self.fire(action)
                } else {
                    self.debounced(debouncer, action)
                };
                let id = self.hook.register_chord(
                    spec,
                    Policy::Toggle,
                    ChordCallbacks {
                        on_press,
                        on_release: None,
                        on_cancel: None,
                    },
                    true,
                );
                Ok(Handle::Keyboard(id))
            }
            InputBinding::Mouse { button, modifiers } => {
                let on_press = self.debounced(debouncer, action);
                let id =
                    self.hook
                        .register_mouse(button, &modifiers, on_press, None, consume_mouse);
                Ok(Handle::Mouse(id))
            }
        }
    }
}

impl Drop for ShortcutEngine {
    fn drop(&mut self) {
        self.stop();
        self.hook.stop();
    }
}

/// macOS: is this process trusted for Accessibility (needed by the event
/// tap)? `true` elsewhere. Lets the host explain a [`ShortcutEngine::is_hook_down`].
pub fn accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> u8;
        }
        // SAFETY: no arguments, no preconditions; returns a C Boolean.
        unsafe { AXIsProcessTrusted() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    // `GlobalInputHook::spawn_grab` is a no-op under cfg(test): these tests
    // exercise registration bookkeeping, never the OS tap.

    fn engine(
        b: Bindings,
    ) -> (
        ShortcutEngine,
        Vec<(Slot, ShortcutError)>,
        mpsc::Receiver<Action>,
    ) {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let (e, errs) = ShortcutEngine::start(b, move |a| {
            let _ = tx.lock().unwrap().send(a);
        });
        (e, errs, rx)
    }

    #[test]
    fn defaults_all_register() {
        let (e, errs, _rx) = engine(Bindings::default());
        assert!(errs.is_empty(), "{errs:?}");
        for slot in [
            Slot::Record,
            Slot::ModeMenu,
            Slot::Ask,
            Slot::DictationLast,
            Slot::DictationNew,
        ] {
            assert!(e.is_live(&slot), "{slot:?}");
        }
        assert!(!e.is_live(&Slot::Annotation), "empty default stays unbound");
    }

    #[test]
    fn rebind_refuses_a_taken_chord_and_keeps_the_old_one() {
        let (e, _, _rx) = engine(Bindings::default());
        let err = e.rebind(&Slot::Ask, "RightCtrl").unwrap_err();
        assert!(
            matches!(
                err,
                ShortcutError::Taken {
                    holder: Slot::Record,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(e.bindings().ask, "Ctrl+Shift+A");
        assert!(e.is_live(&Slot::Ask));
    }

    #[test]
    fn rebind_and_unbind() {
        let (e, _, _rx) = engine(Bindings::default());
        e.rebind(&Slot::Annotation, "Ctrl+Alt+N").unwrap();
        assert!(e.is_live(&Slot::Annotation));
        e.rebind(&Slot::Annotation, "").unwrap();
        assert!(!e.is_live(&Slot::Annotation));
        assert_eq!(e.bindings().annotation, "");
        assert!(e.rebind(&Slot::Record, "Ctrl").is_err());
        assert_eq!(e.bindings().record, "RightCtrl");
    }

    #[test]
    fn duplicate_mode_shortcuts_are_skipped() {
        let (e, _, _rx) = engine(Bindings::default());
        let errs = e.set_modes(vec![
            ModeShortcut {
                mode_id: "a".into(),
                chord: "Ctrl+Alt+K".into(),
                one_shot: false,
            },
            ModeShortcut {
                mode_id: "b".into(),
                chord: "ctrl+alt+k".into(),
                one_shot: true,
            },
            ModeShortcut {
                mode_id: "c".into(),
                chord: "Ctrl+Shift+A".into(),
                one_shot: false,
            },
        ]);
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(e.is_live(&Slot::Mode("a".into())));
        assert!(!e.is_live(&Slot::Mode("b".into())));
        assert_eq!(e.bindings().modes.len(), 1);
    }

    #[test]
    fn pause_is_live_only_during_a_take() {
        let (e, errs, _rx) = engine(Bindings::default());
        assert!(errs.is_empty(), "{errs:?}");
        assert!(!e.is_live(&Slot::Pause));
        // Owned even while not live: another slot cannot take it.
        assert!(matches!(
            e.rebind(&Slot::Ask, "Pause"),
            Err(ShortcutError::Taken {
                holder: Slot::Pause,
                ..
            })
        ));
        e.set_pause_armed(true).unwrap();
        assert!(e.is_live(&Slot::Pause));
        e.rebind(&Slot::Pause, "Ctrl+Alt+P").unwrap();
        assert!(e.is_live(&Slot::Pause));
        e.set_pause_armed(false).unwrap();
        assert!(!e.is_live(&Slot::Pause));
        e.rebind(&Slot::Pause, "Ctrl+Alt+O").unwrap();
        assert!(!e.is_live(&Slot::Pause));
        assert_eq!(e.bindings().pause, "Ctrl+Alt+O");
    }

    #[test]
    fn stop_unregisters_and_apply_all_rearms() {
        let (e, _, _rx) = engine(Bindings::default());
        e.stop();
        assert!(!e.is_live(&Slot::Record));
        assert!(e.apply_all(Bindings::default()).is_empty());
        assert!(e.is_live(&Slot::Record));
    }

    #[test]
    fn actions_reach_the_handler_in_order() {
        let (e, _, rx) = engine(Bindings::default());
        (e.emit)(Action::RecordStart);
        (e.emit)(Action::RecordStop);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Action::RecordStart
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Action::RecordStop
        );
    }
}
