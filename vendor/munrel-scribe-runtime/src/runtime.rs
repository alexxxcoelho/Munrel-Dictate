// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::chunk_cache::{chunk_key, ChunkCache};
use crate::server::{LlamaServerProcess, ServerError};
use crate::{verify_for_language, ScribeOutcome, ScribeRequest, SYSTEM_PROMPT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use thiserror::Error;
use tokio::sync::Semaphore;

/// Longest input one inference receives, in UTF-8 bytes. The trained window
/// is ~1 024 tokens; 1 200 bytes of French (~350 tokens) leaves room for the
/// prompt and a 1.3× output. At a typical speaking rate, 1 200 bytes is
/// roughly a minute and a half of speech.
pub const INPUT_BUDGET_BYTES: usize = 1200;

/// Blind lossless UTF-8 splitting, preferring complete sentences and keeping
/// separators. The fallback for text that arrives without STT blocks (cloud
/// transcription, a diarized rendering, history) and for a single block
/// bigger than the budget; [`group_blocks`] is the normal path.
pub(crate) fn request_chunks(mut input: &str) -> Vec<(&str, &str)> {
    let mut chunks = Vec::new();
    while input.len() > INPUT_BUDGET_BYTES {
        let mut end = INPUT_BUDGET_BYTES;
        while !input.is_char_boundary(end) {
            end -= 1;
        }
        let prefix = &input[..end];
        let boundary = prefix
            .char_indices()
            .rev()
            .find(|(i, c)| {
                *i >= 600 && c.is_whitespace() && prefix[..*i].ends_with(['.', '!', '?'])
            })
            .or_else(|| prefix.char_indices().rev().find(|(_, c)| c.is_whitespace()));
        let Some((end, _)) = boundary.filter(|(i, _)| *i > 0) else {
            // An oversized unbroken token cannot safely be split into independent prose.
            chunks.push((input, ""));
            return chunks;
        };
        let rest = &input[end..];
        let trimmed = rest.trim_start();
        let separator_len = rest.len() - trimmed.len();
        chunks.push((&input[..end], &rest[..separator_len]));
        input = trimmed;
    }
    chunks.push((input, ""));
    chunks
}

/// Greedy aggregation of whole STT blocks into inputs of at most
/// `max_bytes` UTF-8 bytes. Blocks are stacked while the sum (one space
/// between them) fits. When the next block would overflow, the group is
/// closed at the LAST block boundary that ends a sentence (`.`, `!`, `?`,
/// `…`), provided at least `min_bytes` are kept — the blocks after it carry
/// over to the next group; only when no such boundary exists is the group
/// closed at the overflow. A block is never split here: a single block over
/// the budget is its own group and gets the blind split inside `normalize`.
///
/// Why the sentence-end rule: blocks are speech-to-text chunks, cut in
/// the longest silence near 23 s — and a 300 ms silence in dictation falls
/// mid-sentence more often than not. Groups closed on a bare block boundary
/// made the model close and reopen sentences at the seams, dropping words;
/// a splitter that backs off to a sentence end did not. The decoder's
/// punctuation marks sentence ends; the silence does not.
pub fn group_blocks<'a>(
    blocks: impl IntoIterator<Item = &'a str>,
    max_bytes: usize,
) -> Vec<String> {
    group_blocks_with(blocks, max_bytes, max_bytes / 2)
}

/// [`group_blocks`] with an explicit floor for closing a group early at a
/// sentence end.
pub fn group_blocks_with<'a>(
    blocks: impl IntoIterator<Item = &'a str>,
    max_bytes: usize,
    min_bytes: usize,
) -> Vec<String> {
    let blocks: Vec<&str> = blocks
        .into_iter()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    let mut groups: Vec<String> = Vec::new();
    let mut start = 0;
    while start < blocks.len() {
        // Extend the group as far as the budget allows.
        let mut end = start + 1;
        let mut bytes = blocks[start].len();
        while end < blocks.len() && bytes + 1 + blocks[end].len() <= max_bytes {
            bytes += 1 + blocks[end].len();
            end += 1;
        }
        if end < blocks.len() {
            // Overflow ahead: back off to the last sentence-ending block that
            // still keeps `min_bytes`, so the next group starts a sentence.
            let mut cut = end;
            let mut kept = bytes;
            while !ends_a_sentence(blocks[cut - 1]) {
                if cut == start + 1 {
                    cut = end; // no sentence end at all: close at the overflow
                    break;
                }
                kept -= 1 + blocks[cut - 1].len();
                if kept < min_bytes {
                    cut = end; // backing off would leave too little
                    break;
                }
                cut -= 1;
            }
            end = cut;
        }
        groups.push(blocks[start..end].join(" "));
        start = end;
    }
    groups
}

