//! Watchlist-scoped historical retention (admin catalog). pommarket_test + temp Parquet only.
//!
//! Does not use dev `pommarket` or host capture volumes (`market_capture`, `pommarket-capture`).

mod test_support;

use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use pommarket::clob_capture::market_data_store::{
    run_watchlist_capture_retention, WatchlistRetentionExecutePolicy,
};
use pommarket::clob_capture::{add_watch, set_settings, set_watch_retention, settings};
use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_data::retention::run_all_watchlist_retention;
use test_support::assert_test_database_url;
use uuid::Uuid;

const DAY_MS: i64 = 86_400_000;

fn assert_local_test_db(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

fn refuse_real_capture_storage(root: &Path) {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let s = canon.to_string_lossy().to_lowercase();
    for needle in [
        "market_capture",
        "pommarket-capture",
        "capture-data-dev",
        "/mnt/pommarket",
    ] {
        assert!(
            !s.contains(needle),
            "refusing path that looks like live capture storage: {s}"
        );
    }
}

fn isolated_root() -> PathBuf {
    std::env::remove_var("CLOB_CAPTURE_DATA_DIR");
    std::env::remove_var("HISTORICAL_WATCHLIST_RETENTION_APPLY");
    let stamp = Uuid::new_v4();
    let root = std::env::temp_dir().join(format!("pom-watchlist-retain-{stamp}"));
    fs::create_dir_all(&root).unwrap();
    refuse_real_capture_storage(&root);
    root
}

async fn boot_pool() -> (sqlx::PgPool, String) {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local_test_db(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let v57: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 57 AND success")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        v57, 1,
        "0057 must be present on pommarket_test only (not dev pommarket)"
    );
    (pool, url)
}

async fn seed_watch(pool: &sqlx::PgPool, condition: &str) -> Uuid {
    let mut tx = begin_as(pool, None, "worker").await.unwrap();
    let prefs = settings(&mut tx).await.unwrap();
    set_settings(
        &mut tx,
        prefs.enabled,
        prefs.warn_bytes,
        prefs.limit_bytes,
        0,
    )
    .await
    .unwrap();
    let id = add_watch(
        &mut tx,
        condition,
        &format!("{condition}-yes"),
        None,
        Some("Retention test"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

fn write_blob(path: &Path, nbytes: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, vec![0u8; nbytes]).unwrap();
}

async fn insert_complete_segment(
    pool: &sqlx::PgPool,
    condition: &str,
    path: &Path,
    start_ms: i64,
    end_ms: i64,
    byte_size: i64,
    status: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, data_start_ms, data_end_ms,
         row_count, byte_size, schema_version, path)
         VALUES ($1, 'yes', CURRENT_DATE, $2, $3, $4, 1, $5, 'clob-capture-1', $6) RETURNING id",
    )
    .bind(condition)
    .bind(status)
    .bind(start_ms)
    .bind(end_ms)
    .bind(byte_size)
    .bind(path.display().to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn set_policy(
    pool: &sqlx::PgPool,
    watch_id: Uuid,
    max_bytes: Option<i64>,
    days: Option<i32>,
    enabled: bool,
) {
    let mut tx = begin_as(pool, None, "worker").await.unwrap();
    set_watch_retention(&mut tx, watch_id, max_bytes, days, enabled)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn policy(
    watch_id: Uuid,
    condition: &str,
    max_bytes: Option<i64>,
    days: Option<i32>,
) -> WatchlistRetentionExecutePolicy {
    WatchlistRetentionExecutePolicy {
        watchlist_id: watch_id,
        condition_id: condition.to_string(),
        retention_enabled: true,
        retention_days: days,
        max_storage_bytes: max_bytes,
    }
}

async fn sum_segment_bytes(pool: &sqlx::PgPool, condition: &str) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(SUM(byte_size),0)::bigint FROM clob_capture_segments WHERE condition_id = $1")
        .bind(condition)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn cleanup(pool: &sqlx::PgPool, condition: &str, root: &Path) {
    sqlx::query("DELETE FROM clob_capture_retention_runs WHERE condition_id = $1")
        .bind(condition)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM market_data_segment_state WHERE segment_id IN (SELECT id FROM clob_capture_segments WHERE condition_id = $1)")
        .bind(condition)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM clob_capture_segments WHERE condition_id = $1")
        .bind(condition)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM clob_capture_watchlist WHERE condition_id = $1")
        .bind(condition)
        .execute(pool)
        .await
        .ok();
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_dry_run_leaves_files_and_db_rows() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-dry-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let p1 = root.join("a.parquet");
    let p2 = root.join("b.parquet");
    write_blob(&p1, 80);
    write_blob(&p2, 80);
    let now = Utc::now().timestamp_millis();
    insert_complete_segment(
        &pool,
        &condition,
        &p1,
        now - 3_000,
        now - 2_000,
        80,
        "complete",
    )
    .await;
    insert_complete_segment(
        &pool,
        &condition,
        &p2,
        now - 1_000,
        now - 500,
        80,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, Some(80), None, true).await;

    let outcome = run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(80), None),
        true,
    )
    .await
    .unwrap();
    assert_eq!(outcome["dry_run"], true);
    assert!(outcome["segments_deleted"].as_i64().unwrap() >= 1);
    assert!(p1.exists());
    assert!(p2.exists());
    assert_eq!(sum_segment_bytes(&pool, &condition).await, 160);
    let runs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_retention_runs WHERE condition_id = $1",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        runs, 0,
        "direct dry-run call does not write retention journal"
    );
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_dry_run_journal_via_orchestrator() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-journal-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let path = root.join("one.parquet");
    write_blob(&path, 50);
    let now = Utc::now().timestamp_millis();
    insert_complete_segment(
        &pool,
        &condition,
        &path,
        now - 1_000,
        now - 500,
        50,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, Some(10), None, true).await;

    std::env::remove_var("HISTORICAL_WATCHLIST_RETENTION_APPLY");
    let summary = run_all_watchlist_retention(&pool, &root).await.unwrap();
    assert_eq!(summary["dry_run"], true);
    assert!(path.exists());
    let run: (bool, String) = sqlx::query_as(
        "SELECT dry_run, result FROM clob_capture_retention_runs WHERE condition_id = $1 ORDER BY ran_at DESC LIMIT 1",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(run.0);
    assert_eq!(run.1, "planned");
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_capturing_never_deleted_under_storage_cap() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-cap-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let old = root.join("old.parquet");
    let live = root.join("live.parquet");
    write_blob(&old, 100);
    write_blob(&live, 200);
    let now = Utc::now().timestamp_millis();
    insert_complete_segment(
        &pool,
        &condition,
        &old,
        now - 5_000,
        now - 4_000,
        100,
        "complete",
    )
    .await;
    insert_complete_segment(&pool, &condition, &live, now - 1_000, now, 200, "capturing").await;
    set_policy(&pool, watch_id, Some(50), None, true).await;

    let outcome = run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(50), None),
        false,
    )
    .await
    .unwrap();
    assert!(outcome.get("error").is_none());
    assert!(live.exists(), "capturing parquet must remain");
    assert!(
        !old.exists(),
        "oldest complete should be removed to approach cap"
    );
    let live_bytes: i64 =
        sqlx::query_scalar("SELECT byte_size FROM clob_capture_segments WHERE condition_id = $1 AND status = 'capturing'")
            .bind(&condition)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(live_bytes, 200);
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_storage_cap_deletes_oldest_complete_first() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-order-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let a = root.join("a.parquet");
    let b = root.join("b.parquet");
    let c = root.join("c.parquet");
    for (p, n) in [(&a, 40), (&b, 40), (&c, 40)] {
        write_blob(p, n);
    }
    let now = Utc::now().timestamp_millis();
    let id_a = insert_complete_segment(
        &pool,
        &condition,
        &a,
        now - 3_000,
        now - 2_500,
        40,
        "complete",
    )
    .await;
    let _id_b = insert_complete_segment(
        &pool,
        &condition,
        &b,
        now - 2_000,
        now - 1_500,
        40,
        "complete",
    )
    .await;
    let _id_c = insert_complete_segment(
        &pool,
        &condition,
        &c,
        now - 1_000,
        now - 500,
        40,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, Some(50), None, true).await;

    run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(50), None),
        false,
    )
    .await
    .unwrap();
    assert!(!a.exists());
    assert!(!b.exists());
    assert!(c.exists());
    let path_a: Option<String> =
        sqlx::query_scalar("SELECT path FROM clob_capture_segments WHERE id = $1")
            .bind(id_a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(path_a.is_none());
    let state: String =
        sqlx::query_scalar("SELECT state FROM market_data_segment_state WHERE segment_id = $1")
            .bind(id_a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "deleted");
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_age_retention_deletes_only_old_segments() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-age-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let old_p = root.join("old.parquet");
    let new_p = root.join("new.parquet");
    write_blob(&old_p, 30);
    write_blob(&new_p, 30);
    let now = Utc::now().timestamp_millis();
    insert_complete_segment(
        &pool,
        &condition,
        &old_p,
        now - 30 * DAY_MS,
        now - 29 * DAY_MS,
        30,
        "complete",
    )
    .await;
    insert_complete_segment(
        &pool,
        &condition,
        &new_p,
        now - DAY_MS,
        now - 1,
        30,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, None, Some(7), true).await;

    run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, None, Some(7)),
        false,
    )
    .await
    .unwrap();
    assert!(!old_p.exists());
    assert!(new_p.exists());
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_combined_age_and_storage_no_duplicate_deletes() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-combo-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let paths: Vec<PathBuf> = (0..3)
        .map(|i| {
            let p = root.join(format!("s{i}.parquet"));
            write_blob(&p, 50);
            p
        })
        .collect();
    let now = Utc::now().timestamp_millis();
    let spans = [
        (now - 40 * DAY_MS, now - 39 * DAY_MS),
        (now - 2_000, now - 1_500),
        (now - 1_000, now - 500),
    ];
    let mut ids = Vec::new();
    for ((s, e), p) in spans.into_iter().zip(paths.iter()) {
        ids.push(insert_complete_segment(&pool, &condition, p, s, e, 50, "complete").await);
    }
    set_policy(&pool, watch_id, Some(80), Some(7), true).await;

    let plan = run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(80), Some(7)),
        true,
    )
    .await
    .unwrap();
    let planned: Vec<Uuid> = plan["planned_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok()))
        .collect();
    assert_eq!(
        planned.len(),
        planned
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    );
    assert!(planned.contains(&ids[0]));
    run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(80), Some(7)),
        false,
    )
    .await
    .unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_segments WHERE condition_id = $1 AND COALESCE(byte_size,0) > 0",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 1);
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_apply_is_idempotent_when_files_already_gone() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let condition = format!("0xwl-idem-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let path = root.join("once.parquet");
    write_blob(&path, 64);
    let now = Utc::now().timestamp_millis();
    let seg = insert_complete_segment(
        &pool,
        &condition,
        &path,
        now - 1_000,
        now - 500,
        64,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, Some(1), None, true).await;
    let pol = policy(watch_id, &condition, Some(1), None);

    run_watchlist_capture_retention(&pool, &root, &pol, false)
        .await
        .unwrap();
    assert!(!path.exists());
    let bytes_after = sum_segment_bytes(&pool, &condition).await;

    run_watchlist_capture_retention(&pool, &root, &pol, false)
        .await
        .unwrap();
    let bytes_again = sum_segment_bytes(&pool, &condition).await;
    assert_eq!(bytes_after, bytes_again);
    let state_ct: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM market_data_segment_state WHERE segment_id = $1 AND state = 'deleted'",
    )
    .bind(seg)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state_ct, 1);
    cleanup(&pool, &condition, &root).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn watchlist_skips_paths_outside_root_without_db_corruption() {
    let (pool, _) = boot_pool().await;
    let root = isolated_root();
    let outside = std::env::temp_dir().join(format!("pom-outside-{}", Uuid::new_v4()));
    fs::create_dir_all(&outside).unwrap();
    let outside_file = outside.join("evil.parquet");
    write_blob(&outside_file, 99);
    let condition = format!("0xwl-outside-{}", Uuid::new_v4());
    let watch_id = seed_watch(&pool, &condition).await;
    let now = Utc::now().timestamp_millis();
    insert_complete_segment(
        &pool,
        &condition,
        &outside_file,
        now - 1_000,
        now - 500,
        99,
        "complete",
    )
    .await;
    set_policy(&pool, watch_id, Some(1), None, true).await;

    let outcome = run_watchlist_capture_retention(
        &pool,
        &root,
        &policy(watch_id, &condition, Some(1), None),
        false,
    )
    .await
    .unwrap();
    assert!(outcome.get("error").is_none());
    assert!(
        outside_file.exists(),
        "must not delete paths outside isolated root"
    );
    assert_eq!(sum_segment_bytes(&pool, &condition).await, 99);
    let _ = fs::remove_dir_all(&outside);
    cleanup(&pool, &condition, &root).await;
}
