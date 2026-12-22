// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Delivery of a finished dictation: clipboard and auto-paste.
//!
//! Delivery of a finished dictation: clipboard and auto-paste. The clipboard
//! is written with `arboard`, then Cmd+V is sent as two CGEvents with the
//! Command flag stamped (macOS), or Ctrl+V through enigo (Windows/Linux),
//! after waiting up to 150 ms for the user's own modifiers to be released.
//!
//! Focus: a capture surface that never takes focus keeps the paste in the app
//! the user dictated into. A host whose capture surface DOES activate the app
//! on click tracks the last other frontmost app with [`note_frontmost`] and
//! sets [`DeliveryOptions::return_focus`]: before the paste, if this process
//! is frontmost, that app is activated again (macOS and Windows).
//!
//! Clipboard: [`deliver`] leaves the text on the clipboard (a paste goes
//! through it). A host whose "copy" switch can be off calls
//! [`deliver_preserving_clipboard`] instead: when it pastes without copying,
//! the previous clipboard content (text or image) is put back once the target
//! app has read the paste.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeliveryOptions {
    /// Copy the text to the clipboard.
    pub auto_copy: bool,
    /// Paste the text into the focused app (after copying it).
    pub auto_paste: bool,
    /// Before pasting, if this process is the frontmost app, activate the
    /// last other app seen by [`note_frontmost`] (macOS; no-op elsewhere).
    #[serde(default)]
    pub return_focus: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryOutcome {
    pub copied: bool,
    pub pasted: bool,
    pub error: Option<String>,
}

/// Put `text` on the clipboard and/or paste it into the focused app.
/// Blocking (up to ~200 ms); call it off the UI thread.
pub fn deliver(text: &str, options: DeliveryOptions) -> DeliveryOutcome {
    let mut outcome = DeliveryOutcome::default();
    if text.trim().is_empty() || !(options.auto_copy || options.auto_paste) {
        return outcome;
    }
    // A paste reads the clipboard, so auto-paste implies the copy.
    match copy_text(text) {
        Ok(()) => outcome.copied = true,
        Err(error) => {
            outcome.error = Some(error);
            return outcome;
        }
    }
    if options.auto_paste {
        if options.return_focus {
            paste::hand_back_focus();
        }
        wait_for_modifiers_release(std::time::Duration::from_millis(150));
        match paste::simulate_paste() {
            Ok(()) => outcome.pasted = true,
            Err(error) => outcome.error = Some(error),
        }
    }
    outcome
}

/// How long the target app gets to read the clipboard after Cmd/Ctrl+V before
/// the previous content is put back. Apps read the pasteboard when they handle
/// the keystroke, a few to a few tens of milliseconds later; this leaves room
/// for a busy one.
const RESTORE_AFTER_PASTE: std::time::Duration = std::time::Duration::from_millis(300);

/// Like [`deliver`], but a paste with "copy" off does not leave the text on the
/// clipboard: the previous content (text or image; anything else is cleared)
/// comes back after the paste. With "copy" on, or without a paste, this is
/// exactly [`deliver`]. Blocking (up to ~0.5 s); call it off the UI thread.
///
/// Limits: formats other than text and image (files, rich text alone) cannot
/// be read back, so they are not restored; and when the paste itself fails,
/// the text stays on the clipboard so the user can paste it by hand.
pub fn deliver_preserving_clipboard(text: &str, options: DeliveryOptions) -> DeliveryOutcome {
    if text.trim().is_empty() || !keeps_clipboard(options) {
        return deliver(text, options);
    }
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        deliver(text, options)
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        let mut clipboard = match arboard::Clipboard::new() {
            Ok(clipboard) => clipboard,
            Err(error) => {
                return DeliveryOutcome {
                    error: Some(format!("clipboard: {error}")),
                    ..Default::default()
                }
            }
        };
        let saved = Saved::read(&mut clipboard);
        let mut outcome = deliver(text, options);
        if !outcome.copied {
            return outcome;
        }
        std::thread::sleep(RESTORE_AFTER_PASTE);
        let current = clipboard.get_text().ok();
        if should_restore(outcome.pasted, current.as_deref(), text) {
            match saved.write(&mut clipboard) {
                Ok(()) => outcome.copied = false,
                Err(error) => tracing::warn!(%error, "could not restore the previous clipboard"),
            }
        }
        outcome
    }
}

