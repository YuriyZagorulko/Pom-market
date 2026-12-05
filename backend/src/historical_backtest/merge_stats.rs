//! Runtime counters for replay merge (tests and diagnostics).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Default)]
pub struct MergeStats {
    pub peak_open_readers: AtomicUsize,
    pub open_readers: AtomicUsize,
    pub peak_heap_entries: AtomicUsize,
}

static GLOBAL: OnceLock<Mutex<MergeStats>> = OnceLock::new();

pub fn merge_stats() -> &'static Mutex<MergeStats> {
    GLOBAL.get_or_init(|| Mutex::new(MergeStats::default()))
}

pub fn reset_merge_stats() {
    let guard = merge_stats().lock().unwrap();
    guard.peak_open_readers.store(0, Ordering::Relaxed);
    guard.open_readers.store(0, Ordering::Relaxed);
    guard.peak_heap_entries.store(0, Ordering::Relaxed);
}

pub fn record_reader_opened() {
    let guard = merge_stats().lock().unwrap();
    let now = guard.open_readers.fetch_add(1, Ordering::Relaxed) + 1;
    let mut peak = guard.peak_open_readers.load(Ordering::Relaxed);
    while now > peak {
        match guard.peak_open_readers.compare_exchange_weak(
            peak,
            now,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(current) => peak = current,
        }
    }
}

pub fn record_reader_closed() {
    merge_stats()
        .lock()
        .unwrap()
        .open_readers
        .fetch_sub(1, Ordering::Relaxed);
}

pub fn record_heap_size(size: usize) {
    let guard = merge_stats().lock().unwrap();
    let mut peak = guard.peak_heap_entries.load(Ordering::Relaxed);
    while size > peak {
        match guard.peak_heap_entries.compare_exchange_weak(
            peak,
            size,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(current) => peak = current,
        }
    }
}

pub fn snapshot_merge_stats() -> (usize, usize, usize) {
    let guard = merge_stats().lock().unwrap();
    (
        guard.peak_open_readers.load(Ordering::Relaxed),
        guard.open_readers.load(Ordering::Relaxed),
        guard.peak_heap_entries.load(Ordering::Relaxed),
    )
}