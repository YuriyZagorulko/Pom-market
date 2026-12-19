use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::gdsm::{
    add_market, capital_summary, compare_modes, create_strategy, delete_strategy,
    get_archived_strategy, get_live_strategy, get_selection_status, get_strategy, list_admin,
    list_archived_strategies, list_strategies, load_engine_order_page, load_engine_view,
    load_selection_context, normalize_scan_limits, order_page, order_rows, paper_10k,
    patch_strategy, remove_market, run_strategy_selection_scan, scan_gamma,
    selection_context_from_persisted, set_status, CreateGdsm, GdsmConfig, ListedMarket, MarketSnap,
    PatchGdsm, SelectionScanReport,
};

use super::{bad, internal, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/admin/gdsm", get(admin_list))
        .route("/api/v1/gdsm", get(list).post(create))
        .route("/api/v1/gdsm/archived", get(archived_list))
        .route("/api/v1/gdsm/archived/{id}", get(archived_one))
        .route("/api/v1/gdsm/profile", get(profile))
        .route("/api/v1/gdsm/scan", post(scan))
        .route("/api/v1/gdsm/compare", post(compare))
        .route("/api/v1/gdsm/{id}", get(one).patch(patch).delete(destroy))
        .route("/api/v1/gdsm/{id}/start", post(start))
        .route("/api/v1/gdsm/{id}/stop", post(stop))
        .route("/api/v1/gdsm/{id}/markets", post(add))
        .route(
            "/api/v1/gdsm/{id}/markets/{condition}",
            axum::routing::delete(remove),
        )
        .route("/api/v1/gdsm/{id}/orders", get(orders))
        .route("/api/v1/gdsm/{id}/maker", get(maker))
        .route("/api/v1/admin/gdsm/{id}/maker", get(admin_maker))
        .route("/api/v1/gdsm/{id}/selection", get(selection_status))
        .route("/api/v1/gdsm/{id}/selection/scan", post(selection_scan))
}

#[derive(Deserialize)]
struct ProfileQuery {
    profile: Option<String>,
    bankroll: Option<Decimal>,
}

/// Without parameters: the config a strategy created without `config` starts with
/// (`paper_strategy_defaults`). With `bankroll` (and optionally
/// `profile=adaptive_maker_inventory`, the only profile): the profile scaled to that
/// bankroll (`gdsm::profiles`). Read-only: the result is applied only when the caller
/// sends it back as `config` on create.
async fn profile(Query(q): Query<ProfileQuery>) -> Result<Json<GdsmConfig>, ApiError> {
    if q.profile
        .as_deref()
        .is_some_and(|name| name != crate::gdsm::profiles::PROFILE_NAME)
    {
        return Err(bad("profile must be adaptive_maker_inventory"));
    }
    let Some(bankroll) = q.bankroll else {
        if q.profile.is_some() {
            return Err(bad("bankroll must be a positive number"));
        }
        return Ok(Json(crate::gdsm::paper_strategy_defaults()));
    };
    if bankroll <= Decimal::ZERO {
        return Err(bad("bankroll must be a positive number"));
    }
    Ok(Json(
        crate::gdsm::profiles::adaptive_maker_inventory_config(bankroll),
    ))
}

async fn admin_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::gdsm::StrategyRow>>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    let rows = list_admin(&state.pool.get()).await.map_err(internal)?;
    Ok(Json(rows))
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::gdsm::StrategyRow>>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_strategies(&state.pool.get(), user.id)
        .await
        .map_err(bad)?;
    Ok(Json(rows))
}

async fn archived_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<crate::gdsm::ArchivedStrategySummary>>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_archived_strategies(&state.pool.get(), user.id)
        .await
        .map_err(bad)?;
    Ok(Json(rows))
}

async fn archived_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let row = get_archived_strategy(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(row))
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateGdsm>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let id = create_strategy(&state.pool.get(), user.id, body)
        .await
        .map_err(bad)?;
    Ok(Json(
        json!({ "id": id, "status": "draft", "execution": "paper" }),
    ))
}

#[derive(Deserialize)]
struct StrategyView {
    live: Option<bool>,
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(view): Query<StrategyView>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let pool = state.pool.get();
    let row = if view.live == Some(true) {
        get_live_strategy(&pool, user.id, id).await
    } else {
        get_strategy(&pool, user.id, id).await
    }
    .map_err(bad)?;
    Ok(Json(row))
}

