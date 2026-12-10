// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Unified global input hook using `rdev::grab`.
//!
//! Runs a single `rdev::grab` thread that handles both keyboard and mouse events.
//! This avoids conflicts from having multiple rdev listeners active simultaneously.
//!
//! # Architecture
//!
//! - **Single grab thread**: `rdev::grab` is called once, handling all input events.
//! - **Keyboard bindings**: fed to a [`ChordDispatcher`], which owns the held-key
//!   state and decides which binding fires on which edge (tap arbitration,
//!   side-aware modifiers, push-to-talk cancel). This module only runs the
//!   callbacks it hands back.
//! - **Mouse bindings**: matched against button + the dispatcher's modifier mask.
//! - **Event consumption**: returns `None` to consume matched events.
//! - **Pause**: while paused (a `HotkeyInput` is capturing), every event passes
//!   through untouched — so a key that is already bound can be recorded again.

use super::chord::{ChordShape, ChordSpec, ModifierReq, Side};
use super::chord_dispatch::{BindingId, ChordDispatcher, Edge, Policy};
use super::types::{Modifier, MouseButton};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

/// Delay before the single automatic re-arm that follows a failed grab.
///
/// The usual failure is timing: on macOS the tap is created before the
/// Accessibility grant has landed, and the user is sent to System Settings by
/// the system prompt. Long enough to cover that round trip, short enough that
/// a truly unauthorized process notices nothing.
const GRAB_RETRY_DELAY: Duration = Duration::from_secs(5);

// ─── Modifier bits (mouse bindings) ─────────────────────────────────────────

const MOD_CTRL: u8 = 1 << 0;
const MOD_ALT: u8 = 1 << 1;
const MOD_SHIFT: u8 = 1 << 2;
const MOD_META: u8 = 1 << 3;

// ─── Keyboard binding types ─────────────────────────────────────────────────

/// What a keyboard binding does on each edge the dispatcher reports.
pub struct ChordCallbacks {
    pub on_press: Box<dyn Fn() + Send + 'static>,
    pub on_release: Option<Box<dyn Fn() + Send + 'static>>,
    /// Push-to-talk only: the held solo key became part of a chord, so the
    /// capture it started must be dropped rather than finished.
    pub on_cancel: Option<Box<dyn Fn() + Send + 'static>>,
}

struct KeyboardEntry {
    id: String,
    callbacks: ChordCallbacks,
    consume_event: bool,
}

#[derive(Default)]
struct KeyboardTable {
    dispatcher: ChordDispatcher,
    entries: HashMap<BindingId, KeyboardEntry>,
    /// Physical keys whose key-down was consumed by our hook (so OS async key
    /// state never marked them down), with the time of press so a missed
    /// release cannot permanently block solo hotkeys.
    consumed_down: HashMap<rdev::Key, std::time::Instant>,
}

// ─── Mouse binding types ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MouseBindingKey {
    button: MouseButton,
    modifier_mask: u8,
}

impl MouseBindingKey {
    fn new(button: MouseButton, modifiers: &[Modifier]) -> Self {
        let mut mask = 0u8;
        for m in modifiers {
            mask |= modifier_to_bit(m);
        }
        Self {
            button,
            modifier_mask: mask,
        }
    }
}

struct MouseBindingEntry {
    id: String,
    on_press: Box<dyn Fn() + Send + 'static>,
    on_release: Option<Box<dyn Fn() + Send + 'static>>,
    consume_event: bool,
}

// ─── Unified input hook ─────────────────────────────────────────────────────

/// Global input hook that handles both keyboard and mouse events.
///
/// Uses a single `rdev::grab` thread to capture all input events globally.
/// This prevents conflicts and allows event consumption.
/// Where the hook keeps the callback it runs when the grab thread fails.
type FailureCallbackSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

pub struct GlobalInputHook {
    keyboard: Arc<Mutex<KeyboardTable>>,
    mouse_bindings: Arc<Mutex<HashMap<MouseBindingKey, Vec<MouseBindingEntry>>>>,
    running: Arc<AtomicBool>,
    /// See [`GlobalInputHook::set_paused`].
    paused: Arc<AtomicBool>,
    next_id: Arc<Mutex<u64>>,
    /// Set the first time `ensure_grab_started` runs. Calling
    /// `rdev::grab` on macOS triggers a system-wide Accessibility
    /// permission prompt — even when the call is going to fail. We
    /// defer that prompt until the app actually has a binding to
    /// listen for, which only happens after the user has logged in
    /// and onboarding has wired up its first hotkey.
    grab_started: Arc<AtomicBool>,
    /// `true` while no OS event tap is believed to be live. See
    /// [`GlobalInputHook::is_hook_down`].
    hook_down: Arc<AtomicBool>,
    /// Latches the single delayed re-arm so a permanent failure can never
    /// become a retry loop.
    delayed_retry_used: Arc<AtomicBool>,
    /// Host callback invoked from the grab thread when the tap cannot be
    /// created. See [`GlobalInputHook::set_failure_callback`].
    failure_callback: FailureCallbackSlot,
}

impl GlobalInputHook {
    /// Construct a new hook. The internal `rdev::grab` thread does NOT
    /// run yet — see `ensure_grab_started`. The name `start` is kept for API
    /// stability; "start" here means "make the hook ready", not "spawn the
    /// OS-level event tap".
    pub fn start() -> Self {
        Self {
            keyboard: Arc::new(Mutex::new(KeyboardTable::default())),
            mouse_bindings: Arc::new(Mutex::new(HashMap::new())),
            running: Arc::new(AtomicBool::new(true)),
            paused: Arc::new(AtomicBool::new(false)),
            next_id: Arc::new(Mutex::new(1u64)),
            grab_started: Arc::new(AtomicBool::new(false)),
            hook_down: Arc::new(AtomicBool::new(false)),
            delayed_retry_used: Arc::new(AtomicBool::new(false)),
            failure_callback: Arc::new(Mutex::new(None)),
        }
    }

