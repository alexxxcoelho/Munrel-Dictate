// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! One task per running job: everything between "the scheduler gave me a
//! slot" and "the job reached a terminal status".
//!
//! The worker is the only writer of `jobs/<id>/payload.part`. It:
//!
//! 1. honours [`crate::ExistingFilePolicy::ReuseIfValid`] (a valid file
//!    already at the destination completes the job with zero HTTP traffic);
//! 2. refuses to start when the free space cannot hold `expected_size`;
//! 3. resumes with `Range: bytes=N-` (plus `If-Range` when a validator was
//!    cached), re-hashing the bytes already on disk so the running SHA-256
//!    stays exact;
//! 4. streams the body chunk by chunk, with a per-chunk stall timeout, a
//!    smoothed speed estimate and throttled `Progress` events;
//! 5. hands over to [`crate::finalize`] for verification and the atomic move.
//!
//! Pause, cancel and shutdown all arrive the same way — through the job's
//! [`JobHandle`] — and are checked at every chunk and every stage boundary.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, LOCATION, RANGE, USER_AGENT,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::finalize;
use crate::manager::{record_error, release_handle, Inner};
use crate::persist::{self, JobMeta, PART_FILE};
use crate::state::{JobHandle, StopReason};
use crate::{
    Checksum, DownloadError, DownloadErrorKind, DownloadEvent, DownloadId, DownloadItem,
    DownloadProgress, DownloadStatus, ExistingFilePolicy,
};

/// How often a running job may emit a `Progress` event.
const PROGRESS_EVENT_INTERVAL: Duration = Duration::from_millis(250);
/// How often a running job may rewrite `state.json` just for progress.
const PROGRESS_PERSIST_INTERVAL: Duration = Duration::from_secs(2);
/// Width of one speed-measurement window.
const SPEED_WINDOW: Duration = Duration::from_secs(1);
/// Redirect hops a single transfer may follow before giving up.
const MAX_REDIRECTS: usize = 10;
/// Weight of the newest window in the smoothed speed.
const SPEED_ALPHA: f64 = 0.4;

/// Why a worker stopped before completing.
pub(crate) enum WorkerStop {
    /// The caller (or the manager) asked for it. The status has already been
    /// set by whoever asked.
    Stopped(StopReason),
    /// The transfer failed. The status is still the running one; the retry
    /// policy decides what it becomes.
    Failed(DownloadError),
}

impl From<DownloadError> for WorkerStop {
    fn from(error: DownloadError) -> Self {
        Self::Failed(error)
    }
}

/// What a successful job hands back to the event layer.
pub(crate) struct Completion {
    pub destination: std::path::PathBuf,
    pub metadata: serde_json::Value,
    pub size: u64,
    pub finished_at: DateTime<Utc>,
}

/// Result of a successful transfer, before verification.
pub(crate) struct Transfer {
    pub bytes: u64,
    pub digest: Option<String>,
    pub announced_total: Option<u64>,
}

pub(crate) async fn run(inner: Arc<Inner>, id: DownloadId, handle: JobHandle) {
    let outcome = execute(&inner, &id, &handle).await;
    conclude(&inner, &id, outcome).await;
}

/// Move a job to `next` whatever a concurrent caller asked for.
///
/// Used only past the point of no return — once the verified bytes have been
/// published at the destination, the job *is* complete, and a stop reason
/// that arrived during the rename describes a request the manager could not
/// honour, not an outcome.
pub(crate) fn advance_committed(
    inner: &Inner,
    id: &DownloadId,
    next: DownloadStatus,
) -> Result<(), WorkerStop> {
    let mut state = inner.lock();
    state
        .transition(id, next)
        .map(|_| ())
        .map_err(WorkerStop::Failed)
}

