//! Systemd-managed control plane for pom-clob-capture (Docker compose only).

use std::path::PathBuf;

use pommarket::capture_supervisor::{acquire_singleton_lock, run_server, SupervisorConfig};

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    pommarket::init_tracing(
        &std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".into()),
    );
    let cfg = SupervisorConfig::from_env().map_err(anyhow::Error::msg)?;
    let lock_path = std::env::var("CAPTURE_SUPERVISOR_LOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/pom-capture-supervisor.lock"));
    let _lock = acquire_singleton_lock(&lock_path).map_err(anyhow::Error::msg)?;
    if let Err(err) = pommarket::db::migrate(&cfg.database_url).await {
        tracing::warn!(error = %err, "migration skipped or failed; continuing if schema exists");
    }
    run_server(cfg).await.map_err(anyhow::Error::msg)?;
    Ok(())
}