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

/// The record's timings after its meta facts: `transcribed(label)` for the
/// Stop → text delay, `pasted(label)` for Stop → paste (each app translates).
pub fn timing_facts(
    transcription_ms: Option<u64>,
    delivery_ms: Option<u64>,
    transcribed: impl Fn(&str) -> String,
    pasted: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ms) = transcription_ms.filter(|ms| *ms > 0) {
        out.push(transcribed(&took_label(ms)));
    }
    if let Some(ms) = delivery_ms.filter(|ms| *ms > 0) {
        out.push(pasted(&took_label(ms)));
    }
    out
}

/// Seconds the player counts (rounded up).
pub fn seconds(ms: u64) -> i32 {
    i32::try_from(ms.div_ceil(1000)).unwrap_or(i32::MAX)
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
                record.delivery_ms,
                |took| crate::tr!("transcrit en {}", took),
                |took| crate::tr!("collé en {}", took),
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
        let facts = timing_facts(Some(800), None, |t| format!("t {t}"), |t| format!("p {t}"));
        assert_eq!(facts, ["t 800 ms"]);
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
