//! Single trading-worker lease.
//!
//! Only one worker instance may run the trading loops (copy trading, GDSM paper
//! ticks, HARD CLOSE). A new instance waits until the current holder releases
//! the lease (graceful stop) or lets it expire (crash). Trading transactions
//! re-check the lease inside the transaction (`ensure_held`), so an instance that
//! lost its lease cannot commit another trading change, even mid-tick.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use serde::Serialize;
use sqlx::PgPool;

/// The lease every trading loop shares.
pub const TRADING_LEASE: &str = "trading";
pub const DEFAULT_TTL_SECS: i64 = 30;
pub const HEARTBEAT_SECS: u64 = 10;

#[derive(Clone, Debug, Serialize)]
pub struct WorkerIdentity {
    pub instance_id: String,
    pub version: String,
    pub hostname: String,
}

impl WorkerIdentity {
    pub fn generate(version: &str) -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            version: version.to_string(),
            hostname: std::env::var("HOSTNAME").unwrap_or_default(),
        }
    }
}

static IDENTITY: OnceLock<WorkerIdentity> = OnceLock::new();
static HELD: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Register this process as a lease-holding worker. Only the worker binary calls this;
/// tests and the API never do, so `ensure_held` is a no-op for them.
pub fn install(identity: WorkerIdentity) -> &'static WorkerIdentity {
    let _ = IDENTITY.set(identity);
    let _ = HELD.set(Arc::new(AtomicBool::new(false)));
    IDENTITY.get().expect("identity installed")
}

pub fn identity() -> Option<&'static WorkerIdentity> {
    IDENTITY.get()
}

/// Whether this process currently holds the trading lease (false before acquisition).
pub fn held() -> bool {
    HELD.get().is_some_and(|h| h.load(Ordering::SeqCst))
}

