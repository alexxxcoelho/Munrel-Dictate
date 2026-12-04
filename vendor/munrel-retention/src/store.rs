// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The retention store: `retention/retention.db` in the active account's
//! data (`munrel_paths::data_path`). Holds the ordered rules, the « à
//! garder » locks, the kind noted for each admitted take, the simulation
//! switch and the journal of what a sweep / admission did (or would do).
//!
//! Schema (no migrations; `CREATE … IF NOT EXISTS` only):
//!
//! ```sql
//! rules   (id INTEGER PK AUTOINCREMENT, position INTEGER, enabled INTEGER,
//!          kind TEXT, min_duration_ms INTEGER NULL, max_duration_ms INTEGER NULL,
//!          min_size_bytes INTEGER NULL, max_size_bytes INTEGER NULL,
//!          action TEXT, delay_secs INTEGER)
//! locks   (item_id TEXT PK, kind TEXT, locked_at TEXT)
//! items   (item_id TEXT PK, kind TEXT, noted_at TEXT)
//! meta    (key TEXT PK, value TEXT)        -- seeded, simulate, last_sweep
//! journal (id INTEGER PK AUTOINCREMENT, at TEXT, item_id TEXT, kind TEXT,
//!          rule_id INTEGER NULL, outcome TEXT, label TEXT, detail TEXT)
//! ```

use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::defaults::default_rules;
use crate::rule::{Action, Conditions, ItemKind, Rule, RuleDraft};
use crate::{Error, Result};

/// Logical path under the account's data dir.
pub const DB_LOGICAL_PATH: &str = "retention/retention.db";
/// Journal rows kept (oldest dropped first).
const JOURNAL_CAP: i64 = 5000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS rules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    position INTEGER NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    kind TEXT NOT NULL,
    min_duration_ms INTEGER,
    max_duration_ms INTEGER,
    min_size_bytes INTEGER,
    max_size_bytes INTEGER,
    action TEXT NOT NULL,
    delay_secs INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS locks (
    item_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL DEFAULT '',
    locked_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS items (
    item_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    noted_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL,
    item_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    rule_id INTEGER,
    outcome TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT ''
);
";

/// What a journal line records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Simulation: the sweep would have deleted it.
    WouldDelete,
    Deleted,
    /// Simulation: admission would have refused the take (it was saved).
    WouldDrop,
    /// Admission refused the take (never saved).
    Dropped,
    /// The deletion failed (`detail` says why).
    Failed,
}

