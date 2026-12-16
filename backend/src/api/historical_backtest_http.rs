use std::path::PathBuf;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::str::FromStr;

use crate::gdsm::{paper_10k, QuoteMode, SimMode};
use crate::historical_backtest::{
    idempotency_key, preflight, refresh_catalog, run_gdsm_v2, synthetic_spec, v2_dataset_id,
    v2_root, write_synthetic_v2_tape, Catalog, Coverage, MarketSpec, RunSpec, STRATEGY_VERSION,
};

use super::{bad, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/historical-backtests/catalog", get(catalog))
        .route("/api/v1/historical-backtests/preflight", post(check))
        .route("/api/v1/historical-backtests/demo", post(demo))
        .route("/api/v1/historical-backtests", get(list).post(run))
        .route("/api/v1/historical-backtests/{id}", get(one))
}

#[derive(Deserialize)]
struct CatalogQuery {
    refresh: Option<bool>,
}

async fn catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CatalogQuery>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    let dir = match capture_dir() {
        Ok(dir) => dir,
        Err(err) => {
            return Ok(Json(
                json!({ "indexed": false, "markets": [], "error": err }),
            ))
        }
    };
    let catalog =
        if query.refresh.unwrap_or(false) || !dir.join("v2").join("catalog.jsonl").is_file() {
            refresh_catalog(&dir).map_err(bad)?
        } else {
            crate::historical_backtest::load_catalog(&dir)
        };
    Ok(Json(
        json!({ "indexed": catalog.indexed, "generated_at_ms": catalog.generated_at_ms, "markets": catalog.markets, "segments": catalog.segments.len() }),
    ))
}

#[derive(Deserialize)]
struct CheckBody {
    markets: Vec<MarketBody>,
    sources: Vec<String>,
    #[serde(default)]
    from_ms: Option<i64>,
    #[serde(default)]
    to_ms: Option<i64>,
}

#[derive(Deserialize, serde::Serialize)]
struct MarketBody {
    condition_id: String,
    yes_token: String,
    no_token: String,
    title: Option<String>,
    end_ts: Option<i64>,
}

async fn check(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CheckBody>,
) -> Result<Json<Value>, ApiError> {
    let _user = require_user(&state, &headers, Some("user"))?;
    let dir = capture_dir().map_err(bad)?;
    let catalog = crate::historical_backtest::load_catalog(&dir);
    let markets = specs(&body.markets)?;
    let coverage = Coverage {
        from_ms: body.from_ms,
        to_ms: body.to_ms,
    };
    Ok(Json(json!(preflight(
        &catalog,
        &markets,
        &body.sources,
        &coverage
    ))))
}

#[derive(Deserialize)]
struct RunBody {
    capital: String,
    fee_bps: Option<i32>,
    slippage_bps: Option<i32>,
    latency_ms: Option<i64>,
    sim_mode: Option<String>,
    #[serde(default)]
    markets: Vec<MarketBody>,
    #[serde(default)]
    sources: Vec<String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
}

async fn run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RunBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let markets = specs(&body.markets)?;
    let coverage = Coverage {
        from_ms: body.from_ms,
        to_ms: body.to_ms,
    };
    // Capture V2 is the only source: `preflight` refuses a V1 source and an absent V2 store.
    let gate = preflight(&Catalog::default(), &markets, &body.sources, &coverage);
    if !gate.ready {
        return Err(bad(gate.reasons.join("; ")));
    }
    let root = v2_root(&body.sources)
        .ok_or_else(|| bad("no Capture V2 store: set CLOB_CAPTURE_DATA_DIR".to_string()))?;
    let spec = run_spec(&body, markets)?;
    let (from_ms, to_ms) = (body.from_ms, body.to_ms);
    let id_root = root.clone();
    let dataset_id = tokio::task::spawn_blocking(move || v2_dataset_id(&id_root, from_ms, to_ms))
        .await
        .map_err(|err| bad(err.to_string()))?
        .map_err(bad)?;
    let shas = vec![dataset_id];
    let key = idempotency_key(&spec, &shas);
    if let Ok(Some(existing)) =
        crate::historical_backtest::find_by_fingerprint(&state.pool.get(), user.id, &key).await
    {
        if existing.status == "completed" {
            return Ok(Json(
                json!({ "id": existing.id, "persisted": true, "report": existing.report }),
            ));
        }
    }
    let run_spec_owned = spec.clone();
    let replay =
        tokio::task::spawn_blocking(move || run_gdsm_v2(&root, &run_spec_owned, from_ms, to_ms))
            .await
            .map_err(|err| bad(err.to_string()))?
            .map_err(bad)?;
    let report = serde_json::to_value(&replay.output.report).unwrap_or(json!({}));
    let persisted = persist(&state, user.id, &key, &body, &shas, &report).await;
    Ok(Json(
        json!({ "persisted": persisted, "report": report, "ledger": "historical_backtest", "source": "capture_v2" }),
    ))
}

