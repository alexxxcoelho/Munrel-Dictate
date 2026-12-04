// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Retention policies for every kind of user data.
//!
//! * [`rule`]: a rule = an [`ItemKind`] + [`Conditions`] (audio duration,
//!   size) + an [`Action`] (never save, delete after a delay, keep). Rules
//!   are ordered; the first enabled match decides; no match = kept.
//! * [`store`]: the rules, the « à garder » locks, the kinds noted at
//!   admission, the simulation switch and the journal, in the account's
//!   `retention/retention.db`. Seeded with [`defaults::default_rules`] on
//!   first open, **in simulation**.
//! * [`admit`]: asked when a take finishes, before it is written: « keep it? ».
//! * [`sweep`]: lists every [`Source`], deletes what expired through the
//!   source's own API (the capture history for recordings), skips locked
//!   items. In simulation it only journals.
//! * Screen-capture frames: the host application deletes them itself, driven
//!   by its own frame-retention setting; [`screenshot_retention_days`] turns
//!   the frame rule into that setting's value (the host writes it, outside
//!   simulation), so there is one deleter for frames.
//!
//! Everything blocks (SQLite, file system): call from a worker thread.

pub mod defaults;
#[cfg(feature = "history")]
pub mod history_source;
pub mod rule;
pub mod store;
pub mod sweep;

pub use rule::{
    expiry, first_match, screenshot_retention_days, Action, Conditions, Item, ItemFacts, ItemKind,
    Rule, RuleDraft,
};
pub use store::{JournalLine, Outcome, RetentionStore};
pub use sweep::{sweep, Source, SweepReport, SweptItem};

/// An error; for an invalid rule the text is `invalid:<code>` (see
/// [`Error::invalid_code`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl Error {
    pub(crate) fn invalid(code: &str) -> Self {
        Self(format!("invalid:{code}"))
    }

    /// `duration_bounds` | `size_bounds` | `screenshot_conditions` |
    /// `screenshot_dont_record` | `zero_delay` for a refused rule.
    pub fn invalid_code(&self) -> Option<&str> {
        self.0.strip_prefix("invalid:")
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self(e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A finished take, before it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate<'a> {
    /// The id the entry will have (the history entry id).
    pub id: &'a str,
    pub kind: ItemKind,
    pub duration_ms: u64,
    /// Expected audio size, when known.
    pub size_bytes: Option<u64>,
    /// Title / first words, for the journal.
    pub label: &'a str,
}

/// Admission's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Write it (its kind is noted for later sweeps).
    Keep,
    /// Do not write it: no file, no history entry. `rule_id` decided.
    Drop { rule_id: i64 },
}

impl Admission {
    pub fn keeps(self) -> bool {
        self == Self::Keep
    }
}

/// [`admit_in`] on the active account's store. Never fails: a store error
/// keeps the take (logged).
pub fn admit(candidate: &Candidate<'_>) -> Admission {
    match RetentionStore::open_default().and_then(|store| admit_in(&store, candidate)) {
        Ok(admission) => admission,
        Err(e) => {
            eprintln!(
                "retention: admission of {} skipped ({e}); keeping it",
                candidate.id
            );
            Admission::Keep
        }
    }
}

/// « Keep this take? »: `Drop` when the first matching rule is
/// « Ne pas enregistrer ». In simulation the take is kept and the would-be
/// drop journaled. A kept take's kind is noted (imports stay imports).
pub fn admit_in(store: &RetentionStore, candidate: &Candidate<'_>) -> Result<Admission> {
    let facts = ItemFacts {
        kind: candidate.kind,
        duration_ms: Some(candidate.duration_ms),
        size_bytes: candidate.size_bytes,
    };
    let rules = store.rules()?;
    let drop_rule = first_match(&rules, &facts)
        .filter(|r| r.action == Action::DontRecord)
        .map(|r| r.id);
    if let Some(rule_id) = drop_rule {
        if store.simulate()? {
            store.journal(
                candidate.id,
                candidate.kind,
                Some(rule_id),
                Outcome::WouldDrop,
                candidate.label,
                "",
            )?;
        } else {
            // Not kept means not kept: nothing of the take is written anywhere.
            return Ok(Admission::Drop { rule_id });
        }
    }
    if !candidate.id.is_empty() {
        store.note_kind(candidate.id, candidate.kind)?;
    }
    Ok(Admission::Keep)
}

/// One sweep of the active account: the capture history (recordings).
/// Screen-capture frames are not listed here (see the crate doc).
#[cfg(feature = "history")]
pub fn sweep_default() -> Result<SweepReport> {
    let store = RetentionStore::open_default()?;
    let history = history_source::HistorySource::open_default();
    let sources: Vec<&dyn Source> = history.iter().map(|h| h as &dyn Source).collect();
    let report = sweep(&store, &sources, chrono::Utc::now())?;
    let verb = if report.simulated {
        "would delete"
    } else {
        "deleted"
    };
    eprintln!(
        "retention: sweep examined {} item(s), {verb} {}, {} locked, {} error(s)",
        report.examined,
        report.expired.len(),
        report.locked,
        report.errors.len()
    );
    for item in &report.expired {
        eprintln!(
            "retention:   {verb} {} {} « {} » (rule {})",
            item.kind.id(),
            item.id,
            item.label,
            item.rule_id
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(secs: u64) -> Candidate<'static> {
        Candidate {
            id: "t1",
            kind: ItemKind::Dictation,
            duration_ms: secs * 1000,
            size_bytes: None,
            label: "",
        }
    }

    #[test]
    fn admission_in_simulation_keeps_and_journals() {
        let store = RetentionStore::open_in_memory().unwrap();
        assert_eq!(admit_in(&store, &take(3)).unwrap(), Admission::Keep);
        assert_eq!(
            store.recent_journal(1).unwrap()[0].outcome,
            Outcome::WouldDrop
        );
    }

    #[test]
    fn admission_drops_short_takes() {
        let store = RetentionStore::open_in_memory().unwrap();
        store.set_simulate(false).unwrap();
        assert!(matches!(
            admit_in(&store, &take(3)).unwrap(),
            Admission::Drop { .. }
        ));
        assert_eq!(admit_in(&store, &take(30)).unwrap(), Admission::Keep);
        let import = Candidate {
            kind: ItemKind::Import,
            ..take(3)
        };
        assert_eq!(admit_in(&store, &import).unwrap(), Admission::Keep);
        assert_eq!(
            store.noted_kinds().unwrap().get("t1"),
            Some(&ItemKind::Import)
        );
    }
}