/// Move a job to `next`, refusing to fight with a concurrent pause/cancel.
pub(crate) fn advance(
    inner: &Inner,
    id: &DownloadId,
    handle: &JobHandle,
    next: DownloadStatus,
) -> Result<(), WorkerStop> {
    if let Some(reason) = handle.reason() {
        return Err(WorkerStop::Stopped(reason));
    }
    let mut state = inner.lock();
    match state.transition(id, next) {
        Ok(_) => Ok(()),
        Err(error) => match state.status(id) {
            Some(DownloadStatus::Paused) => Err(WorkerStop::Stopped(StopReason::Pause)),
            Some(DownloadStatus::Cancelled) => Err(WorkerStop::Stopped(StopReason::Cancel)),
            _ => Err(WorkerStop::Failed(error)),
        },
    }
}

async fn execute(
    inner: &Inner,
    id: &DownloadId,
    handle: &JobHandle,
) -> Result<Completion, WorkerStop> {
    let item = inner
        .snapshot(id)
        .ok_or_else(|| WorkerStop::Failed(DownloadError::not_found(id)))?;
    tracing::info!(download_id = %id, url = %item.source.url, "download started");
    inner.persist_logged().await;

    if let Ok(meta) = tokio::fs::metadata(&item.destination).await {
        if meta.is_dir() {
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::DestinationConflict,
                format!("destination {} is a directory", item.destination.display()),
            )));
        }
    }

    if item.existing_file == ExistingFilePolicy::ReuseIfValid {
        if let Some(size) = reusable_destination(&item).await {
            crate::sandbox::ensure_destination_allowed(&item.destination, &inner.allowed_roots)?;
            tracing::info!(download_id = %id, "destination already holds a valid file, reusing it");
            advance(inner, id, handle, DownloadStatus::Verifying)?;
            advance(inner, id, handle, DownloadStatus::Finalizing)?;
            set_totals(inner, id, size, Some(size));
            // Same point of no return as a real transfer: the destination
            // already holds the file this job promised.
            advance_committed(inner, id, DownloadStatus::Completed)?;
            inner.remove_job_dir(id).await;
            return Ok(completion(inner, id, size));
        }
    }

    preflight_space(inner, &item).await?;

    let job_dir = inner.job_dir(id)?;
    tokio::fs::create_dir_all(&job_dir)
        .await
        .map_err(|e| DownloadError::from_io(&e, "creating the job directory"))?;
    let part = job_dir.join(PART_FILE);

    let transfer = fetch(inner, id, handle, &item, &job_dir, &part).await?;
    finalize::commit(inner, id, handle, &item, &part, transfer).await
}

/// Retry policy, event emission and handle release — everything that must
/// happen exactly once per worker, whatever the outcome.
async fn conclude(inner: &Inner, id: &DownloadId, outcome: Result<Completion, WorkerStop>) {
    match outcome {
        Ok(done) => {
            tracing::info!(download_id = %id, size = done.size, "download completed");
            inner.emit(DownloadEvent::Completed {
                id: id.clone(),
                destination: done.destination,
                metadata: done.metadata,
                size: done.size,
                finished_at: done.finished_at,
            });
        }
        Err(WorkerStop::Stopped(StopReason::Pause)) => {
            tracing::info!(download_id = %id, "download paused");
        }
        Err(WorkerStop::Stopped(StopReason::Shutdown)) => {
            tracing::debug!(download_id = %id, "download interrupted by shutdown");
        }
        Err(WorkerStop::Stopped(StopReason::Cancel)) => {
            inner.remove_job_dir(id).await;
            // The status is the truth, not the stop reason: a `retry()` that
            // followed the `cancel()` has already moved the job back to
            // `Queued`, and announcing `Cancelled` then would describe a job
            // that is about to run again.
            if inner.snapshot(id).map(|i| i.status) == Some(DownloadStatus::Cancelled) {
                tracing::info!(download_id = %id, "download cancelled");
                inner.emit(DownloadEvent::Cancelled { id: id.clone() });
            } else {
                tracing::debug!(
                    download_id = %id,
                    "the worker stopped for a cancel the job has already moved past"
                );
            }
        }
        Err(WorkerStop::Failed(error)) => {
            let event = apply_retry_policy(inner, id, error);
            if let Some(event) = event {
                inner.emit(event);
            }
        }
    }
    release_handle(inner, id);
    inner.evict_history().await;
    inner.persist_logged().await;
    inner.wake();
}