    /// Stop evaluating bindings (`true`) or resume (`false`). While paused the
    /// grab callback passes every event through, so a `HotkeyInput` can record
    /// a key that is already bound without firing it. Resuming forgets the
    /// held-key state: keys released during the pause were never seen.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if !paused {
            if let Ok(mut table) = self.keyboard.lock() {
                table.dispatcher.reset_held();
                table.consumed_down.clear();
            }
        }
        info!(paused, "GlobalInputHook pause state changed");
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Is the OS-level event tap known to be down?
    ///
    /// Set when the grab thread exits without a requested [`GlobalInputHook::stop`],
    /// and cleared when a fresh grab thread is spawned — a tap that never comes
    /// up re-sets it within milliseconds. Hosts read this to stop reporting
    /// "armed" (and to offer a re-arm) while no event can reach them.
    pub fn is_hook_down(&self) -> bool {
        self.hook_down.load(Ordering::SeqCst)
    }

    /// Register what to call when the tap cannot be created.
    ///
    /// `rdev::grab` reports the failure as a bare `EventTapError` — on macOS
    /// that is `CGEventTapCreate` returning NULL, which a missing Accessibility
    /// grant also produces. This crate stays free of permission and UI
    /// concerns: the host decides what a user-visible signal is. Replaces any previous
    /// callback; never called on the success path.
    pub fn set_failure_callback(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut slot) = self.failure_callback.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    /// Force a fresh grab attempt when the hook is down. Returns whether a
    /// thread was started — a host calls this after the user grants the
    /// permission, to heal hotkeys without an app restart. No-op while the
    /// hook is armed or was stopped.
    pub fn rearm(&self) -> bool {
        if !self.is_hook_down() || !self.running.load(Ordering::Relaxed) {
            return false;
        }
        self.spawn_grab()
    }

    /// Spawn the `rdev::grab` thread on first invocation. Idempotent:
    /// subsequent calls are no-ops. Called from
    /// `register_keyboard` / `register_mouse` so the OS-level event
    /// tap is created only when the app actually has at least one
    /// binding to listen for. On macOS this delays the Accessibility
    /// prompt until after the user has logged in and clicked through
    /// the onboarding permissions step.
    fn ensure_grab_started(&self) {
        let _ = self.spawn_grab();
    }

    /// Spawn a fresh grab thread unless one is already armed.
    ///
    /// Returns whether a thread was started. A failed grab clears `grab_started`
    /// from the thread that failed, so the next registration — or the delayed
    /// re-arm — reaches this again instead of trusting a dead hook.
    fn spawn_grab(&self) -> bool {
        if self.grab_started.swap(true, Ordering::SeqCst) {
            return false;
        }
        // Unit tests exercise the tables, never the OS event tap.
        if cfg!(test) {
            return false;
        }
        // A spawned thread is the only "armed" evidence available:
        // `rdev::grab` blocks for as long as the tap is live, so there is no
        // return value to inspect. The thread re-sets both flags within
        // milliseconds when the tap never comes up.
        self.hook_down.store(false, Ordering::SeqCst);
        spawn_grab_thread(self.handles());
        true
    }

    /// The state a grab thread needs, cloned out of the hook: the thread cannot
    /// borrow `self`, and the delayed re-arm reaches the same state from a
    /// thread of its own.
    fn handles(&self) -> GrabHandles {
        GrabHandles {
            keyboard: self.keyboard.clone(),
            mouse_bindings: self.mouse_bindings.clone(),
            running: self.running.clone(),
            paused: self.paused.clone(),
            grab_started: self.grab_started.clone(),
            hook_down: self.hook_down.clone(),
            delayed_retry_used: self.delayed_retry_used.clone(),
            failure_callback: self.failure_callback.clone(),
        }
    }

    // ─── Keyboard bindings ────────────────────────────────────────────────

    /// Register a keyboard chord. Returns an opaque id for `unregister_keyboard`.
    ///
    /// `consume_event` only ever swallows a PHYSICAL key-down. A solo Toggle
    /// reports its `Press` edge on the key-UP (that is the tap), so consuming
    /// that release would leave the OS believing the key is still down.
    pub fn register_chord(
        &self,
        spec: ChordSpec,
        policy: Policy,
        callbacks: ChordCallbacks,
        consume_event: bool,
    ) -> String {
        self.ensure_grab_started();
        let id = {
            let mut counter = self.next_id.lock().unwrap();
            let id = format!("kb-binding-{}", *counter);
            *counter += 1;
            id
        };

        let mut table = self.keyboard.lock().unwrap();
        let binding_id = table.dispatcher.register(spec, policy);
        table.entries.insert(
            binding_id,
            KeyboardEntry {
                id: id.clone(),
                callbacks,
                consume_event,
            },
        );
        info!("Registered keyboard binding: {}", id);
        id
    }

    /// Register a keyboard binding from a main key plus generic modifiers —
    /// the pre-chord API, kept for callers that have not moved to
    /// [`register_chord`]. `on_release` present ⇒ push-to-talk policy.
    pub fn register_keyboard(
        &self,
        key: rdev::Key,
        modifiers: &[Modifier],
        on_press: impl Fn() + Send + 'static,
        on_release: Option<Box<dyn Fn() + Send + 'static>>,
        consume_event: bool,
    ) -> String {
        let policy = if on_release.is_some() {
            Policy::PushToTalk
        } else {
            Policy::Toggle
        };
        let spec = ChordSpec {
            modifiers: modifiers
                .iter()
                .map(|m| ModifierReq {
                    modifier: *m,
                    side: Side::Any,
                })
                .collect(),
            main_key: Some(key),
            shape: ChordShape::KeyChord,
        };
        self.register_chord(
            spec,
            policy,
            ChordCallbacks {
                on_press: Box::new(on_press),
                on_release,
                on_cancel: None,
            },
            consume_event,
        )
    }

    /// Unregister a keyboard binding by ID.
    pub fn unregister_keyboard(&self, id: &str) {
        let mut table = self.keyboard.lock().unwrap();
        let found: Option<BindingId> = table
            .entries
            .iter()
            .find(|(_, e)| e.id == id)
            .map(|(bid, _)| *bid);
        if let Some(bid) = found {
            table.entries.remove(&bid);
            table.dispatcher.unregister(bid);
        }
        info!("Unregistered keyboard binding: {}", id);
    }

    // ─── Mouse bindings ───────────────────────────────────────────────────

    /// Register a mouse binding.
    pub fn register_mouse(
        &self,
        button: MouseButton,
        modifiers: &[Modifier],
        on_press: impl Fn() + Send + 'static,
        on_release: Option<Box<dyn Fn() + Send + 'static>>,
        consume_event: bool,
    ) -> String {
        self.ensure_grab_started();
        let binding_key = MouseBindingKey::new(button, modifiers);
        let id = {
            let mut counter = self.next_id.lock().unwrap();
            let id = format!("ms-binding-{}", *counter);
            *counter += 1;
            id
        };

        let entry = MouseBindingEntry {
            id: id.clone(),
            on_press: Box::new(on_press),
            on_release,
            consume_event,
        };

        let mut map = self.mouse_bindings.lock().unwrap();
        map.entry(binding_key).or_default().push(entry);
        #[cfg(target_os = "windows")]
        rdev::win_set_mouse_capture(true);
        info!("Registered mouse binding: {}", id);
        id
    }

    /// Unregister a mouse binding by ID.
    pub fn unregister_mouse(&self, id: &str) {
        let mut map = self.mouse_bindings.lock().unwrap();
        for entries in map.values_mut() {
            entries.retain(|e| e.id != id);
        }
        map.retain(|_, entries| !entries.is_empty());
        #[cfg(target_os = "windows")]
        rdev::win_set_mouse_capture(!map.is_empty());
        info!("Unregistered mouse binding: {}", id);
    }

    // ─── Lifecycle ─────────────────────────────────────────────────────────

    /// Stop the hook thread.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        rdev::win_stop_grab();
        info!("GlobalInputHook stop requested");
    }

    /// Check if any bindings exist.
    pub fn has_bindings(&self) -> bool {
        let kb = self.keyboard.lock().unwrap();
        let ms = self.mouse_bindings.lock().unwrap();
        !kb.entries.is_empty() || !ms.is_empty()
    }
}