fn ends_a_sentence(block: &str) -> bool {
    block
        .trim_end_matches(|c: char| {
            c.is_whitespace()
                || c == '"'
                || c == '\u{201d}'
                || c == '\u{bb}'
                || c == ')'
                || c == ']'
        })
        .ends_with(['.', '!', '?', '\u{2026}'])
}

const MODEL_ALIAS: &str = "budgie-scribe-v8";

#[derive(Debug, Clone)]
pub struct ScribeRuntimeConfig {
    pub server_path: PathBuf,
    pub model_path: PathBuf,
    pub context_size: u32,
    pub n_gpu_layers: u32,
    /// `--device` value (e.g. `Vulkan0`). `None` lets [`ScribeRuntime::load`]
    /// pick the dedicated GPU ([`crate::auto_device`]); set it to force one.
    pub device: Option<String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
}
impl ScribeRuntimeConfig {
    pub fn new(server_path: impl Into<PathBuf>, model_path: impl Into<PathBuf>) -> Self {
        Self {
            server_path: server_path.into(),
            model_path: model_path.into(),
            context_size: if cfg!(any(target_os = "ios", target_os = "android")) {
                2048
            } else {
                4096
            },
            n_gpu_layers: 999,
            device: None,
            // Nothing waits on this any more (the host warms the model in the background),
            // so a slow first load on a busy GPU is a delay, not a failure.
            startup_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ScribeError {
    #[error("llama-server not found: {0}")]
    MissingServer(PathBuf),
    #[error("Scribe GGUF not found: {0}")]
    MissingModel(PathBuf),
    #[error("failed to start Scribe: {0}")]
    Start(String),
    #[error("Scribe server exited: {0}")]
    ServerExit(String),
    #[error("Scribe server was not ready within {0:?}")]
    StartupTimeout(Duration),
    #[error("Scribe is already processing a request")]
    Busy,
    #[error("Scribe request queue is full")]
    QueueFull,
    #[error("Scribe request waited longer than {0:?} for inference")]
    QueueTimeout(Duration),
    #[error("Scribe inference exceeded {0:?}")]
    Timeout(Duration),
    #[error("Scribe server stopped")]
    ServerStopped,
    #[error("Scribe inference failed: {0}")]
    Inference(String),
}

impl From<ServerError> for ScribeError {
    fn from(error: ServerError) -> Self {
        match error {
            ServerError::MissingServer(path) => Self::MissingServer(path),
            ServerError::Start(e) => Self::Start(e),
            ServerError::Exited(status) => Self::ServerExit(status),
            ServerError::StartupTimeout(timeout) => Self::StartupTimeout(timeout),
            ServerError::Stopped => Self::ServerStopped,
        }
    }
}

/// Scribe's own `llama-server` arguments (the process adds host, port and
/// API key — see [`crate::server::server_args`]).
fn scribe_args(config: &ScribeRuntimeConfig) -> Vec<OsString> {
    let mut args = vec![OsString::from("--model"), config.model_path.clone().into()];
    args.extend(
        [
            "--alias",
            MODEL_ALIAS,
            "--ctx-size",
            &config.context_size.to_string(),
            "--n-gpu-layers",
            &config.n_gpu_layers.to_string(),
            "--parallel",
            "1",
            "--jinja",
            "--no-webui",
        ]
        .into_iter()
        .map(OsString::from),
    );
    // Pinned only when known: without it llama.cpp spreads the layers over
    // every GPU, iGPU included (see `device`).
    if let Some(device) = &config.device {
        args.push(OsString::from("--device"));
        args.push(OsString::from(device));
    }
    args
}

pub struct ScribeRuntime {
    process: Arc<LlamaServerProcess>,
    client: Client,
    request_timeout: Duration,
    admission: Arc<Semaphore>,
    queue_slots: Arc<Semaphore>,
    accepting: AtomicBool,
    /// Chunks already normalized, keyed by exact prompt. Tied to this runtime,
    /// hence to its model: loading another model starts with an empty cache.
    cache: Arc<ChunkCache>,
}
impl ScribeRuntime {
    pub fn process_id(&self) -> Option<u32> {
        self.process.process_id()
    }
    pub fn load(mut config: ScribeRuntimeConfig) -> Result<Self, ScribeError> {
        if !config.server_path.is_file() {
            return Err(ScribeError::MissingServer(config.server_path));
        }
        if !config.model_path.is_file() {
            return Err(ScribeError::MissingModel(config.model_path));
        }
        if config.device.is_none() {
            config.device = crate::device::auto_device(&config.server_path);
        }
        let process = LlamaServerProcess::spawn(
            &config.server_path,
            &scribe_args(&config),
            config.startup_timeout,
        )?;
        Ok(Self {
            process: Arc::new(process),
            client: Client::new(),
            request_timeout: config.request_timeout,
            admission: Arc::new(Semaphore::new(1)),
            queue_slots: Arc::new(Semaphore::new(4)),
            accepting: AtomicBool::new(true),
            cache: Arc::new(ChunkCache::default()),
        })
    }

    /// One tiny completion right after loading, with the same system prompt
    /// and control line as a take: the server builds its pipelines and keeps
    /// the prompt prefix, so the first dictation does not pay for a cold
    /// start. The output is thrown away. Blocking: worker threads only, and
    /// before the runtime is shared.
    pub fn warm_up(&self, language: &str) -> Result<(), ScribeError> {
        const WARM_UP_TIMEOUT: Duration = Duration::from_secs(30);
        let request = ChatRequest {
            model: MODEL_ALIAS,
            messages: [
                ChatMessage {
                    role: "system",
                    content: SYSTEM_PROMPT.to_owned(),
                },
                ChatMessage {
                    role: "user",
                    content: crate::warm_up_request(language).user_prompt(),
                },
            ],
            temperature: 0.0,
            top_k: 1,
            max_tokens: 8,
            stream: false,
            reasoning_effort: "none",
            chat_template_kwargs: ChatTemplateKwargs {
                enable_thinking: false,
            },
        };
        reqwest::blocking::Client::builder()
            .timeout(WARM_UP_TIMEOUT)
            .build()
            .map_err(http_error)?
            .post(format!("{}/v1/chat/completions", self.process.endpoint()))
            .bearer_auth(self.process.api_key())
            .json(&request)
            .send()
            .map_err(http_error)?
            .error_for_status()
            .map_err(http_error)?;
        Ok(())
    }

    /// Normalize one chunk ahead of Stop, so that [`Self::normalize`] finds it
    /// in the cache. `request.input` must be a chunk that `request_chunks`
    /// keeps whole (see [`crate::stable_chunks`]); the outcome is only filed,
    /// never returned. Goes through the same bounded admission as a take.
    pub async fn prefetch(&self, request: ScribeRequest) -> Result<(), ScribeError> {
        self.normalize(request).await.map(|_| ())
    }

    /// Chunks currently filed in the cache.
    pub fn cached_chunks(&self) -> usize {
        self.cache.len()
    }
    pub async fn normalize(&self, request: ScribeRequest) -> Result<ScribeOutcome, ScribeError> {
        self.normalize_observed(request, None).await
    }

    /// Admission is FIFO, bounded to four active or waiting takes. The owned
    /// worker retains its permit if a UI/client task is cancelled, so the next
    /// take cannot overlap a calculation still running in llama-server.
    pub async fn normalize_observed(
        &self,
        request: ScribeRequest,
        on_inference: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<ScribeOutcome, ScribeError> {
        const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
        let total_started = std::time::Instant::now();
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(ScribeError::ServerStopped);
        }
        let queue_slot = Arc::clone(&self.queue_slots)
            .try_acquire_owned()
            .map_err(|_| ScribeError::QueueFull)?;
        let permit =
            tokio::time::timeout(QUEUE_TIMEOUT, Arc::clone(&self.admission).acquire_owned())
                .await
                .map_err(|_| ScribeError::QueueTimeout(QUEUE_TIMEOUT))?
                .map_err(|_| ScribeError::ServerStopped)?;
        tracing::info!(
            process_id = ?self.process_id(),
            queue_wait_ms = total_started.elapsed().as_millis(),
            "[Scribe] inference admitted"
        );
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(ScribeError::ServerStopped);
        }
        self.process.ensure_alive()?;
        if let Some(on_inference) = on_inference {
            on_inference();
        }
        let process = Arc::clone(&self.process);
        let client = self.client.clone();
        let request_timeout = self.request_timeout;
        let cache = Arc::clone(&self.cache);
        let worker = tokio::spawn(async move {
            let _permit = permit;
            let _queue_slot = queue_slot;
            Self::normalize_admitted(process, client, request_timeout, cache, request).await
        });
        let result = worker
            .await
            .map_err(|e| ScribeError::Inference(e.to_string()))?;
        tracing::info!(
            process_id = ?self.process_id(),
            total_ms = total_started.elapsed().as_millis(),
            accepted = result.as_ref().is_ok_and(|outcome| !outcome.fallback),
            "[Scribe] inference finished"
        );
        result
    }

    /// Free-form local completion for the host application's prompt presets
    /// (for example translation): same bundle, same bounded admission, but **no linguistic
    /// guard** — the output is meant to be in another language, so the
    /// normaliser's language/term checks would reject it by construction.
    ///
    /// The caller supplies both messages; this method invents no prompt. An
    /// empty completion is an error so a preset can never blank a transcript.
    pub async fn complete(
        &self,
        system: &str,
        user: &str,
        max_output_tokens: u32,
    ) -> Result<String, ScribeError> {
        const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(ScribeError::ServerStopped);
        }
        let queue_slot = Arc::clone(&self.queue_slots)
            .try_acquire_owned()
            .map_err(|_| ScribeError::QueueFull)?;
        let permit =
            tokio::time::timeout(QUEUE_TIMEOUT, Arc::clone(&self.admission).acquire_owned())
                .await
                .map_err(|_| ScribeError::QueueTimeout(QUEUE_TIMEOUT))?
                .map_err(|_| ScribeError::ServerStopped)?;
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(ScribeError::ServerStopped);
        }
        self.process.ensure_alive()?;
        let process = Arc::clone(&self.process);
        let client = self.client.clone();
        // A translation writes as many tokens as it reads; the normaliser's
        // 10 s request budget is too tight for a paragraph.
        let timeout = self.request_timeout.max(Duration::from_secs(60));
        let system = system.to_owned();
        let user = user.to_owned();
        let max_tokens = max_output_tokens.clamp(16, 4096);
        let worker = tokio::spawn(async move {
            let _permit = permit;
            let _queue_slot = queue_slot;
            let response: ChatResponse = tokio::time::timeout(
                timeout,
                client
                    .post(format!("{}/v1/chat/completions", process.endpoint()))
                    .bearer_auth(process.api_key())
                    .json(&ChatRequest {
                        model: MODEL_ALIAS,
                        messages: [
                            ChatMessage {
                                role: "system",
                                content: system,
                            },
                            ChatMessage {
                                role: "user",
                                content: user,
                            },
                        ],
                        temperature: 0.0,
                        top_k: 1,
                        max_tokens,
                        stream: false,
                        reasoning_effort: "none",
                        chat_template_kwargs: ChatTemplateKwargs {
                            enable_thinking: false,
                        },
                    })
                    .send(),
            )
            .await
            .map_err(|_| ScribeError::Timeout(timeout))?
            .map_err(http_error)?
            .error_for_status()
            .map_err(http_error)?
            .json()
            .await
            .map_err(http_error)?;
            let choice =
                response.choices.into_iter().next().ok_or_else(|| {
                    ScribeError::Inference("completion contained no choice".into())
                })?;
            if choice.finish_reason.as_deref() == Some("length") {
                return Err(ScribeError::Inference(
                    "generation exhausted its output budget".into(),
                ));
            }
            let output = choice.message.content.trim().to_owned();
            if output.is_empty() {
                return Err(ScribeError::Inference("empty completion".into()));
            }
            Ok(output)
        });
        worker
            .await
            .map_err(|e| ScribeError::Inference(e.to_string()))?
    }

