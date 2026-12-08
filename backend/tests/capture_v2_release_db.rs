//! Capture V2 token watch and migration 0071 on disposable Postgres only.
//!
//! Refuses every URL except 127.0.0.1:5542 and database names that start with
//! `pommarket_rc_`. Does not connect to the compose database or production.

use pommarket::clob_capture::{
    add_watch, load_capture_v2_tokens, set_settings, subscription_should_restart, TokenLoad,
};
use pommarket::db::{begin_as, connect, migrate};
use pommarket::ensure_login_roles;
use sqlx::PgPool;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn admin_url() -> String {
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password = std::env::var("DISPOSABLE_PG_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let url = format!("postgres://pommarket:{password}@127.0.0.1:{port}/postgres");
    assert!(url.contains("127.0.0.1:5542"), "{url}");
    url
}

fn db_url(name: &str) -> String {
    assert!(name.starts_with("pommarket_rc_"), "{name}");
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password = std::env::var("DISPOSABLE_PG_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let url = format!("postgres://pommarket:{password}@127.0.0.1:{port}/{name}");
    assert!(url.contains("127.0.0.1:5542/"), "{url}");
    assert!(!url.contains("pommarket_test"), "{url}");
    url
}

fn worker_url(name: &str) -> String {
    assert!(name.starts_with("pommarket_rc_"), "{name}");
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password = std::env::var("DISPOSABLE_WORKER_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into());
    format!("postgres://pommarket_worker:{password}@127.0.0.1:{port}/{name}")
}

async fn recreate(name: &str) {
    let admin = connect(&admin_url()).await.expect("disposable postgres");
    sqlx::query(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{name}' AND pid <> pg_backend_pid()"
    ))
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name}"))
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
        .unwrap();
}

async fn ready(name: &str) -> PgPool {
    migrate(&db_url(name)).await.unwrap();
    let pool = connect(&db_url(name)).await.unwrap();
    ensure_login_roles(&pool, "app_dev_password", "worker_dev_password")
        .await
        .unwrap();
    pool
}

async fn watch(pool: &PgPool, condition: &str, yes: &str, no: &str) {
    let mut tx = begin_as(pool, None, "worker").await.unwrap();
    add_watch(&mut tx, condition, yes, Some(no), None, None, None, None, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

fn tokens(load: TokenLoad) -> Vec<String> {
    match load {
        TokenLoad::Ready(tokens) => tokens,
        TokenLoad::Unavailable(err) => panic!("token load failed: {err}"),
    }
}

#[tokio::test]
async fn capture_v2_tokens_follow_the_watchlist_and_survive_a_database_outage() {
    let name = "pommarket_rc_tokens";
    recreate(name).await;
    let admin = ready(name).await;
    let mut tx = begin_as(&admin, None, "worker").await.unwrap();
    set_settings(&mut tx, true, 1, 1, 1).await.unwrap();
    tx.commit().await.unwrap();
    watch(&admin, "0xaaa", "yes-a", "no-a").await;
    watch(&admin, "0xbbb", "yes-b", "no-b").await;

    let worker = connect(&worker_url(name)).await.unwrap();
    let initial = tokens(load_capture_v2_tokens(&worker).await);
    assert_eq!(initial, vec!["no-a", "no-b", "yes-a", "yes-b"]);

    watch(&admin, "0xccc", "yes-c", "no-c").await;
    let added = tokens(load_capture_v2_tokens(&worker).await);
    assert_eq!(added, vec!["no-a", "no-b", "no-c", "yes-a", "yes-b", "yes-c"]);
    assert!(subscription_should_restart(&initial, &TokenLoad::Ready(added.clone())));

    sqlx::query("UPDATE clob_capture_watchlist SET record_enabled = false WHERE condition_id = '0xbbb'")
        .execute(&admin)
        .await
        .unwrap();
    let removed = tokens(load_capture_v2_tokens(&worker).await);
    assert_eq!(removed, vec!["no-a", "no-c", "yes-a", "yes-c"]);
    assert!(removed.iter().any(|token| token == "yes-a"));
    assert!(removed.iter().all(|token| !token.ends_with("-b")));

    sqlx::query("UPDATE clob_capture_watchlist SET removed_at = now() WHERE condition_id = '0xccc'")
        .execute(&admin)
        .await
        .unwrap();
    let unrelated = tokens(load_capture_v2_tokens(&worker).await);
    assert_eq!(unrelated, vec!["no-a", "yes-a"]);
    // Drop the live session before the container stops. A published Docker port
    // does not reset an existing TCP connection promptly, so reuse of that pool
    // would wait on the kernel, not on the token loader.
    worker.close().await;

    let down = std::process::Command::new("docker")
        .args(["stop", "pom-rc-pg"])
        .status()
        .expect("docker stop");
    assert!(down.success());
    let outage_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy(&worker_url(name))
        .expect("lazy pool");
    let outage = tokio::time::timeout(Duration::from_secs(5), load_capture_v2_tokens(&outage_pool)).await;
    let outage = outage.expect("token load hung while postgres was stopped");
    match outage {
        TokenLoad::Unavailable(_) => {}
        TokenLoad::Ready(tokens) => panic!("a stopped database looked like tokens {tokens:?}"),
    }
    assert!(!subscription_should_restart(
        &unrelated,
        &TokenLoad::Unavailable("down".into())
    ));

    let up = std::process::Command::new("docker")
        .args(["start", "pom-rc-pg"])
        .status()
        .expect("docker start");
    assert!(up.success());
    let mut ready = false;
    for _ in 0..30 {
        if std::process::Command::new("docker")
            .args(["exec", "pom-rc-pg", "pg_isready", "-U", "pommarket"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(ready, "disposable postgres did not accept connections again");
    let recovered = connect(&worker_url(name)).await.unwrap();
    assert_eq!(
        tokens(load_capture_v2_tokens(&recovered).await),
        vec!["no-a", "yes-a"]
    );
}

fn migrations_before_0071() -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let dest = std::env::temp_dir().join(format!(
        "pom-rc-migrations-0070-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    for entry in std::fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with("0071") {
            continue;
        }
        std::fs::copy(entry.path(), dest.join(name)).unwrap();
    }
    dest
}

async fn relation_exists(pool: &PgPool, name: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_schema = 'public' AND table_name = $1)",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn index_exists(pool: &PgPool, name: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE indexname = $1)")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0071_is_additive_and_an_older_migrator_refuses_to_boot() {
    let fresh = "pommarket_rc_fresh";
    recreate(fresh).await;
    let fresh_pool = ready(fresh).await;
    for table in [
        "capture_v2_sessions",
        "capture_v2_tokens",
        "capture_v2_files",
        "capture_v2_gaps",
        "capture_v2_trade_cursors",
        "capture_v2_replay_pins",
        "clob_capture_segments",
    ] {
        assert!(relation_exists(&fresh_pool, table).await, "{table}");
    }
    assert!(index_exists(&fresh_pool, "capture_v2_files_date_shard").await);
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&fresh_pool)
        .await
        .unwrap();
    assert_eq!(version, 71);

    let upgrade = "pommarket_rc_upgrade";
    recreate(upgrade).await;
    let upgrade_pool = connect(&db_url(upgrade)).await.unwrap();
    let old_dir = migrations_before_0071();
    let old = sqlx::migrate::Migrator::new(Path::new(&old_dir)).await.unwrap();
    old.run(&upgrade_pool).await.expect("migrations through 0070");
    let before: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert_eq!(before, 70);
    assert!(!relation_exists(&upgrade_pool, "capture_v2_sessions").await);
    sqlx::query(
        "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, schema_version, path, byte_size)
         VALUES ('0xabc', 'tok-keep', '2026-01-01', 'complete', 'v1', '/data/market_capture/tok-keep.parquet', 42)",
    )
    .execute(&upgrade_pool)
    .await
    .unwrap();

    migrate(&db_url(upgrade)).await.expect("new binary applies 0071");
    assert!(relation_exists(&upgrade_pool, "capture_v2_sessions").await);
    let kept: (i64, String) = sqlx::query_as(
        "SELECT byte_size, path FROM clob_capture_segments WHERE token_id = 'tok-keep'",
    )
    .fetch_one(&upgrade_pool)
    .await
    .unwrap();
    assert_eq!(kept, (42, "/data/market_capture/tok-keep.parquet".into()));
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM capture_v2_sessions")
        .fetch_one(&upgrade_pool)
        .await
        .expect("new binary can read the catalog after 0071");

    let refused = old.run(&upgrade_pool).await.expect_err("old migrator");
    let text = refused.to_string();
    assert!(
        text.contains("71") && text.to_lowercase().contains("missing"),
        "old migrator error was {text}"
    );
    assert!(relation_exists(&upgrade_pool, "clob_capture_segments").await);
    assert!(relation_exists(&upgrade_pool, "capture_v2_sessions").await);
    // SQLx returns before pg_advisory_unlock when the ledger check fails.
    // Closing the pool releases the session lock, which is what process exit does.
    upgrade_pool.close().await;
    let upgrade_pool = connect(&db_url(upgrade)).await.unwrap();

    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 71")
        .execute(&upgrade_pool)
        .await
        .unwrap();
    old.run(&upgrade_pool)
        .await
        .expect("old binary boots after the 0071 ledger row is removed");
    assert!(relation_exists(&upgrade_pool, "capture_v2_sessions").await);
    assert!(relation_exists(&upgrade_pool, "clob_capture_segments").await);
    let still: i64 = sqlx::query_scalar("SELECT byte_size FROM clob_capture_segments WHERE token_id = 'tok-keep'")
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert_eq!(still, 42);

    migrate(&db_url(upgrade))
        .await
        .expect("new binary re-applies 0071 and boots again");
    let restored: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 71")
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert_eq!(restored, 1);
    let _ = std::fs::remove_dir_all(&old_dir);
}