impl Drop for GlobalInputHook {
    fn drop(&mut self) {
        // Diagnostic: this Drop kills the rdev grab thread. If it fires
        // while bindings still exist, the global hotkey listener will
        // silently stop responding. The backtrace identifies which
        // owner released the last Arc (commonly: an owner that `.take()`s
        // an `Option` holding the hook, or replaces it by assignment).
        let kb_count = self.keyboard.lock().map(|t| t.entries.len()).unwrap_or(0);
        let ms_count = self.mouse_bindings.lock().map(|m| m.len()).unwrap_or(0);
        let was_running = self.running.load(Ordering::Relaxed);
        let grab_started = self.grab_started.load(Ordering::Relaxed);
        let hook_down = self.hook_down.load(Ordering::Relaxed);

        tracing::warn!(
            target: "hotkey.lifecycle",
            kb_groups = kb_count,
            mouse_groups = ms_count,
            was_running,
            grab_started,
            hook_down,
            backtrace = ?std::backtrace::Backtrace::force_capture(),
            "GlobalInputHook DROPPING — grab thread will exit; hotkeys go dark unless a fresh hook is registered"
        );
        self.stop();
    }
}

// ─── Grab thread ────────────────────────────────────────────────────────────

/// Everything the grab thread (and its delayed re-arm) needs, without a borrow
/// of the hook.
#[derive(Clone)]
struct GrabHandles {
    keyboard: Arc<Mutex<KeyboardTable>>,
    mouse_bindings: Arc<Mutex<HashMap<MouseBindingKey, Vec<MouseBindingEntry>>>>,
    running: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    grab_started: Arc<AtomicBool>,
    hook_down: Arc<AtomicBool>,
    delayed_retry_used: Arc<AtomicBool>,
    failure_callback: FailureCallbackSlot,
}

