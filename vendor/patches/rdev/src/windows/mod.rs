extern crate winapi;

mod common;
mod display;
#[cfg(feature = "unstable_grab")]
mod grab;
mod keyboard;
mod keycodes;
mod listen;
mod simulate;

pub use crate::windows::display::display_size;
#[cfg(feature = "unstable_grab")]
pub use crate::windows::grab::{
    grab, key_is_down, win_hook_status, win_request_rehook, win_set_mouse_capture, win_stop_grab,
    WinHookStatus, HOOK_REINSTALL_COUNT,
};
pub use crate::windows::keyboard::Keyboard;
pub use crate::windows::listen::listen;
pub use crate::windows::simulate::simulate;