    async fn normalize_admitted(
        process: Arc<LlamaServerProcess>,
        client: Client,
        request_timeout: Duration,
        cache: Arc<ChunkCache>,
        request: ScribeRequest,
    ) -> Result<ScribeOutcome, ScribeError> {
        // Bound each inference for file imports as well as short dictations.
        // 1200 UTF-8 bytes leave room for the prompt and output in a 4096-token context.
        let mut output = String::new();
        let mut warnings = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let chunks = request_chunks(&request.input);
        tracing::info!(
            chunk_count = chunks.len(),
            input_bytes = request.input.len(),
            "[Scribe] exact chunks prepared"
        );
        let started = std::time::Instant::now();
        let (mut cache_hits, mut computed_chunks) = (0usize, 0usize);
        // A chunk the guard turns down stays raw in place; the others keep
        // their clean-up. Only a take where no chunk passed is a fallback.
        let (mut cleaned_chunks, mut raw_chunks) = (0usize, 0usize);
        let mut first_rejection: Option<ScribeOutcome> = None;
        for (text, separator) in chunks {
            if text.trim().is_empty() {
                output.push_str(text);
                output.push_str(separator);
                continue;
            }
            let mut chunk = request.clone();
            chunk.input = text.to_owned();
            // Looked up once the admission is held: a chunk another request
            // was computing a moment ago is already filed by now.
            let key = chunk_key(&chunk);
            let result = if let Some(cached) = cache.get(&key) {
                cache_hits += 1;
                tracing::info!(
                    input_bytes = text.len(),
                    "[Scribe] chunk served from the cache"
                );
                cached
            } else {
                computed_chunks += 1;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let computed = match tokio::time::timeout(
                    request_timeout.min(remaining),
                    Self::normalize_inner_with(&process, &client, chunk),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(error)) => {
                        // A failed HTTP exchange does not prove that generation
                        // stopped. Retire the sidecar before admitting another
                        // request on this runtime.
                        let stopped = Arc::clone(&process);
                        tokio::task::spawn_blocking(move || stopped.shutdown_and_wait())
                            .await
                            .map_err(|e| ScribeError::Inference(e.to_string()))?;
                        return Err(error);
                    }
                    Err(_) => {
                        // HTTP cancellation does not stop llama-server's compute.
                        // Keep admission until the server is actually gone.
                        let stopped = Arc::clone(&process);
                        tokio::task::spawn_blocking(move || stopped.shutdown_and_wait())
                            .await
                            .map_err(|e| ScribeError::Inference(e.to_string()))?;
                        return Err(ScribeError::Timeout(request_timeout));
                    }
                };
                cache.insert(key, computed.clone());
                computed
            };
            if result.fallback {
                raw_chunks += 1;
                tracing::info!(
                    input_bytes = text.len(),
                    reason = ?result.fallback_reason,
                    "[Scribe] chunk rejected by the guard; kept raw"
                );
                output.push_str(text);
                output.push_str(separator);
                warnings.extend(result.warnings.iter().cloned());
                first_rejection.get_or_insert(result);
                continue;
            }
            cleaned_chunks += 1;
            output.push_str(&result.output);
            output.push_str(separator);
            warnings.extend(result.warnings);
        }
        tracing::info!(
            cache_hits,
            computed_chunks,
            cleaned_chunks,
            raw_chunks,
            input_bytes = request.input.len(),
            inference_ms = started.elapsed().as_millis(),
            "[Timing] request done: cache hits vs chunks computed"
        );
        if cleaned_chunks == 0 {
            if let Some(rejected) = first_rejection {
                // Nothing passed: the take stays raw.
                return Ok(ScribeOutcome {
                    output: request.input.clone(),
                    warnings,
                    ..rejected
                });
            }
        }
        Ok(ScribeOutcome {
            raw_chunks,
            ..ScribeOutcome::accepted(output, warnings)
        })
    }

    /// [`Self::normalize`] over the speech-to-text blocks: whole blocks are
    /// grouped up to [`INPUT_BUDGET_BYTES`] ([`group_blocks`]) and each group
    /// is normalized as one take. Same contract as `normalize`: a rejected
    /// group stays raw in place, the others keep their clean-up; only when
    /// no group passed does the take come back raw (the blocks joined by a
    /// space). `template` carries the
    /// control line and language; its `input` is ignored.
    pub async fn normalize_blocks(
        &self,
        blocks: &[String],
        template: &ScribeRequest,
    ) -> Result<ScribeOutcome, ScribeError> {
        let raw = blocks
            .iter()
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut output = String::new();
        let mut warnings = Vec::new();
        let (mut cleaned, mut raw_chunks) = (0usize, 0usize);
        let mut first_rejection: Option<ScribeOutcome> = None;
        for group in group_blocks(blocks.iter().map(String::as_str), INPUT_BUDGET_BYTES) {
            let mut request = template.clone();
            request.input = group.clone();
            let result = self.normalize(request).await?;
            let text = if result.fallback {
                group.trim().to_owned()
            } else {
                result.output.clone()
            };
            if result.fallback {
                raw_chunks += 1;
                warnings.extend(result.warnings.iter().cloned());
                first_rejection.get_or_insert(result);
            } else {
                cleaned += 1;
                raw_chunks += result.raw_chunks;
                warnings.extend(result.warnings);
            }
            if !output.is_empty() && !text.is_empty() {
                output.push(' ');
            }
            output.push_str(&text);
        }
        if cleaned == 0 {
            if let Some(rejected) = first_rejection {
                return Ok(ScribeOutcome {
                    output: raw,
                    warnings,
                    ..rejected
                });
            }
        }
        Ok(ScribeOutcome {
            raw_chunks,
            ..ScribeOutcome::accepted(output, warnings)
        })
    }

    /// Returns whether the owned server process is still alive.
    pub fn is_running(&self) -> bool {
        self.accepting.load(Ordering::SeqCst) && self.process.is_running()
    }

    #[cfg(test)]
    async fn normalize_inner(&self, request: ScribeRequest) -> Result<ScribeOutcome, ScribeError> {
        Self::normalize_inner_with(&self.process, &self.client, request).await
    }

    async fn normalize_inner_with(
        process: &LlamaServerProcess,
        client: &Client,
        request: ScribeRequest,
    ) -> Result<ScribeOutcome, ScribeError> {
        let token_started = std::time::Instant::now();
        let tokenized: TokenizeResponse = client
            .post(format!("{}/tokenize", process.endpoint()))
            .bearer_auth(process.api_key())
            .json(&TokenizeRequest {
                content: &request.input,
                add_special: false,
                parse_special: false,
            })
            .send()
            .await
            .map_err(http_error)?
            .error_for_status()
            .map_err(http_error)?
            .json()
            .await
            .map_err(http_error)?;
        let token_ms = token_started.elapsed().as_millis();
        let max_tokens = ((tokenized.tokens.len() as f32 * 1.3).ceil() as usize + 32) as u32;
        let generation_started = std::time::Instant::now();
        let response: ChatResponse = client
            .post(format!("{}/v1/chat/completions", process.endpoint()))
            .bearer_auth(process.api_key())
            .json(&ChatRequest {
                model: MODEL_ALIAS,
                messages: [
                    ChatMessage {
                        role: "system",
                        content: SYSTEM_PROMPT.to_owned(),
                    },
                    ChatMessage {
                        role: "user",
                        content: request.user_prompt(),
                    },
                ],
                temperature: 0.0,
                top_k: 1,
                max_tokens,
                stream: false,
                reasoning_effort: "none",
                chat_template_kwargs: ChatTemplateKwargs {
                    enable_thinking: false,
                },
            })
            .send()
            .await
            .map_err(http_error)?
            .error_for_status()
            .map_err(http_error)?
            .json()
            .await
            .map_err(http_error)?;
        let generation_ms = generation_started.elapsed().as_millis();
        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ScribeError::Inference("completion contained no choice".into()))?;
        if choice.finish_reason.as_deref() == Some("length") {
            return Err(ScribeError::Inference(
                "generation exhausted its output budget".into(),
            ));
        }
        let output = choice.message.content.trim().to_owned();
        let guard_started = std::time::Instant::now();
        let faults = verify_for_language(
            &request.input,
            &output,
            &request.control,
            &request.language,
            &request.terms,
        );
        tracing::info!(
            process_id = ?process.process_id(),
            input_bytes = request.input.len(),
            input_tokens = tokenized.tokens.len(),
            output_bytes = output.len(),
            tokenize_ms = token_ms,
            generation_ms,
            guard_ms = guard_started.elapsed().as_millis(),
            fault_count = faults.len(),
            "[Scribe] chunk timings"
        );
        if !crate::guard_accepts(&faults) {
            for fault in &faults {
                tracing::warn!(
                    kind = fault.kind.as_str(),
                    severity = ?fault.severity,
                    message = %fault.message,
                    evidence = %fault.evidence,
                    "[Scribe] guard fault"
                );
            }
            Ok(ScribeOutcome::rejected(request.input, faults))
        } else {
            Ok(ScribeOutcome::accepted(output, faults))
        }
    }
    /// Terminates the owned sidecar without waiting for process teardown.
    ///
    /// This is explicit because application runtimes stored in statics are not
    /// guaranteed to run `Drop` during process shutdown.
    pub fn shutdown(&self) {
        self.accepting.store(false, Ordering::SeqCst);
        self.process.shutdown();
    }

    /// Drain the current calculation before replacing a model. New requests
    /// fail while an old runtime retires; its already admitted job finishes.
    pub async fn shutdown_when_idle(&self) {
        self.accepting.store(false, Ordering::SeqCst);
        if let Ok(_permit) = self.admission.acquire().await {
            let process = Arc::clone(&self.process);
            let _ = tokio::task::spawn_blocking(move || process.shutdown_and_wait()).await;
        }
    }

    /// Terminates the sidecar and waits until it has released the model file.
    ///
    /// Call this from a blocking worker before replacing or deleting the GGUF.
    pub fn shutdown_and_wait(&self) {
        self.accepting.store(false, Ordering::SeqCst);
        self.process.shutdown_and_wait();
    }
}
fn http_error(error: reqwest::Error) -> ScribeError {
    if error.status() == Some(StatusCode::SERVICE_UNAVAILABLE) {
        ScribeError::Busy
    } else {
        ScribeError::Inference(error.to_string())
    }
}

