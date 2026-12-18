//! A bounded, deduplicated history of entries.

use std::{
    collections::{HashMap, VecDeque, hash_map},
    sync::Arc,
};

use super::{
    Entry, EntryId, Payloads,
    entry::{payload_key, payloads_byte_size},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PayloadRef {
    bytes: usize,
    refs: usize,
}

#[derive(Debug)]
pub struct History {
    entries: VecDeque<Arc<Entry>>,
    /// Reference counts for live non-empty payload allocations currently held
    /// by `entries`, keyed by allocation address. Excludes MIME names, `Arc`
    /// control blocks, and container metadata.
    payloads: HashMap<usize, PayloadRef>,
    total_bytes: usize,
    capacity: usize,
    max_bytes: usize,
    next_id: EntryId,
}

impl History {
    /// Creates a history bounded only by entry count (`capacity`).
    pub fn new(capacity: usize) -> Self {
        Self::with_max_bytes(capacity, usize::MAX)
    }

    /// Creates a history bounded by both entry count (`capacity`) and unique
    /// retained payload bytes (`max_bytes`). Zero for either bound retains no
    /// entries in history while still handing out detached entries.
    pub fn with_max_bytes(capacity: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            payloads: HashMap::new(),
            total_bytes: 0,
            capacity,
            max_bytes,
            next_id: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Unique payload bytes currently retained in history, counting any
    /// allocation shared across MIME aliases or entries once. Excludes MIME
    /// metadata, `Arc` control blocks, container overhead, and total process
    /// RSS.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Stores `mimes` as the newest entry. Identical content already in the
    /// history is moved to the front instead of stored twice. Entries larger
    /// than the byte budget (or when either limit is zero) are returned without
    /// altering the existing history.
    pub fn record(&mut self, mimes: Payloads) -> Arc<Entry> {
        self.record_tracked(mimes).0
    }

    /// Like [`Self::record`], also reporting whether the retained history
    /// changed (inserted, reordered, or evicted).
    pub(crate) fn record_tracked(&mut self, mimes: Payloads) -> (Arc<Entry>, bool) {
        if self.capacity == 0 || self.max_bytes == 0 {
            return (self.detached(mimes), false);
        }
        let entry_bytes = payloads_byte_size(&mimes);
        if entry_bytes > self.max_bytes {
            let entry = self.detached(mimes);
            log::debug!(
                "entry {} ({entry_bytes} bytes) exceeds the {}-byte history budget; not retaining in history",
                entry.id,
                self.max_bytes
            );
            return (entry, false);
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.has_payloads(&mimes))
        {
            if index == 0
                && let Some(front) = self.entries.front()
            {
                return (Arc::clone(front), false);
            }
            if let Some(entry) = self.entries.remove(index) {
                self.entries.push_front(Arc::clone(&entry));
                return (entry, true);
            }
        }
        let entry = self.detached(mimes);
        self.account(&entry);
        self.entries.push_front(Arc::clone(&entry));
        self.evict();
        (entry, true)
    }

    /// An entry with a fresh id that is not kept in the history.
    pub fn detached(&mut self, mimes: Payloads) -> Arc<Entry> {
        let id = self.next_id;
        self.next_id += 1;
        Arc::new(Entry { id, mimes })
    }

    /// Moves entry `id` to the front.
    pub fn promote(&mut self, id: EntryId) -> Option<Arc<Entry>> {
        let entry = self.entries.remove(self.position(id)?)?;
        self.entries.push_front(Arc::clone(&entry));
        Some(entry)
    }

    pub fn get(&self, id: EntryId) -> Option<&Arc<Entry>> {
        self.entries.get(self.position(id)?)
    }

    pub fn remove(&mut self, id: EntryId) -> Option<Arc<Entry>> {
        let entry = self.entries.remove(self.position(id)?)?;
        self.unaccount(&entry);
        Some(entry)
    }

    pub fn clear(&mut self) {
        self.payloads.clear();
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Entry>> {
        self.entries.iter()
    }

    fn position(&self, id: EntryId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id == id)
    }

    fn account(&mut self, entry: &Entry) {
        for (_, payload) in &entry.mimes {
            if payload.is_empty() {
                continue;
            }
            match self.payloads.entry(payload_key(payload)) {
                hash_map::Entry::Occupied(mut slot) => {
                    slot.get_mut().refs += 1;
                }
                hash_map::Entry::Vacant(slot) => {
                    let bytes = payload.len();
                    slot.insert(PayloadRef { bytes, refs: 1 });
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                }
            }
        }
    }

    fn unaccount(&mut self, entry: &Entry) {
        for (_, payload) in &entry.mimes {
            if payload.is_empty() {
                continue;
            }
            match self.payloads.entry(payload_key(payload)) {
                hash_map::Entry::Occupied(mut slot) => {
                    let info = slot.get_mut();
                    debug_assert!(info.refs > 0);
                    info.refs -= 1;
                    if info.refs == 0 {
                        let bytes = info.bytes;
                        slot.remove();
                        debug_assert!(self.total_bytes >= bytes);
                        self.total_bytes = self.total_bytes.saturating_sub(bytes);
                    }
                }
                hash_map::Entry::Vacant(_) => {
                    debug_assert!(false, "unaccounting payload that was never accounted");
                }
            }
        }
    }

    fn evict(&mut self) {
        while self.entries.len() > self.capacity || self.total_bytes > self.max_bytes {
            let Some(evicted) = self.entries.pop_back() else {
                break;
            };
            self.unaccount(&evicted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Payloads {
        vec![("text/plain".into(), Arc::from(value.as_bytes()))]
    }

    fn sized(byte: u8, len: usize) -> Payloads {
        vec![(
            "application/octet-stream".into(),
            Arc::from(vec![byte; len]),
        )]
    }

    fn ids(history: &History) -> Vec<EntryId> {
        history.iter().map(|entry| entry.id).collect()
    }

    fn recomputed_unique_bytes(history: &History) -> usize {
        let mut seen = std::collections::HashSet::new();
        history
            .iter()
            .flat_map(|entry| entry.mimes.iter())
            .filter(|(_, payload)| !payload.is_empty() && seen.insert(payload_key(payload)))
            .map(|(_, payload)| payload.len())
            .sum()
    }

    #[test]
    fn oldest_entries_are_evicted() {
        let mut history = History::new(2);
        for value in ["a", "b", "c"] {
            history.record(text(value));
        }
        assert_eq!(ids(&history), [3, 2]);
        assert_eq!(history.total_bytes(), 2);
    }

    #[test]
    fn byte_budget_evicts_oldest_entries_first() {
        let mut history = History::with_max_bytes(10, 100);
        history.record(sized(1, 40));
        history.record(sized(2, 40));
        assert_eq!(history.total_bytes(), 80);
        assert_eq!(ids(&history), [2, 1]);

        history.record(sized(3, 30));
        assert_eq!(ids(&history), [3, 2]);
        assert_eq!(history.total_bytes(), 70);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

        // Exact-fit boundary keeps both entries without extra eviction.
        history.record(sized(4, 30));
        assert_eq!(ids(&history), [4, 3, 2]);
        assert_eq!(history.total_bytes(), 100);

        // One byte over triggers eviction of the oldest entry (id 2, 40 bytes).
        history.record(sized(5, 1));
        assert_eq!(ids(&history), [5, 4, 3]);
        assert_eq!(history.total_bytes(), 61);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));
    }

    #[test]
    fn single_large_entry_can_evict_multiple_older_entries() {
        let mut history = History::with_max_bytes(10, 100);
        for byte in 1..=5 {
            history.record(sized(byte, 20));
        }
        assert_eq!(history.total_bytes(), 100);
        assert_eq!(history.len(), 5);

        history.record(sized(6, 75));
        assert_eq!(ids(&history), [6, 5]);
        assert_eq!(history.total_bytes(), 95);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));
    }

    #[test]
    fn oversized_entry_is_not_stored_and_preserves_existing_history() {
        let mut history = History::with_max_bytes(10, 100);
        history.record(sized(1, 40));
        history.record(sized(2, 40));

        let (oversized, changed) = history.record_tracked(sized(3, 101));
        assert_eq!(oversized.id, 3);
        assert!(!changed);
        assert_eq!(ids(&history), [2, 1]);
        assert_eq!(history.total_bytes(), 80);
        assert!(history.get(3).is_none());
    }

    #[test]
    fn zero_byte_budget_keeps_nothing_but_still_hands_out_entries() {
        let mut history = History::with_max_bytes(10, 0);
        let (entry, changed) = history.record_tracked(text("a"));
        assert_eq!(entry.id, 1);
        assert!(!changed);
        assert!(history.is_empty());
        assert_eq!(history.total_bytes(), 0);

        let (empty, changed) = history.record_tracked(vec![("text/plain".into(), Arc::from([]))]);
        assert_eq!(empty.id, 2);
        assert!(!changed);
        assert!(history.is_empty());
        assert_eq!(history.total_bytes(), 0);
    }

    #[test]
    fn shared_mimes_within_entry_are_not_double_counted() {
        let mut history = History::with_max_bytes(10, 100);
        let shared: Arc<[u8]> = Arc::from(vec![b'x'; 60]);
        let payloads = vec![
            ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
            ("text/html".into(), Arc::from(vec![b'h'; 30])),
            ("UTF8_STRING".into(), shared),
        ];
        let (entry, changed) = history.record_tracked(payloads);
        assert!(changed);
        assert_eq!(ids(&history), [entry.id]);
        assert_eq!(history.total_bytes(), 90);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

        history.remove(entry.id);
        assert_eq!(history.total_bytes(), 0);
        assert!(history.payloads.is_empty());
    }

    #[test]
    fn shared_payload_across_entries_is_counted_once_until_last_owner_evicts() {
        let mut history = History::with_max_bytes(10, 100);
        let shared: Arc<[u8]> = Arc::from(vec![b's'; 60]);

        let e1 = history.record(vec![("text/plain".into(), Arc::clone(&shared))]);
        let e2 = history.record(vec![
            ("text/html".into(), Arc::clone(&shared)),
            ("image/png".into(), Arc::from(vec![b'p'; 40])),
        ]);
        assert_eq!(ids(&history), [e2.id, e1.id]);
        assert_eq!(history.total_bytes(), 100);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

        // Removing the older entry keeps `shared` accounted because e2 still holds it.
        history.remove(e1.id);
        assert_eq!(history.total_bytes(), 100);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

        // Re-insert an older holder, then force eviction past both entries.
        let e3 = history.record(vec![("text/plain".into(), Arc::clone(&shared))]);
        assert_eq!(history.total_bytes(), 100);
        let e4 = history.record(sized(9, 20));
        // Popping e2 frees only the 40-byte PNG (shared is still in e3),
        // leaving 60 + 20 = 80 <= 100!
        assert_eq!(ids(&history), [e4.id, e3.id]);
        assert_eq!(history.total_bytes(), 80);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

        // Now force eviction of e3, freeing the last reference to `shared`.
        let e5 = history.record(sized(10, 30));
        assert_eq!(ids(&history), [e5.id, e4.id]);
        assert_eq!(history.total_bytes(), 50);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));
    }

    #[test]
    fn duplicate_sharing_existing_payload_still_respects_own_oversized_check() {
        let mut history = History::with_max_bytes(10, 100);
        let shared: Arc<[u8]> = Arc::from(vec![b'a'; 60]);
        history.record(vec![("text/plain".into(), Arc::clone(&shared))]);

        let oversized = vec![
            ("text/html".into(), shared),
            ("image/png".into(), Arc::from(vec![b'b'; 50])),
        ];
        let (entry, changed) = history.record_tracked(oversized);
        assert!(!changed);
        assert!(history.get(entry.id).is_none());
        assert_eq!(history.total_bytes(), 60);
    }

    #[test]
    fn oversized_duplicate_with_separate_allocations_does_not_promote_or_alter_history() {
        let mut history = History::with_max_bytes(10, 100);
        let shared: Arc<[u8]> = Arc::from(vec![b's'; 60]);
        let retained_shared = history.record(vec![
            ("text/plain".into(), Arc::clone(&shared)),
            ("text/html".into(), shared),
        ]);
        let second = history.record(vec![("image/png".into(), Arc::from(vec![b'p'; 10]))]);
        assert_eq!(ids(&history), [second.id, retained_shared.id]);
        assert_eq!(history.total_bytes(), 70);

        // Same MIME names and byte contents, but two separate 60-byte allocations (120 > 100).
        let unshared = vec![
            ("text/plain".into(), Arc::from(vec![b's'; 60])),
            ("text/html".into(), Arc::from(vec![b's'; 60])),
        ];
        let (detached, changed) = history.record_tracked(unshared);
        assert!(!changed);
        assert_eq!(detached.id, 3);
        assert!(!Arc::ptr_eq(&detached, &retained_shared));
        assert!(history.get(detached.id).is_none());
        assert_eq!(ids(&history), [second.id, retained_shared.id]);
        assert_eq!(history.total_bytes(), 70);

        // A fitting duplicate promotes the retained entry without advancing next_id.
        let fitting_shared: Arc<[u8]> = Arc::from(vec![b's'; 60]);
        let (promoted, changed) = history.record_tracked(vec![
            ("text/plain".into(), Arc::clone(&fitting_shared)),
            ("text/html".into(), fitting_shared),
        ]);
        assert!(changed);
        assert!(Arc::ptr_eq(&promoted, &retained_shared));
        assert_eq!(ids(&history), [retained_shared.id, second.id]);
        assert_eq!(history.total_bytes(), 70);

        let next = history.record(sized(9, 10));
        assert_eq!(next.id, 4);
        assert_eq!(ids(&history), [4, retained_shared.id, second.id]);
        assert_eq!(history.total_bytes(), 80);
    }

    #[test]
    fn identical_content_bumps_instead_of_duplicating() {
        let mut history = History::with_max_bytes(10, 10);
        let first = history.record(text("a"));
        history.record(text("b"));
        let (again, changed) = history.record_tracked(text("a"));
        assert!(changed);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(ids(&history), [1, 2]);
        assert_eq!(history.total_bytes(), 2);

        // Recording the current front entry is a no-op.
        let (still_front, changed) = history.record_tracked(text("a"));
        assert!(!changed);
        assert!(Arc::ptr_eq(&first, &still_front));
        assert_eq!(ids(&history), [1, 2]);
        assert_eq!(history.total_bytes(), 2);
    }

    #[test]
    fn identical_content_at_full_budget_does_not_evict() {
        let mut history = History::with_max_bytes(10, 100);
        let first = history.record(sized(1, 40));
        history.record(sized(2, 60));
        assert_eq!(history.total_bytes(), 100);

        let (again, changed) = history.record_tracked(sized(1, 40));
        assert!(changed);
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(ids(&history), [1, 2]);
        assert_eq!(history.total_bytes(), 100);
    }

    #[test]
    fn different_mime_sets_are_distinct() {
        let mut history = History::new(10);
        history.record(text("a"));
        history.record(vec![("text/html".into(), Arc::from(&b"a"[..]))]);
        assert_eq!(history.len(), 2);
        // Distinct heap allocations count separately.
        assert_eq!(history.total_bytes(), 2);
    }

    #[test]
    fn zero_capacity_keeps_nothing_but_still_hands_out_entries() {
        let mut history = History::new(0);
        let (entry, changed) = history.record_tracked(text("a"));
        assert_eq!(entry.id, 1);
        assert!(!changed);
        assert_eq!(history.iter().count(), 0);
        assert_eq!(history.total_bytes(), 0);
    }

    #[test]
    fn promote_remove_and_clear() {
        let mut history = History::with_max_bytes(10, 100);
        for value in ["aa", "bbb", "cccc"] {
            history.record(text(value));
        }
        assert_eq!(history.total_bytes(), 9);
        assert_eq!(history.promote(1).map(|entry| entry.id), Some(1));
        assert_eq!(ids(&history), [1, 3, 2]);
        assert_eq!(history.total_bytes(), 9);

        assert!(history.remove(3).is_some());
        assert_eq!(history.total_bytes(), 5);
        assert!(history.remove(3).is_none());
        assert_eq!(ids(&history), [1, 2]);

        history.clear();
        assert!(history.get(1).is_none());
        assert!(history.is_empty());
        assert_eq!(history.total_bytes(), 0);
        assert!(history.payloads.is_empty());
    }

    #[test]
    fn promote_protects_entry_from_next_byte_eviction() {
        let mut history = History::with_max_bytes(10, 100);
        let e1 = history.record(sized(1, 40));
        let e2 = history.record(sized(2, 40));
        assert_eq!(history.promote(e1.id).map(|e| e.id), Some(e1.id));
        assert_eq!(ids(&history), [e1.id, e2.id]);

        let e3 = history.record(sized(3, 40));
        assert_eq!(ids(&history), [e3.id, e1.id]);
        assert_eq!(history.total_bytes(), 80);
    }

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next() as usize) % upper
        }

        fn blob(&mut self, max_len: usize) -> Arc<[u8]> {
            let len = self.gen_range(max_len);
            self.blob_of_len(len)
        }

        fn blob_of_len(&mut self, len: usize) -> Arc<[u8]> {
            let mut data = vec![(self.next() & 0xff) as u8; len];
            if len >= 8 {
                data[..8].copy_from_slice(&self.next().to_le_bytes());
            }
            Arc::from(data)
        }
    }

    fn expected_payload_refs(history: &History) -> HashMap<usize, PayloadRef> {
        let mut expected = HashMap::new();
        for entry in history.iter() {
            for (_, payload) in &entry.mimes {
                if payload.is_empty() {
                    continue;
                }
                expected
                    .entry(payload_key(payload))
                    .and_modify(|info: &mut PayloadRef| info.refs += 1)
                    .or_insert(PayloadRef {
                        bytes: payload.len(),
                        refs: 1,
                    });
            }
        }
        expected
    }

    fn assert_invariants(history: &History, model: &VecDeque<Arc<Entry>>, capacity: usize) {
        assert!(history.len() <= capacity);
        assert!(history.total_bytes() <= history.max_bytes);
        assert_eq!(history.is_empty(), model.is_empty());
        assert_eq!(
            history.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            model.iter().map(|entry| entry.id).collect::<Vec<_>>()
        );
        let expected_refs = expected_payload_refs(history);
        assert_eq!(history.payloads, expected_refs);
        let expected_bytes: usize = expected_refs.values().map(|info| info.bytes).sum();
        assert_eq!(history.total_bytes(), expected_bytes);
        assert_eq!(history.total_bytes(), recomputed_unique_bytes(history));
        for entry in history.iter() {
            assert!(entry.byte_size() <= history.max_bytes);
        }
    }

    fn random_payloads(rng: &mut SplitMix64, pool: &[Arc<[u8]>], max_bytes: usize) -> Payloads {
        let kind = rng.gen_range(6);
        let half_limit = max_bytes.max(1) / 2 + 1;

        match kind {
            0 => {
                // Single unique payload (may be empty or oversized).
                let cap = max_bytes.saturating_add(48).max(1);
                let len = if rng.gen_range(8) == 0 {
                    0
                } else {
                    rng.gen_range(cap) + 1
                };
                vec![("application/octet-stream".into(), rng.blob_of_len(len))]
            }
            1 => {
                // Non-adjacent aliased text payload + distinct HTML payload.
                let shared = rng.blob(half_limit);
                let html = rng.blob(32);
                vec![
                    ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
                    ("text/html".into(), html),
                    ("UTF8_STRING".into(), shared),
                ]
            }
            2 => {
                // Cross-entry shared payload from the shared pool.
                let shared = Arc::clone(&pool[rng.gen_range(pool.len())]);
                let extra = rng.blob(32);
                vec![
                    (format!("x-test/shared-{}", rng.gen_range(4)), shared),
                    ("x-test/extra".into(), extra),
                ]
            }
            3 => {
                // Large MIME list (> INLINE_DEDUP_LIMIT) with shared + empty entries.
                let shared = Arc::clone(&pool[rng.gen_range(pool.len())]);
                let mut mimes = Vec::with_capacity(20);
                for idx in 0..18 {
                    mimes.push((format!("x-test/alias-{idx}"), Arc::clone(&shared)));
                }
                mimes.push(("x-test/empty".into(), Arc::from([])));
                mimes.push(("x-test/tail".into(), rng.blob(24)));
                mimes
            }
            4 => Vec::new(),
            _ => {
                // Two distinct allocations in one entry.
                let a = rng.blob(half_limit);
                let b = rng.blob(half_limit);
                vec![("text/plain".into(), a), ("image/png".into(), b)]
            }
        }
    }

    fn unshare_payloads(payloads: &Payloads) -> Payloads {
        payloads
            .iter()
            .map(|(mime, bytes)| (mime.clone(), Arc::from(bytes.as_ref())))
            .collect()
    }

    #[test]
    fn randomized_sequences_preserve_accounting_and_model_invariants() {
        let configs = [
            (0usize, 128usize),
            (10, 0),
            (1, 64),
            (4, 96),
            (8, 256),
            (24, 512),
            (5, 10_000),
        ];
        for &(capacity, max_bytes) in &configs {
            for seed in [1u64, 42, 0xdead_beef, 0xcafe_babe] {
                let mut rng = SplitMix64(seed ^ ((capacity as u64) << 32) ^ (max_bytes as u64));
                let pool: Vec<Arc<[u8]>> = (0..6)
                    .map(|idx| Arc::from(vec![b'p' + idx as u8; 16 + idx * 11]))
                    .collect();

                let mut history = History::with_max_bytes(capacity, max_bytes);
                let mut model: VecDeque<Arc<Entry>> = VecDeque::new();
                let mut recent_payloads: Vec<Payloads> = Vec::new();
                let mut seen_ids: Vec<EntryId> = Vec::new();

                for _step in 0..600 {
                    let op = rng.gen_range(100);
                    let before_ids: Vec<_> = history.iter().map(|e| e.id).collect();

                    if op < 50 {
                        // Insert new, exact-Arc duplicate, or separately allocated duplicate payload.
                        let payloads = if !recent_payloads.is_empty() && rng.gen_range(3) == 0 {
                            let cached = &recent_payloads[rng.gen_range(recent_payloads.len())];
                            if rng.gen_range(2) == 0 {
                                unshare_payloads(cached)
                            } else {
                                cached.clone()
                            }
                        } else {
                            let fresh = random_payloads(&mut rng, &pool, max_bytes);
                            if recent_payloads.len() < 16 {
                                recent_payloads.push(fresh.clone());
                            } else {
                                let slot = rng.gen_range(recent_payloads.len());
                                recent_payloads[slot] = fresh.clone();
                            }
                            fresh
                        };

                        let incoming_bytes = payloads_byte_size(&payloads);
                        let (entry, changed) = history.record_tracked(payloads.clone());
                        seen_ids.push(entry.id);

                        if capacity > 0 && max_bytes > 0 && incoming_bytes <= max_bytes {
                            if let Some(pos) = model.iter().position(|e| e.has_payloads(&payloads))
                            {
                                if pos > 0
                                    && let Some(existing) = model.remove(pos)
                                {
                                    model.push_front(existing);
                                }
                            } else {
                                model.push_front(Arc::clone(&entry));
                                while model.len() > capacity
                                    || recomputed_unique_bytes_model(&model) > max_bytes
                                {
                                    model.pop_back();
                                }
                            }
                        }

                        let after_ids: Vec<_> = history.iter().map(|e| e.id).collect();
                        assert_eq!(changed, before_ids != after_ids);
                    } else if op < 68 {
                        // Promote a known or missing id.
                        let target = if !seen_ids.is_empty() && rng.gen_range(5) > 0 {
                            seen_ids[rng.gen_range(seen_ids.len())]
                        } else {
                            rng.next()
                        };
                        let actual = history.promote(target);
                        let expected = model
                            .iter()
                            .position(|e| e.id == target)
                            .and_then(|pos| model.remove(pos))
                            .inspect(|entry| {
                                model.push_front(Arc::clone(entry));
                            });
                        assert_eq!(
                            actual.as_ref().map(|e| e.id),
                            expected.as_ref().map(|e| e.id)
                        );
                    } else if op < 86 {
                        // Remove a known or missing id.
                        let target = if !seen_ids.is_empty() && rng.gen_range(5) > 0 {
                            seen_ids[rng.gen_range(seen_ids.len())]
                        } else {
                            rng.next()
                        };
                        let actual = history.remove(target);
                        let expected = model
                            .iter()
                            .position(|e| e.id == target)
                            .and_then(|pos| model.remove(pos));
                        assert_eq!(
                            actual.as_ref().map(|e| e.id),
                            expected.as_ref().map(|e| e.id)
                        );
                    } else if op < 95 {
                        // Lookup check.
                        let target = if !seen_ids.is_empty() {
                            seen_ids[rng.gen_range(seen_ids.len())]
                        } else {
                            1
                        };
                        assert_eq!(
                            history.get(target).map(|e| e.id),
                            model.iter().find(|e| e.id == target).map(|e| e.id)
                        );
                    } else {
                        // Clear history.
                        history.clear();
                        model.clear();
                    }

                    assert_invariants(&history, &model, capacity);
                }
            }
        }
    }

    fn recomputed_unique_bytes_model(model: &VecDeque<Arc<Entry>>) -> usize {
        let mut seen = std::collections::HashSet::new();
        model
            .iter()
            .flat_map(|entry| entry.mimes.iter())
            .filter(|(_, payload)| !payload.is_empty() && seen.insert(payload_key(payload)))
            .map(|(_, payload)| payload.len())
            .sum()
    }
}
