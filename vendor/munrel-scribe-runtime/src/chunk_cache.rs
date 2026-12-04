// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Scribe chunks normalized while the user is still dictating.
//!
//! Scribe handles every [`request_chunks`](crate::runtime::request_chunks)
//! chunk independently, at temperature 0: the same prompt gives the same
//! output. So a chunk whose boundaries can no longer change may be normalized
//! during the dictation and filed here, keyed by its exact prompt; at Stop the
//! unchanged pipeline finds it already done. A wrong prediction (the final text
//! differs from what was committed) is only a cache miss: the chunk is computed
//! as before, so the final text can never differ from the no-cache path.
//!
//! Pure logic, no model: the stable-chunk rule and the cache are tested here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use crate::runtime::request_chunks;
use crate::{ScribeOutcome, ScribeRequest};

/// Longest chunk list one take can file: far above a real dictation
/// (1 200 bytes ≈ 95 s of speech, so 64 chunks ≈ 100 minutes).
pub const CACHE_CAPACITY: usize = 64;

/// The exact prompt of one chunk: control line, language, `[Terms: …]` line
/// and text. Everything that shapes the output (and the guard's verdict) is in it.
pub fn chunk_key(request: &ScribeRequest) -> String {
    request.user_prompt()
}

/// The chunks of `committed` whose text is final: every chunk but the last.
///
/// `request_chunks` only reads the 1 200 bytes after a chunk's start, so a
/// chunk followed by another one is decided by text that is already known;
/// text appended later can only extend the last chunk. Blank chunks are
/// dropped (they are never sent to the model).
pub fn stable_chunks(committed: &str) -> Vec<&str> {
    let mut chunks = request_chunks(committed);
    chunks.pop();
    chunks
        .into_iter()
        .map(|(text, _separator)| text)
        .filter(|text| !text.trim().is_empty())
        .collect()
}

/// Bounded map of finished chunks. Rejections by the guard are results like
/// the others (the "one rejected chunk keeps the whole take raw" rule then
/// applies at Stop exactly as it would have). Errors are never filed.
pub struct ChunkCache {
    inner: Mutex<CacheInner>,
    capacity: usize,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, ScribeOutcome>,
    /// Insertion order, oldest first, for eviction.
    order: VecDeque<String>,
}

