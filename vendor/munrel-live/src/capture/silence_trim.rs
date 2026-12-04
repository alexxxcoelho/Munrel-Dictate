// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Silence trimming on the capture path.
//!
//! Motivation: a recording left running unattended (a few sentences, then
//! hours of room tone) would otherwise produce an enormous file and a slow
//! stop, finalising and decoding nothing. Silence carries no words; it should
//! not reach the file, the live STT buffer or the final decode.
//!
//! The trimmer sits in the writer thread, AFTER resampling + normalisation
//! and BEFORE `deliver()`, so the in-memory session buffer (what the live
//! loops read) and the recovery WAV (read back at finalisation) receive
//! byte-identical audio.
//!
//! Rule: any stretch of non-speech longer than `max_gap` is shortened to
//! exactly `max_gap`. The kept part is split in two so the result still
//! sounds natural to a decoder: a **hangover** right after the last speech
//! frame (a sentence keeps its trailing breath), and a **pre-roll** right
//! before the next one (the VAD flags an onset a frame or two late, and the
//! pre-roll is what keeps the first syllable). Gaps shorter than `max_gap`
//! pass through untouched — natural pauses stay natural.
//!
//! Decisions are made per 32 ms frame (Silero's own window) on the VAD's
//! `speech_probability`, with no hysteresis: a flicker inside a word is
//! absorbed by the hangover, which is far longer than any flicker.

use std::collections::VecDeque;

use munrel_stt_v2::VoiceActivityDetector;

/// Analysis frame, in milliseconds. 512 samples at 16 kHz — the window the
/// Silero adapter batches to, so one observation is exactly one decision.
const FRAME_MS: usize = 32;

/// Silence kept immediately before speech resumes after a trimmed gap.
const PRE_ROLL_MS: usize = 320;

/// A frame is speech when the VAD says so with at least this probability.
/// Silero's natural midpoint; for the energy backend it lands at
/// `0.91 × volume_threshold` RMS (see `ListenerVad::energy`).
const SPEECH_THRESHOLD: f32 = 0.5;

/// What the trimmer did over one session. Sample counts at the target rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SilenceTrimStats {
    pub kept_samples: u64,
    pub dropped_samples: u64,
    /// Number of gaps that were actually shortened.
    pub trimmed_gaps: u64,
}

impl SilenceTrimStats {
    pub fn kept_seconds(&self, sample_rate: u32) -> f64 {
        self.kept_samples as f64 / sample_rate as f64
    }

    pub fn dropped_seconds(&self, sample_rate: u32) -> f64 {
        self.dropped_samples as f64 / sample_rate as f64
    }
}

/// Frame-level silence gate. Feed it resampled mono audio in any chunk size;
/// it returns the audio that survives, in order, with no gap ever longer
/// than `max_gap`.
pub struct SilenceTrimmer<V: VoiceActivityDetector> {
    vad: V,
    frame_len: usize,
    /// Samples not yet forming a whole frame.
    pending: Vec<f32>,
    /// Non-speech samples emitted after the last speech frame before the
    /// gate closes. `max_gap - pre_roll`, so hangover + pre-roll == max_gap.
    hangover_samples: usize,
    pre_roll_samples: usize,
    /// Non-speech samples seen since the last speech frame.
    silent_run: usize,
    /// The most recent dropped audio, bounded to `pre_roll_samples`.
    /// Replayed ahead of the next speech frame.
    pre_roll: VecDeque<f32>,
    /// Whether the current gap has dropped at least one frame (for stats).
    gap_trimmed: bool,
    stats: SilenceTrimStats,
}

impl<V: VoiceActivityDetector> SilenceTrimmer<V> {
    /// `max_gap_secs` is the longest silence allowed in the output. Values
    /// at or below the pre-roll are clamped up to it: the pre-roll is what
    /// keeps speech onsets intact and is not negotiable.
    ///
    /// Everything is rounded UP to whole frames, so a gap of exactly
    /// `max_gap_secs` is always kept whole; the price is that a trimmed gap
    /// may come out up to one frame (32 ms) longer than asked.
    pub fn new(vad: V, max_gap_secs: f32, sample_rate: u32) -> Self {
        let per_ms = sample_rate as usize / 1000;
        let frame_len = (per_ms * FRAME_MS).max(1);
        let pre_roll_frames = PRE_ROLL_MS / FRAME_MS;
        let max_gap_frames = (max_gap_secs.max(0.0) * 1000.0 / FRAME_MS as f32).ceil() as usize;
        let hangover_samples = max_gap_frames.saturating_sub(pre_roll_frames) * frame_len;
        let pre_roll_samples = pre_roll_frames * frame_len;
        Self {
            vad,
            frame_len,
            pending: Vec::with_capacity(frame_len),
            hangover_samples,
            pre_roll_samples,
            silent_run: 0,
            pre_roll: VecDeque::with_capacity(pre_roll_samples + frame_len),
            gap_trimmed: false,
            stats: SilenceTrimStats::default(),
        }
    }

