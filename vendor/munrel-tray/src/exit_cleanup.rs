// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Cleanup that must run however the app quits.
//!
//! Quitting from inside the app leaves `slint::run_event_loop`, and the host
//! cleans up after it. A system quit (⌘Q from the app menu, Quit in the Dock,
//! logout) does not: AppKit's `-[NSApplication terminate:]` calls `exit()`
//! directly, so nothing after the event loop runs. Then:
//! * a loaded speech model still holds its Metal buffers when
//!   libggml-metal's static destructor runs, which aborts
//!   (`ggml_metal_rsets_free`, SIGABRT);
//! * sidecar processes (such as `llama-server`) outlive the app;
//! * any unsaved state flush at exit is skipped.
//!
//! On macOS, `applicationShouldTerminate:` is added to winit's application
//! delegate (winit doesn't implement it) and runs the same cleanup before
//! AppKit exits.

use std::cell::RefCell;

/// The cleanup not run yet. Never dropped by the thread-local teardown: it may
/// hold UI handles, and dropping them after winit is gone (a main-thread panic
/// unwinding out of the event loop) can panic again inside the destructor,
/// which aborts the process.
struct Pending(Option<Box<dyn FnOnce()>>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            std::mem::forget(cleanup);
        }
    }
}

thread_local! {
    static CLEANUP: RefCell<Pending> = const { RefCell::new(Pending(None)) };
}

/// Sets what quitting must do (main thread). Runs once at most.
pub fn set(cleanup: impl FnOnce() + 'static) {
    CLEANUP.with(|c| c.borrow_mut().0 = Some(Box::new(cleanup)));
}

/// Runs the cleanup if it has not run yet (main thread).
pub fn run() {
    if let Some(cleanup) = CLEANUP.with(|c| c.borrow_mut().0.take()) {
        cleanup();
    }
}

/// Hooks AppKit's terminate path. Call after the first window exists (winit's
/// delegate class is registered when its event loop is created).
#[cfg(target_os = "macos")]
pub fn install_terminate_hook() {
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{ffi, sel};

    /// NSTerminateNow: AppKit goes on and exits, after our cleanup.
    const NS_TERMINATE_NOW: usize = 1;

    unsafe extern "C-unwind" fn should_terminate(
        _this: *mut AnyObject,
        _cmd: Sel,
        _sender: *mut AnyObject,
    ) -> usize {
        eprintln!("exit: system quit, cleaning up before AppKit exits");
        // A panic must not cross into AppKit.
        if std::panic::catch_unwind(run).is_err() {
            eprintln!("exit: cleanup panicked");
        }
        NS_TERMINATE_NOW
    }

    let Some(class) = AnyClass::get(c"WinitApplicationDelegate") else {
        eprintln!("exit: winit's application delegate not found; system quit skips cleanup");
        return;
    };
    // SAFETY: the signature matches `- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender`
    // ("Q@:@": unsigned long return, self, _cmd, one object).
    let added = unsafe {
        let imp: Imp = std::mem::transmute(
            should_terminate
                as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
        );
        ffi::class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr(),
        )
    };
    if !added.as_bool() {
        eprintln!("exit: applicationShouldTerminate: already defined; system quit skips cleanup");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install_terminate_hook() {}
