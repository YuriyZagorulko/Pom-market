//! Analytics backfill without re-running GDSM.

mod test_support;

use pommarket::db::{connect, migrate};
use pommarket::historical_replay::{count_runs_needing_backfill, rebuild_analytics_for_run};
use test_support::assert_test_database_url;

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn backfill_rebuilds_analytics_from_report_and_decisions() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let run_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM gdsm_replay_runs WHERE status = 'completed' AND report IS NOT NULL ORDER BY finished_at DESC NULLS LAST LIMIT 1",
    )
    .fetch_optional(&pool)
    .await
    .unwrap()
    .expect("need a completed replay from gdsm_historical_replay test first");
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
