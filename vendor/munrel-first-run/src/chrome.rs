// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Window chrome where the OS draws none (Windows, Linux).
//!
//! macOS keeps its own: the traffic lights over each window's top bar. On
//! Windows the Munrel apps draw the frame themselves: no system
//! title bar, the window's top bar moves it and carries « – » « □ » « × »
//! (`ui/munrel/molecules/window-chrome.slint`).
//!
//! * [`CUSTOM`] — this platform draws its own frame;
//! * [`act`] — what the Slint `WindowChrome.act(…)` asks of the window;
//! * [`window_chrome!`](crate::window_chrome) — wires one window's
//!   `WindowChrome` global (each window has its own copy);
//! * [`attributes`] — the native window as it is created (frame shadow,
//!   rounded corners, the `.exe` icon, kept out of the taskbar or not).

/// This platform draws its own window frame (everything but macOS).
pub const CUSTOM: bool = cfg!(not(target_os = "macos"));

/// The resource id of the application icon each app embeds in its `.exe`
/// (`build.rs`: `1 ICON "….ico"`), for the title bar and the taskbar.
pub const ICON_RESOURCE: u16 = 1;

/// What a native window is, as it is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    /// An ordinary window (main, settings, sign-in, onboarding): in the
    /// taskbar, with the app's icon; on Windows a shadow and rounded corners
    /// once its system frame is gone.
    App,
    /// A floating surface (notch, bubbles, popover, overlays): never in the
    /// taskbar, no frame shadow (it draws its own shape).
    Tool,
}

/// `WindowChrome.act(action)`: "drag" (the OS move loop, from a press in the
/// top bar), "minimize", "maximize" (toggles), "close" (the same path as the
/// OS close button: the window's `on_close_requested` decides).
pub fn act(window: &slint::Window, action: &str) {
    match action {
        "drag" => drag(window),
        "minimize" => window.set_minimized(true),
        "maximize" => window.set_maximized(!window.is_maximized()),
        "close" => window.dispatch_event(slint::platform::WindowEvent::CloseRequested),
        _ => {}
    }
}

/// Puts a window the user just asked for in front: out of the taskbar if it
/// was minimised, then focused. On Windows `show()` alone leaves a window
/// that already exists (or one opened from another of the app's windows)
/// where it is, which can be under the window whose button opened it.
pub fn raise(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    if window.is_minimized() {
        window.set_minimized(false);
    }
    let _ = window.with_winit_window(|winit| winit.focus_window());
}

fn drag(window: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    let _ = window.with_winit_window(|winit| winit.drag_window());
}

/// The native window's attributes, by kind. Call it from the app's
/// `with_winit_window_attributes_hook`. Windows only: elsewhere unchanged.
pub fn attributes(
    attributes: slint::winit_030::winit::window::WindowAttributes,
    frame: Frame,
) -> slint::winit_030::winit::window::WindowAttributes {
    #[cfg(windows)]
    {
        use slint::winit_030::winit::platform::windows::{
            CornerPreference, IconExtWindows, WindowAttributesExtWindows,
        };
        use slint::winit_030::winit::window::Icon;
        // Without an icon of its own, a window shows Windows' blank one in
        // the taskbar: the icon the build embedded in the `.exe`.
        let icon = Icon::from_resource(ICON_RESOURCE, None).ok();
        let attributes = attributes
            .with_window_icon(icon.clone())
            .with_taskbar_icon(icon);
        match frame {
            Frame::App => attributes
                .with_undecorated_shadow(true)
                .with_corner_preference(CornerPreference::Round),
            Frame::Tool => attributes.with_skip_taskbar(true),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = frame;
        attributes
    }
}

/// Wires one window's `WindowChrome` global: tells it whether it draws its
/// own frame ([`CUSTOM`]) and routes its actions to [`act`]. The global type
/// is the app's own (each app compiles the Slint sources into its interface).
///
/// ```ignore
/// munrel_first_run::window_chrome!(window, WindowChrome);
/// ```
#[macro_export]
macro_rules! window_chrome {
    ($window:expr, $Chrome:ty) => {{
        use slint::ComponentHandle as _;
        let window = &$window;
        let chrome = window.global::<$Chrome>();
        chrome.set_custom($crate::chrome::CUSTOM);
        let weak = window.as_weak();
        chrome.on_act(move |action| {
            if let Some(window) = weak.upgrade() {
                $crate::chrome::act(window.window(), &action);
            }
        });
    }};
}
