//! Trading Control Center, reconciliation, positions risk, safe deployment and the manual
//! residual pages. Mode changes themselves live in `account_control.rs`.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::account_control::set_account_state;
use super::{bad, internal, load_account, require_user, ApiError, AppState};
use crate::db::begin_as;
use crate::gdsm::residuals::{self, ActionError, ActionRequest, ResidualFilter};
use crate::trading_control::{TradingControlState, STATE_NORMAL, STATE_SOFT_CLOSE};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/trading-control-center", get(control_center))
        .route("/api/v1/accounts/{id}/reconcile", post(reconcile_now))
        .route(
            "/api/v1/accounts/{id}/positions-risk",
            get(account_positions_risk),
        )
        .route(
            "/api/v1/accounts/{id}/hard-close-operations",
            get(list_operations),
        )
        .route("/api/v1/positions-risk", get(all_positions_risk))
        .route("/api/v1/deployment/readiness", get(deployment_readiness))
        .route("/api/v1/deployment/prepare", post(deployment_prepare))
        .route("/api/v1/residuals", get(residual_list))
        .route("/api/v1/residuals/{id}", get(residual_detail))
        .route(
            "/api/v1/residuals/{id}/actions",
            get(residual_actions).post(residual_execute),
        )
        .route("/api/v1/residuals/{id}/preview", post(residual_preview))
}

fn action_error(e: ActionError) -> ApiError {
    match e {
        ActionError::BadRequest(m) => bad(m),
        ActionError::NotFound => ApiError(StatusCode::NOT_FOUND, "residual not found".into()),
        ActionError::Conflict(m) => ApiError(StatusCode::CONFLICT, m),
        ActionError::Internal(m) => internal(m),
    }
}

fn not_found_or_internal(e: String) -> ApiError {
    if e.contains("not found") {
        ApiError(StatusCode::NOT_FOUND, e)
    } else {
        internal(e)
    }
}

// ---------------------------------------------------------------------------
// Trading Control Center
// ---------------------------------------------------------------------------

type AccountRow = (
    Uuid,
    String,
    String,
    String,
    bool,
    Option<String>,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<String>,
);

async fn account_rows(
    state: &AppState,
    user_id: Uuid,
) -> Result<(Vec<AccountRow>, Vec<Value>, bool), ApiError> {
    let mut tx = begin_as(&state.pool.get(), Some(user_id), "user")
        .await
        .map_err(internal)?;
    let accounts: Vec<AccountRow> = sqlx::query_as(
        "SELECT a.id, a.name, a.operating_mode, a.trading_control_state, a.emergency_stop,
                a.trading_control_reason, a.trading_control_changed_at, u.email
         FROM trading_accounts a LEFT JOIN users u ON u.id = a.trading_control_changed_by
         WHERE a.user_id = $1 ORDER BY a.created_at",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    let runtime: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'account_id', trading_account_id, 'observed_state', observed_state,
            'observed_control', observed_control, 'observed_at', observed_at,
            'worker_instance', worker_instance, 'worker_version', worker_version,
            'live_orders', live_orders, 'live_buy_orders', live_buy_orders,
            'pending_cancels', pending_cancels, 'reconciliation_status', reconciliation_status,
            'reconciled_at', reconciled_at, 'reconciled_by_instance', reconciled_by_instance,
            'reconciliation_failures', reconciliation->'failures')
         FROM account_trading_runtime WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    let kill = crate::gdsm::control::global_kill(&mut tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok((accounts, runtime, kill))
}

fn mode_label(state: &str, global_kill: bool) -> &'static str {
    if global_kill {
        return "EMERGENCY_STOP";
    }
    match TradingControlState::parse(state) {
        Some(TradingControlState::Normal) => "RUN",
        Some(TradingControlState::SoftClose) => "SOFT_CLOSE",
        Some(TradingControlState::KillSwitch) => "EMERGENCY_STOP",
        Some(TradingControlState::HardCloseInProgress) => "HARD_CLOSE",
        Some(TradingControlState::HardCloseCompleted) => "HARD_CLOSE_COMPLETED",
        Some(TradingControlState::HardClosePartial) => "HARD_CLOSE_PARTIAL",
        None => "EMERGENCY_STOP",
    }
}

