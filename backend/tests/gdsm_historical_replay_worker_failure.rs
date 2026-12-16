//! Historical replay worker terminal failures (capture dir / load errors).

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_replay::{create_run, get_run, set_user_status, tick_replay_runs};
use serde_json::json;
use test_support::assert_test_database_url;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn replay_worker_marks_failed_when_capture_dir_missing() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay-fail', 'active') RETURNING id",
        )
        .bind(format!("replay-fail-{}@test.local", uuid::Uuid::new_v4()))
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
            "title": "Missing tape",
            "end_ts": 1_700_000_000
        }],
        "sources": [],
        "playback_speed": "max",
        "batch_steps": 1
    });
    let prev = std::env::var("CLOB_CAPTURE_DATA_DIR").ok();
    std::env::set_var(
        "CLOB_CAPTURE_DATA_DIR",
        "/tmp/pom-replay-missing-capture-dir-never-exists",
    );
    let run_id = create_run(&pool, user, &config).await.unwrap();
    set_user_status(&pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    tick_replay_runs(&pool).await.unwrap();
    match prev {
        Some(value) => std::env::set_var("CLOB_CAPTURE_DATA_DIR", value),
        None => std::env::remove_var("CLOB_CAPTURE_DATA_DIR"),
    }
    let row = get_run(&pool, user, run_id).await.unwrap().expect("run");
    assert_eq!(row.status, "failed");
    let error = row.error.as_deref().unwrap_or("");
    assert!(!error.is_empty(), "expected persisted error message");
    // The missing directory is reported as a missing Capture V2 store, never a V1 fallback.
    assert!(error.contains("V2"), "{error}");
    assert!(row.worker_id.is_none());
    assert!(row.finished_at.is_some());
}
