use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::gdsm::{paper_10k, GdsmConfig};
use crate::historical_backtest::refresh_catalog;
use crate::strategy_lab::{
    add_variant, build_progress_report, cancel_experiment, clone_variant, create_experiment,
    get_experiment, list_experiments, list_variants, lock_experiment, patch_experiment_draft,
    soft_delete_experiment, start_experiment, validate_variant_overrides,
};

use super::{bad, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/strategy-lab/experiments", get(list).post(create))
        .route(
            "/api/v1/strategy-lab/experiments/{id}",
            get(one).patch(update).delete(remove),
        )
        .route("/api/v1/strategy-lab/experiments/{id}/lock", post(lock))
        .route("/api/v1/strategy-lab/experiments/{id}/start", post(start))
        .route("/api/v1/strategy-lab/experiments/{id}/cancel", post(cancel))
        .route(
            "/api/v1/strategy-lab/experiments/{id}/progress",
            get(progress),
        )
        .route(
            "/api/v1/strategy-lab/experiments/{id}/variants",
            get(variants).post(add),
        )
        .route("/api/v1/strategy-lab/variants/{id}/clone", post(clone))
        .route("/api/v1/strategy-lab/allowlist", get(allowlist))
}

async fn allowlist() -> Json<Value> {
    Json(json!({
        "variant_gdsm_keys": crate::strategy_lab::variant_allowlist(),
        "docs": "/docs/strategy-lab/GDSM_CONFIG_ALLOWLIST.md",
    }))
}

#[derive(Deserialize)]
struct CreateExperimentBody {
    name: String,
    #[serde(default)]
    description: String,
    dataset_condition_id: String,
    #[serde(default)]
    capital: Option<String>,
    markets: Vec<MarketBody>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    from_ms: Option<i64>,
    #[serde(default)]
    to_ms: Option<i64>,
    #[serde(default)]
    fee_bps: Option<i32>,
    #[serde(default)]
    slippage_bps: Option<i32>,
    #[serde(default)]
    latency_ms: Option<i64>,
    #[serde(default)]
    sim_mode: Option<String>,
    #[serde(default)]
    quote_mode: Option<String>,
    #[serde(default)]
    baseline_gdsm: Option<Value>,
    #[serde(default)]
    variants: Vec<VariantInput>,
}

#[derive(Deserialize)]
struct MarketBody {
    condition_id: String,
    yes_token: String,
    no_token: String,
    #[serde(default)]
    title: Option<String>,
    end_ts: i64,
}

#[derive(Deserialize)]
struct VariantInput {
    label: String,
    #[serde(default)]
    display_name: String,
    gdsm_overrides: Value,
}

#[derive(Deserialize)]
struct PatchExperimentBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    fairness_bundle: Option<Value>,
    #[serde(default)]
    baseline_gdsm: Option<Value>,
}

#[derive(Deserialize)]
struct AddVariantBody {
    label: String,
    #[serde(default)]
    display_name: String,
    gdsm_overrides: Value,
}

fn fairness_from_create(body: &CreateExperimentBody) -> Result<Value, ApiError> {
    let markets: Vec<Value> = body
        .markets
        .iter()
        .map(|m| {
            json!({
                "condition_id": m.condition_id,
                "yes_token": m.yes_token,
                "no_token": m.no_token,
                "title": m.title.clone().unwrap_or_else(|| m.condition_id.clone()),
                "end_ts": m.end_ts,
                "event_group": m.condition_id,
                "tags": [],
            })
        })
        .collect();
    Ok(json!({
        "capital": body.capital.clone().unwrap_or_else(|| "10000".into()),
        "markets": markets,
        "sources": if body.sources.is_empty() {
            json!(["polymarket_clob/l2_capture"])
        } else {
            json!(body.sources)
        },
        "from_ms": body.from_ms,
        "to_ms": body.to_ms,
        "fee_bps": body.fee_bps.unwrap_or(0),
        "slippage_bps": body.slippage_bps.unwrap_or(0),
        "latency_ms": body.latency_ms.unwrap_or(0),
        "sim_mode": body.sim_mode.clone().unwrap_or_else(|| "conservative".into()),
        "quote_mode": body.quote_mode.clone().unwrap_or_else(|| "simultaneous".into()),
        "playback_speed": "max",
        "batch_steps": 120,
    }))
}

