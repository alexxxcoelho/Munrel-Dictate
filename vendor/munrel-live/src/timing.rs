// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Where the time goes between Stop and the delivered text.
//!
//! A [`PhaseClock`] is started at the instant Stop was requested and marked as
//! each phase of the Stop path ends (audio drained, decode, filters, Scribe,
//! history, delivery). Every mark is logged with its own duration and the time
//! since Stop, and the whole path is summed up in one line at the end, so a
//! single grep on `[Timing]` shows the perceived latency and its breakdown.

use std::time::Instant;

pub(crate) struct PhaseClock {
    label: &'static str,
    origin: Instant,
    last: Instant,
    phases: Vec<(&'static str, u64)>,
}

impl PhaseClock {
    /// `origin` is when the user asked for Stop (not when the decode began).
    pub(crate) fn new(label: &'static str, origin: Instant) -> Self {
        Self {
            label,
            origin,
            last: origin,
            phases: Vec::new(),
        }
    }

    /// The current phase just ended.
    pub(crate) fn mark(&mut self, phase: &'static str) {
        self.mark_at(phase, Instant::now());
    }

    fn mark_at(&mut self, phase: &'static str, now: Instant) {
        let step_ms = now.saturating_duration_since(self.last).as_millis() as u64;
        self.phases.push((phase, step_ms));
        self.last = now;
        tracing::info!(
            label = self.label,
            phase,
            step_ms,
            since_stop_ms = self.since_origin_ms(now),
            "[Timing] phase done"
        );
    }

    fn since_origin_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_millis() as u64
    }

    /// `capture_drain=12 decode=210 scribe=640`: phases in order.
    pub(crate) fn breakdown(&self) -> String {
        self.phases
            .iter()
            .map(|(phase, ms)| format!("{phase}={ms}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Stop → now, in ms.
    pub(crate) fn total_ms(&self) -> u64 {
        self.phases.iter().map(|(_, ms)| ms).sum()
    }

    /// The one-line summary of the whole path. `take_ms` is the audio length,
    /// for the ratio between speaking time and waiting time.
    pub(crate) fn finish(self, take_ms: u64, words: usize, text_bytes: usize) {
        tracing::info!(
            label = self.label,
            total_ms = self.total_ms(),
            take_ms,
            words,
            text_bytes,
            breakdown = %self.breakdown(),
            "[Timing] stop to delivered"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn phases_are_measured_from_the_previous_mark_and_summed() {
        let origin = Instant::now();
        let mut clock = PhaseClock::new("test", origin);
        clock.mark_at("capture_drain", origin + Duration::from_millis(12));
        clock.mark_at("decode", origin + Duration::from_millis(222));
        clock.mark_at("scribe", origin + Duration::from_millis(862));
        assert_eq!(clock.breakdown(), "capture_drain=12 decode=210 scribe=640");
        assert_eq!(clock.total_ms(), 862);
    }

    #[test]
    fn a_mark_in_the_past_counts_as_zero() {
        let origin = Instant::now();
        let mut clock = PhaseClock::new("test", origin + Duration::from_millis(50));
        clock.mark_at("early", origin);
        assert_eq!(clock.breakdown(), "early=0");
    }
}
