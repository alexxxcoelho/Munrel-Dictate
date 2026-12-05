// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Pure text rules of the record page: titles, diarized turns, paragraphs,
//! the words a version shows ↔ their offsets in the stored text (content
//! word spans).

/// One turn of a diarized transcript (`[mm:ss] [Speaker N]: text`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedTurn {
    pub start_ms: u64,
    pub speaker: String,
    pub text: String,
}

fn skip_ws(s: &str) -> usize {
    s.len() - s.trim_start().len()
}

/// `[mm:ss]` / `[h:mm:ss]` then spaces: (ms, bytes consumed).
fn clock(line: &str) -> Option<(u64, usize)> {
    let rest = line.strip_prefix('[')?;
    let end = rest.find(']')?;
    let parts: Vec<&str> = rest[..end].split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let max = [3usize, 2, 2];
    let mut values = Vec::with_capacity(3);
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > max[i] || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        values.push(part.parse::<u64>().ok()?);
    }
    let ms = if values.len() == 2 {
        (values[0] * 60 + values[1]) * 1000
    } else {
        (values[0] * 3600 + values[1] * 60 + values[2]) * 1000
    };
    let used = 1 + end + 1;
    Some((ms, used + skip_ws(&line[used..])))
}

/// `[Name]` then an optional `:`: (name, bytes).
fn bracketed(rest: &str, max_chars: Option<usize>) -> Option<(String, usize)> {
    let inner = rest.strip_prefix('[')?;
    let end = inner.find(']')?;
    let name = &inner[..end];
    if name.is_empty() || max_chars.is_some_and(|m| name.chars().count() > m) {
        return None;
    }
    let mut used = 1 + end + 1;
    used += skip_ws(&rest[used..]);
    if rest[used..].starts_with(':') {
        used += 1;
        used += skip_ws(&rest[used..]);
    }
    Some((name.trim().to_string(), used))
}

/// `Name:` (1..60 chars, no brackets) then spaces;
/// `need_space` = the title variant (`:\s+`).
fn named(rest: &str, need_space: bool) -> Option<(String, usize)> {
    let colon = rest.find(':')?;
    let name = &rest[..colon];
    let count = name.chars().count();
    if count == 0 || count > 60 || name.contains(['[', ']']) {
        return None;
    }
    let after = &rest[colon + 1..];
    let ws = skip_ws(after);
    if need_space && ws == 0 {
        return None;
    }
    Some((name.trim().to_string(), colon + 1 + ws))
}

/// « Speaker 1: », « Intervenant 2 : »…: bytes consumed.
fn generic_speaker(rest: &str) -> Option<usize> {
    const WORDS: [&str; 10] = [
        "speaker",
        "intervenant",
        "locuteur",
        "participant",
        "sprecher",
        "teilnehmer",
        "orador",
        "interlocutore",
        "interlocutor",
        "partecipante",
    ];
    let word = WORDS.iter().find(|w| {
        rest.get(..w.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(w))
    })?;
    let mut used = word.len();
    used += skip_ws(&rest[used..]);
    used += rest[used..].bytes().take_while(u8::is_ascii_digit).count();
    used += skip_ws(&rest[used..]);
    if !rest[used..].starts_with(':') {
        return None;
    }
    used += 1;
    Some(used + skip_ws(&rest[used..]))
}

/// A trimmed line that opens a turn: the turn and its prefix length.
fn open_turn(line: &str) -> Option<(TimedTurn, usize)> {
    let (start_ms, used) = clock(line)?;
    let rest = &line[used..];
    let (speaker, who) = bracketed(rest, None).or_else(|| named(rest, false))?;
    if speaker.is_empty() {
        return None;
    }
    let prefix = used + who;
    Some((
        TimedTurn {
            start_ms,
            speaker,
            text: line[prefix..].trim().to_string(),
        },
        prefix,
    ))
}

/// Bytes of the `[mm:ss] [Speaker N]: ` prefix that opens a turn on this
/// (untrimmed) line, 0 for a continuation line.
pub fn turn_prefix_len(line: &str) -> usize {
    let lead = skip_ws(line);
    let trimmed = line[lead..].trim_end();
    open_turn(trimmed).map_or(0, |(_, prefix)| lead + prefix)
}

/// Turns of a diarized transcript; empty when the text does not open with
/// a timed turn (a plain dictation).
pub fn parse_timed_turns(text: &str) -> Vec<TimedTurn> {
    let mut turns: Vec<TimedTurn> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((turn, _)) = open_turn(trimmed) {
            turns.push(turn);
            continue;
        }
        let Some(previous) = turns.last_mut() else {
            return Vec::new();
        };
        if previous.text.is_empty() {
            previous.text = trimmed.to_string();
        } else {
            previous.text = format!("{} {trimmed}", previous.text);
        }
    }
    turns
}

