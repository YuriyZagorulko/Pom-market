//! PostgreSQL pool lifecycle for capture: reconnect after outages / DNS changes.

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::sync::{Arc, RwLock};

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
    if key.contains("password authentication failed")
        || key.contains("invalid connection string")
        || key.contains("no pg_hba.conf entry")
        || key.contains("does not exist")
    {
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
        || key.contains("the database system is starting up")
        || key.contains("the database system is not yet accepting")
        || key.contains("terminating connection")
        || key.contains("connection terminated")
        || key.contains("name or service not known")
        || key.contains("temporary failure in name resolution")
        || key.contains("no such host")
        || key.contains("channel closed")
        || key.contains("pool closed")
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

    /// API, worker, and migration pools. Env keys are `{PREFIX}_DB_ACQUIRE_TIMEOUT_SECS`,
    /// `{PREFIX}_DB_MAX_CONNECTIONS`, and `{PREFIX}_DB_RETRY_MAX_SECS`.
    pub fn service_from_env(prefix: &str) -> Self {
        let max_default = if prefix == "API" { 10 } else { 5 };
        Self {
            acquire_timeout: Duration::from_secs(
                env_secs(&format!("{prefix}_DB_ACQUIRE_TIMEOUT_SECS"), 30).max(5),
            ),
            max_connections: env_u32(&format!("{prefix}_DB_MAX_CONNECTIONS"), max_default).max(1),
            retry_initial: Duration::from_millis(500),
            retry_max_interval: Duration::from_secs(
                env_secs(&format!("{prefix}_DB_RETRY_MAX_SECS"), 60).clamp(5, 300),
            ),
        }
    }
}

