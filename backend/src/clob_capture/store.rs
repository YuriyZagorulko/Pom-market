//! Capture manifests. Events stay in Parquet. These queries do not write live or paper rows.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::logic::{merge_targets, DesiredToken};

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Settings {
    pub enabled: bool,
    pub warn_bytes: i64,
    pub limit_bytes: i64,
    pub free_floor_bytes: i64,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct SupervisorState {
    pub enabled: bool,
    pub supervisor_desired: String,
    pub supervisor_version: i64,
    pub supervisor_operation: String,
    pub supervisor_last_error: Option<String>,
    pub supervisor_last_error_stage: Option<String>,
    pub supervisor_last_reconcile_at: Option<DateTime<Utc>>,
    pub supervisor_last_restart_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Health {
    pub connection_status: String,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub last_event_at: Option<DateTime<Utc>>,
    pub subscribed_markets: i32,
    pub subscribed_tokens: i32,
    pub events_today: i64,
    pub parquet_bytes: i64,
    pub gap_count: i64,
    pub degraded: bool,
    pub disk_warning: bool,
    pub token_sync: Value,
    pub detail: Option<String>,
}

impl Health {
    /// The row a reader sees when the capture reset deleted it and the recorder has not
    /// written its next mirror yet. It must look like a stopped recorder, never like an
    /// API/DB failure.
    pub fn stopped() -> Self {
        Self {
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
            token_sync: serde_json::json!([]),
            detail: Some("capture health row is absent".into()),
        }
    }
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct WatchRow {
    pub id: Uuid,
    pub condition_id: String,
    pub yes_token_id: String,
    pub no_token_id: Option<String>,
    pub question: Option<String>,
    pub market_slug: Option<String>,
    pub event_slug: Option<String>,
    pub gamma_event_id: Option<String>,
    pub gamma_event_title: Option<String>,
    pub end_ts_ms: Option<i64>,
    pub category: Option<String>,
    pub icon_url: Option<String>,
    pub record_enabled: bool,
    pub max_storage_bytes: Option<i64>,
    pub retention_days: Option<i32>,
    pub retention_enabled: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct SegmentRow {
    pub id: Uuid,
    pub condition_id: String,
    pub token_id: String,
    pub status: String,
    pub row_count: i64,
    pub snapshot_count: i64,
    pub delta_count: i64,
    pub trade_count: i64,
    pub gap_count: i64,
    pub byte_size: i64,
    pub checksum: Option<String>,
    pub schema_version: String,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct GapRow {
    pub id: Uuid,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub reason: String,
    pub detail: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

type Tx<'a> = Transaction<'a, Postgres>;

pub async fn settings(tx: &mut Tx<'_>) -> Result<Settings, String> {
    sqlx::query_as("SELECT enabled, warn_bytes, limit_bytes, free_floor_bytes FROM clob_capture_settings WHERE id = 1")
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn supervisor_state(tx: &mut Tx<'_>) -> Result<SupervisorState, String> {
    sqlx::query_as(
        "SELECT enabled, supervisor_desired, supervisor_version, supervisor_operation,
                supervisor_last_error, supervisor_last_error_stage, supervisor_last_reconcile_at,
                supervisor_last_restart_at
         FROM clob_capture_settings WHERE id = 1",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

const SUPERVISOR_OP_STALE_SECS: i64 = 300;
const SUPERVISOR_ADVISORY_LOCK: i64 = 894_221_001;

async fn try_supervisor_op_lock(tx: &mut Tx<'_>) -> Result<(), String> {
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(SUPERVISOR_ADVISORY_LOCK)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    if !locked {
        return Err("operation_in_progress".into());
    }
    Ok(())
}

async fn clear_stale_supervisor_operation(tx: &mut Tx<'_>) -> Result<(), String> {
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_operation = 'idle', updated_at = now()
         WHERE id = 1 AND supervisor_operation <> 'idle'
           AND (now() - updated_at) > make_interval(secs => $1)",
    )
    .bind(SUPERVISOR_OP_STALE_SECS)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Returns `(supervisor_version, settings, desired_state_changed)`.
pub async fn request_recording_start(tx: &mut Tx<'_>) -> Result<(i64, Settings, bool), String> {
    try_supervisor_op_lock(tx).await?;
    clear_stale_supervisor_operation(tx).await?;
    let current = supervisor_state(tx).await?;
    if current.supervisor_operation != "idle" {
        return Err("operation_in_progress".into());
    }
    if current.supervisor_desired == "running" {
        let prefs = settings(tx).await?;
        return Ok((current.supervisor_version, prefs, false));
    }
    let row: (i64, i64, i64, i64, bool) = sqlx::query_as(
        "UPDATE clob_capture_settings SET
            supervisor_desired = 'running',
            enabled = true,
            supervisor_version = supervisor_version + 1,
            supervisor_operation = 'starting',
            supervisor_last_error = NULL,
            supervisor_last_error_stage = NULL,
            updated_at = now()
         WHERE id = 1
         RETURNING supervisor_version, warn_bytes, limit_bytes, free_floor_bytes, enabled",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let prefs = Settings {
        enabled: row.4,
        warn_bytes: row.1,
        limit_bytes: row.2,
        free_floor_bytes: row.3,
    };
    Ok((row.0, prefs, true))
}

pub async fn request_recording_stop(tx: &mut Tx<'_>) -> Result<i64, String> {
    try_supervisor_op_lock(tx).await?;
    clear_stale_supervisor_operation(tx).await?;
    let current = supervisor_state(tx).await?;
    if current.supervisor_operation != "idle" {
        return Err("operation_in_progress".into());
    }
    if current.supervisor_desired == "stopped" {
        return Ok(current.supervisor_version);
    }
    let version: i64 = sqlx::query_scalar(
        "UPDATE clob_capture_settings SET
            supervisor_desired = 'stopped',
            enabled = false,
            supervisor_version = supervisor_version + 1,
            supervisor_operation = 'stopping',
            supervisor_last_error = NULL,
            supervisor_last_error_stage = NULL,
            updated_at = now()
         WHERE id = 1
         RETURNING supervisor_version",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(version)
}

pub async fn finish_supervisor_operation(
    tx: &mut Tx<'_>,
    error: Option<&str>,
    stage: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE clob_capture_settings SET
            supervisor_operation = 'idle',
            supervisor_last_error = COALESCE($1, supervisor_last_error),
            supervisor_last_error_stage = COALESCE($2, supervisor_last_error_stage),
            updated_at = now()
         WHERE id = 1",
    )
    .bind(error)
    .bind(stage)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn record_supervisor_reconcile(
    tx: &mut Tx<'_>,
    error: Option<&str>,
    stage: Option<&str>,
) -> Result<SupervisorState, String> {
    sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
        "SELECT capture_supervisor_note_reconcile($1, $2)",
    )
    .bind(error)
    .bind(stage)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    supervisor_state(tx).await
}

/// Records a supervisor restart of a stuck recorder (0075). Returns the new timestamp.
pub async fn record_supervisor_restart(
    tx: &mut Tx<'_>,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
        "SELECT capture_supervisor_note_restart()",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

pub async fn set_settings(
    tx: &mut Tx<'_>,
    enabled: bool,
    warn_bytes: i64,
    limit_bytes: i64,
    free_floor_bytes: i64,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE clob_capture_settings SET enabled = $1, warn_bytes = $2, limit_bytes = $3, free_floor_bytes = $4, updated_at = now() WHERE id = 1",
    )
    .bind(enabled)
    .bind(warn_bytes)
    .bind(limit_bytes)
    .bind(free_floor_bytes)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn health(tx: &mut Tx<'_>) -> Result<Health, String> {
    let row: Option<Health> = sqlx::query_as(
        "SELECT connection_status, last_heartbeat_at, last_event_at, subscribed_markets, subscribed_tokens, events_today, parquet_bytes, gap_count, degraded, disk_warning, token_sync, detail FROM clob_capture_health WHERE id = 1",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    // A reset may delete the row before the recorder's next session writes it. That is not
    // a transport/API failure: report a stopped recorder until the UPSERT recreates it.
    Ok(row.unwrap_or_else(Health::stopped))
}

pub async fn write_health(tx: &mut Tx<'_>, row: &Health) -> Result<(), String> {
    // UPSERT: the recorder must be able to create id=1 after a full capture reset (the row
    // was deleted) and still update the single row on every subsequent mirror. Migration
    // 0074 adds the worker INSERT grant/policy; the PK keeps the row unique.
    sqlx::query(
        "INSERT INTO clob_capture_health (id, connection_status, last_heartbeat_at, last_event_at, subscribed_markets, subscribed_tokens, events_today, parquet_bytes, gap_count, degraded, disk_warning, token_sync, detail, updated_at)
         VALUES (1, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now())
         ON CONFLICT (id) DO UPDATE SET
            connection_status = EXCLUDED.connection_status,
            last_heartbeat_at = EXCLUDED.last_heartbeat_at,
            last_event_at = EXCLUDED.last_event_at,
            subscribed_markets = EXCLUDED.subscribed_markets,
            subscribed_tokens = EXCLUDED.subscribed_tokens,
            events_today = EXCLUDED.events_today,
            parquet_bytes = EXCLUDED.parquet_bytes,
            gap_count = EXCLUDED.gap_count,
            degraded = EXCLUDED.degraded,
            disk_warning = EXCLUDED.disk_warning,
            token_sync = EXCLUDED.token_sync,
            detail = EXCLUDED.detail,
            updated_at = now()",
    )
    .bind(&row.connection_status)
    .bind(row.last_heartbeat_at)
    .bind(row.last_event_at)
    .bind(row.subscribed_markets)
    .bind(row.subscribed_tokens)
    .bind(row.events_today)
    .bind(row.parquet_bytes)
    .bind(row.gap_count)
    .bind(row.degraded)
    .bind(row.disk_warning)
    .bind(&row.token_sync)
    .bind(&row.detail)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

#[derive(Clone, Debug)]
pub struct WatchOutcome {
    pub index: i32,
    pub name: String,
    pub token_id: String,
}

pub async fn add_watch(
    tx: &mut Tx<'_>,
    condition_id: &str,
    yes_token_id: &str,
    no_token_id: Option<&str>,
    question: Option<&str>,
    market_slug: Option<&str>,
    event_slug: Option<&str>,
    end_ts_ms: Option<i64>,
    category: Option<&str>,
) -> Result<Uuid, String> {
    if !condition_id.starts_with("0x") || yes_token_id.is_empty() {
        return Err("condition and yes token are required".into());
    }
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NULL",
    )
    .bind(condition_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if existing.is_some() {
        return Err("market is already in the catalog".into());
    }
    sqlx::query_scalar(
        "INSERT INTO clob_capture_watchlist (condition_id, yes_token_id, no_token_id, question, market_slug, event_slug, end_ts_ms, category, record_enabled)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true) RETURNING id",
    )
    .bind(condition_id)
    .bind(yes_token_id)
    .bind(no_token_id)
    .bind(question)
    .bind(market_slug)
    .bind(event_slug)
    .bind(end_ts_ms)
    .bind(category)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

/// Insert or update watchlist metadata. Returns `(id, created)` where `created` is true for a new row.
pub async fn upsert_watch(
    tx: &mut Tx<'_>,
    condition_id: &str,
    yes_token_id: &str,
    no_token_id: Option<&str>,
    question: Option<&str>,
    market_slug: Option<&str>,
    event_slug: Option<&str>,
    gamma_event_id: Option<&str>,
    gamma_event_title: Option<&str>,
    end_ts_ms: Option<i64>,
    category: Option<&str>,
    icon_url: Option<&str>,
) -> Result<(Uuid, bool), String> {
    if !condition_id.starts_with("0x") || yes_token_id.is_empty() {
        return Err("condition and yes token are required".into());
    }
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NULL",
    )
    .bind(condition_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if let Some(id) = existing {
        sqlx::query(
            "UPDATE clob_capture_watchlist SET
                yes_token_id = $2,
                no_token_id = $3,
                question = COALESCE($4, question),
                market_slug = COALESCE($5, market_slug),
                event_slug = COALESCE($6, event_slug),
                gamma_event_id = COALESCE($7, gamma_event_id),
                gamma_event_title = COALESCE($8, gamma_event_title),
                end_ts_ms = COALESCE($9, end_ts_ms),
                category = COALESCE($10, category),
                icon_url = COALESCE($11, icon_url)
             WHERE id = $1 AND removed_at IS NULL",
        )
        .bind(id)
        .bind(yes_token_id)
        .bind(no_token_id)
        .bind(question)
        .bind(market_slug)
        .bind(event_slug)
        .bind(gamma_event_id)
        .bind(gamma_event_title)
        .bind(end_ts_ms)
        .bind(category)
        .bind(icon_url)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
        return Ok((id, false));
    }
    if let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NOT NULL ORDER BY removed_at DESC LIMIT 1",
    )
    .bind(condition_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?
    {
        sqlx::query(
            "UPDATE clob_capture_watchlist SET
                removed_at = NULL,
                yes_token_id = $2,
                no_token_id = $3,
                question = COALESCE($4, question),
                market_slug = COALESCE($5, market_slug),
                event_slug = COALESCE($6, event_slug),
                gamma_event_id = COALESCE($7, gamma_event_id),
                gamma_event_title = COALESCE($8, gamma_event_title),
                end_ts_ms = COALESCE($9, end_ts_ms),
                category = COALESCE($10, category),
                icon_url = COALESCE($11, icon_url),
                record_enabled = true
             WHERE id = $1",
        )
        .bind(id)
        .bind(yes_token_id)
        .bind(no_token_id)
        .bind(question)
        .bind(market_slug)
        .bind(event_slug)
        .bind(gamma_event_id)
        .bind(gamma_event_title)
        .bind(end_ts_ms)
        .bind(category)
        .bind(icon_url)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
        return Ok((id, true));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO clob_capture_watchlist (condition_id, yes_token_id, no_token_id, question, market_slug, event_slug, gamma_event_id, gamma_event_title, end_ts_ms, category, icon_url, record_enabled)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, true) RETURNING id",
    )
    .bind(condition_id)
    .bind(yes_token_id)
    .bind(no_token_id)
    .bind(question)
    .bind(market_slug)
    .bind(event_slug)
    .bind(gamma_event_id)
    .bind(gamma_event_title)
    .bind(end_ts_ms)
    .bind(category)
    .bind(icon_url)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok((id, true))
}

pub async fn replace_watch_outcomes(
    tx: &mut Tx<'_>,
    watchlist_id: Uuid,
    condition_id: &str,
    outcomes: &[WatchOutcome],
) -> Result<(), String> {
    sqlx::query("DELETE FROM clob_capture_outcomes WHERE condition_id = $1")
        .bind(condition_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    for row in outcomes {
        sqlx::query(
            "INSERT INTO clob_capture_outcomes (watchlist_id, condition_id, outcome_index, outcome_name, token_id)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(watchlist_id)
        .bind(condition_id)
        .bind(row.index)
        .bind(&row.name)
        .bind(&row.token_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

pub async fn outcomes_by_watchlist(
    tx: &mut Tx<'_>,
) -> Result<BTreeMap<Uuid, Vec<WatchOutcome>>, String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        watchlist_id: Uuid,
        outcome_index: i32,
        outcome_name: String,
        token_id: String,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT watchlist_id, outcome_index, outcome_name, token_id
         FROM clob_capture_outcomes
         ORDER BY watchlist_id, outcome_index",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let mut map = BTreeMap::new();
    for row in rows {
        map.entry(row.watchlist_id)
            .or_insert_with(Vec::new)
            .push(WatchOutcome {
                index: row.outcome_index,
                name: row.outcome_name,
                token_id: row.token_id,
            });
    }
    Ok(map)
}

pub async fn update_watch(
    tx: &mut Tx<'_>,
    id: Uuid,
    question: Option<&str>,
    market_slug: Option<&str>,
    event_slug: Option<&str>,
    end_ts_ms: Option<i64>,
    category: Option<&str>,
    yes_token_id: Option<&str>,
    no_token_id: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE clob_capture_watchlist SET
            question = COALESCE($2, question),
            market_slug = COALESCE($3, market_slug),
            event_slug = COALESCE($4, event_slug),
            end_ts_ms = COALESCE($5, end_ts_ms),
            category = COALESCE($6, category),
            yes_token_id = COALESCE($7, yes_token_id),
            no_token_id = COALESCE($8, no_token_id)
         WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(id)
    .bind(question)
    .bind(market_slug)
    .bind(event_slug)
    .bind(end_ts_ms)
    .bind(category)
    .bind(yes_token_id)
    .bind(no_token_id)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub fn normalize_max_storage_bytes(bytes: Option<i64>) -> Result<Option<i64>, String> {
    match bytes {
        None => Ok(None),
        Some(0) => Err("max_storage_bytes must be positive or omitted".into()),
        Some(v) if v < 0 => Err("max_storage_bytes must be positive".into()),
        Some(v) => Ok(Some(v)),
    }
}

pub async fn set_watch_retention(
    tx: &mut Tx<'_>,
    id: Uuid,
    max_storage_bytes: Option<i64>,
    retention_days: Option<i32>,
    retention_enabled: bool,
) -> Result<(), String> {
    let max_storage_bytes = normalize_max_storage_bytes(max_storage_bytes)?;
    let retention_days = crate::clob_capture::market_data::normalize_retention(retention_days)?;
    sqlx::query(
        "UPDATE clob_capture_watchlist SET max_storage_bytes = $2, retention_days = $3, retention_enabled = $4 WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(id)
    .bind(max_storage_bytes)
    .bind(retention_days)
    .bind(retention_enabled)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn set_watch_recording(
    tx: &mut Tx<'_>,
    id: Uuid,
    record_enabled: bool,
) -> Result<(), String> {
    sqlx::query("UPDATE clob_capture_watchlist SET record_enabled = $2 WHERE id = $1 AND removed_at IS NULL")
        .bind(id)
        .bind(record_enabled)
        .execute(&mut **tx)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

pub async fn set_gamma_event_recording(
    tx: &mut Tx<'_>,
    gamma_event_id: &str,
    record_enabled: bool,
) -> Result<u64, String> {
    let result = sqlx::query(
        "UPDATE clob_capture_watchlist SET record_enabled = $2 WHERE gamma_event_id = $1 AND removed_at IS NULL",
    )
    .bind(gamma_event_id)
    .bind(record_enabled)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(result.rows_affected())
}

pub async fn remove_watch(tx: &mut Tx<'_>, id: Uuid) -> Result<(), String> {
    sqlx::query("DELETE FROM clob_capture_outcomes WHERE watchlist_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "UPDATE clob_capture_watchlist SET removed_at = now() WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn watchlist(tx: &mut Tx<'_>) -> Result<Vec<WatchRow>, String> {
    sqlx::query_as(
        "SELECT id, condition_id, yes_token_id, no_token_id, question, market_slug, event_slug, gamma_event_id, gamma_event_title, end_ts_ms, category, icon_url, record_enabled,
                max_storage_bytes, retention_days, retention_enabled, created_at
         FROM clob_capture_watchlist WHERE removed_at IS NULL ORDER BY created_at",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

pub async fn segments(tx: &mut Tx<'_>) -> Result<Vec<SegmentRow>, String> {
    sqlx::query_as(
        "SELECT id, condition_id, token_id, status, row_count, snapshot_count, delta_count, trade_count, gap_count, byte_size, checksum, schema_version, data_start_ms, data_end_ms FROM clob_capture_segments ORDER BY loaded_at DESC LIMIT 100",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

pub async fn gaps(tx: &mut Tx<'_>) -> Result<Vec<GapRow>, String> {
    sqlx::query_as(
        "SELECT id, condition_id, token_id, reason, detail, started_at, ended_at FROM clob_capture_gaps ORDER BY started_at DESC LIMIT 100",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

pub async fn close_open_gaps(tx: &mut Tx<'_>) -> Result<u64, String> {
    sqlx::query(
        "UPDATE clob_capture_gaps SET ended_at = now(), recovered_at = now(), recovery_status = 'recovered' WHERE ended_at IS NULL",
    )
        .execute(&mut **tx)
        .await
        .map(|result| result.rows_affected())
        .map_err(|err| err.to_string())
}

pub async fn open_gap_count(tx: &mut Tx<'_>) -> Result<i64, String> {
    sqlx::query_scalar("SELECT COUNT(*)::bigint FROM clob_capture_gaps WHERE ended_at IS NULL")
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn insert_gap(
    tx: &mut Tx<'_>,
    session_id: Option<Uuid>,
    condition_id: Option<&str>,
    token_id: Option<&str>,
    reason: &str,
    detail: Option<&str>,
) -> Result<(), String> {
    let normalized = super::gap_reasons::normalize_reason(reason);
    let source = "capture_runtime";
    sqlx::query(
        "INSERT INTO clob_capture_gaps (session_id, condition_id, token_id, reason, detail, normalized_reason, source, recovery_status, backfill_status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'open', 'unavailable')",
    )
    .bind(session_id)
    .bind(condition_id)
    .bind(token_id)
    .bind(reason)
    .bind(detail)
    .bind(normalized)
    .bind(source)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn open_session(tx: &mut Tx<'_>, id: Uuid) -> Result<(), String> {
    sqlx::query("INSERT INTO clob_capture_sessions (id, status) VALUES ($1, 'open')")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

pub async fn close_session(tx: &mut Tx<'_>, id: Uuid, reason: &str) -> Result<(), String> {
    sqlx::query("UPDATE clob_capture_sessions SET status = 'closed', ended_at = now(), close_reason = $2 WHERE id = $1")
        .bind(id)
        .bind(reason)
        .execute(&mut **tx)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[derive(Clone, Debug)]
pub struct SegmentWrite {
    pub id: Uuid,
    pub session_id: Uuid,
    pub condition_id: String,
    pub token_id: String,
    pub capture_date: chrono::NaiveDate,
    pub status: String,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
    pub row_count: i64,
    pub snapshot_count: i64,
    pub delta_count: i64,
    pub trade_count: i64,
    pub gap_count: i64,
    pub byte_size: i64,
    pub checksum: Option<String>,
    pub schema_version: String,
    pub path: String,
    pub detail: Option<String>,
}

pub async fn insert_segment(tx: &mut Tx<'_>, row: &SegmentWrite) -> Result<(), String> {
    if row.status == "complete" && row.gap_count > 0 {
        return Err("a gapped segment cannot be complete".into());
    }
    sqlx::query(
        "INSERT INTO clob_capture_segments (id, session_id, condition_id, token_id, capture_date, status, data_start_ms, data_end_ms, row_count, snapshot_count, delta_count, trade_count, gap_count, byte_size, checksum, schema_version, path, detail) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)",
    )
    .bind(row.id)
    .bind(row.session_id)
    .bind(&row.condition_id)
    .bind(&row.token_id)
    .bind(row.capture_date)
    .bind(&row.status)
    .bind(row.data_start_ms)
    .bind(row.data_end_ms)
    .bind(row.row_count)
    .bind(row.snapshot_count)
    .bind(row.delta_count)
    .bind(row.trade_count)
    .bind(row.gap_count)
    .bind(row.byte_size)
    .bind(&row.checksum)
    .bind(&row.schema_version)
    .bind(&row.path)
    .bind(&row.detail)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn update_segment(tx: &mut Tx<'_>, row: &SegmentWrite) -> Result<u64, String> {
    if row.status == "complete" && row.gap_count > 0 {
        return Err("a gapped segment cannot be complete".into());
    }
    sqlx::query(
        "UPDATE clob_capture_segments SET status = $2, data_start_ms = $3, data_end_ms = $4, row_count = $5, snapshot_count = $6, delta_count = $7, trade_count = $8, gap_count = $9, byte_size = $10, checksum = $11, path = $12, detail = $13, updated_at = now() WHERE id = $1",
    )
    .bind(row.id)
    .bind(&row.status)
    .bind(row.data_start_ms)
    .bind(row.data_end_ms)
    .bind(row.row_count)
    .bind(row.snapshot_count)
    .bind(row.delta_count)
    .bind(row.trade_count)
    .bind(row.gap_count)
    .bind(row.byte_size)
    .bind(&row.checksum)
    .bind(&row.path)
    .bind(&row.detail)
    .execute(&mut **tx)
    .await
    .map(|result| result.rows_affected())
    .map_err(|err| err.to_string())
}

pub async fn interrupt_capturing(tx: &mut Tx<'_>) -> Result<u64, String> {
    let result = sqlx::query("UPDATE clob_capture_segments SET status = 'interrupted', detail = 'process restarted before flush', updated_at = now() WHERE status = 'capturing'")
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("UPDATE clob_capture_sessions SET status = 'closed', ended_at = now(), close_reason = 'interrupted' WHERE status = 'open'")
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    Ok(result.rows_affected())
}

/// Persistent CLOB capture scope: watchlist markets with `record_enabled` only.
/// Copy-strategy market subscriptions are exposed via [`strategy_market_tokens`] for catalog metadata, not capture.
pub async fn desired_tokens(tx: &mut Tx<'_>) -> Result<Vec<DesiredToken>, String> {
    Ok(merge_targets(watchlist_desired_tokens(tx).await?))
}

/// Copy-trading markets used for catalog/strategy metadata. Does not authorize persistent capture.
pub async fn strategy_market_tokens(tx: &mut Tx<'_>) -> Result<Vec<DesiredToken>, String> {
    let enabled_strategies: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM copy_strategies WHERE enabled")
            .fetch_one(&mut **tx)
            .await
            .map_err(|err| err.to_string())?;
    if enabled_strategies == 0 {
        return Ok(Vec::new());
    }
    let strategies = sqlx::query_as::<_, StrategyToken>(
        "SELECT s.id::text AS consumer, s.allowed_markets, e.condition_id, e.token_id, COALESCE(e.outcome, '') AS outcome
         FROM copy_strategies s
         JOIN source_traders t ON t.id = s.source_trader_id
         JOIN source_events e ON lower(e.source_wallet) = lower(t.wallet_address)
         WHERE s.enabled AND e.condition_id IS NOT NULL AND e.event_ts > now() - interval '7 days'
         UNION
         SELECT s.id::text, s.allowed_markets, p.condition_id, p.token_id, COALESCE(p.outcome, '')
         FROM copy_strategies s
         JOIN positions p ON p.strategy_id = s.id
         WHERE s.enabled AND p.condition_id IS NOT NULL AND p.open_shares > 0",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let mut parts = Vec::new();
    for row in strategies {
        if !market_allowed(&row.allowed_markets, &row.condition_id, &row.token_id) {
            continue;
        }
        let mut consumers = BTreeSet::new();
        consumers.insert(format!("strategy:{}", row.consumer));
        parts.push(DesiredToken {
            condition_id: row.condition_id,
            token_id: row.token_id,
            outcome: row.outcome,
            consumers,
        });
    }
    Ok(merge_targets(parts))
}

async fn watchlist_desired_tokens(tx: &mut Tx<'_>) -> Result<Vec<DesiredToken>, String> {
    let watches = watchlist(tx).await?;
    let outcome_map = outcomes_by_watchlist(tx).await.unwrap_or_default();
    let mut parts = Vec::new();
    for row in watches {
        if !row.record_enabled {
            continue;
        }
        let mut consumers = BTreeSet::new();
        consumers.insert(format!("watch:{}", row.id));
        if let Some(outcomes) = outcome_map.get(&row.id) {
            for outcome in outcomes {
                if outcome.token_id.is_empty() {
                    continue;
                }
                parts.push(DesiredToken {
                    condition_id: row.condition_id.clone(),
                    token_id: outcome.token_id.clone(),
                    outcome: outcome.name.clone(),
                    consumers: consumers.clone(),
                });
            }
        } else {
            for (token, outcome) in [
                (row.yes_token_id.as_str(), "yes"),
                (row.no_token_id.as_deref().unwrap_or(""), "no"),
            ] {
                if token.is_empty() {
                    continue;
                }
                parts.push(DesiredToken {
                    condition_id: row.condition_id.clone(),
                    token_id: token.into(),
                    outcome: outcome.into(),
                    consumers: consumers.clone(),
                });
            }
        }
    }
    Ok(parts)
}

async fn capture_allowed_token_ids(tx: &mut Tx<'_>) -> Result<BTreeSet<String>, String> {
    Ok(watchlist_desired_tokens(tx)
        .await?
        .into_iter()
        .map(|row| row.token_id)
        .collect())
}

#[derive(sqlx::FromRow)]
struct StrategyToken {
    consumer: String,
    allowed_markets: Value,
    condition_id: String,
    token_id: String,
    outcome: String,
}

fn market_allowed(allowed: &Value, condition_id: &str, token_id: &str) -> bool {
    let Some(items) = allowed.as_array() else {
        return true;
    };
    if items.is_empty() {
        return true;
    }
    items
        .iter()
        .any(|item| item.as_str() == Some(condition_id) || item.as_str() == Some(token_id))
}

pub async fn sync_subscriptions(tx: &mut Tx<'_>, desired: &[DesiredToken]) -> Result<(), String> {
    let allowed = capture_allowed_token_ids(tx).await?;
    let mut rejected_conditions = BTreeSet::new();
    let scoped: Vec<&DesiredToken> = desired
        .iter()
        .filter(|row| {
            if allowed.contains(&row.token_id) {
                true
            } else {
                rejected_conditions.insert(row.condition_id.clone());
                false
            }
        })
        .collect();
    if !rejected_conditions.is_empty() {
        tracing::debug!(
            condition_ids = ?rejected_conditions,
            reason = "outside_capture_watchlist_scope",
            "skipping persistent clob capture subscriptions"
        );
    }
    let wanted: Vec<String> = scoped.iter().map(|row| row.token_id.clone()).collect();
    sqlx::query("UPDATE clob_capture_subscriptions SET ended_at = now() WHERE ended_at IS NULL AND NOT (token_id = ANY($1))")
        .bind(&wanted)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    for row in scoped {
        let consumers = json!(row.consumers.iter().collect::<Vec<_>>());
        sqlx::query(
            "INSERT INTO clob_capture_subscriptions (condition_id, token_id, outcome, consumers) VALUES ($1, $2, $3, $4)
             ON CONFLICT (token_id) WHERE ended_at IS NULL DO UPDATE SET consumers = EXCLUDED.consumers, outcome = EXCLUDED.outcome",
        )
        .bind(&row.condition_id)
        .bind(&row.token_id)
        .bind(&row.outcome)
        .bind(consumers)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}
