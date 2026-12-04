// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Munrel Dictate — local, offline dictation.
//!
//! The app is three layers: `core` (pure rules and file formats, unit-tested),
//! `backend` (the shared Munrel engine crates plus the app's state), and the
//! windows: `app` (which window shows when, the menu bar icon), `first_run`
//! (the shared onboarding), `main_window`, `settings_window`, `popover` and
//! `notch`. The generated UI types live at this crate root
//! through `include_modules!`.

slint::include_modules!();

pub mod app;
pub mod backend;
pub mod core;
pub mod first_run;
pub mod i18n;
pub mod main_window;
pub mod notch;
pub mod popover;
pub mod settings_panels;
pub mod settings_window;

pub use app::VERSION;

/// Select a renderer, build the backend, then run the window.
///
/// Skia is preferred for subpixel glyph placement; the default renderer is the
/// fallback on a machine where Skia is not compiled in.
pub fn run() -> Result<(), slint::PlatformError> {
    if let Err(error) = backend_selector().renderer_name("skia".into()).select() {
        eprintln!("skia renderer unavailable ({error}); falling back to the default renderer");
        backend_selector().select()?;
    }
    app::run()
}

/// How the next native window is created (macOS title bar).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chrome {
    Native,
    /// No title, no traffic lights (the onboarding).
    Splash,
    /// The traffic lights over the window's own top bar, no title (Settings).
    Unified,
    /// As Munrel's main window (`Chrome::Overlay`): the traffic lights and
    /// the OS-drawn title over the window's own top bar, so the title sits
    /// on the traffic lights' line.
    Titled,
}

thread_local! {
    static NEXT: std::cell::Cell<Chrome> = const { std::cell::Cell::new(Chrome::Native) };
}

/// Creates one window as a splash screen: on macOS no title and no traffic
/// lights (the onboarding draws its own « – » and « × »), still dragged by its
/// top strip, rounded and shadowed — the desktop's `Chrome::Splash`. winit
/// only takes this at creation, and a Slint window creates its native window
/// inside `::new()`, so the flag is set around that one call.
pub fn as_splash<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Splash, create)
}

/// Creates one window whose top bar is its own: on macOS a transparent title
/// bar, no title, the traffic lights drawn over the window's top bar.
pub fn as_unified<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Unified, create)
}

/// Creates one window as Munrel's main window: a transparent title bar, the
/// traffic lights and the OS-drawn title over the window's own top bar.
pub fn as_titled<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Titled, create)
}

fn with_chrome<T>(
    chrome: Chrome,
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    NEXT.with(|next| next.set(chrome));
    let created = create();
    NEXT.with(|next| next.set(Chrome::Native));
    created
}

#[cfg(target_os = "macos")]
fn backend_selector() -> slint::BackendSelector {
    use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
    slint::BackendSelector::new().with_winit_window_attributes_hook(|attributes| {
        match NEXT.with(|next| next.get()) {
            Chrome::Splash => attributes
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true)
                .with_titlebar_buttons_hidden(true)
                .with_has_shadow(true),
            Chrome::Unified => attributes
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true),
            Chrome::Titled => attributes
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true),
            Chrome::Native => attributes,
        }
    })
}

#[cfg(not(target_os = "macos"))]
fn backend_selector() -> slint::BackendSelector {
    slint::BackendSelector::new()
}
