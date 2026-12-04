//! DB races and supervisor desired state (pommarket_test).

use pommarket::clob_capture::{
    finish_supervisor_operation, request_recording_start, request_recording_stop, supervisor_state,
};
use pommarket::db::{begin_as, migrate};
use sqlx::PgPool;

async fn reset_supervisor(pool: &PgPool) {
    sqlx::query(
        "UPDATE clob_capture_settings SET
            supervisor_desired = 'stopped',
            enabled = false,
            supervisor_version = 0,
            supervisor_operation = 'idle',
            supervisor_last_error = NULL,
            supervisor_last_error_stage = NULL
         WHERE id = 1",
    )
    .execute(pool)
    .await
    .expect("reset supervisor");
}

#[tokio::test]
async fn supervisor_version_monotonic_and_stale_start_loses() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let pool = pommarket::db::connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let (v1, _, _) = request_recording_start(&mut tx).await.unwrap();
    finish_supervisor_operation(&mut tx, None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let v2 = request_recording_stop(&mut tx).await.unwrap();
    finish_supervisor_operation(&mut tx, None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(v2 > v1);
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let state = supervisor_state(&mut tx).await.unwrap();
    assert_eq!(state.supervisor_desired, "stopped");
    assert_eq!(state.supervisor_version, v2);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn idempotent_start_when_already_running() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let pool = pommarket::db::connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let (v1, _, _) = request_recording_start(&mut tx).await.unwrap();
    finish_supervisor_operation(&mut tx, None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let (v2, _, _) = request_recording_start(&mut tx).await.unwrap();
    assert_eq!(v1, v2);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn concurrent_ops_serialize_via_advisory_lock() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    migrate(&url).await.unwrap();
    let pool = pommarket::db::connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let pool2 = pool.clone();
    let pool3 = pool.clone();
    let a = tokio::spawn(async move {
        let mut tx = begin_as(&pool3, None, "admin").await.unwrap();
        let _ = request_recording_start(&mut tx).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = tx.commit().await;
    });
    let b = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let mut tx = begin_as(&pool2, None, "admin").await.unwrap();
        request_recording_stop(&mut tx).await
    });
    let (_a, b) = tokio::join!(a, b);
    let stop = b.unwrap();
    assert!(
        stop.is_ok() || stop.as_ref().err().map(String::as_str) == Some("operation_in_progress")
    );
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let _ = finish_supervisor_operation(&mut tx, None, None).await;
    tx.commit().await.ok();
    reset_supervisor(&pool).await;
}
