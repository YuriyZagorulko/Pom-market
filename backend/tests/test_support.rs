//! Shared guards for PostgreSQL integration tests.
#![allow(dead_code)]

use serde_json::Value;
use sqlx::PgPool;

/// List endpoints return either a bare JSON array (legacy) or `{ items, total, ... }`.
pub fn list_items(body: &Value) -> &[Value] {
    if let Some(arr) = body.as_array() {
        return arr;
    }
    body.get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .expect("expected JSON array or paged object with items[]")
}

/// Refuses URLs that do not clearly target an isolated test database.
fn database_segment(url: &str) -> &str {
    url.rsplit('/')
        .next()
        .unwrap_or(url)
        .split('?')
        .next()
        .unwrap_or(url)
}

pub fn assert_e2e_database_url(url: &str) {
    let db = database_segment(url);
    assert_eq!(
        db, "pommarket_e2e",
        "refusing E2E inject against database {db:?}; expected pommarket_e2e"
    );
}

pub fn assert_primary_database_url(url: &str) {
    let db = database_segment(url);
    assert_eq!(
        db, "pommarket",
        "refusing primary inject against database {db:?}; expected pommarket"
    );
}

pub fn assert_test_database_url(url: &str) {
    let db = database_segment(url);
    assert_eq!(
        db, "pommarket_test",
        "refusing destructive integration test against database {db:?}; expected pommarket_test"
    );
}

pub fn assert_local_test_postgres_host(url: &str) {
    let expected_port = configured_test_postgres_port();
    let authority = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .and_then(|rest| rest.rsplit_once('@').map(|(_, host)| host))
        .and_then(|host| host.split('/').next())
        .unwrap_or("");
    let (host, port) = authority.rsplit_once(':').unwrap_or((authority, ""));
    assert!(
        host == "127.0.0.1" || host == "localhost",
        "refusing non-loopback test database host"
    );
    let actual_port = port
        .parse::<u16>()
        .expect("test database URL must include a numeric port");
    assert_ne!(actual_port, 5432, "refusing the default PostgreSQL service port");
    assert_eq!(
        actual_port, expected_port,
        "test database URL port must match POSTGRES_PORT"
    );
}

fn configured_test_postgres_port() -> u16 {
    let raw = std::env::var("POSTGRES_PORT").unwrap_or_else(|_| "5440".into());
    let port = raw
        .parse::<u16>()
        .expect("POSTGRES_PORT must be a valid TCP port");
    assert!(port > 0, "POSTGRES_PORT must be nonzero");
    assert_ne!(port, 5432, "refusing the default PostgreSQL service port");
    port
}

#[derive(Clone, Debug)]
pub struct LocalTestDatabaseUrls {
    pub migration: String,
    pub app: String,
    pub worker: String,
}

/// Build URLs for **`pommarket_test` on the configured loopback test port** only.
/// The database name is fixed and the default PostgreSQL port is explicitly refused;
/// this helper never falls back to application or production database configuration.
pub fn local_pommarket_test_urls() -> LocalTestDatabaseUrls {
    let port = configured_test_postgres_port().to_string();
    let host = "127.0.0.1";
    let postgres_password =
        std::env::var("POSTGRES_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let app_password =
        std::env::var("APP_DB_PASSWORD").unwrap_or_else(|_| "app_dev_password".into());
    let worker_password =
        std::env::var("WORKER_DB_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into());
    let migration =
        format!("postgres://pommarket:{postgres_password}@{host}:{port}/pommarket_test");
    let app = format!("postgres://pommarket_app:{app_password}@{host}:{port}/pommarket_test");
    let worker =
        format!("postgres://pommarket_worker:{worker_password}@{host}:{port}/pommarket_test");
    for url in [&migration, &app, &worker] {
        assert_test_database_url(url);
        assert_local_test_postgres_host(url);
    }
    LocalTestDatabaseUrls {
        migration,
        app,
        worker,
    }
}

/// Give `pommarket_app` / `pommarket_worker` their login passwords on the test database.
///
/// Migrations create both roles `NOLOGIN`; the services set the passwords at startup. A test
/// that connects as those roles must do the same, or it only passes when another suite
/// happened to run first on the same database.
pub async fn ensure_local_test_login_roles(migration: &PgPool) {
    let app_password =
        std::env::var("APP_DB_PASSWORD").unwrap_or_else(|_| "app_dev_password".into());
    let worker_password =
        std::env::var("WORKER_DB_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into());
    pommarket::ensure_login_roles(migration, &app_password, &worker_password)
        .await
        .expect("set test login role passwords");
}

pub fn assert_all_test_database_urls() {
    let migration = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    let app = std::env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL");
    let worker = std::env::var("WORKER_DATABASE_URL").expect("WORKER_DATABASE_URL");
    for url in [migration.as_str(), app.as_str(), worker.as_str()] {
        assert_test_database_url(url);
    }
}

pub async fn truncate_integration_tables(pool: &PgPool, migration_url: &str) {
    assert_test_database_url(migration_url);
    sqlx::query(
        "TRUNCATE users, source_events, source_event_fragments, system_events RESTART IDENTITY CASCADE",
    )
    .execute(pool)
    .await
    .expect("truncate integration tables");
}

/// Initialize strategy capital rows for integration copy tests (does not auto-fund the main DB in prod).
pub async fn bootstrap_paper_capital_for_account(pool: &PgPool, trading_account_id: uuid::Uuid) {
    pommarket::strategy_accounting::bootstrap_account_strategies(pool, trading_account_id, true)
        .await
        .expect("bootstrap paper capital for test account");
}

pub fn pipeline_runtime() -> (
    pommarket::polymarket::http::PublicClient,
    pommarket::config::Config,
) {
    let cfg = pommarket::config::Config::from_env().expect("config");
    let data = pommarket::polymarket::http::PublicClient::new(
        cfg.data_api_host.clone(),
        cfg.clob_host.clone(),
        cfg.gamma_host.clone(),
    );
    (data, cfg)
}

pub async fn truncate_users(pool: &PgPool, migration_url: &str) {
    assert_test_database_url(migration_url);
    sqlx::query("TRUNCATE users RESTART IDENTITY CASCADE")
        .execute(pool)
        .await
        .expect("truncate users");
}
