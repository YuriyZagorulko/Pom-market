//! Replay must never silently use a segment the archive already recorded as damaged.
//!
//! ```text
//! cargo test --test historical_replay_integrity_gate -- --ignored --test-threads=1
//! ```
//!
//! Single test in its own binary because it sets `CLOB_CAPTURE_DATA_DIR`.

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::{refresh_catalog, write_synthetic_tape};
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

async fn seed_integrity_row(pool: &PgPool, path: &str, status: &str, bytes: i64, modified_ms: i64) {
    sqlx::query(
        "INSERT INTO historical_integrity_files
             (path, bytes, modified_ms, sha256, seal_sha256, status, error, detail, checked_at)
         VALUES ($1, $2, $3, NULL, NULL, $4, $5, '{}'::jsonb, now())
         ON CONFLICT (path) DO UPDATE
            SET bytes = EXCLUDED.bytes, modified_ms = EXCLUDED.modified_ms,
                status = EXCLUDED.status, error = EXCLUDED.error, checked_at = now()",
    )
    .bind(path)
    .bind(bytes)
    .bind(modified_ms)
    .bind(status)
    .bind(if status == "ok" {
        None
    } else {
        Some("recorded by test".to_string())
    })
    .execute(pool)
    .await
    .expect("seed integrity row");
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
async fn replay_refuses_known_damaged_segments_but_never_requires_a_full_check() {
    let dir = std::env::temp_dir().join(format!("replay-gate-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    let catalog = refresh_catalog(&dir).unwrap();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", dir.to_string_lossy().to_string());
    let segment = catalog
        .segments
        .keys()
        .next()
        .cloned()
        .expect("fixture segment");

    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = create_user(&pool).await;

    // 1. No integrity check has ever run: replay works and says so.
    sqlx::query("DELETE FROM historical_integrity_files")
        .execute(&pool)
        .await
        .unwrap();
    let (status, error, progress) = run_once(&pool, user, "1000").await;
    assert_eq!(status, "completed", "error: {error:?}");
    assert_eq!(progress["integrity_archive_checked"], false);
    assert_eq!(progress["integrity_verified_files"], 0);

    // 2. The archive recorded this segment as corrupt: replay refuses to use it.
    seed_integrity_row(&pool, &segment, "corrupt", 1, 1).await;
    let (status, error, _) = run_once(&pool, user, "1001").await;
    assert_eq!(status, "failed");
    let message = error.unwrap_or_default();
    assert!(
        message.contains("integrity check blocks this replay"),
        "unexpected error: {message}"
    );
    assert!(message.contains("corrupt"), "unexpected error: {message}");
    assert!(
        message.contains("cond-hist"),
        "market must be named: {message}"
    );
    assert!(message.contains("Check data integrity"), "{message}");

    // 3. `unreadable` blocks the same way.
    seed_integrity_row(&pool, &segment, "unreadable", 1, 1).await;
    let (status, error, _) = run_once(&pool, user, "1002").await;
    assert_eq!(status, "failed");
    assert!(error.unwrap_or_default().contains("unreadable"));

    // 4. A stored `ok` verdict that no longer matches the file is NOT treated as
    //    verified, and does not block either (integrity is not a prerequisite).
    seed_integrity_row(&pool, &segment, "ok", 1, 1).await;
    let (status, error, progress) = run_once(&pool, user, "1003").await;
    assert_eq!(status, "completed", "error: {error:?}");
    assert_eq!(progress["integrity_archive_checked"], true);
    assert!(
        progress["integrity_unverified_files"].as_u64().unwrap_or(0) >= 1,
        "a stale verdict must not be reported as verified: {progress}"
    );

    std::fs::remove_dir_all(dir).ok();
}