async fn demo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RunBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let capital = Decimal::from_str(&body.capital)
        .map_err(|_| bad("capital must be a decimal".to_string()))?;
    let dir = std::env::temp_dir().join(format!("hist-demo-{}", uuid::Uuid::new_v4()));
    let spec = synthetic_spec(capital, body.fee_bps.unwrap_or(0));
    let demo_dir = dir.clone();
    let replay = tokio::task::spawn_blocking(move || {
        let root = write_synthetic_v2_tape(&demo_dir)?;
        run_gdsm_v2(&root, &spec, None, None)
    })
    .await
    .map_err(|err| bad(err.to_string()))?;
    let _ = std::fs::remove_dir_all(&dir);
    let output = replay.map_err(bad)?.output;
    let report = serde_json::to_value(&output.report).unwrap_or(json!({}));
    let key = format!(
        "synthetic:{STRATEGY_VERSION}:{}:{}",
        capital,
        body.fee_bps.unwrap_or(0)
    );
    let persisted = persist(&state, user.id, &key, &body, &["synthetic".into()], &report).await;
    Ok(Json(
        json!({ "persisted": persisted, "dataset": "synthetic", "report": report, "ledger": "historical_backtest" }),
    ))
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    match crate::historical_backtest::get_run(&state.pool.get(), user.id, id).await {
        Ok(Some(row)) => Ok(Json(json!(row))),
        Ok(None) => Err(ApiError(StatusCode::NOT_FOUND, "backtest not found".into())),
        Err(err) => Err(bad(err)),
    }
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    match crate::historical_backtest::list_runs(&state.pool.get(), user.id).await {
        Ok(rows) => Ok(Json(json!(rows))),
        Err(err) => Ok(Json(json!({ "runs": [], "error": err }))),
    }
}

fn specs(markets: &[MarketBody]) -> Result<Vec<MarketSpec>, ApiError> {
    markets
        .iter()
        .map(|market| {
            let end_ts = market
                .end_ts
                .ok_or_else(|| bad(format!("{} needs an explicit end_ts", market.condition_id)))?;
            if market.yes_token.is_empty()
                || market.no_token.is_empty()
                || market.yes_token == market.no_token
            {
                return Err(bad(format!(
                    "{} needs two different YES and NO token ids",
                    market.condition_id
                )));
            }
            Ok(MarketSpec {
                condition_id: market.condition_id.clone(),
                yes_token: market.yes_token.clone(),
                no_token: market.no_token.clone(),
                title: market
                    .title
                    .clone()
                    .unwrap_or_else(|| market.condition_id.clone()),
                event_group: market.condition_id.clone(),
                end_ts,
                tags: vec![],
            })
        })
        .collect()
}

fn run_spec(body: &RunBody, markets: Vec<MarketSpec>) -> Result<RunSpec, ApiError> {
    let capital = Decimal::from_str(&body.capital)
        .map_err(|_| bad("capital must be a decimal".to_string()))?;
    if capital <= Decimal::ZERO {
        return Err(bad("capital must be positive".to_string()));
    }
    let mut config = paper_10k();
    config.all_binary = true;
    config.fee_bps = body.fee_bps.unwrap_or(0);
    config.max_daily_loss_usd = Decimal::ZERO;
    let sim_mode = match body.sim_mode.as_deref() {
        Some("optimistic") => SimMode::Optimistic,
        _ => SimMode::Conservative,
    };
    Ok(RunSpec {
        capital,
        markets,
        quote_mode: QuoteMode::Simultaneous,
        sim_mode,
        config,
        slippage_bps: body.slippage_bps.unwrap_or(0),
        latency_ms: body.latency_ms.unwrap_or(0),
        max_steps: None,
        integrity_mode: crate::historical_backtest::ReplayIntegrityMode::GapAware,
    })
}

async fn persist(
    state: &AppState,
    user: uuid::Uuid,
    key: &str,
    body: &RunBody,
    segments: &[String],
    report: &Value,
) -> bool {
    let config = json!({
        "capital": body.capital,
        "fee_bps": body.fee_bps,
        "slippage_bps": body.slippage_bps,
        "latency_ms": body.latency_ms,
        "sim_mode": body.sim_mode,
        "sources": body.sources,
        "from_ms": body.from_ms,
        "to_ms": body.to_ms,
        "markets": body.markets,
    });
    let segments = json!(segments);
    let Ok(id) =
        crate::historical_backtest::start_run(&state.pool.get(), user, key, &config, &segments)
            .await
    else {
        return false;
    };
    crate::historical_backtest::finish_run(
        &state.pool.get(),
        user,
        id,
        "completed",
        Some(report),
        None,
    )
    .await
    .is_ok()
}

fn capture_dir() -> Result<PathBuf, String> {
    crate::clob_capture::resolve_capture_dir(None)
}
