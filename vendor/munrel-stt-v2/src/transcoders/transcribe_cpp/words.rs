// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Pure mapping helpers for `transcribe_cpp` results — the load-bearing part.
//!
//! Kept free functions (no runtime state) so they are unit-testable without a GGUF.

use transcribe_cpp::{TimestampKind, Token, Word};

use crate::{DecodeWindow, SampleIndex, TimedWord, SAMPLE_RATE_HZ};

/// Whether the run produced alignment worth trusting.
///
/// Both halves matter: `Auto` resolves per family, so the returned kind is the
/// only statement of what was actually populated, and a Word-kind run can
/// still come back with no rows (silence).
pub(super) fn word_rows_are_usable(kind: TimestampKind, rows: &[Word]) -> bool {
    matches!(kind, TimestampKind::Word | TimestampKind::Token) && !rows.is_empty()
}

/// The language hint for one run.
///
/// `None` means autodetect. Note this is the OPPOSITE convention from
/// whisper.cpp, where a null language pushes the caller toward
/// `detect_language` (which detects and returns without transcribing) and the
/// literal string "auto" is what detects while transcribing. transcribe.cpp
/// takes `None` for LID, so "auto" must be translated, not forwarded.
pub(super) fn run_language(configured: Option<&str>) -> Option<String> {
    configured
        .map(str::trim)
        .filter(|language| !language.is_empty() && !language.eq_ignore_ascii_case("auto"))
        .map(|language| language.to_ascii_lowercase())
}

