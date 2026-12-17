use std::path::PathBuf;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::str::FromStr;

use crate::gdsm::{paper_10k, QuoteMode, SimMode};
use crate::historical_backtest::HistoricalReport;
use crate::historical_backtest::{
    load_catalog, preflight, refresh_catalog, Coverage, EventFilter, MarketSpec,
};
use crate::historical_replay::{
    assess_run_health, build_analytics_report, count_decisions, create_or_get_active_run,
    delete_run, get_run, list_decisions, list_journal, list_runs_page, normalize_bulk_ids,
    normalize_page_query, pagination_meta, patch_run, set_user_status, BulkDeleteReport,
    CreateRunOptions, DeleteOutcome, RunHealthInput, DEFAULT_LOCK_STALE_SECS, MAX_BULK_DELETE,
};
use crate::historical_replay::{fingerprint_from_catalog, ReplayLimits};

use super::{bad, require_user, ApiError, AppState};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/historical-replay/datasets", get(datasets))
        .route("/api/v1/historical-replay/preflight", post(check))
        .route("/api/v1/historical-replay", get(list).post(create))
        .route("/api/v1/historical-replay/launch", post(launch))
        .route("/api/v1/historical-replay/bulk-delete", post(bulk_delete))
        .route(
            "/api/v1/historical-replay/{id}",
            get(one).patch(update).delete(delete_one),
        )
        .route("/api/v1/historical-replay/{id}/status", get(status))
        .route("/api/v1/historical-replay/{id}/ready", post(ready))
        .route("/api/v1/historical-replay/{id}/run", post(run))
        .route("/api/v1/historical-replay/{id}/pause", post(pause))
        .route("/api/v1/historical-replay/{id}/resume", post(resume))
        .route("/api/v1/historical-replay/{id}/stop", post(stop))
        .route("/api/v1/historical-replay/{id}/journal", get(journal))
        .route("/api/v1/historical-replay/{id}/decisions", get(decisions))
        .route(
            "/api/v1/historical-replay/{id}/decisions/export",
            get(export_decisions),
        )
        .route("/api/v1/historical-replay/{id}/analytics", get(analytics))
        .route(
            "/api/v1/historical-replay/{id}/analytics/timeline",
            get(analytics_timeline),
        )
}

// Catalog scans and range preflight read Parquet synchronously. Bound their
// concurrency and keep them off the async runtime serving health and GDSM.
async fn archive_task<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    static ARCHIVE_SCAN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let permit = ARCHIVE_SCAN.acquire().await.map_err(|err| bad(err.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = task();
        // An archive scan allocates and frees in bulk; do not keep those pages resident
        // in the process that also serves health checks and trading views.
        crate::historical_replay::release_retained_memory();
        result
    })
    .await
    .map_err(|err| bad(err.to_string()))?
}

#[derive(Deserialize)]
struct DatasetQuery {
    refresh: Option<bool>,
    limit: Option<usize>,
}

async fn datasets(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DatasetQuery>,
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
    let limit = query.limit.unwrap_or(200);
    let refresh = query.refresh.unwrap_or(false);
    let needs_index = !dir.join("v2").join("catalog.jsonl").is_file();
    let mut refresh_scheduled = false;
    if refresh || needs_index {
        let dir_bg = dir.clone();
        refresh_scheduled = true;
        tokio::task::spawn_blocking(move || {
            if let Err(err) = refresh_catalog(&dir_bg) {
                tracing::warn!(error = %err, "background catalog refresh failed");
            }
        });
    }
    let catalog = archive_task(move || Ok(load_catalog(&dir))).await?;
    let markets: Vec<Value> = catalog
        .markets
        .values()
        .take(limit)
        .map(|entry| {
            json!({
                "condition_id": entry.condition_id,
                "events": entry.events,
                "segments": entry.segments,
                "gaps": entry.gaps,
                "manifest_gaps": entry.manifest_gaps,
                "min_ts_ms": entry.min_ts_ms,
                "max_ts_ms": entry.max_ts_ms,
                "l2_ready": entry.l2_ready,
                "manifest_ok": entry.manifest_ok,
                "tokens": entry.tokens,
                "providers": entry.providers,
            })
        })
        .collect();
    Ok(Json(json!({
        "indexed": catalog.indexed,
        "markets": markets,
        "refresh_scheduled": refresh_scheduled,
    })))
}

