//! Regression tests for cumulative clipboard history memory limits,
//! ownership semantics, shared MIME accounting, and IPC summary compatibility.

use std::{collections::HashSet, sync::Arc};

use crownos_clipboard::{
    Config, EntrySummary, SERVICE,
    ownership::{Ownership, Reaction},
    store::{Entry, History, Payloads},
};

const MIB: usize = 1024 * 1024;

fn payload_bytes(byte: u8, len: usize) -> Payloads {
    vec![(
        "application/octet-stream".into(),
        Arc::from(vec![byte; len]),
    )]
}

fn recomputed_unique_bytes(history: &History) -> usize {
    let mut seen = HashSet::new();
    history
        .iter()
        .flat_map(|entry| entry.mimes.iter())
        .filter(|(_, payload)| !payload.is_empty())
        .filter(|(_, payload)| seen.insert(Arc::as_ptr(payload).cast::<u8>().addr()))
        .map(|(_, payload)| payload.len())
        .sum()
}

#[test]
fn baseline_eighty_mib_workload_is_capped_by_default_budget() {
    let config = Config::default();
    assert_eq!(config.history_size, 50);
    assert_eq!(config.max_entry_bytes, 16 * MIB);
    assert_eq!(config.max_history_bytes, 64 * MIB);

    // Unbounded History::new reproduces the verified 80 MiB baseline.
    let mut unbounded = History::new(config.history_size);
    for idx in 0..20u8 {
        unbounded.record(payload_bytes(idx, 4 * MIB));
    }
    assert_eq!(unbounded.len(), 20);
    assert_eq!(unbounded.total_bytes(), 80 * MIB);

    // Bounded history with the default 64 MiB budget retains only the newest 16 entries.
    let mut bounded = History::with_max_bytes(config.history_size, config.max_history_bytes);
    for idx in 0..20u8 {
        bounded.record(payload_bytes(idx, 4 * MIB));
        assert!(bounded.total_bytes() <= config.max_history_bytes);
        assert_eq!(bounded.total_bytes(), recomputed_unique_bytes(&bounded));
    }
    assert_eq!(bounded.len(), 16);
    assert_eq!(bounded.total_bytes(), 64 * MIB);
    let retained_ids: Vec<_> = bounded.iter().map(|entry| entry.id).collect();
    let expected_ids: Vec<_> = (5..=20).rev().collect();
    assert_eq!(retained_ids, expected_ids);
}

#[test]
fn eviction_preserves_ownership_for_newest_entry() {
    let mut history = History::with_max_bytes(10, 100);
    let mut ownership = Ownership::default();

    // Fill history to 80 bytes with two foreign captures.
    for byte in [1u8, 2u8] {
        assert!(matches!(ownership.on_selection(true), Reaction::Capture));
        let entry = history.record(payload_bytes(byte, 40));
        assert!(matches!(
            ownership.on_captured(Some(entry)),
            Reaction::Ignore
        ));
    }
    assert_eq!(history.total_bytes(), 80);

    // A third 40-byte copy evicts entry 1, yet entry 3 stays persistable on exit.
    assert!(matches!(ownership.on_selection(true), Reaction::Capture));
    let newest = history.record(payload_bytes(3, 40));
    assert_eq!(history.iter().map(|e| e.id).collect::<Vec<_>>(), [3, 2]);
    assert_eq!(history.total_bytes(), 80);
    ownership.on_captured(Some(Arc::clone(&newest)));

    assert!(matches!(
        ownership.on_selection(false),
        Reaction::AwaitVacancy
    ));
    match ownership.on_grace_elapsed() {
        Reaction::Persist(persisted) => assert!(Arc::ptr_eq(&persisted, &newest)),
        other => panic!("expected newest entry to persist, got {other:?}"),
    }
}

#[test]
fn oversized_entry_is_persisted_for_current_clipboard_without_evicting_history() {
    let mut history = History::with_max_bytes(10, 100);
    let mut ownership = Ownership::default();

    history.record(payload_bytes(1, 40));
    history.record(payload_bytes(2, 40));

    assert!(matches!(ownership.on_selection(true), Reaction::Capture));
    let oversized = history.record(payload_bytes(3, 120));
    assert_eq!(history.iter().map(|e| e.id).collect::<Vec<_>>(), [2, 1]);
    assert_eq!(history.total_bytes(), 80);
    assert!(history.get(oversized.id).is_none());

    ownership.on_captured(Some(Arc::clone(&oversized)));
    assert!(matches!(
        ownership.on_selection(false),
        Reaction::AwaitVacancy
    ));
    match ownership.on_grace_elapsed() {
        Reaction::Persist(persisted) => assert!(Arc::ptr_eq(&persisted, &oversized)),
        other => panic!("expected oversized current selection to persist, got {other:?}"),
    }
}

#[test]
fn zero_byte_budget_still_persists_current_selection_only() {
    let mut history = History::with_max_bytes(10, 0);
    let mut ownership = Ownership::default();

    assert!(matches!(ownership.on_selection(true), Reaction::Capture));
    let current = history.record(payload_bytes(7, 32));
    assert!(history.is_empty());
    assert_eq!(history.total_bytes(), 0);

    ownership.on_captured(Some(Arc::clone(&current)));
    assert!(matches!(
        ownership.on_selection(false),
        Reaction::AwaitVacancy
    ));
    match ownership.on_grace_elapsed() {
        Reaction::Persist(persisted) => assert!(Arc::ptr_eq(&persisted, &current)),
        other => panic!("expected current selection to persist, got {other:?}"),
    }
}

#[test]
fn ipc_entry_summary_contract_is_unchanged_and_deduplicates_bytes() {
    assert_eq!(SERVICE, "crownos-clipboard");
    let shared: Arc<[u8]> = Arc::from(&b"hello world"[..]);
    let entry = Entry {
        id: 42,
        mimes: vec![
            ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
            ("text/html".into(), Arc::from(&b"<b>hi</b>"[..])),
            ("UTF8_STRING".into(), shared),
        ],
    };
    let summary = EntrySummary::from(&entry);
    assert_eq!(
        summary,
        EntrySummary {
            id: 42,
            mimes: vec![
                "text/plain;charset=utf-8".into(),
                "text/html".into(),
                "UTF8_STRING".into(),
            ],
            bytes: (11 + 9) as u64,
            preview: "hello world".into(),
        }
    );
}
