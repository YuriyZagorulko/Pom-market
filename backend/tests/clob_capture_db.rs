//! CLOB capture manifests stay off the live and paper ledgers. pommarket_test only.

mod test_support;

use chrono::Utc;
use pommarket::clob_capture::{
    add_watch, desired_tokens, insert_segment, interrupt_capturing, remove_watch, set_settings, settings, sync_subscriptions,
    SegmentWrite, SCHEMA_VERSION,
};
use pommarket::db::{connect, migrate};
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"), "refusing non-local database url");
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn clob_capture_manifest_does_not_touch_live_fills() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let version: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 44 AND success")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(version, 1);
    let fills_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills").fetch_one(&pool).await.unwrap();
    let orders_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders").fetch_one(&pool).await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    let prefs = settings(&mut tx).await.unwrap();
    assert!(!prefs.enabled);
    set_settings(&mut tx, false, prefs.warn_bytes, prefs.limit_bytes, prefs.free_floor_bytes).await.unwrap();
    let id = add_watch(&mut tx, "0xabc", "yes-token", Some("no-token"), Some("Rain"), None, None, None, None).await.unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    assert!(desired.iter().any(|row| row.token_id == "yes-token"));
    assert!(desired.iter().any(|row| row.token_id == "no-token"));
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND token_id IN ('yes-token', 'no-token')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(active, 2);
    let session = Uuid::new_v4();
    sqlx::query("INSERT INTO clob_capture_sessions (id, status) VALUES ($1, 'open')")
        .bind(session)
        .execute(&mut *tx)
        .await
        .unwrap();
    let rejected = insert_segment(
        &mut tx,
        &SegmentWrite {
            id: Uuid::new_v4(),
            session_id: session,
            condition_id: "0xabc".into(),
            token_id: "yes-token".into(),
            capture_date: Utc::now().date_naive(),
            status: "complete".into(),
            data_start_ms: None,
            data_end_ms: None,
            row_count: 1,
            snapshot_count: 1,
            delta_count: 0,
            trade_count: 0,
            gap_count: 1,
            byte_size: 1,
            checksum: None,
            schema_version: SCHEMA_VERSION.into(),
            path: String::new(),
            detail: None,
        },
    )
    .await;
    assert!(rejected.is_err());
    insert_segment(
        &mut tx,
        &SegmentWrite {
            id: Uuid::new_v4(),
            session_id: session,
            condition_id: "0xabc".into(),
            token_id: "yes-token".into(),
            capture_date: Utc::now().date_naive(),
            status: "capturing".into(),
            data_start_ms: Some(1),
            data_end_ms: None,
            row_count: 1,
            snapshot_count: 1,
            delta_count: 0,
            trade_count: 0,
            gap_count: 0,
            byte_size: 10,
            checksum: None,
            schema_version: SCHEMA_VERSION.into(),
            path: String::new(),
            detail: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(interrupt_capturing(&mut tx).await.unwrap(), 1);
    let session_status: String = sqlx::query_scalar("SELECT status FROM clob_capture_sessions WHERE id = $1")
        .bind(session)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(session_status, "closed");
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();

    let fills_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills").fetch_one(&pool).await.unwrap();
    let orders_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders").fetch_one(&pool).await.unwrap();
    assert_eq!(fills_before, fills_after);
    assert_eq!(orders_before, orders_after);
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn killed_capture_restarts_with_a_new_snapshot() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let fills_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills").fetch_one(&pool).await.unwrap();
    let orders_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders").fetch_one(&pool).await.unwrap();
    let rotation_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_gaps WHERE reason = 'session_rotation'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("clob-crash-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefs = {
        let mut tx = pool.begin().await.unwrap();
        let prefs = settings(&mut tx).await.unwrap();
        sqlx::query("UPDATE clob_capture_watchlist SET removed_at = now() WHERE condition_id IN ($1, $2) AND removed_at IS NULL")
            .bind("0xf17ad24eb4ad57926495b114149c765b9b95bc286eadc91cbbfa901ceb10d0b8")
            .bind("0x7cb57462ddfcf30577f097fcb6a4bfb478f5a0d9b56d2ce1296151f269ee4615")
            .execute(&mut *tx)
            .await
            .unwrap();
        let watch = add_watch(
            &mut tx,
            "0xf17ad24eb4ad57926495b114149c765b9b95bc286eadc91cbbfa901ceb10d0b8",
            "77367448845023382525249480243608609306658725883285195065573683809293972009019",
            Some("23677896678650147625251750117853328843601853501710889530409633595389256242910"),
            Some("Fed December 2026"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        set_settings(&mut tx, true, prefs.warn_bytes, prefs.limit_bytes, prefs.free_floor_bytes).await.unwrap();
        tx.commit().await.unwrap();
        (prefs, watch)
    };
    let bin = env!("CARGO_BIN_EXE_pom-clob-capture");
    let spawn = || {
        std::process::Command::new(bin)
            .env("MIGRATION_DATABASE_URL", &url)
            .env("WORKER_DATABASE_URL", &url)
            .env("APP_DATABASE_URL", &url)
            .env("CONFIRM_LIVE_TRADING", "false")
            .env("CLOB_CAPTURE_DATA_DIR", &dir)
            .env("CLOB_CAPTURE_MOUNT_GUARD", "0")
            .env("CLOB_CAPTURE_SEGMENT_SECS", "3")
            .env("POM_SKIP_STARTUP_MIGRATION", "true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn capture")
    };
    let mut first = spawn();
    let saw_open = wait_until(&pool, "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'capturing'", 1, 25).await;
    let _ = first.kill();
    let _ = first.wait();
    assert!(saw_open, "capture did not open a segment before the kill");
    let complete_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0")
        .fetch_one(&pool)
        .await
        .unwrap();

    let mut second = spawn();
    let recovered = wait_until(
        &pool,
        "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'interrupted'",
        1,
        20,
    )
    .await;
    let fresh_sql = format!(
        "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0 AND {complete_before} < (SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0)"
    );
    let fresh_snapshot = wait_until(&pool, &fresh_sql, 1, 25).await;
    {
        let mut tx = pool.begin().await.unwrap();
        set_settings(&mut tx, false, prefs.0.warn_bytes, prefs.0.limit_bytes, prefs.0.free_floor_bytes).await.unwrap();
        remove_watch(&mut tx, prefs.1).await.unwrap();
        tx.commit().await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let _ = second.kill();
    let _ = second.wait();
    let rotation_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_gaps WHERE reason = 'session_rotation'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let fills_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills").fetch_one(&pool).await.unwrap();
    let orders_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders").fetch_one(&pool).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(recovered, "restart did not mark the killed segment interrupted");
    assert!(fresh_snapshot, "restart did not flush a new snapshot");
    assert_eq!(rotation_before, rotation_after);
    assert_eq!(fills_before, fills_after);
    assert_eq!(orders_before, orders_after);
}

async fn wait_until(pool: &sqlx::PgPool, sql: &str, minimum: i64, seconds: u64) -> bool {
    for _ in 0..seconds {
        let count: i64 = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap_or(0);
        if count >= minimum {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    false
}