#[derive(Deserialize)]
struct CheckBody {
    markets: Vec<MarketBody>,
    #[serde(default)]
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
    let markets = specs(&body.markets)?;
    let coverage = Coverage {
        from_ms: body.from_ms,
        to_ms: body.to_ms,
    };
    let mut filter = EventFilter::default();
    filter.from_ms = body.from_ms;
    filter.to_ms = body.to_ms;
    filter.conditions = markets
        .iter()
        .map(|market| market.condition_id.clone())
        .collect();
    if !body.sources.is_empty() {
        filter.providers = body
            .sources
            .iter()
            .filter_map(|source| source.split('/').next().map(str::to_string))
            .collect();
    }
    let (catalog, validation, mut preflight) = archive_task(move || {
        let catalog = load_catalog(&dir);
        let validation = crate::historical_backtest::validate_for_replay(
            &dir, &catalog, &filter, &markets,
        );
        let preflight = preflight(&catalog, &markets, &body.sources, &coverage);
        Ok((catalog, validation, preflight))
    }).await?;
    if !validation.ready {
        preflight.ready = false;
        preflight.reasons.push(validation.failure_summary());
    }
    // Stored integrity verdicts for the same scope: a segment the archive already knows
    // to be damaged must be visible here, before a run is queued. No hashing involved.
    let mut integrity_value = json!(null);
    if validation.ready {
        let paths: Vec<String> = validation
            .scoped_meta
            .iter()
            .map(|meta| meta.path.clone())
            .collect();
        let states =
            crate::historical_data::integrity::scoped_file_states(&state.pool.get(), &paths)
                .await
                .map_err(bad)?;
        let mut scope_gate = if states.archive_ever_checked {
            crate::historical_data::integrity::evaluate_scoped_files(
                &validation.scoped_meta,
                &states.files,
            )
        } else {
            crate::historical_data::integrity::ScopedIntegrityGate::not_checked()
        };
        if !scope_gate.passes() {
            let mut market_by_path: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for meta in &validation.scoped_meta {
                if let Some(segment) = catalog.segments.get(&meta.path) {
                    if let Some(contribution) = segment.contributions.first() {
                        market_by_path
                            .entry(meta.path.clone())
                            .or_insert_with(|| contribution.condition_id.clone());
                    }
                }
            }
            scope_gate.annotate_markets(&market_by_path);
            preflight.ready = false;
            preflight.reasons.push(scope_gate.failure());
        }
        integrity_value = json!({
            "archive_checked": !scope_gate.never_checked,
            "verified_files": scope_gate.verified,
            "unverified_files": scope_gate.unverified,
            "blocked": scope_gate.blocked.len(),
            "blockers": scope_gate
                .blocked
                .iter()
                .map(|blocker| json!({
                    "path": blocker.path,
                    "market": blocker.market,
                    "status": blocker.status,
                    "detail": blocker.detail,
                }))
                .collect::<Vec<_>>(),
        });
    }
    let mut value = json!(preflight);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("catalog_validation".into(), validation.to_json());
        obj.insert("integrity".into(), integrity_value);
    }
    Ok(Json(value))
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    capital: Option<String>,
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
    markets: Vec<MarketBody>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    from_ms: Option<i64>,
    #[serde(default)]
    to_ms: Option<i64>,
    #[serde(default)]
    playback_speed: Option<String>,
    #[serde(default)]
    speed_factor: Option<f64>,
    #[serde(default)]
    replay_integrity_mode: Option<String>,
    #[serde(default)]
    batch_steps: Option<usize>,
}

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let config = build_config(&body)?;
    // Draft intent: reuse an active run with the same config instead of inserting a twin.
    let outcome = create_or_get_active_run(
        &state.pool.get(),
        user.id,
        &config,
        CreateRunOptions::default(),
    )
    .await
    .map_err(bad)?;
    let message = if outcome.existing {
        format!("Replay already exists ({})", outcome.status)
    } else {
        "Replay draft created".into()
    };
    Ok(Json(json!({
        "id": outcome.id,
        "status": outcome.status,
        "existing": outcome.existing,
        "created": !outcome.existing,
        "message": message,
    })))
}

