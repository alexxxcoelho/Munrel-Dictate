// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The weekly dashboard (« Cette semaine »): words dictated, dictations,
//! words per minute and the latency from the end of the take to the paste,
//! computed from the history of the current week (Monday to Sunday, local
//! time). Dictations only: imports and meetings are not counted.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};
use serde_json::Value;

use crate::{HistoryDb, Result};

/// One stored take, as the dashboard needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct TakeRow {
    /// RFC 3339 (any offset).
    pub created_at: String,
    pub word_count: u64,
    pub duration_ms: u64,
    /// `recordType` of the entry (`dictation`, `meeting`, …; `None` = not set).
    pub record_type: Option<String>,
    pub latency_ms: Option<u64>,
}

/// The four figures of the dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WeekStats {
    /// First and last day of the week (local).
    pub monday: Option<NaiveDate>,
    pub sunday: Option<NaiveDate>,
    pub words: u64,
    pub dictations: u64,
    /// Words over the speaking time; `None` without any timed dictation.
    pub words_per_minute: Option<u64>,
    /// Median latency of the delivered dictations; `None` without any.
    pub latency_ms: Option<u64>,
}

/// Monday and Sunday of the week holding `day`.
pub fn week_of(day: NaiveDate) -> (NaiveDate, NaiveDate) {
    let monday = day - Duration::days(day.weekday().num_days_from_monday() as i64);
    (monday, monday + Duration::days(6))
}

/// The local date of an RFC 3339 timestamp.
fn local_day<Tz: TimeZone>(created_at: &str, zone: &Tz) -> Option<NaiveDate> {
    DateTime::parse_from_rfc3339(created_at.trim())
        .ok()
        .map(|at| at.with_timezone(zone).date_naive())
}

/// The figures of the week holding `today`, from `rows` (any order, any week).
pub fn summarize<Tz: TimeZone>(rows: &[TakeRow], today: NaiveDate, zone: &Tz) -> WeekStats {
    let (monday, sunday) = week_of(today);
    let mut stats = WeekStats {
        monday: Some(monday),
        sunday: Some(sunday),
        ..WeekStats::default()
    };
    let mut speaking_ms = 0u64;
    let mut timed_words = 0u64;
    let mut latencies = Vec::new();
    for row in rows {
        if row.record_type.as_deref() != Some("dictation") {
            continue;
        }
        let Some(day) = local_day(&row.created_at, zone) else {
            continue;
        };
        if day < monday || day > sunday {
            continue;
        }
        stats.dictations += 1;
        stats.words += row.word_count;
        if row.duration_ms > 0 {
            speaking_ms += row.duration_ms;
            timed_words += row.word_count;
        }
        if let Some(latency) = row.latency_ms {
            latencies.push(latency);
        }
    }
    if speaking_ms > 0 {
        stats.words_per_minute =
            Some(((timed_words as f64) * 60_000.0 / speaking_ms as f64).round() as u64);
    }
    latencies.sort_unstable();
    stats.latency_ms = match latencies.len() {
        0 => None,
        n if n % 2 == 1 => Some(latencies[n / 2]),
        n => Some((latencies[n / 2 - 1] + latencies[n / 2]) / 2),
    };
    stats
}

impl HistoryDb {
    /// The dashboard of the current week (local time).
    pub fn week_stats(&self) -> Result<WeekStats> {
        let today = Local::now().date_naive();
        let (monday, _) = week_of(today);
        // Offsets differ between writers: read from two days early, then
        // filter on the local date.
        let from = (monday - Duration::days(2)).format("%Y-%m-%d").to_string();
        let conn = self.ro()?;
        let mut statement = conn.prepare(
            "SELECT created_at, word_count, duration_ms, json FROM entries
             WHERE status = 'completed' AND created_at >= ?1",
        )?;
        let rows = statement
            .query_map([from], |row| {
                let json: String = row.get(3)?;
                let entry: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
                Ok(TakeRow {
                    created_at: row.get(0)?,
                    word_count: row.get::<_, i64>(1)?.max(0) as u64,
                    duration_ms: row.get::<_, i64>(2)?.max(0) as u64,
                    record_type: entry
                        .get("recordType")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    latency_ms: crate::delivery::read(&entry).latency_ms,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(summarize(&rows, today, &Local))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn row(
        created_at: &str,
        words: u64,
        duration_ms: u64,
        kind: &str,
        latency: Option<u64>,
    ) -> TakeRow {
        TakeRow {
            created_at: created_at.into(),
            word_count: words,
            duration_ms,
            record_type: Some(kind.into()),
            latency_ms: latency,
        }
    }

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn the_week_runs_monday_to_sunday() {
        // 2026-12-03 is a Thursday.
        assert_eq!(
            week_of(day("2026-12-03")),
            (day("2026-11-30"), day("2026-12-06"))
        );
        assert_eq!(
            week_of(day("2026-11-30")),
            (day("2026-11-30"), day("2026-12-06"))
        );
        assert_eq!(
            week_of(day("2026-12-06")),
            (day("2026-11-30"), day("2026-12-06"))
        );
    }

    #[test]
    fn only_this_weeks_dictations_count() {
        let rows = [
            row("2026-12-01T09:00:00Z", 60, 30_000, "dictation", Some(300)),
            row(
                "2026-12-02T09:00:00+01:00",
                30,
                30_000,
                "dictation",
                Some(500),
            ),
            row("2026-12-03T09:00:00Z", 90, 60_000, "dictation", Some(400)),
            // A meeting, an import (no type) and last week's dictation: ignored.
            row("2026-12-02T10:00:00Z", 900, 600_000, "meeting", None),
            TakeRow {
                record_type: None,
                ..row("2026-12-02T11:00:00Z", 50, 10_000, "x", None)
            },
            row("2026-11-29T23:00:00Z", 40, 20_000, "dictation", Some(100)),
        ];
        let stats = summarize(&rows, day("2026-12-03"), &Utc);
        assert_eq!(stats.dictations, 3);
        assert_eq!(stats.words, 180);
        // 180 words over 2 minutes of speech.
        assert_eq!(stats.words_per_minute, Some(90));
        assert_eq!(stats.latency_ms, Some(400), "median");
        assert_eq!(stats.monday, Some(day("2026-11-30")));
    }

    #[test]
    fn the_local_day_decides_the_week() {
        // Sunday 23:30 in UTC is already Monday in UTC+1.
        let rows = [row("2026-11-29T23:30:00Z", 10, 6_000, "dictation", None)];
        let paris = chrono::FixedOffset::east_opt(3600).unwrap();
        assert_eq!(summarize(&rows, day("2026-11-30"), &paris).dictations, 1);
        assert_eq!(summarize(&rows, day("2026-11-30"), &Utc).dictations, 0);
    }

    #[test]
    fn an_empty_week_has_no_rates() {
        let stats = summarize(&[], day("2026-12-03"), &Utc);
        assert_eq!((stats.words, stats.dictations), (0, 0));
        assert_eq!(stats.words_per_minute, None);
        assert_eq!(stats.latency_ms, None);
        let even = [
            row("2026-12-01T09:00:00Z", 1, 0, "dictation", Some(200)),
            row("2026-12-01T10:00:00Z", 1, 0, "dictation", Some(400)),
        ];
        let stats = summarize(&even, day("2026-12-03"), &Utc);
        assert_eq!(stats.latency_ms, Some(300));
        assert_eq!(stats.words_per_minute, None, "no speaking time");
    }
}
