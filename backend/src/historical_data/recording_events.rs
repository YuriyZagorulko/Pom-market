//! Durable recording lifecycle events for Admin UI (survives process restarts).

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::Tx;

#[derive(Clone, Debug)]
pub struct RecordingEventWrite {
    pub event_type: String,
    pub outcome: &'static str,
    pub summary: Option<String>,
    pub detail: Value,
    pub duration_ms: Option<i64>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
}

pub async fn insert_recording_event(
    tx: &mut Tx<'_>,
    row: &RecordingEventWrite,
) -> Result<Uuid, String> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO capture_recording_events (event_type, outcome, summary, detail, duration_ms, condition_id, token_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
    )
    .bind(&row.event_type)
    .bind(row.outcome)
    .bind(&row.summary)
    .bind(&row.detail)
    .bind(row.duration_ms)
    .bind(&row.condition_id)
    .bind(&row.token_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(id)
}

pub async fn list_recording_events(
    tx: &mut Tx<'_>,
    limit: i64,
    condition_id: Option<&str>,
) -> Result<Vec<Value>, String> {
    let rows: Vec<(Uuid, String, String, Option<String>, Value, Option<i64>, Option<String>, Option<String>, DateTime<Utc>)> =
        sqlx::query_as(
            "SELECT id, event_type, outcome, summary, detail, duration_ms, condition_id, token_id, created_at
             FROM capture_recording_events
             WHERE ($2::text IS NULL OR condition_id = $2)
             ORDER BY created_at DESC
             LIMIT $1",
        )
        .bind(limit)
        .bind(condition_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                event_type,
                outcome,
                summary,
                detail,
                duration_ms,
                condition_id,
                token_id,
                created_at,
            )| {
                json!({
                    "id": id,
                    "event_type": event_type,
                    "outcome": outcome,
                    "summary": summary,
                    "detail": detail,
                    "duration_ms": duration_ms,
                    "condition_id": condition_id,
                    "token_id": token_id,
                    "created_at": created_at,
                })
            },
        )
        .collect())
}

pub async fn recording_quality_summary(tx: &mut Tx<'_>) -> Result<Value, String> {
    let open_gaps: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM clob_capture_gaps WHERE ended_at IS NULL")
            .fetch_one(&mut **tx)
            .await
            .map_err(|err| err.to_string())?;
    let closed_gaps: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM clob_capture_gaps WHERE ended_at IS NOT NULL",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let loss_ms: Option<i64> = sqlx::query_scalar(
        "SELECT COALESCE(SUM(EXTRACT(EPOCH FROM (ended_at - started_at)) * 1000)::bigint, 0)
         FROM clob_capture_gaps WHERE ended_at IS NOT NULL",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let damaged_segments: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM clob_capture_segments WHERE status IN ('capturing', 'corrupt', 'incomplete')",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let backfill_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM clob_capture_gaps WHERE backfill_status = 'pending'",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(json!({
        "open_gaps": open_gaps,
        "closed_gaps": closed_gaps,
        "total_gap_downtime_ms": loss_ms.unwrap_or(0),
        "unrecovered_gaps": open_gaps,
        "recovered_gaps": closed_gaps,
        "damaged_segments": damaged_segments,
        "backfill_pending": backfill_pending,
    }))
}