/// A paste without "copy" must not leave the dictation on the clipboard.
fn keeps_clipboard(options: DeliveryOptions) -> bool {
    options.auto_paste && !options.auto_copy
}

/// Put the previous content back only after a successful paste (a failed one
/// keeps the text for a manual paste), and only while the clipboard still
/// holds what was delivered (nobody copied something else meanwhile).
fn should_restore(pasted: bool, current: Option<&str>, delivered: &str) -> bool {
    pasted && current == Some(delivered)
}

/// The clipboard content before the paste.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
enum Saved {
    Text(String),
    Image {
        width: usize,
        height: usize,
        bytes: Vec<u8>,
    },
    /// Empty, or a format this crate cannot read back: cleared on restore.
    Nothing,
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
impl Saved {
    fn read(clipboard: &mut arboard::Clipboard) -> Self {
        if let Ok(text) = clipboard.get_text() {
            return Self::Text(text);
        }
        match clipboard.get_image() {
            Ok(image) => Self::Image {
                width: image.width,
                height: image.height,
                bytes: image.bytes.into_owned(),
            },
            Err(_) => Self::Nothing,
        }
    }

    fn write(self, clipboard: &mut arboard::Clipboard) -> Result<(), arboard::Error> {
        match self {
            Self::Text(text) => clipboard.set_text(text),
            Self::Image {
                width,
                height,
                bytes,
            } => clipboard.set_image(arboard::ImageData {
                width,
                height,
                bytes: bytes.into(),
            }),
            Self::Nothing => clipboard.clear(),
        }
    }
}

/// The text on the clipboard; empty without one, and on phones.
pub fn clipboard_text() -> String {
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .unwrap_or_default()
    }
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        String::new()
    }
}

/// Put `text` on the clipboard (no paste). Any thread.
pub fn copy_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        use objc2_foundation::NSString;
        use objc2_ui_kit::UIPasteboard;
        let pasteboard = UIPasteboard::generalPasteboard();
        let string = NSString::from_str(text);
        // SAFETY: `UIPasteboard::setString` copies the NSString onto the general pasteboard.
        unsafe {
            pasteboard.setString(Some(&string));
        }
        Ok(())
    }
    #[cfg(target_os = "android")]
    {
        let _ = text;
        Err("clipboard: unavailable on Android".into())
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text.to_owned()))
            .map_err(|error| format!("clipboard: {error}"))
    }
}

/// Put `text` on the clipboard and paste it into the app in front, as is
/// (never Enter). The caller brought the target in front. Blocking.
pub fn paste_text(text: &str) -> Result<(), String> {
    copy_text(text)?;
    wait_for_modifiers_release(std::time::Duration::from_millis(150));
    paste::simulate_paste()
}

/// Put an RGBA image (straight alpha, `width × height × 4` bytes) on the
/// clipboard and paste it into the app in front (a standalone screen
/// annotation's « Image + commentaires » output, a snip). Blocking.
pub fn paste_image(width: usize, height: usize, rgba: Vec<u8>) -> Result<(), String> {
    copy_image(width, height, rgba)?;
    wait_for_modifiers_release(std::time::Duration::from_millis(150));
    paste::simulate_paste()
}

/// Put an RGBA image on the clipboard (no paste). On macOS it goes as PNG
/// (`public.png`): arboard writes a TIFF, which a chat or a mail then keeps
/// as a `.tiff` file. Elsewhere through arboard (a DIB on Windows).
pub fn copy_image(width: usize, height: usize, rgba: Vec<u8>) -> Result<(), String> {
    if rgba.len() != width * height * 4 {
        return Err("clipboard: image size mismatch".into());
    }
    #[cfg(target_os = "macos")]
    {
        png_clipboard::set(&png_clipboard::encode(width as u32, height as u32, &rgba)?)
    }
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        let _ = (width, height, rgba);
        Err("clipboard: image copy unavailable on mobile".into())
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| {
                clipboard.set_image(arboard::ImageData {
                    width,
                    height,
                    bytes: rgba.into(),
                })
            })
            .map_err(|error| format!("clipboard: {error}"))
    }
}

