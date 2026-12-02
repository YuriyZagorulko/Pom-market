//! PostgreSQL pool lifecycle for capture: reconnect after outages / DNS changes.

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tokio::sync::RwLock;
use tracing::warn;

/// Backoff with jitter, capped at `max_interval`.
pub fn backoff_delay(attempt: u32, initial: Duration, max_interval: Duration) -> Duration {
    let exp = attempt.min(12);
    let base_ms = initial.as_millis() as u64;
    let raw = base_ms.saturating_mul(2u64.saturating_pow(exp));
    let cap = max_interval.as_millis() as u64;
    let capped = raw.min(cap);
    let jitter = if capped == 0 {
        0
    } else {
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(0)
            % (capped / 4 + 1))
    };
    Duration::from_millis(capped.saturating_add(jitter).min(cap))
}

/// True when retrying is reasonable (not a permanent misconfiguration we can detect locally).
pub fn is_transient_db_error(err: &str) -> bool {
    let key = err.to_ascii_lowercase();
    if key.contains("password authentication failed") || key.contains("invalid connection string") {
        return false;
    }
    key.contains("timed out")
        || key.contains("timeout")
        || key.contains("pool timed out")
        || key.contains("connection refused")
        || key.contains("connection reset")
        || key.contains("broken pipe")
        || key.contains("no route to host")
        || key.contains("network unreachable")
        || key.contains("could not connect")
        || key.contains("server closed the connection")
        || key.contains("too many connections")
        || key.contains("connection is closed")
        || key.contains("tls")
        || key.contains("shutting down")
        || key.contains("unresolved host")
        || key.contains("error communicating with database")
        || key.contains("connection lost")
}

pub fn is_transient_anyhow(err: &anyhow::Error) -> bool {
    is_transient_db_error(&err.to_string())
}

#[derive(Clone, Debug)]
pub struct PoolConnectOptions {
    pub acquire_timeout: Duration,
    pub max_connections: u32,
    pub retry_initial: Duration,
    pub retry_max_interval: Duration,
}