fn baseline_gdsm_value(raw: Option<Value>) -> Result<Value, ApiError> {
    let cfg: GdsmConfig = match raw {
        Some(value) => {
            serde_json::from_value(value).map_err(|e| bad(format!("baseline_gdsm: {e}")))?
        }
        None => paper_10k(),
    };
    serde_json::to_value(cfg).map_err(|e| bad(e.to_string()))
}

fn capture_dir() -> Result<std::path::PathBuf, ApiError> {
    crate::clob_capture::resolve_capture_dir(None).map_err(bad)
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateExperimentBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.name.trim().is_empty() {
        return Err(bad("name is required"));
    }
    if body.markets.is_empty() {
        return Err(bad("at least one market is required"));
    }
    let fairness = fairness_from_create(&body)?;
    let baseline = baseline_gdsm_value(body.baseline_gdsm)?;
    let id = create_experiment(
        &state.pool.get(),
        user.id,
        body.name.trim(),
        body.description.trim(),
        &body.dataset_condition_id,
        &fairness,
        &baseline,
    )
    .await
    .map_err(bad)?;
    for variant in body.variants {
        validate_variant_overrides(&variant.gdsm_overrides).map_err(bad)?;
        add_variant(
            &state.pool.get(),
            user.id,
            id,
            &variant.label,
            &variant.display_name,
            &variant.gdsm_overrides,
        )
        .await
        .map_err(bad)?;
    }
    Ok(Json(json!({ "id": id, "status": "draft" })))
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_experiments(&state.pool.get(), user.id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "experiments": rows })))
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let exp = get_experiment(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    let exp = exp.ok_or(ApiError(
        StatusCode::NOT_FOUND,
        "experiment not found".into(),
    ))?;
    let variants = list_variants(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "experiment": exp, "variants": variants })))
}

async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Json(body): Json<PatchExperimentBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let baseline = match body.baseline_gdsm.clone() {
        Some(v) => Some(baseline_gdsm_value(Some(v))?),
        None => None,
    };
    let ok = patch_experiment_draft(
        &state.pool.get(),
        user.id,
        id,
        body.name.as_deref(),
        body.description.as_deref(),
        body.fairness_bundle.as_ref(),
        baseline.as_ref(),
    )
    .await
    .map_err(bad)?;
    if !ok {
        return Err(bad(
            "experiment not found or not editable (draft, unlocked)",
        ));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = soft_delete_experiment(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    if !ok {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "experiment not found".into(),
        ));
    }
    Ok(Json(json!({ "deleted": true })))
}

async fn lock(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let dir = capture_dir()?;
    if !dir.join("catalog/index.json").is_file() {
        refresh_catalog(&dir).map_err(bad)?;
    }
    let fp = lock_experiment(&state.pool.get(), user.id, id, &dir)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "dataset_fingerprint": fp, "locked": true })))
}

async fn variants(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_variants(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "variants": rows })))
}

async fn add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Json(body): Json<AddVariantBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    validate_variant_overrides(&body.gdsm_overrides).map_err(bad)?;
    let vid = add_variant(
        &state.pool.get(),
        user.id,
        id,
        &body.label,
        &body.display_name,
        &body.gdsm_overrides,
    )
    .await
    .map_err(bad)?;
    Ok(Json(json!({ "id": vid })))
}

async fn clone(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let new_id = clone_variant(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "id": new_id })))
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    match start_experiment(&state.pool.get(), user.id, id).await {
        Ok(exp) => Ok(Json(json!({ "id": exp.id, "status": exp.status }))),
        Err(err) if err.contains("already running") || err.contains("already finished") => {
            Err(ApiError(StatusCode::CONFLICT, err))
        }
        Err(err) => Err(bad(err)),
    }
}

async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let exp = cancel_experiment(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "id": exp.id, "status": exp.status })))
}

async fn progress(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let report = build_progress_report(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(report))
}
