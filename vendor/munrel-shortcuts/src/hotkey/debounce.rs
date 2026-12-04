// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Thread-safe debouncer for hotkey activations.
//!
//! Prevents rapid double-fires of the same hotkey. Lock-free (`AtomicU64`),
//! so one debouncer can be shared across threads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default debounce interval used across the Munrel suite (ms).
pub const DEFAULT_DEBOUNCE_MS: u64 = 300;

/// A thread-safe, lock-free debouncer.
///
/// Tracks the last trigger timestamp and suppresses activations
/// that occur within `interval_ms` of the previous one.
///
/// # Example
///
/// ```
/// use munrel_shortcuts::hotkey::Debouncer;
///
/// let debouncer = Debouncer::new(300);
/// assert!(debouncer.should_fire());  // first call always fires
/// assert!(!debouncer.should_fire()); // too soon — suppressed
/// ```
pub struct Debouncer {
    last_trigger_ms: AtomicU64,
    interval_ms: u64,
}

impl Debouncer {
    /// Create a new debouncer with the given interval in milliseconds.
    pub fn new(interval_ms: u64) -> Self {
        Self {
            last_trigger_ms: AtomicU64::new(0),
            interval_ms,
        }
    }

    /// Create a debouncer with the default 300ms interval.
    pub fn default_interval() -> Self {
        Self::new(DEFAULT_DEBOUNCE_MS)
    }

    /// Check if enough time has passed to fire again.
    ///
    /// If yes, updates the last trigger time and returns `true`.
    /// If no, returns `false` without updating.
    ///
    /// This is atomic and safe to call from multiple threads.
    pub fn should_fire(&self) -> bool {
        let now = now_ms();
        let prev = self.last_trigger_ms.load(Ordering::Relaxed);

        if now.saturating_sub(prev) >= self.interval_ms {
            // Try to claim this trigger
            match self.last_trigger_ms.compare_exchange(
                prev,
                now,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => true,
                Err(_) => false, // Another thread beat us — suppress
            }
        } else {
            false
        }
    }

    /// Reset the debouncer, allowing the next call to fire immediately.
    pub fn reset(&self) {
        self.last_trigger_ms.store(0, Ordering::Relaxed);
    }

    /// Get the configured interval in milliseconds.
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }
}

// Implement Send + Sync (AtomicU64 is already Send+Sync, but be explicit)
unsafe impl Send for Debouncer {}
unsafe impl Sync for Debouncer {}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_first_call_fires() {
        let d = Debouncer::new(300);
        assert!(d.should_fire());
    }

    #[test]
    fn test_immediate_second_call_suppressed() {
        let d = Debouncer::new(300);
        assert!(d.should_fire());
        assert!(!d.should_fire());
    }

    #[test]
    fn test_reset_allows_fire() {
        let d = Debouncer::new(300);
        assert!(d.should_fire());
        assert!(!d.should_fire());
        d.reset();
        assert!(d.should_fire());
    }

    #[test]
    fn test_after_interval_fires_again() {
        let d = Debouncer::new(1); // 1ms interval
        assert!(d.should_fire());
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(d.should_fire());
    }

    #[test]
    fn test_default_interval() {
        let d = Debouncer::default_interval();
        assert_eq!(d.interval_ms(), 300);
    }
}