async fn launch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let config = build_config(&body)?;
    ReplayLimits::from_env()
        .validate_config(&config)
        .map_err(bad)?;
    let tape_fingerprint = ready_fingerprint(config.clone()).await?;
    // Single atomic step: create-or-reuse plus queue. Concurrent identical
    // submissions converge on one row; the database unique index is the backstop.
    let outcome = create_or_get_active_run(
        &state.pool.get(),
        user.id,
        &config,
        CreateRunOptions {
            queue_now: true,
            tape_fingerprint: Some(&tape_fingerprint),
        },
    )
    .await
    .map_err(bad)?;
    let status = outcome.status.clone();
    let message = if outcome.existing {
        match status.as_str() {
            "running" => "Replay already exists and is running".to_string(),
            "ready" => "Replay already queued".to_string(),
            "paused" => "Replay already exists (paused); resume it from Runs".to_string(),
            _ => format!("Replay already exists ({status})"),
        }
    } else {
        "Replay submitted successfully".to_string()
    };
    Ok(Json(json!({
        "id": outcome.id,
        "status": status,
        "existing": outcome.existing,
        "created": !outcome.existing,
        "queued": status == "ready" || status == "running",
        "fingerprint": tape_fingerprint,
        "message": message,
    })))
}

#[derive(Deserialize)]
struct ListQuery {
    page: Option<i64>,
    page_size: Option<i64>,
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let page = normalize_page_query(query.page, query.page_size)
        .map_err(|message| ApiError(StatusCode::BAD_REQUEST, message.into()))?;
    let result = list_runs_page(&state.pool.get(), user.id, page.page, page.page_size)
        .await
        .map_err(bad)?;
    Ok(Json(json!({
        "runs": result.rows,
        "pagination": pagination_meta(page, result.total),
    })))
}

/// `DELETE /api/v1/historical-replay/{id}` — remove one finished run.
///
/// 404 when the run does not exist for this user, 409 while it is `ready`/`running`/`paused`
/// (the caller must stop it first; deletion never cancels a job).
async fn delete_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    match delete_run(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?
    {
        DeleteOutcome::Deleted { status } => Ok(Json(json!({
            "ok": true,
            "deleted": true,
            "id": id,
            "status": status,
        }))),
        DeleteOutcome::NotFound => Err(ApiError(StatusCode::NOT_FOUND, "replay not found".into())),
        DeleteOutcome::Active { status } => Err(ApiError(
            StatusCode::CONFLICT,
            format!("replay is {status}; stop it before deleting"),
        )),
    }
}

#[derive(Deserialize)]
struct BulkDeleteBody {
    #[serde(default)]
    ids: Vec<String>,
}

/// `POST /api/v1/historical-replay/bulk-delete` — delete several finished runs.
///
/// Each id is deleted in its own transaction, so one rejection never rolls back the others and
/// never leaves a half-deleted row (the cascade is atomic per run). The response reports
/// exactly which ids were deleted and why the rest were not. Batch limit: [`MAX_BULK_DELETE`].
async fn bulk_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BulkDeleteBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.ids.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "ids must contain at least one replay id".into(),
        ));
    }
    if body.ids.len() > MAX_BULK_DELETE {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!(
                "at most {MAX_BULK_DELETE} replays can be deleted per request (got {})",
                body.ids.len()
            ),
        ));
    }
    let selection = normalize_bulk_ids(&body.ids);
    let mut report = BulkDeleteReport::new(body.ids.len());
    report.duplicates = selection.duplicates;
    for invalid in &selection.invalid {
        report.push_invalid(invalid);
    }
    for id in selection.ids {
        match delete_run(&state.pool.get(), user.id, id).await {
            Ok(outcome) => report.push_outcome(id, outcome),
            Err(err) => report.push_failed(id, err),
        }
    }
    Ok(Json(json!(report)))
}

