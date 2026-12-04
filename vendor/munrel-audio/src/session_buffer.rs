// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! In-memory session audio buffer — the live read path.
//!
//! Reading live audio back from the recovery WAV on every poll re-decoded the
//! whole file each time (O(n²) over a session). The WAV is write-only (crash
//! recovery); every consumer reads from this buffer.
//!
//! Append-only for the duration of one recording session: a 1-hour dictation
//! at 16 kHz f32 is ~230 MB worst case, which is acceptable for a session
//! and freed at drop.

use std::sync::Mutex;

/// Append-only PCM buffer shared between the writer thread (producer) and
/// the transcription loops (consumers reading by offset).
pub struct SessionAudioBuffer {
    samples: Mutex<Vec<f32>>,
}

impl SessionAudioBuffer {
    pub fn new() -> Self {
        Self {
            samples: Mutex::new(Vec::new()),
        }
    }

    /// Append resampled samples (writer thread).
    pub fn append(&self, new_samples: &[f32]) {
        if new_samples.is_empty() {
            return;
        }
        let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        guard.extend_from_slice(new_samples);
    }

    /// Total samples accumulated so far.
    pub fn len(&self) -> usize {
        self.samples.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Full copy of the session audio (stop path, cloud chunking).
    pub fn snapshot(&self) -> Vec<f32> {
        self.samples
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Samples appended since `offset`, plus the new total. O(delta).
    /// An offset beyond the current length yields an empty delta (callers
    /// keep their own cursor; a stale cursor must not panic).
    pub fn since(&self, offset: usize) -> (Vec<f32>, usize) {
        let guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        let total = guard.len();
        if offset >= total {
            return (Vec::new(), total);
        }
        (guard[offset..].to_vec(), total)
    }

    /// Copy of `start..end`, clamped to what exists. A range past the end is
    /// empty: the caller holds positions the buffer may not have reached.
    pub fn range(&self, start: usize, end: usize) -> Vec<f32> {
        let guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        let end = end.min(guard.len());
        if start >= end {
            return Vec::new();
        }
        guard[start..end].to_vec()
    }
}

impl Default for SessionAudioBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_returns_delta_and_total() {
        let buf = SessionAudioBuffer::new();
        buf.append(&[1.0, 2.0, 3.0]);
        let (delta, total) = buf.since(0);
        assert_eq!(delta, vec![1.0, 2.0, 3.0]);
        assert_eq!(total, 3);

        buf.append(&[4.0, 5.0]);
        let (delta, total) = buf.since(3);
        assert_eq!(delta, vec![4.0, 5.0]);
        assert_eq!(total, 5);
    }

    #[test]
    fn since_with_stale_or_exact_offset_is_empty() {
        let buf = SessionAudioBuffer::new();
        buf.append(&[1.0, 2.0]);
        assert_eq!(buf.since(2), (vec![], 2));
        // Stale cursor from a previous longer session: no panic, empty delta.
        assert_eq!(buf.since(999), (vec![], 2));
    }

    #[test]
    fn range_is_clamped_to_what_exists() {
        let buf = SessionAudioBuffer::new();
        buf.append(&[1.0, 2.0, 3.0]);
        assert_eq!(buf.range(1, 2), vec![2.0]);
        assert_eq!(buf.range(1, 99), vec![2.0, 3.0]);
        assert!(buf.range(3, 9).is_empty());
        assert!(buf.range(2, 1).is_empty());
    }

    #[test]
    fn snapshot_is_the_whole_session() {
        let buf = SessionAudioBuffer::new();
        buf.append(&[0.5; 100]);
        buf.append(&[0.25; 50]);
        let snap = buf.snapshot();
        assert_eq!(snap.len(), 150);
        assert_eq!(snap[99], 0.5);
        assert_eq!(snap[100], 0.25);
    }

    #[test]
    fn concurrent_append_and_read() {
        use std::sync::Arc;
        let buf = Arc::new(SessionAudioBuffer::new());
        let writer = {
            let buf = Arc::clone(&buf);
            std::thread::spawn(move || {
                for _ in 0..100 {
                    buf.append(&[1.0; 160]);
                }
            })
        };
        let mut cursor = 0;
        let mut seen = 0;
        while seen < 16_000 {
            let (delta, total) = buf.since(cursor);
            seen += delta.len();
            cursor = total;
            std::thread::yield_now();
        }
        writer.join().unwrap();
        assert_eq!(buf.len(), 16_000);
    }
}
