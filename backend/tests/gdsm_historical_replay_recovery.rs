//! Checkpoint cursor resume without replaying tape from the beginning.

use pommarket::historical_backtest::{
    group_seconds, list_sorted_parquet_paths_for_filter, load_events, refresh_catalog, run_gdsm,
    run_gdsm_streaming, scan_tape_metrics, tape_fingerprint, write_synthetic_tape, EventFilter,
    FallibleMerge, MergedReplayEvents, Resume, StreamBudget,
};
use pommarket::historical_replay::ReplayLimits;
use rust_decimal::Decimal;
use std::str::FromStr;

#[test]
fn tape_cursor_and_snapshot_resume_matches_continuous_run() {
    let dir = std::env::temp_dir().join(format!("replay-cursor-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let paths = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap();
    let tape_fp = tape_fingerprint(&paths, &filter);
    let metrics = scan_tape_metrics(&dir, &filter, None, budget.clone()).unwrap();

    let capital = Decimal::from_str("10000").unwrap();
    let mut spec = pommarket::historical_backtest::synthetic_spec(capital, 0);
    let full_vec = load_events(&dir, &filter).unwrap();
    let full = run_gdsm(full_vec, &spec, None).unwrap();

    spec.max_steps = Some(2);
    let mut merge = MergedReplayEvents::open(&dir, &filter, None, budget.clone()).unwrap();
    let mut fallible = FallibleMerge::new(&mut merge);
    let partial = run_gdsm_streaming(
        &mut fallible,
        Some(metrics.seconds_total as usize),
        &spec,
        None,
        &mut None,
        &mut None,
    )
    .unwrap();
    assert!(partial.report.stopped);

    let mut resume = Resume::carry(&partial);
    resume.tape_cursor = Some(merge.tape_cursor(tape_fp.clone()));
    assert!(resume.replay_snapshot.is_some());

    spec.max_steps = None;
    let mut merge2 = MergedReplayEvents::open_with_cursor(
        &dir,
        &filter,
        None,
        budget.clone(),
        resume.tape_cursor.as_ref(),
    )
    .unwrap();
    let mut fallible2 = FallibleMerge::new(&mut merge2);
    let resumed = run_gdsm_streaming(
        &mut fallible2,
        Some(metrics.seconds_total as usize),
        &spec,
        Some(resume),
        &mut None,
        &mut None,
    )
    .unwrap();

    assert_eq!(resumed.report.fills, full.report.fills);
    assert_eq!(resumed.report.merges, full.report.merges);
    assert_eq!(resumed.report.fingerprint, full.report.fingerprint);
    assert_eq!(
        resumed.report.next_step,
        group_seconds(load_events(&dir, &filter).unwrap()).len()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rejects_mismatched_tape_fingerprint_on_cursor() {
    let dir = std::env::temp_dir().join(format!("replay-bad-cursor-{}", uuid::Uuid::new_v4()));
    write_synthetic_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let bad = pommarket::historical_backtest::TapeCursor {
        tape_fingerprint: "deadbeef".into(),
        segment_positions: vec![],
        last_key: pommarket::historical_backtest::EventOrderKey {
            ts_ms: 0,
            ordinal: 0,
            segment_sha: String::new(),
            row_index: 0,
        },
        events_consumed: 0,
    };
    match MergedReplayEvents::open_with_cursor(&dir, &filter, None, budget, Some(&bad)) {
        Err(err) => assert!(err.contains("fingerprint")),
        Ok(_) => panic!("expected fingerprint mismatch"),
    }
    let _ = std::fs::remove_dir_all(dir);
}