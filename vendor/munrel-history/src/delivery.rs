// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What happened to a dictation once it was written: where it went and how
//! long it took to get there.
//!
//! The take is saved as soon as its text is ready; the paste comes after. The
//! host calls [`HistoryDb::note_delivery`] once it knows the result, so the
//! record page and the weekly dashboard can show the target app and the
//! latency from the release of the key to the paste.

use serde_json::{json, Value};

use crate::{HistoryDb, Result};

/// The outcome of delivering a take's text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Delivery {
    /// The app the text was pasted into (its display name), when known.
    pub target_app: Option<String>,
    /// From the end of the take (key released, Stop) to the text pasted or
    /// copied, in milliseconds. `None` when nothing was delivered.
    pub latency_ms: Option<u64>,
    /// The text reached the clipboard or the target app.
    pub delivered: bool,
}

/// Entry keys written by [`HistoryDb::note_delivery`] (camelCase, like the
/// rest of the entry).
pub const TARGET_APP_KEY: &str = "targetApp";
pub const LATENCY_KEY: &str = "deliveryLatencyMs";
pub const DELIVERED_KEY: &str = "delivered";

/// Writes `delivery` into `entry` (pure: the stored JSON object).
pub fn apply(entry: &mut Value, delivery: &Delivery) {
    let target = delivery
        .target_app
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    entry[TARGET_APP_KEY] = target.map_or(Value::Null, |name| json!(name));
    entry[LATENCY_KEY] = delivery.latency_ms.map_or(Value::Null, |ms| json!(ms));
    entry[DELIVERED_KEY] = json!(delivery.delivered);
}

/// The delivery stored on an entry (absent keys read as unknown).
pub fn read(entry: &Value) -> Delivery {
    Delivery {
        target_app: entry
            .get(TARGET_APP_KEY)
            .and_then(Value::as_str)
            .map(str::to_owned),
        latency_ms: entry.get(LATENCY_KEY).and_then(Value::as_u64),
        delivered: entry
            .get(DELIVERED_KEY)
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

impl HistoryDb {
    /// Records where take `id` went and how long it took.
    pub fn note_delivery(&self, id: &str, delivery: &Delivery) -> Result<()> {
        self.persist_with(id, |entry, _| apply(entry, delivery))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delivery_round_trips_through_the_entry() {
        let mut entry = json!({ "id": "a", "text": "Bonjour." });
        let delivery = Delivery {
            target_app: Some(" Mail ".into()),
            latency_ms: Some(420),
            delivered: true,
        };
        apply(&mut entry, &delivery);
        assert_eq!(entry["targetApp"], "Mail");
        assert_eq!(entry["deliveryLatencyMs"], 420);
        assert_eq!(
            read(&entry),
            Delivery {
                target_app: Some("Mail".into()),
                latency_ms: Some(420),
                delivered: true
            }
        );
        assert_eq!(entry["text"], "Bonjour.", "the rest of the entry is kept");
    }

    #[test]
    fn nothing_delivered_clears_the_figures() {
        let mut entry = json!({ "targetApp": "Mail", "deliveryLatencyMs": 300 });
        apply(
            &mut entry,
            &Delivery {
                target_app: Some("  ".into()),
                latency_ms: None,
                delivered: false,
            },
        );
        assert_eq!(read(&entry), Delivery::default());
    }
}
