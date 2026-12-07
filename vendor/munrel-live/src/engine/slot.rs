// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The loaded speech model, shared by the live loop, the meeting turns and
//! file imports.
//!
//! The slot holds the engine behind a `std` mutex, and each user locks it per
//! decode. Every user is a plain worker thread.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use munrel_stt_v2::{
    BatchTranscoder, DecodeWindow, TimedWord, TranscoderDescriptor, COHERE_TRANSCRIBE,
};

use super::UnifiedSttEngine;
use crate::error::LiveError;
use crate::models::EngineSpec;

struct Loaded {
    path: PathBuf,
    engine: UnifiedSttEngine,
}

/// Cheap to clone; every clone is the same slot. Keep one per app so the
/// model stays warm between takes (a cold load is seconds on Metal).
///
/// Idle unloading: every [`EngineSlot::ensure`] and [`EngineSlot::with`]
/// marks the slot used;
/// [`EngineSlot::spawn_idle_reaper`] drops the model once it has been idle
/// for [`EngineSlot::set_idle_ttl`], unless the host says it is busy (a take
/// in progress keeps it even through a long silence).
#[derive(Clone)]
pub struct EngineSlot {
    inner: Arc<Mutex<Option<Loaded>>>,
    idle: Arc<Idle>,
}

/// Idle bookkeeping shared by every clone of the slot.
struct Idle {
    last_use: Mutex<Instant>,
    ttl_secs: AtomicU64,
    reaper: AtomicBool,
}

/// `u64::MAX` seconds stands for "never".
const NEVER: u64 = u64::MAX;
/// How often the reaper looks. A zero TTL therefore means "unload within this
/// delay after the last use".
pub const REAPER_TICK: Duration = Duration::from_secs(5);

impl Default for EngineSlot {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            idle: Arc::new(Idle {
                last_use: Mutex::new(Instant::now()),
                // Default of 60 minutes until the host says otherwise.
                ttl_secs: AtomicU64::new(60 * 60),
                reaper: AtomicBool::new(false),
            }),
        }
    }
}

/// The idle rule, pure: unload when loaded, not busy, a TTL is set and the
/// model has not been used for at least that long.
pub fn idle_expired(loaded: bool, busy: bool, idle_for: Duration, ttl: Option<Duration>) -> bool {
    match ttl {
        Some(ttl) => loaded && !busy && idle_for >= ttl,
        None => false,
    }
}

impl EngineSlot {
    pub fn new() -> Self {
        Self::default()
    }

    fn touch(&self) {
        if let Ok(mut last) = self.idle.last_use.lock() {
            *last = Instant::now();
        }
    }

    /// How long an unused model stays loaded (`None` = forever). Takes
    /// effect at the reaper's next look.
    pub fn set_idle_ttl(&self, ttl: Option<Duration>) {
        let secs = ttl.map_or(NEVER, |d| d.as_secs());
        self.idle.ttl_secs.store(secs, Ordering::SeqCst);
    }

    pub fn idle_ttl(&self) -> Option<Duration> {
        match self.idle.ttl_secs.load(Ordering::SeqCst) {
            NEVER => None,
            secs => Some(Duration::from_secs(secs)),
        }
    }

    /// Starts the idle reaper thread (once per slot; later calls do nothing).
    /// `busy` is asked before unloading: true while a take or an import may
    /// still need the model. The unload itself runs on the reaper thread
    /// (the engine's native drop can take ~100 ms), and only when the slot
    /// is free: a decode in flight holds the lock, so it is skipped then.
    pub fn spawn_idle_reaper(&self, busy: impl Fn() -> bool + Send + 'static) {
        if self.idle.reaper.swap(true, Ordering::SeqCst) {
            return;
        }
        let slot = self.clone();
        let spawned = std::thread::Builder::new()
            .name("munrel-stt-idle".into())
            .spawn(move || loop {
                std::thread::sleep(REAPER_TICK);
                slot.unload_if_idle(&busy);
            });
        if spawned.is_err() {
            self.idle.reaper.store(false, Ordering::SeqCst);
        }
    }