async fn control_center(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let (accounts, runtime, kill) = account_rows(&state, user.id).await?;
    let pool = state.pool.get();
    let mut tx = begin_as(&pool, Some(user.id), "user")
        .await
        .map_err(internal)?;
    let gdsm: Vec<(Uuid, i64, i64, Decimal, Decimal)> = sqlx::query_as(
        "SELECT trading_account_id,
                COUNT(*) FILTER (WHERE deleted_at IS NULL),
                COUNT(*) FILTER (WHERE deleted_at IS NULL AND status = 'running'),
                COALESCE(SUM(invested_capital_usd) FILTER (WHERE deleted_at IS NULL), 0),
                COALESCE(SUM(realized_pnl_usd) FILTER (WHERE deleted_at IS NULL), 0)
         FROM gdsm_strategies WHERE user_id = $1 GROUP BY trading_account_id",
    )
    .bind(user.id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    let residual_counts: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "SELECT trading_account_id, COUNT(*) FILTER (WHERE status <> 'resolved'),
                COUNT(*) FILTER (WHERE status = 'needs_attention')
         FROM gdsm_residuals WHERE user_id = $1 GROUP BY trading_account_id",
    )
    .bind(user.id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    let ops: Vec<(Uuid, Uuid, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "SELECT DISTINCT ON (trading_account_id) trading_account_id, id, status, created_at
         FROM hard_close_operations WHERE user_id = $1 AND strategy_id IS NULL
         ORDER BY trading_account_id, created_at DESC",
    )
    .bind(user.id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let lease = crate::worker_lease::current_holder(&pool, crate::worker_lease::TRADING_LEASE)
        .await
        .map_err(internal)?;
    let now = chrono::Utc::now();
    let worker = lease.as_ref().map(|l| {
        json!({
            "instance_id": l.instance_id,
            "version": l.version,
            "hostname": l.hostname,
            "heartbeat_at": l.heartbeat_at,
            "expires_at": l.expires_at,
            "released": l.released_at.is_some(),
            "alive": l.released_at.is_none() && l.expires_at > now,
        })
    });
    let out: Vec<Value> = accounts
        .into_iter()
        .map(|(id, name, mode, st, estop, reason, changed_at, changed_by)| {
            let parsed = TradingControlState::parse(&st);
            let rt = runtime
                .iter()
                .find(|r| r["account_id"] == json!(id))
                .cloned();
            let g = gdsm.iter().find(|g| g.0 == id);
            let r = residual_counts.iter().find(|r| r.0 == id);
            let op = ops.iter().find(|o| o.0 == id);
            json!({
                "id": id,
                "name": name,
                "operating_mode": mode,
                "trading_control_state": st,
                "mode": mode_label(&st, kill),
                "emergency_stop": estop,
                "reduce_only": parsed.map(|p| p.blocks_buy() && !p.blocks_all_trading()).unwrap_or(false),
                "blocks_buy": kill || parsed.map(|p| p.blocks_buy()).unwrap_or(true),
                "blocks_all_trading": kill || parsed.map(|p| p.blocks_all_trading()).unwrap_or(true),
                "resume_requires_confirmation": parsed.map(crate::trading_control::resume_requires_confirmation).unwrap_or(true),
                "reason": reason,
                "changed_at": changed_at,
                "changed_by": changed_by,
                "runtime": rt,
                "gdsm": {
                    "strategies": g.map(|g| g.1).unwrap_or(0),
                    "running": g.map(|g| g.2).unwrap_or(0),
                    "invested_usd": g.map(|g| g.3).unwrap_or_default(),
                    "realized_pnl_usd": g.map(|g| g.4).unwrap_or_default(),
                },
                "residuals": {
                    "open": r.map(|r| r.1).unwrap_or(0),
                    "needs_attention": r.map(|r| r.2).unwrap_or(0),
                },
                "last_hard_close": op.map(|o| json!({ "id": o.1, "status": o.2, "created_at": o.3 })),
            })
        })
        .collect();
    Ok(Json(json!({
        "global_kill_switch": kill,
        "worker": worker,
        "accounts": out,
        "live_trading_enabled": false,
        "note": "PAPER trading only. Live order submission is disabled (CONFIRM_LIVE_TRADING=false).",
    })))
}

async fn reconcile_now(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rec = crate::gdsm::control::reconcile_account(&state.pool.get(), Some(user.id), "user", id)
        .await
        .map_err(not_found_or_internal)?;
    Ok(Json(serde_json::to_value(rec).map_err(internal)?))
}

async fn account_positions_risk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let v = crate::gdsm::risk::positions_risk(&state.pool.get(), user.id, Some(id))
        .await
        .map_err(internal)?;
    Ok(Json(v))
}

async fn all_positions_risk(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let v = crate::gdsm::risk::positions_risk(&state.pool.get(), user.id, None)
        .await
        .map_err(internal)?;
    Ok(Json(v))
}

async fn list_operations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    load_account(&mut tx, user.id, id).await?;
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id', id, 'status', status, 'error', error, 'reason', reason,
                'created_at', created_at, 'started_at', started_at, 'completed_at', completed_at,
                'preview_generated_at', preview_generated_at, 'report', report)
         FROM hard_close_operations
         WHERE trading_account_id = $1 AND user_id = $2 AND strategy_id IS NULL
         ORDER BY created_at DESC LIMIT 20",
    )
    .bind(id)
    .bind(user.id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "operations": rows })))
}

