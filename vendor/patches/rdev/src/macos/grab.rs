#![allow(improper_ctypes_definitions)]
use crate::macos::common::*;
use crate::rdev::{Event, GrabError};
use cocoa::base::nil;
use cocoa::foundation::NSAutoreleasePool;
use core_graphics::event::{CGEventTapLocation, CGEventType};
use std::os::raw::c_void;

static mut GLOBAL_CALLBACK: Option<Box<dyn FnMut(Event) -> Option<Event>>> = None;

/// The live event tap, kept so the callback can re-enable it.
///
/// macOS disables a tap whose callback took too long (or when secure input
/// begins) and then delivers `TapDisabledByTimeout` / `TapDisabledByUserInput`
/// instead of input events. The tap stays off until `CGEventTapEnable` is
/// called again, so without this every global hotkey goes silent for the rest
/// of the process — with no error anywhere. See the re-arm in `raw_callback`.
static mut EVENT_TAP: CFMachPortRef = std::ptr::null();

#[link(name = "Cocoa", kind = "framework")]
extern "C" {}

unsafe extern "C" fn raw_callback(
    _proxy: CGEventTapProxy,
    _type: CGEventType,
    cg_event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    // The tap was switched off by the system. Nothing else re-arms it: do it
    // here and swallow the notification. Deliberately before the keyboard
    // state lock — this path carries no input and must stay cheap.
    if matches!(
        _type,
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
    ) {
        if !EVENT_TAP.is_null() {
            eprintln!("[rdev] CGEventTap was disabled by macOS — re-enabling");
            CGEventTapEnable(EVENT_TAP, true);
            TAP_REENABLE_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        return cg_event;
    }

    if matches!(
        _type,
        CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged
    ) {
        LAST_KEY_EVENT_MS.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    }

    // println!("Event ref {:?}", cg_event_ptr);
    // let cg_event: CGEvent = transmute_copy::<*mut c_void, CGEvent>(&cg_event_ptr);
    let opt = KEYBOARD_STATE.lock();
    if let Ok(mut keyboard) = opt {
        if let Some(event) = convert(_type, &cg_event, &mut keyboard) {
            if let Some(callback) = (*&raw mut GLOBAL_CALLBACK).as_mut() {
                if callback(event).is_none() {
                    cg_event.set_type(CGEventType::Null);
                }
            }
        }
    }
    cg_event
}

pub fn grab<T>(callback: T) -> Result<(), GrabError>
where
    T: FnMut(Event) -> Option<Event> + 'static,
{
    unsafe {
        GLOBAL_CALLBACK = Some(Box::new(callback));
        let _pool = NSAutoreleasePool::new(nil);
        let tap = CGEventTapCreate(
            CGEventTapLocation::HID, // HID, Session, AnnotatedSession,
            kCGHeadInsertEventTap,
            CGEventTapOption::Default,
            kCGEventMaskForAllEvents,
            raw_callback,
            nil,
        );
        if tap.is_null() {
            return Err(GrabError::EventTapError);
        }
        EVENT_TAP = tap;
        let _loop = CFMachPortCreateRunLoopSource(nil, tap, 0);
        if _loop.is_null() {
            return Err(GrabError::LoopSourceError);
        }

        let current_loop = CFRunLoopGetCurrent();
        CFRunLoopAddSource(current_loop, _loop, kCFRunLoopCommonModes);

        CGEventTapEnable(tap, true);
        CFRunLoopRun();
        // The run loop returned: the tap is no longer ours to re-enable.
        EVENT_TAP = std::ptr::null();
    }
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether `key` is physically down right now, per the HID system state —
/// i.e. the hardware, not what any event tap happened to see.
///
/// A tap misses key-ups it is never shown: the lock screen, secure input
/// (password fields), sleep. A caller tracking "held keys" from tap events can
/// ask this to drop the ones that are in fact up. `None` for a key with no
/// macOS key code (the caller should then keep its own belief).
pub fn key_is_down(key: crate::rdev::Key) -> Option<bool> {
    let code = crate::macos::keycodes::code_from_key(key)?;
    // 1 = kCGEventSourceStateHIDSystemState.
    Some(unsafe { CGEventSourceKeyState(1, code) })
}

/// Live health of the event tap, for a watchdog.
#[derive(Debug, Clone, Copy)]
pub struct TapStatus {
    /// A tap exists (`grab` got past `CGEventTapCreate` and is still running).
    pub armed: bool,
    /// `CGEventTapIsEnabled` — macOS may switch a tap off without telling us.
    pub enabled: bool,
    /// Seconds since the tap callback last saw a keyboard event
    /// (`None` if it never has).
    pub secs_since_tap_key_event: Option<f64>,
    /// Seconds since the *system* last produced a keyboard event, whether or
    /// not any tap received it (HID system state; the minimum over key-down
    /// and modifier changes).
    pub secs_since_system_key_event: f64,
}

pub fn tap_status() -> TapStatus {
    unsafe {
        let tap = EVENT_TAP;
        let armed = !tap.is_null();
        let enabled = armed && CGEventTapIsEnabled(tap);
        let last = LAST_KEY_EVENT_MS.load(std::sync::atomic::Ordering::Relaxed);
        let secs_since_tap_key_event = if last == 0 {
            None
        } else {
            Some(now_ms().saturating_sub(last) as f64 / 1000.0)
        };
        // 1 = kCGEventSourceStateHIDSystemState; 10 = KeyDown, 12 = FlagsChanged.
        let key = CGEventSourceSecondsSinceLastEventType(1, 10);
        let flags = CGEventSourceSecondsSinceLastEventType(1, 12);
        TapStatus {
            armed,
            enabled,
            secs_since_tap_key_event,
            secs_since_system_key_event: key.min(flags),
        }
    }
}

/// Force the tap back on and count it as a re-arm. Returns whether a tap existed.
pub fn tap_force_enable() -> bool {
    unsafe {
        if EVENT_TAP.is_null() {
            return false;
        }
        CGEventTapEnable(EVENT_TAP, true);
        TAP_REENABLE_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    }
}
