//! Runtime counters for replay merge (tests and diagnostics).
//!
//! The counters are **per thread**. A merge runs on a single thread, and a unit test must
//! be able to assert "this merge never held more than N readers" while other tests run in
//! parallel — process-global counters made that assertion racy (parallel merges inflated
//! the peak and the fan-in bound test failed intermittently in CI).

use std::cell::Cell;

thread_local! {
    static OPEN_READERS: Cell<usize> = const { Cell::new(0) };
    static PEAK_OPEN_READERS: Cell<usize> = const { Cell::new(0) };
    static PEAK_HEAP_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

pub fn reset_merge_stats() {
    OPEN_READERS.with(|open| open.set(0));
    PEAK_OPEN_READERS.with(|peak| peak.set(0));
    PEAK_HEAP_ENTRIES.with(|peak| peak.set(0));
}

pub fn record_reader_opened() {
    OPEN_READERS.with(|open| {
        let now = open.get().saturating_add(1);
        open.set(now);
        PEAK_OPEN_READERS.with(|peak| {
            if now > peak.get() {
                peak.set(now);
            }
        });
    });
}

pub fn record_reader_closed() {
    OPEN_READERS.with(|open| open.set(open.get().saturating_sub(1)));
}

pub fn record_heap_size(size: usize) {
    PEAK_HEAP_ENTRIES.with(|peak| {
        if size > peak.get() {
            peak.set(size);
        }
    });
}

/// `(peak open readers, open readers now, peak heap entries)` for the calling thread.
pub fn snapshot_merge_stats() -> (usize, usize, usize) {
    (
        PEAK_OPEN_READERS.with(|peak| peak.get()),
        OPEN_READERS.with(|open| open.get()),
        PEAK_HEAP_ENTRIES.with(|peak| peak.get()),
    )
}
