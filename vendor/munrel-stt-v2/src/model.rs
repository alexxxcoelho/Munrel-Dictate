// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use std::fmt;

pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub type SampleIndex = u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SampleSpan {
    pub start: SampleIndex,
    pub end: SampleIndex,
}

impl SampleSpan {
    pub fn new(start: SampleIndex, end: SampleIndex) -> Self {
        assert!(start <= end, "a sample span cannot end before it starts");
        Self { start, end }
    }

    pub fn len(self) -> SampleIndex {
        self.end - self.start
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub fn contains(self, other: Self) -> bool {
        other.start >= self.start && other.end <= self.end
    }

    pub fn intersection_len(self, other: Self) -> SampleIndex {
        self.end
            .min(other.end)
            .saturating_sub(self.start.max(other.start))
    }
}

/// Where a word's `span` comes from. A decoder with word timestamps
/// (whisper, Parakeet) measures it; a text-only decoder (Cohere, Voxtral,
/// Qwen3-ASR) gets one estimated from character counts, which is only as
/// good as the assumption that speech fills the window evenly — over a chunk
/// that is mostly silence it can be seconds off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordTiming {
    Measured,
    Estimated,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimedWord {
    pub text: String,
    pub span: SampleSpan,
    pub confidence: Option<f32>,
    pub timing: WordTiming,
}

impl TimedWord {
    pub fn new(text: impl Into<String>, start: SampleIndex, end: SampleIndex) -> Self {
        Self {
            text: text.into(),
            span: SampleSpan::new(start, end),
            confidence: None,
            timing: WordTiming::Measured,
        }
    }

    pub fn estimated(text: impl Into<String>, start: SampleIndex, end: SampleIndex) -> Self {
        Self {
            timing: WordTiming::Estimated,
            ..Self::new(text, start, end)
        }
    }

    pub fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = Some(confidence);
        self
    }

    pub fn normalized(&self) -> String {
        self.text
            .trim_matches(|character: char| !character.is_alphanumeric())
            .to_lowercase()
    }
}

