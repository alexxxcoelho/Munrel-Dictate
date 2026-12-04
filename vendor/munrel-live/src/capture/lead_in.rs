// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Lead-in silence: the start cue must not land in the recording.
//!
//! Hosts play the start click right before they open the microphone. Through
//! speakers, the microphone (and the system-audio loopback) records that click
//! at the very start of the take. The capture zeroes the samples recorded while
//! the click can still be heard: the take keeps its length and timings, only
//! the click is gone.

use std::time::{Duration, Instant};

/// Samples to silence at the start of a capture at `rate` Hz, so that nothing
/// recorded before `mute_until` is kept. `None` (no recent start cue) or a
/// `mute_until` already past gives 0.
pub(crate) fn lead_in_samples(mute_until: Option<Instant>, now: Instant, rate: u32) -> usize {
    let Some(until) = mute_until else {
        return 0;
    };
    let remaining = until.saturating_duration_since(now);
    // A cue never lasts this long: a stale or bogus deadline must not eat a take.
    let remaining = remaining.min(Duration::from_secs(2));
    (remaining.as_secs_f64() * f64::from(rate)).ceil() as usize
}

/// Zeroes the first samples of a stream, chunk after chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeadIn {
    remaining: usize,
}

impl LeadIn {
    pub(crate) fn new(samples: usize) -> Self {
        Self { remaining: samples }
    }

    /// Silences what is left of the lead-in at the head of `chunk`.
    pub(crate) fn apply(&mut self, chunk: &mut [f32]) {
        if self.remaining == 0 {
            return;
        }
        let n = self.remaining.min(chunk.len());
        chunk[..n].fill(0.0);
        self.remaining -= n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cue_mutes_nothing() {
        assert_eq!(lead_in_samples(None, Instant::now(), 48_000), 0);
    }

    #[test]
    fn a_past_deadline_mutes_nothing() {
        let now = Instant::now();
        assert_eq!(
            lead_in_samples(Some(now), now + Duration::from_millis(5), 48_000),
            0
        );
    }

    #[test]
    fn the_remaining_cue_time_becomes_samples() {
        let now = Instant::now();
        let until = now + Duration::from_millis(250);
        assert_eq!(lead_in_samples(Some(until), now, 16_000), 4_000);
        assert_eq!(lead_in_samples(Some(until), now, 48_000), 12_000);
    }

    #[test]
    fn a_bogus_deadline_is_capped_at_two_seconds() {
        let now = Instant::now();
        let until = now + Duration::from_secs(60);
        assert_eq!(lead_in_samples(Some(until), now, 16_000), 32_000);
    }

    #[test]
    fn the_lead_in_spans_chunks_and_then_stops() {
        let mut lead = LeadIn::new(5);
        let mut first = [1.0_f32; 3];
        lead.apply(&mut first);
        assert_eq!(first, [0.0; 3]);
        let mut second = [1.0_f32; 4];
        lead.apply(&mut second);
        assert_eq!(second, [0.0, 0.0, 1.0, 1.0]);
        let mut third = [1.0_f32; 2];
        lead.apply(&mut third);
        assert_eq!(third, [1.0, 1.0]);
    }

    #[test]
    fn an_empty_lead_in_leaves_audio_untouched() {
        let mut lead = LeadIn::new(0);
        let mut chunk = [0.5_f32; 4];
        lead.apply(&mut chunk);
        assert_eq!(chunk, [0.5; 4]);
    }
}
