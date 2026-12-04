use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::backtest::{
    cancel_run, create_run, get_run, list_runs, marketlens_plan, marketlens_preflight,
    sample_coverage, CreateRun,
};

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/backtests", get(list).post(create))
        .route("/api/v1/backtests/preflight", post(preflight))
        .route("/api/v1/backtests/compare", get(compare))
        .route("/api/v1/backtests/{id}", get(one))
        .route("/api/v1/backtests/{id}/cancel", post(cancel))
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_runs(&state.pool.get(), user.id)
        .await
        .map_err(internal)?;
    Ok(Json(rows))
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateRun>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let id = create_run(&state.pool.get(), user.id, body)
        .await
        .map_err(|err| bad(err.to_string()))?;
    Ok(Json(
        json!({ "id": id, "status": "queued", "ledger": "backtest" }),
    ))
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let row = get_run(&state.pool.get(), user.id, id)
        .await
        .map_err(internal)?;
    row.map(Json)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "backtest not found".into()))
}

async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = cancel_run(&state.pool.get(), user.id, id)
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "cancelled": ok })))
}

#[derive(Deserialize)]
struct PreflightBody {
    dataset: String,
    from_ms: i64,
    to_ms: i64,
    market: Option<String>,
}

async fn preflight(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PreflightBody>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    if body.dataset == "sample" {
        return Ok(Json(json!(sample_coverage(body.from_ms, body.to_ms))));
    }
    if body.dataset == "marketlens" {
        let key_present = state.cfg.marketlens_api_key.is_some();
        let plan = marketlens_plan(
            body.market.as_deref().unwrap_or("market"),
            body.from_ms,
            body.to_ms,
        );
        return match marketlens_preflight(key_present) {
            Ok(coverage) => Ok(Json(json!({ "coverage": coverage, "plan": plan }))),
            Err(message) => Ok(Json(json!({
                "confidence": "insufficient",
                "error": message,
                "plan": plan,
            }))),
        };
    }
    Err(bad("unknown dataset"))
}

#[derive(Deserialize)]
struct CompareQuery {
    a: Uuid,
    b: Uuid,
}

async fn compare(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CompareQuery>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let left = get_run(&state.pool.get(), user.id, q.a)
        .await
        .map_err(internal)?;
    let right = get_run(&state.pool.get(), user.id, q.b)
        .await
        .map_err(internal)?;
    Ok(Json(json!({
        "a": left,
        "b": right,
        "note": "Comparison does not retune either run. Holdout stays inside each saved report.",
    })))
}
