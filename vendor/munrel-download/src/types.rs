// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Wire-level vocabulary of the download manager.
//!
//! Everything here is serializable: these are the shapes persisted in the
//! manager's `state.json`, returned by its query API and carried by its
//! events. Nothing in this module knows what a downloaded file *is for*.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{DownloadError, DownloadErrorRecord};

/// Opaque identifier of a download job (a UUID v4, rendered as a string).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DownloadId(pub String);

impl DownloadId {
    /// A fresh random identifier.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for DownloadId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for DownloadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for DownloadId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for DownloadId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Scheduling priority. Higher priorities start first; inside a priority the
/// queue is FIFO. `Urgent` is what [`crate::DownloadManager::force`] assigns:
/// it also grants the job a slot beyond `max_concurrent`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadPriority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

/// Integrity check applied to the transferred bytes before finalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "algorithm", content = "value", rename_all = "kebab-case")]
pub enum Checksum {
    /// Lowercase hex digest, 64 characters.
    Sha256(String),
}

impl Checksum {
    /// Build a SHA-256 checksum, normalizing the hex case. Returns `None` for
    /// anything that is not a 64-character hex string.
    pub fn sha256(hex_digest: &str) -> Option<Self> {
        let trimmed = hex_digest.trim();
        if trimmed.len() != 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self::Sha256(trimmed.to_ascii_lowercase()))
    }
}

/// Where the bytes come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSource {
    pub url: String,
    /// Extra request headers (name, value), sent verbatim on every request of
    /// the job — including resumed ones.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

impl DownloadSource {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
        }
    }
}

/// What to do when the destination already holds a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExistingFilePolicy {
    /// Reuse the file without any transfer when its size (and checksum, when
    /// one is expected) match the request; otherwise replace it.
    #[default]
    ReuseIfValid,
    /// Always transfer and replace.
    Overwrite,
}

/// A request to fetch one file to one destination path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRequest {
    /// Caller-chosen identifier; a fresh one is generated when `None`.
    #[serde(default)]
    pub id: Option<DownloadId>,
    pub source: DownloadSource,
    /// Full path of the final file. The parent directory is created by the
    /// manager. The manager never writes anywhere else than this path and
    /// its own work directory.
    pub destination: PathBuf,
    /// Informational title for UI rows (never interpreted).
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub expected_size: Option<u64>,
    #[serde(default)]
    pub checksum: Option<Checksum>,
    #[serde(default)]
    pub priority: DownloadPriority,
    /// Opaque caller data, stored and echoed back on every item and event.
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub existing_file: ExistingFilePolicy,
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, destination: impl Into<PathBuf>) -> Self {
        Self {
            id: None,
            source: DownloadSource::new(url),
            destination: destination.into(),
            display_name: None,
            expected_size: None,
            checksum: None,
            priority: DownloadPriority::Normal,
            metadata: serde_json::Value::Null,
            existing_file: ExistingFilePolicy::ReuseIfValid,
        }
    }

    pub fn with_id(mut self, id: DownloadId) -> Self {
        self.id = Some(id);
        self
    }

    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    pub fn with_expected_size(mut self, size: u64) -> Self {
        self.expected_size = Some(size);
        self
    }

    pub fn with_checksum(mut self, checksum: Checksum) -> Self {
        self.checksum = Some(checksum);
        self
    }

    pub fn with_priority(mut self, priority: DownloadPriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.source.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_existing_file(mut self, policy: ExistingFilePolicy) -> Self {
        self.existing_file = policy;
        self
    }
}

/// The job state machine. Transitions are centralized in
/// [`DownloadStatus::can_transition_to`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    /// Waiting for a scheduler slot.
    Queued,
    /// Slot acquired; opening the connection / probing resume support.
    Preparing,
    /// Bytes are flowing into the `.part` file.
    Downloading,
    /// Stopped by the caller; the `.part` is kept for resume.
    Paused,
    /// Failed with a retryable error; will be re-queued after a backoff.
    WaitingRetry,
    /// Transfer complete; checking size and checksum.
    Verifying,
    /// Verified; moving the file to its destination. Past the point of no
    /// return: [`crate::DownloadManager::cancel`] is refused from here.
    Finalizing,
    /// The destination holds the verified file. Terminal.
    Completed,
    /// Gave up (non-retryable error, or retries exhausted). Terminal; `retry`
    /// re-queues it.
    Failed,
    /// Cancelled by the caller; the `.part` is removed. Terminal; `retry`
    /// re-queues it.
    Cancelled,
}