#[derive(Serialize)]
struct TokenizeRequest<'a> {
    content: &'a str,
    add_special: bool,
    parse_special: bool,
}
#[derive(Deserialize)]
struct TokenizeResponse {
    tokens: Vec<serde_json::Value>,
}
#[derive(Serialize)]
struct ChatRequest {
    model: &'static str,
    messages: [ChatMessage; 2],
    temperature: f32,
    top_k: u32,
    max_tokens: u32,
    stream: bool,
    reasoning_effort: &'static str,
    chat_template_kwargs: ChatTemplateKwargs,
}
#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}
#[derive(Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}
#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}
#[derive(Deserialize)]
struct ChatChoice {
    message: ResponseMessage,
    finish_reason: Option<String>,
}
#[derive(Deserialize)]
struct ResponseMessage {
    content: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{Arc, Mutex},
        thread,
    };
    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut data = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8(data).unwrap()
    }
    fn respond(stream: &mut TcpStream, body: &str) {
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
        stream.write_all(response.as_bytes()).unwrap();
    }
    #[tokio::test]
    async fn loopback_contract_is_authenticated_and_exact() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let server = thread::spawn(move || {
            for (index, incoming) in listener.incoming().take(2).enumerate() {
                let mut stream = incoming.unwrap();
                captured.lock().unwrap().push(read_request(&mut stream));
                if index == 0 {
                    respond(&mut stream, r#"{"tokens":[1,2,3,4]}"#)
                } else {
                    respond(
                        &mut stream,
                        r#"{"choices":[{"message":{"content":"Bonjour."},"finish_reason":"stop"}]}"#,
                    )
                }
            }
        });
        let runtime = ScribeRuntime {
            process: Arc::new(LlamaServerProcess::unmanaged(
                format!("http://{addr}"),
                "secret",
            )),
            client: Client::new(),
            request_timeout: Duration::from_secs(2),
            admission: Arc::new(Semaphore::new(1)),
            queue_slots: Arc::new(Semaphore::new(4)),
            accepting: AtomicBool::new(true),
            cache: Arc::new(ChunkCache::default()),
        };
        let outcome = runtime
            .normalize_inner(ScribeRequest::french("bonjour"))
            .await
            .unwrap();
        assert_eq!(outcome.output, "Bonjour.");
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("POST /tokenize "));
        assert!(requests[1].starts_with("POST /v1/chat/completions "));
        for request in requests.iter() {
            assert!(request
                .to_ascii_lowercase()
                .contains("authorization: bearer secret"));
        }
        let body = requests[1].split("\r\n\r\n").nth(1).unwrap();
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["temperature"], 0.0);
        assert_eq!(json["top_k"], 1);
        assert_eq!(json["max_tokens"], 38);
        assert_eq!(json["reasoning_effort"], "none");
        assert_eq!(json["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(json["messages"][0]["content"], SYSTEM_PROMPT);
    }
    #[test]
    fn config_defaults_match_service_contract() {
        let c = ScribeRuntimeConfig::new("server", "model");
        assert_eq!(c.context_size, 4096);
        assert_eq!(c.n_gpu_layers, 999);
    }

    #[tokio::test]
    async fn admission_rejects_a_saturated_queue_without_waiting() {
        let runtime = ScribeRuntime {
            process: Arc::new(LlamaServerProcess::unmanaged(
                "http://127.0.0.1:1",
                "secret",
            )),
            client: Client::new(),
            request_timeout: Duration::from_secs(1),
            admission: Arc::new(Semaphore::new(1)),
            queue_slots: Arc::new(Semaphore::new(4)),
            accepting: AtomicBool::new(true),
            cache: Arc::new(ChunkCache::default()),
        };
        let _slots = (0..4)
            .map(|_| runtime.queue_slots.try_acquire().unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(
            runtime.normalize(ScribeRequest::french("bonjour")).await,
            Err(ScribeError::QueueFull)
        ));
    }
    #[test]
    fn scribe_args_are_unchanged_by_the_process_extraction() {
        let c = ScribeRuntimeConfig::new("server", "model.gguf");
        let args = scribe_args(&c);
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--model",
                "model.gguf",
                "--alias",
                MODEL_ALIAS,
                "--ctx-size",
                "4096",
                "--n-gpu-layers",
                "999",
                "--parallel",
                "1",
                "--jinja",
                "--no-webui"
            ]
        );
    }
    #[test]
    fn a_pinned_device_is_passed_to_llama_server() {
        let mut c = ScribeRuntimeConfig::new("server", "model.gguf");
        c.device = Some("Vulkan0".into());
        let args = scribe_args(&c);
        let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(&args[args.len() - 2..], ["--device", "Vulkan0"]);
        // No pin, no flag: llama.cpp's default selection is untouched.
        let none = scribe_args(&ScribeRuntimeConfig::new("server", "model.gguf"));
        assert!(!none.iter().any(|a| a == "--device"));
    }
    #[test]
    fn process_errors_keep_their_scribe_meaning() {
        assert_eq!(
            ScribeError::from(ServerError::Stopped),
            ScribeError::ServerStopped
        );
        assert_eq!(
            ScribeError::from(ServerError::Exited("1".into())),
            ScribeError::ServerExit("1".into())
        );
    }
}

