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

#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod app;
pub mod backend;
pub mod core;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod first_run;
pub mod i18n;
#[cfg(target_os = "ios")]
pub mod ios_file_picker;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod main_window;
#[cfg(any(target_os = "ios", target_os = "android"))]
pub mod mobile;
#[cfg(any(target_os = "ios", target_os = "android"))]
pub mod mobile_bridge;
/// Réglages › Modèles.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod models_tab;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod notch;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod popover;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod preset_ask;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod preset_quick_ask;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod settings_panels;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod settings_window;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod suggestion_popup;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod tour;

pub use backend::APP_VERSION as VERSION;

/// Handle a `munrel-dictate://` deep-link URL routed from the OS (account
/// return refresh or OAuth PKCE callback).
pub fn handle_deep_link(url: &str) -> bool {
    backend::ai::handle_deep_link(url)
}

/// Select a renderer, build the backend, then run the window.
///
/// Skia is preferred for subpixel glyph placement; the default renderer is the
/// fallback on a machine where Skia is not compiled in.
pub fn run() -> Result<(), slint::PlatformError> {
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        if let Err(error) = backend_selector().renderer_name("skia".into()).select() {
            eprintln!("skia renderer unavailable ({error}); falling back to the default renderer");
            backend_selector().select()?;
        }
        app::run()
    }
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        mobile::run()
    }
}

