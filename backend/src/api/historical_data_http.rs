use std::path::PathBuf;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::clob_capture::{
    add_watch, remove_watch, set_gamma_event_recording, set_settings, set_watch_recording,
    set_watch_retention, settings, supervisor_state, update_watch,
};
use crate::db::begin_as;
use crate::historical_backtest::{load_catalog, refresh_catalog};
use crate::historical_data::{
    apply_polymarket_import, audit_log, backfill_watchlist_icons, execute_archive_purge,
    insert_audit, list_markets, list_recording_events, market_detail, plan_archive_purge,
    preview_polymarket_import, quality_overview, recording, status_overview, storage_overview,
    supervisor_client::CaptureSupervisorClient, MarketListQuery,
};

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/historical-data/status", get(status))
        .route("/api/v1/historical-data/storage", get(storage))
        .route(
            "/api/v1/historical-data/markets",
            get(markets).post(add_market),
        )
        .route(
            "/api/v1/historical-data/markets/{condition}",
            get(one).patch(edit_market).delete(remove_market),
        )
        .route(
            "/api/v1/historical-data/markets/{condition}/recording",
            post(recording),
        )
        .route(
            "/api/v1/historical-data/events/{gamma_event_id}/recording",
            post(event_recording),
        )
        .route("/api/v1/historical-data/capture", post(capture))
        .route(
            "/api/v1/historical-data/recording/start",
            post(recording_start),
        )
        .route(
            "/api/v1/historical-data/recording/stop",
            post(recording_stop),
        )
        .route("/api/v1/historical-data/import", post(import_market))
        .route(
            "/api/v1/historical-data/import/preview",
            post(import_preview),
        )
        .route("/api/v1/historical-data/archive/purge", post(purge))
        .route("/api/v1/historical-data/audit", get(audit))
        .route("/api/v1/historical-data/quality", get(quality))
        .route(
            "/api/v1/historical-data/recording/events",
            get(recording_events),
        )
        .route("/api/v1/historical-data/integrity", get(integrity_status))
        .route(
            "/api/v1/historical-data/integrity/check",
            post(integrity_check),
        )
        .route(
            "/api/v1/historical-data/integrity/files",
            get(integrity_files),
        )
        .route(
            "/api/v1/historical-data/integrity/{id}/cancel",
            post(integrity_cancel),
        )
}

/// Current state of the explicit archive integrity check (never starts one).
async fn integrity_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = tokio::task::spawn_blocking(move || load_catalog(&dir))
        .await
        .map_err(internal)?;
    let summary =
        crate::historical_data::integrity::integrity_summary(
            &state.pool.get(),
            Some(user.id),
            user.role(),
            &catalog,
        )
        .await
        .map_err(bad)?;
    Ok(Json(summary))
}

/// Queue a full archive integrity check. Runs in the worker, never in this request.
async fn integrity_check(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let id = crate::historical_data::integrity::request_integrity_check(
        &state.pool.get(),
        Some(user.id),
        user.role(),
    )
    .await
    .map_err(bad)?;
    Ok(Json(json!({
        "id": id,
        "status": "queued",
        "queued": true,
        "message": "Integrity check queued; it runs in the worker and reports progress here.",
    })))
}

async fn integrity_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let cancelled = crate::historical_data::integrity::cancel_integrity_check(
        &state.pool.get(),
        Some(user.id),
        user.role(),
        id,
    )
    .await
    .map_err(bad)?;
    if !cancelled {
        return Err(bad("integrity check is not queued or running"));
    }
    Ok(Json(json!({ "id": id, "status": "cancelled" })))
}

#[derive(Deserialize)]
struct IntegrityFileParams {
    problems_only: Option<bool>,
    limit: Option<i64>,
}

async fn integrity_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<IntegrityFileParams>,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let rows = crate::historical_data::integrity::list_integrity_files(
        &state.pool.get(),
        Some(user.id),
        user.role(),
        query.problems_only.unwrap_or(true),
        query.limit.unwrap_or(100),
    )
    .await
    .map_err(bad)?;
    Ok(Json(json!({ "items": rows })))
}

#[derive(Deserialize)]
struct ListParams {
    q: Option<String>,
    recording: Option<String>,
    quality: Option<String>,
    backtest_ready: Option<bool>,
    sort: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    scope: Option<String>,
    refresh: Option<bool>,
    action: Option<String>,
    condition: Option<String>,
}

