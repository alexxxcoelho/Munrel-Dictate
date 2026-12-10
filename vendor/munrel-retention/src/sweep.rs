// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The periodic sweep: every source lists its items, the rules pick the
//! expired ones, locked items are skipped, and each expired item is deleted
//! through its source (its crate's own API).

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::rule::{expiry, Item, ItemKind};
use crate::store::{Outcome, RetentionStore};
use crate::Result;

/// A kind of data the sweep can list and delete.
pub trait Source {
    /// For the journal / logs.
    fn name(&self) -> &'static str;
    /// Every item it holds (`store` gives the kinds noted at admission and
    /// the locks, so a source may skip loading what it does not need).
    fn list(&self, store: &RetentionStore) -> Result<Vec<Item>>;
    /// Deletes one item: rows and files.
    fn delete(&self, id: &str) -> Result<()>;
    /// After real deletions: give the freed space back (VACUUM).
    fn compact(&self) -> Result<()> {
        Ok(())
    }
}

/// One item a sweep removed.
#[derive(Debug, Clone, Serialize)]
pub struct SweptItem {
    pub id: String,
    pub kind: ItemKind,
    pub rule_id: i64,
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SweepReport {
    pub examined: usize,
    pub locked: usize,
    /// Deleted items.
    pub expired: Vec<SweptItem>,
    /// `(id, error)` of deletions or listings that failed.
    pub errors: Vec<(String, String)>,
}

impl SweepReport {
    /// `"<rfc3339>|<examined>|<expired>|<locked>|<errors>"`, stored as
    /// `last_sweep` and parsed by the UI glue.
    pub fn summary(&self, at: DateTime<Utc>) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            at.to_rfc3339(),
            self.examined,
            self.expired.len(),
            self.locked,
            self.errors.len()
        )
    }
}

/// Runs one sweep over `sources` at `now`.
pub fn sweep(
    store: &RetentionStore,
    sources: &[&dyn Source],
    now: DateTime<Utc>,
) -> Result<SweepReport> {
    let rules = store.rules()?;
    let locked = store.locked_ids()?;
    let mut report = SweepReport::default();
    for source in sources {
        let items = match source.list(store) {
            Ok(items) => items,
            Err(e) => {
                report
                    .errors
                    .push((source.name().to_string(), e.to_string()));
                continue;
            }
        };
        for item in items {
            report.examined += 1;
            if locked.contains(&item.id) {
                report.locked += 1;
                continue;
            }
            let Some(rule_id) = expiry(&rules, &item, now) else {
                continue;
            };
            let kind = item.facts.kind;
            match source.delete(&item.id) {
                // Deleted means gone: no journal line, no noted kind.
                Ok(()) => store.forget_item(&item.id)?,
                Err(e) => {
                    store.journal(
                        &item.id,
                        kind,
                        Some(rule_id),
                        Outcome::Failed,
                        &item.label,
                        &e.to_string(),
                    )?;
                    report.errors.push((item.id.clone(), e.to_string()));
                    continue;
                }
            }
            report.expired.push(SweptItem {
                id: item.id,
                kind,
                rule_id,
                label: item.label,
            });
        }
    }
    if !report.expired.is_empty() {
        // Give the space back: the deleted rows stay in the file until a VACUUM.
        for source in sources {
            if let Err(e) = source.compact() {
                report
                    .errors
                    .push((source.name().to_string(), e.to_string()));
            }
        }
    }
    store.set_last_sweep(&report.summary(now))?;
    store.trim_journal()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::rule::ItemFacts;

    struct Fake {
        items: Vec<Item>,
        deleted: RefCell<Vec<String>>,
    }

    impl Source for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn list(&self, _: &RetentionStore) -> Result<Vec<Item>> {
            Ok(self.items.clone())
        }
        fn delete(&self, id: &str) -> Result<()> {
            self.deleted.borrow_mut().push(id.to_string());
            Ok(())
        }
    }

    fn fake(now: DateTime<Utc>) -> Fake {
        let item = |id: &str, secs: u64, age_h: i64| Item {
            id: id.into(),
            created_at: now - chrono::Duration::hours(age_h),
            facts: ItemFacts {
                kind: ItemKind::Dictation,
                duration_ms: Some(secs * 1000),
                size_bytes: None,
            },
            label: id.into(),
        };
        Fake {
            // short (2 h old, goes), 30 s two days old (goes), locked short (2 h old), 10 min fresh (stays).
            items: vec![
                item("short", 4, 2),
                item("half", 30, 48),
                item("kept", 4, 2),
                item("long", 600, 1),
            ],
            deleted: RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn live_sweep_deletes_through_the_source() {
        let store = RetentionStore::open_in_memory().unwrap();
        store.set_locked("kept", None, true).unwrap();
        let now = Utc::now();
        let source = fake(now);
        sweep(&store, &[&source], now).unwrap();
        assert_eq!(*source.deleted.borrow(), ["short", "half"]);
        // Deleted means gone: nothing of them stays in the store.
        assert!(store.recent_journal(10).unwrap().is_empty());
    }
}