impl ChunkCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
            capacity: capacity.max(1),
        }
    }

    pub fn get(&self, key: &str) -> Option<ScribeOutcome> {
        self.lock().entries.get(key).cloned()
    }

    pub fn insert(&self, key: String, outcome: ScribeOutcome) {
        let mut inner = self.lock();
        if inner.entries.insert(key.clone(), outcome).is_none() {
            inner.order.push_back(key);
        }
        while inner.entries.len() > self.capacity {
            match inner.order.pop_front() {
                Some(oldest) => {
                    inner.entries.remove(&oldest);
                }
                None => break,
            }
        }
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for ChunkCache {
    fn default() -> Self {
        Self::new(CACHE_CAPACITY)
    }
}

/// Which stable chunks of a growing take were already handed out, so each is
/// scheduled once however often the committed text is re-examined.
#[derive(Default)]
pub struct ChunkPlan {
    scheduled: HashSet<String>,
}

impl ChunkPlan {
    pub fn new() -> Self {
        Self::default()
    }

    /// The stable chunks of `committed` not handed out yet, in order.
    pub fn next_chunks(&mut self, committed: &str) -> Vec<String> {
        stable_chunks(committed)
            .into_iter()
            .filter(|chunk| self.scheduled.insert((*chunk).to_owned()))
            .map(str::to_owned)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::INPUT_BUDGET_BYTES;

    fn sentence(index: usize) -> String {
        format!("Phrase numéro {index} de la dictée, avec assez de mots pour peser. ")
    }

    fn dictation(bytes: usize) -> String {
        let mut text = String::new();
        let mut index = 0;
        while text.len() < bytes {
            text.push_str(&sentence(index));
            index += 1;
        }
        text.trim_end().to_owned()
    }

    #[test]
    fn a_take_under_one_budget_has_no_stable_chunk() {
        assert!(stable_chunks("").is_empty());
        assert!(stable_chunks("Bonjour.").is_empty());
        // `dictation` overshoots by up to one sentence: stay clearly under.
        let under = dictation(INPUT_BUDGET_BYTES - 200);
        assert!(under.len() <= INPUT_BUDGET_BYTES);
        assert!(stable_chunks(&under).is_empty());
        // Just over the budget the first chunk is closed, the rest is the last.
        let over = dictation(INPUT_BUDGET_BYTES + 100);
        assert!(over.len() > INPUT_BUDGET_BYTES);
        assert_eq!(stable_chunks(&over).len(), 1);
    }

    #[test]
    fn stable_chunks_are_exactly_the_non_last_chunks_of_the_final_text() {
        let full = dictation(4 * INPUT_BUDGET_BYTES);
        let all = request_chunks(&full);
        assert!(all.len() >= 3);
        // Whatever prefix of the take was known, its stable chunks are the
        // leading chunks of the final text's own splitting.
        let mut cut = INPUT_BUDGET_BYTES + 1;
        while cut < full.len() {
            while !full.is_char_boundary(cut) {
                cut += 1;
            }
            let known = &full[..cut];
            let stable = stable_chunks(known);
            for (i, chunk) in stable.iter().enumerate() {
                assert_eq!(*chunk, all[i].0, "prefix of {cut} bytes, chunk {i}");
            }
            cut += 97;
        }
    }

    #[test]
    fn the_plan_hands_out_each_chunk_once_as_the_take_grows() {
        let full = dictation(4 * INPUT_BUDGET_BYTES);
        let mut plan = ChunkPlan::new();
        let mut seen: Vec<String> = Vec::new();
        let mut cut = 0;
        while cut < full.len() {
            cut = (cut + 150).min(full.len());
            while !full.is_char_boundary(cut) {
                cut += 1;
            }
            seen.extend(plan.next_chunks(&full[..cut]));
        }
        assert!(plan.next_chunks(&full).is_empty());
        let expected: Vec<String> = stable_chunks(&full)
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn the_key_covers_control_language_terms_and_text() {
        let base = ScribeRequest::for_language("bonjour", "fr");
        let key = chunk_key(&base);
        assert_ne!(
            key,
            chunk_key(&ScribeRequest::for_language("bonjour", "en"))
        );
        assert_ne!(
            key,
            chunk_key(&ScribeRequest::for_language("bonsoir", "fr"))
        );
        assert_ne!(key, chunk_key(&base.clone().with_terms(["Munrel"])));
        let mut formal = base.clone();
        formal.control.styling = crate::Styling::Formal;
        assert_ne!(key, chunk_key(&formal));
        assert_eq!(
            key,
            chunk_key(&ScribeRequest::for_language("bonjour", "fr"))
        );
    }

    fn outcome(text: &str) -> ScribeOutcome {
        ScribeOutcome::accepted(text.to_owned(), Vec::new())
    }

    #[test]
    fn the_cache_returns_what_was_filed_and_evicts_the_oldest() {
        let cache = ChunkCache::new(2);
        assert!(cache.is_empty());
        cache.insert("a".into(), outcome("A"));
        cache.insert("b".into(), outcome("B"));
        assert_eq!(cache.get("a").map(|o| o.output), Some("A".into()));
        cache.insert("c".into(), outcome("C"));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("a").is_none());
        assert!(cache.get("b").is_some() && cache.get("c").is_some());
        // Re-filing a key neither duplicates nor evicts.
        cache.insert("c".into(), outcome("C2"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("c").map(|o| o.output), Some("C2".into()));
    }

    #[test]
    fn a_rejection_is_a_cacheable_result() {
        let cache = ChunkCache::default();
        cache.insert(
            "k".into(),
            ScribeOutcome::rejected("brut".into(), Vec::new()),
        );
        let hit = cache.get("k").unwrap();
        assert!(hit.fallback);
        assert_eq!(hit.output, "brut");
    }
}
