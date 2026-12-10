use crate::rdev::{Button, Event, EventType, GrabError, Key};
use crate::windows::keycodes::{code_from_key, key_from_code};
use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::time::SystemTime;
use winapi::shared::minwindef::{LPARAM, LRESULT, UINT, WPARAM};
use winapi::um::errhandlingapi::GetLastError;
use winapi::um::processthreadsapi::GetCurrentThreadId;
use winapi::um::winuser::{
    DispatchMessageW, GetAsyncKeyState, GetLastInputInfo, GetMessageW, LASTINPUTINFO, MSG,
    WM_APP,
};

const WM_APP_SYNC_MOUSE: UINT = WM_APP + 1;
const WM_APP_REHOOK: UINT = WM_APP + 2;
const WM_APP_STOP: UINT = WM_APP + 3;

const VERIFY_TIMER_ID: usize = 1;
const VERIFY_TIMER_MS: UINT = 1000;

type CallbackFn = Box<dyn FnMut(Event) -> Option<Event>>;

thread_local! {
    static GRAB_CALLBACK: RefCell<Option<CallbackFn>> = RefCell::new(None);
}

/// Thread ID of the active `grab` message loop (`0` when not running).
static GRAB_THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// Handle of the active hidden `HWND_MESSAGE` Raw Input sink (`null_mut()` when not running).
static GRAB_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// Whether mouse Raw Input capture is requested (only enabled when mouse bindings exist).
static WANT_MOUSE_INPUT: AtomicBool = AtomicBool::new(false);
/// Monotonic count of Raw Input events processed by `grab` (keyboard + mouse buttons).
static HOOK_EVENT_COUNT: AtomicU64 = AtomicU64::new(0);
/// Monotonic count of Raw Input keyboard packets observed by `grab`.
static KEY_HOOK_EVENT_COUNT: AtomicU64 = AtomicU64::new(0);
/// Bumped every time Raw Input device registrations are re-applied on the grab thread.
pub static HOOK_REINSTALL_COUNT: AtomicU64 = AtomicU64::new(0);

mod raw_ffi {
    use std::ffi::c_void;
    use std::os::raw::c_int;
    use winapi::shared::minwindef::{DWORD, LPARAM, LRESULT, UINT, WPARAM};

    pub type RawHwnd = *mut c_void;
    pub type RawHinstance = *mut c_void;
    pub type RawHmenu = *mut c_void;
    pub type RawHandle = *mut c_void;
    pub type WndProc = unsafe extern "system" fn(RawHwnd, UINT, WPARAM, LPARAM) -> LRESULT;

    pub const HWND_MESSAGE: RawHwnd = (-3isize) as RawHwnd;
    pub const WM_INPUT: UINT = 0x00FF;
    pub const WM_TIMER: UINT = 0x0113;

    pub const ERROR_INSUFFICIENT_BUFFER: DWORD = 122;
    pub const ERROR_CLASS_ALREADY_EXISTS: DWORD = 1410;

    pub const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    pub const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
    pub const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

    pub const RIDEV_REMOVE: u32 = 0x0000_0001;
    pub const RIDEV_INPUTSINK: u32 = 0x0000_0100;
    pub const RID_INPUT: u32 = 0x1000_0003;

    pub const RIM_TYPEMOUSE: u32 = 0;
    pub const RIM_TYPEKEYBOARD: u32 = 1;

    pub const RI_KEY_BREAK: u16 = 0x0001;
    pub const RI_KEY_E0: u16 = 0x0002;
    pub const RI_KEY_E1: u16 = 0x0004;

    pub const RI_MOUSE_LEFT_BUTTON_DOWN: u16 = 0x0001;
    pub const RI_MOUSE_LEFT_BUTTON_UP: u16 = 0x0002;
    pub const RI_MOUSE_RIGHT_BUTTON_DOWN: u16 = 0x0004;
    pub const RI_MOUSE_RIGHT_BUTTON_UP: u16 = 0x0008;
    pub const RI_MOUSE_MIDDLE_BUTTON_DOWN: u16 = 0x0010;
    pub const RI_MOUSE_MIDDLE_BUTTON_UP: u16 = 0x0020;
    pub const RI_MOUSE_BUTTON_4_DOWN: u16 = 0x0040;
    pub const RI_MOUSE_BUTTON_4_UP: u16 = 0x0080;
    pub const RI_MOUSE_BUTTON_5_DOWN: u16 = 0x0100;
    pub const RI_MOUSE_BUTTON_5_UP: u16 = 0x0200;

