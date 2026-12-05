//! Regression: Historical Replay must not run in API HTTP path or pom-worker.

#[test]
fn api_historical_replay_http_does_not_load_parquet_tape() {
    let src = include_str!("../src/api/historical_replay_http.rs");
    assert!(
        !src.contains("load_events("),
        "HTTP handlers must not call load_events (Parquet tape)"
    );
    assert!(
        src.contains("fingerprint_from_catalog"),
        "ready() should fingerprint from catalog metadata"
    );
    assert!(
        src.contains("spawn_blocking"),
        "datasets refresh should be asynchronous"
    );
}

#[test]
fn pom_worker_does_not_tick_replay_runs() {
    let src = include_str!("../src/bin/worker.rs");
    assert!(
        !src.contains("tick_replay_runs"),
        "pom-worker must not execute historical replay jobs"
    );
}

#[test]
fn dedicated_replay_worker_binary_exists() {
    let src = include_str!("../src/bin/historical_replay_worker.rs");
    assert!(src.contains("run_replay_worker_loop"));
}

#[test]
fn replay_worker_uses_gdsm_with_records_path() {
    let src = include_str!("../src/historical_replay/worker.rs");
    assert!(src.contains("run_gdsm_streaming"));
    assert!(src.contains("MergedReplayEvents"));
}