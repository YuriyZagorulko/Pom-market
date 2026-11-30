use std::path::PathBuf;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::clob_capture::{add_watch, remove_watch, set_settings, set_watch_recording, settings, update_watch};
use crate::db::begin_as;
use crate::historical_backtest::{load_catalog, refresh_catalog};
use crate::historical_data::{
    audit_log, execute_archive_purge, insert_audit, list_markets, market_detail, plan_archive_purge, quality_overview, resolve_polymarket_ref,
    status_overview, storage_overview, MarketListQuery,
};

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/historical-data/status", get(status))
        .route("/api/v1/historical-data/storage", get(storage))
        .route("/api/v1/historical-data/markets", get(markets).post(add_market))
        .route("/api/v1/historical-data/markets/{condition}", get(one).patch(edit_market).delete(remove_market))
        .route("/api/v1/historical-data/markets/{condition}/recording", post(recording))
        .route("/api/v1/historical-data/capture", post(capture))
        .route("/api/v1/historical-data/import", post(import_market))
        .route("/api/v1/historical-data/archive/purge", post(purge))
        .route("/api/v1/historical-data/audit", get(audit))
        .route("/api/v1/historical-data/quality", get(quality))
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
    refresh: Option<bool>,
    action: Option<String>,
    condition: Option<String>,
}

async fn markets(State(state): State<AppState>, headers: HeaderMap, Query(query): Query<ListParams>) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        refresh_catalog(&dir).map_err(bad)?
    } else {
        load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool, Some(user.id), user.role()).await.map_err(internal)?;
    let list = list_markets(&mut tx, &catalog, &MarketListQuery {
        q: query.q,
        recording: query.recording,
        quality: query.quality,
        backtest_ready: query.backtest_ready,
        sort: query.sort,
        limit: query.limit,
        offset: query.offset,
    })
    .await
    .map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(list))
}

async fn one(State(state): State<AppState>, headers: HeaderMap, Path(condition): Path<String>, Query(query): Query<ListParams>) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        refresh_catalog(&dir).map_err(bad)?
    } else {
        load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool, Some(user.id), user.role()).await.map_err(internal)?;
    let detail = market_detail(&mut tx, &catalog, &condition).await.map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(detail))
}

async fn status(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let mut tx = begin_as(&state.pool, Some(user.id), user.role()).await.map_err(internal)?;
    let mut row = status_overview(&mut tx).await.map_err(bad)?;
    if user.role() != "admin" {
        row.as_object_mut().map(|o| {
            o.remove("detail");
        });
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(row))
}

async fn storage(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = load_catalog(&dir);
    let mut body = storage_overview(&catalog, &dir).map_err(bad)?;
    let mut tx = begin_as(&state.pool, Some(user.id), user.role()).await.map_err(internal)?;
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
    id: Option<Uuid>,
}

async fn add_market(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<MarketBody>) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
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
        set_watch_recording(&mut tx, id, enabled).await.map_err(bad)?;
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
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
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
        set_watch_recording(&mut tx, id, enabled).await.map_err(bad)?;
    }
    insert_audit(&mut tx, Some(admin.id), "catalog_edit", Some(&condition), json!({ "id": id })).await.map_err(internal)?;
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
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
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
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
    set_watch_recording(&mut tx, body.id, body.record_enabled).await.map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        if body.record_enabled { "recording_on" } else { "recording_off" },
        Some(&condition),
        json!({ "id": body.id }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "id": body.id, "record_enabled": body.record_enabled })))
}

#[derive(Deserialize)]
struct CaptureBody {
    enabled: bool,
}

async fn capture(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<CaptureBody>) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
    let current = settings(&mut tx).await.map_err(internal)?;
    set_settings(&mut tx, body.enabled, current.warn_bytes, current.limit_bytes, current.free_floor_bytes)
        .await
        .map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        if body.enabled { "capture_on" } else { "capture_off" },
        None,
        json!({}),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "enabled": body.enabled })))
}

#[derive(Deserialize)]
struct ImportBody {
    reference: String,
}

async fn import_market(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<ImportBody>) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let resolved = resolve_polymarket_ref(&state.polymarket, &body.reference).await.map_err(bad)?;
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
    let id = add_watch(
        &mut tx,
        &resolved.condition_id,
        &resolved.yes_token_id,
        Some(&resolved.no_token_id),
        resolved.question.as_deref(),
        resolved.market_slug.as_deref(),
        resolved.event_slug.as_deref(),
        resolved.end_ts_ms,
        resolved.category.as_deref(),
    )
    .await
    .map_err(bad)?;
    insert_audit(
        &mut tx,
        Some(admin.id),
        "catalog_import",
        Some(&resolved.condition_id),
        json!({ "id": id, "reference": body.reference }),
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "id": id, "market": serde_json::to_value(&resolved).unwrap_or(json!({})) })))
}

#[derive(Deserialize)]
struct PurgeBody {
    condition_id: String,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    confirm: Option<String>,
}

async fn purge(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<PurgeBody>) -> Result<Json<Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let dir = capture_dir()?;
    let catalog = if body.confirm.as_deref() == Some("DELETE") {
        crate::historical_backtest::load_catalog(&dir)
    } else {
        crate::historical_backtest::refresh_catalog(&dir).map_err(bad)?
    };
    let mut tx = begin_as(&state.pool, Some(admin.id), "admin").await.map_err(internal)?;
    let plan = if body.confirm.as_deref() == Some("DELETE") {
        let result = execute_archive_purge(&mut tx, &dir, &catalog, &body.condition_id, body.from_ms, body.to_ms)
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
        let preview = plan_archive_purge(&mut tx, &dir, &catalog, &body.condition_id, body.from_ms, body.to_ms)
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

async fn quality(State(state): State<AppState>, headers: HeaderMap, Query(query): Query<ListParams>) -> Result<Json<Value>, ApiError> {
    let user = require_historical_reader(&state, &headers)?;
    let dir = capture_dir()?;
    let catalog = if query.refresh.unwrap_or(false) {
        crate::historical_backtest::refresh_catalog(&dir).map_err(bad)?
    } else {
        crate::historical_backtest::load_catalog(&dir)
    };
    let mut tx = begin_as(&state.pool, Some(user.id), user.role()).await.map_err(internal)?;
    let body = quality_overview(&mut tx, &catalog).await.map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(body))
}

async fn audit(State(state): State<AppState>, headers: HeaderMap, Query(query): Query<ListParams>) -> Result<Json<Value>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool, None, "admin").await.map_err(internal)?;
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

fn require_historical_reader(state: &AppState, headers: &HeaderMap) -> Result<HistoricalReader, ApiError> {
    if let Ok(admin) = require_user(state, headers, Some("admin")) {
        return Ok(HistoricalReader { id: admin.id, role: "admin".into() });
    }
  require_user(state, headers, Some("user")).map(|user| HistoricalReader { id: user.id, role: "user".into() })
}