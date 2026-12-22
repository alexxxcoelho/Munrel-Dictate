// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The pure rules behind the phone screens (`ui/mobile/`): how dates, sizes,
//! lengths, languages and previews read, the live waveform, and the detection
//! of a one-word correction in an edited dictation.

/// A RFC 3339 time as the history shows it: « 2026-03-04 09:30 ».
pub fn format_date(rfc3339: &str) -> String {
    rfc3339
        .chars()
        .take(16)
        .collect::<String>()
        .replace('T', " ")
}

/// A model's download size; empty when unknown.
pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let gb = bytes as f64 / 1_000_000_000.0;
    if gb >= 1.0 {
        format!("{:.1} Go", gb)
    } else {
        format!("{} Mo", (bytes as f64 / 1_000_000.0).round() as u64)
    }
}

/// The length of a saved take, « 1:01 »; empty under one second.
pub fn recording_length(duration_ms: u64) -> String {
    if duration_ms < 1000 {
        String::new()
    } else {
        crate::capture::duration_label(duration_ms)
    }
}

/// A 0–100 model score as 1–5 squares; `fallback` without a score.
pub fn score_to_five(raw: Option<u8>, fallback: i32) -> i32 {
    match raw {
        Some(v) => ((v as i32 + 19) / 20).clamp(1, 5),
        None => fallback,
    }
}

/// A comma-separated list of language codes: the codes up to four, else their count.
pub fn format_languages_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let codes: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto")
        .collect();
    if codes.len() > 4 {
        format!("{} langues", codes.len())
    } else if !codes.is_empty() {
        codes.join(", ")
    } else {
        trimmed.to_string()
    }
}

/// The name of a cleanup model's language.
pub fn language_name(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "fr" => "Français".into(),
        "en" => "English".into(),
        "de" => "Deutsch".into(),
        "es" => "Español".into(),
        "it" => "Italiano".into(),
        other => other.to_uppercase(),
    }
}

/// `text` on one line, cut at a word near `max_chars` with « … ».
pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        return prefix;
    }
    if let Some(last_space) = prefix.rfind(' ') {
        if last_space > max_chars / 2 {
            return format!("{}…", prefix[..last_space].trim_end());
        }
    }
    format!("{}…", prefix.trim_end())
}

fn strip_edge_punct(s: &str) -> &str {
    s.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’' && c != '-')
}