/// Prebuilt Skia binaries built against newer Android NDK libc++ reference
/// `std::__ndk1::__hash_memory(const void*, size_t)`, which is absent from
/// NDK 28's `libc++`. Provide an FNV-1a 64-bit hash shim so `dlopen` succeeds.
#[cfg(target_os = "android")]
#[unsafe(export_name = "_ZNSt6__ndk113__hash_memoryEPKvm")]
pub unsafe extern "C" fn android_libcxx_hash_memory(ptr: *const u8, len: usize) -> usize {
    if ptr.is_null() || len == 0 {
        return 0xcbf2_9ce4_8422_2325_u64 as usize;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash as usize
}

#[cfg(target_os = "android")]
static ANDROID_JNI: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();

/// Open `url` in the Android system browser via JNI (`Intent.ACTION_VIEW`).
#[cfg(target_os = "android")]
pub(crate) fn android_open_url(url: &str) -> Result<(), String> {
    use jni_sys::{JNI_EDETACHED, JNI_OK, JNI_VERSION_1_6, JNIEnv, JavaVM, jobject, jvalue};
    use std::ffi::{CString, c_void};

    let &(vm_addr, act_addr) = ANDROID_JNI
        .get()
        .ok_or_else(|| "Contexte Android indisponible.".to_owned())?;
    let vm = vm_addr as *mut JavaVM;
    let activity = act_addr as jobject;
    if vm.is_null() || activity.is_null() {
        return Err("Activité Android indisponible.".into());
    }

    let c_url = CString::new(url).map_err(|_| "URL invalide.".to_owned())?;
    unsafe {
        let vm_fns = &(**vm).v1_4;
        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        let mut attached = false;
        let status = (vm_fns.GetEnv)(vm, &mut env_ptr, JNI_VERSION_1_6);
        if status == JNI_EDETACHED {
            if (vm_fns.AttachCurrentThread)(vm, &mut env_ptr, std::ptr::null_mut()) != JNI_OK {
                return Err("Impossible d'attacher le thread JNI.".into());
            }
            attached = true;
        } else if status != JNI_OK {
            return Err("JNI GetEnv a échoué.".into());
        }

        let env = env_ptr as *mut JNIEnv;
        let fns = &(**env).v1_6;

        let result: Result<(), String> = (|| {
            let uri_cls = (fns.FindClass)(env, c"android/net/Uri".as_ptr());
            if uri_cls.is_null() {
                return Err("Classe android/net/Uri introuvable.".into());
            }
            let parse_mid = (fns.GetStaticMethodID)(
                env,
                uri_cls,
                c"parse".as_ptr(),
                c"(Ljava/lang/String;)Landroid/net/Uri;".as_ptr(),
            );
            let j_url = (fns.NewStringUTF)(env, c_url.as_ptr());
            let parse_args = [jvalue { l: j_url }];
            let j_uri = (fns.CallStaticObjectMethodA)(env, uri_cls, parse_mid, parse_args.as_ptr());

            let intent_cls = (fns.FindClass)(env, c"android/content/Intent".as_ptr());
            if intent_cls.is_null() {
                return Err("Classe android/content/Intent introuvable.".into());
            }
            let intent_init = (fns.GetMethodID)(
                env,
                intent_cls,
                c"<init>".as_ptr(),
                c"(Ljava/lang/String;Landroid/net/Uri;)V".as_ptr(),
            );
            let j_action = (fns.NewStringUTF)(env, c"android.intent.action.VIEW".as_ptr());
            let init_args = [jvalue { l: j_action }, jvalue { l: j_uri }];
            let j_intent = (fns.NewObjectA)(env, intent_cls, intent_init, init_args.as_ptr());

            // FLAG_ACTIVITY_NEW_TASK = 0x10000000
            let add_flags = (fns.GetMethodID)(
                env,
                intent_cls,
                c"addFlags".as_ptr(),
                c"(I)Landroid/content/Intent;".as_ptr(),
            );
            let flag_args = [jvalue { i: 0x1000_0000 }];
            let _ = (fns.CallObjectMethodA)(env, j_intent, add_flags, flag_args.as_ptr());

            let act_cls = (fns.GetObjectClass)(env, activity);
            let start_act = (fns.GetMethodID)(
                env,
                act_cls,
                c"startActivity".as_ptr(),
                c"(Landroid/content/Intent;)V".as_ptr(),
            );
            let start_args = [jvalue { l: j_intent }];
            (fns.CallVoidMethodA)(env, activity, start_act, start_args.as_ptr());

            if (fns.ExceptionCheck)(env) {
                (fns.ExceptionClear)(env);
                return Err("Impossible d'ouvrir le navigateur Android.".into());
            }
            Ok(())
        })();

        if attached {
            let _ = (vm_fns.DetachCurrentThread)(vm);
        }
        result
    }
}

/// Open Android system settings via JNI: either the virtual keyboards screen
/// (`Settings.ACTION_INPUT_METHOD_SETTINGS`) when `keyboard` is true, or this
/// app's details screen (`Settings.ACTION_APPLICATION_DETAILS_SETTINGS`).
#[cfg(target_os = "android")]
pub(crate) fn android_open_settings(keyboard: bool) -> Result<(), String> {
    use jni_sys::{JNI_EDETACHED, JNI_OK, JNI_VERSION_1_6, JNIEnv, JavaVM, jobject, jvalue};
    use std::ffi::c_void;

    let &(vm_addr, act_addr) = ANDROID_JNI
        .get()
        .ok_or_else(|| "Contexte Android indisponible.".to_owned())?;
    let vm = vm_addr as *mut JavaVM;
    let activity = act_addr as jobject;
    if vm.is_null() || activity.is_null() {
        return Err("Activité Android indisponible.".into());
    }

    unsafe {
        let vm_fns = &(**vm).v1_4;
        let mut env_ptr: *mut c_void = std::ptr::null_mut();
        let mut attached = false;
        let status = (vm_fns.GetEnv)(vm, &mut env_ptr, JNI_VERSION_1_6);
        if status == JNI_EDETACHED {
            if (vm_fns.AttachCurrentThread)(vm, &mut env_ptr, std::ptr::null_mut()) != JNI_OK {
                return Err("Impossible d'attacher le thread JNI.".into());
            }
            attached = true;
        } else if status != JNI_OK {
            return Err("JNI GetEnv a échoué.".into());
        }

        let env = env_ptr as *mut JNIEnv;
        let fns = &(**env).v1_6;

        let result: Result<(), String> = (|| {
            let intent_cls = (fns.FindClass)(env, c"android/content/Intent".as_ptr());
            if intent_cls.is_null() {
                return Err("Classe android/content/Intent introuvable.".into());
            }
            let j_intent = if keyboard {
                let init = (fns.GetMethodID)(
                    env,
                    intent_cls,
                    c"<init>".as_ptr(),
                    c"(Ljava/lang/String;)V".as_ptr(),
                );
                let j_action =
                    (fns.NewStringUTF)(env, c"android.settings.INPUT_METHOD_SETTINGS".as_ptr());
                let args = [jvalue { l: j_action }];
                (fns.NewObjectA)(env, intent_cls, init, args.as_ptr())
            } else {
                let uri_cls = (fns.FindClass)(env, c"android/net/Uri".as_ptr());
                if uri_cls.is_null() {
                    return Err("Classe android/net/Uri introuvable.".into());
                }
                let parse_mid = (fns.GetStaticMethodID)(
                    env,
                    uri_cls,
                    c"parse".as_ptr(),
                    c"(Ljava/lang/String;)Landroid/net/Uri;".as_ptr(),
                );
                let j_pkg = (fns.NewStringUTF)(env, c"package:ch.munrel.dictate".as_ptr());
                let parse_args = [jvalue { l: j_pkg }];
                let j_uri =
                    (fns.CallStaticObjectMethodA)(env, uri_cls, parse_mid, parse_args.as_ptr());
                let init = (fns.GetMethodID)(
                    env,
                    intent_cls,
                    c"<init>".as_ptr(),
                    c"(Ljava/lang/String;Landroid/net/Uri;)V".as_ptr(),
                );
                let j_action = (fns.NewStringUTF)(
                    env,
                    c"android.settings.APPLICATION_DETAILS_SETTINGS".as_ptr(),
                );
                let args = [jvalue { l: j_action }, jvalue { l: j_uri }];
                (fns.NewObjectA)(env, intent_cls, init, args.as_ptr())
            };

            let add_flags = (fns.GetMethodID)(
                env,
                intent_cls,
                c"addFlags".as_ptr(),
                c"(I)Landroid/content/Intent;".as_ptr(),
            );
            let flag_args = [jvalue { i: 0x1000_0000 }];
            let _ = (fns.CallObjectMethodA)(env, j_intent, add_flags, flag_args.as_ptr());

            let act_cls = (fns.GetObjectClass)(env, activity);
            let start_act = (fns.GetMethodID)(
                env,
                act_cls,
                c"startActivity".as_ptr(),
                c"(Landroid/content/Intent;)V".as_ptr(),
            );
            let start_args = [jvalue { l: j_intent }];
            (fns.CallVoidMethodA)(env, activity, start_act, start_args.as_ptr());

            if (fns.ExceptionCheck)(env) {
                (fns.ExceptionClear)(env);
                return Err("Impossible d'ouvrir les paramètres Android.".into());
            }
            Ok(())
        })();

        if attached {
            let _ = (vm_fns.DetachCurrentThread)(vm);
        }
        result
    }
}

/// Write a diagnostic line to Android logcat under tag `MunrelDictate`.
#[cfg(target_os = "android")]
pub(crate) fn android_log(msg: &str) {
    unsafe extern "C" {
        fn __android_log_write(prio: i32, tag: *const u8, text: *const u8) -> i32;
    }
    if let Ok(c_msg) = std::ffi::CString::new(msg.replace('\0', " ")) {
        // ANDROID_LOG_ERROR = 6
        unsafe {
            __android_log_write(6, c"MunrelDictate".as_ptr().cast(), c_msg.as_ptr().cast());
        }
    }
}

/// Android NativeActivity entry point loaded from `libmunrel_dictate_app.so`.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: slint::android::AndroidApp) {
    let _ = ANDROID_JNI.set((app.vm_as_ptr() as usize, app.activity_as_ptr() as usize));
    if let Some(dir) = app.internal_data_path() {
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: called once at startup before any background thread is spawned.
        unsafe {
            std::env::set_var("HOME", &dir);
            std::env::set_var("XDG_DATA_HOME", dir.join("data"));
            std::env::set_var("XDG_CONFIG_HOME", dir.join("config"));
            std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        }
    }
    // Point rustls-native-certs / openssl-probe to Android's system CA store
    // (Android 14+ uses /apex/com.android.conscrypt/cacerts; older uses
    // /system/etc/security/cacerts).
    let cert_dir = if std::path::Path::new("/apex/com.android.conscrypt/cacerts").is_dir() {
        "/apex/com.android.conscrypt/cacerts"
    } else {
        "/system/etc/security/cacerts"
    };
    // SAFETY: called once at startup before any background thread is spawned.
    unsafe {
        std::env::set_var("SSL_CERT_DIR", cert_dir);
    }
    if let Err(error) = slint::android::init(app) {
        eprintln!("[munrel-android] slint::android::init failed: {error}");
        return;
    }
    if let Err(error) = mobile::run() {
        eprintln!("[munrel-android] mobile::run failed: {error}");
    }
}

