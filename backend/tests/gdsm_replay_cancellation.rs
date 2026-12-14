//! Cancellation of long tape scans and dataset preparation (no database needed).
//!
//! `spawn_blocking` cannot cancel an already-running closure, so the worker passes
//! an explicit cancel flag that the scan/merge loops poll; these tests prove those
//! polls actually stop the work.

use std::sync::atomic::{AtomicUsize, Ordering};

use pommarket::historical_backtest::{
    refresh_catalog, scan_tape_metrics_with_progress, EventFilter, MergedReplayEvents, StreamBudget,
};
use pommarket::historical_replay::ReplayLimits;
use uuid::Uuid;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("replay-cancel-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn tape_scan_stops_when_the_cancel_flag_is_set() {
    let dir = temp_dir("scan");
    let segment_dir = dir.join("tape");
    std::fs::create_dir_all(&segment_dir).unwrap();
    stress_parts(&segment_dir, 8, 50);
    refresh_catalog(&segment_dir).unwrap();

    let checks = AtomicUsize::new(0);
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let err = scan_tape_metrics_with_progress(
        &segment_dir,
        &filter,
        None,
        budget,
        |_snap| {},
        || checks.fetch_add(1, Ordering::Relaxed) > 25,
    )
    .expect_err("cancelled scan must not return metrics");
    assert!(err.contains("cancelled"), "unexpected error: {err}");
    assert!(
        checks.load(Ordering::Relaxed) > 25,
        "cancel flag must be polled while scanning"
    );

    // Control: the same tape scans cleanly without cancellation.
    let metrics = pommarket::historical_backtest::scan_tape_metrics(
        &segment_dir,
        &filter,
        None,
        StreamBudget::from_limits(&ReplayLimits::default()),
    )
    .unwrap();
    assert_eq!(metrics.events_total, 8 * 50);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dataset_preparation_aborts_midway_when_stopped() {
    let dir = temp_dir("prep");
    let segment_dir = dir.join("tape");
    std::fs::create_dir_all(&segment_dir).unwrap();
    stress_parts(&segment_dir, 12, 5);
    refresh_catalog(&segment_dir).unwrap();

    let limits = ReplayLimits {
        max_merge_fan_in: 4,
        ..ReplayLimits::default()
    };
    let budget = StreamBudget::from_limits(&limits);
    let filter = EventFilter::default();

    // Control: fan-in preparation completes with a flag that never trips.
    let mut prep = None;
    let mut stream = MergedReplayEvents::open_with_cursor_prep_cancel(
        &segment_dir,
        &filter,
        None,
        budget.clone(),
        None,
        0,
        &mut prep,
        &|| false,
    )
    .expect("uncancelled preparation must succeed");
    assert!(stream.next().is_some());

    let polls = AtomicUsize::new(0);
    let mut prep = None;
    let result = MergedReplayEvents::open_with_cursor_prep_cancel(
        &segment_dir,
        &filter,
        None,
        budget,
        None,
        0,
        &mut prep,
        &|| polls.fetch_add(1, Ordering::Relaxed) >= 2,
    );
    let err = match result {
        Ok(_) => panic!("cancelled preparation must not return a stream"),
        Err(err) => err,
    };
    assert!(
        err.contains("dataset preparation cancelled"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cancelled_preparation_leaves_no_temp_merge_directory() {
    let dir = temp_dir("prep-cleanup");
    let segment_dir = dir.join("tape");
    std::fs::create_dir_all(&segment_dir).unwrap();
    stress_parts(&segment_dir, 8, 5);
    refresh_catalog(&segment_dir).unwrap();
    let limits = ReplayLimits {
        max_merge_fan_in: 4,
        ..ReplayLimits::default()
    };
    let before = count_fanin_dirs();
    let mut prep = None;
    let _ = MergedReplayEvents::open_with_cursor_prep_cancel(
        &segment_dir,
        &EventFilter::default(),
        None,
        StreamBudget::from_limits(&limits),
        None,
        0,
        &mut prep,
        &|| true,
    );
    assert_eq!(
        count_fanin_dirs(),
        before,
        "an aborted preparation must delete its temp directory"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn count_fanin_dirs() -> usize {
    std::fs::read_dir(std::env::temp_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("replay-fanin-")
                })
                .count()
        })
        .unwrap_or(0)
}

/// Deterministic stress tape: one Capture V2 store whose writer seals a part on every push,
/// so `parts * rows` sealed parts are written. This is the only tape a replay catalog can
/// discover — the V1 writer is retired.
fn stress_parts(root: &std::path::Path, parts: usize, rows: usize) {
    use capture_v2::event::CaptureEvent;
    std::fs::create_dir_all(root).unwrap();
    // The catalog a replay reads is `<capture>/v2/catalog.jsonl`.
    let v2_root = capture_v2::service::v2_dir(root);
    std::fs::create_dir_all(&v2_root).unwrap();
    let mut config = capture_v2::Config::new(&v2_root);
    config.wal_sync_every = 1;
    config.row_group_rows = rows.max(1);
    // A single byte target seals on every push: plenty of separate leaves for the scan and
    // the fan-in preparation to poll.
    config.target_bytes = 1;
    let mut store = capture_v2::Store::open(config).unwrap();
    let base = 1_700_000_000_000_000i64;
    for part in 0..parts {
        let part_start = base + part as i64 * 2_000_000;
        store.set_now_us(part_start);
        for row in 0..rows {
            let ts = part_start + row as i64 * 1_000;
            let raw = format!(r#"{{"fixture":"book","part":{part},"row":{row}}}"#);
            let mut event = CaptureEvent::skeleton("polymarket_clob_ws", "book", &raw, ts);
            event.condition_id = Some("cond-stress".into());
            event.token_id = Some("yes-tok".into());
            event.timestamp_exchange_ms = Some(ts / 1_000);
            event.bids_json = Some(r#"[["0.40","100"]]"#.into());
            event.asks_json = Some(r#"[["0.42","100"]]"#.into());
            event.tick_size = Some("0.01".into());
            store.push(event).unwrap();
        }
    }
    store.shutdown().unwrap();
}