/// The language hint for a family whose lookup is CASE-SENSITIVE.
///
/// `arch/parakeet/model.cpp::resolve_prompt_id` compares the hint with `==`
/// against the GGUF's locale dictionary, which carries mixed-case BCP-47
/// codes ("fr-FR", "en-US") beside their lowercase aliases ("fr", "en").
/// Lowercasing "fr-FR" yields "fr-fr", misses, and fails the run with
/// UNSUPPORTED_LANGUAGE — so this trims and maps "auto"/"" to `None`
/// (the dictionary's auto slot) and otherwise forwards the string verbatim.
pub(super) fn run_language_exact(configured: Option<&str>) -> Option<String> {
    configured
        .map(str::trim)
        .filter(|language| !language.is_empty() && !language.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
}

fn ms_to_samples(milliseconds: i64) -> SampleIndex {
    if milliseconds <= 0 {
        0
    } else {
        (milliseconds as SampleIndex).saturating_mul(SAMPLE_RATE_HZ as SampleIndex) / 1_000
    }
}

/// Word rows to absolute-sample `TimedWord`s, in decoder order.
///
/// Three invariants are enforced here, and each of them is enforced because
/// `Stabilizer::validate` REJECTS THE WHOLE HYPOTHESIS otherwise — an entire
/// decode lost, not one word:
///   1. every span lies inside `window.audio` (clamped);
///   2. no span is empty (a zero-length row is widened by one sample);
///   3. starts never move backwards (a regressing row is pinned to its
///      predecessor's start).
///
/// Rows are never reordered: the decoder's sequence is the lexical truth and
/// timestamps are alignment hints, the same rule the whisper path applies.
pub(super) fn map_word_rows(
    rows: &[Word],
    tokens: &[Token],
    window: DecodeWindow,
) -> Vec<TimedWord> {
    let window_len = window.audio.len();
    if window_len == 0 {
        return Vec::new();
    }
    let mut words = Vec::with_capacity(rows.len());
    let mut floor: SampleIndex = 0;
    for row in rows {
        let text = row.text.trim();
        if text.is_empty() {
            continue;
        }
        let start = ms_to_samples(row.t0_ms).max(floor).min(window_len - 1);
        let end = ms_to_samples(row.t1_ms).max(start + 1).min(window_len);
        floor = start;
        let mut word = TimedWord::new(
            text,
            window.audio.start.saturating_add(start),
            window.audio.start.saturating_add(end),
        );
        word.confidence = row_confidence(row, tokens);
        words.push(word);
    }
    words
}

/// Mean token confidence over a word's token range, when the family produced
/// token rows at all. `p` is NaN when it produced none, and the stabilizer
/// rejects a non-finite or out-of-range confidence, so anything unusable
/// becomes `None` rather than a value.
fn row_confidence(row: &Word, tokens: &[Token]) -> Option<f32> {
    if row.first_token < 0 || row.n_tokens <= 0 {
        return None;
    }
    let start = row.first_token as usize;
    let end = start
        .saturating_add(row.n_tokens as usize)
        .min(tokens.len());
    let slice = tokens.get(start..end)?;
    let usable = slice
        .iter()
        .filter(|token| token.p.is_finite() && (0.0..=1.0).contains(&token.p))
        .map(|token| token.p)
        .collect::<Vec<_>>();
    (!usable.is_empty()).then(|| usable.iter().sum::<f32>() / usable.len() as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SampleSpan;

    #[test]
    fn word_rows_become_absolute_sample_spans_inside_the_window() {
        let window = DecodeWindow {
            audio: SampleSpan::new(32_000, 48_000),
            context: SampleSpan::new(32_000, 32_000),
            eligible: SampleSpan::new(32_000, 48_000),
            unstable_tail: SampleSpan::new(48_000, 48_000),
        };
        let rows = vec![
            Word {
                t0_ms: 100,
                t1_ms: 300,
                text: "hello".to_owned(),
                ..Default::default()
            },
            Word {
                t0_ms: 900,
                t1_ms: 1_100,
                text: "late".to_owned(),
                ..Default::default()
            },
        ];
        let words = map_word_rows(&rows, &[], window);
        assert_eq!(words[0].span, SampleSpan::new(33_600, 36_800));
        // t1_ms=1100 -> 17_600 samples local, past the 16_000-sample window, so
        // it clamps to the window end (48_000 absolute).
        assert_eq!(words[1].span.end, 48_000);
    }

    #[test]
    fn a_regressing_word_row_never_settles_a_backwards_span() {
        let window = DecodeWindow {
            audio: SampleSpan::new(0, 160_000),
            context: SampleSpan::new(0, 0),
            eligible: SampleSpan::new(0, 160_000),
            unstable_tail: SampleSpan::new(160_000, 160_000),
        };
        let rows = vec![
            Word {
                t0_ms: 500,
                t1_ms: 600,
                text: "one".to_owned(),
                ..Default::default()
            },
            Word {
                t0_ms: 800,
                t1_ms: 900,
                text: "two".to_owned(),
                ..Default::default()
            },
            Word {
                t0_ms: 200,
                t1_ms: 400,
                text: "three".to_owned(),
                ..Default::default()
            },
        ];
        let words = map_word_rows(&rows, &[], window);
        assert!(words
            .windows(2)
            .all(|pair| pair[0].span.start <= pair[1].span.start));
        assert_eq!(crate::words_to_text(&words), "one two three");
    }

    #[test]
    fn a_zero_length_word_row_still_reaches_the_stabilizer() {
        let window = DecodeWindow {
            audio: SampleSpan::new(0, 160_000),
            context: SampleSpan::new(0, 0),
            eligible: SampleSpan::new(0, 160_000),
            unstable_tail: SampleSpan::new(160_000, 160_000),
        };
        let rows = vec![Word {
            t0_ms: 500,
            t1_ms: 500,
            text: "blip".to_owned(),
            ..Default::default()
        }];
        let words = map_word_rows(&rows, &[], window);
        assert!(!words[0].span.is_empty());
    }

    #[test]
    fn a_word_row_at_the_very_end_of_the_window_stays_inside_it() {
        let window = DecodeWindow {
            audio: SampleSpan::new(0, 16_000),
            context: SampleSpan::new(0, 0),
            eligible: SampleSpan::new(0, 16_000),
            unstable_tail: SampleSpan::new(16_000, 16_000),
        };
        let rows = vec![Word {
            t0_ms: 5_000,
            t1_ms: 6_000,
            text: "past".to_owned(),
            ..Default::default()
        }];
        let words = map_word_rows(&rows, &[], window);
        assert!(window.audio.contains(words[0].span));
    }

    #[test]
    fn an_unset_language_is_sent_as_autodetect_rather_than_the_string_auto() {
        assert_eq!(run_language(None), None);
        assert_eq!(run_language(Some("")), None);
        assert_eq!(run_language(Some("  ")), None);
        assert_eq!(run_language(Some("auto")), None);
        assert_eq!(run_language(Some("AUTO")), None);
        assert_eq!(run_language(Some(" FR ")), Some("fr".to_owned()));
    }

    #[test]
    fn run_language_exact_trims_and_preserves_case() {
        assert_eq!(
            run_language_exact(Some(" fr-FR ")),
            Some("fr-FR".to_owned())
        );
        assert_eq!(run_language_exact(Some("AUTO")), None);
        assert_eq!(run_language_exact(None), None);
        assert_eq!(run_language_exact(Some("")), None);
    }

    #[test]
    fn nan_token_confidence_never_reaches_a_word() {
        let row = Word {
            first_token: 0,
            n_tokens: 2,
            ..Default::default()
        };
        let nan_tokens = vec![
            Token {
                p: f32::NAN,
                ..Default::default()
            },
            Token {
                p: f32::NAN,
                ..Default::default()
            },
        ];
        assert_eq!(row_confidence(&row, &nan_tokens), None);

        let real_tokens = vec![
            Token {
                p: 0.8,
                ..Default::default()
            },
            Token {
                p: 0.6,
                ..Default::default()
            },
        ];
        let confidence = row_confidence(&row, &real_tokens).expect("usable confidence");
        assert!((confidence - 0.7).abs() < f32::EPSILON * 4.0);
    }

    #[test]
    fn only_a_word_or_finer_run_with_rows_is_treated_as_timed() {
        let row = Word::default();
        assert!(!word_rows_are_usable(
            TimestampKind::Segment,
            &[row.clone()]
        ));
        assert!(!word_rows_are_usable(TimestampKind::Word, &[]));
        assert!(word_rows_are_usable(TimestampKind::Word, &[row.clone()]));
        assert!(word_rows_are_usable(TimestampKind::Token, &[row]));
    }
}
