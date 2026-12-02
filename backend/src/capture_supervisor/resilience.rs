//! Transient infrastructure retries for the capture supervisor (PostgreSQL, pool acquire).

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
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
}

pub fn is_transient_docker_error(err: &str) -> bool {
    let key = err.to_ascii_lowercase();
    key.contains("timeout")
        || key.contains("temporarily")
        || key.contains("connection refused")
        || key.contains("cannot connect")
        || key.contains("i/o timeout")
        || key.contains("error during connect")
}

pub async fn connect_supervisor_pool(database_url: &str, acquire_timeout: Duration, max_connections: u32) -> Result<PgPool, String> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(acquire_timeout)
        .connect(database_url)
        .await
        .map_err(|e| e.to_string())
}

/// Blocks until the database accepts connections. Used at supervisor startup.
pub async fn wait_for_supervisor_pool(
    database_url: &str,
    acquire_timeout: Duration,
    max_connections: u32,
    initial_backoff: Duration,
    max_interval: Duration,
) -> PgPool {
    let mut attempt = 0u32;
    loop {
        match connect_supervisor_pool(database_url, acquire_timeout, max_connections).await {
            Ok(pool) => {
                if attempt > 0 {
                    tracing::info!(attempts = attempt + 1, "supervisor database pool ready");
                }
                return pool;
            }
            Err(err) => {
                let delay = backoff_delay(attempt, initial_backoff, max_interval);
                attempt += 1;
                if is_transient_db_error(&err) {
                    warn!(
                        attempt,
                        error = %err,
                        wait_secs = delay.as_secs(),
                        "transient database error; retrying supervisor pool connect"
                    );
                } else {
                    warn!(
                        attempt,
                        error = %err,
                        wait_secs = delay.as_secs(),
                        "database connect failed; retrying (check SUPERVISOR_DATABASE_URL / WORKER_DATABASE_URL)"
                    );
                }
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
    fn backoff_respects_cap() {
        let max = Duration::from_secs(60);
        let initial = Duration::from_millis(500);
        let d = backoff_delay(20, initial, max);
        assert!(d <= max);
        assert!(d >= Duration::from_millis(500));
    }
}