#[cfg(target_os = "macos")]
mod png_clipboard {
    use image::ImageEncoder;

    pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
            .map_err(|error| format!("clipboard: PNG: {error}"))?;
        Ok(png)
    }

    /// NSPasteboard may be written from any thread.
    #[allow(unused_unsafe)]
    pub fn set(png: &[u8]) -> Result<(), String> {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG};
        use objc2_foundation::NSData;
        let written = unsafe {
            let board = NSPasteboard::generalPasteboard();
            board.clearContents();
            let data = NSData::with_bytes(png);
            board.setData_forType(Some(&data), NSPasteboardTypePNG)
        };
        if written {
            Ok(())
        } else {
            Err("clipboard: the PNG was refused".into())
        }
    }
}

/// Whether synthetic keystrokes will be accepted (macOS Accessibility trust).
pub fn can_paste() -> bool {
    paste::trusted()
}

/// Remember the frontmost app when it is not this process (the paste target
/// [`DeliveryOptions::return_focus`] hands the focus back to). Cheap; call
/// it periodically while a capture surface is on screen. Any thread.
pub fn note_frontmost() {
    paste::note_frontmost();
}

/// After a click on a surface that activated this app: activate the last other
/// app again (no-op when this process is not frontmost). Blocking, ≤ 0.5 s.
pub fn return_focus() {
    paste::hand_back_focus();
}

/// Display name of the app a paste goes to: the last other frontmost app
/// seen by [`note_frontmost`] (macOS: its localized name; Windows: its
/// executable's name). `None` when unknown.
pub fn target_app_name() -> Option<String> {
    paste::target_app_name().and_then(|name| app_display_name(&name))
}

/// A trimmed, non-empty name; an executable path or file name becomes its
/// stem (`C:\\Program Files\\Mail\\mail.exe` → `mail`).
pub fn app_display_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let file = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let stem = match file.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => file,
    };
    let stem = stem.trim();
    (!stem.is_empty()).then(|| stem.to_owned())
}

/// This process is the frontmost app (the user is in the host app itself): a take
/// started there pastes there, with no focus hand-back. Any thread.
pub fn this_app_frontmost() -> bool {
    paste::this_app_frontmost()
}