impl PoolConnectOptions {
    pub fn capture_from_env() -> Self {
        Self {
            acquire_timeout: Duration::from_secs(
                std::env::var("CLOB_CAPTURE_DB_ACQUIRE_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(30)
                    .max(5),
            ),
            max_connections: std::env::var("CLOB_CAPTURE_DB_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5),
            retry_initial: Duration::from_millis(500),
            retry_max_interval: Duration::from_secs(
                std::env::var("CLOB_CAPTURE_DB_RETRY_MAX_SECS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(60)
                    .clamp(5, 300),
            ),
        }
    }
}

pub async fn connect_pool(database_url: &str, options: &PoolConnectOptions) -> Result<PgPool, String> {
    PgPoolOptions::new()
        .max_connections(options.max_connections)
        .min_connections(1)
        .acquire_timeout(options.acquire_timeout)
        .connect(database_url)
        .await
        .map_err(|e| e.to_string())
}

/// Blocks until the database accepts connections (startup).
pub async fn wait_for_pool(database_url: &str, options: &PoolConnectOptions) -> PgPool {
    let mut attempt = 0u32;
    loop {
        match connect_pool(database_url, options).await {
            Ok(pool) => {
                if attempt > 0 {
                    tracing::info!(attempts = attempt + 1, "database pool ready");
                }
                return pool;
            }
            Err(err) => {
                let delay = backoff_delay(attempt, options.retry_initial, options.retry_max_interval);
                attempt += 1;
                warn!(
                    attempt,
                    error = %err,
                    wait_secs = delay.as_secs(),
                    "database connect failed; retrying"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

pub async fn ping_database(pool: &PgPool) -> Result<(), String> {
    sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Returns host part of a postgres URL, lowercased, without credentials.
pub fn database_host(url: &str) -> Option<String> {
    let after_at = url.rsplit('@').next()?;
    let host_port = after_at.split('/').next()?;
    let host = host_port.split(':').next()?;
    Some(host.to_ascii_lowercase())
}

/// Warn when the URL embeds a raw IPv4 (often a stale Docker container IP).
pub fn database_host_stability_warning(url: &str) -> Option<String> {
    let host = database_host(url)?;
    if host == "localhost" || host == "127.0.0.1" || host == "postgres" || host.ends_with(".internal") {
        return None;
    }
    if looks_like_ipv4(&host) {
        return Some(format!(
            "database host `{host}` looks like a container IP; use stable DNS `postgres` (in Docker network) or loopback publish `127.0.0.1`, not a changing IP"
        ));
    }
    None
}

fn looks_like_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

/// Thread-safe pool replaced wholesale on failure so new TCP connections re-resolve DNS.
pub struct ResilientDbPool {
    database_url: String,
    options: PoolConnectOptions,
    inner: RwLock<std::sync::Arc<PgPool>>,
    reconnect_attempts: std::sync::atomic::AtomicU32,
}

impl ResilientDbPool {
    pub async fn bootstrap(database_url: String, options: PoolConnectOptions) -> Self {
        if let Some(w) = database_host_stability_warning(&database_url) {
            warn!(%w, "capture database URL stability");
        }
        let pool = std::sync::Arc::new(wait_for_pool(&database_url, &options).await);
        Self {
            database_url,
            options,
            inner: RwLock::new(pool),
            reconnect_attempts: std::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn options(&self) -> &PoolConnectOptions {
        &self.options
    }

    pub fn database_url(&self) -> &str {
        &self.database_url
    }

    pub fn reconnect_count(&self) -> u32 {
        self.reconnect_attempts.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn pool(&self) -> PgPool {
        self.inner.read().await.as_ref().clone()
    }

    pub async fn pool_arc(&self) -> std::sync::Arc<PgPool> {
        self.inner.read().await.clone()
    }

    pub async fn ping(&self) -> Result<(), String> {
        let pool = self.inner.read().await;
        ping_database(&pool).await
    }

    /// Ping; on failure try a single pool refresh (non-blocking for HTTP handlers).
    pub async fn ensure_healthy(&self) -> Result<(), String> {
        if self.ping().await.is_ok() {
            return Ok(());
        }
        self.replace_pool_with_retries(1).await
    }

    /// Replace pool until success (watchdog / worker tx retry).
    pub async fn force_reconnect(&self) -> Result<(), String> {
        self.replace_pool_with_retries(u32::MAX).await
    }

    async fn replace_pool_with_retries(&self, max_attempts: u32) -> Result<(), String> {
        let mut attempt = 0u32;
        let mut last = String::new();
        while attempt < max_attempts {
            match connect_pool(&self.database_url, &self.options).await {
                Ok(new_pool) => {
                    let mut guard = self.inner.write().await;
                    let old = std::mem::replace(&mut *guard, std::sync::Arc::new(new_pool));
                    drop(guard);
                    old.close().await;
                    self.reconnect_attempts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(
                        reconnects = self.reconnect_count(),
                        "database pool replaced after connectivity loss"
                    );
                    return Ok(());
                }
                Err(err) => {
                    last = err;
                    let delay = backoff_delay(attempt, self.options.retry_initial, self.options.retry_max_interval);
                    attempt += 1;
                    if attempt >= max_attempts {
                        break;
                    }
                    warn!(
                        attempt,
                        error = %last,
                        wait_secs = delay.as_secs(),
                        "database pool reconnect failed; retrying"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
        Err(if last.is_empty() {
            "database pool reconnect exhausted".into()
        } else {
            last
        })
    }

    pub fn spawn_watchdog(self: std::sync::Arc<Self>) {
        tokio::spawn(async move {
            let period = Duration::from_secs(5);
            loop {
                tokio::time::sleep(period).await;
                if self.ping().await.is_err() {
                    let _ = self.force_reconnect().await;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_db_errors_are_classified() {
        assert!(is_transient_db_error("pool timed out while waiting for an open connection"));
        assert!(is_transient_db_error("connection refused"));
        assert!(!is_transient_db_error("password authentication failed for user"));
    }

    #[test]
    fn ipv4_host_triggers_warning() {
        let w = database_host_stability_warning("postgres://u:p@172.18.0.4:5432/db");
        assert!(w.is_some());
    }

    #[test]
    fn postgres_hostname_is_stable() {
        assert!(database_host_stability_warning("postgres://u:p@postgres:5432/db").is_none());
    }
}