    pub const MAPVK_VSC_TO_VK_EX: u32 = 3;

    pub const VK_SHIFT: u16 = 0x10;
    pub const VK_CONTROL: u16 = 0x11;
    pub const VK_MENU: u16 = 0x12;
    pub const VK_LSHIFT: u16 = 0xA0;
    pub const VK_RSHIFT: u16 = 0xA1;
    pub const VK_LCONTROL: u16 = 0xA2;
    pub const VK_RCONTROL: u16 = 0xA3;
    pub const VK_LMENU: u16 = 0xA4;
    pub const VK_RMENU: u16 = 0xA5;

    /// Scan code Windows gives the synthetic Left Ctrl it injects around AltGr.
    pub const ALTGR_PHANTOM_CTRL_MAKE_CODE: u16 = 0x21D;

    #[allow(dead_code)]
    #[repr(C)]
    pub struct WndClassExW {
        pub cb_size: UINT,
        pub style: UINT,
        pub lpfn_wnd_proc: Option<WndProc>,
        pub cb_cls_extra: c_int,
        pub cb_wnd_extra: c_int,
        pub h_instance: RawHinstance,
        pub h_icon: RawHandle,
        pub h_cursor: RawHandle,
        pub hbr_background: RawHandle,
        pub lpsz_menu_name: *const u16,
        pub lpsz_class_name: *const u16,
        pub h_icon_sm: RawHandle,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RawInputDevice {
        pub us_usage_page: u16,
        pub us_usage: u16,
        pub dw_flags: u32,
        pub hwnd_target: RawHwnd,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RawInputHeader {
        pub dw_type: u32,
        pub dw_size: u32,
        pub h_device: RawHandle,
        pub w_param: WPARAM,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RawKeyboard {
        pub make_code: u16,
        pub flags: u16,
        pub reserved: u16,
        pub vkey: u16,
        pub message: u32,
        pub extra_information: u32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RawMouse {
        pub us_flags: u16,
        // C inserts 2 bytes before the anonymous union
        // `{ ULONG ulButtons; struct { USHORT usButtonFlags; USHORT usButtonData; }; }`.
        pub _pad: u16,
        pub us_button_flags: u16,
        pub us_button_data: u16,
        pub ul_raw_buttons: u32,
        pub l_last_x: i32,
        pub l_last_y: i32,
        pub ul_extra_information: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetModuleHandleW(lp_module_name: *const u16) -> RawHinstance;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        pub fn UnregisterClassW(lp_class_name: *const u16, h_instance: RawHinstance) -> c_int;
        pub fn CreateWindowExW(
            dw_ex_style: DWORD,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: DWORD,
            x: c_int,
            y: c_int,
            n_width: c_int,
            n_height: c_int,
            h_wnd_parent: RawHwnd,
            h_menu: RawHmenu,
            h_instance: RawHinstance,
            lp_param: *mut c_void,
        ) -> RawHwnd;
        pub fn DestroyWindow(h_wnd: RawHwnd) -> c_int;
        pub fn DefWindowProcW(h_wnd: RawHwnd, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        pub fn PostMessageW(h_wnd: RawHwnd, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> c_int;
        pub fn RegisterRawInputDevices(
            p_raw_input_devices: *const RawInputDevice,
            ui_num_devices: UINT,
            cb_size: UINT,
        ) -> c_int;
        pub fn GetRegisteredRawInputDevices(
            p_raw_input_devices: *mut RawInputDevice,
            pui_num_devices: *mut UINT,
            cb_size: UINT,
        ) -> UINT;
        pub fn GetRawInputData(
            h_raw_input: RawHandle,
            ui_command: UINT,
            p_data: *mut c_void,
            pcb_size: *mut UINT,
            cb_size_header: UINT,
        ) -> UINT;
        pub fn MapVirtualKeyW(u_code: UINT, u_map_type: UINT) -> UINT;
        pub fn SetTimer(
            h_wnd: RawHwnd,
            n_id_event: usize,
            u_elapse: UINT,
            lp_timer_func: *const c_void,
        ) -> usize;
        pub fn KillTimer(h_wnd: RawHwnd, u_id_event: usize) -> c_int;
    }
}

const BUTTON_FLAGS_MASK: u16 = raw_ffi::RI_MOUSE_LEFT_BUTTON_DOWN
    | raw_ffi::RI_MOUSE_LEFT_BUTTON_UP
    | raw_ffi::RI_MOUSE_RIGHT_BUTTON_DOWN
    | raw_ffi::RI_MOUSE_RIGHT_BUTTON_UP
    | raw_ffi::RI_MOUSE_MIDDLE_BUTTON_DOWN
    | raw_ffi::RI_MOUSE_MIDDLE_BUTTON_UP
    | raw_ffi::RI_MOUSE_BUTTON_4_DOWN
    | raw_ffi::RI_MOUSE_BUTTON_4_UP
    | raw_ffi::RI_MOUSE_BUTTON_5_DOWN
    | raw_ffi::RI_MOUSE_BUTTON_5_UP;

fn resolve_raw_vkey_with(
    vkey: u16,
    make_code: u16,
    flags: u16,
    map_vsc: impl Fn(u32) -> u32,
) -> Option<u16> {
    if vkey == 0 || vkey == 0xFF {
        return None;
    }
    if make_code == raw_ffi::ALTGR_PHANTOM_CTRL_MAKE_CODE
        && (vkey == raw_ffi::VK_CONTROL || vkey == raw_ffi::VK_LCONTROL)
    {
        return None;
    }
    match vkey {
        raw_ffi::VK_SHIFT => match make_code {
            0x36 => Some(raw_ffi::VK_RSHIFT),
            0x2A => Some(raw_ffi::VK_LSHIFT),
            _ => {
                let mapped = map_vsc(u32::from(make_code));
                if mapped != 0 {
                    Some(mapped as u16)
                } else {
                    Some(raw_ffi::VK_LSHIFT)
                }
            }
        },
        raw_ffi::VK_CONTROL => {
            if (flags & raw_ffi::RI_KEY_E1) != 0 {
                return None;
            }
            if (flags & raw_ffi::RI_KEY_E0) != 0 {
                Some(raw_ffi::VK_RCONTROL)
            } else {
                Some(raw_ffi::VK_LCONTROL)
            }
        }
        raw_ffi::VK_MENU => {
            if (flags & raw_ffi::RI_KEY_E0) != 0 {
                Some(raw_ffi::VK_RMENU)
            } else {
                Some(raw_ffi::VK_LMENU)
            }
        }
        other => Some(other),
    }
}

fn decode_raw_keyboard_with(
    vkey: u16,
    make_code: u16,
    flags: u16,
    map_vsc: impl Fn(u32) -> u32,
) -> Option<EventType> {
    let resolved = resolve_raw_vkey_with(vkey, make_code, flags, map_vsc)?;
    let key = key_from_code(resolved);
    if (flags & raw_ffi::RI_KEY_BREAK) != 0 {
        Some(EventType::KeyRelease(key))
    } else {
        Some(EventType::KeyPress(key))
    }
}

fn decode_raw_mouse_buttons(button_flags: u16) -> Vec<EventType> {
    let mut events = Vec::new();
    let mappings: [(u16, fn(Button) -> EventType, Button); 10] = [
        (raw_ffi::RI_MOUSE_LEFT_BUTTON_DOWN, EventType::ButtonPress, Button::Left),
        (raw_ffi::RI_MOUSE_LEFT_BUTTON_UP, EventType::ButtonRelease, Button::Left),
        (raw_ffi::RI_MOUSE_RIGHT_BUTTON_DOWN, EventType::ButtonPress, Button::Right),
        (raw_ffi::RI_MOUSE_RIGHT_BUTTON_UP, EventType::ButtonRelease, Button::Right),
        (raw_ffi::RI_MOUSE_MIDDLE_BUTTON_DOWN, EventType::ButtonPress, Button::Middle),
        (raw_ffi::RI_MOUSE_MIDDLE_BUTTON_UP, EventType::ButtonRelease, Button::Middle),
        (raw_ffi::RI_MOUSE_BUTTON_4_DOWN, EventType::ButtonPress, Button::Unknown(1)),
        (raw_ffi::RI_MOUSE_BUTTON_4_UP, EventType::ButtonRelease, Button::Unknown(1)),
        (raw_ffi::RI_MOUSE_BUTTON_5_DOWN, EventType::ButtonPress, Button::Unknown(2)),
        (raw_ffi::RI_MOUSE_BUTTON_5_UP, EventType::ButtonRelease, Button::Unknown(2)),
    ];
    for (flag, ctor, btn) in mappings {
        if (button_flags & flag) != 0 {
            events.push(ctor(btn));
        }
    }
    events
}

fn emit_event(event_type: EventType) {
    let event = Event {
        event_type,
        time: SystemTime::now(),
        name: None,
    };
    GRAB_CALLBACK.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(callback) = guard.as_mut() {
                let _ = callback(event);
            }
        }
    });
}

unsafe fn handle_wm_input(lparam: LPARAM) {
    let h_raw_input = lparam as raw_ffi::RawHandle;
    if h_raw_input.is_null() {
        return;
    }

    let header_size = size_of::<raw_ffi::RawInputHeader>() as UINT;
    let mut dw_size: UINT = 0;
    if raw_ffi::GetRawInputData(
        h_raw_input,
        raw_ffi::RID_INPUT,
        null_mut(),
        &mut dw_size,
        header_size,
    ) != 0
        || dw_size == 0
    {
        return;
    }

    let mut stack_buf = [0u64; 16];
    let mut heap_buf: Vec<u64> = Vec::new();
    let buf_ptr: *mut u8 = if (dw_size as usize) <= size_of::<[u64; 16]>() {
        stack_buf.as_mut_ptr() as *mut u8
    } else {
        let words = ((dw_size as usize) + size_of::<u64>() - 1) / size_of::<u64>();
        heap_buf.resize(words, 0);
        heap_buf.as_mut_ptr() as *mut u8
    };

    let bytes = raw_ffi::GetRawInputData(
        h_raw_input,
        raw_ffi::RID_INPUT,
        buf_ptr as *mut c_void,
        &mut dw_size,
        header_size,
    );
    if bytes == u32::MAX || (bytes as usize) < size_of::<raw_ffi::RawInputHeader>() {
        return;
    }

    let header = std::ptr::read(buf_ptr as *const raw_ffi::RawInputHeader);
    let payload_offset = size_of::<raw_ffi::RawInputHeader>();
    let bytes_usize = bytes as usize;

    if header.dw_type == raw_ffi::RIM_TYPEKEYBOARD
        && bytes_usize >= payload_offset + size_of::<raw_ffi::RawKeyboard>()
    {
        let kb = std::ptr::read(buf_ptr.add(payload_offset) as *const raw_ffi::RawKeyboard);
        KEY_HOOK_EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
        HOOK_EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
        if let Some(event_type) = decode_raw_keyboard_with(kb.vkey, kb.make_code, kb.flags, |vsc| {
            raw_ffi::MapVirtualKeyW(vsc, raw_ffi::MAPVK_VSC_TO_VK_EX)
        }) {
            emit_event(event_type);
        }
    } else if header.dw_type == raw_ffi::RIM_TYPEMOUSE
        && bytes_usize >= payload_offset + size_of::<raw_ffi::RawMouse>()
    {
        let mouse = std::ptr::read(buf_ptr.add(payload_offset) as *const raw_ffi::RawMouse);
        if (mouse.us_button_flags & BUTTON_FLAGS_MASK) == 0 {
            return;
        }
        HOOK_EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
        for event_type in decode_raw_mouse_buttons(mouse.us_button_flags) {
            emit_event(event_type);
        }
    }
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: raw_ffi::RawHwnd,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == raw_ffi::WM_INPUT {
        handle_wm_input(lparam);
    }
    raw_ffi::DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn register_raw_device(usage: u16, flags: u32, hwnd_target: raw_ffi::RawHwnd) -> bool {
    let dev = raw_ffi::RawInputDevice {
        us_usage_page: raw_ffi::HID_USAGE_PAGE_GENERIC,
        us_usage: usage,
        dw_flags: flags,
        hwnd_target,
    };
    raw_ffi::RegisterRawInputDevices(
        &dev,
        1,
        size_of::<raw_ffi::RawInputDevice>() as UINT,
    ) != 0
}

unsafe fn sync_mouse_registration(hwnd: raw_ffi::RawHwnd, mouse_registered: &mut bool) {
    let want = WANT_MOUSE_INPUT.load(Ordering::SeqCst);
    if want && !*mouse_registered {
        *mouse_registered = register_raw_device(
            raw_ffi::HID_USAGE_GENERIC_MOUSE,
            raw_ffi::RIDEV_INPUTSINK,
            hwnd,
        );
    } else if !want && *mouse_registered {
        let _ = register_raw_device(
            raw_ffi::HID_USAGE_GENERIC_MOUSE,
            raw_ffi::RIDEV_REMOVE,
            null_mut(),
        );
        *mouse_registered = false;
    }
}

unsafe fn re_register_devices(hwnd: raw_ffi::RawHwnd, mouse_registered: &mut bool) {
    let _ = register_raw_device(
        raw_ffi::HID_USAGE_GENERIC_KEYBOARD,
        raw_ffi::RIDEV_INPUTSINK,
        hwnd,
    );
    if WANT_MOUSE_INPUT.load(Ordering::SeqCst) {
        *mouse_registered = register_raw_device(
            raw_ffi::HID_USAGE_GENERIC_MOUSE,
            raw_ffi::RIDEV_INPUTSINK,
            hwnd,
        );
    } else if *mouse_registered {
        let _ = register_raw_device(
            raw_ffi::HID_USAGE_GENERIC_MOUSE,
            raw_ffi::RIDEV_REMOVE,
            null_mut(),
        );
        *mouse_registered = false;
    }
    HOOK_REINSTALL_COUNT.fetch_add(1, Ordering::SeqCst);
}

fn slice_owns_device(
    devices: &[raw_ffi::RawInputDevice],
    hwnd: raw_ffi::RawHwnd,
    usage: u16,
) -> bool {
    devices.iter().any(|dev| {
        dev.us_usage_page == raw_ffi::HID_USAGE_PAGE_GENERIC
            && dev.us_usage == usage
            && dev.hwnd_target == hwnd
            && (dev.dw_flags & raw_ffi::RIDEV_INPUTSINK) != 0
    })
}

unsafe fn raw_device_owned_by(hwnd: raw_ffi::RawHwnd, usage: u16) -> bool {
    let device_size = size_of::<raw_ffi::RawInputDevice>() as UINT;
    let zeroed_dev = raw_ffi::RawInputDevice {
        us_usage_page: 0,
        us_usage: 0,
        dw_flags: 0,
        hwnd_target: null_mut(),
    };
    let mut stack_buf = [zeroed_dev; 16];
    let mut count = stack_buf.len() as UINT;
    let got = raw_ffi::GetRegisteredRawInputDevices(stack_buf.as_mut_ptr(), &mut count, device_size);
    if got != u32::MAX {
        let filled = (got as usize).min(stack_buf.len());
        return slice_owns_device(&stack_buf[..filled], hwnd, usage);
    }
    if GetLastError() != raw_ffi::ERROR_INSUFFICIENT_BUFFER || count == 0 {
        return false;
    }
    let mut heap_buf = vec![zeroed_dev; count as usize];
    let mut read_count = count;
    let got = raw_ffi::GetRegisteredRawInputDevices(
        heap_buf.as_mut_ptr(),
        &mut read_count,
        device_size,
    );
    if got == u32::MAX {
        return false;
    }
    let filled = (got as usize).min(heap_buf.len());
    slice_owns_device(&heap_buf[..filled], hwnd, usage)
}

struct RawSinkGuard {
    hwnd: raw_ffi::RawHwnd,
    h_instance: raw_ffi::RawHinstance,
    class_name: Vec<u16>,
    mouse_registered: bool,
}

impl Drop for RawSinkGuard {
    fn drop(&mut self) {
        GRAB_HWND.store(null_mut(), Ordering::SeqCst);
        GRAB_THREAD_ID.store(0, Ordering::SeqCst);
        unsafe {
            let _ = raw_ffi::KillTimer(self.hwnd, VERIFY_TIMER_ID);
            let _ = register_raw_device(
                raw_ffi::HID_USAGE_GENERIC_KEYBOARD,
                raw_ffi::RIDEV_REMOVE,
                null_mut(),
            );
            if self.mouse_registered {
                let _ = register_raw_device(
                    raw_ffi::HID_USAGE_GENERIC_MOUSE,
                    raw_ffi::RIDEV_REMOVE,
                    null_mut(),
                );
            }
            let _ = raw_ffi::DestroyWindow(self.hwnd);
            let _ = raw_ffi::UnregisterClassW(self.class_name.as_ptr(), self.h_instance);
        }
        GRAB_CALLBACK.with(|slot| *slot.borrow_mut() = None);
    }
}

pub fn grab<T>(callback: T) -> Result<(), GrabError>
where
    T: FnMut(Event) -> Option<Event> + 'static,
{
    GRAB_CALLBACK.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));

    let class_name: Vec<u16> = "MunrelRawInputSink\0".encode_utf16().collect();

    unsafe {
        let h_instance = raw_ffi::GetModuleHandleW(null());
        let wc = raw_ffi::WndClassExW {
            cb_size: size_of::<raw_ffi::WndClassExW>() as UINT,
            style: 0,
            lpfn_wnd_proc: Some(raw_wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon: null_mut(),
            h_cursor: null_mut(),
            hbr_background: null_mut(),
            lpsz_menu_name: null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: null_mut(),
        };

        if raw_ffi::RegisterClassExW(&wc) == 0 {
            let err = GetLastError();
            if err != raw_ffi::ERROR_CLASS_ALREADY_EXISTS {
                GRAB_CALLBACK.with(|slot| *slot.borrow_mut() = None);
                return Err(GrabError::KeyHookError(err));
            }
        }

        let hwnd = raw_ffi::CreateWindowExW(
            0,
            class_name.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            raw_ffi::HWND_MESSAGE,
            null_mut(),
            h_instance,
            null_mut(),
        );
        if hwnd.is_null() {
            let err = GetLastError();
            let _ = raw_ffi::UnregisterClassW(class_name.as_ptr(), h_instance);
            GRAB_CALLBACK.with(|slot| *slot.borrow_mut() = None);
            return Err(GrabError::KeyHookError(err));
        }

        if !register_raw_device(
            raw_ffi::HID_USAGE_GENERIC_KEYBOARD,
            raw_ffi::RIDEV_INPUTSINK,
            hwnd,
        ) {
            let err = GetLastError();
            let _ = raw_ffi::DestroyWindow(hwnd);
            let _ = raw_ffi::UnregisterClassW(class_name.as_ptr(), h_instance);
            GRAB_CALLBACK.with(|slot| *slot.borrow_mut() = None);
            return Err(GrabError::KeyHookError(err));
        }

        let mut guard = RawSinkGuard {
            hwnd,
            h_instance,
            class_name,
            mouse_registered: false,
        };

        GRAB_HWND.store(hwnd, Ordering::SeqCst);
        GRAB_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
        sync_mouse_registration(hwnd, &mut guard.mouse_registered);
        let _ = raw_ffi::SetTimer(hwnd, VERIFY_TIMER_ID, VERIFY_TIMER_MS, null());

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_APP_STOP {
                break;
            }
            if msg.message == WM_APP_SYNC_MOUSE {
                sync_mouse_registration(hwnd, &mut guard.mouse_registered);
                continue;
            }
            if msg.message == WM_APP_REHOOK {
                re_register_devices(hwnd, &mut guard.mouse_registered);
                continue;
            }
            if msg.message == raw_ffi::WM_TIMER && msg.wParam == VERIFY_TIMER_ID {
                let kb_ok = raw_device_owned_by(hwnd, raw_ffi::HID_USAGE_GENERIC_KEYBOARD);
                let mouse_ok = !guard.mouse_registered
                    || raw_device_owned_by(hwnd, raw_ffi::HID_USAGE_GENERIC_MOUSE);
                if !kb_ok || !mouse_ok {
                    re_register_devices(hwnd, &mut guard.mouse_registered);
                }
                continue;
            }
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// Whether `key` is physically down right now per Windows async key state.
///
/// Used to drop stale held keys whose key-up was missed behind UAC prompts,
/// elevated windows, lock screen, or sleep. Returns `None` for keys with no
/// Windows virtual-key code.
pub fn key_is_down(key: Key) -> Option<bool> {
    let code = code_from_key(key)?;
    let state = unsafe { GetAsyncKeyState(i32::from(code)) };
    Some((state as u16 & 0x8000) != 0)
}

/// Live health of the Windows Raw Input sink, for a watchdog.
#[derive(Debug, Clone, Copy)]
pub struct WinHookStatus {
    /// A grab message loop is currently running.
    pub armed: bool,
    /// Total Raw Input callbacks observed by `grab` (keyboard + mouse buttons).
    pub hook_events: u64,
    /// Total Raw Input keyboard packets observed by `grab`.
    pub key_hook_events: u64,
    /// Whether Windows async key state reports at least one keyboard key currently down.
    pub any_key_down: bool,
    /// Whether the grab sink window currently owns raw keyboard input for this process.
    pub raw_keyboard_owned: bool,
    /// `LASTINPUTINFO.dwTime` from `GetLastInputInfo`, if available.
    pub system_last_input_tick: Option<u32>,
}

fn any_keyboard_key_down() -> bool {
    // Check standard keyboard virtual-key codes (0x08 Backspace ..= 0xC0 OEM3 and
    // 0xDB..=0xDF OEM4..8) so mouse buttons (0x01..=0x06) and gamepad VKs
    // (0xC3..=0xDA) are excluded.
    (0x08..=0xC0)
        .chain(0xDB..=0xDF)
        .any(|vk| (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0)
}

pub fn win_hook_status() -> WinHookStatus {
    let hwnd = GRAB_HWND.load(Ordering::SeqCst);
    let armed = GRAB_THREAD_ID.load(Ordering::SeqCst) != 0 && !hwnd.is_null();
    let hook_events = HOOK_EVENT_COUNT.load(Ordering::Relaxed);
    let key_hook_events = KEY_HOOK_EVENT_COUNT.load(Ordering::Relaxed);
    let any_key_down = any_keyboard_key_down();
    let raw_keyboard_owned =
        armed && unsafe { raw_device_owned_by(hwnd, raw_ffi::HID_USAGE_GENERIC_KEYBOARD) };
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as UINT,
        dwTime: 0,
    };
    let system_last_input_tick = if unsafe { GetLastInputInfo(&mut lii) } != 0 {
        Some(lii.dwTime)
    } else {
        None
    };
    WinHookStatus {
        armed,
        hook_events,
        key_hook_events,
        any_key_down,
        raw_keyboard_owned,
        system_last_input_tick,
    }
}

/// Ask the grab thread to re-register its Raw Input sinks. Returns whether the
/// request was posted to a live grab window.
pub fn win_request_rehook() -> bool {
    let hwnd = GRAB_HWND.load(Ordering::SeqCst);
    if hwnd.is_null() {
        return false;
    }
    unsafe { raw_ffi::PostMessageW(hwnd, WM_APP_REHOOK, 0, 0) != 0 }
}

/// Enable or disable Raw Input mouse button capture on the Windows grab sink.
pub fn win_set_mouse_capture(enabled: bool) {
    let prev = WANT_MOUSE_INPUT.swap(enabled, Ordering::SeqCst);
    if prev == enabled {
        return;
    }
    let hwnd = GRAB_HWND.load(Ordering::SeqCst);
    if !hwnd.is_null() {
        unsafe {
            raw_ffi::PostMessageW(hwnd, WM_APP_SYNC_MOUSE, 0, 0);
        }
    }
}

/// Ask the Windows grab message loop to exit cleanly.
pub fn win_stop_grab() {
    let hwnd = GRAB_HWND.load(Ordering::SeqCst);
    if !hwnd.is_null() {
        unsafe {
            raw_ffi::PostMessageW(hwnd, WM_APP_STOP, 0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_raw_keyboard_with, decode_raw_mouse_buttons, raw_ffi};
    use crate::rdev::{Button, EventType, Key};
    use std::mem::size_of;

    #[test]
    fn raw_ffi_layouts_match_win32_abi() {
        assert_eq!(size_of::<raw_ffi::RawKeyboard>(), 16);
        assert_eq!(size_of::<raw_ffi::RawMouse>(), 24);
        let mouse = raw_ffi::RawMouse {
            us_flags: 0,
            _pad: 0,
            us_button_flags: 0,
            us_button_data: 0,
            ul_raw_buttons: 0,
            l_last_x: 0,
            l_last_y: 0,
            ul_extra_information: 0,
        };
        let base = &mouse as *const raw_ffi::RawMouse as usize;
        let btn_flags = &mouse.us_button_flags as *const u16 as usize;
        assert_eq!(btn_flags - base, 4);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<raw_ffi::RawInputHeader>(), 24);
            assert_eq!(size_of::<raw_ffi::WndClassExW>(), 80);
            assert_eq!(size_of::<raw_ffi::RawInputDevice>(), 16);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(size_of::<raw_ffi::RawInputHeader>(), 16);
            assert_eq!(size_of::<raw_ffi::WndClassExW>(), 48);
            assert_eq!(size_of::<raw_ffi::RawInputDevice>(), 12);
        }
    }

    #[test]
    fn resolves_left_and_right_alt_including_altgr() {
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_MENU, 0x38, raw_ffi::RI_KEY_E0, |_| 0),
            Some(EventType::KeyPress(Key::AltGr))
        );
        assert_eq!(
            decode_raw_keyboard_with(
                raw_ffi::VK_MENU,
                0x38,
                raw_ffi::RI_KEY_E0 | raw_ffi::RI_KEY_BREAK,
                |_| 0
            ),
            Some(EventType::KeyRelease(Key::AltGr))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_MENU, 0x38, 0, |_| 0),
            Some(EventType::KeyPress(Key::Alt))
        );
    }

    #[test]
    fn resolves_left_and_right_shift_with_fallback_mapper() {
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_SHIFT, 0x36, 0, |_| 0),
            Some(EventType::KeyPress(Key::ShiftRight))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_SHIFT, 0x2A, raw_ffi::RI_KEY_BREAK, |_| 0),
            Some(EventType::KeyRelease(Key::ShiftLeft))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_SHIFT, 0x54, 0, |_| u32::from(raw_ffi::VK_RSHIFT)),
            Some(EventType::KeyPress(Key::ShiftRight))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_SHIFT, 0x54, 0, |_| 0),
            Some(EventType::KeyPress(Key::ShiftLeft))
        );
    }

    #[test]
    fn resolves_ctrl_and_ignores_e1_prefix() {
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_CONTROL, 0x1D, raw_ffi::RI_KEY_E0, |_| 0),
            Some(EventType::KeyPress(Key::ControlRight))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_CONTROL, 0x1D, 0, |_| 0),
            Some(EventType::KeyPress(Key::ControlLeft))
        );
        assert_eq!(
            decode_raw_keyboard_with(raw_ffi::VK_CONTROL, 0x1D, raw_ffi::RI_KEY_E1, |_| 0),
            None
        );
    }

    #[test]
    fn drops_altgr_phantom_ctrl_and_overrun_codes() {
        assert_eq!(
            decode_raw_keyboard_with(
                raw_ffi::VK_CONTROL,
                raw_ffi::ALTGR_PHANTOM_CTRL_MAKE_CODE,
                0,
                |_| 0
            ),
            None
        );
        assert_eq!(
            decode_raw_keyboard_with(
                raw_ffi::VK_LCONTROL,
                raw_ffi::ALTGR_PHANTOM_CTRL_MAKE_CODE,
                0,
                |_| 0
            ),
            None
        );
        assert_eq!(decode_raw_keyboard_with(0xFF, 0x2A, 0, |_| 0), None);
        assert_eq!(decode_raw_keyboard_with(0, 0, 0, |_| 0), None);
    }

    #[test]
    fn passes_regular_keys_and_decodes_mouse_buttons() {
        assert_eq!(
            decode_raw_keyboard_with(65, 0x1E, 0, |_| 0),
            Some(EventType::KeyPress(Key::KeyA))
        );
        assert_eq!(
            decode_raw_keyboard_with(83, 0x1F, raw_ffi::RI_KEY_BREAK, |_| 0),
            Some(EventType::KeyRelease(Key::KeyS))
        );

        assert!(decode_raw_mouse_buttons(0).is_empty());
        assert_eq!(
            decode_raw_mouse_buttons(raw_ffi::RI_MOUSE_MIDDLE_BUTTON_DOWN),
            vec![EventType::ButtonPress(Button::Middle)]
        );
        assert_eq!(
            decode_raw_mouse_buttons(raw_ffi::RI_MOUSE_BUTTON_4_UP),
            vec![EventType::ButtonRelease(Button::Unknown(1))]
        );
        assert_eq!(
            decode_raw_mouse_buttons(
                raw_ffi::RI_MOUSE_BUTTON_5_DOWN | raw_ffi::RI_MOUSE_LEFT_BUTTON_UP
            ),
            vec![
                EventType::ButtonRelease(Button::Left),
                EventType::ButtonPress(Button::Unknown(2)),
            ]
        );
    }
}