/// The line without its leading clock and speaker label.
pub fn strip_turn_prefix(line: &str) -> &str {
    let rest = line.trim();
    if let Some((_, used)) = clock(rest) {
        let rest = &rest[used..];
        let who = bracketed(rest, Some(60))
            .map(|(_, n)| n)
            .or_else(|| generic_speaker(rest))
            .or_else(|| named(rest, true).map(|(_, n)| n));
        return rest[who.unwrap_or(0)..].trim();
    }
    match generic_speaker(rest) {
        Some(n) => rest[n..].trim(),
        None => rest,
    }
}

/// Cuts at a word when one is close enough to the limit.
pub fn cut_at_word(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let window: String = text.chars().take(max).collect();
    let space = window
        .char_indices()
        .filter(|(_, c)| *c == ' ')
        .map(|(i, _)| i)
        .next_back();
    let space_chars = space.map(|i| window[..i].chars().count());
    let cut = match (space, space_chars) {
        (Some(i), Some(chars)) if chars >= max / 2 => &window[..i],
        _ => window.as_str(),
    };
    let cut = cut.trim_end_matches(|c: char| c.is_whitespace() || ",;:.-–".contains(c));
    format!("{cut}…")
}

/// The title a capture's text suggests (48 chars): its first line with
/// words, its Markdown marks dropped (a preset's « ## Objective » never
/// becomes « ## Objective »; a rule line is skipped).
pub fn title_from_text(text: &str) -> Option<String> {
    text.split('\n')
        .map(|line| strip_markdown_marks(strip_turn_prefix(line)))
        .find(|line| line.chars().any(char::is_alphanumeric))
        .map(|line| cut_at_word(&line, 48))
}

/// One line without its Markdown marks: the heading `#`s, a quote `>`, a
/// list marker (`-`, `*`, `+`, `1.`, `1)`), emphasis and code marks.
pub fn strip_markdown_marks(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let before = rest;
        rest = rest
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start();
        for marker in ["- ", "* ", "+ ", "• "] {
            if let Some(r) = rest.strip_prefix(marker) {
                rest = r.trim_start();
            }
        }
        if let Some(at) = rest.find(['.', ')']) {
            if at > 0
                && at <= 3
                && rest[..at].chars().all(|c| c.is_ascii_digit())
                && rest[at + 1..].starts_with(' ')
            {
                rest = rest[at + 1..].trim_start();
            }
        }
        if rest == before {
            break;
        }
    }
    rest.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim()
        .to_string()
}

/// Non-empty trimmed lines.
pub fn paragraphs(text: &str) -> Vec<String> {
    text.split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Byte ranges of the words a version shows, in reading order; a diarized
/// text skips each line's turn prefix.
pub fn content_word_spans(text: &str, timed: bool) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in text.split('\n') {
        let from = if timed { turn_prefix_len(line) } else { 0 };
        let mut start: Option<usize> = None;
        for (i, c) in line[from..].char_indices() {
            let at = from + i;
            if c.is_whitespace() {
                if let Some(s) = start.take() {
                    spans.push((offset + s, offset + at));
                }
            } else if start.is_none() {
                start = Some(at);
            }
        }
        if let Some(s) = start {
            spans.push((offset + s, offset + line.len()));
        }
        offset += line.len() + 1;
    }
    spans
}

/// « Speaker 2 » → « Intervenant 2 ».
fn own_name(speaker: &str) -> String {
    let lower = speaker.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("speaker") {
        let digits = rest.trim_start();
        if rest.len() > digits.len()
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return placeholder(digits.parse().unwrap_or(0));
        }
    }
    speaker.to_string()
}

pub fn placeholder(n: usize) -> String {
    format!("Intervenant {n}")
}

/// The Meeting speaker who talks most in a window, else the closest
/// segment. Segments: (speaker id, start ms, end ms).
fn attribute_window(start: u64, end: u64, segments: &[(String, u64, u64)]) -> Option<String> {
    let mut totals: Vec<(String, u64)> = Vec::new();
    for (id, s, e) in segments {
        let overlap = end.min(*e) as i64 - start.max(*s) as i64;
        if overlap <= 0 {
            continue;
        }
        match totals.iter_mut().find(|(t, _)| t == id) {
            Some((_, total)) => *total += overlap as u64,
            None => totals.push((id.clone(), overlap as u64)),
        }
    }
    let mut best: Option<&(String, u64)> = None;
    for t in &totals {
        if best.is_none_or(|b| t.1 > b.1) {
            best = Some(t);
        }
    }
    if let Some((id, _)) = best {
        return Some(id.clone());
    }
    segments
        .iter()
        .min_by_key(|(_, s, e)| {
            if start < *s {
                s - start
            } else {
                start.saturating_sub(*e)
            }
        })
        .map(|(id, _, _)| id.clone())
}

