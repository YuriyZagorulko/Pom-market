//! Transient infrastructure retries for the capture supervisor (PostgreSQL, pool acquire).

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;

pub use crate::db_resilience::{
    backoff_delay, connect_pool, is_transient_db_error, ping_database, wait_for_pool,
    PoolConnectOptions, ResilientDbPool,
};

pub fn is_transient_docker_error(err: &str) -> bool {
    let key = err.to_ascii_lowercase();
    key.contains("timeout")
        || key.contains("temporarily")
        || key.contains("connection refused")
        || key.contains("cannot connect")
        || key.contains("i/o timeout")
        || key.contains("error during connect")
}

pub fn supervisor_pool_options(
    cfg: &crate::capture_supervisor::config::SupervisorConfig,
) -> PoolConnectOptions {
    PoolConnectOptions {
        acquire_timeout: cfg.db_acquire_timeout(),
        max_connections: cfg.db_max_connections,
        retry_initial: cfg.db_retry_initial(),
        retry_max_interval: cfg.db_retry_max_interval(),
    }
}

pub async fn connect_supervisor_pool(
    database_url: &str,
    acquire_timeout: Duration,
    max_connections: u32,
) -> Result<PgPool, String> {
    let options = PoolConnectOptions {
        acquire_timeout,
        max_connections,
        retry_initial: Duration::from_millis(500),
        retry_max_interval: Duration::from_secs(60),
    };
    connect_pool(database_url, &options).await
}

/// Blocks until the database accepts connections. Used at supervisor startup.
pub async fn wait_for_supervisor_pool(
    database_url: &str,
    acquire_timeout: Duration,
    max_connections: u32,
    initial_backoff: Duration,
    max_interval: Duration,
) -> PgPool {
    let options = PoolConnectOptions {
        acquire_timeout,
        max_connections,
        retry_initial: initial_backoff,
        retry_max_interval: max_interval,
    };
    wait_for_pool(database_url, &options).await
}

pub async fn bootstrap_supervisor_db(
    cfg: &crate::capture_supervisor::config::SupervisorConfig,
) -> Arc<ResilientDbPool> {
    let options = supervisor_pool_options(cfg);
    Arc::new(ResilientDbPool::bootstrap(cfg.database_url.clone(), options).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_db_errors_are_classified() {
        assert!(is_transient_db_error(
            "pool timed out while waiting for an open connection"
        ));
        assert!(is_transient_db_error("connection refused"));
        assert!(!is_transient_db_error(
            "password authentication failed for user"
        ));
    }

    #[test]
    fn backoff_respects_cap() {
        let max = Duration::from_secs(60);
        let initial = Duration::from_millis(500);
        let d = backoff_delay(20, initial, max);
        assert!(d <= max);
        assert!(d >= Duration::from_millis(500));
    }
}
