//! Supervisor reconcile + mock Docker / HDD (pommarket_test).

#[path = "helpers/capture_supervisor_mocks.rs"]
mod capture_supervisor_mocks;

use std::sync::Arc;

use capture_supervisor_mocks::{
    assert_compose_up_exact, assert_no_compose_up, hdd_script, reset_supervisor, MockDocker,
};
use pommarket::capture_supervisor::{reconcile_once, SupervisorConfig};
use pommarket::db::{connect, migrate};
use test_support::assert_test_database_url;
use tokio::sync::Mutex;

mod test_support;

fn supervisor_cfg(mock: &MockDocker, worker_url: &str, hdd: Option<std::path::PathBuf>) -> SupervisorConfig {
    SupervisorConfig {
        bind: "127.0.0.1:9".into(),
        token: "test".into(),
        database_url: worker_url.into(),
        repo_root: mock.root.clone(),
        compose_file: mock.compose_file.clone(),
        compose_project: "pom-market-capture".into(),
        reconcile_seconds: 30,
        docker_bin: mock.docker_bin.to_string_lossy().into(),
        disk_uuid: "00000000-0000-0000-0000-000000000001".into(),
        host_mount: mock.root.join("mnt"),
        host_data_dir: mock.root.join("data"),
        disk_source: None,
        hdd_script: hdd,
    }
}

async fn set_desired(_pool: &sqlx::PgPool, desired: &str) {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    let root = connect(&mig).await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = $1, enabled = ($1 = 'running'), supervisor_version = supervisor_version + 1 WHERE id = 1",
    )
    .bind(desired)
    .execute(&root)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn reconcile_hdd_fail_never_compose_up() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    assert_test_database_url(&mig);
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    set_desired(&pool, "running").await;
    let mock = MockDocker::new("hdd-fail");
    let fail = hdd_script(&mock.root, false, "marker missing");
    let cfg = supervisor_cfg(&mock, &url, Some(fail));
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert!(!report.hdd_ok);
    assert_no_compose_up(&mock.calls());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn reconcile_hdd_ok_compose_up_exact_args() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    set_desired(&pool, "running").await;
    let mock = MockDocker::new("hdd-ok");
    let ok = hdd_script(&mock.root, true, "");
    let cfg = supervisor_cfg(&mock, &url, Some(ok));
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert!(report.hdd_ok);
    assert_compose_up_exact(&mock.calls());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn reconcile_hdd_lost_stops_running_container() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    set_desired(&pool, "running").await;
    let mock = MockDocker::new("hdd-lost");
    mock.set_running(true);
    let fail = hdd_script(&mock.root, false, "uuid mismatch");
    let cfg = supervisor_cfg(&mock, &url, Some(fail));
    let guard = Arc::new(Mutex::new(()));
    let _ = reconcile_once(&cfg, &pool, &guard).await;
    assert_no_compose_up(&mock.calls());
    assert!(mock.calls().contains("stop"), "expected graceful stop when HDD fails");
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn reconcile_desired_stopped_compose_stop() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    set_desired(&pool, "stopped").await;
    let mock = MockDocker::new("stop");
    mock.set_running(true);
    let ok = hdd_script(&mock.root, true, "");
    let cfg = supervisor_cfg(&mock, &url, Some(ok));
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert_eq!(report.container, "stopped");
    assert!(mock.calls().contains("stop"));
    assert_no_compose_up(&mock.calls());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn reconcile_recovery_audits_on_hdd_failure() {
    let mig = std::env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&mig).await.unwrap();
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    set_desired(&pool, "running").await;
    let mock = MockDocker::new("audit");
    let fail = hdd_script(&mock.root, false, "mount missing");
    let cfg = supervisor_cfg(&mock, &url, Some(fail));
    let guard = Arc::new(Mutex::new(()));
    let _ = reconcile_once(&cfg, &pool, &guard).await;
    let actions = capture_supervisor_mocks::audit_actions(&pool).await;
    assert!(actions.iter().any(|a| a == "recording_recovery_attempted"));
    assert!(actions.iter().any(|a| a == "recording_recovery_failed"));
}