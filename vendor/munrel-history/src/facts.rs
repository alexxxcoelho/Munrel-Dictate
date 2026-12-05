// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What Remember journals about each take (lot R3): when it happened, how
//! long it lasted, which kind of take it is, how many words — **never the
//! text**. The journal points back at the entry by its id.

use chrono::{DateTime, Duration, Utc};
use rusqlite::params;

use crate::record::group_of;
use crate::{Group, HistoryDb, Result};

/// One completed take, as facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeFact {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub group: Group,
    /// The mode it ran in (« Dictée », « Mail »…), as stored.
    pub mode: String,
    pub duration_ms: u64,
    pub words: usize,
}

/// Rows read at most per call.
const FACTS_MAX: usize = 2000;

impl HistoryDb {
    /// Completed takes created at or after `since`, oldest first.
    pub fn takes_since(&self, since: DateTime<Utc>) -> Result<Vec<TakeFact>> {
        let conn = self.ro()?;
        // `created_at` is RFC 3339 text; offsets may differ between writers, so
        // the SQL bound is a day early and the exact cut is made on the parsed
        // instant.
        let coarse = (since - Duration::days(1)).to_rfc3339();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, created_at, mode, \
                COALESCE(json_extract(json, '$.recordType'), json_extract(json, '$.record_type')), \
                (COALESCE(json_array_length(artifact_json, '$.audioStems'), 0) > 0 \
                 OR COALESCE(json_array_length(artifact_json, '$.speakers'), 0) > 0), \
                COALESCE(NULLIF(raw_text, ''), text), \
                COALESCE(json_extract(json, '$.duration'), 0) \
             FROM entries WHERE status = 'completed' AND trim(text) <> '' AND created_at >= ?1 \
             ORDER BY created_at, id LIMIT {FACTS_MAX}"
        ))?;
        let rows = stmt.query_map(params![coarse], |r| {
            let mode: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let record_type: Option<String> = r.get::<_, Option<String>>(3).unwrap_or(None);
            let is_meeting: bool = r.get::<_, i64>(4)? != 0;
            let raw: String = r.get::<_, Option<String>>(5)?.unwrap_or_default();
            let duration: i64 = r.get::<_, Option<i64>>(6).unwrap_or(None).unwrap_or(0);
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                group_of(&mode, record_type.as_deref(), is_meeting, &raw),
                mode,
                duration.max(0) as u64,
                raw.split_whitespace().count(),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, created_at, group, mode, duration_ms, words) = row?;
            let Ok(at) = DateTime::parse_from_rfc3339(&created_at) else {
                continue;
            };
            let created_at = at.with_timezone(&Utc);
            if created_at >= since {
                out.push(TakeFact {
                    id,
                    created_at,
                    group,
                    mode,
                    duration_ms,
                    words,
                });
            }
        }
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_since_gives_facts_not_text_and_cuts_on_the_instant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE entries (id TEXT PRIMARY KEY, created_at TEXT, mode TEXT, status TEXT, \
                 text TEXT, raw_text TEXT, json TEXT, artifact_json TEXT);",
            )
            .unwrap();
            let rows = [
                (
                    "old",
                    "2026-12-03T23:00:00Z",
                    "Dictée",
                    "completed",
                    "trop tôt",
                    "{}",
                ),
                // 01:00+02:00 is 23:00Z the day before: before the bound.
                (
                    "tz",
                    "2026-12-04T01:00:00+02:00",
                    "Dictée",
                    "completed",
                    "fuseau",
                    "{}",
                ),
                (
                    "d1",
                    "2026-12-04T09:00:00Z",
                    "Dictée",
                    "completed",
                    "trois mots ici",
                    r#"{"duration":4200}"#,
                ),
                (
                    "a1",
                    "2026-12-04T10:00:00Z",
                    "assistant",
                    "completed",
                    "une question",
                    "{}",
                ),
                (
                    "rec",
                    "2026-12-04T11:00:00Z",
                    "Dictée",
                    "recording",
                    "en cours",
                    "{}",
                ),
            ];
            for (id, at, mode, status, text, json) in rows {
                conn.execute(
                    "INSERT INTO entries VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, '{}')",
                    params![id, at, mode, status, text, json],
                )
                .unwrap();
            }
        }
        let db = HistoryDb::open(&path, dir.path()).unwrap();
        let since = DateTime::parse_from_rfc3339("2026-12-04T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let got = db.takes_since(since).unwrap();
        assert_eq!(
            got.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["d1", "a1"]
        );
        assert_eq!(got[0].group, Group::Dictation);
        assert_eq!(got[0].duration_ms, 4200);
        assert_eq!(got[0].words, 3);
        assert_eq!(got[1].group, Group::Ask);
    }
}
