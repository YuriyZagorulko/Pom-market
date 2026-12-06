//! Composed views for the shared historical market catalog (watchlist + archive + capture health).

mod compose;
mod grouping;
mod import;
pub mod integrity;
mod purge;
pub mod recording;
mod recording_events;
pub mod retention;
mod sources;
pub mod supervisor_client;

pub use compose::{
    catalog_membership, catalog_recording_flags, list_markets, market_detail, quality_overview,
    recording_flags, status_overview, storage_overview, MarketCatalogScope, MarketListQuery,
    RecordingFlags,
};
pub use import::{
    apply_polymarket_import, backfill_watchlist_icons, preview_polymarket_import,
    resolve_polymarket_ref, ImportApplyResult, ImportPreview, OutcomeToken, ResolvedMarket,
};
pub use purge::{execute_archive_purge, plan_archive_purge};
pub use integrity::{
    cancel_integrity_check, evaluate_scoped_files, integrity_summary, list_integrity_files,
    request_integrity_check, run_integrity_worker_loop, scoped_file_states, tick_integrity_runs,
    IntegrityBlocker, KnownFileState, KnownFileStatus, ScopedFileMeta, ScopedFileStates,
    ScopedIntegrityGate,
};
pub use recording_events::{
    insert_recording_event, list_recording_events, recording_quality_summary, RecordingEventWrite,
};
pub use sources::{unified_markets, UnifiedMarket};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::Tx;

pub async fn insert_audit(
    tx: &mut Tx<'_>,
    actor_id: Option<Uuid>,
    action: &str,
    condition_id: Option<&str>,
    detail: Value,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO historical_data_audit (actor_id, action, condition_id, detail) VALUES ($1, $2, $3, $4)",
    )
    .bind(actor_id)
    .bind(action)
    .bind(condition_id)
    .bind(detail)
    .execute(&mut **tx)
    .await
    .map(|_| ())
    .map_err(|err| err.to_string())
}

pub async fn audit_log(
    tx: &mut Tx<'_>,
    limit: i64,
    condition: Option<&str>,
    action: Option<&str>,
) -> Result<Vec<Value>, String> {
    let rows: Vec<(
        Uuid,
        Option<Uuid>,
        String,
        Option<String>,
        Value,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "SELECT id, actor_id, action, condition_id, detail, created_at
         FROM historical_data_audit
         WHERE ($2::text IS NULL OR condition_id = $2)
           AND ($3::text IS NULL OR action = $3)
         ORDER BY created_at DESC
         LIMIT $1",
    )
    .bind(limit)
    .bind(condition)
    .bind(action)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, actor, action, condition, detail, at)| {
            json!({
                "id": id,
                "actor_id": actor,
                "action": action,
                "condition_id": condition,
                "detail": detail,
                "created_at": at,
            })
        })
        .collect())
}
