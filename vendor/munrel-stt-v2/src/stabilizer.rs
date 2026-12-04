// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::{
    words_to_text, AlignmentConfig, DecodedHypothesis, SampleIndex, TimedWord, TranscriptEvent,
};
use std::{collections::VecDeque, fmt};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommitPolicy {
    /// Keep hypotheses mutable until their source audio leaves the decoder
    /// window. This remains the safe default for timestamp-capable models.
    #[default]
    AudioEviction,
    /// For models without timestamps, commit only the normalized prefix that
    /// agrees across consecutive decodes and is old enough to exclude the
    /// unstable right edge. Original casing and punctuation are preserved.
    LocalAgreement {
        required_hypotheses: usize,
        min_word_age_samples: SampleIndex,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StabilizationConfig {
    pub alignment: AlignmentConfig,
    pub commit_policy: CommitPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StabilizerError {
    Finished,
    InvalidWindow,
    InvalidWord {
        index: usize,
    },
    NonMonotonicDecodeTime {
        previous: SampleIndex,
        next: SampleIndex,
    },
}

impl fmt::Display for StabilizerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Finished => formatter.write_str("transcription is already final"),
            Self::InvalidWindow => formatter.write_str("invalid decode-window zones"),
            Self::InvalidWord { index } => write!(formatter, "invalid word at index {index}"),
            Self::NonMonotonicDecodeTime { previous, next } => {
                write!(
                    formatter,
                    "decode time moved backwards from {previous} to {next}"
                )
            }
        }
    }
}

impl std::error::Error for StabilizerError {}

#[derive(Clone, Debug)]
pub struct Stabilizer {
    config: StabilizationConfig,
    committed: Vec<TimedWord>,
    provisional: Vec<TimedWord>,
    history: VecDeque<Vec<TimedWord>>,
    last_decode_end: SampleIndex,
    finished: bool,
}

impl Stabilizer {
    pub fn new(config: StabilizationConfig) -> Self {
        Self {
            config,
            committed: Vec::new(),
            provisional: Vec::new(),
            history: VecDeque::new(),
            last_decode_end: 0,
            finished: false,
        }
    }

    pub fn committed(&self) -> &[TimedWord] {
        &self.committed
    }

    pub fn provisional(&self) -> &[TimedWord] {
        &self.provisional
    }

    pub fn committed_end(&self) -> SampleIndex {
        self.committed.last().map_or(0, |word| word.span.end)
    }

    pub fn display_text(&self) -> String {
        let words = self
            .committed
            .iter()
            .chain(self.provisional.iter())
            .cloned()
            .collect::<Vec<_>>();
        words_to_text(&words)
    }

    pub fn ingest(
        &mut self,
        hypothesis: DecodedHypothesis,
    ) -> Result<Vec<TranscriptEvent>, StabilizerError> {
        self.ensure_active()?;
        self.validate(&hypothesis)?;
        if hypothesis.window.audio.end < self.last_decode_end {
            return Err(StabilizerError::NonMonotonicDecodeTime {
                previous: self.last_decode_end,
                next: hypothesis.window.audio.end,
            });
        }
        self.last_decode_end = hypothesis.window.audio.end;

        let cleaned = deduplicate_overlapping_words(hypothesis.words, self.config.alignment);
        if let CommitPolicy::LocalAgreement {
            required_hypotheses,
            min_word_age_samples,
        } = self.config.commit_policy
        {
            return self.ingest_local_agreement(
                hypothesis.window,
                cleaned,
                required_hypotheses,
                min_word_age_samples,
            );
        }

        // Only audio that has physically left the decoder window becomes
        // immutable. Agreement between adjacent overlapping decodes is too
        // correlated to justify discarding audio that can still correct them.
        let newly_committed = self
            .provisional
            .iter()
            .take_while(|word| word.span.end <= hypothesis.window.audio.start)
            .cloned()
            .collect::<Vec<_>>();
        self.committed.extend(newly_committed.iter().cloned());
        // Everything still represented by the current audio window is replaced
        // wholesale by the newest decoder hypothesis.
        self.provisional = cleaned
            .into_iter()
            .filter(|word| word.span.end > hypothesis.window.audio.start)
            .collect();

        let mut events = Vec::new();
        if !newly_committed.is_empty() {
            events.push(TranscriptEvent::Committed {
                words: newly_committed,
                committed_text: words_to_text(&self.committed),
            });
        }
        events.push(self.partial_event());
        Ok(events)
    }