async fn markets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        refresh_catalog(&dir).map_err(bad)?
    } else {
        load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool.get(), Some(user.id), user.role())
        .await
        .map_err(internal)?;
    let _ = backfill_watchlist_icons(&state.polymarket, &mut tx, 3, 8).await;
    let list = list_markets(
        &mut tx,
        &catalog,
        &MarketListQuery {
            q: query.q,
            recording: query.recording,
            quality: query.quality,
            backtest_ready: query.backtest_ready,
            sort: query.sort,
            limit: query.limit,
            offset: query.offset,
            scope: query.scope,
        },
    )
    .await
    .map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(list))
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(condition): Path<String>,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        refresh_catalog(&dir).map_err(bad)?
    } else {
        load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool.get(), Some(user.id), user.role())
        .await
        .map_err(internal)?;
    let detail = market_detail(&mut tx, &catalog, &condition)
        .await
        .map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(detail))
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), user.role())
        .await
        .map_err(internal)?;
    let mut row = status_overview(&mut tx).await.map_err(bad)?;
    if user.role() != "admin" {
        row.as_object_mut().map(|o| {
            o.remove("detail");
        });
    }
    tx.commit().await.map_err(internal)?;
    if user.role() == "admin" {
        if let Some(client) = CaptureSupervisorClient::from_env() {
            match client.status().await {
                Ok(remote) => {
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("supervisor_configured".into(), json!(true));
                        obj.insert("supervisor_reachable".into(), json!(true));
                        obj.insert("supervisor_container".into(), json!(remote.container));
                        obj.insert(
                            "supervisor_hdd_ok".into(),
                            remote.hdd.get("ok").cloned().unwrap_or(json!(null)),
                        );
                        obj.insert(
                            "capture_container_reported".into(),
                            json!(remote.container == "running"),
                        );
                        obj.insert(
                            "supervisor_remote_desired".into(),
                            remote.supervisor.desired.into(),
                        );
                    }
                }
                Err(err) => {
                    row.as_object_mut().map(|o| {
                        o.insert("supervisor_configured".into(), json!(true));
                        o.insert("supervisor_reachable".into(), json!(false));
                        o.insert(
                            "supervisor_setup_hint".into(),
                            json!(format!("supervisor status failed: {err}")),
                        );
                    });
                }
            }
        } else {
            row.as_object_mut().map(|o| {
                o.insert("supervisor_reachable".into(), json!(null));
                o.insert("supervisor_configured".into(), json!(false));
                o.insert(
                    "supervisor_setup_hint".into(),
                    json!("Set CAPTURE_SUPERVISOR_URL and CAPTURE_SUPERVISOR_TOKEN on the API, then run the capture supervisor on the host (see docs/CAPTURE_SUPERVISOR.md)."),
                );
            });
        }
    }
    Ok(Json(row))
}

async fn storage(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = load_catalog(&dir);
    let mut body = storage_overview(&catalog, &dir).map_err(bad)?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), user.role())
        .await
        .map_err(internal)?;
    let prefs = settings(&mut tx).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("warn_bytes".into(), json!(prefs.warn_bytes));
        obj.insert("limit_bytes".into(), json!(prefs.limit_bytes));
        obj.insert("free_floor_bytes".into(), json!(prefs.free_floor_bytes));
        if user.role() != "admin" {
            obj.remove("capture_dir");
        }
    }
    Ok(Json(body))
}

#[derive(Deserialize)]
struct MarketBody {
    condition_id: String,
    yes_token_id: String,
    no_token_id: Option<String>,
    question: Option<String>,
    market_slug: Option<String>,
    event_slug: Option<String>,
    end_ts_ms: Option<i64>,
    category: Option<String>,
    record_enabled: Option<bool>,
    max_storage_bytes: Option<i64>,
    retention_days: Option<i32>,
    retention_enabled: Option<bool>,
    id: Option<Uuid>,
}

async fn add_market(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MarketBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let id = add_watch(
        &mut tx,
        &body.condition_id,
        &body.yes_token_id,
        body.no_token_id.as_deref(),
        body.question.as_deref(),
        body.market_slug.as_deref(),
        body.event_slug.as_deref(),
        body.end_ts_ms,
        body.category.as_deref(),
    )
    .await
    .map_err(bad)?;
    if let Some(enabled) = body.record_enabled {
        set_watch_recording(&mut tx, id, enabled)
            .await
            .map_err(bad)?;
    }
    insert_audit(
        &mut tx,
        Some(admin.id),
        "catalog_add",
        Some(&body.condition_id),
        json!({ "id": id }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "id": id })))
}

