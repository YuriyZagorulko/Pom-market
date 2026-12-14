//! Integration checks for capture supervisor + on-disk recovery (local DB + mock Docker only).

#[path = "helpers/capture_supervisor_mocks.rs"]
mod capture_supervisor_mocks;

use std::sync::Arc;
use std::time::Duration;

use capture_supervisor_mocks::{hdd_script, reset_supervisor, MockDocker};
use pommarket::capture_supervisor::resilience::{
    connect_supervisor_pool, is_transient_db_error, ping_database, wait_for_supervisor_pool,
};
use pommarket::capture_supervisor::{
    reconcile_once, recording_phase, RecordingPhase, SupervisorConfig,
};
use pommarket::clob_capture::{reconcile_capture, supervisor_state, Health};
use pommarket::db::{begin_as, connect, migrate};
use test_support::assert_test_database_url;
use tokio::sync::Mutex;

mod test_support;

fn supervisor_cfg(mock: &MockDocker, url: String, hdd_ok: bool) -> SupervisorConfig {
    SupervisorConfig {
        bind: "127.0.0.1:9".into(),
        token: "t".into(),
        database_url: url,
        repo_root: mock.root.clone(),
        compose_file: mock.compose_file.clone(),
        compose_project: "pom-market-capture".into(),
        reconcile_seconds: 30,
        docker_bin: mock.docker_bin.to_string_lossy().into(),
        disk_uuid: "x".into(),
        host_mount: mock.root.join("mnt"),
        host_data_dir: mock.root.join("data"),
        disk_source: None,
        hdd_script: Some(hdd_script(&mock.root, hdd_ok, "hdd fail")),
        db_retry_max_interval_secs: 2,
        db_acquire_timeout_secs: 5,
        db_max_connections: 3,
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn postgres_pool_ping_after_connect() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    assert_test_database_url(&url);
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect_supervisor_pool(&url, Duration::from_secs(10), 3)
        .await
        .unwrap();
    ping_database(&pool).await.unwrap();
    ping_database(&pool).await.unwrap();
}

#[tokio::test]
async fn postgres_retry_eventually_connects_when_url_becomes_valid() {
    let good = std::env::var("WORKER_DATABASE_URL").ok().filter(|u| {
        assert_test_database_url(u);
        true
    });
    let Some(url) = good else {
        eprintln!("skip: WORKER_DATABASE_URL unset");
        return;
    };
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = tokio::time::timeout(
        Duration::from_secs(15),
        wait_for_supervisor_pool(
            &url,
            Duration::from_secs(5),
            3,
            Duration::from_millis(100),
            Duration::from_secs(2),
        ),
    )
    .await
    .expect("pool connect timed out");
    ping_database(&pool).await.unwrap();
}

#[test]
fn closed_port_errors_are_transient() {
    let err = "pool timed out while waiting for an open connection";
    assert!(is_transient_db_error(err));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn docker_transient_inspect_fails_then_recovers() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    assert_test_database_url(&url);
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true, supervisor_version = 10 WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mock = MockDocker::with_transient_inspect_failure("docker-blip");
    let ok = hdd_script(&mock.root, true, "");
    let cfg = SupervisorConfig {
        hdd_script: Some(ok),
        ..supervisor_cfg(&mock, url.clone(), true)
    };
    let guard = Arc::new(Mutex::new(()));
    let fail = reconcile_once(&cfg, &pool, &guard).await;
    assert!(fail.error.is_some());
    assert_eq!(fail.stage.as_deref(), Some("docker_inspect"));

    mock.clear_transient_docker_failure();
    let ok = reconcile_once(&cfg, &pool, &guard).await;
    assert!(ok.hdd_ok);
    assert!(ok.error.is_none());
    assert_eq!(ok.container, "running");
    assert!(mock.count_compose_up() >= 1);
    reset_supervisor(&pool).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn parallel_reconcile_serializes_compose_up() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true, supervisor_version = 11 WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mock = MockDocker::with_slow_up("race", 400);
    let cfg = Arc::new(supervisor_cfg(&mock, url, true));
    let guard = Arc::new(Mutex::new(()));
    let c1 = cfg.clone();
    let p1 = pool.clone();
    let g1 = guard.clone();
    let c2 = cfg.clone();
    let p2 = pool.clone();
    let g2 = guard.clone();
    let t1 = tokio::spawn(async move { reconcile_once(&c1, &p1, &g1).await });
    let t2 = tokio::spawn(async move { reconcile_once(&c2, &p2, &g2).await });
    let (r1, r2) = tokio::join!(t1, t2);
    let _ = r1.unwrap();
    let _ = r2.unwrap();
    assert_eq!(
        mock.count_compose_up(),
        1,
        "mutex must serialize compose up; log: {}",
        mock.calls()
    );
    reset_supervisor(&pool).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn hdd_preflight_blocks_compose_up() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query("UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true WHERE id = 1")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mock = MockDocker::new("hdd-block");
    let cfg = supervisor_cfg(&mock, url, false);
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert!(!report.hdd_ok);
    assert_eq!(mock.count_compose_up(), 0);
    reset_supervisor(&pool).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn capture_health_readable_while_container_stopped() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "worker").await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_health SET connection_status = 'stopped', subscribed_tokens = 60, subscribed_markets = 30, last_event_at = NULL WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query("UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true, supervisor_version = 12 WHERE id = 1")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let snap = pommarket::capture_supervisor::load_capture_health(&pool)
        .await
        .unwrap();
    assert_eq!(snap.connection_status, "stopped");
    assert_eq!(snap.subscribed_tokens, 60);
    assert!(snap.last_event_at.is_none());
    let mock = MockDocker::new("stopped-cap");
    mock.set_running(false);
    let cfg = supervisor_cfg(&mock, url, true);
    let guard = Arc::new(Mutex::new(()));
    let report = reconcile_once(&cfg, &pool, &guard).await;
    assert_eq!(
        report.container, "running",
        "supervisor should start capture while health row is still stale"
    );
    let snap_after = pommarket::capture_supervisor::load_capture_health(&pool)
        .await
        .unwrap();
    assert_eq!(
        snap_after.connection_status, "stopped",
        "DB health updates only when capture process runs"
    );
    reset_supervisor(&pool).await;
}

