// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Plausibility checks on a finished transcript.
//!
//! A decoder handed more audio than it was trained on does not fail — it emits
//! a short, well-formed, entirely plausible-looking transcript and returns
//! success, with nothing anywhere reporting a problem.
//!
//! Nothing here can tell a quiet recording from a truncated one with certainty,
//! so this is deliberately a *suspicion*, not a verdict: it is meant to raise a
//! warning a human or a log reader can act on, never to discard a transcript.

use crate::SAMPLE_RATE_HZ;

/// Speech rate below which a transcript is treated as suspicious.
///
/// Healthy long takes sit well above this rate, while a truncated decode falls
/// far below it. Real recordings that open or close with long silences can sit
/// near 1.0, so the threshold is set well under the healthy band and well over
/// the truncated case — it fires on collapse, not on a speaker who pauses.
pub const SUSPICIOUS_WORDS_PER_SECOND: f64 = 0.55;

/// Recordings shorter than this are not judged: a two-word answer to a
/// three-second prompt is normal and carries no statistical signal.
pub const MINIMUM_JUDGED_SECONDS: f64 = 20.0;

/// What a finished transcript looks like next to the audio it came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TranscriptPlausibility {
    pub words: usize,
    pub audio_seconds: f64,
    /// `None` when the recording is too short to judge.
    pub words_per_second: Option<f64>,
    /// The transcript is empty although the recording holds real audio.
    pub is_empty: bool,
    /// Far less speech than the audio's duration can account for.
    pub is_suspiciously_short: bool,
}

impl TranscriptPlausibility {
    /// True when the result deserves a warning rather than silent acceptance.
    pub fn deserves_warning(&self) -> bool {
        self.is_empty || self.is_suspiciously_short
    }

    /// A message meant for a log line or an error surfaced to the user.
    pub fn describe(&self) -> Option<String> {
        if self.is_empty {
            return Some(format!(
                "the transcript is empty after {:.0} s of audio",
                self.audio_seconds
            ));
        }
        if self.is_suspiciously_short {
            return Some(format!(
                "only {} words for {:.0} s of audio ({:.2} words/s) — the decode looks truncated",
                self.words,
                self.audio_seconds,
                self.words_per_second.unwrap_or(0.0)
            ));
        }
        None
    }
}

/// Judge a transcript against the audio it was decoded from.
pub fn assess(text: &str, audio_samples: usize) -> TranscriptPlausibility {
    let words = text.split_whitespace().count();
    let audio_seconds = audio_samples as f64 / f64::from(SAMPLE_RATE_HZ);
    let judged = audio_seconds >= MINIMUM_JUDGED_SECONDS;
    let words_per_second = judged.then(|| words as f64 / audio_seconds);
    TranscriptPlausibility {
        words,
        audio_seconds,
        words_per_second,
        is_empty: judged && words == 0,
        is_suspiciously_short: words_per_second
            .is_some_and(|rate| rate < SUSPICIOUS_WORDS_PER_SECOND)
            && words > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(count: usize) -> String {
        vec!["mot"; count].join(" ")
    }

    fn seconds(value: f64) -> usize {
        (value * f64::from(SAMPLE_RATE_HZ)) as usize
    }

    /// A long continuous take returned as a few dozen words over nearly three
    /// minutes of audio is the failure this check exists for.
    #[test]
    fn a_truncated_long_take_is_flagged() {
        let verdict = assess(&words(50), seconds(170.0));

        assert!(verdict.is_suspiciously_short);
        assert!(verdict.deserves_warning());
        assert!(verdict
            .describe()
            .unwrap()
            .contains("the decode looks truncated"));
    }

    /// A healthy decode of a long take. Firing here would train users to ignore
    /// the warning.
    #[test]
    fn a_healthy_long_take_is_not_flagged() {
        let verdict = assess(&words(250), seconds(145.0));

        assert!(!verdict.deserves_warning());
        assert_eq!(verdict.describe(), None);
        assert!(verdict.words_per_second.unwrap() > SUSPICIOUS_WORDS_PER_SECOND);
    }

    /// The threshold has to be exercised where it actually decides, not at a
    /// rate twice above it. These are the two sides of the same line.
    #[test]
    fn the_threshold_sits_between_a_slow_speaker_and_a_collapsed_decode() {
        // 33 words in 60 s = 0.55 w/s: a genuinely slow, pause-heavy dictation
        // — someone reading from notes. Must pass.
        let slow = assess(&words(33), seconds(60.0));
        assert!(
            !slow.deserves_warning(),
            "0.55 w/s is a slow speaker, not a failure: {:?}",
            slow.words_per_second
        );

        // 30 words in 60 s = 0.50 w/s. Below the line; healthy takes sit well
        // above 1.4 w/s.
        let collapsed = assess(&words(30), seconds(60.0));
        assert!(collapsed.deserves_warning());
    }

    /// A pause-heavy but real recording must survive: half the take silent,
    /// spoken at a normal rate for the other half.
    #[test]
    fn half_a_minute_of_silence_inside_a_real_take_does_not_trip_the_alarm() {
        let verdict = assess(&words(67), seconds(60.0));

        assert!(!verdict.deserves_warning());
        assert!(verdict.words_per_second.unwrap() > SUSPICIOUS_WORDS_PER_SECOND);
    }

    /// Losing a long dictation entirely is the worst outcome the product has,
    /// so an empty transcript must never pass quietly.
    #[test]
    fn an_empty_transcript_over_real_audio_is_flagged() {
        let verdict = assess("   ", seconds(120.0));

        assert!(verdict.is_empty);
        assert!(verdict.deserves_warning());
        assert!(verdict.describe().unwrap().contains("empty"));
    }

    /// A short utterance carries no signal: two words in four seconds is a
    /// normal answer, not a failure.
    #[test]
    fn a_short_utterance_is_never_judged() {
        let verdict = assess("oui merci", seconds(4.0));

        assert_eq!(verdict.words_per_second, None);
        assert!(!verdict.deserves_warning());
    }

    /// A silent recording of real length yields nothing, and that IS worth
    /// reporting — the user pressed record and got nothing back.
    #[test]
    fn an_empty_result_is_judged_once_the_recording_is_long_enough() {
        assert!(!assess("", seconds(19.0)).deserves_warning());
        assert!(assess("", seconds(21.0)).deserves_warning());
    }
}