/// `WaitingRetry` while the error is retryable and the budget allows it,
/// `Failed` otherwise.
fn apply_retry_policy(
    inner: &Inner,
    id: &DownloadId,
    error: DownloadError,
) -> Option<DownloadEvent> {
    let mut state = inner.lock();
    record_error(&mut state, id, &error);
    let config = state.config.clone();
    let retry_count = state.item(id).ok()?.retry_count;
    let may_retry = error.retryable && retry_count < config.max_auto_retries;

    if may_retry {
        let attempt = retry_count + 1;
        let delay = config.backoff_for(attempt);
        if state.transition(id, DownloadStatus::WaitingRetry).is_ok() {
            let seconds = delay.as_secs().max(1);
            if let Ok(item) = state.item_mut(id) {
                item.retry_count = attempt;
                item.next_retry_at = Some(
                    Utc::now()
                        + chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::seconds(1)),
                );
            }
            tracing::warn!(
                download_id = %id,
                attempt,
                delay_seconds = seconds,
                error = %error,
                "download failed, retrying"
            );
            return Some(DownloadEvent::Retrying {
                id: id.clone(),
                attempt,
                delay_seconds: seconds,
                error,
            });
        }
    }

    if state.transition(id, DownloadStatus::Failed).is_ok() {
        tracing::warn!(download_id = %id, error = %error, "download failed");
        return Some(DownloadEvent::Failed {
            id: id.clone(),
            error,
        });
    }
    None
}

fn completion(inner: &Inner, id: &DownloadId, size: u64) -> Completion {
    let state = inner.lock();
    let (destination, metadata, finished_at) = match state.items.get(id) {
        Some(item) => (
            item.destination.clone(),
            item.metadata.clone(),
            item.finished_at.unwrap_or_else(Utc::now),
        ),
        None => (Default::default(), serde_json::Value::Null, Utc::now()),
    };
    Completion {
        destination,
        metadata,
        size,
        finished_at,
    }
}

fn set_totals(inner: &Inner, id: &DownloadId, received: u64, total: Option<u64>) {
    let mut state = inner.lock();
    if let Ok(item) = state.item_mut(id) {
        item.progress.bytes_received = received;
        if total.is_some() {
            item.progress.total_bytes = total;
        }
    }
}

fn set_resume_supported(inner: &Inner, id: &DownloadId, supported: bool) {
    let mut state = inner.lock();
    if let Ok(item) = state.item_mut(id) {
        item.resume_supported = Some(supported);
    }
}

/// `Some(size)` when the destination can be adopted as-is.
///
/// Adoption requires *proof*: at least one of `expected_size` / `checksum`
/// must be declared, and every declared one must match. A request that says
/// nothing about the bytes it wants has no way to tell a stale, truncated or
/// hostile file from the real one, so it behaves like
/// [`ExistingFilePolicy::Overwrite`] and transfers.
async fn reusable_destination(item: &DownloadItem) -> Option<u64> {
    if item.expected_size.is_none() && item.checksum.is_none() {
        return None;
    }
    let meta = tokio::fs::symlink_metadata(&item.destination).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    if let Some(expected) = item.expected_size {
        if expected != size {
            return None;
        }
    }
    if let Some(Checksum::Sha256(expected)) = &item.checksum {
        let digest = hash_file(item.destination.clone(), u64::MAX).await.ok()?;
        if &digest != expected {
            return None;
        }
    }
    Some(size)
}