async fn edit_market(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(condition): Path<String>,
    Json(body): Json<MarketBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let id = body.id.ok_or_else(|| bad("id is required"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    update_watch(
        &mut tx,
        id,
        body.question.as_deref(),
        body.market_slug.as_deref(),
        body.event_slug.as_deref(),
        body.end_ts_ms,
        body.category.as_deref(),
        (!body.yes_token_id.is_empty()).then_some(body.yes_token_id.as_str()),
        body.no_token_id.as_deref(),
    )
    .await
    .map_err(bad)?;
    if let Some(enabled) = body.record_enabled {
        set_watch_recording(&mut tx, id, enabled)
            .await
            .map_err(bad)?;
    }
    if body.max_storage_bytes.is_some()
        || body.retention_days.is_some()
        || body.retention_enabled.is_some()
    {
        set_watch_retention(
            &mut tx,
            id,
            body.max_storage_bytes,
            body.retention_days,
            body.retention_enabled.unwrap_or(false),
        )
        .await
        .map_err(bad)?;
    }
    insert_audit(
        &mut tx,
        Some(admin.id),
        "catalog_edit",
        Some(&condition),
        json!({ "id": id }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "updated": id })))
}

async fn remove_market(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(condition): Path<String>,
    Json(body): Json<MarketBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let id = body.id.ok_or_else(|| bad("id is required"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    remove_watch(&mut tx, id).await.map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        "catalog_remove",
        Some(&condition),
        json!({ "id": id, "note": "watchlist removed; parquet archive unchanged" }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "removed": id, "archive_kept": true })))
}

#[derive(Deserialize)]
struct RecordingBody {
    record_enabled: bool,
    id: Uuid,
}

async fn recording(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(condition): Path<String>,
    Json(body): Json<RecordingBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    set_watch_recording(&mut tx, body.id, body.record_enabled)
        .await
        .map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        if body.record_enabled {
            "recording_on"
        } else {
            "recording_off"
        },
        Some(&condition),
        json!({ "id": body.id }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(
        json!({ "id": body.id, "record_enabled": body.record_enabled }),
    ))
}

#[derive(Deserialize)]
struct CaptureBody {
    enabled: bool,
}

async fn recording_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let client = CaptureSupervisorClient::from_env().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "capture supervisor is not configured (set CAPTURE_SUPERVISOR_URL and CAPTURE_SUPERVISOR_TOKEN)".into(),
        )
    })?;
    recording::start_recording(&state.pool.get(), admin.id, &client)
        .await
        .map(Json)
        .map_err(recording_api_error)
}

async fn recording_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let client = CaptureSupervisorClient::from_env().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "capture supervisor is not configured (set CAPTURE_SUPERVISOR_URL and CAPTURE_SUPERVISOR_TOKEN)".into(),
        )
    })?;
    recording::stop_recording(&state.pool.get(), admin.id, &client)
        .await
        .map(Json)
        .map_err(recording_api_error)
}

fn recording_api_error(err: recording::RecordingError) -> ApiError {
    ApiError(err.status, err.message)
}

async fn capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CaptureBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let sup = supervisor_state(&mut tx).await.map_err(bad)?;
    if body.enabled {
        tx.rollback().await.ok();
        return Err(bad(
            "global recording is started via POST /api/v1/historical-data/recording/start (Capture Supervisor)",
        ));
    }
    if sup.supervisor_desired == "running" {
        tx.rollback().await.ok();
        return Err(ApiError(
            StatusCode::CONFLICT,
            "recording is active; use POST /api/v1/historical-data/recording/stop".into(),
        ));
    }
    let current = settings(&mut tx).await.map_err(internal)?;
    if !current.enabled {
        tx.rollback().await.ok();
        return Ok(Json(
            json!({ "enabled": false, "note": "already disabled" }),
        ));
    }
    set_settings(
        &mut tx,
        false,
        current.warn_bytes,
        current.limit_bytes,
        current.free_floor_bytes,
    )
    .await
    .map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        "capture_off",
        None,
        json!({ "legacy_endpoint": true }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "enabled": false })))
}

#[derive(Deserialize)]
struct ImportBody {
    reference: String,
}

async fn import_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ImportBody>,
) -> Result<Json<Value>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    let preview = preview_polymarket_import(&state.polymarket, &body.reference)
        .await
        .map_err(bad)?;
    Ok(Json(serde_json::to_value(preview).unwrap_or(json!({}))))
}