// ---------------------------------------------------------------------------
// Safe deployment
// ---------------------------------------------------------------------------

/// Ready to restart when, for every account: buys are blocked (SOFT CLOSE or stricter),
/// the worker has applied that mode since it was set, no buy order is live, and a fresh
/// reconciliation passes. A restart never liquidates; HARD CLOSE resumes from the
/// database after restart.
async fn deployment_readiness(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    Ok(Json(readiness(&state, user.id).await?))
}

async fn readiness(state: &AppState, user_id: Uuid) -> Result<Value, ApiError> {
    let pool = state.pool.get();
    let (accounts, _, kill) = account_rows(state, user_id).await?;
    let lease = crate::worker_lease::current_holder(&pool, crate::worker_lease::TRADING_LEASE)
        .await
        .map_err(internal)?;
    let now = chrono::Utc::now();
    let worker_alive = lease
        .as_ref()
        .is_some_and(|l| l.released_at.is_none() && l.expires_at > now);
    let mut rows = Vec::new();
    let mut ready = true;
    for (id, name, _mode, st, _estop, _reason, changed_at, _by) in accounts {
        let rec = crate::gdsm::control::reconcile_account(&pool, Some(user_id), "user", id)
            .await
            .map_err(internal)?;
        let mut tx = begin_as(&pool, Some(user_id), "user")
            .await
            .map_err(internal)?;
        let observed: Option<(Option<String>, Option<chrono::DateTime<chrono::Utc>>)> =
            sqlx::query_as(
                "SELECT observed_state, observed_at FROM account_trading_runtime WHERE trading_account_id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
        let hard_close_active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM hard_close_operations
              WHERE trading_account_id = $1 AND status IN ('queued', 'in_progress'))",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        let blocks_buy = kill
            || TradingControlState::parse(&st)
                .map(|s| s.blocks_buy())
                .unwrap_or(true);
        let (obs_state, obs_at) = observed.unwrap_or((None, None));
        // The worker acknowledged the current mode if it observed it after it was set.
        // No live worker means nothing is submitting.
        let worker_applied = !worker_alive
            || (obs_state.as_deref() == Some(st.as_str())
                && match (obs_at, changed_at) {
                    (Some(o), Some(c)) => o >= c,
                    (Some(_), None) => true,
                    _ => false,
                });
        let no_live_buys = rec.live_buy_orders == 0 && rec.copy_open_buy_orders == 0;
        let checks = json!([
            { "name": "buys_blocked", "passed": blocks_buy,
              "detail": format!("mode {st}: SOFT CLOSE (or stricter) is required before a restart") },
            { "name": "worker_applied_mode", "passed": worker_applied,
              "detail": if worker_alive { format!("worker last observed {:?} at {:?}", obs_state, obs_at) } else { "no live worker holds the trading lease".into() } },
            { "name": "no_live_buy_orders", "passed": no_live_buys,
              "detail": format!("{} GDSM and {} copy buy orders live", rec.live_buy_orders, rec.copy_open_buy_orders) },
            { "name": "reconciliation_ok", "passed": rec.ok, "detail": rec.failures.join("; ") },
        ]);
        let ok = blocks_buy && worker_applied && no_live_buys && rec.ok;
        ready &= ok;
        rows.push(json!({
            "account_id": id,
            "name": name,
            "trading_control_state": st,
            "ready": ok,
            "checks": checks,
            "hard_close_in_progress": hard_close_active,
            "note": if hard_close_active { Some("HARD CLOSE is in progress; it resumes from the database after restart and is not repeated") } else { None },
        }));
    }
    Ok(json!({
        "ready": ready,
        "checked_at": now,
        "worker": lease,
        "worker_alive": worker_alive,
        "accounts": rows,
        "procedure": [
            "1. POST /api/v1/deployment/prepare (SOFT CLOSE on every account in RUN)",
            "2. wait until this check is ready (worker applied the mode, no live buys, reconciliation ok)",
            "3. restart the worker; the new worker takes the lease only after the old one released it or it expired",
            "4. the new worker reconciles every account at startup; a failed reconciliation keeps buys blocked",
            "5. resume RUN explicitly per account (requires a passing reconciliation)",
        ],
        "liquidates": false,
    }))
}

