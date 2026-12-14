//! Catalog-first metrics: the default replay path must not pre-scan the tape.
//!
//! Single test in its own binary because it mutates `GDSM_REPLAY_FULL_TAPE_SCAN`.
//! Requires `pommarket_test` on 127.0.0.1:5440:
//!
//! ```text
//! cargo test --test gdsm_replay_catalog_first -- --ignored
//! ```

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::{
    refresh_catalog, reset_tape_scan_probe, tape_scan_probe, write_synthetic_v2_tape, EventFilter,
    StreamBudget,
};
use pommarket::historical_replay::{
    get_run, queue_replay_from_config, resolve_tape_metrics, ReplayLimits,
};
use serde_json::json;
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

/// Delete runs/user rows created by this test so the shared `pommarket_test` database
/// keeps no claimable rows for other replay suites.
async fn cleanup_test_runs(pool: &PgPool) {
    sqlx::query(
        "DELETE FROM gdsm_replay_runs
          WHERE user_id IN (SELECT id FROM users
                             WHERE email LIKE 'replay-catalog-%@test.local')",
    )
    .execute(pool)
    .await
    .expect("cleanup test runs");
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn default_path_uses_catalog_metrics_and_skips_the_full_scan() {
    let dir = std::env::temp_dir().join(format!("replay-catalog-first-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // A Capture V2 store (`<dir>/v2/catalog.jsonl` + sealed parts) is the only tape a
    // replay discovers; the V1 writer is retired and cannot feed a catalog.
    write_synthetic_v2_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();

    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay-catalog-first', 'active') RETURNING id",
        )
        .bind(format!("replay-catalog-{}@test.local", Uuid::new_v4()))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    let config = json!({
        "capital": "1000",
        "markets": [{
            "condition_id": "cond-hist",
            "yes_token": "yes-tok",
            "no_token": "no-tok",
            "title": "Synthetic binary",
            "end_ts": 1_900_000_000_i64,
        }],
        "from_ms": 1_700_000_000_000_i64,
        "to_ms": 1_700_000_100_000_i64,
    });
    let run_id = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    let worker_id = "catalog-first-worker";
    // Take the lease directly: `claim_run` picks the oldest claimable row cluster-wide,
    // which is covered separately by `gdsm_replay_config_idempotency`.
    sqlx::query(
        "UPDATE gdsm_replay_runs
            SET status = 'running', worker_id = $2, locked_at = now(),
                started_at = COALESCE(started_at, now())
          WHERE id = $1",
    )
    .bind(run_id)
    .bind(worker_id)
    .execute(&pool)
    .await
    .unwrap();

    let limits = ReplayLimits::default();
    let budget = StreamBudget::from_limits(&limits);
    let mut filter = EventFilter::default();
    filter.conditions = vec!["cond-hist".into()];
    let row = get_run(&pool, user, run_id).await.unwrap().unwrap();

    reset_tape_scan_probe();
    let metrics = resolve_tape_metrics(
        &pool,
        run_id,
        worker_id,
        &dir,
        &filter,
        None,
        budget.clone(),
        2,
        &json!({}),
        row.locked_at,
        row.started_at,
        &limits,
        1,
    )
    .await
    .expect("catalog metrics");
    let (scans, scanned_events) = tape_scan_probe();
    assert_eq!(scans, 0, "default path must not run a full tape pre-scan");
    assert_eq!(scanned_events, 0);
    assert!(
        metrics.events_total > 0,
        "catalog index must provide an estimate"
    );
    assert_eq!(
        metrics.seconds_total, 0,
        "catalog path cannot know the step count"
    );

    let after = get_run(&pool, user, run_id).await.unwrap().unwrap();
    assert_eq!(
        after.progress["current_stage"], "catalog_validation",
        "worker must report the catalog stage"
    );
    assert_eq!(after.progress["events_total_is_estimate"], true);
    assert_eq!(after.progress["events_processed"], 0);
    assert!(after.locked_at.is_some(), "checkpoint must renew the lease");

    // Opt-in full scan is the only path that reads the whole tape, and it does so once.
    std::env::set_var("GDSM_REPLAY_FULL_TAPE_SCAN", "1");
    reset_tape_scan_probe();
    let scanned = resolve_tape_metrics(
        &pool,
        run_id,
        worker_id,
        &dir,
        &filter,
        None,
        budget,
        2,
        &json!({}),
        row.locked_at,
        row.started_at,
        &limits,
        1,
    )
    .await
    .expect("full scan metrics");
    let (scans, scanned_events) = tape_scan_probe();
    std::env::remove_var("GDSM_REPLAY_FULL_TAPE_SCAN");
    assert_eq!(
        scans, 1,
        "GDSM_REPLAY_FULL_TAPE_SCAN=1 must scan exactly once"
    );
    assert_eq!(scanned_events, scanned.events_total);
    assert!(scanned.events_total > 0);
    assert!(
        scanned.seconds_total > 0,
        "a real scan yields the exact step count"
    );

    let _ = std::fs::remove_dir_all(dir);
    cleanup_test_runs(&pool).await;
}
