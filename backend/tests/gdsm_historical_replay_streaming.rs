//! Vector vs streaming replay equivalence on deterministic synthetic tapes.

use pommarket::historical_backtest::{
    group_seconds, load_events, refresh_catalog, run_gdsm, run_gdsm_streaming, scan_tape_metrics,
    sort_events, write_synthetic_v2_tape, EventFilter, FallibleMerge, MergedReplayEvents,
    StreamBudget, synthetic_spec,
};
use pommarket::historical_replay::ReplayLimits;
use rust_decimal::Decimal;
use std::str::FromStr;

#[test]
fn streaming_merge_matches_full_load_on_synthetic_tape() {
    let dir = std::env::temp_dir().join(format!("replay-stream-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // Capture V2 is the only tape a catalog can discover; the fixture is the same market
    // (`cond-hist`, `yes-tok` / `no-tok`) the synthetic run spec expects.
    write_synthetic_v2_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let loaded = load_events(&dir, &filter).unwrap();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let metrics = scan_tape_metrics(&dir, &filter, None, budget.clone()).unwrap();
    assert_eq!(metrics.events_total as usize, loaded.len());

    let mut merged: Vec<_> = MergedReplayEvents::open(&dir, &filter, None, budget.clone())
        .unwrap()
        .filter_map(|row| row.ok())
        .collect();
    sort_events(&mut merged);
    assert_eq!(merged, loaded, "k-way merge must match full load ordering");
    assert_eq!(
        metrics.seconds_total as usize,
        group_seconds(loaded.clone()).len()
    );

    let capital = Decimal::from_str("10000").unwrap();
    let spec = synthetic_spec(capital, 0);
    let vec_out = run_gdsm(loaded.clone(), &spec, None).unwrap();

    let mut merge = MergedReplayEvents::open(&dir, &filter, None, budget).unwrap();
    let mut fallible = FallibleMerge::new(&mut merge);
    let stream_out = run_gdsm_streaming(
        &mut fallible,
        Some(metrics.seconds_total as usize),
        &spec,
        None,
        &mut None,
        &mut None,
    )
    .unwrap();
    assert!(fallible.take_error().is_none());

    assert_eq!(vec_out.report.fingerprint, stream_out.report.fingerprint);
    assert_eq!(vec_out.report.fills, stream_out.report.fills);
    assert_eq!(vec_out.report.merges, stream_out.report.merges);
    assert_eq!(vec_out.report.next_step, stream_out.report.next_step);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "manual E2E seed: SEED_CAPTURE_DIR=/path cargo test --test gdsm_historical_replay_streaming -- --ignored seed_synthetic_capture_for_e2e"]
fn seed_synthetic_capture_for_e2e() {
    // A seed utility, not a behaviour test: without a target directory there is nothing to do.
    let Ok(dir) = std::env::var("SEED_CAPTURE_DIR") else {
        eprintln!("SEED_CAPTURE_DIR is not set; nothing seeded");
        return;
    };
    // Capture V2 is the only replay source, so the seed is a V2 store under `<dir>/v2`.
    let root = write_synthetic_v2_tape(std::path::Path::new(&dir)).unwrap();
    eprintln!("seeded Capture V2 store at {}", root.display());
}
