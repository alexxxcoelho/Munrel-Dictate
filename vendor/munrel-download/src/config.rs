// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Manager configuration — persisted next to the job state and applied hot.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadManagerConfig {
    /// Jobs allowed to hold a slot at the same time (minimum 1). A `force`d
    /// job may exceed it by one.
    pub max_concurrent: usize,
    /// Automatic retries for retryable errors before a job is `Failed`.
    pub max_auto_retries: u32,
    /// First backoff delay; doubled on every retry up to `max_backoff`.
    #[serde(with = "duration_secs")]
    pub initial_backoff: Duration,
    #[serde(with = "duration_secs")]
    pub max_backoff: Duration,
    #[serde(with = "duration_secs")]
    pub connect_timeout: Duration,
    /// Maximum time between two received chunks before the transfer is
    /// considered stalled (`Timeout`).
    #[serde(with = "duration_secs")]
    pub read_timeout: Duration,
    pub user_agent: String,
    /// Terminal jobs kept in the history; older ones are evicted (oldest
    /// `finished_at` first).
    pub history_limit: usize,
    /// Absolute ceiling on the bytes a single transfer may receive, whatever
    /// the server announces and whether or not the request declares an
    /// `expected_size`. Crossing it aborts the job with `SizeMismatch`, so a
    /// server that streams forever cannot fill the disk.
    ///
    /// `serde(default)`: a `state.json` written before this field existed
    /// still loads, and gets the default ceiling.
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: u64,
}

/// 64 GiB — larger than any artifact a caller is expected to fetch, small
/// enough to stop a runaway response long before a disk fills.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 64 * 1024 * 1024 * 1024;

fn default_max_body_bytes() -> u64 {
    DEFAULT_MAX_BODY_BYTES
}

impl Default for DownloadManagerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            max_auto_retries: 5,
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
            user_agent: concat!("munrel-download/", env!("CARGO_PKG_VERSION")).to_string(),
            history_limit: 200,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

impl DownloadManagerConfig {
    /// Clamp every field to a sane range (callers may send anything).
    pub fn normalized(mut self) -> Self {
        self.max_concurrent = self.max_concurrent.clamp(1, 16);
        self.max_backoff = self.max_backoff.max(self.initial_backoff);
        if self.user_agent.trim().is_empty() {
            self.user_agent = Self::default().user_agent;
        }
        self.max_body_bytes = self.max_body_bytes.max(1);
        self
    }

    /// Backoff delay before automatic retry number `attempt` (1-based).
    pub fn backoff_for(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1));
        self.initial_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }
}

mod duration_secs {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        value.as_secs_f64().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let secs = f64::deserialize(deserializer)?;
        if !secs.is_finite() || secs < 0.0 {
            return Err(serde::de::Error::custom(
                "duration must be a positive number of seconds",
            ));
        }
        Ok(Duration::from_secs_f64(secs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let cfg = DownloadManagerConfig::default();
        assert_eq!(cfg.backoff_for(1), Duration::from_secs(2));
        assert_eq!(cfg.backoff_for(2), Duration::from_secs(4));
        assert_eq!(cfg.backoff_for(3), Duration::from_secs(8));
        assert_eq!(cfg.backoff_for(10), Duration::from_secs(30));
        assert_eq!(cfg.backoff_for(0), Duration::from_secs(2));
    }

    #[test]
    fn normalized_clamps_concurrency_and_backoff() {
        let cfg = DownloadManagerConfig {
            max_concurrent: 0,
            max_backoff: Duration::from_secs(1),
            initial_backoff: Duration::from_secs(5),
            user_agent: "  ".into(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.max_concurrent, 1);
        assert_eq!(cfg.max_backoff, Duration::from_secs(5));
        assert!(!cfg.user_agent.trim().is_empty());
    }

    #[test]
    fn config_round_trips_through_json_with_durations_in_seconds() {
        let cfg = DownloadManagerConfig::default();
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["initial_backoff"], 2.0);
        let back: DownloadManagerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, cfg);
    }

    /// A `state.json` written before `max_body_bytes` existed must still load.
    #[test]
    fn a_config_without_max_body_bytes_gets_the_default_ceiling() {
        let json = serde_json::json!({
            "max_concurrent": 2,
            "max_auto_retries": 5,
            "initial_backoff": 2.0,
            "max_backoff": 30.0,
            "connect_timeout": 30.0,
            "read_timeout": 60.0,
            "user_agent": "old",
            "history_limit": 200,
        });
        let cfg: DownloadManagerConfig = serde_json::from_value(json).expect("legacy config loads");
        assert_eq!(cfg.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    }
}