impl Outcome {
    pub fn id(self) -> &'static str {
        match self {
            Self::WouldDelete => "would_delete",
            Self::Deleted => "deleted",
            Self::WouldDrop => "would_drop",
            Self::Dropped => "dropped",
            Self::Failed => "failed",
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "deleted" => Self::Deleted,
            "would_drop" => Self::WouldDrop,
            "dropped" => Self::Dropped,
            "failed" => Self::Failed,
            _ => Self::WouldDelete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalLine {
    pub at: String,
    pub item_id: String,
    pub kind: String,
    pub rule_id: Option<i64>,
    pub outcome: Outcome,
    pub label: String,
    pub detail: String,
}

pub struct RetentionStore {
    conn: Connection,
}

impl RetentionStore {
    /// `<account data>/retention/retention.db`.
    pub fn default_path() -> PathBuf {
        munrel_paths::data_path(DB_LOGICAL_PATH)
    }

    /// The active account's store (created and seeded on first open).
    pub fn open_default() -> Result<Self> {
        Self::open(&Self::default_path())
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        Self::init(conn)
    }

    /// A throwaway store (tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        let store = Self { conn };
        if store.meta("seeded")?.is_none() {
            store.reset_to_defaults()?;
            store.set_meta("simulate", "1")?;
            store.set_meta("seeded", "1")?;
        }
        Ok(store)
    }

    // ------------------------------------------------------------ meta

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Simulation (default on): the sweep and admission only journal what
    /// they would do.
    pub fn simulate(&self) -> Result<bool> {
        Ok(self.meta("simulate")?.as_deref() != Some("0"))
    }

    /// Leaving simulation also forgets what it journaled (titles of items
    /// that real sweeps will now delete): no trace is kept of them.
    pub fn set_simulate(&self, on: bool) -> Result<()> {
        if !on {
            self.conn.execute("DELETE FROM journal", [])?;
            self.conn.execute_batch("VACUUM;")?;
        }
        self.set_meta("simulate", if on { "1" } else { "0" })
    }

    /// RFC 3339 instant + summary of the last sweep (`SweepReport::summary`).
    pub fn last_sweep(&self) -> Result<Option<String>> {
        self.meta("last_sweep")
    }

    pub(crate) fn set_last_sweep(&self, value: &str) -> Result<()> {
        self.set_meta("last_sweep", value)
    }

    // ------------------------------------------------------------ rules

    /// Every rule, in order.
    pub fn rules(&self) -> Result<Vec<Rule>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, position, enabled, kind, min_duration_ms, max_duration_ms, min_size_bytes, \
                    max_size_bytes, action, delay_secs \
             FROM rules ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], rule_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            // A row naming a kind / action this build does not know is skipped.
            if let Some(rule) = row? {
                out.push(rule);
            }
        }
        Ok(out)
    }

    /// Appends a rule at the end; returns its id.
    pub fn add_rule(&self, draft: &RuleDraft) -> Result<i64> {
        validate(draft)?;
        let position: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM rules",
            [],
            |r| r.get(0),
        )?;
        self.insert(position, draft)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_rule(&self, id: i64, draft: &RuleDraft) -> Result<()> {
        validate(draft)?;
        let c = &draft.conditions;
        let n = self.conn.execute(
            "UPDATE rules SET enabled = ?2, kind = ?3, min_duration_ms = ?4, max_duration_ms = ?5, \
                min_size_bytes = ?6, max_size_bytes = ?7, action = ?8, delay_secs = ?9 WHERE id = ?1",
            params![
                id,
                draft.enabled,
                draft.kind.id(),
                c.min_duration_ms.map(to_i64),
                c.max_duration_ms.map(to_i64),
                c.min_size_bytes.map(to_i64),
                c.max_size_bytes.map(to_i64),
                draft.action.id(),
                to_i64(draft.action.delay_secs()),
            ],
        )?;
        if n == 0 {
            return Err(Error(format!("no rule {id}")));
        }
        Ok(())
    }

    pub fn delete_rule(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM rules WHERE id = ?1", params![id])?;
        self.renumber()
    }

    /// Moves a rule up (`delta` < 0) or down by `delta` places.
    pub fn move_rule(&self, id: i64, delta: i64) -> Result<()> {
        let mut ids: Vec<i64> = self.rules()?.into_iter().map(|r| r.id).collect();
        let Some(from) = ids.iter().position(|&r| r == id) else {
            return Err(Error(format!("no rule {id}")));
        };
        let to = (from as i64 + delta).clamp(0, ids.len() as i64 - 1) as usize;
        let moved = ids.remove(from);
        ids.insert(to, moved);
        self.write_order(&ids)
    }

    /// Replaces every rule with [`default_rules`].
    pub fn reset_to_defaults(&self) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM rules", [])?;
        for (i, draft) in default_rules().iter().enumerate() {
            self.insert(i as i64, draft)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn insert(&self, position: i64, draft: &RuleDraft) -> Result<()> {
        let c = &draft.conditions;
        self.conn.execute(
            "INSERT INTO rules (position, enabled, kind, min_duration_ms, max_duration_ms, min_size_bytes, \
                max_size_bytes, action, delay_secs) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                position,
                draft.enabled,
                draft.kind.id(),
                c.min_duration_ms.map(to_i64),
                c.max_duration_ms.map(to_i64),
                c.min_size_bytes.map(to_i64),
                c.max_size_bytes.map(to_i64),
                draft.action.id(),
                to_i64(draft.action.delay_secs()),
            ],
        )?;
        Ok(())
    }

    fn renumber(&self) -> Result<()> {
        let ids: Vec<i64> = self.rules()?.into_iter().map(|r| r.id).collect();
        self.write_order(&ids)
    }

    fn write_order(&self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (i, id) in ids.iter().enumerate() {
            tx.execute(
                "UPDATE rules SET position = ?2 WHERE id = ?1",
                params![id, i as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ------------------------------------------------------------ locks

    pub fn is_locked(&self, item_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM locks WHERE item_id = ?1",
                params![item_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Marks (or unmarks) an item « à garder »: no rule deletes it.
    pub fn set_locked(&self, item_id: &str, kind: Option<ItemKind>, locked: bool) -> Result<()> {
        if item_id.is_empty() {
            return Err(Error("empty item id".into()));
        }
        if locked {
            self.conn.execute(
                "INSERT INTO locks (item_id, kind, locked_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(item_id) DO UPDATE SET kind = excluded.kind",
                params![
                    item_id,
                    kind.map(ItemKind::id).unwrap_or(""),
                    Utc::now().to_rfc3339()
                ],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM locks WHERE item_id = ?1", params![item_id])?;
        }
        Ok(())
    }

    pub fn locked_ids(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.conn.prepare("SELECT item_id FROM locks")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------------------ noted kinds

    /// The kind admission saw for a take (an import stays an import even
    /// though the history cannot tell it from a dictation).
    pub fn note_kind(&self, item_id: &str, kind: ItemKind) -> Result<()> {
        self.conn.execute(
            "INSERT INTO items (item_id, kind, noted_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(item_id) DO UPDATE SET kind = excluded.kind",
            params![item_id, kind.id(), Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn noted_kinds(&self) -> Result<std::collections::HashMap<String, ItemKind>> {
        let mut stmt = self.conn.prepare("SELECT item_id, kind FROM items")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, kind) = row?;
            if let Some(kind) = ItemKind::from_id(&kind) {
                out.insert(id, kind);
            }
        }
        Ok(out)
    }

    pub(crate) fn forget_item(&self, item_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM items WHERE item_id = ?1", params![item_id])?;
        Ok(())
    }

    // ------------------------------------------------------------ journal

    pub fn journal(
        &self,
        item_id: &str,
        kind: ItemKind,
        rule_id: Option<i64>,
        outcome: Outcome,
        label: &str,
        detail: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO journal (at, item_id, kind, rule_id, outcome, label, detail) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                Utc::now().to_rfc3339(),
                item_id,
                kind.id(),
                rule_id,
                outcome.id(),
                label,
                detail
            ],
        )?;
        Ok(())
    }

    pub(crate) fn trim_journal(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM journal WHERE id <= (SELECT MAX(id) FROM journal) - ?1",
            params![JOURNAL_CAP],
        )?;
        Ok(())
    }

    /// The newest journal lines first.
    pub fn recent_journal(&self, limit: usize) -> Result<Vec<JournalLine>> {
        let mut stmt = self.conn.prepare(
            "SELECT at, item_id, kind, rule_id, outcome, label, detail FROM journal ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(JournalLine {
                at: r.get(0)?,
                item_id: r.get(1)?,
                kind: r.get(2)?,
                rule_id: r.get(3)?,
                outcome: Outcome::from_id(&r.get::<_, String>(4)?),
                label: r.get(5)?,
                detail: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn opt_u64(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<u64>> {
    Ok(r.get::<_, Option<i64>>(i)?.map(|v| v.max(0) as u64))
}

fn rule_from_row(r: &Row<'_>) -> rusqlite::Result<Option<Rule>> {
    let kind: String = r.get(3)?;
    let action: String = r.get(8)?;
    let delay: i64 = r.get(9)?;
    let (Some(kind), Some(action)) = (
        ItemKind::from_id(&kind),
        Action::from_parts(&action, delay.max(0) as u64),
    ) else {
        return Ok(None);
    };
    Ok(Some(Rule {
        id: r.get(0)?,
        position: r.get(1)?,
        enabled: r.get(2)?,
        kind,
        conditions: Conditions {
            min_duration_ms: opt_u64(r, 4)?,
            max_duration_ms: opt_u64(r, 5)?,
            min_size_bytes: opt_u64(r, 6)?,
            max_size_bytes: opt_u64(r, 7)?,
        },
        action,
    }))
}

/// Refuses drafts the sweep could not apply sensibly ([`Error::invalid`]
/// codes: duration_bounds, size_bounds, screenshot_conditions,
/// screenshot_dont_record, zero_delay).
fn validate(draft: &RuleDraft) -> Result<()> {
    let c = &draft.conditions;
    if let (Some(a), Some(b)) = (c.min_duration_ms, c.max_duration_ms) {
        if a >= b {
            return Err(Error::invalid("duration_bounds"));
        }
    }
    if let (Some(a), Some(b)) = (c.min_size_bytes, c.max_size_bytes) {
        if a >= b {
            return Err(Error::invalid("size_bounds"));
        }
    }
    if draft.kind == ItemKind::RememberScreenshot {
        if !c.is_empty() {
            return Err(Error::invalid("screenshot_conditions"));
        }
        if draft.action == Action::DontRecord {
            return Err(Error::invalid("screenshot_dont_record"));
        }
    }
    if let Action::DeleteAfter { secs } = draft.action {
        if secs == 0 {
            return Err(Error::invalid("zero_delay"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_once_in_simulation() {
        let store = RetentionStore::open_in_memory().unwrap();
        assert_eq!(store.rules().unwrap().len(), default_rules().len());
        assert!(store.simulate().unwrap());
        // Deleting every rule does not re-seed.
        for rule in store.rules().unwrap() {
            store.delete_rule(rule.id).unwrap();
        }
        assert!(store.rules().unwrap().is_empty());
    }

    #[test]
    fn crud_and_order() {
        let store = RetentionStore::open_in_memory().unwrap();
        let draft = RuleDraft {
            enabled: true,
            kind: ItemKind::Import,
            conditions: Conditions {
                min_size_bytes: Some(10),
                ..Default::default()
            },
            action: Action::Keep,
        };
        let id = store.add_rule(&draft).unwrap();
        let rules = store.rules().unwrap();
        assert_eq!(rules.last().unwrap().id, id);
        store.move_rule(id, -100).unwrap();
        assert_eq!(store.rules().unwrap()[0].id, id);
        let mut changed = draft.clone();
        changed.action = Action::DeleteAfter { secs: 60 };
        store.update_rule(id, &changed).unwrap();
        assert_eq!(
            store.rules().unwrap()[0].action,
            Action::DeleteAfter { secs: 60 }
        );
        store.delete_rule(id).unwrap();
        let positions: Vec<i64> = store.rules().unwrap().iter().map(|r| r.position).collect();
        assert_eq!(
            positions,
            (0..default_rules().len() as i64).collect::<Vec<_>>()
        );
    }

    #[test]
    fn locks() {
        let store = RetentionStore::open_in_memory().unwrap();
        assert!(!store.is_locked("a").unwrap());
        store
            .set_locked("a", Some(ItemKind::Dictation), true)
            .unwrap();
        assert!(store.is_locked("a").unwrap());
        store.set_locked("a", None, false).unwrap();
        assert!(!store.is_locked("a").unwrap());
    }

    #[test]
    fn invalid_drafts() {
        let store = RetentionStore::open_in_memory().unwrap();
        let bad = RuleDraft {
            enabled: true,
            kind: ItemKind::Dictation,
            conditions: Conditions {
                min_duration_ms: Some(10),
                max_duration_ms: Some(5),
                ..Default::default()
            },
            action: Action::Keep,
        };
        assert!(store.add_rule(&bad).is_err());
    }
}
