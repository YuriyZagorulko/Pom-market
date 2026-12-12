//! The V1 capture is retired. Replay must never read a V1 (`l2_capture`) tape, neither as
//! the default source nor as a fallback when no Capture V2 store is published, and it must
//! never complete on one. (The former V1 per-segment integrity-verdict gate had nothing left to
//! gate: Capture V2 verifies every seal hash when its store is opened.)
//!
//! ```text
//! cargo test --test historical_replay_integrity_gate -- --ignored --test-threads=1
//! ```
//!
//! Single test in its own binary because it sets `CLOB_CAPTURE_DATA_DIR`.

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::{refresh_catalog, write_synthetic_tape, V1_RETIRED};
use pommarket::historical_replay::{get_run, queue_replay_from_config, tick_replay_runs};
use serde_json::json;
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

async fn create_user(pool: &PgPool) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.unwrap();
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'replay-integrity-gate', 'active') RETURNING id",
    )
    .bind(format!("replay-gate-{}@test.local", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

/// Leave no claimable run behind from other suites on the shared test database.
async fn reset_test_runs(pool: &PgPool) {
    sqlx::query(
        "UPDATE gdsm_replay_runs
            SET status = 'stopped', worker_id = NULL, locked_at = NULL
          WHERE status IN ('ready', 'running', 'paused')
            AND user_id IN (SELECT id FROM users WHERE email LIKE '%@test.local')",
    )
    .execute(pool)
    .await
    .expect("reset test runs");
}

fn config(capital: &str) -> serde_json::Value {
    json!({
        "capital": capital,
        "markets": [{
            "condition_id": "cond-hist",
            "yes_token": "yes-tok",
            "no_token": "no-tok",
            "title": "Synthetic binary",
            "end_ts": 1_900_000_000_i64,
        }],
        "from_ms": 1_700_000_000_000_i64,
        "to_ms": 1_700_000_100_000_i64,
    })
}

async fn run_once(
    pool: &PgPool,
    user: Uuid,
    capital: &str,
) -> (String, Option<String>, serde_json::Value) {
    reset_test_runs(pool).await;
    let run_id = queue_replay_from_config(pool, user, &config(capital))
        .await
        .unwrap();
    tick_replay_runs(pool).await.unwrap();
    let row = get_run(pool, user, run_id).await.unwrap().unwrap();
    (row.status, row.error, row.progress)
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn replay_never_falls_back_to_a_v1_tape() {
    let dir = std::env::temp_dir().join(format!("replay-gate-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // A complete, catalogued V1 tape and no Capture V2 store.
    write_synthetic_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", dir.to_string_lossy().to_string());

    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = create_user(&pool).await;

    // Default source: the run fails because no V2 store exists; the V1 tape is not read.
    let (status, error, _) = run_once(&pool, user, "1000").await;
    assert_eq!(status, "failed", "error: {error:?}");
    let message = error.unwrap_or_default();
    assert!(message.contains("will not fall back to V1"), "{message}");

    // Explicit V1 source: refused outright with the retirement message.
    reset_test_runs(&pool).await;
    let mut v1 = config("1000");
    v1["sources"] = json!(["polymarket_clob/l2_capture"]);
    match queue_replay_from_config(&pool, user, &v1).await {
        Err(err) => assert!(err.to_string().contains(V1_RETIRED), "{err}"),
        Ok(run_id) => {
            tick_replay_runs(&pool).await.unwrap();
            let row = get_run(&pool, user, run_id).await.unwrap().unwrap();
            assert_eq!(row.status, "failed");
            assert!(
                row.error.unwrap_or_default().contains(V1_RETIRED),
                "a V1 source must be refused"
            );
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}
