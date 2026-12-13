// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! # munrel-tray — an app that lives in the menu bar
//!
//! A dictation app has to keep running with no window: the global shortcut,
//! the take in flight and the paste all happen while the user works
//! elsewhere. This crate gives such an app its three pieces of OS presence:
//!
//! * the **status item** (macOS menu bar, Windows notification area): a left
//!   click asks the host to open its main window ([`TrayEvent::Primary`]), a
//!   right click shows the host's menu and reports the chosen entry
//!   ([`TrayEvent::Menu`]). An app that draws its own popover instead of a
//!   native menu installs the icon with [`Tray::install_popover`]: a left
//!   click is [`PopoverEvent::Primary`], a right click
//!   [`PopoverEvent::Secondary`] with the icon's place on screen
//!   ([`Anchor`]), and [`popover_origin`] says where the popover goes;
//! * the **Dock rule**: the app has a Dock icon (and a ⌘Tab entry) only while
//!   one of its windows is open. [`DockPolicy`] tracks the open windows and
//!   says when the visibility flips; [`set_dock_visible`] applies it
//!   (macOS activation policy *regular* ↔ *accessory*). On Windows a hidden
//!   window already has no taskbar button, so there is nothing to apply;
//! * the **icon**, drawn in code ([`icon::microphone`]) so no image asset has
//!   to be shipped or licensed.
//!
//! Everything that decides something (menu model, Dock transitions, icon
//! pixels) is plain data and unit-tested; the platform part only forwards.
//! The host owns its labels (already translated) and its actions.

pub mod exit_cleanup;
pub mod icon;
mod platform;

use std::collections::BTreeSet;

pub use platform::{
    activate_app, set_dock_icon, set_dock_visible, set_dock_visible_in_background,
    watch_outside_clicks, OutsideClicks, Tray,
};

/// One line of the status item's menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuEntry {
    /// A clickable line. `id` comes back in [`TrayEvent::Menu`].
    Item {
        id: String,
        label: String,
        enabled: bool,
    },
    Separator,
}

impl MenuEntry {
    pub fn item(id: impl Into<String>, label: impl Into<String>) -> Self {
        MenuEntry::Item {
            id: id.into(),
            label: label.into(),
            enabled: true,
        }
    }

    pub fn disabled(id: impl Into<String>, label: impl Into<String>) -> Self {
        MenuEntry::Item {
            id: id.into(),
            label: label.into(),
            enabled: false,
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            MenuEntry::Item { id, .. } => Some(id),
            MenuEntry::Separator => None,
        }
    }
}

/// What the user did with the status item. Delivered on the thread the OS
/// reports it on (the main thread on macOS): hop to the UI loop before
/// touching windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    /// Left click on the icon: open (or bring back) the main window.
    Primary,
    /// A menu entry was chosen.
    Menu(String),
}

/// What the user did with a status item installed in popover mode
/// ([`Tray::install_popover`]): no native menu, the host draws its own.
/// Delivered like [`TrayEvent`] (hop to the UI loop first).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopoverEvent {
    /// Left click, with the icon's place on screen (`None` when the platform
    /// did not say): the Munrel apps open their popover there too.
    Primary(Option<Anchor>),
    /// Right click: open or close the host's popover under the icon.
    /// `None` when the platform did not say where the icon is.
    Secondary(Option<Anchor>),
}

/// The icon's rectangle on screen, in physical pixels, origin at the top
/// left of the main screen (as the OS reports it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A screen's usable area, in the same physical pixels as [`Anchor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Gap between the icon and the popover, in physical pixels.
pub const POPOVER_GAP: f64 = 6.0;

/// Where a popover of `size` (width, height, physical pixels) goes for an
/// icon at `anchor`: under the icon with its right edge on the icon's right
/// edge (macOS menu bar, a taskbar at the top), or above the icon when the
/// icon sits in the lower half of the screen (Windows taskbar at the
/// bottom). Kept inside `screen` when it is known; without it, an icon
/// whose top is lower than the popover is tall counts as a bottom bar.
pub fn popover_origin(anchor: Anchor, size: (f64, f64), screen: Option<Screen>) -> (f64, f64) {
    let (width, height) = size;
    let below = match screen {
        Some(s) => anchor.y + anchor.height / 2.0 < s.y + s.height / 2.0,
        None => anchor.y < height,
    };
    let mut x = anchor.x + anchor.width - width;
    let mut y = if below {
        anchor.y + anchor.height + POPOVER_GAP
    } else {
        anchor.y - height - POPOVER_GAP
    };
    if let Some(s) = screen {
        x = x.min(s.x + s.width - width).max(s.x);
        y = y.min(s.y + s.height - height).max(s.y);
    }
    (x.round(), y.round())
}

