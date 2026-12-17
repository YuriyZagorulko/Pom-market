//! Capture V2 token watch, and the unused out-of-chain Capture V2 catalog schema (0071), on disposable Postgres only.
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
use std::process::Command;
use std::time::Duration;

fn admin_url() -> String {
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password =
        std::env::var("DISPOSABLE_PG_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let url = format!("postgres://pommarket:{password}@127.0.0.1:{port}/postgres");
    assert!(url.contains("127.0.0.1:5542"), "{url}");
    url
}

fn db_url(name: &str) -> String {
    assert!(name.starts_with("pommarket_rc_"), "{name}");
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password =
        std::env::var("DISPOSABLE_PG_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let url = format!("postgres://pommarket:{password}@127.0.0.1:{port}/{name}");
    assert!(url.contains("127.0.0.1:5542/"), "{url}");
    assert!(!url.contains("pommarket_test"), "{url}");
    url
}

fn worker_url(name: &str) -> String {
    assert!(name.starts_with("pommarket_rc_"), "{name}");
    let port = std::env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5542".into());
    let password = std::env::var("DISPOSABLE_WORKER_PASSWORD")
        .unwrap_or_else(|_| "worker_dev_password".into());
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
    let app_password =
        std::env::var("DISPOSABLE_APP_PASSWORD").unwrap_or_else(|_| "app_dev_password".into());
    let worker_password = std::env::var("DISPOSABLE_WORKER_PASSWORD")
        .unwrap_or_else(|_| "worker_dev_password".into());
    ensure_login_roles(&pool, &app_password, &worker_password)
        .await
        .unwrap();
    pool
}

async fn watch(pool: &PgPool, condition: &str, yes: &str, no: &str) {
    let mut tx = begin_as(pool, None, "worker").await.unwrap();
    add_watch(
        &mut tx,
        condition,
        yes,
        Some(no),
        None,
        None,
        None,
        None,
        None,
    )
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
    assert_eq!(
        added,
        vec!["no-a", "no-b", "no-c", "yes-a", "yes-b", "yes-c"]
    );
    assert!(subscription_should_restart(
        &initial,
        &TokenLoad::Ready(added.clone())
    ));

    sqlx::query(
        "UPDATE clob_capture_watchlist SET record_enabled = false WHERE condition_id = '0xbbb'",
    )
    .execute(&admin)
    .await
    .unwrap();
    let removed = tokens(load_capture_v2_tokens(&worker).await);
    assert_eq!(removed, vec!["no-a", "no-c", "yes-a", "yes-c"]);
    assert!(removed.iter().any(|token| token == "yes-a"));
    assert!(removed.iter().all(|token| !token.ends_with("-b")));

    sqlx::query(
        "UPDATE clob_capture_watchlist SET removed_at = now() WHERE condition_id = '0xccc'",
    )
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
    let outage =
        tokio::time::timeout(Duration::from_secs(5), load_capture_v2_tokens(&outage_pool)).await;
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
    assert!(
        ready,
        "disposable postgres did not accept connections again"
    );
    let recovered = connect(&worker_url(name)).await.unwrap();
    assert_eq!(
        tokens(load_capture_v2_tokens(&recovered).await),
        vec!["no-a", "yes-a"]
    );
}

const CAPTURE_V2_TABLES: [&str; 6] = [
    "capture_v2_sessions",
    "capture_v2_tokens",
    "capture_v2_files",
    "capture_v2_gaps",
    "capture_v2_trade_cursors",
    "capture_v2_replay_pins",
];

/// An older migrator: every release migration up to and including `max_version`.
fn migrations_through(max_version: i64) -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let dest = std::env::temp_dir().join(format!(
        "pom-rc-migrations-{max_version:04}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    for entry in std::fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let version: i64 = text
            .split('_')
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(i64::MAX);
        if version > max_version {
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

async fn ledger(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn assert_no_capture_v2_catalog(pool: &PgPool) {
    for table in CAPTURE_V2_TABLES {
        assert!(
            !relation_exists(pool, table).await,
            "{table} was created by the release migration"
        );
    }
    assert!(!ledger(pool).await.contains(&71), "0071 is in the ledger");
}

fn release_versions() -> Vec<i64> {
    let mut v: Vec<i64> = pommarket::db::MIGRATOR.iter().map(|m| m.version).collect();
    v.sort_unstable();
    v
}

/// The container `scripts/test-trading-safety-db.sh` starts on port 5542.
const DISPOSABLE_PG_CONTAINER: &str = "pom-rc-pg";

/// `pg_dump` and `pg_restore` run inside the disposable container, so the client always has
/// the server's major version. A newer host client writes settings an older server refuses
/// (`pg_dump` 17 emits `SET transaction_timeout`, which PostgreSQL 16 rejects on restore).
fn pg_dump_database(database: &str, backup: &Path) {
    let file = std::fs::File::create(backup).expect("create disposable backup file");
    let status = Command::new("docker")
        .args(["exec", DISPOSABLE_PG_CONTAINER, "pg_dump"])
        .args([
            "--username=pommarket",
            "--format=custom",
            "--no-owner",
            "--no-acl",
        ])
        .arg(database)
        .stdout(file)
        .status()
        .expect("start disposable pg_dump");
    assert!(status.success(), "disposable pg_dump failed");
}

fn pg_restore_list(backup: &Path) -> String {
    let file = std::fs::File::open(backup).expect("open disposable backup file");
    let output = Command::new("docker")
        .args([
            "exec",
            "-i",
            DISPOSABLE_PG_CONTAINER,
            "pg_restore",
            "--list",
        ])
        .stdin(file)
        .output()
        .expect("list disposable backup archive");
    assert!(output.status.success(), "backup archive is unreadable");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn pg_restore_database(database: &str, backup: &Path) {
    let file = std::fs::File::open(backup).expect("open disposable backup file");
    let status = Command::new("docker")
        .args(["exec", "-i", DISPOSABLE_PG_CONTAINER, "pg_restore"])
        .args([
            "--username=pommarket",
            "--no-owner",
            "--no-acl",
            "--exit-on-error",
        ])
        .arg(format!("--dbname={database}"))
        .stdin(file)
        .status()
        .expect("start disposable pg_restore");
    assert!(status.success(), "disposable pg_restore failed");
}

/// Applies the out-of-chain 0071 schema the way an earlier development database (or an earlier
/// development build) did. Nothing in this release calls this.
async fn apply_out_of_chain_0071(pool: &PgPool) {
    let deferred = sqlx::migrate::Migrator {
        migrations: pommarket::db::UNUSED_CAPTURE_V2_CATALOG_MIGRATOR
            .migrations
            .clone(),
        ignore_missing: true,
        ..sqlx::migrate::Migrator::DEFAULT
    };
    deferred.run(pool).await.expect("out-of-chain 0071");
}

/// The startup migrator on its own pool, closed afterwards: a refused run returns before
/// SQLx releases its advisory lock, and closing the pool releases it (as process exit does).
async fn release_run(name: &str) -> Result<(), String> {
    let pool = connect(&db_url(name)).await.unwrap();
    let result = match pommarket::db::release_migrator(&pool).await {
        Ok(m) => m.run(&pool).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    pool.close().await;
    result
}

#[tokio::test]
async fn the_release_migration_never_creates_the_capture_v2_catalog() {
    // Fresh database: every release migration, no 0071, twice (idempotent).
    let fresh = "pommarket_rc_fresh";
    recreate(fresh).await;
    let fresh_pool = ready(fresh).await;
    migrate(&db_url(fresh))
        .await
        .expect("second migrate is idempotent");
    assert_no_capture_v2_catalog(&fresh_pool).await;
    assert_eq!(ledger(&fresh_pool).await, release_versions());
    assert_eq!(*release_versions().last().unwrap(), 80);
    assert!(relation_exists(&fresh_pool, "clob_capture_segments").await);
    assert!(relation_exists(&fresh_pool, "worker_leases").await);
    pommarket::db::verify_migration_ledger(&fresh_pool)
        .await
        .expect("ledger matches the release binary");

    // Production-shaped upgrade: production runs 3657c2e, whose head is 0068.
    let upgrade = "pommarket_rc_upgrade";
    recreate(upgrade).await;
    let upgrade_pool = connect(&db_url(upgrade)).await.unwrap();
    let prod_dir = migrations_through(68);
    let prod = sqlx::migrate::Migrator::new(Path::new(&prod_dir))
        .await
        .unwrap();
    prod.run(&upgrade_pool)
        .await
        .expect("production chain through 0068");
    assert_eq!(*ledger(&upgrade_pool).await.last().unwrap(), 68);
    sqlx::query(
        "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, schema_version, path, byte_size)
         VALUES ('0xabc', 'tok-keep', '2026-01-01', 'complete', 'v1', '/data/market_capture/tok-keep.parquet', 42)",
    )
    .execute(&upgrade_pool)
    .await
    .unwrap();

    migrate(&db_url(upgrade))
        .await
        .expect("release binary upgrades a production-shaped database");
    let applied = ledger(&upgrade_pool).await;
    assert_eq!(
        applied,
        release_versions(),
        "0069, 0070, 0072-0080 applied; 0071 not"
    );
    assert_no_capture_v2_catalog(&upgrade_pool).await;
    let kept: (i64, String) = sqlx::query_as(
        "SELECT byte_size, path FROM clob_capture_segments WHERE token_id = 'tok-keep'",
    )
    .fetch_one(&upgrade_pool)
    .await
    .unwrap();
    assert_eq!(kept, (42, "/data/market_capture/tok-keep.parquet".into()));
    pommarket::db::verify_migration_ledger(&upgrade_pool)
        .await
        .expect("ledger check");

    // Image-only rollback is refused on a database with newer migrations. Restore the
    // matching pre-release backup into a separate database and verify that its image head
    // still boots and the archived data row survives.
    let previous_dir = migrations_through(75);
    let previous = sqlx::migrate::Migrator::new(Path::new(&previous_dir))
        .await
        .unwrap();
    let refused = previous
        .run(&upgrade_pool)
        .await
        .expect_err("previous image must fail closed on migrations 0076-0080");
    assert!(
        refused.to_string().contains("76")
            || refused.to_string().contains("77")
            || refused.to_string().contains("78")
            || refused.to_string().contains("79")
            || refused.to_string().contains("80"),
        "{refused}"
    );
    upgrade_pool.close().await;
    let upgrade_after_refusal = connect(&db_url(upgrade)).await.unwrap();
    assert_eq!(ledger(&upgrade_after_refusal).await, applied);
    let unchanged: i64 = sqlx::query_scalar(
        "SELECT byte_size FROM clob_capture_segments WHERE token_id = 'tok-keep'",
    )
    .fetch_one(&upgrade_after_refusal)
    .await
    .unwrap();
    assert_eq!(
        unchanged, 42,
        "previous-image refusal changed database state"
    );
    upgrade_after_refusal.close().await;

    let backup_source = "pommarket_rc_backup_source";
    let restored_name = "pommarket_rc_backup_restored";
    recreate(backup_source).await;
    let backup_pool = connect(&db_url(backup_source)).await.unwrap();
    prod.run(&backup_pool)
        .await
        .expect("prepare previous-release backup schema");
    previous
        .run(&backup_pool)
        .await
        .expect("apply previous image migrations through 0075");
    sqlx::query(
        "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, schema_version, path, byte_size)
         VALUES ('0xbackup', 'tok-backup', '2026-01-02', 'complete', 'v1', '/data/market_capture/tok-backup.parquet', 84)",
    )
    .execute(&backup_pool)
    .await
    .unwrap();

    let backup_dir = std::env::temp_dir().join(format!(
        "pom-rc-matched-backup-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&backup_dir).unwrap();
    let backup = backup_dir.join("pommarket_rc_backup.dump");
    pg_dump_database(backup_source, &backup);
    assert!(pg_restore_list(&backup).contains("clob_capture_segments"));

    recreate(restored_name).await;
    pg_restore_database(restored_name, &backup);
    let restored = connect(&db_url(restored_name)).await.unwrap();
    previous
        .run(&restored)
        .await
        .expect("the matched previous image starts on its restored database");
    assert_eq!(ledger(&restored).await, ledger(&backup_pool).await);
    let restored_row: (i64, String) = sqlx::query_as(
        "SELECT byte_size, path FROM clob_capture_segments WHERE token_id = 'tok-backup'",
    )
    .fetch_one(&restored)
    .await
    .unwrap();
    assert_eq!(
        restored_row,
        (84, "/data/market_capture/tok-backup.parquet".into())
    );

    let _ = std::fs::remove_dir_all(&backup_dir);
    let _ = std::fs::remove_dir_all(&prod_dir);
    let _ = std::fs::remove_dir_all(&previous_dir);
}

#[tokio::test]
async fn a_database_that_already_applied_0071_keeps_booting_and_validating_it() {
    // Development and test databases applied 0071 before it left the chain.
    let name = "pommarket_rc_applied_0071";
    recreate(name).await;
    let pool = connect(&db_url(name)).await.unwrap();
    let through_70 = migrations_through(70);
    sqlx::migrate::Migrator::new(Path::new(&through_70))
        .await
        .unwrap()
        .run(&pool)
        .await
        .expect("chain through 0070");
    apply_out_of_chain_0071(&pool).await;
    for table in CAPTURE_V2_TABLES {
        assert!(relation_exists(&pool, table).await, "{table}");
    }

    // The release binary boots, applies 0072 after 0071, and checksum-checks 0071.
    migrate(&db_url(name))
        .await
        .expect("release binary boots on a database with 0071");
    let mut expected = release_versions();
    expected.push(71);
    expected.sort_unstable();
    assert_eq!(ledger(&pool).await, expected);
    pommarket::db::verify_migration_ledger(&pool)
        .await
        .expect("0071 matches its out-of-chain file");
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM capture_v2_sessions")
        .fetch_one(&pool)
        .await
        .expect("catalog untouched");

    // A changed 0071 file (checksum mismatch) still stops the binary.
    sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00'::bytea WHERE version = 71")
        .execute(&pool)
        .await
        .unwrap();
    let mismatch = release_run(name)
        .await
        .expect_err("checksum mismatch must refuse");
    assert!(mismatch.contains("71"), "{mismatch}");
    assert!(pommarket::db::verify_migration_ledger(&pool).await.is_err());
    pool.close().await;
    let pool = connect(&db_url(name)).await.unwrap();
    let checksum = pommarket::db::UNUSED_CAPTURE_V2_CATALOG_MIGRATOR
        .iter()
        .next()
        .unwrap()
        .checksum
        .to_vec();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = 71")
        .bind(checksum)
        .execute(&pool)
        .await
        .unwrap();

    // Any other unknown ledger version still refuses to boot (safeguard unchanged).
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (999, 'from a newer image', true, '\\x00'::bytea, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let missing = release_run(name)
        .await
        .expect_err("unknown version must refuse");
    assert!(missing.contains("999"), "{missing}");
    pool.close().await;
    let pool = connect(&db_url(name)).await.unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 999")
        .execute(&pool)
        .await
        .unwrap();
    migrate(&db_url(name)).await.expect("boots again");

    // An older binary without 0071 still refuses, as before.
    pool.close().await;
    let pool = connect(&db_url(name)).await.unwrap();
    let old = sqlx::migrate::Migrator::new(Path::new(&through_70))
        .await
        .unwrap();
    let refused = old.run(&pool).await.expect_err("old migrator");
    assert!(
        refused.to_string().contains("71") || refused.to_string().contains("72"),
        "{refused}"
    );
    let _ = std::fs::remove_dir_all(&through_70);
}
