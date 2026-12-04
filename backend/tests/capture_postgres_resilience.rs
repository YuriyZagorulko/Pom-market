//! Database pool recycle after connectivity loss (local Postgres).

use std::sync::Arc;
use std::time::Duration;

use pommarket::capture_supervisor::resilience::{connect_supervisor_pool, ping_database};
use pommarket::db::{connect, migrate};
use pommarket::db_resilience::{
    database_host_stability_warning, PoolConnectOptions, ResilientDbPool,
};
use test_support::assert_test_database_url;

mod test_support;

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn resilient_pool_reconnects_after_close() {
    let url = std::env::var("WORKER_DATABASE_URL").unwrap();
    assert_test_database_url(&url);
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let options = PoolConnectOptions {
        acquire_timeout: Duration::from_secs(10),
        max_connections: 3,
        retry_initial: Duration::from_millis(50),
        retry_max_interval: Duration::from_secs(2),
    };
    let db = Arc::new(ResilientDbPool::bootstrap(url.clone(), options).await);
    ping_database(&db.pool().await).await.unwrap();
    let stale = db.pool().await;
    stale.close().await;
    db.force_reconnect().await.unwrap();
    ping_database(&db.pool().await).await.unwrap();
    assert!(db.reconnect_count() >= 1);
}

#[tokio::test]
async fn worker_url_without_ipv4_literal_is_preferred() {
    let url = std::env::var("WORKER_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://pommarket_worker:x@postgres:5432/pommarket".into());
    assert!(database_host_stability_warning(&url).is_none() || url.contains("127.0.0.1"));
}

#[test]
fn container_ipv4_in_url_warns() {
    assert!(database_host_stability_warning("postgres://u:p@10.0.0.12:5432/db").is_some());
}

#[tokio::test]
async fn begin_worker_tx_survives_closed_pool() {
    let url = std::env::var("WORKER_DATABASE_URL").ok().filter(|u| {
        assert_test_database_url(u);
        true
    });
    let Some(url) = url else {
        eprintln!("skip: WORKER_DATABASE_URL unset");
        return;
    };
    migrate(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let options = PoolConnectOptions {
        acquire_timeout: Duration::from_secs(10),
        max_connections: 3,
        retry_initial: Duration::from_millis(50),
        retry_max_interval: Duration::from_secs(2),
    };
    let db = Arc::new(ResilientDbPool::bootstrap(url, options).await);
    db.pool().await.close().await;
    db.force_reconnect().await.unwrap();
    pommarket::capture_supervisor::resilience::ping_database(&db.pool().await)
        .await
        .unwrap();
    assert!(db.reconnect_count() >= 1);
}
