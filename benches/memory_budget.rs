//! Reproducible memory and accounting benchmark for `crownos_clipboard::store::History`.
//!
//! `retained` / `verified` report `History::total_bytes()` (unique retained
//! payload bytes enforced by `max_history_mib`). `VmRSS` reports total process
//! resident memory from `/proc/self/status`, which also includes binary pages,
//! MIME metadata, `Arc`/`VecDeque`/`HashMap` overhead, and allocator caching.
//!
//! Run with: `cargo bench --bench memory_budget`

use std::{
    collections::HashSet,
    fs,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use crownos_clipboard::{
    Config,
    store::{History, Payloads},
};

const MIB: usize = 1024 * 1024;
const KIB: usize = 1024;

fn single_payload(tag: usize, len: usize) -> Payloads {
    let mut bytes = vec![(tag & 0xff) as u8; len];
    if len >= 8 {
        bytes[..8].copy_from_slice(&(tag as u64).to_le_bytes());
    }
    vec![("application/octet-stream".into(), Arc::from(bytes))]
}

fn aliased_text_payload(tag: usize, len: usize) -> Payloads {
    let mut bytes = vec![b'a'; len];
    let header = format!("{tag:08x}:");
    let copy_len = header.len().min(len);
    bytes[..copy_len].copy_from_slice(&header.as_bytes()[..copy_len]);
    let shared: Arc<[u8]> = Arc::from(bytes);
    vec![
        ("text/plain;charset=utf-8".into(), Arc::clone(&shared)),
        ("UTF8_STRING".into(), Arc::clone(&shared)),
        ("text/plain".into(), Arc::clone(&shared)),
        ("STRING".into(), Arc::clone(&shared)),
        ("TEXT".into(), shared),
    ]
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

fn vm_rss_kib() -> Option<usize> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

fn format_mib(bytes: usize) -> String {
    format!("{:.2} MiB", bytes as f64 / MIB as f64)
}

fn run_cap_scenario(label: &str, max_entries: usize, max_bytes: usize, count: usize, size: usize) {
    let mut history = History::with_max_bytes(max_entries, max_bytes);
    let start = Instant::now();
    for idx in 0..count {
        history.record(single_payload(idx, size));
        assert!(
            history.total_bytes() <= max_bytes,
            "{label}: exceeded budget ({} > {max_bytes})",
            history.total_bytes()
        );
    }
    let elapsed = start.elapsed();
    let accounted = history.total_bytes();
    let verified = recomputed_unique_bytes(&history);
    assert_eq!(accounted, verified, "{label}: accounting drift detected");

    let rss = vm_rss_kib()
        .map(|kib| format!("{:.2} MiB", kib as f64 / 1024.0))
        .unwrap_or_else(|| "n/a".into());
    println!(
        "{label:<28} entries={:>2}/{:<2} evicted={:>2} retained={:>10} verified={:>10} time={:>8.3}ms rss={rss}",
        history.len(),
        count,
        count - history.len(),
        format_mib(accounted),
        format_mib(verified),
        elapsed.as_secs_f64() * 1000.0,
    );
    history.clear();
    assert_eq!(history.total_bytes(), 0);
}

fn run_alias_scenario() {
    let max_bytes = 32 * MIB;
    let mut history = History::with_max_bytes(50, max_bytes);
    let count = 20;
    let size = 4 * MIB;
    for idx in 0..count {
        history.record(aliased_text_payload(idx, size));
        assert!(history.total_bytes() <= max_bytes);
    }
    let naive_sum: usize = history
        .iter()
        .flat_map(|entry| entry.mimes.iter())
        .map(|(_, payload)| payload.len())
        .sum();
    let accounted = history.total_bytes();
    let verified = recomputed_unique_bytes(&history);
    assert_eq!(accounted, verified);
    assert_eq!(history.len(), 8);
    assert_eq!(accounted, 32 * MIB);
    println!(
        "aliased-5x-text (20x4 MiB)   entries={:>2}/{:<2} evicted={:>2} retained={:>10} naive_sum={:>10}",
        history.len(),
        count,
        count - history.len(),
        format_mib(accounted),
        format_mib(naive_sum),
    );
}

fn run_shared_cross_entry_scenario() {
    let max_bytes = 8 * MIB;
    let mut history = History::with_max_bytes(50, max_bytes);
    let shared: Arc<[u8]> = Arc::from(vec![b's'; 4 * MIB]);
    for idx in 0..10 {
        history.record(vec![(format!("x-test/mime-{idx}"), Arc::clone(&shared))]);
        assert!(history.total_bytes() <= max_bytes);
    }
    let accounted = history.total_bytes();
    let verified = recomputed_unique_bytes(&history);
    assert_eq!(accounted, verified);
    assert_eq!(history.len(), 10);
    assert_eq!(accounted, 4 * MIB);
    println!(
        "cross-entry-shared (10x4MiB) entries={:>2}/10 evicted= 0 retained={:>10} verified={:>10}",
        history.len(),
        format_mib(accounted),
        format_mib(verified),
    );
}

fn run_accounting_latency_bench() -> anyhow::Result<()> {
    let max_entries = 50;
    let max_bytes = 4 * MIB;
    let entry_size = 64 * KIB;
    let iterations = 1_000usize;

    let mut history = History::with_max_bytes(max_entries, max_bytes);
    let mut record_elapsed = Duration::ZERO;
    for idx in 0..iterations {
        let payloads = single_payload(idx, entry_size);
        let start = Instant::now();
        history.record(payloads);
        record_elapsed += start.elapsed();
        assert!(history.total_bytes() <= max_bytes);
    }
    assert_eq!(history.total_bytes(), recomputed_unique_bytes(&history));

    let reads = 100_000usize;
    let start = Instant::now();
    let mut acc = 0usize;
    for _ in 0..reads {
        acc = acc.wrapping_add(black_box(history.total_bytes()));
    }
    let incremental_read_elapsed = start.elapsed();
    black_box(acc);

    let start = Instant::now();
    let mut acc = 0usize;
    for _ in 0..1_000usize {
        acc = acc.wrapping_add(black_box(recomputed_unique_bytes(&history)));
    }
    let recompute_elapsed = start.elapsed();
    black_box(acc);

    let target_id = history
        .iter()
        .last()
        .ok_or_else(|| anyhow::anyhow!("benchmark history is empty"))?
        .id;
    let start = Instant::now();
    history.promote(target_id);
    let promote_elapsed = start.elapsed();

    let start = Instant::now();
    history.clear();
    let clear_elapsed = start.elapsed();
    assert_eq!(history.total_bytes(), 0);

    println!(
        "latency ({iterations} x 64 KiB, 4 MiB cap): record_avg={:.2}us total_bytes_read={:.1}ns recompute={:.2}us promote={:.2}us clear={:.2}us",
        record_elapsed.as_secs_f64() * 1e6 / iterations as f64,
        incremental_read_elapsed.as_secs_f64() * 1e9 / reads as f64,
        recompute_elapsed.as_secs_f64() * 1e6 / 1_000.0,
        promote_elapsed.as_secs_f64() * 1e6,
        clear_elapsed.as_secs_f64() * 1e6,
    );
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let default_budget = Config::default().max_history_bytes;
    println!(
        "CrownOS Clipboard history memory benchmark (default max_history_bytes={})",
        format_mib(default_budget)
    );
    println!(
        "Note: retained/verified track deterministic unique payload bytes; VmRSS includes allocator caching."
    );
    println!();

    run_cap_scenario("unbounded (20x4 MiB)", 50, usize::MAX, 20, 4 * MIB);
    run_cap_scenario("default 64 MiB (20x4 MiB)", 50, default_budget, 20, 4 * MIB);
    run_cap_scenario("tight 16 MiB (20x4 MiB)", 50, 16 * MIB, 20, 4 * MIB);
    run_cap_scenario("tight 8 MiB (20x4 MiB)", 50, 8 * MIB, 20, 4 * MIB);
    run_alias_scenario();
    run_shared_cross_entry_scenario();
    run_accounting_latency_bench()
}