async fn one(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    match get_run(&state.pool.get(), user.id, id).await {
        Ok(Some(row)) => Ok(Json(json!(row))),
        Ok(None) => Err(ApiError(StatusCode::NOT_FOUND, "replay not found".into())),
        Err(err) => Err(bad(err)),
    }
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let row = get_run(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "replay not found".into()))?;
    let stale_secs: i64 = std::env::var("GDSM_REPLAY_LOCK_STALE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_LOCK_STALE_SECS);
    let last_progress_at = row
        .progress
        .get("last_progress_at")
        .or_else(|| row.progress.get("last_checkpoint_at"))
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|ts| ts.with_timezone(&Utc));
    let health = assess_run_health(RunHealthInput {
        status: &row.status,
        locked_at: row.locked_at,
        last_progress_at,
        now: Utc::now(),
        stale_secs,
    });
    Ok(Json(json!({
        "id": row.id,
        "status": row.status,
        "progress": row.progress,
        "error": row.error,
        "worker_id": row.worker_id,
        "locked_at": row.locked_at,
        "started_at": row.started_at,
        "finished_at": row.finished_at,
        "stalled": health.stalled,
        "worker_active": health.worker_active,
        "health": health.health.as_str(),
        "heartbeat_age_seconds": health.heartbeat_age_seconds,
        "progress_age_seconds": health.progress_age_seconds,
        "stale_after_seconds": health.stale_after_seconds,
    })))
}

async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Json(body): Json<CreateBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let existing = get_run(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "replay not found".into()))?;
    if existing.status == "running" {
        return Err(bad(
            "cannot edit the configuration of a running replay; pause or stop it first",
        ));
    }
    let config = build_config(&body)?;
    // store::patch_run re-derives config_fingerprint so idempotency follows the edit.
    patch_run(&state.pool.get(), user.id, id, None, Some(&config), None)
        .await
        .map_err(bad)?;
    Ok(Json(json!({ "ok": true })))
}

async fn ready(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let row = get_run(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "replay not found".into()))?;
    ReplayLimits::from_env()
        .validate_config(&row.config)
        .map_err(bad)?;
    let fingerprint = ready_fingerprint(row.config).await?;
    patch_run(
        &state.pool.get(),
        user.id,
        id,
        Some("ready"),
        None,
        Some(&fingerprint),
    )
    .await
    .map_err(bad)?;
    Ok(Json(
        json!({ "status": "ready", "fingerprint": fingerprint }),
    ))
}

async fn run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = set_user_status(
        &state.pool.get(),
        user.id,
        id,
        &["draft", "ready", "paused"],
        "ready",
    )
    .await
    .map_err(bad)?;
    if !ok {
        return Err(bad("run is not in a startable state"));
    }
    Ok(Json(json!({ "status": "ready", "queued": true })))
}

async fn pause(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = set_user_status(&state.pool.get(), user.id, id, &["running"], "paused")
        .await
        .map_err(bad)?;
    if !ok {
        return Err(bad("only a running replay can pause"));
    }
    Ok(Json(json!({ "status": "paused" })))
}

async fn resume(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = set_user_status(&state.pool.get(), user.id, id, &["paused"], "ready")
        .await
        .map_err(bad)?;
    if !ok {
        return Err(bad("only a paused replay can resume"));
    }
    Ok(Json(json!({ "status": "ready" })))
}

async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let ok = set_user_status(
        &state.pool.get(),
        user.id,
        id,
        &["running", "paused", "ready"],
        "stopped",
    )
    .await
    .map_err(bad)?;
    if !ok {
        return Err(bad("replay is not running"));
    }
    Ok(Json(json!({ "status": "stopped" })))
}

#[derive(Deserialize)]
struct JournalQuery {
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn journal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<JournalQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_journal(
        &state.pool.get(),
        user.id,
        id,
        query.after.unwrap_or(-1),
        query.limit.unwrap_or(200).min(500),
    )
    .await
    .map_err(bad)?;
    Ok(Json(
        json!({ "items": rows.iter().map(|(step, ts, payload)| json!({"step_index": step, "event_ts": ts, "payload": payload})).collect::<Vec<_>>() }),
    ))
}