pub fn words_to_text(words: &[TimedWord]) -> String {
    words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Distribute an untimed transcript over a decoder window and retain only
/// complete words in its eligible zone. The positions are approximate and
/// intended solely for local-agreement stabilization of batch-only models.
pub fn approximate_untimed_words(text: &str, window: DecodeWindow) -> Vec<TimedWord> {
    spread_untimed_words(text, window)
        .into_iter()
        .filter(|word| window.word_is_eligible(word))
        .collect()
}

/// Distribute an untimed transcript over the WHOLE decoder window — context
/// included — marking every word [`WordTiming::Estimated`]. This is what a
/// text-only transcoder returns: the long-form seam logic needs the words the
/// decoder heard in the repeated prefix to tell them from the words the chunk
/// owns, and it cannot do that from positions it knows to be estimated.
/// Callers that want eligibility filter afterwards.
pub fn spread_untimed_words(text: &str, window: DecodeWindow) -> Vec<TimedWord> {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    let weights = tokens
        .iter()
        .map(|token| {
            token
                .chars()
                .filter(|character| character.is_alphanumeric())
                .count()
                .max(1) as u64
        })
        .collect::<Vec<_>>();
    let total_weight = weights.iter().sum::<u64>();
    if total_weight == 0 || window.audio.is_empty() {
        return Vec::new();
    }

    let duration = window.audio.len();
    let mut consumed_weight = 0_u64;
    tokens
        .into_iter()
        .zip(weights)
        .filter_map(|(token, weight)| {
            let start =
                window.audio.start + duration.saturating_mul(consumed_weight) / total_weight;
            consumed_weight += weight;
            let end = window.audio.start + duration.saturating_mul(consumed_weight) / total_weight;
            Some(TimedWord::estimated(token, start, end))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowConfig {
    pub max_window_samples: SampleIndex,
    pub preview_step_samples: SampleIndex,
    pub left_context_samples: SampleIndex,
    pub right_guard_samples: SampleIndex,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            max_window_samples: 30 * SAMPLE_RATE_HZ as u64,
            preview_step_samples: SAMPLE_RATE_HZ as u64 / 2,
            left_context_samples: 3 * SAMPLE_RATE_HZ as u64,
            right_guard_samples: 2 * SAMPLE_RATE_HZ as u64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeWindow {
    /// Full non-destructive view supplied to the decoder.
    pub audio: SampleSpan,
    /// Older audio represented in this decode, before the current commit frontier.
    pub context: SampleSpan,
    /// Complete words inside this region are eligible for progressive display.
    pub eligible: SampleSpan,
    /// Recent right-edge audio remains replaceable.
    pub unstable_tail: SampleSpan,
}

impl DecodeWindow {
    pub fn word_is_eligible(&self, word: &TimedWord) -> bool {
        !word.span.is_empty() && self.eligible.contains(word.span)
    }

    /// The same window with its context prefix cut away: the audio starts
    /// where the eligible zone starts.
    pub fn without_context(self) -> Self {
        Self {
            audio: SampleSpan::new(self.eligible.start, self.audio.end),
            context: SampleSpan::new(self.eligible.start, self.eligible.start),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowError {
    InvalidConfig,
    CommittedBeyondAudio,
}

impl fmt::Display for WindowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig => formatter.write_str("invalid decode-window configuration"),
            Self::CommittedBeyondAudio => {
                formatter.write_str("committed frontier is beyond available audio")
            }
        }
    }
}

impl std::error::Error for WindowError {}

#[derive(Clone, Copy, Debug)]
pub struct WindowPlanner {
    config: WindowConfig,
}

impl WindowPlanner {
    pub fn new(config: WindowConfig) -> Result<Self, WindowError> {
        if config.max_window_samples == 0
            || config.preview_step_samples == 0
            || config.left_context_samples + config.right_guard_samples >= config.max_window_samples
        {
            return Err(WindowError::InvalidConfig);
        }
        Ok(Self { config })
    }

    pub fn config(&self) -> WindowConfig {
        self.config
    }

    pub fn preview(
        &self,
        available_end: SampleIndex,
        committed_end: SampleIndex,
    ) -> Result<Option<DecodeWindow>, WindowError> {
        self.plan(
            available_end,
            committed_end,
            self.config.right_guard_samples,
        )
    }

    pub fn final_window(
        &self,
        available_end: SampleIndex,
        committed_end: SampleIndex,
    ) -> Result<Option<DecodeWindow>, WindowError> {
        if available_end == 0 {
            return Ok(None);
        }
        if committed_end > available_end {
            return Err(WindowError::CommittedBeyondAudio);
        }
        // Stop is the one opportunity to revise every word that still fits in
        // the model context. Do not shrink this to the ordinary left-context
        // policy around the committed frontier.
        let start = available_end.saturating_sub(self.config.max_window_samples);
        let context_end = committed_end.clamp(start, available_end);
        Ok(Some(DecodeWindow {
            audio: SampleSpan::new(start, available_end),
            context: SampleSpan::new(start, context_end),
            eligible: SampleSpan::new(context_end, available_end),
            unstable_tail: SampleSpan::new(available_end, available_end),
        }))
    }

    fn plan(
        &self,
        available_end: SampleIndex,
        committed_end: SampleIndex,
        right_guard: SampleIndex,
    ) -> Result<Option<DecodeWindow>, WindowError> {
        if available_end == 0 {
            return Ok(None);
        }
        if committed_end > available_end {
            return Err(WindowError::CommittedBeyondAudio);
        }
        let capacity_start = available_end.saturating_sub(self.config.max_window_samples);
        // Anchor the window just behind the commit frontier, keeping
        // `left_context_samples` of settled audio so the decoder still hears
        // how the sentence started. Capacity remains the hard floor: the
        // window never grows beyond what the model can take.
        //
        // Re-decoding from capacity every time makes each preview cost grow with
        // the take until the display drifts minutes behind the speaker. The audio itself is never
        // discarded: the timeline is append-only and Stop re-decodes the whole
        // recording, so a bad intermediate commitment costs a moment of
        // display, never a word of the transcript.
        let context_start = committed_end.saturating_sub(self.config.left_context_samples);
        let start = context_start.max(capacity_start);
        let context_end = committed_end.clamp(start, available_end);
        let unstable_start = available_end.saturating_sub(right_guard).max(context_end);
        Ok(Some(DecodeWindow {
            audio: SampleSpan::new(start, available_end),
            context: SampleSpan::new(start, context_end),
            eligible: SampleSpan::new(context_end, unstable_start),
            unstable_tail: SampleSpan::new(unstable_start, available_end),
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedHypothesis {
    pub window: DecodeWindow,
    /// Absolute, not window-local, sample coordinates.
    pub words: Vec<TimedWord>,
}

impl DecodedHypothesis {
    pub fn new(window: DecodeWindow, words: Vec<TimedWord>) -> Self {
        Self { window, words }
    }

    /// This hypothesis with its word timings brought within the contract
    /// `Stabilizer::validate` enforces — without dropping or reordering a
    /// word, and unchanged when it already holds.
    ///
    /// One decode is conformed by its transcoder already
    /// (`transcoders::transcribe_cpp::words::map_word_rows`). Words stitched
    /// from SEVERAL decodes are not: each VAD segment is decoded with the
    /// context before its cut, so the next segment's first word can start
    /// before the previous segment's last one — and `validate` rejects the
    /// whole take for that single word.
    ///
    /// Same rules as `map_word_rows`: clamp into `window.audio`, widen an
    /// empty span by one sample, pin a regressing start to its predecessor's.
    /// An out-of-range confidence is dropped, never the word.
    pub fn conformed(mut self) -> Self {
        let audio = self.window.audio;
        if audio.is_empty() {
            return self;
        }
        let mut floor = audio.start;
        for word in &mut self.words {
            let start = word.span.start.max(floor).min(audio.end - 1);
            let end = word.span.end.max(start + 1).min(audio.end);
            floor = start;
            word.span = SampleSpan::new(start, end);
            if word
                .confidence
                .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
            {
                word.confidence = None;
            }
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptEvent {
    Partial {
        committed_text: String,
        provisional_text: String,
    },
    Committed {
        words: Vec<TimedWord>,
        committed_text: String,
    },
    Endpoint {
        retained_audio: SampleSpan,
        forced: bool,
    },
    Final {
        words: Vec<TimedWord>,
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StabilizationConfig, Stabilizer, StabilizerError};

    const RATE: SampleIndex = SAMPLE_RATE_HZ as SampleIndex;

    fn whole_take(end: SampleIndex) -> DecodeWindow {
        DecodeWindow {
            audio: SampleSpan::new(0, end),
            context: SampleSpan::new(0, 0),
            eligible: SampleSpan::new(0, end),
            unstable_tail: SampleSpan::new(end, end),
        }
    }

    fn final_words(events: &[TranscriptEvent]) -> &[TimedWord] {
        events
            .iter()
            .find_map(|event| match event {
                TranscriptEvent::Final { words, .. } => Some(words.as_slice()),
                _ => None,
            })
            .expect("finish always ends with a Final event")
    }

    /// The VAD Stop path hands the stabilizer every committed segment's words
    /// back to back. Each segment was decoded with its context prefix, so the
    /// first word of the next segment can start before the last word of the
    /// previous one — and `validate` rejected the whole take for it. The
    /// fallback kept the text but no word timing, so downstream speaker
    /// attribution had nothing to align to.
    #[test]
    fn a_seam_regression_between_stitched_segments_no_longer_loses_the_take() {
        let window = whole_take(10 * RATE);
        let stitched = vec![
            TimedWord::new("Bonjour", RATE, 2 * RATE),
            TimedWord::new("à", 3 * RATE, 4 * RATE),
            // Next segment, decoded with 1.5 s of context before its cut.
            TimedWord::new("tous.", 2 * RATE + RATE / 2, 5 * RATE),
            TimedWord::new("Merci", 6 * RATE, 7 * RATE),
        ];

        let raw = DecodedHypothesis::new(window, stitched.clone());
        assert_eq!(
            Stabilizer::new(StabilizationConfig::default()).finish(Some(raw)),
            Err(StabilizerError::InvalidWord { index: 2 })
        );

        let conformed = DecodedHypothesis::new(window, stitched).conformed();
        let events = Stabilizer::new(StabilizationConfig::default())
            .finish(Some(conformed))
            .expect("a conformed hypothesis is accepted");
        let words = final_words(&events);
        assert_eq!(words_to_text(words), "Bonjour à tous. Merci");
        assert!(words
            .windows(2)
            .all(|pair| pair[0].span.start <= pair[1].span.start));
    }

    /// Order and text are the decoder's truth; only timings are repaired —
    /// the same three rules the transcoder applies to one decode.
    #[test]
    fn conforming_repairs_timings_and_keeps_every_word_in_order() {
        let window = DecodeWindow {
            audio: SampleSpan::new(RATE, 5 * RATE),
            context: SampleSpan::new(RATE, RATE),
            eligible: SampleSpan::new(RATE, 5 * RATE),
            unstable_tail: SampleSpan::new(5 * RATE, 5 * RATE),
        };
        let words = vec![
            TimedWord::new("avant", 0, RATE / 2),
            TimedWord::new("vide", 2 * RATE, 2 * RATE),
            TimedWord::new("recule", RATE + 1, 3 * RATE).with_confidence(f32::NAN),
            TimedWord::new("après", 6 * RATE, 7 * RATE).with_confidence(0.8),
        ];

        let conformed = DecodedHypothesis::new(window, words).conformed();

        let spans: Vec<(SampleIndex, SampleIndex)> = conformed
            .words
            .iter()
            .map(|w| (w.span.start, w.span.end))
            .collect();
        assert_eq!(
            spans,
            [
                (RATE, RATE + 1),
                (2 * RATE, 2 * RATE + 1),
                (2 * RATE, 3 * RATE),
                (5 * RATE - 1, 5 * RATE),
            ]
        );
        assert_eq!(words_to_text(&conformed.words), "avant vide recule après");
        assert_eq!(conformed.words[2].confidence, None);
        assert_eq!(conformed.words[3].confidence, Some(0.8));
        assert!(Stabilizer::new(StabilizationConfig::default())
            .finish(Some(conformed))
            .is_ok());
    }

    /// A hypothesis that already honours the contract comes back unchanged.
    #[test]
    fn conforming_a_valid_hypothesis_changes_nothing() {
        let window = whole_take(4 * RATE);
        let words = vec![
            TimedWord::new("un", 0, RATE),
            TimedWord::new("deux", 0, 2 * RATE).with_confidence(1.0),
            TimedWord::new("trois", 3 * RATE, 4 * RATE),
        ];
        let hypothesis = DecodedHypothesis::new(window, words);
        assert_eq!(hypothesis.clone().conformed(), hypothesis);
    }
}