impl DownloadStatus {
    /// `Completed`, `Failed` and `Cancelled` — the job holds no slot and does
    /// nothing until a caller acts on it.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// The job currently owns a scheduler slot.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Downloading | Self::Verifying | Self::Finalizing
        )
    }

    /// Statuses the UI treats as "there is activity": everything that is
    /// neither terminal nor paused.
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Queued | Self::WaitingRetry) || self.is_active()
    }

    /// The single source of truth for legal transitions.
    // Written as an explicit table, one row per source status: a `matches!`
    // one-liner would fold ten rows into one unreadable pattern.
    #[allow(clippy::match_like_matches_macro)]
    pub fn can_transition_to(&self, next: DownloadStatus) -> bool {
        use DownloadStatus::*;
        match (self, next) {
            (Queued, Preparing) | (Queued, Paused) | (Queued, Cancelled) => true,
            (Preparing, Downloading)
            | (Preparing, Verifying)
            | (Preparing, Paused)
            | (Preparing, WaitingRetry)
            | (Preparing, Failed)
            | (Preparing, Cancelled) => true,
            (Downloading, Verifying)
            | (Downloading, Paused)
            | (Downloading, WaitingRetry)
            | (Downloading, Failed)
            | (Downloading, Cancelled) => true,
            (Paused, Queued) | (Paused, Cancelled) => true,
            (WaitingRetry, Queued) | (WaitingRetry, Paused) | (WaitingRetry, Cancelled) => true,
            (Verifying, Finalizing)
            | (Verifying, Failed)
            | (Verifying, WaitingRetry)
            | (Verifying, Cancelled) => true,
            // No `(Finalizing, Cancelled)`: once the verified bytes are on
            // their way to the destination the job is past the point of no
            // return. Cancelling there used to leave `Cancelled` on a job
            // whose file had already been published.
            (Finalizing, Completed) | (Finalizing, Failed) => true,
            (Failed, Queued) | (Cancelled, Queued) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for DownloadStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::WaitingRetry => "waiting_retry",
            Self::Verifying => "verifying",
            Self::Finalizing => "finalizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        };
        f.write_str(s)
    }
}

/// Transfer progress of one job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub bytes_received: u64,
    /// `None` until the server announces a length (or forever, for chunked
    /// responses without an `expected_size`).
    pub total_bytes: Option<u64>,
    /// Smoothed transfer speed, bytes per second; `None` while not downloading.
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
}

impl DownloadProgress {
    /// 0–100, `None` when the total is unknown.
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes?;
        if total == 0 {
            return Some(100.0);
        }
        Some((self.bytes_received as f64 / total as f64 * 100.0).min(100.0) as f32)
    }
}