/// How the next native window is created (macOS title bar).
#[cfg(not(any(target_os = "ios", target_os = "android")))]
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
    /// A floating surface (notch, popover): on Windows never in the taskbar.
    Tool,
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
thread_local! {
    static NEXT: std::cell::Cell<Chrome> = const { std::cell::Cell::new(Chrome::Native) };
}

/// Creates one window as a splash screen: on macOS no title and no traffic
/// lights (the onboarding draws its own « – » and « × »), still dragged by its
/// top strip, rounded and shadowed — the desktop's `Chrome::Splash`. winit
/// only takes this at creation, and a Slint window creates its native window
/// inside `::new()`, so the flag is set around that one call.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn as_splash<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Splash, create)
}

/// Creates one window whose top bar is its own: on macOS a transparent title
/// bar, no title, the traffic lights drawn over the window's top bar.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn as_unified<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Unified, create)
}

/// Creates one window as Munrel's main window: a transparent title bar, the
/// traffic lights and the OS-drawn title over the window's own top bar.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn as_titled<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Titled, create)
}

/// Creates one floating surface (the notch, the popover): on Windows it stays
/// out of the taskbar; its Slint window already has no frame.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn as_tool<T>(
    create: impl FnOnce() -> Result<T, slint::PlatformError>,
) -> Result<T, slint::PlatformError> {
    with_chrome(Chrome::Tool, create)
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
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
            // No system shadow (nor its dark rim) around a floating surface.
            Chrome::Tool => attributes.with_has_shadow(false),
        }
    })
}

/// Windows, Linux: the windows draw their own frame (`no-frame:
/// WindowChrome.custom`, munrel_first_run::chrome); here the native side of
/// it: the `.exe` icon, the frameless shadow and rounded corners, the
/// floating surfaces kept out of the taskbar.
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend_selector() -> slint::BackendSelector {
    use munrel_first_run::chrome::{self, Frame};
    slint::BackendSelector::new().with_winit_window_attributes_hook(|attributes| {
        let frame = match NEXT.with(|next| next.get()) {
            Chrome::Tool => Frame::Tool,
            _ => Frame::App,
        };
        chrome::attributes(attributes, frame)
    })
}