async fn import_market(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ImportBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let preview = preview_polymarket_import(&state.polymarket, &body.reference)
        .await
        .map_err(bad)?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let applied = apply_polymarket_import(&mut tx, &preview)
        .await
        .map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        "catalog_import",
        None,
        json!({
            "reference": body.reference,
            "reference_type": preview.reference_type,
            "market_count": preview.market_count,
            "outcome_count": preview.outcome_count,
            "created": applied.created,
            "updated": applied.updated,
            "market_ids": applied.market_ids,
        }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({
        "preview": preview,
        "imported": applied.market_count,
        "created": applied.created,
        "updated": applied.updated,
        "outcomes": applied.outcome_count,
        "market_ids": applied.market_ids,
    })))
}

#[derive(Deserialize)]
struct EventRecordingBody {
    record_enabled: bool,
}

async fn event_recording(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(gamma_event_id): Path<String>,
    Json(body): Json<EventRecordingBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let count = set_gamma_event_recording(&mut tx, &gamma_event_id, body.record_enabled)
        .await
        .map_err(bad)?;
    if count == 0 {
        return Err(bad("no markets found for this gamma event id"));
    }
    insert_audit(
        &mut tx,
        Some(admin.id),
        if body.record_enabled {
            "event_recording_on"
        } else {
            "event_recording_off"
        },
        None,
        json!({ "gamma_event_id": gamma_event_id, "markets_updated": count }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(
        json!({ "gamma_event_id": gamma_event_id, "record_enabled": body.record_enabled, "markets_updated": count }),
    ))
}

#[derive(Deserialize)]
struct PurgeBody {
    condition_id: String,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    confirm: Option<String>,
}

async fn purge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PurgeBody>,
) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let dir = capture_dir()?;
    let catalog = if body.confirm.as_deref() == Some("DELETE") {
        crate::historical_backtest::load_catalog(&dir)
    } else {
        crate::historical_backtest::refresh_catalog(&dir).map_err(bad)?
    };
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let plan = if body.confirm.as_deref() == Some("DELETE") {
        let result = execute_archive_purge(
            &mut tx,
            &dir,
            &catalog,
            &body.condition_id,
            body.from_ms,
            body.to_ms,
        )
        .await
        .map_err(bad)?;
        insert_audit(
            &mut tx,
            Some(admin.id),
            "archive_purge_apply",
            Some(&body.condition_id),
            result.clone(),
        )
        .await
        .map_err(internal)?;
        result
    } else {
        let preview = plan_archive_purge(
            &mut tx,
            &dir,
            &catalog,
            &body.condition_id,
            body.from_ms,
            body.to_ms,
        )
        .await
        .map_err(bad)?;
        insert_audit(
            &mut tx,
            Some(admin.id),
            "archive_purge_preview",
            Some(&body.condition_id),
            preview.clone(),
        )
        .await
        .map_err(internal)?;
        preview
    };
    tx.commit().await.map_err(internal)?;
    Ok(Json(plan))
}

async fn quality(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        crate::historical_backtest::refresh_catalog(&dir).map_err(bad)?
    } else {
        crate::historical_backtest::load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool.get(), Some(user.id), user.role())
        .await
        .map_err(internal)?;
    let body = quality_overview(&mut tx, &catalog).await.map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(body))
}

async fn audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), None, "admin")
        .await
        .map_err(internal)?;
    let rows = audit_log(
        &mut tx,
        query.limit.unwrap_or(50).clamp(1, 200),
        query.condition.as_deref(),
        query.action.as_deref(),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "items": rows })))
}

async fn recording_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListParams>,
) -> Result<Json<Value>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), None, "admin")
        .await
        .map_err(internal)?;
    let rows = list_recording_events(
        &mut tx,
        query.limit.unwrap_or(50).clamp(1, 200),
        query.condition.as_deref(),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "items": rows })))
}

fn capture_dir() -> Result<PathBuf, ApiError> {
    crate::clob_capture::resolve_capture_dir(None).map_err(bad)
}

struct HistoricalReader {
    id: Uuid,
    role: String,
}

impl HistoricalReader {
    fn role(&self) -> &str {
        &self.role
    }
}

fn require_historical_reader(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<HistoricalReader, ApiError> {
    if let Ok(admin) = require_user(state, headers, Some("admin")) {
        return Ok(HistoricalReader {
            id: admin.id,
            role: "admin".into(),
        });
    }
    require_user(state, headers, Some("user")).map(|user| HistoricalReader {
        id: user.id,
        role: "user".into(),
    })
}
