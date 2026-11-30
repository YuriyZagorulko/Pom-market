//! Systemd-managed control plane for pom-clob-capture (Docker compose only).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use pommarket::capture_supervisor::{run_server, SupervisorConfig};

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    pommarket::init_tracing(
        &std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".into()),
    );
    let cfg = SupervisorConfig::from_env().map_err(anyhow::Error::msg)?;
    let _lock = singleton_lock()?;
    if let Err(err) = pommarket::db::migrate(&cfg.database_url).await {
        tracing::warn!(error = %err, "migration skipped or failed; continuing if schema exists");
    }
    run_server(cfg).await.map_err(anyhow::Error::msg)?;
    Ok(())
}

struct SingletonLock {
    path: PathBuf,
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn singleton_lock() -> anyhow::Result<SingletonLock> {
    let path = std::env::var("CAPTURE_SUPERVISOR_LOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/pom-capture-supervisor.lock"));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|_| anyhow::anyhow!("another capture supervisor instance is running (lock {})", path.display()))?;
    writeln!(file, "{}", std::process::id())?;
    Ok(SingletonLock { path })
}