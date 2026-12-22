// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The record page of the capture space (`ui/spaces/capture/record.slint`):
//! how a history record becomes the page's `CaptureRecord`. The Slint types
//! are generated in each app, so the conversion is the macro
//! [`capture_record!`](crate::capture_record), over the history crate's
//! `Record` (the app depends on `munrel-history`); the choices it makes are
//! the pure functions below.

/// The version the page opens on: « Actuel » (the text as it was delivered),
/// else the last version that is not an archived transcript, else the
/// Original.
pub fn latest_version<S: AsRef<str>>(ids: &[S]) -> usize {
    ids.iter()
        .position(|id| id.as_ref() == "current")
        .or_else(|| {
            ids.iter()
                .rposition(|id| !id.as_ref().starts_with("archive-"))
        })
        .unwrap_or(0)
}

/// A version the page may rerun or delete (a preset / workflow step).
pub fn is_step(id: &str) -> bool {
    id.starts_with("step-")
}

/// `61_500` ms → « 1:01 ».
pub fn duration_label(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

/// A measured delay: « 450 ms » under a second, else « 1.2 s ».
pub fn took_label(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

/// A version's meta line with how long its step took: « Preset · 02:18 · 1.4 s ».
pub fn version_meta(meta: &str, took_ms: Option<u64>) -> String {
    match (meta.trim(), took_ms) {
        (_, None) => meta.to_owned(),
        ("", Some(ms)) => took_label(ms),
        (meta, Some(ms)) => format!("{meta} · {}", took_label(ms)),
    }
}

/// One processing step of a take, as the timings read it.
pub struct StepTime<'a> {
    /// The version id (`step-N` for a Scribe / preset step).
    pub id: &'a str,
    pub label: &'a str,
    pub meta: &'a str,
    pub ms: Option<u64>,
}

/// The record's timings after its meta facts, one per real stage:
/// `transcribed(took)` is Stop → the decoder's text, `scribe(took)` the Scribe
/// pass (only when it ran), `applied(name, took)` each preset or workflow
/// step (only when one ran). The paste is not timed: nobody waits on it.
pub fn timing_facts(
    transcription_ms: Option<u64>,
    steps: &[StepTime],
    transcribed: impl Fn(&str) -> String,
    scribe: impl Fn(&str) -> String,
    applied: impl Fn(&str, &str) -> String,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ms) = transcription_ms.filter(|ms| *ms > 0) {
        out.push(transcribed(&took_label(ms)));
    }
    for step in steps
        .iter()
        .filter(|s| is_step(s.id) && !s.meta.starts_with("Re-transcription"))
    {
        let Some(ms) = step.ms.filter(|ms| *ms > 0) else {
            continue;
        };
        out.push(if step.label == "Scribe" {
            scribe(&took_label(ms))
        } else {
            applied(step.label, &took_label(ms))
        });
    }
    out
}

/// Seconds the player counts (rounded up).
pub fn seconds(ms: u64) -> i32 {
    i32::try_from(ms.div_ceil(1000)).unwrap_or(i32::MAX)
}

/// The Markdown markup a generated version is drawn with (Slint
/// `StyledText`), or `None` to draw it as plain prose. Only a preset /
/// workflow output (`kind` "preset") that is written in Markdown (a heading,
/// a list, a quote, bold, a code fence): its marks are drawn, never shown.
pub fn version_markdown(kind: &str, text: &str) -> Option<String> {
    (kind == "preset" && looks_like_markdown(text)).then(|| styled_markdown(text))
}

/// A line-level Markdown construct (`# `, `- `, `* `, `+ `, `1. `, `> `,
/// a fence) or bold (`**…**`) somewhere in `text`.
pub fn looks_like_markdown(text: &str) -> bool {
    text.contains("**")
        || text.lines().map(str::trim_start).any(|l| {
            let ordered = l.find(['.', ')']).is_some_and(|at| {
                at > 0
                    && at <= 3
                    && l[..at].chars().all(|c| c.is_ascii_digit())
                    && l[at + 1..].starts_with(' ')
            });
            l.starts_with('#') && l.trim_start_matches('#').starts_with(' ')
                || ["- ", "* ", "+ ", "> ", "```", "~~~"]
                    .iter()
                    .any(|m| l.starts_with(m))
                || ordered
        })
}