/// Run the single `rdev::grab` loop until it returns.
///
/// `rdev::grab` returns only when the tap is gone: an `Err` means
/// `CGEventTapCreate` never produced one (on macOS: no Accessibility trust),
/// an `Ok` means the run loop was stopped. Either way this thread is finished
/// the moment it returns here, so it must leave the shared flags telling the
/// truth about that.
fn spawn_grab_thread(handles: GrabHandles) {
    let keyboard = handles.keyboard.clone();
    let ms_bindings = handles.mouse_bindings.clone();
    let running_clone = handles.running.clone();
    let paused = handles.paused.clone();

    // Extra clones for the post-grab diagnostic log — the originals
    // get moved into the rdev callback closure.
    let kb_for_log = handles.keyboard.clone();
    let ms_for_log = handles.mouse_bindings.clone();
    let running_for_log = handles.running.clone();
    let grab_started_for_log = handles.grab_started.clone();
    let hook_down_for_log = handles.hook_down.clone();
    let failure_callback = handles.failure_callback.clone();

    std::thread::Builder::new()
        .name("munrel-global-input-hook".to_string())
        .spawn(move || {
            info!("GlobalInputHook thread started (on first binding)");

            let callback = move |event: rdev::Event| -> Option<rdev::Event> {
                if !running_clone.load(Ordering::Relaxed) || paused.load(Ordering::SeqCst) {
                    return Some(event);
                }

                let mut consume = false;

                match &event.event_type {
                    rdev::EventType::KeyPress(key) => {
                        if let Ok(mut table) = keyboard.lock() {
                            reset_held_if_tap_was_reenabled(&mut table);
                            prune_keys_released_behind_the_tap(&mut table, *key);
                            #[cfg(target_os = "macos")]
                            if super::chord::modifier_of_key(key).is_none() {
                                table.dispatcher.sync_modifiers(rdev::event_modifier_state);
                            }
                            let fired = table.dispatcher.key_press(*key);
                            if fired.is_empty()
                                && table.dispatcher.has_key_chord_for(*key)
                                && table.dispatcher.modifier_mask() != 0
                            {
                                info!(
                                    key = ?key,
                                    held = ?table.dispatcher.held_keys(),
                                    "KeyChord main key pressed but modifiers did not match"
                                );
                            }
                            let swallowed = run_keyboard_edges(&table, &fired, true);
                            // Windows Raw Input observes keys without suppressing them,
                            // so OS async key state always reflects the press.
                            #[cfg(not(target_os = "windows"))]
                            if swallowed {
                                table.consumed_down.insert(*key, std::time::Instant::now());
                            }
                            consume |= swallowed;
                        }
                    }
                    rdev::EventType::KeyRelease(key) => {
                        if let Ok(mut table) = keyboard.lock() {
                            reset_held_if_tap_was_reenabled(&mut table);
                            table.consumed_down.remove(key);
                            let fired = table.dispatcher.key_release(*key);
                            consume |= run_keyboard_edges(&table, &fired, false);
                        }
                    }

                    // ── Mouse buttons ──
                    rdev::EventType::ButtonPress(btn) => {
                        if let Some(mouse_btn) = rdev_button_to_mouse_button(btn) {
                            let current_mods = keyboard
                                .lock()
                                .map(|t| t.dispatcher.modifier_mask())
                                .unwrap_or(0);
                            let binding_key = MouseBindingKey {
                                button: mouse_btn,
                                modifier_mask: current_mods,
                            };

                            if let Ok(map) = ms_bindings.lock() {
                                if let Some(entries) = map.get(&binding_key) {
                                    for entry in entries {
                                        debug!("Mouse binding fired (press)");
                                        (entry.on_press)();
                                        if entry.consume_event {
                                            consume = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    rdev::EventType::ButtonRelease(btn) => {
                        if let Some(mouse_btn) = rdev_button_to_mouse_button(btn) {
                            let current_mods = keyboard
                                .lock()
                                .map(|t| t.dispatcher.modifier_mask())
                                .unwrap_or(0);
                            let binding_key = MouseBindingKey {
                                button: mouse_btn,
                                modifier_mask: current_mods,
                            };

                            if let Ok(map) = ms_bindings.lock() {
                                if let Some(entries) = map.get(&binding_key) {
                                    for entry in entries {
                                        if let Some(ref on_release) = entry.on_release {
                                            debug!("Mouse binding fired (release)");
                                            (on_release)();
                                            if entry.consume_event {
                                                consume = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Ignore mouse move and wheel.
                    _ => {}
                }

                if consume {
                    None // Consume the event
                } else {
                    Some(event) // Pass through
                }
            };

            let watchdog_alive = Arc::new(AtomicBool::new(true));
            spawn_tap_watchdog(watchdog_alive.clone());
            let grab_result = rdev::grab(callback);
            watchdog_alive.store(false, Ordering::SeqCst);

            match grab_result {
                Ok(()) => info!("GlobalInputHook grab completed"),
                Err(e) => {
                    warn!(
                        target: "hotkey.lifecycle",
                        error = ?e,
                        "rdev grab error — the OS event tap never came up; global hotkeys cannot fire until a grab succeeds"
                    );
                    // "Declared armed but dead" is the bug this whole section
                    // exists to prevent: drop the flag so the next registration
                    // spawns a fresh thread, and say so through `is_hook_down`.
                    hook_down_for_log.store(true, Ordering::SeqCst);
                    grab_started_for_log.store(false, Ordering::SeqCst);
                    // Clone out of the slot — the guard drops when the closure
                    // returns — so the host callback runs unlocked.
                    let notify = failure_callback
                        .lock()
                        .ok()
                        .and_then(|slot| slot.as_ref().cloned());
                    if let Some(notify) = notify {
                        notify();
                    }
                    maybe_spawn_delayed_retry(&handles);
                }
            }

            // Logged at warn so it lands in default log filters: a thread
            // exit while bindings still exist is the signature of silently
            // dead hotkeys.
            let kb_left = kb_for_log.lock().map(|t| t.entries.len()).unwrap_or(0);
            let ms_left = ms_for_log.lock().map(|m| m.len()).unwrap_or(0);
            // `running` is the STOP flag, not a health report: printing it as
            // `running=true` next to five live bindings read as "all is well"
            // while nothing could fire. Report the stop intent and the actual
            // hook state instead.
            let stop_requested = !running_for_log.load(Ordering::Relaxed);
            if !stop_requested {
                hook_down_for_log.store(true, Ordering::SeqCst);
            }
            warn!(
                target: "hotkey.lifecycle",
                kb_groups_remaining = kb_left,
                mouse_groups_remaining = ms_left,
                stop_requested,
                hook_down = hook_down_for_log.load(Ordering::SeqCst),
                grab_armed = grab_started_for_log.load(Ordering::SeqCst),
                "GlobalInputHook thread exited — no more global input events will fire from this hook"
            );
        })
        .expect("Failed to spawn global input hook thread");
}

/// One automatic re-arm per hook after a failed grab.
///
/// The common failure is timing rather than a dead end — macOS creates the tap
/// before the Accessibility grant has landed. A single delayed retry covers
/// that without ever becoming a retry loop: a second failure leaves recovery to
/// the next registration ([`GlobalInputHook::rearm`] or `register_chord`), which
/// costs the user one interaction instead of an app restart.
fn maybe_spawn_delayed_retry(handles: &GrabHandles) {
    if handles.delayed_retry_used.swap(true, Ordering::SeqCst) {
        return;
    }
    let retry = handles.clone();
    let spawned = std::thread::Builder::new()
        .name("munrel-global-input-hook-retry".to_string())
        .spawn(move || {
            std::thread::sleep(GRAB_RETRY_DELAY);
            if !retry.running.load(Ordering::Relaxed) {
                return; // stopped while waiting
            }
            // A registration may have re-armed it meanwhile: never put two
            // taps up for one hook.
            if retry.grab_started.swap(true, Ordering::SeqCst) {
                return;
            }
            info!(
                target: "hotkey.lifecycle",
                "Retrying the global input hook grab once after a failed tap"
            );
            retry.hook_down.store(false, Ordering::SeqCst);
            spawn_grab_thread(retry);
        });
    if let Err(e) = spawned {
        warn!(
            target: "hotkey.lifecycle",
            error = %e,
            "Could not spawn the global input hook retry thread"
        );
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Run the callbacks for the edges the dispatcher reported; returns whether
/// the OS event should be consumed.
///
/// `is_press` is the PHYSICAL event, not the logical edge. A solo Toggle's
/// `Press` edge is delivered on the key-up (the tap), and consuming that
/// release would leave the OS believing the key is still held — so only a
/// physical key-down may ever be swallowed.
fn run_keyboard_edges(table: &KeyboardTable, fired: &[(BindingId, Edge)], is_press: bool) -> bool {
    let mut consume = false;
    for (binding_id, edge) in fired {
        let Some(entry) = table.entries.get(binding_id) else {
            continue;
        };
        match edge {
            Edge::Press => {
                info!(binding_id = %entry.id, "Keyboard binding fired (press)");
                (entry.callbacks.on_press)();
                consume |= is_press && entry.consume_event;
            }
            Edge::Release => {
                if let Some(on_release) = &entry.callbacks.on_release {
                    debug!("Keyboard binding fired (release)");
                    on_release();
                }
            }
            Edge::Cancel => {
                if let Some(on_cancel) = &entry.callbacks.on_cancel {
                    debug!("Keyboard binding fired (cancel)");
                    on_cancel();
                }
            }
        }
    }
    consume
}

/// Forget any "key held" state after macOS re-armed a previously disabled tap.
///
/// While the tap was off no key events reached us, so releases that happened
/// in the gap were never seen. A key left in the dispatcher's held set would
/// swallow its next press — and, as an extra modifier, keep a solo from ever
/// arming — until the user happens to tap it again. The first event after a
/// re-arm resets that state instead.
///
/// No-op off macOS: no other backend re-arms a tap behind our back.
#[cfg(target_os = "macos")]
fn reset_held_if_tap_was_reenabled(table: &mut KeyboardTable) {
    use std::sync::atomic::AtomicU64;
    static LAST_REENABLE: AtomicU64 = AtomicU64::new(0);
    let current = rdev::TAP_REENABLE_COUNT.load(Ordering::SeqCst);
    if current != LAST_REENABLE.load(Ordering::SeqCst) {
        LAST_REENABLE.store(current, Ordering::SeqCst);
        table.dispatcher.reset_held();
        table.consumed_down.clear();
        // The patched rdev's only trace of a re-arm is an `eprintln!` on stderr,
        // which the file log never captures — so a tap that macOS switched off
        // and rdev switched back on left no record at all. Log it here, from
        // the counter this function already polls, so the one signal the app
        // can see matches what the user experienced: hotkeys went quiet, then
        // came back.
        warn!(
            target: "hotkey.lifecycle",
            rearm_count = current,
            "macOS disabled the CGEventTap and rdev re-enabled it — held-key state reset"
        );
    }
}

#[cfg(target_os = "windows")]
fn reset_held_if_tap_was_reenabled(table: &mut KeyboardTable) {
    use std::sync::atomic::AtomicU64;
    static LAST_REINSTALL: AtomicU64 = AtomicU64::new(0);
    let current = rdev::HOOK_REINSTALL_COUNT.load(Ordering::SeqCst);
    if current != LAST_REINSTALL.load(Ordering::SeqCst) {
        LAST_REINSTALL.store(current, Ordering::SeqCst);
        table.dispatcher.reset_held();
        table.consumed_down.clear();
        warn!(
            target: "hotkey.lifecycle",
            reinstall_count = current,
            "Windows Raw Input keyboard sink was re-registered — held-key state reset"
        );
    }
}

/// Poll the real state of the event tap, because macOS does not always say
/// when it stops delivering events (no `TapDisabledBy*` notification reaches
/// the callback, so the re-arm path never runs and nothing is logged).
///
/// Every tick it checks two things and logs to the file log (target
/// `hotkey.lifecycle`):
/// - the tap is no longer enabled → logged, then forced back on;
/// - the system produced a keyboard event more recently than the tap saw one
///   → the tap is deaf. Logged with both ages, then a re-enable is attempted.
///   Secure input (password fields) also looks like this, hence "possibly".
///
/// A quiet `info!` heartbeat every 15 minutes proves the watchdog itself ran,
/// so an absent warning means a healthy tap rather than a dead watchdog.
#[cfg(target_os = "macos")]
fn spawn_tap_watchdog(alive: Arc<AtomicBool>) {
    const TICK: std::time::Duration = std::time::Duration::from_secs(15);
    const HEARTBEAT_EVERY_TICKS: u32 = 60;
    const DEAF_MARGIN_SECS: f64 = 2.0;
    const WARN_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

    let _ = std::thread::Builder::new()
        .name("munrel-tap-watchdog".to_string())
        .spawn(move || {
            let mut ticks: u32 = 0;
            let mut last_warn: Option<std::time::Instant> = None;
            while alive.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                ticks = ticks.wrapping_add(1);
                let st = rdev::tap_status();
                if !st.armed {
                    continue;
                }
                let cooled = last_warn.map_or(true, |t| t.elapsed() >= WARN_COOLDOWN);

                if !st.enabled && cooled {
                    last_warn = Some(std::time::Instant::now());
                    warn!(
                        target: "hotkey.lifecycle",
                        "CGEventTap is DISABLED without macOS notifying the callback — forcing it back on"
                    );
                    rdev::tap_force_enable();
                    continue;
                }

                let deaf = match st.secs_since_tap_key_event {
                    // The tap has never heard a key, yet the system did.
                    None => st.secs_since_system_key_event < TICK.as_secs_f64() * 4.0,
                    Some(tap_age) => tap_age - st.secs_since_system_key_event > DEAF_MARGIN_SECS,
                };
                if deaf && cooled {
                    last_warn = Some(std::time::Instant::now());
                    warn!(
                        target: "hotkey.lifecycle",
                        tap_enabled = st.enabled,
                        secs_since_tap_key_event = ?st.secs_since_tap_key_event,
                        secs_since_system_key_event = st.secs_since_system_key_event,
                        rearm_count = rdev::TAP_REENABLE_COUNT.load(Ordering::SeqCst),
                        "CGEventTap looks deaf: the system saw a key more recently than the tap did (possibly secure input) — re-enabling"
                    );
                    rdev::tap_force_enable();
                } else if ticks % HEARTBEAT_EVERY_TICKS == 0 {
                    info!(
                        target: "hotkey.lifecycle",
                        tap_enabled = st.enabled,
                        secs_since_tap_key_event = ?st.secs_since_tap_key_event,
                        secs_since_system_key_event = st.secs_since_system_key_event,
                        rearm_count = rdev::TAP_REENABLE_COUNT.load(Ordering::SeqCst),
                        "tap watchdog heartbeat"
                    );
                }
            }
        });
}

#[cfg(target_os = "windows")]
fn spawn_tap_watchdog(alive: Arc<AtomicBool>) {
    const TICK: std::time::Duration = std::time::Duration::from_secs(15);
    const HEARTBEAT_EVERY_TICKS: u32 = 60;
    const WARN_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

    let _ = std::thread::Builder::new()
        .name("munrel-tap-watchdog".to_string())
        .spawn(move || {
            let mut ticks: u32 = 0;
            let mut prev_key_events: Option<u64> = None;
            let mut last_warn: Option<std::time::Instant> = None;
            while alive.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                ticks = ticks.wrapping_add(1);
                let st = rdev::win_hook_status();
                if !st.armed {
                    continue;
                }
                let key_silent = prev_key_events == Some(st.key_hook_events);
                let key_down_unseen = key_silent && st.any_key_down;
                let lost_ownership = !st.raw_keyboard_owned;
                prev_key_events = Some(st.key_hook_events);

                let cooled = last_warn.is_none_or(|t| t.elapsed() >= WARN_COOLDOWN);
                if (key_down_unseen || lost_ownership) && cooled {
                    last_warn = Some(std::time::Instant::now());
                    let reinstall_count = rdev::HOOK_REINSTALL_COUNT.load(Ordering::SeqCst);
                    warn!(
                        target: "hotkey.lifecycle",
                        raw_events = st.hook_events,
                        raw_key_events = st.key_hook_events,
                        key_down_unseen,
                        raw_keyboard_owned = st.raw_keyboard_owned,
                        reinstall_count,
                        "Windows Raw Input keyboard sink lost events or ownership — re-registering"
                    );
                    eprintln!(
                        "shortcuts: Windows Raw Input sink lost keyboard (key_down_unseen={key_down_unseen}, raw_keyboard_owned={}), re-registering",
                        st.raw_keyboard_owned
                    );
                    rdev::win_request_rehook();
                } else if ticks % HEARTBEAT_EVERY_TICKS == 0 {
                    info!(
                        target: "hotkey.lifecycle",
                        raw_events = st.hook_events,
                        raw_key_events = st.key_hook_events,
                        raw_keyboard_owned = st.raw_keyboard_owned,
                        reinstall_count = rdev::HOOK_REINSTALL_COUNT.load(Ordering::SeqCst),
                        "tap watchdog heartbeat"
                    );
                }
            }
        });
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn spawn_tap_watchdog(_alive: Arc<AtomicBool>) {}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn reset_held_if_tap_was_reenabled(_table: &mut KeyboardTable) {}

/// Reconcile held modifiers with the flags of the event being dispatched.
///
/// The tap never sees some key-ups (lock screen, secure input, sleep), and a
/// single stale key keeps every solo hotkey from arming — the "hotkey stopped
/// working until I pressed some other key" outage. The snapshot on the current
/// native event reconciles those modifiers without consulting later HID state.
#[cfg(target_os = "macos")]
fn prune_keys_released_behind_the_tap(table: &mut KeyboardTable, incoming: rdev::Key) {
    let dropped = table
        .dispatcher
        .prune_released(incoming, rdev::event_modifier_state);
    if !dropped.is_empty() {
        warn!(
            target: "hotkey.lifecycle",
            dropped = ?dropped,
            "held modifiers reconciled with the current native event flags"
        );
    }
}

/// Drop held keys whose release the Windows hook missed (lock screen, UAC,
/// elevated foreground window, sleep), skipping keys whose press our own hook
/// consumed so Windows async key state never marked them down.
#[cfg(any(target_os = "windows", test))]
fn prune_table_keys(
    table: &mut KeyboardTable,
    incoming: rdev::Key,
    is_down: impl Fn(rdev::Key) -> Option<bool>,
) -> Vec<rdev::Key> {
    const CONSUMED_TTL: std::time::Duration = std::time::Duration::from_secs(5);
    let now = std::time::Instant::now();
    table
        .consumed_down
        .retain(|_, at| now.saturating_duration_since(*at) < CONSUMED_TTL);
    let consumed = &table.consumed_down;
    table.dispatcher.prune_released(incoming, |key| {
        if consumed.contains_key(&key) {
            return None;
        }
        is_down(key)
    })
}

#[cfg(target_os = "windows")]
fn prune_keys_released_behind_the_tap(table: &mut KeyboardTable, incoming: rdev::Key) {
    let dropped = prune_table_keys(table, incoming, rdev::key_is_down);
    if !dropped.is_empty() {
        warn!(
            target: "hotkey.lifecycle",
            dropped = ?dropped,
            "held keys reconciled with Windows async key state"
        );
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn prune_keys_released_behind_the_tap(_table: &mut KeyboardTable, _incoming: rdev::Key) {}

fn rdev_button_to_mouse_button(btn: &rdev::Button) -> Option<MouseButton> {
    match btn {
        rdev::Button::Middle => Some(MouseButton::Middle),
        rdev::Button::Unknown(1) => Some(MouseButton::Back), // XButton1
        rdev::Button::Unknown(2) => Some(MouseButton::Forward), // XButton2
        _ => None,
    }
}

fn modifier_to_bit(m: &Modifier) -> u8 {
    match m {
        Modifier::Ctrl => MOD_CTRL,
        Modifier::Alt => MOD_ALT,
        Modifier::Shift => MOD_SHIFT,
        Modifier::Meta => MOD_META,
    }
}

/// Pre-chord parser: `(main key, generic modifiers)`. Kept for callers that
/// register through [`GlobalInputHook::register_keyboard`]; new code parses
/// with `parse_chord` and registers with [`GlobalInputHook::register_chord`],
/// which is the only way to express a side-aware or modifier-only chord.
///
/// A lone right-hand modifier maps to `(right key, [its modifier])`, as before.
/// A modifier-only chord (`RightCtrl+RightCmd`) cannot be expressed here and
/// is an error.
#[deprecated(note = "use parse_chord + GlobalInputHook::register_chord")]
pub fn parse_hotkey_to_rdev(hotkey: &str) -> Result<(rdev::Key, Vec<Modifier>), String> {
    let spec = super::chord::parse_chord(hotkey)?;
    let modifiers: Vec<Modifier> = spec.modifiers.iter().map(|m| m.modifier).collect();
    match spec.shape {
        ChordShape::KeyChord => Ok((spec.main_key.expect("KeyChord has a main key"), modifiers)),
        ChordShape::Solo => Ok((spec.solo_key().expect("Solo has a key"), modifiers)),
        ChordShape::ModifierChord => Err(format!(
            "'{hotkey}' is a modifier-only chord; register it with register_chord"
        )),
    }
}

/// Parse a mouse binding string like "Ctrl+Mouse4" into (MouseButton, Vec<Modifier>).
pub fn parse_mouse_binding(binding: &str) -> Result<(MouseButton, Vec<Modifier>), String> {
    let parts: Vec<&str> = binding.split('+').collect();
    let mut modifiers = Vec::new();
    let mut main_button = None;

    for part in parts {
        let part = part.trim();
        match part.to_lowercase().as_str() {
            "ctrl" | "control" => modifiers.push(Modifier::Ctrl),
            "alt" => modifiers.push(Modifier::Alt),
            "shift" => modifiers.push(Modifier::Shift),
            "meta" | "super" | "win" | "cmd" => modifiers.push(Modifier::Meta),
            _ => {
                if main_button.is_some() {
                    return Err(format!(
                        "Multiple main buttons found in binding: {}",
                        binding
                    ));
                }
                main_button = Some(str_to_mouse_button(part)?);
            }
        }
    }

    match main_button {
        Some(btn) => Ok((btn, modifiers)),
        None => Err(format!("No main button found in binding: {}", binding)),
    }
}

fn str_to_mouse_button(s: &str) -> Result<MouseButton, String> {
    match s.to_lowercase().as_str() {
        "mouse4" | "back" | "xbutton1" => Ok(MouseButton::Back),
        "mouse5" | "forward" | "xbutton2" => Ok(MouseButton::Forward),
        "mouse3" | "middle" => Ok(MouseButton::Middle),
        _ => Err(format!("Unknown mouse button: {}", s)),
    }
}

pub(super) fn str_to_rdev_key(key: &str) -> Result<rdev::Key, String> {
    match key.to_lowercase().as_str() {
        "space" => Ok(rdev::Key::Space),
        "enter" | "return" => Ok(rdev::Key::Return),
        "tab" => Ok(rdev::Key::Tab),
        "escape" | "esc" => Ok(rdev::Key::Escape),
        "backspace" => Ok(rdev::Key::Backspace),
        "delete" | "del" => Ok(rdev::Key::Delete),
        "insert" | "ins" => Ok(rdev::Key::Insert),
        "home" => Ok(rdev::Key::Home),
        "end" => Ok(rdev::Key::End),
        "pageup" => Ok(rdev::Key::PageUp),
        "pagedown" => Ok(rdev::Key::PageDown),
        "up" | "arrowup" => Ok(rdev::Key::UpArrow),
        "down" | "arrowdown" => Ok(rdev::Key::DownArrow),
        "left" | "arrowleft" => Ok(rdev::Key::LeftArrow),
        "right" | "arrowright" => Ok(rdev::Key::RightArrow),
        "f1" => Ok(rdev::Key::F1),
        "f2" => Ok(rdev::Key::F2),
        "f3" => Ok(rdev::Key::F3),
        "f4" => Ok(rdev::Key::F4),
        "f5" => Ok(rdev::Key::F5),
        "f6" => Ok(rdev::Key::F6),
        "f7" => Ok(rdev::Key::F7),
        "f8" => Ok(rdev::Key::F8),
        "f9" => Ok(rdev::Key::F9),
        "f10" => Ok(rdev::Key::F10),
        "f11" => Ok(rdev::Key::F11),
        "f12" => Ok(rdev::Key::F12),
        "capslock" => Ok(rdev::Key::CapsLock),
        "numlock" => Ok(rdev::Key::NumLock),
        "scrolllock" => Ok(rdev::Key::ScrollLock),
        "printscreen" | "prtsc" => Ok(rdev::Key::PrintScreen),
        "pause" | "break" => Ok(rdev::Key::Pause),
        "a" => Ok(rdev::Key::KeyA),
        "b" => Ok(rdev::Key::KeyB),
        "c" => Ok(rdev::Key::KeyC),
        "d" => Ok(rdev::Key::KeyD),
        "e" => Ok(rdev::Key::KeyE),
        "f" => Ok(rdev::Key::KeyF),
        "g" => Ok(rdev::Key::KeyG),
        "h" => Ok(rdev::Key::KeyH),
        "i" => Ok(rdev::Key::KeyI),
        "j" => Ok(rdev::Key::KeyJ),
        "k" => Ok(rdev::Key::KeyK),
        "l" => Ok(rdev::Key::KeyL),
        "m" => Ok(rdev::Key::KeyM),
        "n" => Ok(rdev::Key::KeyN),
        "o" => Ok(rdev::Key::KeyO),
        "p" => Ok(rdev::Key::KeyP),
        "q" => Ok(rdev::Key::KeyQ),
        "r" => Ok(rdev::Key::KeyR),
        "s" => Ok(rdev::Key::KeyS),
        "t" => Ok(rdev::Key::KeyT),
        "u" => Ok(rdev::Key::KeyU),
        "v" => Ok(rdev::Key::KeyV),
        "w" => Ok(rdev::Key::KeyW),
        "x" => Ok(rdev::Key::KeyX),
        "y" => Ok(rdev::Key::KeyY),
        "z" => Ok(rdev::Key::KeyZ),
        "0" => Ok(rdev::Key::Num0),
        "1" => Ok(rdev::Key::Num1),
        "2" => Ok(rdev::Key::Num2),
        "3" => Ok(rdev::Key::Num3),
        "4" => Ok(rdev::Key::Num4),
        "5" => Ok(rdev::Key::Num5),
        "6" => Ok(rdev::Key::Num6),
        "7" => Ok(rdev::Key::Num7),
        "8" => Ok(rdev::Key::Num8),
        "9" => Ok(rdev::Key::Num9),
        _ => Err(format!("Unknown key: {}", key)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(deprecated)]
    #[test]
    fn test_parse_hotkey_simple() {
        let (key, modifiers) = parse_hotkey_to_rdev("Space").unwrap();
        assert_eq!(key, rdev::Key::Space);
        assert!(modifiers.is_empty());
    }

    #[allow(deprecated)]
    #[test]
    fn test_parse_hotkey_with_modifiers() {
        let (key, modifiers) = parse_hotkey_to_rdev("Ctrl+Shift+Space").unwrap();
        assert_eq!(key, rdev::Key::Space);
        assert_eq!(modifiers.len(), 2);
    }

    #[test]
    fn test_parse_mouse_binding() {
        let (btn, modifiers) = parse_mouse_binding("Ctrl+Mouse4").unwrap();
        assert_eq!(btn, MouseButton::Back);
        assert_eq!(modifiers.len(), 1);
    }

    #[test]
    fn test_parse_mouse_binding_no_mod() {
        let (btn, modifiers) = parse_mouse_binding("Mouse5").unwrap();
        assert_eq!(btn, MouseButton::Forward);
        assert!(modifiers.is_empty());
    }

    #[test]
    fn register_chord_returns_kb_binding_ids_and_unregister_empties() {
        let hook = GlobalInputHook::start();
        let id = hook.register_chord(
            crate::hotkey::chord::parse_chord("RightCtrl+RightCmd").unwrap(),
            Policy::Toggle,
            ChordCallbacks {
                on_press: Box::new(|| {}),
                on_release: None,
                on_cancel: None,
            },
            true,
        );
        assert!(id.starts_with("kb-binding-"));
        assert!(hook.has_bindings());
        hook.unregister_keyboard(&id);
        assert!(!hook.has_bindings());
    }

    #[test]
    fn paused_hook_passes_everything_through() {
        let hook = GlobalInputHook::start();
        assert!(!hook.is_paused());
        hook.set_paused(true);
        assert!(hook.is_paused());
        hook.set_paused(false);
        assert!(!hook.is_paused());
    }

    #[test]
    fn a_fresh_hook_reports_up_and_rearm_stays_inert_without_an_event_tap() {
        let hook = GlobalInputHook::start();
        assert!(!hook.is_hook_down());
        // Tests never create an OS event tap: `rearm` must not spawn one, and
        // must not claim it did.
        assert!(!hook.rearm());
        hook.set_failure_callback(|| {});
    }

    #[test]
    fn edges_run_the_matching_callbacks_and_consume_only_physical_presses() {
        use std::sync::atomic::AtomicUsize;
        let presses = Arc::new(AtomicUsize::new(0));
        let cancels = Arc::new(AtomicUsize::new(0));
        let (p, c) = (presses.clone(), cancels.clone());
        let mut table = KeyboardTable::default();
        let bid = table.dispatcher.register(
            crate::hotkey::chord::parse_chord("RightCtrl").unwrap(),
            Policy::PushToTalk,
        );
        table.entries.insert(
            bid,
            KeyboardEntry {
                id: "kb-binding-1".into(),
                callbacks: ChordCallbacks {
                    on_press: Box::new(move || {
                        p.fetch_add(1, Ordering::SeqCst);
                    }),
                    on_release: None,
                    on_cancel: Some(Box::new(move || {
                        c.fetch_add(1, Ordering::SeqCst);
                    })),
                },
                consume_event: true,
            },
        );
        // A physical key-down consumes.
        assert!(run_keyboard_edges(&table, &[(bid, Edge::Press)], true));
        // A solo Toggle's `Press` edge arrives on the RELEASE event: swallowing
        // it would leave the OS believing the key is still down, so the same
        // edge must NOT consume there.
        assert!(!run_keyboard_edges(&table, &[(bid, Edge::Press)], false));
        assert!(!run_keyboard_edges(&table, &[(bid, Edge::Cancel)], false));
        assert!(!run_keyboard_edges(&table, &[(bid, Edge::Release)], false));
        assert_eq!(presses.load(Ordering::SeqCst), 2);
        assert_eq!(cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_parser_still_maps_solo_right_modifiers_and_rejects_modifier_chords() {
        let (key, modifiers) = parse_hotkey_to_rdev("RightCmd").unwrap();
        assert_eq!(key, rdev::Key::MetaRight);
        assert_eq!(modifiers, vec![Modifier::Meta]);
        assert!(parse_hotkey_to_rdev("Ctrl").is_err());
        assert!(parse_hotkey_to_rdev("RightCtrl+RightCmd").is_err());
    }

    #[test]
    fn stale_key_pruning_drops_missed_releases_but_keeps_consumed_keys() {
        let mut table = KeyboardTable::default();
        let _ = table.dispatcher.key_press(rdev::Key::MetaLeft);
        let _ = table.dispatcher.key_press(rdev::Key::ControlRight);
        // Simulate a consumed PTT key-down: OS async state reports false for
        // both keys, yet only the unconsumed stale key (MetaLeft) may be pruned.
        table
            .consumed_down
            .insert(rdev::Key::ControlRight, std::time::Instant::now());
        let dropped = prune_table_keys(&mut table, rdev::Key::AltGr, |_| Some(false));
        assert_eq!(dropped, vec![rdev::Key::MetaLeft]);
        // Releasing ControlRight clears consumed_down.
        table.consumed_down.remove(&rdev::Key::ControlRight);
        let _ = table.dispatcher.key_release(rdev::Key::ControlRight);
        assert!(table.consumed_down.is_empty());
    }
}
