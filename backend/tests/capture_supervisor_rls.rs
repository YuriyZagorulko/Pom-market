//! Direct worker UPDATE on settings remains blocked; 0058 function is the supported path.

mod test_support;

use chrono::{Duration, Utc};
use pommarket::clob_capture::{record_supervisor_reconcile, write_health, Health};
use pommarket::db::{begin_as, connect, migrate};
use test_support::assert_test_database_url;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn worker_direct_settings_update_still_blocked_when_enabled() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let admin_pool = connect(&url).await.unwrap();
    let worker_url = std::env::var("WORKER_DATABASE_URL").expect("WORKER_DATABASE_URL");
    assert_test_database_url(&worker_url);
    let worker_pool = connect(&worker_url).await.unwrap();
    let before = Utc::now() - Duration::hours(1);
    {
        let mut tx = begin_as(&admin_pool, None, "admin").await.unwrap();
        sqlx::query(
            "UPDATE clob_capture_settings SET enabled = true, supervisor_last_reconcile_at = $1 WHERE id = 1",
        )
        .bind(before)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let mut tx = begin_as(&worker_pool, None, "worker").await.unwrap();
    let direct = sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_last_reconcile_at = now() WHERE id = 1",
    )
    .execute(&mut *tx)
    .await;
    assert!(direct.is_err() || direct.as_ref().map(|r| r.rows_affected()).unwrap_or(0) == 0);
    tx.rollback().await.ok();

    let mut tx = begin_as(&worker_pool, None, "worker").await.unwrap();
    record_supervisor_reconcile(&mut tx, None, None)
        .await
        .expect("0058 function");
    tx.commit().await.unwrap();
    let mut read = begin_as(&worker_pool, None, "worker").await.unwrap();
    let after: chrono::DateTime<Utc> = sqlx::query_scalar(
        "SELECT supervisor_last_reconcile_at FROM clob_capture_settings WHERE id = 1",
    )
    .fetch_one(&mut *read)
    .await
    .unwrap();
    read.commit().await.ok();
    assert!(after > before);
}

/// 0074: the recorder (worker) may recreate the single health row after a reset; the app
/// role keeps its read-only access and cannot insert.
#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn worker_can_recreate_health_row_but_app_cannot() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let admin = connect(&url).await.unwrap();
    test_support::ensure_local_test_login_roles(&admin).await;
    let worker_url = std::env::var("WORKER_DATABASE_URL").expect("WORKER_DATABASE_URL");
    assert_test_database_url(&worker_url);
    let worker = connect(&worker_url).await.unwrap();
    let app_url = std::env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL");
    assert_test_database_url(&app_url);
    let app = connect(&app_url).await.unwrap();

    sqlx::query("DELETE FROM clob_capture_health")
        .execute(&admin)
        .await
        .unwrap();
    let mut tx = begin_as(&worker, None, "worker").await.unwrap();
    write_health(&mut tx, &Health::stopped()).await.unwrap();
    tx.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_health")
        .fetch_one(&admin)
        .await
        .unwrap();
    assert_eq!(count, 1);

    sqlx::query("DELETE FROM clob_capture_health")
        .execute(&admin)
        .await
        .unwrap();
    let mut tx = begin_as(&app, None, "worker").await.unwrap();
    let denied = write_health(&mut tx, &Health::stopped()).await;
    assert!(denied.is_err(), "pommarket_app must not create health rows");
    tx.rollback().await.ok();

    let mut tx = begin_as(&worker, None, "worker").await.unwrap();
    write_health(&mut tx, &Health::stopped()).await.unwrap();
    tx.commit().await.unwrap();
}