/// Adaptive maker quoting: settings, slots, per-market pricing decisions, execution
/// quality and result by mechanism. Read-only.
async fn maker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    crate::gdsm::get_maker_summary(&state.pool.get(), Some(user.id), id)
        .await
        .map(Json)
        .map_err(bad)
}

/// The same summary for any strategy, for the admin desk. Read-only.
async fn admin_maker(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let _admin = require_user(&state, &headers, Some("admin"))?;
    crate::gdsm::get_maker_summary(&state.pool.get(), None, id)
        .await
        .map(Json)
        .map_err(bad)
}

async fn patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchGdsm>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    patch_strategy(&state.pool.get(), user.id, id, body)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let status = set_status(&state.pool.get(), user.id, id, true)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "status": status, "execution": "paper" })))
}

async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let status = set_status(&state.pool.get(), user.id, id, false)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "status": status })))
}

async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    delete_strategy(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ListedMarket>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    add_market(&state.pool.get(), user.id, id, body)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, condition)): Path<(Uuid, String)>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    remove_market(&state.pool.get(), user.id, id, &condition)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ScanBody {
    config: Option<GdsmConfig>,
}

#[derive(Deserialize)]
struct SelectionScanBody {
    max_candidates: Option<usize>,
}

#[derive(Deserialize)]
struct OrderPage {
    limit: Option<usize>,
    offset: Option<usize>,
}

/// Persistent order book and capital summary for one strategy.
async fn orders(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(page): Query<OrderPage>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let now = chrono::Utc::now().timestamp();
    let books = Default::default();
    let paginated = page.limit.is_some() || page.offset.is_some();
    let offset = page.offset.unwrap_or(0);
    let limit = page.limit.unwrap_or(100).clamp(1, 500);
    let (mut engine, universe, total) = if paginated {
        let (engine, universe, total) =
            load_engine_order_page(&state.pool.get(), user.id, id, offset, limit)
                .await
                .map_err(bad)?;
        (engine, universe, total)
    } else {
        let (engine, universe) = load_engine_view(&state.pool.get(), user.id, id)
            .await
            .map_err(bad)?;
        let total = engine.orders.len();
        (engine, universe, total)
    };
    let rows = if paginated {
        engine.orders.reverse();
        order_page(&engine, &universe, now, &books, 0, limit)
    } else {
        order_rows(&engine, &universe, now, &books)
    };
    let mut result = json!({
        "orders": rows,
        "capital": capital_summary(&engine),
        "generated_at": now,
    });
    if paginated {
        result["pagination"] = json!({
            "limit": limit, "offset": offset, "total": total,
        });
    }
    Ok(Json(result))
}

async fn selection_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let body = get_selection_status(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(body))
}

async fn selection_scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<SelectionScanBody>,
) -> Result<Json<SelectionScanReport>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let (cfg, persisted) = load_selection_context(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    let ctx = selection_context_from_persisted(cfg, persisted);
    let limits = normalize_scan_limits(body.max_candidates);
    let report = run_strategy_selection_scan(
        &state.cfg.gamma_host,
        &state.cfg.data_api_host,
        &state.polymarket,
        &ctx,
        limits,
    )
    .await;
    Ok(Json(report))
}

async fn scan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ScanBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    let cfg = body.config.unwrap_or_else(paper_10k);
    let markets = scan_gamma(&state.cfg.gamma_host, &cfg)
        .await
        .map_err(internal)?;
    Ok(Json(json!({
        "markets": markets,
        "note": "Metadata filter only. Spread, depth, and a usable book are checked again on each paper tick. Neg-risk markets are excluded. all_binary drops the category tag requirement."
    })))
}

#[derive(Deserialize)]
struct CompareBody {
    bankroll_usd: Decimal,
    config: Option<GdsmConfig>,
    frames: Vec<Vec<MarketSnap>>,
}

async fn compare(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CompareBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    if body.frames.is_empty() {
        return Err(bad(
            "frames are required; GDSM does not invent a historical tape",
        ));
    }
    let cfg = body.config.unwrap_or_else(paper_10k);
    Ok(Json(
        compare_modes(&cfg, body.bankroll_usd, &body.frames).await,
    ))
}
