//! Streaming memory behavior (deterministic synthetic Parquet stress).
//!
//! These harnesses measure the merge/scan machinery over a directory of parts, so they opt
//! into `GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK=1`: the V1 writer that produces the stress parts
//! no longer feeds a replay catalog (Capture V2 is the only tape). Catalog-first behaviour is
//! covered by `gdsm_replay_catalog_first` and the `historical_backtest::catalog` tests.

use std::time::Instant;

use pommarket::historical_backtest::{
    load_segment_events, refresh_catalog, reset_merge_stats, scan_tape_metrics,
    snapshot_merge_stats, write_stress_tape, EventFilter, MergedReplayEvents, StreamBudget,
};
use pommarket::historical_replay::{process_rss_bytes, ReplayLimits};

fn rss_bytes() -> u64 {
    process_rss_bytes().unwrap_or(0)
}

fn find_parquet(root: &std::path::Path) -> Option<std::path::PathBuf> {
    if root.extension().and_then(|x| x.to_str()) == Some("parquet") {
        return Some(root.to_path_buf());
    }
    let read = std::fs::read_dir(root).ok()?;
    for entry in read.flatten() {
        let path = entry.path();
        if let Some(found) = find_parquet(&path) {
            return Some(found);
        }
    }
    None
}

struct MemSample {
    label: &'static str,
    events: u64,
    segments: usize,
    rss_before: u64,
    rss_after: u64,
    delta: u64,
    peak_readers: usize,
    peak_heap: usize,
    elapsed_ms: u128,
    events_per_sec: f64,
}

fn allow_full_capture_walk() {
    // Documented production escape hatch for a directory that is not a catalog store.
    std::env::set_var("GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK", "1");
}

fn scan_stress(rows: usize, segments: usize, fan_in: usize) -> MemSample {
    allow_full_capture_walk();
    reset_merge_stats();
    let dir = std::env::temp_dir().join(format!("replay-mem-{rows}-s{segments}-{}", uuid::Uuid::new_v4()));
    if segments <= 1 {
        write_stress_tape(&dir, rows).expect("stress part");
    } else {
        let per = rows.div_ceil(segments);
        for index in 0..segments {
            let part_dir = dir.join(format!("part-{index:03}"));
            std::fs::create_dir_all(&part_dir).unwrap();
            let chunk = if index + 1 == segments {
                rows - per * index
            } else {
                per
            };
            if chunk > 0 {
                write_stress_tape(&part_dir, chunk).unwrap();
            }
        }
    }
    refresh_catalog(&dir).expect("stress catalog");
    let filter = EventFilter::default();
    let limits = ReplayLimits {
        memory_budget_bytes: 2 * 1024 * 1024 * 1024,
        max_parquet_batch_rows: 512,
        max_concurrent_jobs: 1,
        max_merge_fan_in: fan_in,
        ..ReplayLimits::default()
    };
    let budget = StreamBudget::from_limits(&limits);
    let before = rss_bytes();
    let started = Instant::now();
    let metrics = scan_tape_metrics(&dir, &filter, None, budget).expect("scan");
    let elapsed_ms = started.elapsed().as_millis();
    let after = rss_bytes();
    let (peak_readers, _, peak_heap) = snapshot_merge_stats();
    let sample = MemSample {
        label: "scan",
        events: metrics.events_total,
        segments,
        rss_before: before,
        rss_after: after,
        delta: after.saturating_sub(before),
        peak_readers,
        peak_heap,
        elapsed_ms,
        events_per_sec: if elapsed_ms == 0 {
            0.0
        } else {
            metrics.events_total as f64 / (elapsed_ms as f64 / 1000.0)
        },
    };
    let _ = std::fs::remove_dir_all(dir);
    sample
}

fn log_sample(sample: &MemSample) {
    eprintln!(
        "mem rows={} segments={} rss_delta={} peak_readers={} peak_heap={} eps={:.0} elapsed_ms={}",
        sample.events,
        sample.segments,
        sample.delta,
        sample.peak_readers,
        sample.peak_heap,
        sample.events_per_sec,
        sample.elapsed_ms
    );
}