/// `text` (model Markdown) rewritten into what `StyledText` draws: it takes
/// CommonMark minus headings, block quotes, code blocks, rules and HTML.
/// Headings → bold, quotes → their text, fenced code → inline code per
/// line, rules → dropped, images → links, `<` / `&` outside code escaped; a
/// blank line stays a visible gap (StyledText draws paragraphs with none).
/// Same rules as the Work chat's answers.
pub fn styled_markdown(text: &str) -> String {
    // `\n`, a paragraph holding one no-break space, `\n\n`: one blank line.
    const GAP: &str = "\n\u{00A0}\n\n";
    let mut out = String::with_capacity(text.len() + 16);
    let mut fence = false;
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            if !line.trim().is_empty() {
                let (open, close) = if line.contains('`') {
                    ("`` ", " ``")
                } else {
                    ("`", "`")
                };
                out.push_str(&format!("{open}{}{close}  \n", line.trim_end()));
            } else {
                out.push('\n');
            }
            continue;
        }
        if trimmed.is_empty() {
            if !out.is_empty() && !out.ends_with(GAP) {
                out.push_str(GAP);
            }
            continue;
        }
        let mut line = trimmed.to_owned();
        let bare: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if bare.len() >= 3
            && (bare.chars().all(|c| c == '-')
                || bare.chars().all(|c| c == '*')
                || bare.chars().all(|c| c == '_'))
        {
            out.push('\n');
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let rest = rest.trim_start_matches('#').trim();
            line = if rest.is_empty() {
                String::new()
            } else {
                format!("**{}**", rest.trim_matches('*'))
            };
        } else if let Some(rest) = line.strip_prefix('>') {
            line = rest.trim_start_matches('>').trim_start().to_owned();
        }
        out.push_str(&escape_html(&line.replace("![", "[")));
        out.push('\n');
    }
    while out.ends_with(GAP) {
        out.truncate(out.len() - GAP.len());
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// `<` and `&` outside inline code spans (inside one they are literal).
fn escape_html(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut code = false;
    for c in line.chars() {
        match c {
            '`' => {
                code = !code;
                out.push(c);
            }
            '<' if !code => out.push_str("&lt;"),
            '&' if !code => out.push_str("&amp;"),
            _ => out.push(c),
        }
    }
    out
}

/// `capture_record!(record, CaptureRecord, CaptureVersion, CaptureTurn, CaptureShare)`:
/// the page's record for a `munrel_history::Record`.
/// Its labels go through the calling crate's `tr!` (`crate::tr!`): they are
/// translated by the app's catalogs, not this crate's.
#[macro_export]
#[allow(
    clippy::crate_in_macro_def,
    reason = "`crate::tr!` is the caller's own translation macro"
)]
macro_rules! capture_record {
    ($record:expr, $rec:ident, $ver:ident, $turn:ident, $share:ident) => {{
        fn strings(items: &[String]) -> ::slint::ModelRc<::slint::SharedString> {
            ::slint::ModelRc::new(::slint::VecModel::from(
                items
                    .iter()
                    .map(|s| ::slint::SharedString::from(s.as_str()))
                    .collect::<Vec<_>>(),
            ))
        }
        let record = &$record;
        let versions: Vec<$ver> = record
            .versions
            .iter()
            .map(|v| $ver {
                id: v.id.as_str().into(),
                label: v.label.as_str().into(),
                kind: v.kind.into(),
                meta: $crate::capture::version_meta(&v.meta, v.duration_ms).into(),
                blocks: strings(&v.blocks),
                pending: false,
                whole: v.blocks.join("\n\n").into(),
                step: $crate::capture::is_step(&v.id),
                markdown: $crate::capture::version_markdown(v.kind, &v.text).is_some(),
                rich: $crate::capture::version_markdown(v.kind, &v.text)
                    .map(|m| {
                        ::slint::StyledText::from_markdown(&m)
                            .unwrap_or_else(|_| ::slint::StyledText::from_plain_text(&v.text))
                    })
                    .unwrap_or_default(),
            })
            .collect();
        let ids: Vec<&str> = record.versions.iter().map(|v| v.id.as_str()).collect();
        $rec {
            id: record.id.as_str().into(),
            title: record.title.as_str().into(),
            r#type: record.kind.as_str().into(),
            ask: record.ask,
            words: record.words as i32,
            duration: $crate::capture::duration_label(record.duration_ms).into(),
            seconds: $crate::capture::seconds(record.duration_ms),
            // « today 09:30 » in the interface language (the history crate
            // writes French; the app depends on `munrel-history`).
            when: ::munrel_history::when_label_with(&record.created_at, |time| {
                crate::tr!("aujourd’hui {}", time)
            })
            .into(),
            timings: strings(&$crate::capture::timing_facts(
                record.transcription_ms,
                &record
                    .versions
                    .iter()
                    .map(|v| $crate::capture::StepTime {
                        id: &v.id,
                        label: &v.label,
                        meta: &v.meta,
                        ms: v.duration_ms,
                    })
                    .collect::<Vec<_>>(),
                |took| crate::tr!("transcrit en {}", took),
                |took| crate::tr!("nettoyé par Scribe en {}", took),
                |name, took| crate::tr!("{} en {}", name, took),
            )),
            has_audio: record.audio.is_some(),
            paragraphs: record
                .versions
                .first()
                .map(|v| strings(&v.blocks))
                .unwrap_or_default(),
            turns: ::slint::ModelRc::new(::slint::VecModel::from(
                record
                    .turns
                    .iter()
                    .map(|t| $turn {
                        time: t.time.as_str().into(),
                        at: t.at_secs as i32,
                        who: t.who.as_str().into(),
                        slot: t.slot as i32,
                    })
                    .collect::<Vec<_>>(),
            )),
            shares: ::slint::ModelRc::new(::slint::VecModel::from(
                record
                    .shares
                    .iter()
                    .map(|s| $share {
                        name: s.name.as_str().into(),
                        pct: s.pct as i32,
                        slot: s.slot as i32,
                    })
                    .collect::<Vec<_>>(),
            )),
            processed: ::slint::ModelRc::default(),
            versions: ::slint::ModelRc::new(::slint::VecModel::from(versions)),
            latest: i32::try_from($crate::capture::latest_version(&ids)).unwrap_or(0),
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_markdown_preset_output_is_drawn_without_its_marks() {
        let out = "## Objective\n\n- Ship it\n- **Now**";
        assert!(looks_like_markdown(out));
        let m = version_markdown("preset", out).unwrap();
        assert!(m.starts_with("**Objective**"));
        assert!(!m.contains("##"));
        assert_eq!(version_markdown("raw", out), None);
        assert_eq!(
            version_markdown("preset", "Bonjour, ceci est une phrase."),
            None
        );
        assert!(looks_like_markdown("1. un\n2. deux"));
        assert!(!looks_like_markdown("2026. Une année"));
    }

    #[test]
    fn the_page_opens_on_the_delivered_text() {
        assert_eq!(
            latest_version(&["raw", "step-0", "current", "archive-1"]),
            2
        );
        assert_eq!(latest_version(&["raw", "step-0", "archive-1"]), 1);
        assert_eq!(latest_version(&["raw"]), 0);
        assert_eq!(latest_version::<&str>(&[]), 0);
    }

    #[test]
    fn timings_read_in_ms_then_seconds() {
        assert_eq!(took_label(450), "450 ms");
        assert_eq!(took_label(1_240), "1.2 s");
        assert_eq!(
            version_meta("Preset · 02:18", Some(1_400)),
            "Preset · 02:18 · 1.4 s"
        );
        assert_eq!(version_meta("Preset", None), "Preset");
        let facts = timing_facts(
            Some(800),
            &[],
            |t| format!("t {t}"),
            |t| format!("p {t}"),
            |n, t| format!("{n} {t}"),
        );
        assert_eq!(facts, ["t 800 ms"]);
    }

    #[test]
    fn timings_name_each_real_stage_and_never_the_paste() {
        let step = |id, label, meta, ms| StepTime {
            id,
            label,
            meta,
            ms,
        };
        let steps = [
            step("raw", "Original", "", None),
            step("step-0", "Scribe", "Preset · 09:30", Some(800)),
            step("step-1", "Traduction", "Preset · 09:30", Some(2_100)),
            step(
                "step-2",
                "Re-transcription",
                "Re-transcription · 09:31",
                Some(900),
            ),
            step("current", "Actuel", "", None),
        ];
        let facts = timing_facts(
            Some(1_200),
            &steps,
            |t| format!("T {t}"),
            |t| format!("S {t}"),
            |n, t| format!("{n} {t}"),
        );
        assert_eq!(facts.len(), 3, "{facts:?}");
        assert!(
            facts[0].starts_with("T ")
                && facts[1].starts_with("S ")
                && facts[2].starts_with("Traduction ")
        );
        // Nothing ran after the decode: only the transcription is reported.
        assert_eq!(
            timing_facts(
                Some(1_200),
                &steps[..1],
                |t| t.into(),
                |t| t.into(),
                |_, t| t.into()
            )
            .len(),
            1
        );
    }

    #[test]
    fn durations_read_as_minutes_and_seconds() {
        assert_eq!(duration_label(61_500), "1:01");
        assert_eq!(duration_label(0), "0:00");
        assert_eq!(seconds(1_001), 2);
        assert!(is_step("step-3"));
        assert!(!is_step("current"));
    }
}
