// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! iPhone Scribe runs in the app process. No child process, socket or HTTP
//! client is involved. The native dependency isolates its GGML symbols from STT.
use crate::{
    local::{normalize_generated, qwen3_prompt, CancelOnDrop},
    ScribeError, ScribeOutcome, ScribeRequest, ScribeRuntimeConfig,
};
use munrel_scribe_ios::Engine;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

pub struct ScribeRuntime {
    engine: Arc<Mutex<Option<Engine>>>,
    cancelled: Arc<AtomicBool>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    admission: Arc<Semaphore>,
    queue_slots: Arc<Semaphore>,
}

impl ScribeRuntime {
    pub fn load(config: ScribeRuntimeConfig) -> Result<Self, ScribeError> {
        if !config.model_path.is_file() {
            return Err(ScribeError::MissingModel(config.model_path));
        }
        let engine = Engine::load(&config.model_path, config.context_size)
            .map_err(|error| ScribeError::Start(error.to_string()))?;
        Ok(Self {
            engine: Arc::new(Mutex::new(Some(engine))),
            cancelled: Arc::new(AtomicBool::new(false)),
            active_cancel: Arc::new(Mutex::new(None)),
            admission: Arc::new(Semaphore::new(1)),
            queue_slots: Arc::new(Semaphore::new(4)),
        })
    }
    pub fn process_id(&self) -> Option<u32> {
        None
    }
    /// One tiny generation right after loading, so the first dictation does
    /// not pay for a cold start. The output is thrown away. Blocking.
    pub fn warm_up(&self, language: &str) -> Result<(), ScribeError> {
        let mut slot = self.engine.lock().map_err(|_| ScribeError::ServerStopped)?;
        let engine = slot.as_mut().ok_or(ScribeError::ServerStopped)?;
        let never = Arc::new(AtomicBool::new(false));
        // Stopping on the token budget is expected here.
        let _ = engine.generate(
            &qwen3_prompt(&crate::warm_up_request(language)),
            8,
            Instant::now() + Duration::from_secs(30),
            &never,
        );
        Ok(())
    }
    pub fn is_running(&self) -> bool {
        !self.cancelled.load(Ordering::SeqCst)
    }
    pub async fn normalize(&self, request: ScribeRequest) -> Result<ScribeOutcome, ScribeError> {
        self.normalize_observed(request, None).await
    }
    pub async fn normalize_observed(
        &self,
        request: ScribeRequest,
        on_inference: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<ScribeOutcome, ScribeError> {
        const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
        if !self.is_running() {
            return Err(ScribeError::ServerStopped);
        }
        let queue = Arc::clone(&self.queue_slots)
            .try_acquire_owned()
            .map_err(|_| ScribeError::QueueFull)?;
        let admission =
            tokio::time::timeout(QUEUE_TIMEOUT, Arc::clone(&self.admission).acquire_owned())
                .await
                .map_err(|_| ScribeError::QueueTimeout(QUEUE_TIMEOUT))?
                .map_err(|_| ScribeError::ServerStopped)?;
        if !self.is_running() {
            return Err(ScribeError::ServerStopped);
        }
        if let Some(observer) = on_inference {
            observer();
        }
        let engine = Arc::clone(&self.engine);
        let cancelled = Arc::clone(&self.cancelled);
        let active_cancel = Arc::clone(&self.active_cancel);
        let request_cancel = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(Arc::clone(&request_cancel));
        // The blocking worker owns admission until native inference actually
        // stops, even if its caller is cancelled. Never overlap two decodes.
        tokio::task::spawn_blocking(move || {
            let _queue = queue;
            let _admission = admission;
            let mut slot = engine.lock().map_err(|_| ScribeError::ServerStopped)?;
            let engine = slot.as_mut().ok_or(ScribeError::ServerStopped)?;
            let deadline = Instant::now() + Duration::from_secs(120);
            *active_cancel
                .lock()
                .map_err(|_| ScribeError::ServerStopped)? = Some(Arc::clone(&request_cancel));
            let result = normalize_generated(request, |chunk| {
                if cancelled.load(Ordering::SeqCst) || request_cancel.load(Ordering::SeqCst) {
                    return Err(ScribeError::ServerStopped);
                }
                // Bound generation even for oversized unbroken input. The
                // engine separately rejects context overflow and truncation.
                let budget = ((engine
                    .token_count(&chunk.input)
                    .map_err(|error| ScribeError::Inference(error.to_string()))?
                    as f32
                    * 1.3)
                    .ceil() as u32
                    + 32)
                    .min(1536);
                engine
                    .generate(&qwen3_prompt(chunk), budget, deadline, &request_cancel)
                    .map_err(|error| ScribeError::Inference(error.to_string()))
            });
            if let Ok(mut active) = active_cancel.lock() {
                active.take();
            }
            result
        })
        .await
        .map_err(|error| ScribeError::Inference(error.to_string()))?
    }
    pub async fn prefetch(&self, _request: ScribeRequest) -> Result<(), ScribeError> {
        // On-device iOS runtime runs in-process without a chunk cache.
        Ok(())
    }

    pub fn cached_chunks(&self) -> usize {
        0
    }

    pub async fn normalize_blocks(
        &self,
        blocks: &[String],
        template: &ScribeRequest,
    ) -> Result<ScribeOutcome, ScribeError> {
        let mut request = template.clone();
        request.input = blocks
            .iter()
            .map(|block| block.trim())
            .filter(|block| !block.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        self.normalize(request).await
    }
    pub fn shutdown(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(active) = self.active_cancel.lock() {
            if let Some(cancel) = active.as_ref() {
                cancel.store(true, Ordering::SeqCst);
            }
        }
    }
    pub async fn shutdown_when_idle(&self) {
        self.shutdown();
        let engine = Arc::clone(&self.engine);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut slot) = engine.lock() {
                slot.take();
            }
        })
        .await;
    }
    pub fn shutdown_and_wait(&self) {
        self.shutdown();
        if let Ok(mut slot) = self.engine.lock() {
            slot.take();
        }
    }
}
