// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Shape-based Whisper artifact cleanup.
//!
//! Word filters and word replacements are not part of this module: hosts plug
//! them in through [`crate::PostProcess::text_filter`].
//!
//! These rules are word-agnostic: they target the *shapes* Whisper produces when
//! it decodes silence or loops on a token (ellipsis floods, repeated words,
//! pronoun stutters). Dictionary-based cleanup stays a host hook.

use regex::{Captures, Regex};
use std::sync::LazyLock;

// Compiled once — `clean_whisper_artifacts` runs on every streamed segment.
static ELLIPSIS_FLOOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:\.\s*){4,}").unwrap());
static ELLIPSIS_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\.\.\.\s+){2,}\.\.\.").unwrap());
static ELLIPSIS_TRAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\.\.\.\s+){2,}").unwrap());
static MERCI_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\s+[Mm]erci\.){2,}\s*$").unwrap());
static PRONOUN_STUTTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|\s)(i|you)(?:\s+(?:i|you))+\.?\s*$").unwrap());
static WORD_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:\w+)(?:\s+\w+)+\b").unwrap());
static PUNCTUATED_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\b\w+\.\s*){3,}").unwrap());
static FIRST_WORD_DOT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(\w+)\.\s*").unwrap());
static OK_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+[Oo][Kk]\.?\s*$").unwrap());