#[derive(Deserialize)]
struct PrepareBody {
    confirm: Option<bool>,
}

async fn deployment_prepare(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PrepareBody>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    let (accounts, _, _) = account_rows(&state, user.id).await?;
    let mut changed = Vec::new();
    for (id, _name, _mode, st, ..) in accounts {
        if st == STATE_NORMAL {
            set_account_state(
                &state,
                user.id,
                id,
                STATE_SOFT_CLOSE,
                "deployment_prepare_soft_close",
                true,
                Some("deployment: SOFT CLOSE before restart (previous mode RUN)".into()),
                json!({ "previous_state": STATE_NORMAL, "deployment": true }),
            )
            .await?;
            changed.push(id);
        }
    }
    Ok(Json(json!({
        "soft_closed_accounts": changed,
        "readiness": readiness(&state, user.id).await?,
    })))
}

// ---------------------------------------------------------------------------
// Manual residuals
// ---------------------------------------------------------------------------

async fn residual_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filter): Query<ResidualFilter>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let rows = residuals::list(&state.pool.get(), user.id, &filter)
        .await
        .map_err(|e| {
            if e.starts_with("unknown") {
                bad(e)
            } else {
                internal(e)
            }
        })?;
    let exposure: Decimal = rows.iter().map(|r| r.invested_usd).sum();
    Ok(Json(json!({
        "residuals": rows,
        "count": rows.len(),
        "total_invested_usd": exposure,
        "statuses": residuals::STATUSES,
    })))
}

async fn residual_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let v = residuals::detail(&state.pool.get(), &state.polymarket, user.id, id)
        .await
        .map_err(not_found_or_internal)?;
    Ok(Json(v))
}

async fn residual_actions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let v = residuals::action_history(&state.pool.get(), user.id, id)
        .await
        .map_err(not_found_or_internal)?;
    Ok(Json(json!({ "actions": v })))
}

async fn residual_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ActionRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let v = residuals::preview_action(&state.pool.get(), &state.polymarket, user.id, id, &req)
        .await
        .map_err(action_error)?;
    Ok(Json(v))
}

async fn residual_execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(mut req): Json<ActionRequest>,
) -> Result<Json<Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if req.idempotency_key.is_none() {
        req.idempotency_key = headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
    }
    let v = residuals::execute_action(&state.pool.get(), &state.polymarket, user.id, id, req)
        .await
        .map_err(action_error)?;
    Ok(Json(v))
}