/// Refuse to start a transfer that provably cannot fit on the volume.
///
/// *Both* volumes are probed: the bytes are written to the work directory
/// first and only then moved onto the destination, so a work root and a
/// destination on different devices each need to hold the whole file. Probing
/// only one of them is how a download fills the disk it was never measured
/// against.
async fn preflight_space(inner: &Inner, item: &DownloadItem) -> Result<(), DownloadError> {
    let Some(expected) = item.expected_size else {
        return Ok(());
    };
    let mut probes: Vec<std::path::PathBuf> = Vec::new();
    if let Some(work) = nearest_existing_dir(Some(inner.work_dir.as_path())) {
        probes.push(work);
    }
    if let Some(destination) = nearest_existing_dir(item.destination.parent()) {
        if !probes.contains(&destination) {
            probes.push(destination);
        }
    }
    for probe in probes {
        let display = probe.display().to_string();
        let available = tokio::task::spawn_blocking(move || fs4::available_space(&probe))
            .await
            .map_err(|e| DownloadError::internal(format!("free space probe panicked: {e}")))?;
        // A volume that cannot answer is not a reason to refuse the download.
        let Ok(available) = available else { continue };
        if available < expected {
            return Err(DownloadError::new(
                DownloadErrorKind::DiskFull,
                format!("{expected} bytes needed, {available} available on {display}"),
            ));
        }
    }
    Ok(())
}

fn nearest_existing_dir(mut path: Option<&Path>) -> Option<std::path::PathBuf> {
    while let Some(candidate) = path {
        if candidate.as_os_str().is_empty() {
            return None;
        }
        if candidate.is_dir() {
            return Some(candidate.to_path_buf());
        }
        path = candidate.parent();
    }
    None
}

/// SHA-256 of at most `limit` bytes of `path`, off the async runtime.
pub(crate) async fn hash_file(
    path: std::path::PathBuf,
    limit: u64,
) -> Result<String, DownloadError> {
    let digest = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        let mut remaining = limit;
        while remaining > 0 {
            let want = buffer.len().min(remaining as usize);
            let read = file.read(&mut buffer[..want])?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            remaining -= read as u64;
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|e| DownloadError::internal(format!("hashing panicked: {e}")))?;
    digest.map_err(|e| DownloadError::from_io(&e, "hashing a file"))
}

/// Running SHA-256 over the `.part` bytes already on disk.
async fn hasher_for_existing(
    part: &Path,
    length: u64,
    wanted: bool,
) -> Result<Option<Sha256>, DownloadError> {
    if !wanted {
        return Ok(None);
    }
    if length == 0 {
        return Ok(Some(Sha256::new()));
    }
    let path = part.to_path_buf();
    let hasher = tokio::task::spawn_blocking(move || -> std::io::Result<Sha256> {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        let mut remaining = length;
        while remaining > 0 {
            let want = buffer.len().min(remaining as usize);
            let read = file.read(&mut buffer[..want])?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            remaining -= read as u64;
        }
        Ok(hasher)
    })
    .await
    .map_err(|e| DownloadError::internal(format!("hashing panicked: {e}")))?;
    hasher
        .map(Some)
        .map_err(|e| DownloadError::from_io(&e, "re-hashing the partial file"))
}

async fn part_len(part: &Path) -> u64 {
    match tokio::fs::metadata(part).await {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => 0,
    }
}

