//! Per-watchlist historical capture retention. Uses clob_capture_segments + retention worker primitives.
//! Disabled at runtime unless `HISTORICAL_WATCHLIST_RETENTION_ENABLED=1` (worker). Never runs on API requests.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::clob_capture::market_data_store::{
    run_watchlist_capture_retention, WatchlistRetentionExecutePolicy,
};

#[derive(Clone, Debug)]
pub struct WatchlistPolicyRow {
    pub watchlist_id: Uuid,
    pub condition_id: String,
    pub retention_enabled: bool,
    pub retention_days: Option<i32>,
    pub max_storage_bytes: Option<i64>,
}

pub fn retention_env_enabled() -> bool {
    std::env::var("HISTORICAL_WATCHLIST_RETENTION_ENABLED")
        .ok()
        .as_deref()
        == Some("1")
}

pub fn retention_env_apply() -> bool {
    std::env::var("HISTORICAL_WATCHLIST_RETENTION_APPLY")
        .ok()
        .as_deref()
        == Some("1")
}

pub async fn load_watchlist_policies(
    pool: &sqlx::PgPool,
) -> Result<Vec<WatchlistPolicyRow>, String> {
    let rows: Vec<(Uuid, String, bool, Option<i32>, Option<i64>)> = sqlx::query_as(
        "SELECT id, condition_id, retention_enabled, retention_days, max_storage_bytes
         FROM clob_capture_watchlist WHERE removed_at IS NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(id, condition_id, retention_enabled, retention_days, max_storage_bytes)| {
                WatchlistPolicyRow {
                    watchlist_id: id,
                    condition_id,
                    retention_enabled,
                    retention_days,
                    max_storage_bytes,
                }
            },
        )
        .collect())
}

pub async fn run_all_watchlist_retention(
    pool: &sqlx::PgPool,
    root: &Path,
) -> Result<Value, String> {
    let dry_run = !retention_env_apply();
    let policies = load_watchlist_policies(pool).await?;
    let mut by_condition: BTreeMap<String, WatchlistPolicyRow> = BTreeMap::new();
    for row in policies {
        by_condition.insert(row.condition_id.clone(), row);
    }
    let mut results = Vec::new();
    for (condition_id, row) in by_condition {
        if !row.retention_enabled {
            continue;
        }
        let policy = WatchlistRetentionExecutePolicy {
            watchlist_id: row.watchlist_id,
            condition_id: condition_id.clone(),
            retention_enabled: row.retention_enabled,
            retention_days: row.retention_days,
            max_storage_bytes: row.max_storage_bytes,
        };
        let outcome = run_watchlist_capture_retention(pool, root, &policy, dry_run).await?;
        record_retention_run(pool, &row, dry_run, &outcome).await?;
        results.push(outcome);
    }
    Ok(json!({
        "dry_run": dry_run,
        "markets": results.len(),
        "results": results,
    }))
}

async fn record_retention_run(
    pool: &sqlx::PgPool,
    row: &WatchlistPolicyRow,
    dry_run: bool,
    outcome: &Value,
) -> Result<(), String> {
    let segments_deleted = outcome
        .get("segments_deleted")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    let rows_deleted = outcome
        .get("rows_deleted")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let bytes_freed = outcome
        .get("bytes_freed")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let trigger = outcome
        .get("trigger_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("policy");
    let result = if outcome.get("error").is_some() {
        "error"
    } else if dry_run {
        "planned"
    } else {
        "ok"
    };
    sqlx::query(
        "INSERT INTO clob_capture_retention_runs (watchlist_id, condition_id, dry_run, trigger_reason, segments_deleted, rows_deleted, bytes_freed, result, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(row.watchlist_id)
    .bind(&row.condition_id)
    .bind(dry_run)
    .bind(trigger)
    .bind(segments_deleted)
    .bind(rows_deleted)
    .bind(bytes_freed)
    .bind(result)
    .bind(outcome)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub async fn retention_history(
    tx: &mut crate::db::Tx<'_>,
    condition_id: &str,
    limit: i64,
) -> Result<Vec<Value>, String> {
    let rows: Vec<(Uuid, bool, String, i32, i64, i64, String, Value, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, dry_run, trigger_reason, segments_deleted, rows_deleted, bytes_freed, result, detail, ran_at
         FROM clob_capture_retention_runs WHERE condition_id = $1 ORDER BY ran_at DESC LIMIT $2",
    )
    .bind(condition_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                dry_run,
                trigger_reason,
                segments_deleted,
                rows_deleted,
                bytes_freed,
                result,
                detail,
                ran_at,
            )| {
                json!({
                    "id": id,
                    "dry_run": dry_run,
                    "trigger_reason": trigger_reason,
                    "segments_deleted": segments_deleted,
                    "rows_deleted": rows_deleted,
                    "bytes_freed": bytes_freed,
                    "result": result,
                    "detail": detail,
                    "ran_at": ran_at,
                })
            },
        )
        .collect())
}
