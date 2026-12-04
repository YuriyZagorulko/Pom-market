//! User market-data controls. Responses omit Parquet paths and raw payloads.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::clob_capture::market_data::SUPPORTED_KINDS;
use crate::clob_capture::market_data_store::{
    cleanup_history, list_markets, market_detail, quality_view, record_cleanup, remove_markets,
    save_market, set_capture, storage_view,
};
use crate::db::begin_as;

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/v1/market-data/markets",
            get(markets).post(add).delete(remove),
        )
        .route("/api/v1/market-data/markets/capture", post(capture))
        .route("/api/v1/market-data/markets/{condition}", get(detail))
        .route("/api/v1/market-data/storage", get(storage))
        .route("/api/v1/market-data/analytics", get(analytics))
        .route("/api/v1/market-data/quality", get(quality))
        .route("/api/v1/market-data/cleanup", post(cleanup))
        .route("/api/v1/market-data/cleanup/history", get(history))
}

#[derive(Deserialize)]
struct ListQuery {
    q: Option<String>,
    category: Option<String>,
    capture: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn markets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let body = list_markets(
        &mut tx,
        user.id,
        query.q.as_deref().unwrap_or(""),
        query.category.as_deref().unwrap_or(""),
        query.capture.as_deref().unwrap_or(""),
        query.limit.unwrap_or(50),
        query.offset.unwrap_or(0),
    )
    .await
    .map_err(bad)?;
    Ok(Json(body))
}

#[derive(Deserialize)]
struct MarketBody {
    condition_id: String,
    question: Option<String>,
    category: Option<String>,
    yes_token_id: Option<String>,
    no_token_id: Option<String>,
    capture_enabled: Option<bool>,
    kinds: Option<Vec<String>>,
    retention_days: Option<i32>,
    auto_delete: Option<bool>,
}

async fn add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(_body): Json<MarketBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    Err(bad(
        "use /historical-data; the shared catalog is managed by administrators",
    ))
}

#[derive(Deserialize)]
struct IdsBody {
    condition_ids: Vec<String>,
}

async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(_body): Json<IdsBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    Err(bad(
        "use /historical-data; users cannot modify the shared catalog",
    ))
}

#[derive(Deserialize)]
struct CaptureBody {
    condition_ids: Vec<String>,
    enabled: bool,
}

async fn capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(_body): Json<CaptureBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    Err(bad(
        "recording is managed on /historical-data by administrators",
    ))
}

async fn detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(condition): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let body = market_detail(&mut tx, user.id, &condition)
        .await
        .map_err(bad)?;
    Ok(Json(body))
}

async fn storage(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    Ok(Json(
        storage_view(&mut tx, user.id).await.map_err(internal)?,
    ))
}

#[derive(Deserialize)]
struct AnalyticsQuery {
    condition: Option<String>,
}

async fn analytics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<AnalyticsQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let condition = query.condition.unwrap_or_default();
    if condition.is_empty() {
        return Ok(Json(json!({
            "quality": "insufficient",
            "note": "Choose a market. Metrics are calculated from captured rows and stay insufficient until those rows exist."
        })));
    }
    let body = market_detail(&mut tx, user.id, &condition)
        .await
        .map_err(bad)?;
    Ok(Json(body))
}

async fn quality(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    Ok(Json(
        quality_view(&mut tx, user.id).await.map_err(internal)?,
    ))
}

#[derive(Deserialize)]
struct CleanupBody {
    condition_id: String,
    dry_run: Option<bool>,
}

async fn cleanup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CleanupBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let plan = record_cleanup(
        &mut tx,
        user.id,
        &body.condition_id,
        body.dry_run.unwrap_or(true),
    )
    .await
    .map_err(bad)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(plan))
}

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    Ok(Json(json!(cleanup_history(&mut tx, user.id)
        .await
        .map_err(internal)?)))
}