#[test]
fn streaming_scan_does_not_materialize_full_segment_vec() {
    let dir = std::env::temp_dir().join(format!("replay-mem-{}", uuid::Uuid::new_v4()));
    write_stress_tape(&dir, 20_000).expect("stress part");

    let path = find_parquet(&dir).expect("parquet file");
    let filter = EventFilter::default();
    let full_vec = load_segment_events(&path, &filter).unwrap();
    assert_eq!(full_vec.len(), 20_000);

    let sample = scan_stress(20_000, 1, 64);
    log_sample(&sample);
    assert_eq!(sample.events, 20_000);
    assert!(
        sample.delta < 48 * 1024 * 1024,
        "streaming scan RSS delta {} should stay bounded vs full vec materialization",
        sample.delta
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn memory_stress_200k_single_segment() {
    let sample = scan_stress(200_000, 1, 64);
    log_sample(&sample);
    assert_eq!(sample.events, 200_000);
    assert!(
        sample.delta < 96 * 1024 * 1024,
        "200k single-segment RSS delta {}",
        sample.delta
    );
    assert!(
        sample.peak_readers <= 1,
        "single segment should open one reader (got {} — rerun with --test-threads=1 if parallel tests polluted merge stats)",
        sample.peak_readers
    );
}

#[test]
#[ignore = "slow: ~1M events; run with cargo test gdsm_historical_replay_memory -- --ignored --nocapture"]
fn memory_stress_1m_single_segment() {
    let before = rss_bytes();
    let sample = scan_stress(1_000_000, 1, 64);
    let peak_rss = rss_bytes();
    log_sample(&sample);
    eprintln!(
        "1M peak_rss={} rss_after_scan={}",
        peak_rss,
        sample.rss_after
    );
    assert_eq!(sample.events, 1_000_000);
    assert_eq!(sample.segments, 1);
    assert!(
        sample.peak_readers <= 1,
        "peak readers {}",
        sample.peak_readers
    );
    assert!(
        sample.delta < 128 * 1024 * 1024,
        "1M single-segment RSS delta {}",
        sample.delta
    );
    let _ = before;
}

fn memory_stress_many_segments(segment_count: usize) {
    let sample = scan_stress(20_000, segment_count, 8);
    log_sample(&sample);
    assert_eq!(sample.events, 20_000);
    assert!(
        sample.peak_readers <= 8,
        "{} segments: peak readers {} > fan_in 8",
        segment_count,
        sample.peak_readers
    );
}

#[test]
fn memory_stress_20k_120_segments_bounded_readers() {
    memory_stress_many_segments(120);
}

#[test]
fn memory_stress_20k_200_segments_regression() {
    memory_stress_many_segments(200);
}

#[test]
fn memory_stress_20k_many_segments_bounded_readers() {
    let sample = scan_stress(20_000, 120, 8);
    log_sample(&sample);
    assert_eq!(sample.events, 20_000);
    assert!(
        sample.peak_readers <= 8,
        "peak readers {} should respect fan-in 8",
        sample.peak_readers
    );
    assert!(
        sample.delta < 64 * 1024 * 1024,
        "many-segment RSS delta {}",
        sample.delta
    );
}

#[test]
fn streaming_events_grow_without_segment_vec_materialization() {
    allow_full_capture_walk();
    let limits = ReplayLimits {
        memory_budget_bytes: 2 * 1024 * 1024 * 1024,
        max_parquet_batch_rows: 512,
        max_merge_fan_in: 64,
        max_concurrent_jobs: 1,
        ..ReplayLimits::default()
    };
    for rows in [5_000usize, 20_000] {
        let dir = std::env::temp_dir().join(format!("replay-rows-{rows}-{}", uuid::Uuid::new_v4()));
        write_stress_tape(&dir, rows).unwrap();
        refresh_catalog(&dir).expect("catalog");
        let budget = StreamBudget::from_limits(&limits);
        let before = rss_bytes();
        let mut stream = MergedReplayEvents::open(&dir, &EventFilter::default(), None, budget).unwrap();
        let mut count = 0u64;
        while let Some(item) = stream.next() {
            item.unwrap();
            count += 1;
        }
        let after = rss_bytes();
        let delta = after.saturating_sub(before);
        eprintln!("iterative open rows={rows} delta={delta} count={count}");
        assert_eq!(count, rows as u64);
        assert!(delta < 64 * 1024 * 1024);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn rejects_open_when_per_job_budget_too_small() {
    let limits = ReplayLimits {
        memory_budget_bytes: 4096,
        max_parquet_batch_rows: 4096,
        max_concurrent_jobs: 1,
        ..ReplayLimits::default()
    };
    let budget = StreamBudget::from_limits(&limits);
    let err = budget.check_segment_open(32).unwrap_err();
    assert!(err.contains("memory budget"));
}