/// Display names of the turns: with the Meeting's speakers
/// (id, label) and segments, each turn goes to who talks most in its window;
/// consecutive turns of one person merge, empty turns drop.
pub fn name_turns(
    turns: &[TimedTurn],
    speakers: &[(String, Option<String>)],
    segments: &[(String, u64, u64)],
    duration_ms: u64,
) -> Vec<TimedTurn> {
    let by_meeting = !speakers.is_empty() && !segments.is_empty();
    let mut named: Vec<TimedTurn> = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if turn.text.is_empty() {
            continue;
        }
        let mut speaker = own_name(&turn.speaker);
        if by_meeting {
            let end = turns
                .get(index + 1)
                .map_or(duration_ms.max(turn.start_ms + 1000), |next| next.start_ms)
                .max(turn.start_ms + 1);
            if let Some(id) = attribute_window(turn.start_ms, end, segments) {
                if let Some(pos) = speakers.iter().position(|(sid, _)| *sid == id) {
                    let label = speakers[pos].1.as_deref().unwrap_or("").trim();
                    speaker = if label.is_empty() {
                        placeholder(pos + 1)
                    } else {
                        label.to_string()
                    };
                }
            }
        }
        if let Some(previous) = named.last_mut() {
            if previous.speaker == speaker {
                previous.text = format!("{} {}", previous.text, turn.text);
                continue;
            }
        }
        named.push(TimedTurn {
            start_ms: turn.start_ms,
            speaker,
            text: turn.text.clone(),
        });
    }
    named
}

/// Speaking share per voice, in first-appearance order: (name, %, slot 1..4).
pub fn speaker_shares(turns: &[TimedTurn], duration_ms: u64) -> Vec<(String, u32, u32)> {
    let mut totals: Vec<(String, u64)> = Vec::new();
    for (i, turn) in turns.iter().enumerate() {
        let end = turns.get(i + 1).map_or(duration_ms, |n| n.start_ms);
        let span = end.saturating_sub(turn.start_ms);
        match totals.iter_mut().find(|(n, _)| *n == turn.speaker) {
            Some((_, t)) => *t += span,
            None => totals.push((turn.speaker.clone(), span)),
        }
    }
    let sum: u64 = totals.iter().map(|(_, t)| t).sum();
    let count = totals.len().max(1) as u64;
    totals
        .into_iter()
        .enumerate()
        .map(|(i, (name, t))| {
            let pct = (t * 100 + sum / 2)
                .checked_div(sum)
                .unwrap_or_else(|| 100 / count);
            (name, pct as u32, (i % 4) as u32 + 1)
        })
        .collect()
}

/// `mm:ss`, `h:mm:ss` from one hour.
pub fn clock_label(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// `m:ss`.
pub fn duration_label(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

pub fn word_count(text: &str) -> u32 {
    text.split_whitespace().count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_and_prefixes() {
        let text = "[00:00] [Speaker 1]: Bonjour à tous\n suite\n[00:30] Claire: D’accord";
        let turns = parse_timed_turns(text);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "Bonjour à tous suite");
        assert_eq!(turns[1].start_ms, 30_000);
        assert_eq!(turn_prefix_len("[00:00] [Speaker 1]: Bonjour"), 21);
        assert!(parse_timed_turns("Une dictée.\n[00:01] A: b").is_empty());
        let named = name_turns(&turns, &[], &[], 60_000);
        assert_eq!(named[0].speaker, "Intervenant 1");
    }

    #[test]
    fn titles() {
        assert_eq!(
            title_from_text("[00:00] [Speaker 1]: Ok go").as_deref(),
            Some("Ok go")
        );
        assert_eq!(
            title_from_text("Intervenant 2 : salut").as_deref(),
            Some("salut")
        );
        assert_eq!(
            title_from_text("## Objective\n\n- Ship").as_deref(),
            Some("Objective")
        );
        assert_eq!(
            title_from_text("---\n- **Livrer** la v2").as_deref(),
            Some("Livrer la v2")
        );
        assert_eq!(
            title_from_text("1. Appeler Sam").as_deref(),
            Some("Appeler Sam")
        );
        let long = "Réponse à Julien : merci pour la revue des composants, les en-têtes";
        assert_eq!(
            title_from_text(long).as_deref(),
            Some("Réponse à Julien : merci pour la revue des…")
        );
    }

    #[test]
    fn spans_skip_turn_prefixes() {
        let text = "[00:00] [Speaker 1]: a b\n[00:05] [Speaker 2]: c";
        let words: Vec<&str> = content_word_spans(text, true)
            .iter()
            .map(|&(s, e)| &text[s..e])
            .collect();
        assert_eq!(words, ["a", "b", "c"]);
    }

    #[test]
    fn shares_sum_to_about_100() {
        let turns = vec![
            TimedTurn {
                start_ms: 0,
                speaker: "A".into(),
                text: "x".into(),
            },
            TimedTurn {
                start_ms: 30_000,
                speaker: "B".into(),
                text: "y".into(),
            },
        ];
        let shares = speaker_shares(&turns, 60_000);
        assert_eq!(shares, vec![("A".into(), 50, 1), ("B".into(), 50, 2)]);
    }
}
