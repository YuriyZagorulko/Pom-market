//! Streaming memory behavior over deterministic sealed Capture V2 stores.

use std::time::Instant;

use pommarket::historical_backtest::{
    load_segment_events, reset_merge_stats, scan_tape_metrics, snapshot_merge_stats, EventFilter,
    MergedReplayEvents, StreamBudget,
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

fn write_stress_tape(root: &std::path::Path, rows: usize, segments: usize) {
    use capture_v2::{event::CaptureEvent, Config, Store};

    let mut config = Config::new(root);
    config.shards = 1;
    config.manual_clock = true;
    config.max_age_us = 0;
    config.target_bytes = u64::MAX;
    // WAL space for the deliberately single-part million-row fixture.
    config.wal_max_bytes = 1024 * 1024 * 1024;
    config.wal_sync_every = 4096;
    config.dedup_batch_max = 4096;
    for part in 0..segments {
        let mut store = Store::open(config.clone()).expect("open Capture V2 fixture");
        for i in (part..rows).step_by(segments) {
            let ts = 1_700_000_000_000 + i as i64;
            let mut event = CaptureEvent::skeleton(
                "polymarket_clob_ws",
                "book",
                &format!(r#"{{"row":{i}}}"#),
                ts * 1000,
            );
            event.timestamp_exchange_ms = Some(ts);
            event.condition_id = Some("cond-stress".into());
            event.token_id = Some("yes-tok".into());
            event.bids_json = Some(r#"[["0.40","100"]]"#.into());
            event.asks_json = Some(r#"[["0.42","100"]]"#.into());
            event.tick_size = Some("0.01".into());
            store.push(event).expect("append Capture V2 row");
        }
        store.shutdown().expect("seal Capture V2 fixture");
    }
    assert_eq!(capture_v2::catalog::load(root).unwrap().len(), segments);
}

fn scan_stress(rows: usize, segments: usize, fan_in: usize) -> MemSample {
    reset_merge_stats();
    let profile_fixture = (rows == 1_000_000)
        .then(|| std::env::var_os("GDSM_REPLAY_PROFILE_FIXTURE"))
        .flatten()
        .map(std::path::PathBuf::from);
    let dir = profile_fixture.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "replay-mem-{rows}-s{segments}-{}",
            uuid::Uuid::new_v4()
        ))
    });
    assert!(!dir.exists(), "Capture V2 fixture must use a new directory");
    write_stress_tape(&dir, rows, segments);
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
    if profile_fixture.is_none() {
        let _ = std::fs::remove_dir_all(dir);
    }
    sample
}

fn log_sample(sample: &MemSample) {
    eprintln!(
        "mem mode={} rows={} segments={} rss_before={} rss_after={} rss_delta={} peak_readers={} peak_heap={} eps={:.0} elapsed_ms={}",
        sample.label,
        sample.events,
        sample.segments,
        sample.rss_before,
        sample.rss_after,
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
    write_stress_tape(&dir, 20_000, 1);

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
        peak_rss, sample.rss_after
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
    let limits = ReplayLimits {
        memory_budget_bytes: 2 * 1024 * 1024 * 1024,
        max_parquet_batch_rows: 512,
        max_merge_fan_in: 64,
        max_concurrent_jobs: 1,
        ..ReplayLimits::default()
    };
    for rows in [5_000usize, 20_000] {
        let dir = std::env::temp_dir().join(format!("replay-rows-{rows}-{}", uuid::Uuid::new_v4()));
        write_stress_tape(&dir, rows, 1);
        let budget = StreamBudget::from_limits(&limits);
        let before = rss_bytes();
        let mut stream =
            MergedReplayEvents::open(&dir, &EventFilter::default(), None, budget).unwrap();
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
    let dir = std::env::temp_dir().join(format!("replay-budget-{}", uuid::Uuid::new_v4()));
    write_stress_tape(&dir, 5_000, 1);
    // Keep the 4 KiB job budget while providing normal process headroom.
    let budget = StreamBudget::from_limits(&ReplayLimits {
        memory_budget_bytes: 512 * 1024 * 1024,
        max_concurrent_jobs: 512 * 1024 * 1024 / 4096,
        ..limits
    });
    let err = MergedReplayEvents::open(&dir, &EventFilter::default(), None, budget)
        .err()
        .expect("reject oversized Capture V2 batch");
    let _ = std::fs::remove_dir_all(dir);
    assert!(err.contains("per-job memory budget"), "{err}");
}