    fn ingest_local_agreement(
        &mut self,
        window: crate::DecodeWindow,
        cleaned: Vec<TimedWord>,
        required_hypotheses: usize,
        min_word_age_samples: SampleIndex,
    ) -> Result<Vec<TranscriptEvent>, StabilizerError> {
        let required_hypotheses = required_hypotheses.max(2);
        let committed_end = self.committed_end();
        let current = self.words_not_yet_committed(&cleaned, committed_end);
        let required_previous = required_hypotheses - 1;
        let previous = self
            .history
            .iter()
            .rev()
            .take(required_previous)
            .map(|hypothesis| self.words_not_yet_committed(hypothesis, committed_end))
            .collect::<Vec<_>>();
        let enough_history = previous.len() == required_previous;

        // How many leading words every recent hypothesis renders the same way.
        //
        // Compared by normalized form, not by aligned index: a decoder re-reads
        // the same audio and returns "c'est qu'il y a", then "c'est que il y a"
        // — the same speech with a different word COUNT. Index alignment breaks
        // on that and the frontier stops dead, leaving a single settled word
        // while the whole sentence churns in the unsettled half.
        let agreed = if enough_history {
            previous.iter().fold(current.len(), |agreed, hypothesis| {
                agreed.min(agreed_prefix_len(hypothesis, &current))
            })
        } else {
            0
        };

        // Agreed words are guarded on the RIGHT edge only: their span must end
        // before the unstable tail and be old enough. The left edge is judged
        // by text, never by span: `words_not_yet_committed` already dropped
        // everything that repeats the settled tail.
        //
        // Requiring full span containment in `eligible`, whose start is the
        // committed frontier, is a timestamp judgment. Interpolated word timings
        // are compressed toward the segment start, so the frontier sits earlier
        // than the words were spoken, the next decode's first fresh word
        // straddles it, and the loop breaks at word zero on every decode while
        // the display stays frozen. The cost of judging by text alone is
        // bounded: a re-decode that re-renders settled speech differently can
        // commit a duplicate rendering, which the authoritative Stop decode
        // replaces.
        let mut commit_count = 0;
        for word in current.iter().take(agreed) {
            let clear_of_tail = word.span.end <= window.eligible.end;
            let old_enough = window.audio.end.saturating_sub(word.span.end) >= min_word_age_samples;
            if !clear_of_tail || !old_enough {
                break;
            }
            commit_count += 1;
        }

        let newly_committed = current[..commit_count].to_vec();
        self.committed.extend(newly_committed.iter().cloned());
        self.provisional = current[commit_count..].to_vec();
        self.history.push_back(cleaned);
        while self.history.len() > required_hypotheses {
            self.history.pop_front();
        }

        let mut events = Vec::new();
        if !newly_committed.is_empty() {
            events.push(TranscriptEvent::Committed {
                words: newly_committed,
                committed_text: words_to_text(&self.committed),
            });
        }
        events.push(self.partial_event());
        Ok(events)
    }

    /// The final hypothesis is authoritative over every sample it covers.
    ///
    /// Live commitments prevent UI flicker, but they are not allowed to poison
    /// the persisted final text. Words strictly before the final decode window
    /// remain immutable; everything inside that window is rebuilt from the
    /// final hypothesis.
    pub fn finish(
        &mut self,
        final_hypothesis: Option<DecodedHypothesis>,
    ) -> Result<Vec<TranscriptEvent>, StabilizerError> {
        self.ensure_active()?;
        let mut events = Vec::new();
        if let Some(hypothesis) = final_hypothesis {
            self.validate(&hypothesis)?;
            let cleaned = deduplicate_overlapping_words(hypothesis.words, self.config.alignment);
            let authoritative_start = hypothesis.window.audio.start;
            let mut rebuilt = self
                .committed
                .iter()
                .take_while(|word| word.span.end <= authoritative_start)
                .cloned()
                .collect::<Vec<_>>();
            rebuilt.extend(
                self.provisional
                    .iter()
                    .filter(|word| word.span.end <= authoritative_start)
                    .cloned(),
            );
            rebuilt.extend(
                cleaned
                    .into_iter()
                    .filter(|word| word.span.end > authoritative_start),
            );
            self.committed = rebuilt;
        } else {
            let suffix = std::mem::take(&mut self.provisional);
            if !suffix.is_empty() {
                self.committed.extend(suffix.iter().cloned());
                events.push(TranscriptEvent::Committed {
                    words: suffix,
                    committed_text: words_to_text(&self.committed),
                });
            }
        }
        self.provisional.clear();
        self.finished = true;
        events.push(self.partial_event());
        events.push(TranscriptEvent::Final {
            words: self.committed.clone(),
            text: words_to_text(&self.committed),
        });
        Ok(events)
    }

