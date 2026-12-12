//! Separate public CLOB capture process. It does not trade and does not run inside pom-api or pom-worker.
//!
//! Capture V2 is the only recorder. It writes the V2 store under `<capture dir>/v2` on the
//! mounted HDD and stays idle until an administrator enables capture. The V1 Parquet
//! recorder, its probe, the V1 archive collectors (`rtds`, `data-api`, `polygon`) and the V1
//! segment jobs (`retain`, `rollup`) are retired; those subcommands now fail instead of
//! touching a V1 tree. V2 retention is `CAPTURE_V2_MAX_BYTES` inside the V2 store.

use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use pommarket::clob_capture::{
    health, load_capture_v2_tokens, subscription_should_restart, write_health, Health, TokenLoad,
};
use pommarket::db::{begin_as, migrate};
use pommarket::db_resilience::{is_transient_anyhow, PoolConnectOptions, ResilientDbPool};
use serde_json::json;
use std::sync::Arc;

/// Subcommands of the retired V1 recorder. They are refused so an old compose file or
/// script cannot start a V1 writer.
const RETIRED_V1_COMMANDS: &[&str] = &["probe", "rtds", "data-api", "polygon", "retain", "rollup"];

async fn with_worker_pool<T, F, Fut>(db: &Arc<ResilientDbPool>, mut f: F) -> anyhow::Result<T>
where
    F: FnMut(sqlx::PgPool) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut last = anyhow::anyhow!("database unavailable");
    for _ in 0..4u32 {
        let pool = db.pool().await;
        match f(pool).await {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_anyhow(&err) => {
                last = err;
                db.force_reconnect().await.map_err(anyhow::Error::msg)?;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(command) if RETIRED_V1_COMMANDS.contains(&command) => {
            anyhow::bail!(
                "`pom-clob-capture {command}` belonged to the retired V1 recorder; Capture V2 is the only recorder"
            );
        }
        Some(other) => anyhow::bail!("unknown pom-clob-capture subcommand `{other}`"),
        None => {}
    }
    // HDD mount guard first: a missing marker fails here and no V2 directory is created.
    let cache = pommarket::clob_capture::resolve_capture_dir(None).map_err(anyhow::Error::msg)?;
    // Production prerequisite: an explicit storage budget, or recording does not start.
    let guard = std::env::var("CLOB_CAPTURE_MOUNT_GUARD").ok().as_deref() == Some("1");
    let budget = std::env::var("CAPTURE_V2_MAX_BYTES").ok();
    pommarket::clob_capture::capture_v2_storage_budget(guard, budget.as_deref())
        .map_err(anyhow::Error::msg)?;
    let cfg = pommarket::config::Config::from_env()?;
    pommarket::init_tracing(&cfg.log_format);
    run_capture_v2(cache, cfg).await
}

async fn run_capture_v2(
    cache: PathBuf,
    cfg: pommarket::config::Config,
) -> anyhow::Result<()> {
    let explicit: Vec<String> = std::env::var("CAPTURE_V2_TOKENS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect();
    let db = if explicit.is_empty() {
        if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
            migrate(&cfg.migration_database_url).await?;
        }
        let db = Arc::new(
            ResilientDbPool::bootstrap(
                cfg.worker_database_url.clone(),
                PoolConnectOptions::capture_from_env(),
            )
            .await,
        );
        db.clone().spawn_watchdog();
        Some(db)
    } else {
        tracing::info!(
            tokens = explicit.len(),
            "capture v2 using CAPTURE_V2_TOKENS"
        );
        None
    };
    let url = std::env::var("CAPTURE_V2_WS_URL").unwrap_or_else(|_| {
        "wss://ws-subscriptions-clob.polymarket.com/ws/market".into()
    });
    let halt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let halt_signal = Arc::clone(&halt);
    tokio::spawn(async move {
        let mut terminate = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        let mut interrupt = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        halt_signal.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    loop {
        if halt.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::info!("capture v2 stopped");
            return Ok(());
        }
        let mut tokens = match &db {
            Some(db) => match load_v2_tokens(db).await {
                TokenLoad::Ready(tokens) => tokens,
                TokenLoad::Unavailable(err) => {
                    tracing::warn!(error = %err, "capture v2 token load failed; retrying");
                    let _ = write_v2_health(db, "degraded", 0, &err).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            None => explicit.clone(),
        };
        tokens.sort();
        tokens.dedup();
        if tokens.is_empty() {
            tracing::info!("capture v2 idle: no tokens");
            if let Some(db) = &db {
                let _ = write_v2_health(db, "stopped", 0, "no tokens").await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if let Some(db) = &db {
            let _ = write_v2_health(db, "connected", tokens.len() as i32, "capture v2").await;
        }
        tracing::info!(tokens = tokens.len(), "capture v2 session starting");
        let session_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watch_stop = Arc::clone(&session_stop);
        let halt_watch = Arc::clone(&halt);
        let db_watch = db.clone();
        let expected = tokens.clone();
        let watch = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if halt_watch.load(std::sync::atomic::Ordering::Relaxed) {
                    watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                if let Some(db) = &db_watch {
                    let load = load_v2_tokens(db).await;
                    if subscription_should_restart(&expected, &load) {
                        let next = match &load {
                            TokenLoad::Ready(next) => next.len(),
                            TokenLoad::Unavailable(_) => expected.len(),
                        };
                        tracing::info!(
                            previous = expected.len(),
                            next,
                            "capture v2 token set changed; restarting the session"
                        );
                        watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                    if let TokenLoad::Unavailable(err) = &load {
                        tracing::warn!(
                            error = %err,
                            "capture v2 kept the current subscription during a database outage"
                        );
                    }
                }
            }
        });
        let capture = cache.clone();
        let socket_url = url.clone();
        let session_tokens = tokens.clone();
        let stop = Arc::clone(&session_stop);
        let joined = tokio::task::spawn_blocking(move || {
            capture_v2::service::run_socket(&capture, &socket_url, &session_tokens, stop)
        })
        .await
        .map_err(|err| anyhow::anyhow!(err.to_string()))?;
        watch.abort();
        if let Err(err) = joined {
            tracing::error!(error = %err, "capture v2 session failed");
            if let Some(db) = &db {
                let _ = write_v2_health(db, "degraded", tokens.len() as i32, &err).await;
            }
            if halt.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(anyhow::anyhow!(err));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if halt.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(db) = &db {
                let _ = write_v2_health(db, "stopped", tokens.len() as i32, "stopped").await;
            }
            tracing::info!("capture v2 stopped");
            return Ok(());
        }
        tracing::warn!("capture v2 session ended; starting another session");
    }
}

async fn load_v2_tokens(db: &Arc<ResilientDbPool>) -> TokenLoad {
    match with_worker_pool(db, |pool| async move {
        Ok(load_capture_v2_tokens(&pool).await)
    })
    .await
    {
        Ok(load) => load,
        Err(err) => TokenLoad::Unavailable(err.to_string()),
    }
}

async fn write_v2_health(
    db: &Arc<ResilientDbPool>,
    status: &str,
    tokens: i32,
    detail: &str,
) -> anyhow::Result<()> {
    let status = status.to_string();
    let detail = detail.to_string();
    with_worker_pool(db, |pool| {
        let status = status.clone();
        let detail = detail.clone();
        async move {
            let mut tx = begin_as(&pool, None, "worker").await?;
            let mut row = health(&mut tx).await.unwrap_or_else(|_| idle_health());
            row.connection_status = status;
            row.subscribed_tokens = tokens;
            row.last_heartbeat_at = Some(Utc::now());
            row.detail = Some(detail);
            row.degraded = row.connection_status == "degraded";
            let _ = write_health(&mut tx, &row).await;
            tx.commit().await?;
            Ok(())
        }
    })
    .await
}

fn idle_health() -> Health {
    Health {
        connection_status: "stopped".into(),
        last_heartbeat_at: None,
        last_event_at: None,
        subscribed_markets: 0,
        subscribed_tokens: 0,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: json!([]),
        detail: None,
    }
}