    /// One look of the reaper. True when the model was dropped.
    pub fn unload_if_idle(&self, busy: &dyn Fn() -> bool) -> bool {
        let idle_for = self
            .idle
            .last_use
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default();
        if !idle_expired(self.is_loaded(), busy(), idle_for, self.idle_ttl()) {
            return false;
        }
        // try_lock: never wait behind a decode.
        let previous = match self.inner.try_lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => return false,
        };
        match previous {
            Some(loaded) => {
                tracing::info!(path = %loaded.path.display(), idle_secs = idle_for.as_secs(), "STT model unloaded (idle)");
                drop(loaded);
                true
            }
            None => false,
        }
    }

    /// Load `spec` unless it is already the loaded model. Blocking.
    pub fn ensure(&self, spec: &EngineSpec) -> Result<(), LiveError> {
        self.touch();
        let mut guard = self.inner.lock().map_err(|_| poisoned())?;
        if guard
            .as_ref()
            .is_some_and(|loaded| loaded.path == spec.model_path)
        {
            return Ok(());
        }
        // Drop the previous model before loading the next: two resident
        // models would be a GPU-memory spike, so the old one is dropped first.
        *guard = None;
        let started = std::time::Instant::now();
        let mut engine = spec.load()?;
        engine.warmup();
        tracing::info!(
            path = %spec.model_path.display(),
            engine = engine.engine_type(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "STT model loaded"
        );
        *guard = Some(Loaded {
            path: spec.model_path.clone(),
            engine,
        });
        drop(guard);
        self.touch();
        Ok(())
    }

    pub fn is_loaded(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    /// Path of the loaded model, if any.
    pub fn loaded_path(&self) -> Option<PathBuf> {
        self.inner
            .lock()
            .ok()?
            .as_ref()
            .map(|loaded| loaded.path.clone())
    }

    pub fn unload(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = None;
        }
    }

    /// Run `f` on the loaded engine (holds the lock for the whole call).
    pub fn with<R>(&self, f: impl FnOnce(&mut UnifiedSttEngine) -> R) -> Result<R, LiveError> {
        let mut guard = self.inner.lock().map_err(|_| poisoned())?;
        let loaded = guard
            .as_mut()
            .ok_or_else(|| LiveError::stt("STT engine not loaded"))?;
        let out = f(&mut loaded.engine);
        drop(guard);
        self.touch();
        Ok(out)
    }

    /// Lock-free handle able to abort the decode in flight (transcribe.cpp
    /// families only). Take it while the slot is idle.
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    pub fn cancel_handle(&self) -> Option<munrel_stt_v2::CancelHandle> {
        self.with(|engine| engine.cancel_handle()).ok().flatten()
    }
}

fn poisoned() -> LiveError {
    LiveError::stt("STT engine lock poisoned")
}

/// `BatchTranscoder` over the slot, for `munrel_stt_v2::VadBatchSession`.
/// It reports the loaded engine's own descriptor, so each family is planned
/// with its own limits.
pub struct SlotTranscoder {
    pub slot: EngineSlot,
}

impl BatchTranscoder for SlotTranscoder {
    type Error = LiveError;

    fn descriptor(&self) -> &'static TranscoderDescriptor {
        // The slot is loaded before a session is built over it. If it ever
        // is not, Cohere's descriptor is the safe fallback: it is the strictest
        // measured one (silence gate required, bounded decode length).
        self.slot
            .with(|engine| engine.descriptor())
            .unwrap_or(&COHERE_TRANSCRIBE)
    }

    fn transcribe_window(
        &mut self,
        mono_pcm_16khz: &[f32],
        window: DecodeWindow,
    ) -> Result<Vec<TimedWord>, Self::Error> {
        self.slot
            .with(|engine| engine.transcribe_window(mono_pcm_16khz, window))?
    }

    fn set_text_context(&mut self, previous_text: &str) {
        let _ = self
            .slot
            .with(|engine| engine.set_text_context(previous_text));
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    #[test]
    fn idle_rule() {
        let min = Duration::from_secs(60);
        assert!(idle_expired(true, false, min, Some(min)));
        assert!(
            !idle_expired(true, true, min * 10, Some(min)),
            "busy keeps it"
        );
        assert!(
            !idle_expired(false, false, min * 10, Some(min)),
            "nothing loaded"
        );
        assert!(!idle_expired(true, false, min * 10, None), "never");
        assert!(
            idle_expired(true, false, Duration::ZERO, Some(Duration::ZERO)),
            "immediately"
        );
        assert!(!idle_expired(
            true,
            false,
            Duration::from_secs(59),
            Some(min)
        ));
    }

    #[test]
    fn ttl_round_trip() {
        let slot = EngineSlot::new();
        assert_eq!(slot.idle_ttl(), Some(Duration::from_secs(3600)));
        slot.set_idle_ttl(None);
        assert_eq!(slot.idle_ttl(), None);
        slot.set_idle_ttl(Some(Duration::ZERO));
        assert_eq!(slot.idle_ttl(), Some(Duration::ZERO));
        assert!(!slot.unload_if_idle(&|| false), "nothing loaded");
    }
}