#[cfg(test)]
mod group_tests {
    use super::{group_blocks, group_blocks_with};

    #[test]
    fn stacks_whole_blocks_up_to_the_budget_and_never_splits_one() {
        let blocks = ["aaaa", "bbbb", "cccc", "dddddddddddd", "ee"];
        // 4+1+4 = 9 fits in 10, adding "cccc" would make 14.
        assert_eq!(
            group_blocks(blocks, 10),
            vec!["aaaa bbbb", "cccc", "dddddddddddd", "ee"]
        );
        assert_eq!(group_blocks(["x"; 0], 10), Vec::<String>::new());
        assert_eq!(group_blocks(["  ", "a", ""], 10), vec!["a"]);
    }

    #[test]
    fn closes_a_group_at_the_last_sentence_end_before_the_overflow() {
        // "Une phrase A." + "un fragment B" = 27 bytes fit in 30, "suite C."
        // would overflow; only the FIRST block ends a sentence, so the group
        // closes there and the fragment carries over with its sentence (the
        // rest, 25 bytes, then fits in one group).
        let blocks = ["Une phrase A.", "un fragment B", "suite C.", "D."];
        assert_eq!(
            group_blocks_with(blocks, 30, 5),
            vec!["Une phrase A.", "un fragment B suite C. D."]
        );
        // No sentence end anywhere: close at the overflow, as before.
        assert_eq!(
            group_blocks_with(["aaaa", "bbbb", "cccc"], 10, 2),
            vec!["aaaa bbbb", "cccc"]
        );
        // Backing off would drop below the floor: close at the overflow.
        assert_eq!(
            group_blocks_with(["A.", "bbbbbbbb", "cccccccc"], 19, 8),
            vec!["A. bbbbbbbb", "cccccccc"]
        );
        // A closing quote after the period still counts as a sentence end.
        assert_eq!(
            group_blocks_with(["« A. »", "bbbbbb", "cccccc"], 16, 4),
            vec!["« A. »", "bbbbbb cccccc"]
        );
    }

    #[test]
    fn counts_utf8_bytes_not_characters() {
        // "éé" is 4 bytes: two of them plus a space is 9, a third would be 14.
        assert_eq!(group_blocks(["éé", "éé", "éé"], 9), vec!["éé éé", "éé"]);
    }
}

#[cfg(test)]
mod chunk_tests {
    use super::request_chunks;
    #[test]
    fn long_import_chunks_keep_unicode_words_and_paragraph_boundaries() {
        let input = "Écoute : rendez-vous jeudi à 14h30.\n\n".repeat(140);
        let chunks = request_chunks(&input);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|(text, _)| text.len() <= 1200));
        assert_eq!(
            chunks
                .iter()
                .map(|(text, sep)| format!("{text}{sep}"))
                .collect::<String>(),
            input
        );
        assert!(chunks
            .iter()
            .take(chunks.len() - 1)
            .all(|(text, _)| text.ends_with('.')));
    }
    #[test]
    fn short_and_empty_transcripts_are_unchanged() {
        for input in ["", "Bonjour.", "  Oui.\n"] {
            assert_eq!(request_chunks(input), vec![(input, "")]);
        }
    }
}