/// Clean Whisper hallucination artifacts from transcription text.
///
/// Applied before the host's word filter. Handles the patterns Whisper
/// produces on silence and on repetition loops: ellipsis floods, repeated
/// words, and isolated hallucinated words in silence regions.
pub fn clean_whisper_artifacts(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    let mut result = text.to_string();

    // 1. Collapse sequences of 4+ dots (with optional spaces) into a single "..."
    //    Matches: ".... ", ". . . . .", "......" etc.
    result = ELLIPSIS_FLOOD.replace_all(&result, "...").to_string();

    // 2. Collapse repeated "... " sequences (2+) into a single "..."
    //    Matches: "... ... ... " → "..."
    result = ELLIPSIS_RUN.replace_all(&result, "...").to_string();
    // Also handle trailing: "... ... " without final "..."
    result = ELLIPSIS_TRAIL.replace_all(&result, "... ").to_string();

    // NOTE: ordering matters. Trailing-tail removal (steps 5 & 7) runs BEFORE the
    // collapse steps (3 & 4) so a repeated tail like "Merci. Merci. Merci." or
    // "I I I" is *removed* rather than first collapsed to a single survivor.
    // The `regex` crate has no backreferences, so repeated-token detection is
    // done in closures rather than with `\1`.

    // 5. Remove repeated "Merci." at end of text (2+ repetitions)
    //    "...quelque chose Merci. Merci. Merci." → "...quelque chose"
    result = MERCI_TAIL.replace(&result, "").to_string();

    // 7. Strip pronoun stutters near silence ("I I I.", "you you you").
    //    Matches the *end* of the text only, so mid-sentence intentional repeats
    //    survive. Only strips when the SAME pronoun repeats 3+ times.
    result = PRONOUN_STUTTER
        .replace(&result, |caps: &Captures| {
            let toks: Vec<String> = caps[0]
                .trim()
                .trim_end_matches('.')
                .split_whitespace()
                .map(|s| s.to_lowercase())
                .collect();
            if toks.len() >= 3 && toks.iter().all(|t| t == &toks[0]) {
                String::new()
            } else {
                caps[0].to_string()
            }
        })
        .to_string();

    // 3. Remove repetition loops: same word repeated 3+ times consecutively
    //    Matches: "merci merci merci merci" → "merci"; "1 1 1 1 1" → "1"
    result = WORD_RUN
        .replace_all(&result, |caps: &Captures| {
            let words: Vec<&str> = caps[0].split_whitespace().collect();
            let mut out: Vec<&str> = Vec::with_capacity(words.len());
            let mut i = 0;
            while i < words.len() {
                let w = words[i];
                let mut j = i + 1;
                while j < words.len() && words[j] == w {
                    j += 1;
                }
                if j - i >= 3 {
                    out.push(w);
                } else {
                    out.extend(&words[i..j]);
                }
                i = j;
            }
            out.join(" ")
        })
        .to_string();

    // 4. Remove repetition loops with punctuation: "Oh. Oh. Oh. Oh." → "Oh."
    //    Matches: "Merci. Merci. Merci." → "Merci."
    result = PUNCTUATED_RUN
        .replace_all(&result, |caps: &Captures| {
            match FIRST_WORD_DOT.find(&caps[0]) {
                Some(m) => m.as_str().trim().to_string(),
                None => caps[0].to_string(),
            }
        })
        .to_string();

    // 6. Remove isolated "Ok" / "ok" / "OK" at end of text (no following content)
    result = OK_TAIL.replace(&result, "").to_string();

    // 8. Normalize whitespace and check if anything meaningful survived.
    let normalized = result.split_whitespace().collect::<Vec<_>>().join(" ");

    // 9. If the result is only punctuation / whitespace (Whisper silence artifact
    //    like "...", ".", "-"), return empty so downstream pipelines skip the segment.
    if normalized
        .chars()
        .all(|c| c.is_whitespace() || c.is_ascii_punctuation())
    {
        return String::new();
    }

    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_artifacts_ellipsis_flood_dropped() {
        // After collapsing the flood, the result is bare punctuation —
        // step 9 drops it entirely as a silence hallucination.
        assert_eq!(clean_whisper_artifacts("... ... ... ..."), "");
        assert_eq!(clean_whisper_artifacts("......"), "");
        assert_eq!(clean_whisper_artifacts(". . . . . ."), "");
    }

    #[test]
    fn test_artifacts_preserves_single_ellipsis() {
        assert_eq!(
            clean_whisper_artifacts("Je pense que... oui"),
            "Je pense que... oui"
        );
    }

    #[test]
    fn test_artifacts_word_repetition_loop() {
        assert_eq!(clean_whisper_artifacts("merci merci merci merci"), "merci");
        assert_eq!(clean_whisper_artifacts("1 1 1 1 1"), "1");
    }

    #[test]
    fn test_artifacts_punctuated_repetition_loop() {
        assert_eq!(clean_whisper_artifacts("Oh. Oh. Oh. Oh."), "Oh.");
    }

    #[test]
    fn test_artifacts_trailing_merci_repeated() {
        assert_eq!(
            clean_whisper_artifacts("Bonjour Merci. Merci. Merci."),
            "Bonjour"
        );
    }

    #[test]
    fn test_artifacts_single_merci_preserved() {
        // A single trailing "Merci." should NOT be removed (could be real)
        assert_eq!(
            clean_whisper_artifacts("Au revoir et merci."),
            "Au revoir et merci."
        );
    }

    #[test]
    fn test_artifacts_isolated_ok_end() {
        assert_eq!(clean_whisper_artifacts("Quelque chose ok"), "Quelque chose");
        assert_eq!(
            clean_whisper_artifacts("Quelque chose Ok."),
            "Quelque chose"
        );
    }

    #[test]
    fn test_artifacts_ok_with_content_preserved() {
        // "Ok" followed by content should be preserved
        assert_eq!(clean_whisper_artifacts("Ok je commence"), "Ok je commence");
    }

    #[test]
    fn test_artifacts_empty_input() {
        assert_eq!(clean_whisper_artifacts(""), "");
    }

    #[test]
    fn test_artifacts_normal_text_unchanged() {
        let text = "Bonjour, comment allez-vous aujourd'hui?";
        assert_eq!(clean_whisper_artifacts(text), text);
    }

    #[test]
    fn test_artifacts_punctuation_only_dropped() {
        assert_eq!(clean_whisper_artifacts("..."), "");
        assert_eq!(clean_whisper_artifacts(". ."), "");
        assert_eq!(clean_whisper_artifacts(" - "), "");
        assert_eq!(clean_whisper_artifacts(",,,"), "");
    }

    #[test]
    fn test_artifacts_pronoun_stutter_end() {
        assert_eq!(clean_whisper_artifacts("Hello I I I."), "Hello");
        assert_eq!(clean_whisper_artifacts("I I I"), "");
        assert_eq!(clean_whisper_artifacts("we said you you you"), "we said");
    }

    #[test]
    fn test_artifacts_single_i_preserved() {
        assert_eq!(clean_whisper_artifacts("I think so."), "I think so.");
    }
}
