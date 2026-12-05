// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The texts of the weekly dashboard (`WeekDashboard` in
//! `ui/secondary/dictation-pages.slint`): the four figures and the week's
//! subtitle, from the numbers the history computed. Pure.

use crate::i18n::{self, tr, CATALOGS};

/// The numbers of one week (from the history of the app).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeekNumbers {
    pub words: u64,
    pub dictations: u64,
    pub words_per_minute: Option<u64>,
    pub latency_ms: Option<u64>,
}

/// A date, enough to name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Day {
    /// 1..=31
    pub day: u32,
    /// 1..=12
    pub month: u32,
}

/// One figure: its value and its caption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Figure {
    pub value: String,
    pub label: String,
}

/// English writes `4,812` and `0.4`; the other languages `4 812` and `0,4`.
fn english() -> bool {
    i18n::current_folder() == "en_US"
}

/// `4812` → « 4 812 » (narrow no-break space) or « 4,812 ».
pub fn thousands(value: u64, english: bool) -> String {
    let digits = value.to_string();
    let separator = if english { ',' } else { '\u{202F}' };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(separator);
        }
        out.push(c);
    }
    out
}

/// `420` ms → « 0,4 s » (one decimal) ; « — » when unknown.
pub fn seconds(ms: Option<u64>, english: bool) -> String {
    match ms {
        None => "—".to_owned(),
        Some(ms) => {
            let tenths = (ms + 50) / 100;
            let separator = if english { '.' } else { ',' };
            format!("{}{separator}{} s", tenths / 10, tenths % 10)
        }
    }
}

/// The four figures, in the order of the page.
pub fn figures(week: &WeekNumbers) -> Vec<Figure> {
    let english = english();
    vec![
        Figure {
            value: thousands(week.words, english),
            label: CATALOGS.translate_plural("mot dicté", "mots dictés", week.words as i64, &[]),
        },
        Figure {
            value: thousands(week.dictations, english),
            label: CATALOGS.translate_plural("dictée", "dictées", week.dictations as i64, &[]),
        },
        Figure {
            value: week
                .words_per_minute
                .map_or_else(|| "—".to_owned(), |wpm| thousands(wpm, english)),
            label: tr!("mots par minute"),
        },
        Figure {
            value: seconds(week.latency_ms, english),
            label: tr!("du relâchement au collage"),
        },
    ]
}

fn weekday_monday() -> String {
    tr!("Lundi")
}

fn weekday_sunday() -> String {
    tr!("dimanche")
}

fn month(month: u32) -> String {
    match month {
        1 => tr!("janvier"),
        2 => tr!("février"),
        3 => tr!("mars"),
        4 => tr!("avril"),
        5 => tr!("mai"),
        6 => tr!("juin"),
        7 => tr!("juillet"),
        8 => tr!("août"),
        9 => tr!("septembre"),
        10 => tr!("octobre"),
        11 => tr!("novembre"),
        _ => tr!("décembre"),
    }
}

/// « Lundi 30 novembre – dimanche 6 décembre · tout est sur cet ordinateur »
/// (`where_` is the app's own words for where the data lives).
pub fn subtitle(monday: Day, sunday: Day, where_: &str) -> String {
    let span = tr!(
        "{0} {1} {2} – {3} {4} {5}",
        weekday_monday(),
        monday.day,
        month(monday.month),
        weekday_sunday(),
        sunday.day,
        month(sunday.month)
    );
    if where_.trim().is_empty() {
        span
    } else {
        format!("{span} · {}", where_.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_written_the_language_way() {
        assert_eq!(thousands(4812, false), "4\u{202F}812");
        assert_eq!(thousands(4812, true), "4,812");
        assert_eq!(thousands(63, false), "63");
        assert_eq!(thousands(1_234_567, true), "1,234,567");
        assert_eq!(seconds(Some(420), false), "0,4 s");
        assert_eq!(seconds(Some(1_960), true), "2.0 s");
        assert_eq!(seconds(None, false), "—");
    }

    #[test]
    fn four_figures_in_the_page_order() {
        let figures = figures(&WeekNumbers {
            words: 4812,
            dictations: 63,
            words_per_minute: Some(152),
            latency_ms: Some(400),
        });
        assert_eq!(figures.len(), 4);
        assert_eq!(figures[1].value, "63");
        assert_eq!(figures[2].value, "152");
        let empty = super::figures(&WeekNumbers::default());
        assert_eq!(empty[2].value, "—");
        assert_eq!(empty[3].value, "—");
    }

    #[test]
    fn the_week_reads_monday_to_sunday() {
        let text = subtitle(
            Day { day: 30, month: 11 },
            Day { day: 6, month: 12 },
            " tout est sur ce Mac ",
        );
        // French source: the catalog of language 0 is the source itself.
        assert_eq!(
            text,
            "Lundi 30 novembre – dimanche 6 décembre · tout est sur ce Mac"
        );
        assert!(!subtitle(Day { day: 1, month: 1 }, Day { day: 7, month: 1 }, "").contains('·'));
    }
}
