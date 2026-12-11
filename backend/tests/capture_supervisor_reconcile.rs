//! Migration 0058: capture_supervisor_note_reconcile under pommarket_worker only.
//! pommarket_test — dev/prod untouched.

mod test_support;

use chrono::{Duration, Utc};
use pommarket::clob_capture::{record_supervisor_reconcile, supervisor_state};
use pommarket::db::{begin_as, connect, migrate};
use test_support::assert_test_database_url;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
}

/// The app and worker roles are created NOLOGIN by migrations; enable them with the test
/// passwords so this suite also passes on a fresh database, not only after another suite.
async fn ensure_login_roles() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.expect("migrate");
    let admin = connect(&url).await.expect("admin/migrate pool");
    test_support::ensure_local_test_login_roles(&admin).await;
}

async fn worker_pool() -> sqlx::PgPool {
    ensure_login_roles().await;
    let url = std::env::var("WORKER_DATABASE_URL").expect("WORKER_DATABASE_URL");
    assert_local(&url);
    connect(&url).await.expect("worker pool")
}

async fn admin_pool() -> sqlx::PgPool {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    connect(&url).await.expect("admin/migrate pool")
}

async fn app_pool() -> sqlx::PgPool {
    ensure_login_roles().await;
    let url = std::env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL");
    assert_local(&url);
    connect(&url).await.expect("app pool")
}

async fn set_enabled(admin: &sqlx::PgPool, enabled: bool) {
    let mut tx = begin_as(admin, None, "admin").await.unwrap();
    sqlx::query("UPDATE clob_capture_settings SET enabled = $1 WHERE id = 1")
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn reconcile_worker(
    worker: &sqlx::PgPool,
    err: Option<&str>,
    stage: Option<&str>,
) -> Result<pommarket::clob_capture::SupervisorState, String> {
    let mut tx = begin_as(worker, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let out = record_supervisor_reconcile(&mut tx, err, stage).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(out)
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn reconcile_updates_when_enabled_true() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let worker = worker_pool().await;
    set_enabled(&admin, true).await;
    let stale = Utc::now() - Duration::hours(2);
    {
        let mut tx = begin_as(&admin, None, "admin").await.unwrap();
        sqlx::query(
            "UPDATE clob_capture_settings SET supervisor_last_reconcile_at = $1 WHERE id = 1",
        )
        .bind(stale)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let before = reconcile_worker(&worker, Some("e1"), Some("docker_inspect"))
        .await
        .expect("reconcile with enabled=true");
    assert!(
        before.supervisor_last_reconcile_at.unwrap() > stale + Duration::minutes(1),
        "reconcile timestamp must advance"
    );
    assert_eq!(before.supervisor_last_error.as_deref(), Some("e1"));
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn reconcile_updates_when_enabled_false() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let worker = worker_pool().await;
    set_enabled(&admin, false).await;
    let state = reconcile_worker(&worker, None, None)
        .await
        .expect("enabled=false");
    assert!(state.supervisor_last_reconcile_at.is_some());
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn worker_cannot_update_enabled_or_storage_limits_directly() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let worker = worker_pool().await;
    set_enabled(&admin, true).await;
    let mut tx = begin_as(&worker, None, "worker").await.unwrap();
    let limits = sqlx::query(
        "UPDATE clob_capture_settings SET warn_bytes = warn_bytes + 1 WHERE id = 1 AND enabled = true",
    )
    .execute(&mut *tx)
    .await;
    assert!(
        limits.is_err() || limits.as_ref().map(|r| r.rows_affected()).unwrap_or(0) == 0,
        "worker must not change storage limits while enabled=true"
    );
    tx.rollback().await.ok();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn worker_cannot_update_watchlist_retention_directly() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let worker = worker_pool().await;
    let mut tx = begin_as(&worker, None, "worker").await.unwrap();
    let res = sqlx::query(
        "UPDATE clob_capture_watchlist SET retention_enabled = true WHERE id = (SELECT id FROM clob_capture_watchlist LIMIT 1)",
    )
    .execute(&mut *tx)
    .await;
    assert!(res.is_err() || res.unwrap().rows_affected() == 0);
    tx.rollback().await.ok();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn app_role_cannot_execute_reconcile_function() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let app = app_pool().await;
    let mut tx = app.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    let res = sqlx::query_scalar::<_, chrono::DateTime<Utc>>(
        "SELECT capture_supervisor_note_reconcile(NULL, NULL)",
    )
    .fetch_one(&mut *tx)
    .await;
    assert!(
        res.is_err(),
        "pommarket_app must not execute reconcile function: {res:?}"
    );
    tx.rollback().await.ok();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn worker_requires_app_role_worker_for_reconcile() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let worker = worker_pool().await;
    let mut tx = worker.begin().await.unwrap();
    let res = sqlx::query_scalar::<_, chrono::DateTime<Utc>>(
        "SELECT capture_supervisor_note_reconcile(NULL, NULL)",
    )
    .fetch_one(&mut *tx)
    .await;
    assert!(res.is_err(), "missing app.role=worker must fail: {res:?}");
    tx.rollback().await.ok();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn reconcile_preserves_starting_and_stopping_operations() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let worker = worker_pool().await;
    for op in ["starting", "stopping"] {
        let mut tx = begin_as(&admin, None, "admin").await.unwrap();
        sqlx::query(
            "UPDATE clob_capture_settings SET supervisor_operation = $1, enabled = true WHERE id = 1",
        )
        .bind(op)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let state = reconcile_worker(&worker, None, None).await.expect(op);
        assert_eq!(state.supervisor_operation, op);
    }
    let mut tx = begin_as(&admin, None, "admin").await.unwrap();
    sqlx::query("UPDATE clob_capture_settings SET supervisor_operation = 'idle', enabled = true WHERE id = 1")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let state = reconcile_worker(&worker, None, None).await.unwrap();
    assert_eq!(state.supervisor_operation, "idle");
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn repeated_reconcile_calls_are_safe() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let worker = worker_pool().await;
    set_enabled(&admin, true).await;
    let s1 = reconcile_worker(&worker, None, None).await.unwrap();
    let s2 = reconcile_worker(&worker, Some("x"), Some("y"))
        .await
        .unwrap();
    assert!(s2.supervisor_last_reconcile_at.unwrap() >= s1.supervisor_last_reconcile_at.unwrap());
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn grants_and_execute_privileges_after_0058() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let admin = admin_pool().await;
    let can_exec: bool = sqlx::query_scalar(
        "SELECT has_function_privilege('pommarket_worker', 'capture_supervisor_note_reconcile(text,text)', 'EXECUTE')",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    assert!(can_exec);
    let app_cannot: bool = sqlx::query_scalar(
        "SELECT has_function_privilege('pommarket_app', 'capture_supervisor_note_reconcile(text,text)', 'EXECUTE')",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    assert!(!app_cannot);
}