/// Perform the HTTP transfer, restarting once if the server rejects our range.
async fn fetch(
    inner: &Inner,
    id: &DownloadId,
    handle: &JobHandle,
    item: &DownloadItem,
    job_dir: &Path,
    part: &Path,
) -> Result<Transfer, WorkerStop> {
    let config = inner.config();
    let wants_hash = item.checksum.is_some();
    let mut force_restart = false;

    for _round in 0..2 {
        let existing = if force_restart {
            0
        } else {
            part_len(part).await
        };
        let known_bad = inner
            .snapshot(id)
            .and_then(|i| i.resume_supported)
            .map(|ok| !ok)
            .unwrap_or(false);
        let with_range = existing > 0 && !known_bad;

        let cached = persist::read_job_meta(job_dir).await;
        let range = with_range.then(|| {
            (
                existing,
                cached.etag.clone().or_else(|| cached.last_modified.clone()),
            )
        });

        let response = send_with_redirects(inner, handle, &config, item, range).await?;

        let status = response.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && !force_restart {
            tracing::info!(download_id = %id, "server rejected the range, restarting from zero");
            force_restart = true;
            continue;
        }
        if status.is_client_error() {
            return Err(WorkerStop::Failed(
                DownloadError::new(
                    DownloadErrorKind::HttpClient,
                    format!("{} for {}", status, item.source.url),
                )
                .with_status(status.as_u16()),
            ));
        }
        if status.is_server_error() {
            return Err(WorkerStop::Failed(
                DownloadError::new(
                    DownloadErrorKind::HttpServer,
                    format!("{} for {}", status, item.source.url),
                )
                .with_status(status.as_u16()),
            ));
        }
        if !status.is_success() {
            return Err(WorkerStop::Failed(
                DownloadError::new(
                    DownloadErrorKind::Network,
                    format!("unexpected status {status} for {}", item.source.url),
                )
                .with_status(status.as_u16()),
            ));
        }

        let partial = status == reqwest::StatusCode::PARTIAL_CONTENT;
        // A `206` says *where* its bytes start. Appending them to the `.part`
        // without checking that offset is how a server (or a proxy) that
        // answers a different range than the one asked for silently corrupts
        // a file that still passes its size check.
        if partial {
            match content_range(&response) {
                Some(range) => {
                    if let (Some(total), Some(expected)) = (range.total, item.expected_size) {
                        if total != expected {
                            return Err(WorkerStop::Failed(DownloadError::new(
                                DownloadErrorKind::SizeMismatch,
                                format!(
                                    "the server announced a {total} bytes resource, {expected} expected"
                                ),
                            )));
                        }
                    }
                    if range.start != existing {
                        if force_restart {
                            return Err(WorkerStop::Failed(DownloadError::new(
                                DownloadErrorKind::Network,
                                format!(
                                    "the server answered a partial response starting at {} while \
                                     {existing} bytes were requested",
                                    range.start
                                ),
                            )));
                        }
                        tracing::warn!(
                            download_id = %id,
                            answered = range.start,
                            asked = existing,
                            "the server answered a different range than the one requested, \
                             restarting from zero"
                        );
                        force_restart = true;
                        continue;
                    }
                }
                None => {
                    if force_restart {
                        return Err(WorkerStop::Failed(DownloadError::new(
                            DownloadErrorKind::Network,
                            "a partial response without a usable Content-Range cannot be resumed"
                                .to_string(),
                        )));
                    }
                    tracing::warn!(
                        download_id = %id,
                        "partial response without a usable Content-Range, restarting from zero"
                    );
                    force_restart = true;
                    continue;
                }
            }
        }
        let start = if partial { existing } else { 0 };
        if with_range {
            set_resume_supported(inner, id, partial);
            if !partial {
                tracing::info!(download_id = %id, "server ignored the range, restarting from zero");
            }
        } else if header(&response, ACCEPT_RANGES).as_deref() == Some("bytes") {
            set_resume_supported(inner, id, true);
        }

        let announced_total = announced_total(&response, start, partial);
        persist::write_job_meta(
            job_dir,
            &JobMeta {
                etag: header(&response, ETAG),
                last_modified: header(&response, LAST_MODIFIED),
                total_bytes: announced_total,
            },
        )
        .await;

        let hasher = hasher_for_existing(part, start, wants_hash).await?;
        set_totals(inner, id, start, announced_total.or(item.expected_size));
        advance(inner, id, handle, DownloadStatus::Downloading)?;
        inner.persist_logged().await;

        // Whatever is known about the size bounds the transfer: the request's
        // own expectation, what the server announced, and the manager's
        // absolute ceiling. The first byte past it aborts the job.
        let hard_limit = [
            item.expected_size,
            announced_total,
            Some(config.max_body_bytes),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(u64::MAX);

        return stream_body(
            StreamCtx {
                inner,
                id,
                handle,
                part,
                read_timeout: config.read_timeout,
                start,
                total: announced_total.or(item.expected_size),
                hasher,
                hard_limit,
            },
            response,
        )
        .await;
    }

    Err(WorkerStop::Failed(DownloadError::internal(
        "the server kept rejecting every range request",
    )))
}

/// Same scheme, same host, same effective port.
fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_redirect(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// Send the `GET`, following redirects by hand.
///
/// Redirects are *not* delegated to reqwest, because its automatic follower
/// replays every header on the new host: a job's custom headers routinely
/// carry an `Authorization` bearer, and a catalog URL that redirects to a
/// third-party CDN would hand that token over. Here the caller's headers are
/// only ever attached while the current hop is on the request's original
/// origin.
async fn send_with_redirects(
    inner: &Inner,
    handle: &JobHandle,
    config: &crate::DownloadManagerConfig,
    item: &DownloadItem,
    range: Option<(u64, Option<String>)>,
) -> Result<reqwest::Response, WorkerStop> {
    let origin = reqwest::Url::parse(&item.source.url).map_err(|e| {
        WorkerStop::Failed(DownloadError::internal(format!(
            "invalid url {:?}: {e}",
            item.source.url
        )))
    })?;
    let mut url = origin.clone();

    for _hop in 0..=MAX_REDIRECTS {
        let mut request = inner
            .http
            .get(url.clone())
            .header(USER_AGENT, &config.user_agent);
        if same_origin(&url, &origin) {
            for (name, value) in &item.source.headers {
                request = request.header(name, value);
            }
        }
        if let Some((existing, validator)) = &range {
            request = request.header(RANGE, format!("bytes={existing}-"));
            if let Some(validator) = validator {
                request = request.header(IF_RANGE, validator.clone());
            }
        }

        let response = tokio::select! {
            _ = inner.shutdown.cancelled() => {
                return Err(WorkerStop::Stopped(StopReason::Shutdown));
            }
            _ = handle.token().cancelled() => {
                return Err(WorkerStop::Stopped(handle.reason().unwrap_or(StopReason::Cancel)));
            }
            sent = tokio::time::timeout(config.connect_timeout, request.send()) => match sent {
                Err(_) => {
                    return Err(WorkerStop::Failed(DownloadError::new(
                        DownloadErrorKind::Timeout,
                        format!("no response within {:?}", config.connect_timeout),
                    )))
                }
                Ok(Err(err)) => return Err(WorkerStop::Failed(classify_reqwest(&err))),
                Ok(Ok(response)) => response,
            }
        };

        if !is_redirect(response.status()) {
            return Ok(response);
        }
        let Some(location) = header(&response, LOCATION) else {
            // A redirect status without a target is not a redirect; let the
            // status classification below report it.
            return Ok(response);
        };
        let next = url.join(&location).map_err(|e| {
            WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::Network,
                format!("invalid redirect target {location:?}: {e}"),
            ))
        })?;
        if !matches!(next.scheme(), "http" | "https") {
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::Network,
                format!("refusing a redirect to scheme {:?}", next.scheme()),
            )));
        }
        if !item.source.headers.is_empty() && !same_origin(&next, &origin) {
            tracing::info!(
                from = %url,
                to = %next,
                "cross-origin redirect: the request's custom headers are not forwarded"
            );
        }
        url = next;
    }

    Err(WorkerStop::Failed(DownloadError::new(
        DownloadErrorKind::Network,
        format!(
            "more than {MAX_REDIRECTS} redirects for {}",
            item.source.url
        ),
    )))
}

