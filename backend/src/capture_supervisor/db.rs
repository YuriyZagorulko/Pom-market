//! Supervisor database access (worker connection, no RLS session user).

use serde_json::Value;
use sqlx::PgPool;

use crate::clob_capture::{
    record_supervisor_reconcile, record_supervisor_restart, supervisor_state, SupervisorState,
};

pub async fn load_state(pool: &PgPool) -> Result<SupervisorState, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let state = supervisor_state(&mut tx).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(state)
}

pub async fn note_reconcile(
    pool: &PgPool,
    error: Option<&str>,
    stage: Option<&str>,
) -> Result<SupervisorState, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let state = record_supervisor_reconcile(&mut tx, error, stage).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(state)
}

/// Records a supervisor restart of a stuck recorder (0075). Worker role + app.role=worker.
pub async fn note_restart(pool: &PgPool) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let touched = record_supervisor_restart(&mut tx).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(touched)
}

/// Logs and continues — reconcile metadata must not stop capture/supervisor loops.
pub async fn note_reconcile_or_warn(pool: &PgPool, error: Option<&str>, stage: Option<&str>) {
    if let Err(err) = note_reconcile(pool, error, stage).await {
        tracing::warn!(
            stage = stage.unwrap_or("reconcile"),
            error = %err,
            "supervisor reconcile metadata update failed"
        );
    }
}

pub async fn insert_recording_event_pool(
    pool: &PgPool,
    event_type: &str,
    outcome: &str,
    summary: Option<&str>,
    detail: Value,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO capture_recording_events (event_type, outcome, summary, detail) VALUES ($1, $2, $3, $4)",
    )
    .bind(event_type)
    .bind(outcome)
    .bind(summary)
    .bind(detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CaptureHealthSnapshot {
    pub connection_status: String,
    pub last_heartbeat_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_event_at: Option<chrono::DateTime<chrono::Utc>>,
    pub subscribed_markets: i32,
    pub subscribed_tokens: i32,
    pub events_today: i64,
    pub parquet_bytes: i64,
    pub degraded: bool,
    pub disk_warning: bool,
    pub detail: Option<serde_json::Value>,
}

pub async fn load_capture_health(pool: &PgPool) -> Result<CaptureHealthSnapshot, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let row = sqlx::query_as::<_, (
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<chrono::DateTime<chrono::Utc>>,
        i32,
        i32,
        i64,
        i64,
        bool,
        bool,
        Option<String>,
    )>(
        "SELECT connection_status, last_heartbeat_at, last_event_at, subscribed_markets, subscribed_tokens, events_today, parquet_bytes, degraded, disk_warning, detail FROM clob_capture_health WHERE id = 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((
        connection_status,
        last_heartbeat_at,
        last_event_at,
        subscribed_markets,
        subscribed_tokens,
        events_today,
        parquet_bytes,
        degraded,
        disk_warning,
        detail_text,
    )) = row
    else {
        return Err("capture health row missing".into());
    };
    let detail = detail_text.and_then(|text| serde_json::from_str(&text).ok());
    Ok(CaptureHealthSnapshot {
        connection_status,
        last_heartbeat_at,
        last_event_at,
        subscribed_markets,
        subscribed_tokens,
        events_today,
        parquet_bytes,
        degraded,
        disk_warning,
        detail,
    })
}

pub async fn insert_recovery_audit(
    pool: &PgPool,
    action: &str,
    detail: Value,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SELECT set_config('app.role', 'worker', true)")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO historical_data_audit (actor_id, action, detail) VALUES (NULL, $1, $2)",
    )
    .bind(action)
    .bind(detail)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}