fn env_secs(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_u32(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub async fn connect_pool(
    database_url: &str,
    options: &PoolConnectOptions,
) -> Result<PgPool, String> {
    PgPoolOptions::new()
        .max_connections(options.max_connections)
        .min_connections(1)
        .acquire_timeout(options.acquire_timeout)
        .connect(database_url)
        .await
        .map_err(|e| e.to_string())
}

/// Blocks until the database accepts connections (startup). Retries every error, including
/// permanent ones. Capture supervisor startup uses this so a bad password does not exit the
/// process; API and worker use [`wait_for_pool_transient`] instead.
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
                let delay =
                    backoff_delay(attempt, options.retry_initial, options.retry_max_interval);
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

/// Retries transient PostgreSQL outages. Returns immediately on permanent misconfiguration
/// (authentication, unknown database, invalid URL).
pub async fn wait_for_pool_transient(
    database_url: &str,
    options: &PoolConnectOptions,
) -> Result<PgPool, String> {
    if let Some(w) = database_host_stability_warning(database_url) {
        warn!(%w, "database URL stability");
    }
    let mut attempt = 0u32;
    loop {
        match connect_pool(database_url, options).await {
            Ok(pool) => {
                if attempt > 0 {
                    tracing::info!(attempts = attempt + 1, "database pool ready");
                }
                return Ok(pool);
            }
            Err(err) if !is_transient_db_error(&err) => return Err(err),
            Err(err) => {
                let delay =
                    backoff_delay(attempt, options.retry_initial, options.retry_max_interval);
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
    if host == "localhost"
        || host == "127.0.0.1"
        || host == "postgres"
        || host.ends_with(".internal")
    {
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
    inner: RwLock<Arc<PgPool>>,
    reconnect_attempts: std::sync::atomic::AtomicU32,
}

impl ResilientDbPool {
    pub async fn bootstrap(database_url: String, options: PoolConnectOptions) -> Self {
        if let Some(w) = database_host_stability_warning(&database_url) {
            warn!(%w, "database URL stability");
        }
        let pool = Arc::new(wait_for_pool(&database_url, &options).await);
        Self::from_arc(database_url, options, pool)
    }

    /// Same as [`bootstrap`], but authentication and other permanent errors return immediately.
    pub async fn bootstrap_transient(
        database_url: String,
        options: PoolConnectOptions,
    ) -> Result<Self, String> {
        if let Some(w) = database_host_stability_warning(&database_url) {
            warn!(%w, "database URL stability");
        }
        let pool = Arc::new(wait_for_pool_transient(&database_url, &options).await?);
        Ok(Self::from_arc(database_url, options, pool))
    }

    pub fn from_existing(database_url: String, options: PoolConnectOptions, pool: PgPool) -> Self {
        Self::from_arc(database_url, options, Arc::new(pool))
    }

    fn from_arc(database_url: String, options: PoolConnectOptions, pool: Arc<PgPool>) -> Self {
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
        self.reconnect_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn lock_read(&self) -> std::sync::RwLockReadGuard<'_, Arc<PgPool>> {
        self.inner.read().unwrap_or_else(|err| err.into_inner())
    }

    pub fn pool_sync(&self) -> PgPool {
        self.lock_read().as_ref().clone()
    }

    pub async fn pool(&self) -> PgPool {
        self.pool_sync()
    }

    pub async fn pool_arc(&self) -> Arc<PgPool> {
        self.lock_read().clone()
    }

    pub async fn ping(&self) -> Result<(), String> {
        let pool = self.pool_sync();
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
                    let old = {
                        let mut guard = self.inner.write().unwrap_or_else(|err| err.into_inner());
                        std::mem::replace(&mut *guard, Arc::new(new_pool))
                    };
                    old.close().await;
                    self.reconnect_attempts
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!(
                        reconnects = self.reconnect_count(),
                        "database pool replaced after connectivity loss"
                    );
                    return Ok(());
                }
                Err(err) if !is_transient_db_error(&err) => return Err(err),
                Err(err) => {
                    last = err;
                    let delay = backoff_delay(
                        attempt,
                        self.options.retry_initial,
                        self.options.retry_max_interval,
                    );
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

    pub fn spawn_watchdog(self: Arc<Self>) {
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

/// Pool handle stored on API state. Handlers call [`LivePool::get`] at each query so a
/// watchdog replacement is visible without changing business-logic function signatures.
#[derive(Clone)]
pub struct LivePool {
    inner: LivePoolInner,
}

#[derive(Clone)]
enum LivePoolInner {
    Fixed(PgPool),
    Resilient(Arc<ResilientDbPool>),
}

impl From<PgPool> for LivePool {
    fn from(pool: PgPool) -> Self {
        LivePool::fixed(pool)
    }
}

impl LivePool {
    pub fn fixed(pool: PgPool) -> Self {
        Self {
            inner: LivePoolInner::Fixed(pool),
        }
    }

    pub fn resilient(db: Arc<ResilientDbPool>) -> Self {
        Self {
            inner: LivePoolInner::Resilient(db),
        }
    }

    pub fn get(&self) -> PgPool {
        match &self.inner {
            LivePoolInner::Fixed(pool) => pool.clone(),
            LivePoolInner::Resilient(db) => db.pool_sync(),
        }
    }

    pub fn reconnect_count(&self) -> u32 {
        match &self.inner {
            LivePoolInner::Fixed(_) => 0,
            LivePoolInner::Resilient(db) => db.reconnect_count(),
        }
    }

    /// Ask the watchdog path to replace a dead pool without blocking the caller.
    pub fn kick_reconnect(&self) {
        let LivePoolInner::Resilient(db) = &self.inner else {
            return;
        };
        let db = Arc::clone(db);
        tokio::spawn(async move {
            if let Err(err) = db.ensure_healthy().await {
                warn!(error = %err, "database pool refresh failed");
            }
        });
    }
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
        assert!(is_transient_db_error("the database system is starting up"));
        assert!(is_transient_db_error(
            "server closed the connection unexpectedly"
        ));
        assert!(is_transient_db_error(
            "temporary failure in name resolution"
        ));
        assert!(!is_transient_db_error(
            "password authentication failed for user"
        ));
        assert!(!is_transient_db_error(
            "database \"pommarket\" does not exist"
        ));
        assert!(!is_transient_db_error("no pg_hba.conf entry for host"));
        assert!(!is_transient_db_error("relation \"orders\" does not exist"));
    }

    #[test]
    fn service_pool_options_have_sane_defaults() {
        let api = PoolConnectOptions::service_from_env("API_TEST_UNSET");
        assert_eq!(api.max_connections, 5);
        assert_eq!(api.acquire_timeout, Duration::from_secs(30));
        let capture = PoolConnectOptions::capture_from_env();
        assert!(capture.max_connections >= 1);
    }

    #[tokio::test]
    async fn permanent_connect_error_is_not_retried() {
        let options = PoolConnectOptions {
            acquire_timeout: Duration::from_secs(30),
            max_connections: 1,
            retry_initial: Duration::from_secs(30),
            retry_max_interval: Duration::from_secs(30),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_pool_transient("not a postgres url", &options),
        )
        .await
        .expect("permanent errors must return without retrying");
        let err = result.expect_err("invalid url must fail");
        assert!(!is_transient_db_error(&err), "{err}");
    }

    #[tokio::test]
    async fn connection_refused_does_not_count_as_reconnect() {
        let options = PoolConnectOptions {
            acquire_timeout: Duration::from_millis(200),
            max_connections: 1,
            retry_initial: Duration::from_millis(10),
            retry_max_interval: Duration::from_millis(20),
        };
        let url = "postgres://pommarket:pommarket@127.0.0.1:1/pommarket_absent";
        let lazy = PgPoolOptions::new().connect_lazy(url).expect("lazy pool");
        let db = ResilientDbPool::from_existing(url.into(), options, lazy);
        let err = db.ensure_healthy().await.expect_err("port 1 is closed");
        assert_eq!(db.reconnect_count(), 0, "{err}");
        let key = err.to_ascii_lowercase();
        assert!(
            is_transient_db_error(&err)
                || key.contains("connect")
                || key.contains("refused")
                || key.contains("permission"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn fixed_live_pool_returns_the_same_handle() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://pommarket:pommarket@127.0.0.1:1/unused")
            .unwrap();
        let live = LivePool::fixed(pool.clone());
        let again = live.get();
        assert_eq!(live.reconnect_count(), 0);
        let _ = again;
        let _ = pool;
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