    /// Words of `hypothesis` that are not already settled.
    ///
    /// The time frontier alone is not enough. A decoder's word timestamps move
    /// between decodes of the same audio, so a word that is already settled
    /// comes back a few milliseconds later, clears `committed_end`, and is
    /// offered again — landing in BOTH halves at once. On screen that reads as
    /// the first word of a take doubled. Any leading words
    /// that merely repeat the tail of what is settled are therefore dropped
    /// too, matched by normalized form so punctuation cannot hide the repeat.
    fn words_not_yet_committed(
        &self,
        hypothesis: &[TimedWord],
        committed_end: SampleIndex,
    ) -> Vec<TimedWord> {
        let mut fresh = hypothesis
            .iter()
            .filter(|word| word.span.end > committed_end)
            .cloned()
            .collect::<Vec<_>>();
        let repeated = self.repeated_settled_prefix(&fresh);
        fresh.drain(..repeated);
        fresh
    }

    /// Length of the longest run at the start of `fresh` that is also the tail
    /// of the settled text.
    fn repeated_settled_prefix(&self, fresh: &[TimedWord]) -> usize {
        let settled = &self.committed;
        let longest = fresh.len().min(settled.len());
        (1..=longest)
            .rev()
            .find(|run| {
                let tail = &settled[settled.len() - run..];
                tail.iter()
                    .zip(fresh.iter())
                    .all(|(settled_word, fresh_word)| {
                        agreement_form(settled_word) == agreement_form(fresh_word)
                    })
            })
            .unwrap_or(0)
    }

    fn partial_event(&self) -> TranscriptEvent {
        TranscriptEvent::Partial {
            committed_text: words_to_text(&self.committed),
            provisional_text: words_to_text(&self.provisional),
        }
    }

    fn ensure_active(&self) -> Result<(), StabilizerError> {
        if self.finished {
            Err(StabilizerError::Finished)
        } else {
            Ok(())
        }
    }

    fn validate(&self, hypothesis: &DecodedHypothesis) -> Result<(), StabilizerError> {
        let window = hypothesis.window;
        if window.context.start != window.audio.start
            || window.context.end != window.eligible.start
            || window.eligible.end != window.unstable_tail.start
            || window.unstable_tail.end != window.audio.end
        {
            return Err(StabilizerError::InvalidWindow);
        }
        for (index, word) in hypothesis.words.iter().enumerate() {
            let confidence_ok = word
                .confidence
                .is_none_or(|value| value.is_finite() && (0.0..=1.0).contains(&value));
            if word.span.is_empty()
                || !window.audio.contains(word.span)
                || !confidence_ok
                || (index > 0 && hypothesis.words[index - 1].span.start > word.span.start)
            {
                return Err(StabilizerError::InvalidWord { index });
            }
        }
        Ok(())
    }
}

/// The form of a word used ONLY to decide whether two decodes said the same
/// thing.
///
/// `TimedWord::normalized` trims punctuation from the ENDS, which is enough
/// for "vidéo," against "vidéo" but not for "c'est" against "cest" — and a
/// decoder alternates between those spellings of the same speech several times
/// a second. Every non-alphanumeric character is dropped here, so agreement
/// depends on the sounds rendered, never on how they were punctuated. Nothing
/// displayed is normalized: the settled words keep the spelling they were
/// first committed with.
fn agreement_form(word: &TimedWord) -> String {
    word.text
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Leading words two hypotheses render the same way, ignoring case and
/// punctuation.
fn agreed_prefix_len(left: &[TimedWord], right: &[TimedWord]) -> usize {
    left.iter()
        .zip(right.iter())
        .take_while(|(left, right)| agreement_form(left) == agreement_form(right))
        .count()
}

fn deduplicate_overlapping_words(words: Vec<TimedWord>, config: AlignmentConfig) -> Vec<TimedWord> {
    let mut result: Vec<TimedWord> = Vec::with_capacity(words.len());
    for word in words {
        if let Some(previous) = result.last_mut() {
            let intersection = previous.span.intersection_len(word.span);
            let shorter = previous.span.len().min(word.span.len());
            let overlaps =
                shorter > 0 && intersection as f32 / shorter as f32 >= config.min_overlap_ratio;
            if previous.normalized() == word.normalized() && overlaps {
                if word.confidence.unwrap_or(0.0) > previous.confidence.unwrap_or(0.0) {
                    *previous = word;
                }
                continue;
            }
        }
        result.push(word);
    }
    result
}
