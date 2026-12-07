// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! macOS consent calls. Microphone: `AVCaptureDevice` through objc2.
//! Accessibility: plain C API, direct distribution only.

// The AVFoundation framework must be linked for `class!(AVCaptureDevice)`.
#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}

/// `+[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio]`
/// (0 NotDetermined, 1 Restricted, 2 Denied, 3 Authorized).
pub(super) fn av_microphone_status() -> i64 {
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    // `AVMediaTypeAudio` is the string "soun".
    let media_type = NSString::from_str("soun");
    // SAFETY: class method with one NSString argument returning NSInteger.
    let status: isize = unsafe {
        msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: &*media_type]
    };
    status as i64
}

/// `+[AVCaptureDevice requestAccessForMediaType:completionHandler:]`: shows
/// the dialog when NotDetermined; the answer is read back by polling, so the
/// handler is a no-op (heap block: the call is asynchronous).
pub(super) fn request_av_microphone() {
    use block2::RcBlock;
    use objc2::{class, msg_send, runtime::Bool};
    use objc2_foundation::NSString;

    let media_type = NSString::from_str("soun");
    let handler = RcBlock::new(|_granted: Bool| {});
    // SAFETY: class method (NSString, block(BOOL)) -> void; AVFoundation
    // copies the block.
    unsafe {
        let _: () = msg_send![
            class!(AVCaptureDevice),
            requestAccessForMediaType: &*media_type,
            completionHandler: &*handler
        ];
    }
}

#[cfg(all(target_os = "macos", feature = "direct-distribution"))]
mod direct {
    use std::os::raw::c_void;

    type CFTypeRef = *const c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
        static kAXTrustedCheckOptionPrompt: CFTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFTypeRef;
        static kCFBooleanTrue: CFTypeRef;
        // Only their addresses are used.
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
    }

    pub fn ax_trusted() -> bool {
        // SAFETY: no arguments, no side effects.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    /// `AXIsProcessTrustedWithOptions({kAXTrustedCheckOptionPrompt: true})`.
    pub fn ax_request() -> bool {
        // SAFETY: a one-entry CF dictionary of CF constants, released after use.
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                std::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks).cast(),
                std::ptr::addr_of!(kCFTypeDictionaryValueCallBacks).cast(),
            );
            if options.is_null() {
                return AXIsProcessTrusted() != 0;
            }
            let trusted = AXIsProcessTrustedWithOptions(options) != 0;
            CFRelease(options);
            trusted
        }
    }
}

#[cfg(all(target_os = "macos", feature = "direct-distribution"))]
pub(super) use direct::{ax_request, ax_trusted};

#[cfg(target_os = "ios")]
pub(super) fn open_ios_app_settings() -> Result<bool, String> {
    use objc2::{class, msg_send, runtime::AnyObject};
    use objc2_foundation::{NSString, NSURL};

    let url_str = NSString::from_str("app-settings:");
    let Some(url) = NSURL::URLWithString(&url_str) else {
        return Ok(false);
    };
    unsafe {
        let app: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
        if app.is_null() {
            return Ok(false);
        }
        let nil: *const AnyObject = std::ptr::null();
        let _: () = msg_send![app, openURL: &*url, options: nil, completionHandler: nil];
    }
    Ok(true)
}
