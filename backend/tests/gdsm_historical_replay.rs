//! GDSM historical replay worker + ledger. pommarket_test and temp Parquet only.

mod test_support;

use std::sync::{Mutex, OnceLock};

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::{refresh_catalog, write_synthetic_tape};
use pommarket::historical_replay::{create_run, get_run, tick_replay_runs};
use serde_json::json;
use test_support::assert_test_database_url;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

fn with_capture_dir<F: FnOnce()>(dir: &std::path::Path, f: F) {
    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let prev = std::env::var("CLOB_CAPTURE_DATA_DIR").ok();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", dir);
    f();
    match prev {
        Some(value) => std::env::set_var("CLOB_CAPTURE_DATA_DIR", value),
        None => std::env::remove_var("CLOB_CAPTURE_DATA_DIR"),
    }
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn replay_worker_finishes_synthetic_tape() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let temp = std::env::temp_dir().join(format!("gdsm-replay-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    write_synthetic_tape(&temp).unwrap();
    refresh_catalog(&temp).unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay', 'active') RETURNING id",
        )
        .bind(format!("replay-{}@test.local", uuid::Uuid::new_v4()))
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
        "sources": ["polymarket_clob/l2_capture"],
        "playback_speed": "max",
        "batch_steps": 1
    });
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", &temp);
    let run_id = create_run(&pool, user, &config).await.unwrap();
    pommarket::historical_replay::set_user_status(&pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    for _ in 0..20 {
        tick_replay_runs(&pool).await.unwrap();
        let row = get_run(&pool, user, run_id).await.unwrap().expect("run");
        if row.status == "completed" {
            let report = row.report.expect("report");
            assert!(report.get("merges").and_then(|v| v.as_u64()).unwrap_or(0) >= 1);
            let decisions = pommarket::historical_replay::list_decisions(
                &pool, user, run_id, None, None, None, -1, 10_000,
            )
            .await
            .unwrap();
            assert!(
                !decisions.is_empty(),
                "replay should persist decision audits"
            );
            let actions: std::collections::BTreeSet<String> =
                decisions.iter().map(|row| row.1.clone()).collect();
            assert!(
                actions
                    .iter()
                    .any(|a| a.starts_with("FILL_") || a.starts_with("PLACE_BID")),
                "decisions: {actions:?}"
            );
            assert!(
                actions.iter().any(|a| a == "MERGE"),
                "decisions: {actions:?}"
            );
            let summary: serde_json::Value = sqlx::query_scalar(
                "SELECT COALESCE(audit_summary, '{}'::jsonb) FROM gdsm_replay_runs WHERE id = $1",
            )
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let analytics: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT analytics_report FROM gdsm_replay_runs WHERE id = $1")
                    .bind(run_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(
                analytics.is_some(),
                "completed run should persist analytics_report"
            );
            assert_eq!(
                analytics
                    .as_ref()
                    .and_then(|v| v.get("version"))
                    .and_then(|v| v.as_str()),
                Some(pommarket::historical_replay::ANALYTICS_VERSION)
            );
            assert_eq!(
                analytics
                    .as_ref()
                    .and_then(|v| v.get("reconciliation"))
                    .and_then(|v| v.get("matches")),
                Some(&serde_json::Value::Bool(true))
            );
            let need_backfill = pommarket::historical_replay::count_runs_needing_backfill(&pool)
                .await
                .unwrap_or(-1);
            eprintln!("runs needing analytics backfill (test db): {need_backfill}");
            assert!(
                summary
                    .get("decision_cycles")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    >= decisions.len() as u64,
                "summary: {summary}"
            );
            let sample = &decisions[0].4;
            for key in [
                "action",
                "decision_reason",
                "state_before",
                "state_after",
                "checks",
                "pnl_delta",
                "triggers",
                "audit_version",
            ] {
                assert!(sample.get(key).is_some(), "export payload missing {key}");
            }
            let decision_count = decisions.len() as i64;
            eprintln!("integration replay decision records: {decision_count}");
            eprintln!("integration audit actions: {actions:?}");
            let dupes = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) - COUNT(DISTINCT decision_id) FROM gdsm_replay_decisions WHERE run_id = $1",
            )
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(dupes, 0, "decision_id must be unique per run");
            std::fs::remove_dir_all(&temp).ok();
            return;
        }
    }
    panic!("replay did not complete in time");
}