/// `(from, to)` when `old_text` → `new_text` replaces one word or short phrase
/// (four words at most), so the screen can offer to apply it more widely.
pub fn detect_single_replacement(old_text: &str, new_text: &str) -> Option<(String, String)> {
    let old_words: Vec<&str> = old_text.split_whitespace().collect();
    let new_words: Vec<&str> = new_text.split_whitespace().collect();
    let mut prefix = 0;
    while prefix < old_words.len()
        && prefix < new_words.len()
        && old_words[prefix] == new_words[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_words.len() - prefix
        && suffix < new_words.len() - prefix
        && old_words[old_words.len() - 1 - suffix] == new_words[new_words.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_span = &old_words[prefix..old_words.len() - suffix];
    let new_span = &new_words[prefix..new_words.len() - suffix];
    if old_span.is_empty() || new_span.is_empty() || old_span.len() > 4 || new_span.len() > 4 {
        return None;
    }
    let from = strip_edge_punct(&old_span.join(" ")).to_owned();
    let to = strip_edge_punct(&new_span.join(" ")).to_owned();
    if from.is_empty() || to.is_empty() || from.eq_ignore_ascii_case(&to) {
        return None;
    }
    Some((from, to))
}

/// Every occurrence of `from`, whatever its case, replaced by `to`.
pub fn replace_all_case_preserving(haystack: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return haystack.to_owned();
    }
    let lower_h = haystack.to_lowercase();
    let lower_f = from.to_lowercase();
    if lower_h.len() != haystack.len() {
        // Fallback for non-1:1 Unicode case folding.
        return haystack.replace(from, to);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(rel) = lower_h[cursor..].find(&lower_f) {
        let start = cursor + rel;
        let end = start + lower_f.len();
        out.push_str(&haystack[cursor..start]);
        out.push_str(to);
        cursor = end;
    }
    out.push_str(&haystack[cursor..]);
    out
}

/// One frame of the live waveform: each bar moves towards a target made of the
/// voice level (`level`, 0–1), a centre-weighted envelope and two travelling
/// waves; `tick` advances by one per frame (about 55 ms).
pub fn step_wave(bars: &mut [f32], level: f32, tick: u32) {
    let t = tick as f32 * 0.24;
    let energy = level.powf(0.62);
    let mid = (bars.len() as f32 - 1.0) * 0.5;
    for (i, bar) in bars.iter_mut().enumerate() {
        let norm = (i as f32 - mid) / mid;
        // Bell-curve envelope: taller in the center, softer at edges.
        let env = (1.0 - 0.62 * norm * norm).max(0.22);
        // Incommensurate travelling waves for organic independent motion.
        let ripple =
            0.54 + 0.28 * (t + i as f32 * 0.68).sin() + 0.18 * (t * 1.67 - i as f32 * 1.13).cos();
        // Subtle breathing idle floor + voice energy.
        let breath = 0.05 + 0.03 * (t * 0.45 + i as f32 * 0.4).sin();
        let target = (breath + energy * env * ripple * 1.35).clamp(0.04, 1.0);
        let alpha = if target > *bar { 0.46 } else { 0.20 };
        *bar += (target - *bar) * alpha;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_sizes_and_lengths() {
        assert_eq!(format_date("2026-03-04T09:30:12+01:00"), "2026-03-04 09:30");
        assert_eq!(format_size(0), "");
        assert_eq!(format_size(512_400_000), "512 Mo");
        assert_eq!(format_size(1_560_000_000), "1.6 Go");
        assert_eq!(recording_length(999), "");
        assert_eq!(recording_length(61_500), "1:01");
    }

    #[test]
    fn scores_fill_one_to_five_squares() {
        assert_eq!(score_to_five(None, 4), 4);
        assert_eq!(score_to_five(Some(0), 4), 1);
        assert_eq!(score_to_five(Some(61), 4), 4);
        assert_eq!(score_to_five(Some(100), 4), 5);
    }

    #[test]
    fn languages_are_listed_or_counted() {
        assert_eq!(format_languages_summary("  "), "");
        assert_eq!(format_languages_summary("auto, fr, en"), "fr, en");
        assert_eq!(format_languages_summary("auto"), "auto");
        assert_eq!(format_languages_summary("fr,en,de,es,it"), "5 langues");
        assert_eq!(language_name(" FR "), "Français");
        assert_eq!(language_name("pt"), "PT");
    }

    #[test]
    fn previews_are_cut_at_a_word() {
        assert_eq!(truncate_preview("un\n  deux", 20), "un deux");
        assert_eq!(truncate_preview("alpha beta gamma", 12), "alpha beta…");
        assert_eq!(truncate_preview("abcdefghij", 4), "abcd…");
    }

    #[test]
    fn a_single_word_correction_is_detected() {
        assert_eq!(
            detect_single_replacement("on voit Dupond demain.", "on voit Dupont demain."),
            Some(("Dupond".into(), "Dupont".into()))
        );
        // Only the case changed, or a word was added: nothing to offer.
        assert_eq!(
            detect_single_replacement("bonjour paul", "bonjour Paul"),
            None
        );
        assert_eq!(detect_single_replacement("bonjour", "bonjour Paul"), None);
        assert_eq!(detect_single_replacement("a b c d e", "f g h i j"), None);
    }

    #[test]
    fn replacement_ignores_case() {
        assert_eq!(
            replace_all_case_preserving("Foo, foo et FOO", "foo", "bar"),
            "bar, bar et bar"
        );
        assert_eq!(replace_all_case_preserving("abc", "", "x"), "abc");
    }

    #[test]
    fn the_wave_rises_with_the_voice_and_stays_in_range() {
        let mut quiet = [0.0_f32; 19];
        let mut loud = [0.0_f32; 19];
        for tick in 1..40 {
            step_wave(&mut quiet, 0.0, tick);
            step_wave(&mut loud, 1.0, tick);
        }
        assert!(loud.iter().all(|v| (0.0..=1.0).contains(v)));
        assert!(loud.iter().sum::<f32>() > quiet.iter().sum::<f32>());
    }
}
