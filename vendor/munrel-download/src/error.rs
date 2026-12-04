// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Error vocabulary: every failure is classified so callers (and the retry
//! policy) can tell a flaky network from a wrong checksum.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Why a download failed (or why an API call was refused).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadErrorKind {
    /// Connection refused/reset, DNS failure, TLS failure, stream error.
    Network,
    /// Connect or read timeout.
    Timeout,
    /// HTTP 4xx (except `416`, which is handled as a resume restart).
    HttpClient,
    /// HTTP 5xx.
    HttpServer,
    /// `ENOSPC` while writing, or the pre-flight free-space check failed.
    DiskFull,
    /// `EACCES`/`EPERM` on the work directory or the destination.
    PermissionDenied,
    /// The transferred bytes do not match the expected digest.
    ChecksumMismatch,
    /// The transferred byte count does not match `expected_size` (or the
    /// announced `Content-Length`).
    SizeMismatch,
    /// The destination is a directory, or another job already targets it.
    DestinationConflict,
    /// Any other filesystem error.
    Filesystem,
    /// The job was cancelled while running.
    Cancelled,
    /// Unknown job id, illegal transition, invalid request, internal bug.
    Internal,
}

impl DownloadErrorKind {
    /// Whether the automatic retry policy may re-queue a job that failed
    /// with this kind. Everything else needs a human (or a new request).
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Network | Self::Timeout | Self::HttpServer)
    }
}

/// A classified failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct DownloadError {
    pub kind: DownloadErrorKind,
    pub message: String,
    #[serde(default)]
    pub http_status: Option<u16>,
    /// Snapshot of `kind.is_retryable()` at creation time, kept on the wire
    /// so UIs do not need the classification table.
    pub retryable: bool,
}

impl DownloadError {
    pub fn new(kind: DownloadErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: None,
            retryable: kind.is_retryable(),
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(DownloadErrorKind::Internal, message)
    }

    pub fn not_found(id: &crate::DownloadId) -> Self {
        Self::internal(format!("unknown download {id}"))
    }

    pub fn illegal_transition(
        id: &crate::DownloadId,
        from: crate::DownloadStatus,
        to: crate::DownloadStatus,
    ) -> Self {
        Self::internal(format!("download {id}: cannot go from {from} to {to}"))
    }

    /// Classify an I/O error from the work directory or the destination.
    pub fn from_io(err: &std::io::Error, context: &str) -> Self {
        use std::io::ErrorKind;
        let kind = match err.kind() {
            ErrorKind::PermissionDenied => DownloadErrorKind::PermissionDenied,
            ErrorKind::StorageFull => DownloadErrorKind::DiskFull,
            ErrorKind::TimedOut => DownloadErrorKind::Timeout,
            _ if err.raw_os_error() == Some(28) => DownloadErrorKind::DiskFull, // ENOSPC
            _ => DownloadErrorKind::Filesystem,
        };
        Self::new(kind, format!("{context}: {err}"))
    }
}

/// One entry of a job's error history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadErrorRecord {
    pub at: DateTime<Utc>,
    pub error: DownloadError,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_transient_kinds_are_retryable() {
        use DownloadErrorKind::*;
        for kind in [Network, Timeout, HttpServer] {
            assert!(kind.is_retryable(), "{kind:?}");
        }
        for kind in [
            HttpClient,
            DiskFull,
            PermissionDenied,
            ChecksumMismatch,
            SizeMismatch,
            DestinationConflict,
            Filesystem,
            Cancelled,
            Internal,
        ] {
            assert!(!kind.is_retryable(), "{kind:?}");
        }
    }

    #[test]
    fn io_errors_are_classified() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "nope");
        assert_eq!(
            DownloadError::from_io(&denied, "open").kind,
            DownloadErrorKind::PermissionDenied
        );
        let enospc = std::io::Error::from_raw_os_error(28);
        assert_eq!(
            DownloadError::from_io(&enospc, "write").kind,
            DownloadErrorKind::DiskFull
        );
        let other = std::io::Error::other("?");
        assert_eq!(
            DownloadError::from_io(&other, "x").kind,
            DownloadErrorKind::Filesystem
        );
    }
}
