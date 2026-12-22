// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Once-per-capture memo of preset suggestions.
//!
//! The suggestion is asked from several places for the same capture — the
//! automatic trigger when processing ends, then the notch, the Result panel
//! and the Capture space, each in its own webview. They must share ONE decision-model
//! call, and none of them may show a suggestion computed on text the capture
//! no longer has.
//!
//! So an entry is keyed by the capture (history id) and *validated* by a
//! fingerprint of the text it was computed on: an edited capture misses, the
//! old answer is dropped. Concurrent callers on the same key and text await
//! the same computation. An answer the caller deems not worth remembering
//! (decision model unavailable, run failed) is evicted so a later request retries.
//!
//! Pure: no Tauri, no I/O — the computation is injected.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

/// Captures remembered at once; the oldest is forgotten first.
const CAPACITY: usize = 64;

/// What identifies a text for staleness: whitespace-trimmed, so a trailing
/// newline added by an editor does not count as an edit.
pub fn text_fingerprint(text: &str) -> String {
    hex::encode(Sha256::digest(text.trim().as_bytes()))
}

struct Slot<V> {
    fingerprint: String,
    cell: Arc<OnceCell<V>>,
}

struct Inner<V> {
    slots: HashMap<String, Slot<V>>,
    /// Insertion order of the keys in `slots`, oldest first.
    order: VecDeque<String>,
}

pub struct SuggestionCache<V> {
    inner: Mutex<Inner<V>>,
}

impl<V> Default for SuggestionCache<V> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                slots: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }
}

impl<V: Clone> SuggestionCache<V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The answer for `key` on `text`: the remembered one, the one being
    /// computed right now, or `compute()`'s. `remember` decides whether a
    /// freshly computed answer stays (a failed run must not).
    pub async fn get_or_compute<F, Fut>(
        &self,
        key: &str,
        text: &str,
        remember: impl Fn(&V) -> bool,
        compute: F,
    ) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        let fingerprint = text_fingerprint(text);
        let cell = self.slot(key, &fingerprint);
        let value = cell.get_or_init(compute).await.clone();
        if !remember(&value) {
            self.evict_if_current(key, &cell);
        }
        value
    }

    /// The remembered answer, without computing: `None` when there is none,
    /// it is still being computed, or the text changed since.
    pub fn peek(&self, key: &str, text: &str) -> Option<V> {
        let fingerprint = text_fingerprint(text);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .slots
            .get(key)
            .filter(|slot| slot.fingerprint == fingerprint)
            .and_then(|slot| slot.cell.get().cloned())
    }

    /// Forget a capture (deleted, or its suggestion was applied).
    pub fn forget(&self, key: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.slots.remove(key).is_some() {
            inner.order.retain(|k| k != key);
        }
    }

    fn slot(&self, key: &str, fingerprint: &str) -> Arc<OnceCell<V>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = inner.slots.get(key) {
            if slot.fingerprint == fingerprint {
                return slot.cell.clone();
            }
        }
        // New capture, or the text changed: a fresh cell. A computation still
        // running on the old text finishes into a cell nobody reads.
        let cell = Arc::new(OnceCell::new());
        if inner
            .slots
            .insert(
                key.to_string(),
                Slot {
                    fingerprint: fingerprint.to_string(),
                    cell: cell.clone(),
                },
            )
            .is_some()
        {
            inner.order.retain(|k| k != key);
        }
        inner.order.push_back(key.to_string());
        while inner.order.len() > CAPACITY {
            if let Some(oldest) = inner.order.pop_front() {
                inner.slots.remove(&oldest);
            }
        }
        cell
    }

    fn evict_if_current(&self, key: &str, cell: &Arc<OnceCell<V>>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = inner
            .slots
            .get(key)
            .is_some_and(|slot| Arc::ptr_eq(&slot.cell, cell));
        if current {
            inner.slots.remove(key);
            inner.order.retain(|k| k != key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn count_call(
        cache: &SuggestionCache<String>,
        calls: &Arc<AtomicUsize>,
        key: &str,
        text: &str,
    ) -> String {
        let calls = calls.clone();
        cache
            .get_or_compute(
                key,
                text,
                |_| true,
                || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    "proposal".to_string()
                },
            )
            .await
    }

    #[tokio::test]
    async fn the_same_capture_and_text_computes_once() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            count_call(&cache, &calls, "h1", "bonjour").await,
            "proposal"
        );
        assert_eq!(
            count_call(&cache, &calls, "h1", "bonjour").await,
            "proposal"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_computation() {
        let cache = Arc::new(SuggestionCache::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let ask = |cache: Arc<SuggestionCache<String>>, calls: Arc<AtomicUsize>| async move {
            cache
                .get_or_compute(
                    "h1",
                    "bonjour",
                    |_| true,
                    || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        "proposal".to_string()
                    },
                )
                .await
        };
        let (a, b, c) = tokio::join!(
            ask(cache.clone(), calls.clone()),
            ask(cache.clone(), calls.clone()),
            ask(cache.clone(), calls.clone()),
        );
        assert_eq!(
            (a.as_str(), b.as_str(), c.as_str()),
            ("proposal", "proposal", "proposal")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_edited_capture_is_computed_again_and_the_old_answer_is_gone() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        count_call(&cache, &calls, "h1", "bonjour").await;
        assert_eq!(cache.peek("h1", "bonjour").as_deref(), Some("proposal"));
        assert_eq!(cache.peek("h1", "bonjour tout le monde"), None);
        count_call(&cache, &calls, "h1", "bonjour tout le monde").await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The first text no longer matches the slot.
        assert_eq!(cache.peek("h1", "bonjour"), None);
    }

    #[tokio::test]
    async fn surrounding_whitespace_is_not_an_edit() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        count_call(&cache, &calls, "h1", "bonjour").await;
        count_call(&cache, &calls, "h1", "  bonjour\n").await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_answer_not_worth_remembering_is_retried() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let calls = calls.clone();
            cache
                .get_or_compute(
                    "h1",
                    "bonjour",
                    |v: &String| v != "failed",
                    || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "failed".to_string()
                    },
                )
                .await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.peek("h1", "bonjour"), None);
    }

    #[tokio::test]
    async fn forget_drops_a_capture() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        count_call(&cache, &calls, "h1", "bonjour").await;
        cache.forget("h1");
        count_call(&cache, &calls, "h1", "bonjour").await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_oldest_capture_is_forgotten_past_capacity() {
        let cache = SuggestionCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        for i in 0..=CAPACITY {
            count_call(&cache, &calls, &format!("h{i}"), "texte").await;
        }
        assert_eq!(cache.peek("h0", "texte"), None);
        assert_eq!(
            cache.peek(&format!("h{CAPACITY}"), "texte").as_deref(),
            Some("proposal")
        );
    }
}
