// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The title the AI gave a record in the same call as a preset run
//! (2026-12-05): kept in the entry (`generatedTitle`), read after the user's
//! own title (`artifact.title`) and before the dictated words' first line.

use serde_json::{json, Value};

use crate::{HistoryDb, Result};

pub(crate) const KEY: &str = "generatedTitle";

impl HistoryDb {
    /// Record `id` has no title yet: neither the user's nor a generated one
    /// (the next AI call on it may name it). `false` for an unknown record.
    pub fn wants_generated_title(&self, id: &str) -> Result<bool> {
        let Some((entry, artifact)) = self.load(id)? else {
            return Ok(false);
        };
        Ok(blank(&artifact, "title") && blank(&entry, KEY))
    }

    /// Keeps `title` as the record's generated title, unless the user named
    /// it meanwhile. A blank title is ignored.
    pub fn set_generated_title(&self, id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        let Some((_, artifact)) = self.load(id)? else {
            return Ok(());
        };
        if !blank(&artifact, "title") {
            return Ok(());
        }
        self.persist_with(id, |entry, _| entry[KEY] = json!(title))
    }
}

fn blank(v: &Value, key: &str) -> bool {
    v.get(key)
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
}