/// The stop hotkey is often still held when Stop lands (~250 ms); a few apps
/// read the hardware modifier state, so give the fingers a short grace.
fn wait_for_modifiers_release(limit: std::time::Duration) {
    let started = std::time::Instant::now();
    while paste::modifiers_held() && started.elapsed() < limit {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(target_os = "macos")]
mod paste {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }

    /// `kCGEventSourceStateHIDSystemState`.
    const HID_SYSTEM_STATE: i32 = 1;
    /// Command | Shift | Control | Option (`kCGEventFlagMask*`).
    const MODIFIER_MASK: u64 = 0x0010_0000 | 0x0002_0000 | 0x0004_0000 | 0x0008_0000;

    pub fn trusted() -> bool {
        // SAFETY: no arguments, returns a Boolean.
        unsafe { AXIsProcessTrusted() }
    }

    /// Last frontmost app that was not this process (0 = none seen).
    static LAST_OTHER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    /// Last frontmost app logged to the console (0 = none seen).
    static LAST_SEEN: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

    fn own_pid() -> i32 {
        std::process::id() as i32
    }

    /// NSWorkspace and NSRunningApplication are thread safe.
    #[allow(unused_unsafe)]
    fn frontmost_pid() -> Option<i32> {
        use objc2_app_kit::NSWorkspace;
        unsafe {
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|app| app.processIdentifier())
        }
    }

    pub fn this_app_frontmost() -> bool {
        frontmost_pid() == Some(own_pid())
    }

    #[allow(unused_unsafe)]
    pub fn note_frontmost() {
        use objc2_app_kit::NSWorkspace;
        let Some(app) = (unsafe { NSWorkspace::sharedWorkspace().frontmostApplication() }) else {
            return;
        };
        let pid = unsafe { app.processIdentifier() };
        if pid <= 0 {
            return;
        }
        if pid != own_pid() {
            LAST_OTHER.store(pid, std::sync::atomic::Ordering::Relaxed);
        }
        if LAST_SEEN.swap(pid, std::sync::atomic::Ordering::Relaxed) != pid {
            let name = unsafe { app.localizedName() }
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_owned());
            let bundle = unsafe { app.bundleIdentifier() }
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_owned());
            eprintln!("[frontmost] app={name} bundle={bundle} pid={pid}");
        }
    }

    /// The localized name of the remembered app.
    #[allow(unused_unsafe)]
    pub fn target_app_name() -> Option<String> {
        use objc2_app_kit::NSRunningApplication;
        let pid = LAST_OTHER.load(std::sync::atomic::Ordering::Relaxed);
        if pid <= 0 {
            return None;
        }
        let app = unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }?;
        unsafe { app.localizedName() }.map(|name| name.to_string())
    }

    /// This process is frontmost (a click on its capture surface activated
    /// it): activate the remembered app and wait ≤ 400 ms for it to be in
    /// front. The active app may activate another one (macOS 14 cooperative
    /// activation), so plain options suffice.
    #[allow(unused_unsafe)]
    pub fn hand_back_focus() {
        use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
        if frontmost_pid() != Some(own_pid()) {
            return;
        }
        let pid = LAST_OTHER.load(std::sync::atomic::Ordering::Relaxed);
        if pid <= 0 || pid == own_pid() {
            return;
        }
        let activated = unsafe {
            match NSRunningApplication::runningApplicationWithProcessIdentifier(pid as _) {
                Some(app) => app.activateWithOptions(NSApplicationActivationOptions::empty()),
                None => false,
            }
        };
        if !activated {
            return;
        }
        let started = std::time::Instant::now();
        while frontmost_pid() != Some(pid)
            && started.elapsed() < std::time::Duration::from_millis(400)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Let the app make its window key before the keystrokes arrive.
        std::thread::sleep(std::time::Duration::from_millis(60));
    }

    pub fn modifiers_held() -> bool {
        // SAFETY: plain query of the hardware modifier state.
        unsafe { CGEventSourceFlagsState(HID_SYSTEM_STATE) & MODIFIER_MASK != 0 }
    }

    /// Cmd+V via CGEventPost, as a real keyboard types it: Command down, V
    /// down, V up, Command up, each stamped with its flags, a few ms apart.
    /// A lone V event that only carries the Command flag is read by some
    /// apps (and by the window server when it reconciles the modifier state
    /// of HID events) as a plain `v` — the typed « v » instead of the paste.
    /// A private source keeps the keys still held by the user (the hotkey's
    /// Right Ctrl, a Shift) out of these events.
    pub fn simulate_paste() -> Result<(), String> {
        if !trusted() {
            return Err("auto-paste needs the Accessibility permission".into());
        }
        /// `kVK_ANSI_V` — physical key, layout independent.
        const KEYCODE_V: u16 = 9;
        /// `kVK_Command` (left Command).
        const KEYCODE_COMMAND: u16 = 55;
        const GAP: std::time::Duration = std::time::Duration::from_millis(8);
        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|()| "CGEventSource creation failed".to_owned())?;
        let command = CGEventFlags::CGEventFlagCommand;
        let steps = [
            (KEYCODE_COMMAND, true, command),
            (KEYCODE_V, true, command),
            (KEYCODE_V, false, command),
            (KEYCODE_COMMAND, false, CGEventFlags::CGEventFlagNull),
        ];
        for (i, (key, keydown, flags)) in steps.into_iter().enumerate() {
            let event = CGEvent::new_keyboard_event(source.clone(), key, keydown)
                .map_err(|()| "CGEvent creation failed".to_owned())?;
            event.set_flags(flags);
            event.post(CGEventTapLocation::HID);
            if i + 1 < steps.len() {
                std::thread::sleep(GAP);
            }
        }
        Ok(())
    }
}

