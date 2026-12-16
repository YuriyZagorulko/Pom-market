//! Dedicated GDSM historical replay worker (isolated from pom-api and pom-worker).

use std::sync::Arc;

use pommarket::config::Config;
use pommarket::db::{
    connect_with_retry, embedded_migration_head_version, migrate_with_retry,
    verify_migration_ledger,
};
use pommarket::db_resilience::{PoolConnectOptions, ResilientDbPool};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().any(|arg| arg == "--health-check") {
        return run_health_check().await;
    }

    let cfg = Config::from_env()?;
    pommarket::init_tracing(&cfg.log_format);
    let migration_options = PoolConnectOptions::service_from_env("MIGRATION");
    if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
        migrate_with_retry(&cfg.migration_database_url, &migration_options).await?;
    }
    let migration = connect_with_retry(&cfg.migration_database_url, &migration_options).await?;
    verify_migration_ledger(&migration).await.map_err(|e| {
        anyhow::anyhow!(
            "migration ledger incompatible with replay worker (head v{}): {e}",
            embedded_migration_head_version()
        )
    })?;
    let worker_password = std::env::var("WORKER_DB_PASSWORD")
        .map_err(|_| anyhow::anyhow!("missing WORKER_DB_PASSWORD"))?;
    let app_password =
        std::env::var("APP_DB_PASSWORD").map_err(|_| anyhow::anyhow!("missing APP_DB_PASSWORD"))?;
    pommarket::ensure_login_roles(&migration, &app_password, &worker_password).await?;
    drop(migration);

    let pool_opts = PoolConnectOptions::service_from_env("REPLAY_WORKER");
    let db = Arc::new(
        ResilientDbPool::bootstrap_transient(cfg.worker_database_url.clone(), pool_opts)
            .await
            .map_err(anyhow::Error::msg)?,
    );
    db.clone().spawn_watchdog();
    let pool = db.pool().await;
    pommarket::historical_replay::run_replay_worker_loop(pool)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

async fn run_health_check() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;
    let pool_opts = PoolConnectOptions::service_from_env("REPLAY_WORKER");
    let pool = connect_with_retry(&cfg.worker_database_url, &pool_opts).await?;
    sqlx::query("SELECT 1")
        .execute(&pool)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}