fn header(response: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
}

/// The `bytes <start>-<end>/<total>` a `206` answers with.
pub(crate) struct ContentRange {
    pub start: u64,
    pub total: Option<u64>,
}

/// Parse a `Content-Range` response header. `None` when it is absent or in a
/// shape this manager refuses to guess about.
fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let rest = raw.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, _end) = range.trim().split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let total = total.trim();
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().ok()?)
    };
    Some(ContentRange { start, total })
}

fn content_range(response: &reqwest::Response) -> Option<ContentRange> {
    parse_content_range(&header(response, CONTENT_RANGE)?)
}

/// Total size of the *whole* resource, from `Content-Range` (206) or
/// `Content-Length` (200).
fn announced_total(response: &reqwest::Response, start: u64, partial: bool) -> Option<u64> {
    if partial {
        if let Some(range) = header(response, CONTENT_RANGE) {
            if let Some(total) = range.rsplit('/').next() {
                if let Ok(total) = total.trim().parse::<u64>() {
                    return Some(total);
                }
            }
        }
        return response.content_length().map(|len| len + start);
    }
    response.content_length()
}

struct StreamCtx<'a> {
    inner: &'a Inner,
    id: &'a DownloadId,
    handle: &'a JobHandle,
    part: &'a Path,
    read_timeout: Duration,
    start: u64,
    total: Option<u64>,
    hasher: Option<Sha256>,
    /// Received bytes may never exceed this; crossing it is `SizeMismatch`.
    hard_limit: u64,
}