/// One job as seen by callers: the request, its live state and its history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: DownloadId,
    pub source: DownloadSource,
    pub destination: PathBuf,
    #[serde(default)]
    pub display_name: Option<String>,
    /// File name component of `destination`.
    pub file_name: String,
    #[serde(default)]
    pub expected_size: Option<u64>,
    #[serde(default)]
    pub checksum: Option<Checksum>,
    pub priority: DownloadPriority,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub existing_file: ExistingFilePolicy,
    pub status: DownloadStatus,
    #[serde(default)]
    pub progress: DownloadProgress,
    /// `Some(true)` once the server answered `206` to a range request,
    /// `Some(false)` once it ignored one, `None` while unknown.
    #[serde(default)]
    pub resume_supported: Option<bool>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub next_retry_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<DownloadError>,
    #[serde(default)]
    pub error_history: Vec<DownloadErrorRecord>,
    pub queued_at: DateTime<Utc>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_normalizes_case_and_rejects_malformed_digests() {
        let upper = "A".repeat(64);
        assert_eq!(
            Checksum::sha256(&upper),
            Some(Checksum::Sha256("a".repeat(64)))
        );
        assert_eq!(Checksum::sha256("abc"), None);
        assert_eq!(Checksum::sha256(&"g".repeat(64)), None);
        assert_eq!(Checksum::sha256(""), None);
    }

    #[test]
    fn terminal_statuses_are_exactly_completed_failed_cancelled() {
        use DownloadStatus::*;
        for s in [
            Queued,
            Preparing,
            Downloading,
            Paused,
            WaitingRetry,
            Verifying,
            Finalizing,
        ] {
            assert!(!s.is_terminal(), "{s} must not be terminal");
        }
        for s in [Completed, Failed, Cancelled] {
            assert!(s.is_terminal(), "{s} must be terminal");
            assert!(!s.is_active());
        }
    }

    /// The whole table, spelled out. Any change to `can_transition_to` has
    /// to be a deliberate edit here too.
    #[test]
    fn the_transition_table_is_exactly_this_set() {
        use DownloadStatus::*;
        const ALL: [DownloadStatus; 10] = [
            Queued,
            Preparing,
            Downloading,
            Paused,
            WaitingRetry,
            Verifying,
            Finalizing,
            Completed,
            Failed,
            Cancelled,
        ];
        let legal: Vec<(DownloadStatus, DownloadStatus)> = ALL
            .iter()
            .flat_map(|from| ALL.iter().map(move |to| (*from, *to)))
            .filter(|(from, to)| from.can_transition_to(*to))
            .collect();
        assert_eq!(
            legal,
            vec![
                (Queued, Preparing),
                (Queued, Paused),
                (Queued, Cancelled),
                (Preparing, Downloading),
                (Preparing, Paused),
                (Preparing, WaitingRetry),
                (Preparing, Verifying),
                (Preparing, Failed),
                (Preparing, Cancelled),
                (Downloading, Paused),
                (Downloading, WaitingRetry),
                (Downloading, Verifying),
                (Downloading, Failed),
                (Downloading, Cancelled),
                (Paused, Queued),
                (Paused, Cancelled),
                (WaitingRetry, Queued),
                (WaitingRetry, Paused),
                (WaitingRetry, Cancelled),
                (Verifying, WaitingRetry),
                (Verifying, Finalizing),
                (Verifying, Failed),
                (Verifying, Cancelled),
                (Finalizing, Completed),
                (Finalizing, Failed),
                (Failed, Queued),
                (Cancelled, Queued),
            ]
        );
        for status in ALL {
            assert!(
                !status.can_transition_to(status),
                "{status} must not transition to itself"
            );
        }
    }

    /// Regression: a `cancel()` that arrives while the verified bytes are
    /// being renamed onto the destination must be refused, not recorded.
    #[test]
    fn finalizing_is_past_the_point_of_no_return() {
        use DownloadStatus::*;
        assert!(!Finalizing.can_transition_to(Cancelled));
        assert!(!Finalizing.can_transition_to(Paused));
        assert!(Finalizing.can_transition_to(Completed));
        assert!(Finalizing.can_transition_to(Failed));
    }

    #[test]
    fn a_completed_job_never_transitions_anywhere() {
        use DownloadStatus::*;
        for next in [
            Queued,
            Preparing,
            Downloading,
            Paused,
            WaitingRetry,
            Verifying,
            Finalizing,
            Completed,
            Failed,
            Cancelled,
        ] {
            assert!(!Completed.can_transition_to(next));
        }
    }

    #[test]
    fn failed_and_cancelled_only_go_back_to_queued() {
        use DownloadStatus::*;
        assert!(Failed.can_transition_to(Queued));
        assert!(Cancelled.can_transition_to(Queued));
        assert!(!Failed.can_transition_to(Downloading));
        assert!(!Cancelled.can_transition_to(Paused));
    }

    #[test]
    fn progress_percent_handles_unknown_and_zero_totals() {
        let unknown = DownloadProgress {
            bytes_received: 10,
            total_bytes: None,
            ..Default::default()
        };
        assert_eq!(unknown.percent(), None);
        let empty = DownloadProgress {
            bytes_received: 0,
            total_bytes: Some(0),
            ..Default::default()
        };
        assert_eq!(empty.percent(), Some(100.0));
        let half = DownloadProgress {
            bytes_received: 50,
            total_bytes: Some(200),
            ..Default::default()
        };
        assert_eq!(half.percent(), Some(25.0));
    }

    #[test]
    fn status_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&DownloadStatus::WaitingRetry).unwrap(),
            "\"waiting_retry\""
        );
        assert_eq!(
            serde_json::to_string(&DownloadPriority::Urgent).unwrap(),
            "\"urgent\""
        );
    }
}
