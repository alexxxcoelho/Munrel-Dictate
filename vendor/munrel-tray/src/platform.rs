// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The OS side: the status item (through `tray-icon`) and the macOS
//! activation policy. Nothing here decides anything.

use crate::{MenuEntry, PopoverEvent, TrayEvent};

/// The installed status item. Keep it alive for as long as the icon must
/// stay: dropping it removes the icon. Not `Send`: create, keep and update it
/// on the UI (main) thread, with the event loop running.
pub struct Tray {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    icon: tray_icon::TrayIcon,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod imp {
    use std::sync::Arc;

    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    use super::Tray;
    use crate::icon;
    use crate::{Anchor, MenuEntry, PopoverEvent, TrayEvent};

    fn menu(entries: &[MenuEntry]) -> Result<Menu, String> {
        if let Some(id) = crate::duplicate_id(entries) {
            return Err(format!("duplicate menu id: {id}"));
        }
        let menu = Menu::new();
        for entry in entries {
            match entry {
                MenuEntry::Item { id, label, enabled } => {
                    let item = MenuItem::with_id(MenuId::new(id), label, *enabled, None);
                    menu.append(&item).map_err(|e| e.to_string())?;
                }
                MenuEntry::Separator => {
                    menu.append(&PredefinedMenuItem::separator())
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(menu)
    }

    pub fn install(
        tooltip: &str,
        entries: &[MenuEntry],
        on_event: impl Fn(TrayEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        let style = icon::platform_style();
        let (rgba, width, height) = icon::logo(style);
        let image = Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())?;
        let on_event: Arc<dyn Fn(TrayEvent) + Send + Sync> = Arc::new(on_event);

        let clicks = on_event.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                clicks(TrayEvent::Primary);
            }
        }));
        let choices = on_event;
        let _previous = MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            choices(TrayEvent::Menu(event.id().as_ref().to_owned()));
        })));

        let builder = TrayIconBuilder::new();
        // macOS tints a template icon for the menu bar's appearance itself.
        // Template icons (tinted by the menu bar) exist on macOS only.
        #[cfg(target_os = "macos")]
        let builder = if style == icon::Style::Template {
            builder.with_icon_templated(image)
        } else {
            builder.with_icon(image)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = {
            let _ = &style;
            builder.with_icon(image)
        };
        let icon = builder
            .with_tooltip(tooltip)
            .with_menu(Box::new(menu(entries)?))
            // Left click opens the window; the menu is for the right click.
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Tray { icon })
    }

    /// The status item with no native menu: both clicks go to the host.
    pub fn install_popover(
        tooltip: &str,
        on_event: impl Fn(PopoverEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        let style = icon::platform_style();
        let (rgba, width, height) = icon::logo(style);
        let image = Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())?;
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                let anchor = (rect.size.width > 0 && rect.size.height > 0).then(|| Anchor {
                    x: rect.position.x,
                    y: rect.position.y,
                    width: f64::from(rect.size.width),
                    height: f64::from(rect.size.height),
                });
                match button {
                    MouseButton::Left => on_event(PopoverEvent::Primary(anchor)),
                    MouseButton::Right => on_event(PopoverEvent::Secondary(anchor)),
                    _ => {}
                }
            }
        }));
        let builder = TrayIconBuilder::new();
        // Template icons (tinted by the menu bar) exist on macOS only.
        #[cfg(target_os = "macos")]
        let builder = if style == icon::Style::Template {
            builder.with_icon_templated(image)
        } else {
            builder.with_icon(image)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = {
            let _ = &style;
            builder.with_icon(image)
        };
        let icon = builder
            .with_tooltip(tooltip)
            // No menu: the right click is the host's popover.
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Tray { icon })
    }

    impl Tray {
        /// Replace the menu (labels that follow the app's state).
        pub fn set_menu(&self, entries: &[MenuEntry]) -> Result<(), String> {
            self.icon.set_menu(Some(Box::new(menu(entries)?)));
            Ok(())
        }

        pub fn set_tooltip(&self, tooltip: &str) {
            if let Err(error) = self.icon.set_tooltip(Some(tooltip)) {
                eprintln!("tray: tooltip not set: {error}");
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    use super::Tray;
    use crate::{MenuEntry, PopoverEvent, TrayEvent};

    pub fn install(
        _tooltip: &str,
        _entries: &[MenuEntry],
        _on_event: impl Fn(TrayEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        Err("no status item on this platform".into())
    }

    pub fn install_popover(
        _tooltip: &str,
        _on_event: impl Fn(PopoverEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        Err("no status item on this platform".into())
    }

    impl Tray {
        pub fn set_menu(&self, _entries: &[MenuEntry]) -> Result<(), String> {
            Ok(())
        }

        pub fn set_tooltip(&self, _tooltip: &str) {}
    }
}

impl Tray {
    /// Put the icon in the menu bar / notification area. Call it once the
    /// UI event loop is running, on the main thread; `on_event` may be called
    /// on another thread.
    pub fn install(
        tooltip: &str,
        entries: &[MenuEntry],
        on_event: impl Fn(TrayEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        imp::install(tooltip, entries, on_event)
    }

    /// Put the icon in the menu bar / notification area with no native
    /// menu: a left click is [`PopoverEvent::Primary`], a right click
    /// [`PopoverEvent::Secondary`] with the icon's rectangle, for a popover
    /// the host draws itself. Same threading rules as [`Tray::install`].
    pub fn install_popover(
        tooltip: &str,
        on_event: impl Fn(PopoverEvent) + Send + Sync + 'static,
    ) -> Result<Tray, String> {
        imp::install_popover(tooltip, on_event)
    }
}

/// Bring the app to the front without touching its Dock rule (macOS, main
/// thread): a window shown by an app that lives in the menu bar only gets the
/// keyboard (and later loses it, which closes a popover) once the app is
/// active. Elsewhere a no-op.
pub fn activate_app() {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::NSApplication;

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated, unused_unsafe)]
        unsafe {
            app.activateIgnoringOtherApps(true);
        }
    }
}

/// The watch of [`watch_outside_clicks`]; dropping it stops it.
pub struct OutsideClicks {
    #[cfg(target_os = "macos")]
    monitor: objc2::rc::Retained<objc2::runtime::AnyObject>,
}

#[cfg(target_os = "macos")]
impl Drop for OutsideClicks {
    fn drop(&mut self) {
        // SAFETY: `monitor` is what `addGlobalMonitor…` returned, removed once.
        #[allow(unused_unsafe)]
        unsafe {
            objc2_app_kit::NSEvent::removeMonitor(&self.monitor);
        }
    }
}

/// Calls `on_click` (main thread) on every mouse button pressed outside this
/// app's windows: what closes a popover. Losing the focus is not enough, a
/// popover opened from the menu bar does not always get it. macOS only; `None`
/// elsewhere. Mouse events need no accessibility permission.
pub fn watch_outside_clicks(on_click: impl Fn() + 'static) -> Option<OutsideClicks> {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSEvent, NSEventMask};

        let handler = block2::RcBlock::new(move |_event: std::ptr::NonNull<NSEvent>| on_click());
        let mask =
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &handler)
            .map(|monitor| OutsideClicks { monitor })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = on_click;
        None
    }
}