fn set_held(value: bool) {
    if let Some(flag) = HELD.get() {
        flag.store(value, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct LeaseHolder {
    pub instance_id: String,
    pub version: String,
    pub hostname: Option<String>,
    pub heartbeat_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub released_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub async fn current_holder(pool: &PgPool, name: &str) -> Result<Option<LeaseHolder>, sqlx::Error> {
    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    )> = sqlx::query_as(
        "SELECT instance_id, version, hostname, heartbeat_at, expires_at, released_at
         FROM worker_leases WHERE lease_name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(instance_id, version, hostname, heartbeat_at, expires_at, released_at)| LeaseHolder {
            instance_id,
            version,
            hostname,
            heartbeat_at,
            expires_at,
            released_at,
        },
    ))
}

async fn record_event(
    pool: &PgPool,
    name: &str,
    who: &WorkerIdentity,
    event: &str,
    detail: serde_json::Value,
) {
    let _ = sqlx::query(
        "INSERT INTO worker_lease_events (lease_name, instance_id, version, event, detail)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(name)
    .bind(&who.instance_id)
    .bind(&who.version)
    .bind(event)
    .bind(detail)
    .execute(pool)
    .await;
}

/// Take the lease if it is free, expired, released, or already ours. Returns true when held.
pub async fn try_acquire(
    pool: &PgPool,
    who: &WorkerIdentity,
    name: &str,
    ttl_secs: i64,
) -> Result<bool, sqlx::Error> {
    let got: Option<String> = sqlx::query_scalar(
        "INSERT INTO worker_leases (lease_name, instance_id, version, hostname, acquired_at, heartbeat_at, expires_at)
         VALUES ($1, $2, $3, $4, now(), now(), now() + make_interval(secs => $5::double precision))
         ON CONFLICT (lease_name) DO UPDATE SET
            instance_id = EXCLUDED.instance_id,
            version = EXCLUDED.version,
            hostname = EXCLUDED.hostname,
            acquired_at = CASE WHEN worker_leases.instance_id = EXCLUDED.instance_id
                               AND worker_leases.released_at IS NULL
                          THEN worker_leases.acquired_at ELSE now() END,
            heartbeat_at = now(),
            expires_at = EXCLUDED.expires_at,
            released_at = NULL
         WHERE (worker_leases.instance_id = EXCLUDED.instance_id AND worker_leases.released_at IS NULL)
            OR worker_leases.expires_at < now()
            OR worker_leases.released_at IS NOT NULL
         RETURNING instance_id",
    )
    .bind(name)
    .bind(&who.instance_id)
    .bind(&who.version)
    .bind(&who.hostname)
    .bind(ttl_secs as f64)
    .fetch_optional(pool)
    .await?;
    let acquired = got.as_deref() == Some(who.instance_id.as_str());
    Ok(acquired)
}

/// Extend our lease. False when another instance holds it (we lost it).
pub async fn renew(
    pool: &PgPool,
    who: &WorkerIdentity,
    name: &str,
    ttl_secs: i64,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE worker_leases
         SET heartbeat_at = now(), expires_at = now() + make_interval(secs => $3::double precision)
         WHERE lease_name = $1 AND instance_id = $2 AND released_at IS NULL AND expires_at >= now()",
    )
    .bind(name)
    .bind(&who.instance_id)
    .bind(ttl_secs as f64)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Release our lease (graceful shutdown). Another instance may take it immediately.
pub async fn release(pool: &PgPool, who: &WorkerIdentity, name: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE worker_leases SET released_at = now(), expires_at = now()
         WHERE lease_name = $1 AND instance_id = $2 AND released_at IS NULL",
    )
    .bind(name)
    .bind(&who.instance_id)
    .execute(pool)
    .await?;
    let released = done.rows_affected() == 1;
    if released {
        record_event(pool, name, who, "released", serde_json::json!({})).await;
    }
    set_held(false);
    Ok(released)
}

/// Fencing check inside a trading transaction. A no-op unless this process installed a
/// worker identity. Fails when the lease is not ours or has expired.
pub async fn ensure_held(tx: &mut crate::db::Tx<'_>) -> Result<(), String> {
    let Some(who) = identity() else {
        return Ok(());
    };
    // FOR SHARE holds the lease row until this trading transaction ends: a takeover
    // (`try_acquire` updates the row) waits for it to commit, and a takeover that already
    // committed is seen here (the row is re-checked on its latest version), so two workers
    // never commit trading changes under one lease. `clock_timestamp()`, not `now()`
    // (the transaction start), so a long transaction cannot pass on a lease that has
    // since expired.
    let ok: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM worker_leases
         WHERE lease_name = $1 AND instance_id = $2
           AND released_at IS NULL AND expires_at > clock_timestamp()
         FOR SHARE",
    )
    .bind(TRADING_LEASE)
    .bind(&who.instance_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if ok.is_some() {
        Ok(())
    } else {
        set_held(false);
        Err("worker does not hold the trading lease: refusing to change trading state".into())
    }
}

/// Block until the trading lease is ours, logging who holds it meanwhile.
pub async fn acquire_blocking(pool: &PgPool, who: &WorkerIdentity) {
    let mut refused_logged = false;
    loop {
        match try_acquire(pool, who, TRADING_LEASE, DEFAULT_TTL_SECS).await {
            Ok(true) => {
                set_held(true);
                record_event(
                    pool,
                    TRADING_LEASE,
                    who,
                    "acquired",
                    serde_json::json!({ "hostname": who.hostname }),
                )
                .await;
                tracing::info!(
                    instance = %who.instance_id,
                    version = %who.version,
                    "worker trading lease acquired"
                );
                return;
            }
            Ok(false) => {
                if !refused_logged {
                    let holder = current_holder(pool, TRADING_LEASE).await.ok().flatten();
                    tracing::warn!(
                        holder = ?holder.as_ref().map(|h| (&h.instance_id, &h.version, h.expires_at)),
                        "another worker holds the trading lease; trading loops wait"
                    );
                    record_event(
                        pool,
                        TRADING_LEASE,
                        who,
                        "refused",
                        serde_json::json!({
                            "holder": holder.as_ref().map(|h| h.instance_id.clone()),
                            "holder_version": holder.as_ref().map(|h| h.version.clone()),
                        }),
                    )
                    .await;
                    refused_logged = true;
                }
            }
            Err(err) => {
                tracing::warn!(error = %crate::security::redact(&err.to_string()), "worker lease acquire failed");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(HEARTBEAT_SECS / 2)).await;
    }
}

/// Renew the lease forever. On loss, trading stops (`held()` false) and the loop tries to
/// re-acquire, which succeeds only once the other holder is gone.
pub async fn heartbeat_loop(pool: PgPool, who: &'static WorkerIdentity) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(HEARTBEAT_SECS)).await;
        match renew(&pool, who, TRADING_LEASE, DEFAULT_TTL_SECS).await {
            Ok(true) => set_held(true),
            Ok(false) => {
                if held() {
                    tracing::error!(instance = %who.instance_id, "worker trading lease lost; trading paused");
                    record_event(&pool, TRADING_LEASE, who, "lost", serde_json::json!({})).await;
                }
                set_held(false);
                if let Ok(true) = try_acquire(&pool, who, TRADING_LEASE, DEFAULT_TTL_SECS).await {
                    set_held(true);
                    record_event(
                        &pool,
                        TRADING_LEASE,
                        who,
                        "acquired",
                        serde_json::json!({ "reacquired": true }),
                    )
                    .await;
                }
            }
            Err(err) => {
                tracing::warn!(error = %crate::security::redact(&err.to_string()), "worker lease renew failed");
            }
        }
    }
}

pub async fn record_startup_reconciliation(
    pool: &PgPool,
    who: &WorkerIdentity,
    detail: serde_json::Value,
) {
    record_event(pool, TRADING_LEASE, who, "startup_reconciled", detail).await;
}
