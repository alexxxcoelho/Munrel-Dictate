// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Text helpers for the shared Capture transcript (`CaptureText` global):
//! word bounds, UTF-8-safe slicing/splicing, whole-word replacement, multi-block
//! joining, and clipboard copy.

/// Byte range of the whitespace-delimited word around `at`.
pub fn bounds(s: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(s.len());
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    let start = s[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let end = s[at..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(s.len(), |(i, _)| at + i);
    (start, end)
}

/// Starts of whole-word occurrences of `w` in `s`.
pub fn whole(s: &str, w: &str) -> Vec<usize> {
    if w.is_empty() {
        return vec![];
    }
    s.match_indices(w)
        .map(|(i, _)| i)
        .filter(|&i| {
            let before = s[..i].chars().last().map_or(true, char::is_whitespace);
            let after = s[i + w.len()..]
                .chars()
                .next()
                .map_or(true, |c| c.is_whitespace() || ",.;:!?»".contains(c));
            before && after
        })
        .collect()
}

/// `s` with every whole-word occurrence of `from` replaced by `to`.
pub fn replace_whole(s: &str, from: &str, to: &str) -> String {
    let mut out = s.to_string();
    for i in whole(s, from).into_iter().rev() {
        out.replace_range(i..i + from.len(), to);
    }
    out
}

/// Byte slice `s[start..end]`, clamped to valid UTF-8 boundaries.
pub fn slice(s: &str, start: i32, end: i32) -> &str {
    let a = clamp_boundary(s, start.max(0) as usize);
    let b = clamp_boundary(s, end.max(0) as usize);
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    s.get(a..b).unwrap_or("")
}

/// `s` with `[start..end)` replaced by `with`.
pub fn splice(s: &str, start: i32, end: i32, with: &str) -> String {
    let a = clamp_boundary(s, start.max(0) as usize);
    let b = clamp_boundary(s, end.max(0) as usize);
    match (s.get(..a), s.get(b..)) {
        (Some(l), Some(r)) => format!("{l}{with}{r}"),
        _ => s.to_string(),
    }
}

/// Joins `blocks[from..=to]` (inclusive, clamped) with blank lines.
pub fn join_range<S: AsRef<str>>(blocks: &[S], from: i32, to: i32) -> String {
    if blocks.is_empty() || from < 0 || to < 0 {
        return String::new();
    }
    let last = blocks.len() - 1;
    let a = (from.min(to) as usize).min(last);
    let b = (from.max(to) as usize).min(last);
    blocks[a..=b]
        .iter()
        .map(|s| s.as_ref().trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Writes `text` to the system clipboard (no-op when empty).
#[cfg(feature = "host")]
pub fn copy_text(text: &str) {
    if text.is_empty() {
        return;
    }
    let _ = munrel_live::delivery::copy_text(text);
}

/// Wires the shared `CaptureText` global on a Slint window so word correction,
/// range slicing, cross-block joining, and clipboard copy work identically in
/// every app that embeds the Capture record page.
#[cfg(feature = "host")]
#[macro_export]
macro_rules! install_capture_text {
    ($window:expr; $CaptureText:ty) => {{
        use ::slint::{ComponentHandle as _, Model as _};
        let ct = ($window).global::<$CaptureText>();
        ct.on_word_start(|s, at| $crate::capture_text::bounds(&s, at.max(0) as usize).0 as i32);
        ct.on_word_end(|s, at| $crate::capture_text::bounds(&s, at.max(0) as usize).1 as i32);
        ct.on_slice(|s, a, b| $crate::capture_text::slice(&s, a, b).into());
        ct.on_splice(|s, a, b, w| $crate::capture_text::splice(&s, a, b, &w).into());
        ct.on_count_word(|s, w| $crate::capture_text::whole(&s, &w).len() as i32);
        ct.on_replace_word(|s, from, to| {
            $crate::capture_text::replace_whole(&s, &from, &to).into()
        });
        ct.on_count_all(|blocks, w| {
            blocks
                .iter()
                .map(|b| $crate::capture_text::whole(&b, &w).len() as i32)
                .sum()
        });
        ct.on_replace_all(|blocks, from, to| {
            for i in 0..blocks.row_count() {
                let Some(block) = blocks.row_data(i) else {
                    continue;
                };
                if $crate::capture_text::whole(&block, &from).is_empty() {
                    continue;
                }
                blocks.set_row_data(
                    i,
                    $crate::capture_text::replace_whole(&block, &from, &to).into(),
                );
            }
        });
        ct.on_join_range(|blocks, from, to| {
            let items: Vec<String> = blocks.iter().map(|b| b.to_string()).collect();
            $crate::capture_text::join_range(&items, from, to).into()
        });
        ct.on_copy_text(|text| $crate::capture_text::copy_text(&text));
    }};
}

fn clamp_boundary(s: &str, at: usize) -> usize {
    let mut i = at.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_bounds_and_whole_words() {
        let s = "la maquette, la maquettes";
        assert_eq!(bounds(s, 5), (3, 12));
        assert_eq!(whole(s, "maquette"), vec![3]);
    }

    #[test]
    fn joins_selected_blocks() {
        let blocks = ["Premier paragraphe.", "Deuxième paragraphe.", "Troisième."];
        assert_eq!(
            join_range(&blocks, 2, 0),
            "Premier paragraphe.\n\nDeuxième paragraphe.\n\nTroisième."
        );
        assert_eq!(join_range(&blocks, 1, 1), "Deuxième paragraphe.");
    }
}