async fn stream_body(
    ctx: StreamCtx<'_>,
    response: reqwest::Response,
) -> Result<Transfer, WorkerStop> {
    let StreamCtx {
        inner,
        id,
        handle,
        part,
        read_timeout,
        start,
        total,
        mut hasher,
        hard_limit,
    } = ctx;

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(part)
        .await
        .map_err(|e| DownloadError::from_io(&e, "opening the partial file"))?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| DownloadError::from_io(&e, "seeking in the partial file"))?;
    } else {
        file.set_len(0)
            .await
            .map_err(|e| DownloadError::from_io(&e, "truncating the partial file"))?;
    }

    let mut received = start;
    let mut speed = SpeedMeter::default();
    let mut last_event = Instant::now();
    let mut last_persist = Instant::now();
    let mut stream = response.bytes_stream();

    loop {
        let chunk = tokio::select! {
            biased;
            _ = inner.shutdown.cancelled() => {
                close(&mut file).await;
                return Err(WorkerStop::Stopped(StopReason::Shutdown));
            }
            _ = handle.token().cancelled() => {
                close(&mut file).await;
                return Err(WorkerStop::Stopped(handle.reason().unwrap_or(StopReason::Cancel)));
            }
            next = tokio::time::timeout(read_timeout, stream.next()) => next,
        };

        let chunk = match chunk {
            Err(_) => {
                close(&mut file).await;
                return Err(WorkerStop::Failed(DownloadError::new(
                    DownloadErrorKind::Timeout,
                    format!("no data for {read_timeout:?}"),
                )));
            }
            Ok(None) => break,
            Ok(Some(Err(err))) => {
                close(&mut file).await;
                return Err(WorkerStop::Failed(classify_reqwest(&err)));
            }
            Ok(Some(Ok(chunk))) => chunk,
        };

        // Stop at the first byte too many rather than at the end of a body
        // the server never intends to finish.
        if received.saturating_add(chunk.len() as u64) > hard_limit {
            close(&mut file).await;
            return Err(WorkerStop::Failed(DownloadError::new(
                DownloadErrorKind::SizeMismatch,
                format!("the response exceeds the {hard_limit} bytes expected for this transfer"),
            )));
        }

        if let Err(err) = file.write_all(&chunk).await {
            let error = DownloadError::from_io(&err, "writing the partial file");
            close(&mut file).await;
            return Err(WorkerStop::Failed(error));
        }
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&chunk);
        }
        received += chunk.len() as u64;

        let speed_bps = speed.record(chunk.len() as u64);
        let progress = publish_progress(inner, id, received, total, speed_bps);
        if last_event.elapsed() >= PROGRESS_EVENT_INTERVAL {
            last_event = Instant::now();
            inner.emit(DownloadEvent::Progress {
                id: id.clone(),
                progress,
            });
        }
        if last_persist.elapsed() >= PROGRESS_PERSIST_INTERVAL {
            last_persist = Instant::now();
            inner.persist_logged().await;
        }
    }

    file.flush()
        .await
        .map_err(|e| DownloadError::from_io(&e, "flushing the partial file"))?;
    file.sync_all()
        .await
        .map_err(|e| DownloadError::from_io(&e, "fsyncing the partial file"))?;
    drop(file);

    let progress = publish_progress(inner, id, received, total, None);
    inner.emit(DownloadEvent::Progress {
        id: id.clone(),
        progress,
    });

    Ok(Transfer {
        bytes: received,
        digest: hasher.map(|h| hex::encode(h.finalize())),
        announced_total: total,
    })
}

