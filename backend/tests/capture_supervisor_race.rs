//! Race scenarios: DB desired state vs supervisor reconcile.

#[path = "helpers/capture_supervisor_mocks.rs"]
mod capture_supervisor_mocks;

use std::sync::Arc;

use capture_supervisor_mocks::{hdd_script, reset_supervisor, MockDocker};
use pommarket::capture_supervisor::{reconcile_once, SupervisorConfig};
use pommarket::clob_capture::{request_recording_start, request_recording_stop};
use pommarket::db::{begin_as, connect, migrate};
use test_support::assert_test_database_url;
use tokio::sync::Mutex;

mod test_support;

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn parallel_start_and_stop_requests() {
    let url = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let pool_start = pool.clone();
    let pool2 = pool.clone();
    let s = tokio::spawn(async move {
        let mut tx = begin_as(&pool_start, None, "admin").await.unwrap();
        request_recording_start(&mut tx).await
    });
    let t = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let mut tx = begin_as(&pool2, None, "admin").await.unwrap();
        request_recording_stop(&mut tx).await
    });
    let (a, b) = tokio::join!(s, t);
    let busy = |e: &str| e == "operation_in_progress";
    let ok = |r: &Result<Result<(i64, _, bool), String>, _>| {
        match r {
            Ok(Ok(_)) => true,
            Ok(Err(msg)) => busy(msg),
            Err(_) => false,
        }
    };
    let ok_stop = |r: &Result<Result<i64, String>, _>| {
        match r {
            Ok(Ok(_)) => true,
            Ok(Err(msg)) => busy(msg),
            Err(_) => false,
        }
    };
    assert!(ok(&a) || ok_stop(&b));
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let state = pommarket::clob_capture::supervisor_state(&mut tx).await.unwrap();
    let _ = pommarket::clob_capture::finish_supervisor_operation(&mut tx, None, None).await;
    tx.commit().await.unwrap();
    assert!(state.supervisor_desired == "running" || state.supervisor_desired == "stopped");
    reset_supervisor(&pool).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn stop_version_wins_no_compose_up() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = pommarket::db::begin_as(&pool, None, "worker").await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = 'stopped', supervisor_version = 4, enabled = false WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mock = MockDocker::new("stop-wins");
    let ok = hdd_script(&mock.root, true, "");
    let cfg = SupervisorConfig {
        bind: "127.0.0.1:9".into(),
        token: "t".into(),
        database_url: url.clone(),
        repo_root: mock.root.clone(),
        compose_file: mock.compose_file.clone(),
        compose_project: "pom-market-capture".into(),
        reconcile_seconds: 30,
        docker_bin: mock.docker_bin.to_string_lossy().into(),
        disk_uuid: "x".into(),
        host_mount: mock.root.join("mnt"),
        host_data_dir: mock.root.join("data"),
        disk_source: None,
        hdd_script: Some(ok),
        db_retry_max_interval_secs: 60,
        db_acquire_timeout_secs: 30,
        db_max_connections: 5,
    };
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert_eq!(report.desired, "stopped");
    capture_supervisor_mocks::assert_no_compose_up(&mock.calls());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn duplicate_start_is_idempotent() {
    let url = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let (v1, _, _) = request_recording_start(&mut tx).await.unwrap();
    pommarket::clob_capture::finish_supervisor_operation(&mut tx, None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let (v2, _, _) = request_recording_start(&mut tx).await.unwrap();
    assert_eq!(v1, v2);
}