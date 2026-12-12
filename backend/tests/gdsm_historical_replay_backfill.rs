//! Analytics backfill without re-running GDSM.

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::write_synthetic_v2_tape;
use pommarket::historical_replay::{
    count_runs_needing_backfill, create_run, get_run, rebuild_analytics_for_run, set_user_status,
    tick_replay_runs,
};
use serde_json::json;
use test_support::assert_test_database_url;

/// Run one synthetic Capture V2 replay to completion so this test does not depend on another
/// suite having left a completed run in the database.
async fn completed_v2_replay(pool: &sqlx::PgPool) -> uuid::Uuid {
    let temp = std::env::temp_dir().join(format!("gdsm-backfill-{}", uuid::Uuid::new_v4()));
    write_synthetic_v2_tape(&temp).unwrap();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", &temp);
    let user = {
        let mut tx = begin_as(pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'backfill', 'active') RETURNING id",
        )
        .bind(format!("backfill-{}@test.local", uuid::Uuid::new_v4()))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    let config = json!({
        "capital": "10000",
        "fee_bps": 0,
        "markets": [{
            "condition_id": "cond-hist",
            "yes_token": "yes-tok",
            "no_token": "no-tok",
            "title": "Synthetic",
            "end_ts": 1_700_000_000 + 30 * 86_400
        }],
        "sources": [],
        "playback_speed": "max",
    });
    let run_id = create_run(pool, user, &config).await.unwrap();
    set_user_status(pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    for _ in 0..20 {
        tick_replay_runs(pool).await.unwrap();
        let row = get_run(pool, user, run_id).await.unwrap().expect("run");
        if row.status == "completed" {
            std::fs::remove_dir_all(&temp).ok();
            return run_id;
        }
        assert_ne!(row.status, "failed", "seed replay failed: {:?}", row.error);
    }
    panic!("seed replay did not complete");
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn backfill_rebuilds_analytics_from_report_and_decisions() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let run_id = completed_v2_replay(&pool).await;
    sqlx::query("UPDATE gdsm_replay_runs SET analytics_report = NULL WHERE id = $1")
        .bind(run_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(count_runs_needing_backfill(&pool).await.unwrap() >= 1);
    let snap = rebuild_analytics_for_run(&pool, run_id).await.unwrap();
    assert_eq!(
        snap.get("version").and_then(|v| v.as_str()),
        Some(pommarket::historical_replay::ANALYTICS_VERSION)
    );
    let again: serde_json::Value =
        sqlx::query_scalar("SELECT analytics_report FROM gdsm_replay_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(again.get("execution").is_some());
}