async fn close(file: &mut tokio::fs::File) {
    let _ = file.flush().await;
    let _ = file.sync_all().await;
}

fn publish_progress(
    inner: &Inner,
    id: &DownloadId,
    received: u64,
    total: Option<u64>,
    speed_bps: Option<u64>,
) -> DownloadProgress {
    let eta = match (total, speed_bps) {
        (Some(total), Some(speed)) if speed > 0 && total > received => {
            Some((total - received).div_ceil(speed))
        }
        _ => None,
    };
    let progress = DownloadProgress {
        bytes_received: received,
        total_bytes: total,
        speed_bps,
        eta_seconds: eta,
    };
    let mut state = inner.lock();
    if let Ok(item) = state.item_mut(id) {
        item.progress = progress;
    }
    progress
}

/// Exponentially smoothed transfer speed over ~1 s windows.
struct SpeedMeter {
    window_start: Instant,
    window_bytes: u64,
    smoothed: Option<f64>,
}

impl Default for SpeedMeter {
    fn default() -> Self {
        Self {
            window_start: Instant::now(),
            window_bytes: 0,
            smoothed: None,
        }
    }
}

impl SpeedMeter {
    fn record(&mut self, bytes: u64) -> Option<u64> {
        self.window_bytes += bytes;
        let elapsed = self.window_start.elapsed();
        if elapsed >= SPEED_WINDOW {
            let instant = self.window_bytes as f64 / elapsed.as_secs_f64();
            self.smoothed = Some(match self.smoothed {
                Some(previous) => previous * (1.0 - SPEED_ALPHA) + instant * SPEED_ALPHA,
                None => instant,
            });
            self.window_start = Instant::now();
            self.window_bytes = 0;
        }
        self.smoothed.map(|value| value.max(0.0) as u64)
    }
}

pub(crate) fn classify_reqwest(error: &reqwest::Error) -> DownloadError {
    let kind = if error.is_timeout() {
        DownloadErrorKind::Timeout
    } else {
        DownloadErrorKind::Network
    };
    let mut classified = DownloadError::new(kind, error.to_string());
    if let Some(status) = error.status() {
        classified = classified.with_status(status.as_u16());
    }
    classified
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_meter_only_reports_after_a_full_window() {
        let mut meter = SpeedMeter::default();
        assert_eq!(meter.record(1_000), None);
        meter.window_start = Instant::now() - Duration::from_secs(2);
        let speed = meter.record(1_000).expect("a window elapsed");
        // ~2000 bytes over ~2 s.
        assert!((900..=1_100).contains(&speed), "unexpected speed {speed}");
    }

    #[test]
    fn a_content_range_header_yields_its_start_and_total() {
        let parsed = parse_content_range("bytes 100-199/500").expect("parsed");
        assert_eq!(parsed.start, 100);
        assert_eq!(parsed.total, Some(500));
        let unknown = parse_content_range("bytes 0-9/*").expect("parsed");
        assert_eq!(unknown.start, 0);
        assert_eq!(unknown.total, None);
        assert!(parse_content_range("items 1-2/3").is_none());
        assert!(parse_content_range("bytes */500").is_none());
        assert!(parse_content_range("").is_none());
    }

    #[test]
    fn nearest_existing_dir_walks_up_until_something_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deep = dir.path().join("a").join("b").join("c");
        assert_eq!(
            nearest_existing_dir(Some(deep.as_path())),
            Some(dir.path().to_path_buf())
        );
    }
}
