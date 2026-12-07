//! CPU-only Qwen3 inference embedded in the mobile process (iOS and Android).
//!
//! The native model/context have unique ownership and no network or subprocess
//! path. This crate intentionally supplies no desktop inference implementation.
#![cfg(any(target_os = "ios", target_os = "android"))]

use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    fmt,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::{self, NonNull},
    slice,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_TOKENS: u32 = 4096;

#[derive(Debug)]
pub enum Error {
    InvalidInput(&'static str),
    Native(String),
    Cancelled,
    Deadline,
    TokenLimit,
    InvalidUtf8,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => f.write_str(message),
            Self::Native(message) => f.write_str(message),
            Self::Cancelled => f.write_str("Local Scribe was cancelled"),
            Self::Deadline => f.write_str("Local Scribe deadline expired"),
            Self::TokenLimit => f.write_str("Local Scribe output token budget exhausted"),
            Self::InvalidUtf8 => f.write_str("Local Scribe produced invalid UTF-8"),
        }
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

type AbortCallback = extern "C" fn(*mut c_void) -> bool;
extern "C" {
    fn munrel_scribe_ios_engine_load(
        path: *const c_char,
        context_size: u32,
        output: *mut *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
    fn munrel_scribe_ios_engine_free(engine: *mut c_void);
    fn munrel_scribe_ios_bytes_free(bytes: *mut c_void);
    fn munrel_scribe_ios_token_count(
        engine: *mut c_void,
        text: *const c_char,
        length: usize,
        output: *mut u32,
        error: *mut *mut c_char,
    ) -> c_int;
    fn munrel_scribe_ios_generate(
        engine: *mut c_void,
        prompt: *const c_char,
        length: usize,
        max_tokens: u32,
        abort: AbortCallback,
        abort_data: *mut c_void,
        output: *mut *mut c_char,
        output_length: *mut usize,
        error: *mut *mut c_char,
    ) -> c_int;
}

struct NativeBytes(*mut c_char);
impl Drop for NativeBytes {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: NativeBytes only receives an owned allocation from this bridge.
            unsafe { munrel_scribe_ios_bytes_free(self.0.cast()) };
        }
    }
}
fn native_error(message: &NativeBytes) -> Error {
    if message.0.is_null() {
        return Error::Native("Local Scribe native operation failed".into());
    }
    // SAFETY: bridge errors are owned, NUL-terminated allocations alive until Drop.
    let text = unsafe { CStr::from_ptr(message.0) }
        .to_string_lossy()
        .into_owned();
    Error::Native(text)
}
fn validate_text(text: &str) -> Result<()> {
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(Error::InvalidInput(
            "Local Scribe text must contain 1..=1048576 UTF-8 bytes",
        ));
    }
    Ok(())
}

/// Unique model/context owner. Callers may move it onto one worker behind a
/// Mutex, but it is deliberately not Sync and exposes generation through &mut.
pub struct Engine {
    native: NonNull<c_void>,
}
// SAFETY: the CPU-only backend has no UI/thread-affine or GPU resources. All
// context access remains exclusive; no native pointer or reference is exported.
unsafe impl Send for Engine {}

impl Engine {
    pub fn load(model: &Path, context_size: u32) -> Result<Self> {
        if !(512..=16384).contains(&context_size) {
            return Err(Error::InvalidInput(
                "Local Scribe context must contain 512..=16384 tokens",
            ));
        }
        let path = CString::new(model.as_os_str().as_bytes())
            .map_err(|_| Error::InvalidInput("Local Scribe model path contains a NUL byte"))?;
        let mut output = ptr::null_mut();
        let mut message = NativeBytes(ptr::null_mut());
        // SAFETY: inputs remain alive during the synchronous call; output/error
        // are writable slots. The bridge transfers ownership only on success.
        let status = unsafe {
            munrel_scribe_ios_engine_load(path.as_ptr(), context_size, &mut output, &mut message.0)
        };
        if status != 0 {
            return Err(native_error(&message));
        }
        let native = NonNull::new(output)
            .ok_or_else(|| Error::Native("Local Scribe returned no model".into()))?;
        Ok(Self { native })
    }

    /// Count the caller's exact prompt with add_special=false/parse_special=true.
    pub fn token_count(&self, text: &str) -> Result<u32> {
        validate_text(text)?;
        let mut output = 0;
        let mut message = NativeBytes(ptr::null_mut());
        // SAFETY: the unique engine and borrowed UTF-8 bytes outlive this call.
        let status = unsafe {
            munrel_scribe_ios_token_count(
                self.native.as_ptr(),
                text.as_ptr().cast(),
                text.len(),
                &mut output,
                &mut message.0,
            )
        };
        if status != 0 {
            return Err(native_error(&message));
        }
        Ok(output)
    }

    /// Return only a complete EOG-terminated result. Deadline, cancellation,
    /// decode failure or exhausted budget is an error; no partial text escapes.
    pub fn generate(
        &mut self,
        prompt: &str,
        max_tokens: u32,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        validate_text(prompt)?;
        if max_tokens == 0 || max_tokens > MAX_OUTPUT_TOKENS {
            return Err(Error::InvalidInput(
                "Local Scribe output budget must contain 1..=4096 tokens",
            ));
        }
        let mut control = Control { cancel, deadline };
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let mut output = NativeBytes(ptr::null_mut());
        let mut length = 0;
        let mut message = NativeBytes(ptr::null_mut());
        // SAFETY: CPU generation is synchronous, Control and all input bytes
        // remain live, and C++ clears the callback before returning. The callback
        // reads a real Rust AtomicBool rather than assuming a C++ atomic layout.
        let status = unsafe {
            munrel_scribe_ios_generate(
                self.native.as_ptr(),
                prompt.as_ptr().cast(),
                prompt.len(),
                max_tokens,
                should_abort,
                (&mut control as *mut Control<'_>).cast(),
                &mut output.0,
                &mut length,
                &mut message.0,
            )
        };
        if status != 0 {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Error::Deadline);
            }
            if status == 4 {
                return Err(Error::TokenLimit);
            }
            return Err(native_error(&message));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        if output.0.is_null() || length > MAX_TEXT_BYTES {
            return Err(Error::Native(
                "Local Scribe returned invalid output bounds".into(),
            ));
        }
        // SAFETY: success owns an allocation of at least `length` initialized
        // bytes (not strlen), including any embedded NUL token bytes.
        let bytes = unsafe { slice::from_raw_parts(output.0.cast::<u8>(), length) };
        String::from_utf8(bytes.to_vec()).map_err(|_| Error::InvalidUtf8)
    }

    /// Explicit worker-side release; Drop has the same effect.
    pub fn shutdown(self) {
        drop(self);
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: this object uniquely owns the pointer returned by engine_load.
        unsafe { munrel_scribe_ios_engine_free(self.native.as_ptr()) };
    }
}
struct Control<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
}
extern "C" fn should_abort(raw: *mut c_void) -> bool {
    if raw.is_null() {
        return true;
    }
    // SAFETY: generate passes a live Control for the complete synchronous call.
    let control = unsafe { &*raw.cast::<Control<'_>>() };
    control.cancel.load(Ordering::Relaxed) || Instant::now() >= control.deadline
}
