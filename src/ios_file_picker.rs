// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! iOS « Importer un fichier » : the system document picker
//! (`UIDocumentPickerViewController`, import mode: iOS copies each chosen file
//! into the app's sandbox, so no security-scoped access is needed), audio and
//! video files, several allowed. Main thread only (UIKit).

use std::cell::RefCell;
use std::path::PathBuf;

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{AllocAnyThread, class, define_class, msg_send};
use objc2_foundation::NSString;

type Picked = Box<dyn FnOnce(Vec<PathBuf>)>;

thread_local! {
    /// The pending callback and the delegate (UIKit holds its delegate weakly).
    static PENDING: RefCell<Option<(Picked, Retained<PickerDelegate>)>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "MunrelDictateImportPickerDelegate"]
    struct PickerDelegate;

    impl PickerDelegate {
        #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
        fn did_pick(&self, _picker: *mut AnyObject, urls: *mut AnyObject) {
            let paths = unsafe { url_paths(urls) };
            finish(paths);
        }

        #[unsafe(method(documentPickerWasCancelled:))]
        fn was_cancelled(&self, _picker: *mut AnyObject) {
            finish(Vec::new());
        }
    }
);

fn finish(paths: Vec<PathBuf>) {
    let pending = PENDING.with(|slot| slot.borrow_mut().take());
    if let Some((done, _delegate)) = pending {
        done(paths);
    }
}

/// The file paths of an `NSArray<NSURL>`.
unsafe fn url_paths(urls: *mut AnyObject) -> Vec<PathBuf> {
    if urls.is_null() {
        return Vec::new();
    }
    let count: usize = msg_send![urls, count];
    (0..count)
        .filter_map(|i| {
            let url: *mut AnyObject = msg_send![urls, objectAtIndex: i];
            if url.is_null() {
                return None;
            }
            let path: Option<Retained<NSString>> = msg_send![url, path];
            path.map(|p| PathBuf::from(p.to_string()))
        })
        .collect()
}

/// The topmost view controller of the key window (what the picker is presented on).
unsafe fn top_view_controller() -> Option<*mut AnyObject> {
    let app: *mut AnyObject = msg_send![class!(UIApplication), sharedApplication];
    if app.is_null() {
        return None;
    }
    let mut window: *mut AnyObject = msg_send![app, keyWindow];
    if window.is_null() {
        let windows: *mut AnyObject = msg_send![app, windows];
        if !windows.is_null() {
            window = msg_send![windows, firstObject];
        }
    }
    if window.is_null() {
        return None;
    }
    let mut top: *mut AnyObject = msg_send![window, rootViewController];
    if top.is_null() {
        return None;
    }
    loop {
        let presented: *mut AnyObject = msg_send![top, presentedViewController];
        if presented.is_null() {
            return Some(top);
        }
        top = presented;
    }
}

/// Opens the picker; `done` runs on the main thread with the chosen files
/// (empty when cancelled). Returns an error when nothing could be presented,
/// or a picker is already open.
pub fn pick_audio_files(done: impl FnOnce(Vec<PathBuf>) + 'static) -> Result<(), String> {
    if PENDING.with(|slot| slot.borrow().is_some()) {
        return Err(crate::tr!("Un sélecteur de fichiers est déjà ouvert."));
    }
    unsafe {
        let Some(top) = top_view_controller() else {
            return Err(crate::tr!(
                "Aucune fenêtre où ouvrir le sélecteur de fichiers."
            ));
        };
        // public.audio + public.movie (UTIs); mode 0 = UIDocumentPickerModeImport.
        let audio = NSString::from_str("public.audio");
        let movie = NSString::from_str("public.movie");
        let types: *mut AnyObject = msg_send![class!(NSMutableArray), array];
        let _: () = msg_send![types, addObject: &*audio];
        let _: () = msg_send![types, addObject: &*movie];
        let picker: Allocated<AnyObject> = msg_send![class!(UIDocumentPickerViewController), alloc];
        let picker: Option<Retained<AnyObject>> =
            msg_send![picker, initWithDocumentTypes: types, inMode: 0usize];
        let Some(picker) = picker else {
            return Err(crate::tr!("Le sélecteur de fichiers n'a pas pu s'ouvrir."));
        };
        let delegate: Retained<PickerDelegate> = msg_send![PickerDelegate::alloc(), init];
        let _: () = msg_send![&*picker, setDelegate: &*delegate];
        let _: () = msg_send![&*picker, setAllowsMultipleSelection: Bool::YES];
        PENDING.with(|slot| *slot.borrow_mut() = Some((Box::new(done), delegate)));
        let nil: *const AnyObject = std::ptr::null();
        // The presenting controller retains the picker; ours is released on drop.
        let _: () =
            msg_send![top, presentViewController: &*picker, animated: Bool::YES, completion: nil];
    }
    Ok(())
}