    pub fn stats(&self) -> SilenceTrimStats {
        self.stats
    }

    /// Push a chunk; get back the samples that survive. Speech frames never
    /// wait: a chunk ending mid-frame holds back at most `frame_len - 1`
    /// samples until the next call.
    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(samples.len() + self.pre_roll.len());
        self.pending.extend_from_slice(samples);
        // Whole frames are moved out of `pending`; the sub-frame remainder
        // stays for the next call.
        let whole = self.pending.len() / self.frame_len * self.frame_len;
        let remainder = self.pending.split_off(whole);
        let frames = std::mem::replace(&mut self.pending, remainder);
        for frame in frames.chunks_exact(self.frame_len) {
            let is_speech = self.vad.observe(frame).speech_probability >= SPEECH_THRESHOLD;
            if is_speech {
                self.on_speech_frame(frame, &mut out);
            } else {
                self.on_silent_frame(frame, &mut out);
            }
        }
        out
    }

    /// End of session: the sub-frame remainder is too short to classify and
    /// too short to matter — it is kept as-is, unless the session ends
    /// inside a gap already being dropped: then it is that same silence and
    /// is dropped with it. Held-back pre-roll audio is silence that never
    /// met its speech; it stays dropped.
    ///
    /// Dropping the remainder in a gap is what lets Stop be free: the live
    /// decoder decodes the open chunk ahead while the trimmer is dropping
    /// (no audio arrives), and keeps that decode only if not one more
    /// sample follows.
    pub fn flush(&mut self) -> Vec<f32> {
        let tail = std::mem::take(&mut self.pending);
        if self.gap_trimmed {
            self.stats.dropped_samples += tail.len() as u64;
            return Vec::new();
        }
        self.stats.kept_samples += tail.len() as u64;
        tail
    }

    fn on_speech_frame(&mut self, frame: &[f32], out: &mut Vec<f32>) {
        if !self.pre_roll.is_empty() {
            // Coming out of a trimmed gap: replay the last few hundred ms
            // of what was dropped so the onset is not clipped. Those
            // samples were counted as dropped when they went in.
            self.stats.dropped_samples -= self.pre_roll.len() as u64;
            self.stats.kept_samples += self.pre_roll.len() as u64;
            out.extend(self.pre_roll.drain(..));
        }
        self.silent_run = 0;
        self.gap_trimmed = false;
        self.stats.kept_samples += frame.len() as u64;
        out.extend_from_slice(frame);
    }

    fn on_silent_frame(&mut self, frame: &[f32], out: &mut Vec<f32>) {
        self.silent_run += frame.len();
        if self.silent_run <= self.hangover_samples {
            self.stats.kept_samples += frame.len() as u64;
            out.extend_from_slice(frame);
            return;
        }
        if !self.gap_trimmed {
            self.gap_trimmed = true;
            self.stats.trimmed_gaps += 1;
        }
        self.stats.dropped_samples += frame.len() as u64;
        self.pre_roll.extend(frame.iter().copied());
        let excess = self.pre_roll.len().saturating_sub(self.pre_roll_samples);
        if excess > 0 {
            self.pre_roll.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use munrel_stt_v2::EnergyVad;

    const SR: u32 = 16_000;

    fn vad() -> EnergyVad {
        // RMS ≥ 0.1 → probability ≥ 0.5.
        EnergyVad { reference_rms: 0.2 }
    }

    fn speech(secs: f32) -> Vec<f32> {
        let n = (SR as f32 * secs) as usize;
        (0..n).map(|i| 0.5 * (i as f32 * 0.3).sin()).collect()
    }

    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (SR as f32 * secs) as usize]
    }

    fn run(trimmer: &mut SilenceTrimmer<EnergyVad>, audio: &[f32], chunk: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for c in audio.chunks(chunk) {
            out.extend(trimmer.push(c));
        }
        out.extend(trimmer.flush());
        out
    }

    /// One 32 ms frame at 16 kHz. Gap boundaries land inside frames, so
    /// length assertions carry a tolerance of a couple of frames.
    const FRAME: usize = 512;

    /// Longest run of exact digital zeros — the synthetic silence.
    fn longest_zero_run(audio: &[f32]) -> usize {
        let mut best = 0;
        let mut run = 0;
        for s in audio {
            if *s == 0.0 {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        best
    }

    #[test]
    fn short_pauses_pass_through_untouched() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let mut audio = speech(1.0);
        audio.extend(silence(1.5));
        audio.extend(speech(1.0));
        let out = run(&mut t, &audio, 800);
        assert_eq!(out, audio);
        assert_eq!(t.stats().dropped_samples, 0);
        assert_eq!(t.stats().trimmed_gaps, 0);
    }

    /// The long-unattended case: a long gap collapses to `max_gap` (± a frame),
    /// and every speech sample survives.
    #[test]
    fn long_gap_is_shortened_to_max_gap() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let mut audio = speech(1.0);
        audio.extend(silence(60.0));
        audio.extend(speech(1.0));
        let out = run(&mut t, &audio, 1000);

        let gap = longest_zero_run(&out);
        let max_gap = 2 * SR as usize;
        assert!(
            gap <= max_gap + 2 * FRAME && gap >= max_gap - FRAME,
            "gap in output = {gap} samples, wanted ≈ {max_gap}"
        );
        // Speech blocks are intact at both ends.
        assert_eq!(&out[..SR as usize], &audio[..SR as usize]);
        assert_eq!(
            &out[out.len() - SR as usize..],
            &audio[audio.len() - SR as usize..]
        );
        let stats = t.stats();
        assert_eq!(stats.trimmed_gaps, 1);
        assert_eq!(stats.kept_samples as usize, out.len());
        assert_eq!(
            (stats.kept_samples + stats.dropped_samples) as usize,
            audio.len()
        );
    }

    /// Chunk boundaries must not change the decision: byte-identical output
    /// whatever the delivery granularity.
    #[test]
    fn output_is_independent_of_chunk_size() {
        let mut audio = speech(0.7);
        audio.extend(silence(5.0));
        audio.extend(speech(0.3));
        audio.extend(silence(0.4));
        audio.extend(speech(0.5));
        let a = run(&mut SilenceTrimmer::new(vad(), 2.0, SR), &audio, 37);
        let b = run(&mut SilenceTrimmer::new(vad(), 2.0, SR), &audio, 4096);
        assert_eq!(a, b);
    }

    /// Silence at the very end of a session is trimmed too, as in a recording
    /// left running after the speaker has stopped.
    #[test]
    fn trailing_silence_is_trimmed() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let mut audio = speech(1.0);
        audio.extend(silence(30.0));
        let out = run(&mut t, &audio, 512);
        let hangover = (2000 - PRE_ROLL_MS) * SR as usize / 1000;
        let expected = SR as usize + hangover;
        assert!(
            out.len().abs_diff(expected) <= 2 * FRAME,
            "kept {} samples, wanted ≈ {expected}",
            out.len()
        );
        assert_eq!(t.stats().trimmed_gaps, 1);
    }

    /// A gap no longer than max_gap never loses a sample, even when it is
    /// exactly at the limit.
    #[test]
    fn gap_exactly_at_limit_is_kept_whole() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let mut audio = speech(0.5);
        audio.extend(silence(2.0));
        audio.extend(speech(0.5));
        let out = run(&mut t, &audio, 512);
        assert_eq!(out, audio);
    }

    /// A session ending inside a dropped gap gives nothing more at flush:
    /// the sub-frame remainder is that same silence. After speech, the
    /// remainder is still kept.
    #[test]
    fn flush_inside_a_dropped_gap_adds_nothing() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let mut audio = speech(1.0);
        audio.extend(silence(5.0));
        t.push(&audio);
        t.push(&silence(0.01)); // 160 samples: less than one frame
        assert!(t.flush().is_empty());
        let stats = t.stats();
        assert_eq!(
            (stats.kept_samples + stats.dropped_samples) as usize,
            audio.len() + 160
        );

        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        t.push(&speech(1.0));
        t.push(&speech(0.01));
        assert_eq!(t.flush().len(), (SR as usize + 160) % FRAME);
    }

    #[test]
    fn a_pure_silence_session_keeps_only_the_hangover() {
        let mut t = SilenceTrimmer::new(vad(), 2.0, SR);
        let out = run(&mut t, &silence(10.0), 512);
        let hangover = (2000 - PRE_ROLL_MS) * SR as usize / 1000;
        assert!(
            out.len().abs_diff(hangover) <= 2 * FRAME,
            "kept {} samples, wanted ≈ {hangover}",
            out.len()
        );
    }

    /// Disabled at construction (0 s) is not a thing the trimmer supports —
    /// the caller simply does not build one — but the smallest legal gap
    /// must still keep the pre-roll, otherwise onsets would be clipped.
    #[test]
    fn max_gap_below_pre_roll_still_keeps_pre_roll() {
        let mut t = SilenceTrimmer::new(vad(), 0.1, SR);
        let mut audio = speech(0.5);
        audio.extend(silence(5.0));
        audio.extend(speech(0.5));
        let out = run(&mut t, &audio, 512);
        let gap = longest_zero_run(&out);
        let pre_roll = PRE_ROLL_MS * SR as usize / 1000;
        assert!(
            gap >= pre_roll,
            "gap {gap} shorter than pre-roll {pre_roll}"
        );
        assert!(gap <= pre_roll + 2 * FRAME);
    }
}