/// Ctrl+V through enigo (Windows and other Unix desktops).
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn enigo_paste() -> Result<(), String> {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};
    let mut enigo =
        Enigo::new(&Settings::default()).map_err(|e| format!("Failed to create Enigo: {e}"))?;
    enigo
        .key(Key::Control, Direction::Press)
        .map_err(|e| format!("Failed to press Ctrl: {e}"))?;
    enigo
        .key(Key::Unicode('v'), Direction::Click)
        .map_err(|e| format!("Failed to press V: {e}"))?;
    enigo
        .key(Key::Control, Direction::Release)
        .map_err(|e| format!("Failed to release Ctrl: {e}"))?;
    Ok(())
}

/// Whether any `GetAsyncKeyState` answer says "down" (high bit set).
#[cfg(any(target_os = "windows", test))]
fn any_key_down(states: &[i16]) -> bool {
    states.iter().any(|state| *state < 0)
}

#[cfg(target_os = "windows")]
mod paste {
    //! user32 directly: four calls do not justify a binding crate.
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

    /// `HWND` (pointer-sized handle).
    type Hwnd = isize;

    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> Hwnd;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
        fn GetAsyncKeyState(virtual_key: i32) -> i16;
        fn IsWindow(hwnd: Hwnd) -> i32;
    }

    /// Shift, Control, Alt, left and right Windows keys.
    const MODIFIERS: [i32; 5] = [0x10, 0x11, 0x12, 0x5B, 0x5C];

    /// Last foreground window that belonged to another process (0 = none).
    static LAST_OTHER: AtomicIsize = AtomicIsize::new(0);

    fn owner(hwnd: Hwnd) -> Option<u32> {
        if hwnd == 0 {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` outlives the call; a stale handle only yields 0.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        (pid != 0).then_some(pid)
    }

    fn foreground() -> Hwnd {
        // SAFETY: no arguments.
        unsafe { GetForegroundWindow() }
    }

    pub fn trusted() -> bool {
        true
    }

    static LAST_SEEN_PID: AtomicU32 = AtomicU32::new(0);

    pub fn note_frontmost() {
        let hwnd = foreground();
        if let Some(pid) = owner(hwnd) {
            if pid != std::process::id() {
                LAST_OTHER.store(hwnd, Ordering::Relaxed);
            }
            if LAST_SEEN_PID.swap(pid, Ordering::Relaxed) != pid {
                let name = process_name(pid).unwrap_or_else(|| "-".to_owned());
                eprintln!("[frontmost] app={name} pid={pid}");
            }
        }
    }

    pub fn this_app_frontmost() -> bool {
        owner(foreground()) == Some(std::process::id())
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> isize;
        fn QueryFullProcessImageNameW(
            process: isize,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    /// The executable path of the process `pid`.
    fn process_name(pid: u32) -> Option<String> {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        // SAFETY: plain handle calls; the buffer outlives the call and its
        // size is passed in and out; the handle is closed once.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process == 0 {
                return None;
            }
            let mut buffer = [0u16; 1024];
            let mut size = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size);
            CloseHandle(process);
            (ok != 0).then(|| String::from_utf16_lossy(&buffer[..size as usize]))
        }
    }

    /// The executable path of the remembered window's process.
    pub fn target_app_name() -> Option<String> {
        let pid = owner(LAST_OTHER.load(Ordering::Relaxed))?;
        process_name(pid)
    }

    /// This process is in front: bring the remembered window back and wait
    /// ≤ 400 ms for it. Allowed because the caller is the foreground process.
    pub fn hand_back_focus() {
        if !this_app_frontmost() {
            return;
        }
        let target = LAST_OTHER.load(Ordering::Relaxed);
        // SAFETY: IsWindow accepts any value; SetForegroundWindow a valid handle.
        if target == 0
            || unsafe { IsWindow(target) } == 0
            || unsafe { SetForegroundWindow(target) } == 0
        {
            return;
        }
        let started = std::time::Instant::now();
        while foreground() != target && started.elapsed() < std::time::Duration::from_millis(400) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }

    pub fn modifiers_held() -> bool {
        // SAFETY: plain query of the asynchronous key state.
        let states = MODIFIERS.map(|key| unsafe { GetAsyncKeyState(key) });
        super::any_key_down(&states)
    }

    pub fn simulate_paste() -> Result<(), String> {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            Err("auto-paste is unavailable on mobile".into())
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            super::enigo_paste()
        }
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
mod paste {
    pub fn trusted() -> bool {
        true
    }

    pub fn note_frontmost() {}

    pub fn target_app_name() -> Option<String> {
        None
    }

    pub fn this_app_frontmost() -> bool {
        false
    }

    pub fn hand_back_focus() {}

    pub fn modifiers_held() -> bool {
        false
    }

    pub fn simulate_paste() -> Result<(), String> {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            Err("auto-paste is unavailable on mobile".into())
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            super::enigo_paste()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_app_name_is_its_display_name() {
        assert_eq!(super::app_display_name(" Mail "), Some("Mail".into()));
        assert_eq!(
            super::app_display_name(r"C:\Program Files\Notes\notes.EXE"),
            Some("notes".into())
        );
        assert_eq!(
            super::app_display_name("/Applications/Visual Studio Code"),
            Some("Visual Studio Code".into())
        );
        assert_eq!(super::app_display_name("Node.js"), Some("Node.js".into()));
        assert_eq!(super::app_display_name("   "), None);
    }

    use super::*;

    #[test]
    fn nothing_is_delivered_when_both_switches_are_off_or_the_text_is_empty() {
        assert_eq!(
            deliver("bonjour", DeliveryOptions::default()),
            DeliveryOutcome::default()
        );
        let both = DeliveryOptions {
            auto_copy: true,
            auto_paste: true,
            return_focus: false,
        };
        assert_eq!(deliver("   ", both), DeliveryOutcome::default());
        assert_eq!(
            deliver_preserving_clipboard("   ", both),
            DeliveryOutcome::default()
        );
        assert_eq!(
            deliver_preserving_clipboard("bonjour", DeliveryOptions::default()),
            DeliveryOutcome::default()
        );
    }

    #[test]
    fn only_a_paste_without_copy_keeps_the_previous_clipboard() {
        let options = |auto_copy, auto_paste| DeliveryOptions {
            auto_copy,
            auto_paste,
            return_focus: false,
        };
        assert!(keeps_clipboard(options(false, true)));
        assert!(
            !keeps_clipboard(options(true, true)),
            "copy on: the text stays"
        );
        assert!(
            !keeps_clipboard(options(true, false)),
            "copy only: the text stays"
        );
        assert!(!keeps_clipboard(options(false, false)));
    }

    #[test]
    fn the_previous_clipboard_comes_back_only_after_a_paste_that_left_it_untouched() {
        assert!(should_restore(true, Some("dictée"), "dictée"));
        assert!(
            !should_restore(false, Some("dictée"), "dictée"),
            "failed paste: keep it for a manual paste"
        );
        assert!(
            !should_restore(true, Some("copied meanwhile"), "dictée"),
            "never overwrite a newer copy"
        );
        assert!(
            !should_restore(true, None, "dictée"),
            "clipboard replaced by an image or files"
        );
    }

    #[test]
    fn a_modifier_is_down_when_the_high_bit_is_set() {
        assert!(
            !any_key_down(&[0, 0, 1, 0, 0]),
            "low bit = pressed since last call, not held"
        );
        assert!(any_key_down(&[0, i16::MIN, 0]));
        assert!(any_key_down(&[-32767]));
        assert!(!any_key_down(&[]));
    }
}
