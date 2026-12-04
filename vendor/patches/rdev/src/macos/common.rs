#![allow(clippy::upper_case_acronyms)]
use crate::macos::keyboard::Keyboard;
use crate::rdev::{Button, Event, EventType};
use cocoa::base::id;
use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, EventField};
use lazy_static::lazy_static;
use std::convert::TryInto;
use std::os::raw::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;
use std::time::SystemTime;

use crate::macos::keycodes::key_from_code;

pub type CFMachPortRef = *const c_void;
pub type CFIndex = u64;
pub type CFAllocatorRef = id;
pub type CFRunLoopSourceRef = id;
pub type CFRunLoopRef = id;
pub type CFRunLoopMode = id;
pub type CGEventTapProxy = id;
pub type CGEventRef = CGEvent;

// https://developer.apple.com/documentation/coregraphics/cgeventtapplacement?language=objc
pub type CGEventTapPlacement = u32;
#[allow(non_upper_case_globals)]
pub const kCGHeadInsertEventTap: u32 = 0;

// https://developer.apple.com/documentation/coregraphics/cgeventtapoptions?language=objc
#[allow(non_upper_case_globals)]
#[repr(u32)]
pub enum CGEventTapOption {
    #[cfg(feature = "unstable_grab")]
    Default = 0,
    ListenOnly = 1,
}

#[path = "modifier_flags.rs"]
mod modifier_flags;
thread_local! {
    static EVENT_FLAGS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Modifier state in the currently dispatched event (same callback thread).
pub fn event_modifier_state(key: crate::rdev::Key) -> Option<bool> {
    let code = crate::macos::keycodes::code_from_key(key)?;
    EVENT_FLAGS.with(|flags| flags.get().and_then(|flags| modifier_flags::modifier_down(code, flags)))
}

/// Bumped every time macOS disables the event tap and rdev re-arms it.
///
/// While the tap is off no events are delivered, so a consumer that tracks
/// "keys currently held" has missed the releases that happened in the gap and
/// its state is stale. Watching this counter lets it reset that state on the
/// first event after a re-arm — without rdev having to know anything about it.
pub static TAP_REENABLE_COUNT: AtomicU64 = AtomicU64::new(0);

/// Wall-clock millis (Unix epoch) of the last keyboard event (`KeyDown`,
/// `KeyUp`, `FlagsChanged`) the tap callback saw; 0 until the first one.
///
/// Together with `CGEventSourceSecondsSinceLastEventType` this lets a watchdog
/// tell "the user is typing but the tap hears nothing" (a deaf tap macOS never
/// announced) from "nobody is typing".
pub static LAST_KEY_EVENT_MS: AtomicU64 = AtomicU64::new(0);

lazy_static! {
    pub static ref KEYBOARD_STATE: Mutex<Keyboard> = Mutex::new(Keyboard::new().unwrap());
}

// https://developer.apple.com/documentation/coregraphics/cgeventmask?language=objc
pub type CGEventMask = u64;
#[allow(non_upper_case_globals)]
pub const kCGEventMaskForAllEvents: u64 = (1 << CGEventType::LeftMouseDown as u64)
    + (1 << CGEventType::LeftMouseUp as u64)
    + (1 << CGEventType::RightMouseDown as u64)
    + (1 << CGEventType::RightMouseUp as u64)
    + (1 << CGEventType::MouseMoved as u64)
    + (1 << CGEventType::LeftMouseDragged as u64)
    + (1 << CGEventType::RightMouseDragged as u64)
    + (1 << CGEventType::KeyDown as u64)
    + (1 << CGEventType::KeyUp as u64)
    + (1 << CGEventType::FlagsChanged as u64)
    + (1 << CGEventType::ScrollWheel as u64);

#[cfg(target_os = "macos")]
#[link(name = "Cocoa", kind = "framework")]
extern "C" {
    #[allow(improper_ctypes)]
    pub fn CGEventTapCreate(
        tap: CGEventTapLocation,
        place: CGEventTapPlacement,
        options: CGEventTapOption,
        eventsOfInterest: CGEventMask,
        callback: QCallback,
        user_info: id,
    ) -> CFMachPortRef;
    pub fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        tap: CFMachPortRef,
        order: CFIndex,
    ) -> CFRunLoopSourceRef;
    pub fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFRunLoopMode);
    pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    pub fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    pub fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    pub fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    pub fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    pub fn CFRunLoopRun();

    pub static kCFRunLoopCommonModes: CFRunLoopMode;

}
// `CGEventRef` ici est le wrapper `core_graphics::event::CGEvent` (pointeur opaque
// retenu par CoreFoundation) : la disposition Rust est sans importance, le
// callback est appelé par la tap CoreGraphics avec un pointeur.
#[allow(improper_ctypes_definitions)]
pub type QCallback = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    _type: CGEventType,
    cg_event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

pub unsafe fn convert(
    _type: CGEventType,
    cg_event: &CGEvent,
    // Conservé pour la signature des appelants (le verrou sérialise les callbacks) ;
    // la conversion actuelle n'a pas besoin de l'état du clavier.
    _keyboard_state: &mut Keyboard,
) -> Option<Event> {
    EVENT_FLAGS.with(|flags| flags.set(Some(cg_event.get_flags().bits())));
    let option_type = match _type {
        CGEventType::LeftMouseDown => Some(EventType::ButtonPress(Button::Left)),
        CGEventType::LeftMouseUp => Some(EventType::ButtonRelease(Button::Left)),
        CGEventType::RightMouseDown => Some(EventType::ButtonPress(Button::Right)),
        CGEventType::RightMouseUp => Some(EventType::ButtonRelease(Button::Right)),
        CGEventType::MouseMoved => {
            let point = cg_event.location();
            Some(EventType::MouseMove {
                x: point.x,
                y: point.y,
            })
        }
        CGEventType::KeyDown => {
            let code = cg_event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            Some(EventType::KeyPress(key_from_code(code.try_into().ok()?)))
        }
        CGEventType::KeyUp => {
            let code = cg_event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            Some(EventType::KeyRelease(key_from_code(code.try_into().ok()?)))
        }
        CGEventType::FlagsChanged => {
            let code = cg_event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            let code = code.try_into().ok()?;
            let down = modifier_flags::modifier_down(code, cg_event.get_flags().bits())?;
            Some(if down { EventType::KeyPress(key_from_code(code)) }
                else { EventType::KeyRelease(key_from_code(code)) })
        }
        CGEventType::ScrollWheel => {
            let delta_y =
                cg_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1);
            let delta_x =
                cg_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2);
            Some(EventType::Wheel { delta_x, delta_y })
        }
        _ => None,
    };
    if let Some(event_type) = option_type {
        // Skip keyboard name resolution — TISCopyCurrentKeyboardInputSource calls
        // TSMGetInputSourceProperty which asserts main-thread on macOS Sequoia+,
        // crashing when rdev::grab runs its CFRunLoop on a background thread.
        let name: Option<String> = None;
        return Some(Event {
            event_type,
            time: SystemTime::now(),
            name,
        });
    }
    None
}