/// Show or hide the app's Dock icon (and its ⌘Tab entry). macOS only, main
/// thread only; elsewhere a no-op (a hidden window already has no taskbar
/// button on Windows). Showing it also brings the app to the front, so the
/// window that was just opened is not left behind another app.
pub fn set_dock_visible(visible: bool) {
    apply_dock(visible, true);
}

/// As [`set_dock_visible`], without bringing the app to the front: a window
/// restored in the background (after a dictation) gets its Dock icon back
/// while the app the text was pasted into keeps the focus.
pub fn set_dock_visible_in_background(visible: bool) {
    apply_dock(visible, false);
}

fn apply_dock(visible: bool, activate: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("tray: Dock visibility changed off the main thread; ignored");
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let policy = if visible {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        };
        #[allow(unused_unsafe)]
        let applied = unsafe { app.setActivationPolicy(policy) };
        if !applied {
            eprintln!("tray: activation policy not applied");
        }
        if visible && activate {
            #[allow(deprecated, unused_unsafe)]
            unsafe {
                app.activateIgnoringOtherApps(true);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (visible, activate);
    }
}

/// The Dock icon of an unbundled binary (`cargo run`): macOS shows a generic
/// « exec » icon until the app sets one; a bundle brings its own `AppIcon`
/// and needs no call. `icns` = the bytes of the app's `.icns`. Main thread
/// only; elsewhere a no-op.
pub fn set_dock_icon(icns: &'static [u8]) {
    #[cfg(target_os = "macos")]
    {
        use objc2::{AllocAnyThread, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::NSData;

        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("tray: Dock icon set off the main thread; ignored");
            return;
        };
        let data = NSData::with_bytes(icns);
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
            eprintln!("tray: the Dock icon could not be read");
            return;
        };
        #[allow(unused_unsafe)]
        unsafe {
            NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = icns;
}