fn build_config(body: &CreateBody) -> Result<Value, ApiError> {
    let markets: Vec<Value> = body
        .markets
        .iter()
        .map(|market| {
            Ok(json!({
                "condition_id": market.condition_id,
                "yes_token": market.yes_token,
                "no_token": market.no_token,
                "title": market.title,
                "end_ts": market.end_ts.ok_or_else(|| bad(format!("{} needs end_ts", market.condition_id)))?,
            }))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(json!({
        "capital": body.capital.clone().unwrap_or_else(|| "1000".into()),
        "fee_bps": body.fee_bps,
        "slippage_bps": body.slippage_bps,
        "latency_ms": body.latency_ms,
        "sim_mode": body.sim_mode,
        "quote_mode": body.quote_mode,
        "markets": markets,
        // An empty list selects Capture V2, the only replay source.
        "sources": body.sources.clone(),
        "from_ms": body.from_ms,
        "to_ms": body.to_ms,
        "playback_speed": body.playback_speed.clone().unwrap_or_else(|| "max".into()),
        "speed_factor": body.speed_factor.unwrap_or(10.0),
        "replay_integrity_mode": body.replay_integrity_mode.clone().unwrap_or_else(|| "gap_aware".into()),
        "batch_steps": body.batch_steps,
    }))
}

async fn ready_fingerprint(config: Value) -> Result<String, ApiError> {
    archive_task(move || {
        let dir = capture_dir().map_err(bad)?;
        let catalog = load_catalog(&dir);
        let body: CreateBody =
            serde_json::from_value(config).map_err(|err| bad(err.to_string()))?;
        let markets = specs(&body.markets)?;
        let coverage = Coverage {
            from_ms: body.from_ms,
            to_ms: body.to_ms,
        };
        let gate = preflight(&catalog, &markets, &body.sources, &coverage);
        if !gate.ready {
            return Err(bad(gate.reasons.join("; ")));
        }
        fingerprint_for_config(&catalog, &body, markets)
    }).await
}

fn fingerprint_for_config(
    catalog: &crate::historical_backtest::Catalog,
    body: &CreateBody,
    markets: Vec<MarketSpec>,
) -> Result<String, ApiError> {
    let mut filter = EventFilter::default();
    filter.from_ms = body.from_ms;
    filter.to_ms = body.to_ms;
    filter.conditions = markets
        .iter()
        .map(|market| market.condition_id.clone())
        .collect();
    let spec = run_spec_from_body(body, markets)?;
    fingerprint_from_catalog(catalog, &spec, &filter).map_err(bad)
}

fn run_spec_from_body(
    body: &CreateBody,
    markets: Vec<MarketSpec>,
) -> Result<crate::historical_backtest::RunSpec, ApiError> {
    let capital = Decimal::from_str(body.capital.as_deref().unwrap_or("10000"))
        .map_err(|_| bad("capital must be a decimal"))?;
    let config =
        crate::historical_replay::apply_replay_gdsm_defaults(paper_10k(), false, body.fee_bps);
    let sim_mode = match body.sim_mode.as_deref() {
        Some("optimistic") => SimMode::Optimistic,
        _ => SimMode::Conservative,
    };
    let quote_mode = match body.quote_mode.as_deref() {
        Some("asymmetric") => QuoteMode::Asymmetric,
        Some("sequential") => QuoteMode::Sequential,
        Some("hybrid") => QuoteMode::Hybrid,
        _ => QuoteMode::Simultaneous,
    };
    Ok(crate::historical_backtest::RunSpec {
        capital,
        markets,
        quote_mode,
        sim_mode,
        config,
        slippage_bps: body.slippage_bps.unwrap_or(0),
        latency_ms: body.latency_ms.unwrap_or(0),
        max_steps: None,
        integrity_mode: crate::historical_backtest::ReplayIntegrityMode::parse(
            body.replay_integrity_mode.as_deref(),
        ),
    })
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

#[derive(Deserialize)]
struct DecisionQuery {
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    action_prefix: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

async fn decisions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<DecisionQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let limit = query.limit.unwrap_or(200).min(500);
    let rows = list_decisions(
        &state.pool.get(),
        user.id,
        id,
        query.action.as_deref(),
        query.action_prefix.as_deref(),
        query.q.as_deref(),
        query.after.unwrap_or(-1),
        limit,
    )
    .await
    .map_err(bad)?;
    let total = count_decisions(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?;
    Ok(Json(json!({
        "items": rows.iter().map(|(decision_id, action, step_index, historical_ts, payload)| json!({
            "decision_id": decision_id,
            "action": action,
            "step_index": step_index,
            "historical_ts": historical_ts,
            "payload": payload,
        })).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "after": query.after.unwrap_or(-1),
    })))
}

async fn analytics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let row = get_run(&state.pool.get(), user.id, id)
        .await
        .map_err(bad)?
        .ok_or_else(|| bad("replay not found"))?;
    if let Some(snapshot) = row.analytics_report {
        return Ok(Json(snapshot));
    }
    let report_val = row.report.ok_or_else(|| bad("replay has no report yet"))?;
    let historical: HistoricalReport =
        serde_json::from_value(report_val).map_err(|err| bad(err.to_string()))?;
    let summary = row.audit_summary.unwrap_or(json!({}));
    let snapshot = build_analytics_report(&historical, &row.progress, &summary, &[]);
    Ok(Json(snapshot))
}

fn timeline_filter(action: &str, filter: &str) -> bool {
    match filter {
        "all" | "" => true,
        "bid" => action.starts_with("PLACE_BID"),
        "fill" => action.starts_with("FILL_") || action.starts_with("REJECT_FILL"),
        "merge" => action.starts_with("MERGE"),
        "cancel" => action.starts_with("CANCEL_"),
        "hold" => action == "HOLD",
        "reject" => action == "REJECT" || action.starts_with("REJECT_"),
        "risk" => {
            action.starts_with("REGIME_")
                || action.starts_with("REJECT_QUOTE_")
                || action == "MERGE_REJECT"
        }
        "data" => action.starts_with("REGIME_DATA") || action == "REJECT",
        _ => action.contains(filter),
    }
}

async fn analytics_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<DecisionQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let filter = query.action_prefix.as_deref().unwrap_or("all");
    let limit = query.limit.unwrap_or(100).min(500);
    let rows = list_decisions(
        &state.pool.get(),
        user.id,
        id,
        query.action.as_deref(),
        None,
        query.q.as_deref(),
        query.after.unwrap_or(-1),
        limit.saturating_mul(2),
    )
    .await
    .map_err(bad)?;
    let items: Vec<Value> = rows
        .iter()
        .filter(|(_, action, _, _, _)| timeline_filter(action, filter))
        .take(limit as usize)
        .map(
            |(decision_id, action, step_index, historical_ts, payload)| {
                json!({
                    "decision_id": decision_id,
                    "step_index": step_index,
                    "historical_ts": historical_ts,
                    "action": action,
                    "reason": payload.get("decision_reason"),
                    "condition_id": payload.get("condition_id"),
                    "pnl_delta": payload.get("pnl_delta"),
                    "triggers": payload.get("triggers"),
                    "order_id": payload.get("related_order_id")
                        .or_else(|| payload.get("execution").and_then(|e| e.get("order_id"))),
                })
            },
        )
        .collect();
    Ok(Json(json!({
        "items": items,
        "filter": filter,
        "after": query.after.unwrap_or(-1),
        "limit": limit,
    })))
}

async fn export_decisions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<DecisionQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = list_decisions(
        &state.pool.get(),
        user.id,
        id,
        query.action.as_deref(),
        query.action_prefix.as_deref(),
        query.q.as_deref(),
        -1,
        10_000,
    )
    .await
    .map_err(bad)?;
    if query.format.as_deref() == Some("csv") {
        let mut lines = vec![
            "decision_id,action,step_index,historical_ts,condition_id,order_id,reason,pnl_realized,trigger_kinds".to_string(),
        ];
        for (decision_id, action, step_index, historical_ts, payload) in rows {
            let condition = payload
                .get("condition_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let reason = payload
                .get("decision_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let order_id = payload
                .get("related_order_id")
                .or_else(|| payload.get("execution").and_then(|e| e.get("order_id")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let pnl = payload
                .get("pnl_delta")
                .and_then(|v| v.get("realized"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let triggers = payload
                .get("triggers")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|row| row.get("kind").and_then(|k| k.as_str()))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .unwrap_or_default();
            lines.push(format!(
                "{},{},{},{},{},{},\"{}\",{},\"{}\"",
                decision_id,
                action,
                step_index,
                historical_ts,
                condition,
                order_id,
                reason.replace('"', "'"),
                pnl,
                triggers.replace('"', "'")
            ));
        }
        return Ok(Json(json!({ "format": "csv", "body": lines.join("\n") })));
    }
    Ok(Json(json!({ "format": "json", "items": rows })))
}

fn capture_dir() -> Result<PathBuf, String> {
    crate::clob_capture::resolve_capture_dir(None)
}