/// Which of the host's windows are open, and therefore whether the app shows
/// in the Dock. Window ids are the host's own names.
#[derive(Debug, Default, Clone)]
pub struct DockPolicy {
    open: BTreeSet<String>,
}

impl DockPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// The Dock icon is there while at least one window is open.
    pub fn dock_visible(&self) -> bool {
        !self.open.is_empty()
    }

    /// A window was shown. `Some(true)` when the Dock icon must now appear.
    pub fn shown(&mut self, window: &str) -> Option<bool> {
        let before = self.dock_visible();
        self.open.insert(window.to_owned());
        (self.dock_visible() != before).then_some(true)
    }

    /// A window was closed or hidden. `Some(false)` when the Dock icon must
    /// now go away.
    pub fn hidden(&mut self, window: &str) -> Option<bool> {
        let before = self.dock_visible();
        self.open.remove(window);
        (self.dock_visible() != before).then_some(false)
    }
}

/// The menu entries must have distinct ids, or a click could not be told
/// apart. Checked by the platform layer before a menu is built.
pub fn duplicate_id(entries: &[MenuEntry]) -> Option<&str> {
    let mut seen = BTreeSet::new();
    entries
        .iter()
        .filter_map(MenuEntry::id)
        .find(|id| !seen.insert(*id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dock_icon_follows_the_open_windows() {
        let mut dock = DockPolicy::new();
        assert!(!dock.dock_visible(), "an app starts in the menu bar only");
        assert_eq!(dock.shown("main"), Some(true));
        // A second window does not change anything.
        assert_eq!(dock.shown("settings"), None);
        // Showing the same window twice is idempotent.
        assert_eq!(dock.shown("main"), None);
        assert_eq!(dock.hidden("main"), None, "settings is still open");
        assert_eq!(dock.hidden("settings"), Some(false));
        // Hiding a window that is not open changes nothing.
        assert_eq!(dock.hidden("main"), None);
        assert!(!dock.dock_visible());
    }

    #[test]
    fn duplicate_menu_ids_are_found() {
        let entries = vec![
            MenuEntry::item("open", "Open"),
            MenuEntry::Separator,
            MenuEntry::item("quit", "Quit"),
        ];
        assert_eq!(duplicate_id(&entries), None);
        let mut twice = entries.clone();
        twice.push(MenuEntry::disabled("open", "Again"));
        assert_eq!(duplicate_id(&twice), Some("open"));
    }

    const ICON: Anchor = Anchor {
        x: 2000.0,
        y: 0.0,
        width: 44.0,
        height: 48.0,
    };

    #[test]
    fn the_popover_hangs_under_a_menu_bar_icon_right_aligned() {
        let screen = Screen {
            x: 0.0,
            y: 0.0,
            width: 2560.0,
            height: 1600.0,
        };
        let (x, y) = popover_origin(ICON, (600.0, 900.0), Some(screen));
        assert_eq!(x, 2044.0 - 600.0);
        assert_eq!(y, 48.0 + POPOVER_GAP);
        // Unknown screen: same place.
        assert_eq!(popover_origin(ICON, (600.0, 900.0), None), (x, y));
    }

    #[test]
    fn the_popover_stays_on_screen() {
        let screen = Screen {
            x: 0.0,
            y: 0.0,
            width: 2560.0,
            height: 1600.0,
        };
        let left = Anchor { x: 10.0, ..ICON };
        assert_eq!(popover_origin(left, (600.0, 900.0), Some(screen)).0, 0.0);
        // A second screen on the left (negative coordinates).
        let other = Screen {
            x: -1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let icon = Anchor { x: -1900.0, ..ICON };
        assert_eq!(popover_origin(icon, (600.0, 900.0), Some(other)).0, -1920.0);
    }

    #[test]
    fn a_bottom_taskbar_icon_opens_the_popover_above() {
        let screen = Screen {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let icon = Anchor {
            x: 1700.0,
            y: 1040.0,
            width: 40.0,
            height: 40.0,
        };
        let (x, y) = popover_origin(icon, (450.0, 700.0), Some(screen));
        assert_eq!(x, 1740.0 - 450.0);
        assert_eq!(y, 1040.0 - 700.0 - POPOVER_GAP);
        // Without the screen: an icon lower than the popover is tall is a bottom bar.
        assert_eq!(popover_origin(icon, (450.0, 700.0), None).1, y);
    }

    #[test]
    fn entries_expose_their_id() {
        assert_eq!(MenuEntry::item("a", "A").id(), Some("a"));
        assert_eq!(MenuEntry::Separator.id(), None);
        assert!(matches!(
            MenuEntry::disabled("b", "B"),
            MenuEntry::Item { enabled: false, .. }
        ));
    }
}