#[test]
fn quiet_live_heartbeat_without_events_is_not_ws_failure() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: None,
        subscribed_markets: 30,
        subscribed_tokens: 60,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert_eq!(
        recording_phase(&health, true, 60, 0),
        RecordingPhase::RecordingActive,
        "quiet markets must not be classified as hard failure when WS heartbeat is fresh"
    );
}

#[test]
fn stale_heartbeat_with_reconnecting_is_degraded_not_active() {
    let health = Health {
        connection_status: "reconnecting".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: None,
        subscribed_markets: 30,
        subscribed_tokens: 60,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: true,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert_ne!(
        recording_phase(&health, true, 60, 0),
        RecordingPhase::RecordingActive
    );
}

#[test]
fn parquet_crash_tmp_survives_reconcile_restart() {
    let dir = std::env::temp_dir().join(format!("cap-parquet-recover-{}", std::process::id()));
    let token_dir = dir
        .join("v1/provider=polymarket_clob/dataset=l2_capture/condition=c/token=t/date=2025-01-01");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join("part-open.parquet.tmp"), b"partial-bytes").unwrap();
    let first = reconcile_capture(&dir);
    assert!(first.gaps.iter().any(|g| g.reason == "unfinished_segment"));
    let confirmed_before = first.confirmed_segments;
    let second = reconcile_capture(&dir);
    assert_eq!(second.confirmed_segments, confirmed_before);
    assert!(
        second.fresh_gaps.is_empty(),
        "reconcile must be idempotent for known tmp gaps"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mount_guard_refuses_unmarked_dir_when_enabled() {
    std::env::set_var("CLOB_CAPTURE_MOUNT_GUARD", "1");
    let dir = std::env::temp_dir().join(format!("cap-unguarded-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let err = pommarket::clob_capture::resolve_capture_dir(Some(&dir));
    std::env::remove_var("CLOB_CAPTURE_MOUNT_GUARD");
    assert!(err.is_err(), "must not treat temp dir as production HDD");
    let _ = std::fs::remove_dir_all(dir);
}

/// A recorder that stays up while status.json says `failed` is restarted once; a second
/// reconcile inside the 5-minute backoff must not restart it again.
#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn a_stuck_recorder_is_restarted_then_backed_off() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    assert_test_database_url(&url);
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let pool = connect(&url).await.unwrap();
    reset_supervisor(&pool).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true, supervisor_version = 13 WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mock = MockDocker::new("restart-recorder");
    mock.set_running(true);
    let cfg = supervisor_cfg(&mock, url, true);
    let v2 = cfg.host_data_dir.join("v2");
    std::fs::create_dir_all(&v2).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let status = serde_json::json!({
        "schema": 2,
        "phase": "failed",
        "detail": "recorder failed",
        "pid": 1,
        "started_ms": now - 1_000,
        "updated_ms": now,
        "subscriptions": 60,
        "events_total": 0,
        "events_today": 0,
        "events_day": "2026-12-14",
        "last_durable_seq": -1,
        "free_bytes": 0,
        "storage_bytes": 0,
        "compaction": {}
    });
    std::fs::write(v2.join("status.json"), status.to_string()).unwrap();

    let guard = Arc::new(Mutex::new(()));
    let first = reconcile_once(&cfg, &pool, &guard).await;
    assert_eq!(
        first.stage.as_deref(),
        Some("recorder_restarted"),
        "{first:?}"
    );
    assert_eq!(mock.count_compose_up(), 1, "{}", mock.calls());
    assert!(
        mock.calls().matches(" stop ").count() >= 1,
        "restart must stop the old container: {}",
        mock.calls()
    );

    let mut tx = begin_as(&pool, None, "worker").await.unwrap();
    let state = supervisor_state(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(state.supervisor_last_restart_at.is_some());

    let second = reconcile_once(&cfg, &pool, &guard).await;
    assert_eq!(
        second.stage.as_deref(),
        Some("recorder_backoff"),
        "{second:?}"
    );
    assert_eq!(
        mock.count_compose_up(),
        1,
        "the 5-minute backoff must not restart again"
    );

    reset_supervisor(&pool).await;
}
