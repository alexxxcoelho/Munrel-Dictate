// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! munrel-store — domain-oriented SQLite persistence for Munrel apps.
//!
//! No generic storage abstraction: SQLite is assumed. Each domain gets its own
//! store type with a purpose-built API. First domain: [`HistoryStore`]
//! (recording history).
//!
//! Design rules:
//! - Audio blobs stay as files on disk — the DB only stores metadata (paths
//!   travel inside the serialized `json` payload).
//! - This crate never depends on app crates; apps convert their own types to
//!   the neutral records defined here.
//! - Schema migrations are versioned via `PRAGMA user_version`.

mod history;

pub use history::{
    infer_record_type, read_tracks, AudioTrack, HistoryEvent, HistoryFilter, HistorySpan,
    HistoryStore, ModelSpeedStat, RecordingQuery, RecordingRecord, Result, StoreError,
    SPEED_WINDOW,
};
