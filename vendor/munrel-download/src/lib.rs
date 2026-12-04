// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! # munrel-download
//!
//! A generic, persistent download manager. It moves bytes from an HTTP URL
//! to a caller-chosen destination path and guarantees, when it reports
//! [`DownloadStatus::Completed`], that the destination holds exactly the bytes
//! the caller asked for (size and checksum verified) — nothing more.
//!
//! It knows nothing about what the file is (a model, a PDF, a firmware
//! image), how to unpack it or where it should ultimately be installed. Those
//! are the caller's business; see the `munrel-install` crate for the layer
//! that consumes completed downloads.
//!
//! ```no_run
//! # async fn demo() -> Result<(), munrel_download::DownloadError> {
//! use munrel_download::{DownloadManager, DownloadRequest};
//!
//! let manager = DownloadManager::builder()
//!     .work_dir("/tmp/app/downloads")
//!     .build()
//!     .await?;
//!
//! let id = manager
//!     .queue(DownloadRequest::new(
//!         "https://example.com/model.bin",
//!         "/tmp/app/staging/install-1/model.bin",
//!     ))
//!     .await?;
//!
//! let mut events = manager.subscribe();
//! while let Ok(event) = events.recv().await {
//!     if let munrel_download::DownloadEvent::Completed { id: done, destination, .. } = event {
//!         if done == id {
//!             println!("ready at {}", destination.display());
//!             break;
//!         }
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! ## Ownership
//!
//! The manager owns its work directory exclusively:
//!
//! ```text
//! <work_dir>/
//!     state.json               every job (queue + history) and the config
//!     jobs/<download-id>/
//!         payload.part         the in-flight transfer
//! ```
//!
//! No other component may touch `payload.part`; the manager alone creates,
//! resumes, verifies, renames and deletes it. The destination path is written
//! once, atomically, at finalization.
//!
//! ## Bounding what a caller may write — applications MUST set this
//!
//! A `DownloadRequest` names its own destination, so an application that
//! forwards untrusted requests (a Tauri command, an IPC bridge, a catalog it
//! did not author) is handing out an arbitrary file-write primitive unless the
//! manager is told where downloads are allowed to land:
//!
//! ```no_run
//! # async fn demo() -> Result<(), munrel_download::DownloadError> {
//! # use munrel_download::DownloadManager;
//! let manager = DownloadManager::builder()
//!     .work_dir("/home/u/.munrel/downloads")
//!     .allowed_root("/home/u/.munrel/models")   // repeatable
//!     .allowed_root("/home/u/.munrel/staging")
//!     .build()
//!     .await?;
//! # Ok(()) }
//! ```
//!
//! With at least one root configured, [`DownloadManager::queue`] refuses
//! (`DestinationConflict`) any destination that is not *lexically* inside a
//! root — no `.` or `..` component is tolerated anywhere in the path — and
//! whose deepest existing ancestor does not still canonicalize inside a root,
//! which is what catches a symlinked intermediate directory. The same
//! containment is re-checked at finalization, immediately before the file is
//! renamed into place, so swapping a directory for a symlink mid-transfer
//! changes nothing.
//!
//! [`DownloadManager::allowed_roots`] reports what was configured; a caller
//! exposing `queue` over IPC should refuse to do so while it is empty.
//!
//! Job ids are guarded the same way: a caller-chosen `DownloadRequest::id`
//! must be a single normal path component, so `jobs/<id>` is always a direct
//! child of the work directory.
//!
//! ## Lifecycle of a job
//!
//! ```text
//!                 ┌──────────────── pause ─────────────┐
//!                 ▼                                    │
//!  queue() → Queued → Preparing → Downloading → Verifying → Finalizing → Completed
//!                 ▲       │            │            │           │
//!                 │       └──── retryable error ────┘           │
//!                 │                    ▼                        ▼
//!                 └──────────── WaitingRetry              Failed / Cancelled
//! ```
//!
//! [`DownloadStatus::can_transition_to`] is the whole table, and the manager
//! refuses (with an `Internal` error) any move that is not in it — a status
//! never changes by accident.
//!
//! * **`Preparing`** decides how the transfer starts: reuse the destination
//!   as-is ([`ExistingFilePolicy::ReuseIfValid`]), resume the `.part` with a
//!   `Range` request, or start from zero. It also refuses upfront when the
//!   free space cannot hold `expected_size` (`DiskFull`).
//! * **`Downloading`** streams into the `.part`, feeding a running SHA-256
//!   and emitting throttled [`DownloadEvent::Progress`] events (≈4/s). A
//!   chunk that does not arrive within `read_timeout` fails as `Timeout`.
//! * **`Verifying`** checks the byte count (against `expected_size` and the
//!   announced `Content-Length`) then the checksum. A checksum mismatch
//!   deletes the `.part` so a retry starts clean.
//! * **`Finalizing`** creates the destination's parent and renames the
//!   `.part` onto it — a copy through a sibling temporary file when the two
//!   live on different volumes.
//!
//! ## Errors and retries
//!
//! Every failure is classified into a [`DownloadErrorKind`]. Network,
//! timeout and 5xx errors are retried automatically, up to
//! `max_auto_retries`, with an exponential backoff (`initial_backoff`
//! doubled, capped at `max_backoff`); the job waits in `WaitingRetry` and
//! announces itself with [`DownloadEvent::Retrying`]. Everything else — 4xx,
//! checksum, size, permission — fails immediately. A `Failed` (or
//! `Cancelled`) job can always be re-queued by hand with
//! [`DownloadManager::retry`], which resets the automatic counter and keeps
//! whatever the `.part` already holds.
//!
//! ## Concurrency
//!
//! One scheduler task starts jobs by priority (then queue time) while fewer
//! than `max_concurrent` hold a slot. `max_concurrent` applies hot.
//! [`DownloadManager::force`] promotes a job to
//! [`DownloadPriority::Urgent`] and grants it *one extra slot* rather than
//! preempting anything.
//!
//! ## Crash safety
//!
//! `state.json` is rewritten atomically on every status change (and at most
//! once every 2 s per job for progress). Jobs that were mid-flight are
//! persisted as `Queued`, so a crash, a kill and a clean
//! [`DownloadManager::shutdown`] all recover the same way: the next
//! [`DownloadManagerBuilder::build`] re-queues them, keeps their `.part`,
//! and sweeps every job directory no live job claims.

mod config;
mod error;
mod event;
mod finalize;
mod manager;
mod persist;
mod sandbox;
mod scheduler;
mod state;
mod types;
mod worker;

pub use config::{DownloadManagerConfig, DEFAULT_MAX_BODY_BYTES};
pub use error::{DownloadError, DownloadErrorKind, DownloadErrorRecord};
pub use event::DownloadEvent;
pub use manager::{DownloadManager, DownloadManagerBuilder};
pub use types::{
    Checksum, DownloadId, DownloadItem, DownloadPriority, DownloadProgress, DownloadRequest,
    DownloadSource, DownloadStatus, ExistingFilePolicy,
};
