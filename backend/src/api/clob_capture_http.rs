//! Admin control for CLOB capture. Responses omit raw Parquet payloads.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::clob_capture::{
    add_watch, gaps, health, remove_watch, segments, set_settings, settings, watchlist,
};
use crate::db::begin_as;

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/admin/clob-capture", get(status).post(update))
        .route(
            "/api/v1/admin/clob-capture/watchlist",
            post(add).delete(remove),
        )
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let prefs = settings(&mut tx).await.map_err(internal)?;
    let live = health(&mut tx).await.map_err(internal)?;
    let watches = watchlist(&mut tx).await.map_err(internal)?;
    let parts = segments(&mut tx).await.map_err(internal)?;
    let breaks = gaps(&mut tx).await.map_err(internal)?;
    Ok(Json(json!({
        "enabled": prefs.enabled,
        "warn_bytes": prefs.warn_bytes,
        "limit_bytes": prefs.limit_bytes,
        "free_floor_bytes": prefs.free_floor_bytes,
        "connection_status": live.connection_status,
        "last_heartbeat_at": live.last_heartbeat_at,
        "last_event_at": live.last_event_at,
        "subscribed_markets": live.subscribed_markets,
        "subscribed_tokens": live.subscribed_tokens,
        "events_today": live.events_today,
        "parquet_bytes": live.parquet_bytes,
        "gap_count": live.gap_count,
        "degraded": live.degraded,
        "disk_warning": live.disk_warning,
        "tokens": live.token_sync,
        "detail": live.detail,
        "watchlist": watches,
        "segments": parts,
        "gaps": breaks,
    })))
}

#[derive(Deserialize)]
struct UpdateBody {
    enabled: bool,
    warn_bytes: Option<i64>,
    limit_bytes: Option<i64>,
    free_floor_bytes: Option<i64>,
}

async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UpdateBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    let current = settings(&mut tx).await.map_err(internal)?;
    set_settings(
        &mut tx,
        body.enabled,
        body.warn_bytes.unwrap_or(current.warn_bytes),
        body.limit_bytes.unwrap_or(current.limit_bytes),
        body.free_floor_bytes.unwrap_or(current.free_floor_bytes),
    )
    .await
    .map_err(|err| bad(err))?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "enabled": body.enabled })))
}

#[derive(Deserialize)]
struct WatchBody {
    condition_id: String,
    yes_token_id: String,
    no_token_id: Option<String>,
    question: Option<String>,
    id: Option<Uuid>,
}

async fn add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WatchBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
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
        None,
        None,
        None,
        None,
    )
    .await
    .map_err(|err| bad(err))?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "id": id })))
}

async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WatchBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let admin = require_user(&state, &headers, Some("admin"))?;
    let id = body.id.ok_or_else(|| bad("id".to_string()))?;
    let mut tx = begin_as(&state.pool.get(), Some(admin.id), "admin")
        .await
        .map_err(internal)?;
    remove_watch(&mut tx, id).await.map_err(|err| bad(err))?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "removed": id })))
}
