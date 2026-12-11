use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{bad, internal, load_account, require_user, ApiError, AppState};
use crate::db::begin_as;
use crate::hard_close::{
    get_operation, pause_operations_for_kill_switch, preview_hard_close,
    process_pending_operations, retry_operation, start_hard_close,
};
use crate::pipeline::cancel_open_buy_orders;
use crate::trading_control::{
    TradingControlState, STATE_HARD_CLOSE_IN_PROGRESS, STATE_KILL_SWITCH, STATE_NORMAL,
    STATE_SOFT_CLOSE,
};

#[derive(Deserialize)]
pub struct ConfirmBody {
    pub confirm: Option<bool>,
    /// Operator's reason, recorded on the account and in the audit log.
    #[serde(default)]
    pub reason: Option<String>,
}

fn clean_reason(reason: &Option<String>) -> Result<Option<String>, ApiError> {
    let r = reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    if r.is_some_and(|r| r.chars().count() > 500) {
        return Err(bad("reason is limited to 500 characters"));
    }
    Ok(r.map(str::to_string))
}

/// Run a full account reconciliation now; refuse to return to RUN unless it passes.
pub(super) async fn require_reconciled(
    state: &AppState,
    user_id: Uuid,
    account_id: Uuid,
) -> Result<serde_json::Value, ApiError> {
    let rec = crate::gdsm::control::reconcile_account(
        &state.pool.get(),
        Some(user_id),
        "user",
        account_id,
    )
    .await
    .map_err(internal)?;
    if !rec.ok {
        return Err(ApiError(
            axum::http::StatusCode::CONFLICT,
            format!(
                "reconciliation failed; trading stays blocked: {}",
                rec.failures.join("; ")
            ),
        ));
    }
    serde_json::to_value(&rec).map_err(internal)
}

pub async fn get_trading_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let account = load_account(&mut tx, user.id, id).await?;
    tx.commit().await.map_err(internal)?;
    let parsed = TradingControlState::parse(&account.trading_control_state)
        .unwrap_or(TradingControlState::Normal);
    Ok(Json(json!({
        "trading_control_state": account.trading_control_state,
        "emergency_stop": account.emergency_stop,
        "blocks_buy": parsed.blocks_buy(),
        "blocks_all_trading": parsed.blocks_all_trading(),
        "allows_copy_sell": parsed.allows_copy_sell(),
        "resume_requires_confirmation": crate::trading_control::resume_requires_confirmation(parsed),
    })))
}

pub(super) async fn set_account_state(
    state: &AppState,
    user_id: Uuid,
    account_id: Uuid,
    new_state: &str,
    action: &str,
    cancel_buys: bool,
    reason: Option<String>,
    extra: serde_json::Value,
) -> Result<(), ApiError> {
    let mut tx = begin_as(&state.pool.get(), Some(user_id), "user")
        .await
        .map_err(internal)?;
    let prev: (String, String) = sqlx::query_as(
        "SELECT trading_control_state, operating_mode FROM trading_accounts WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    if cancel_buys {
        cancel_open_buy_orders(&mut tx, account_id, &prev.1)
            .await
            .map_err(internal)?;
    }
    let emergency = TradingControlState::parse(new_state)
        .map(|s| s.emergency_stop_flag())
        .unwrap_or(false);
    sqlx::query(
        "UPDATE trading_accounts SET trading_control_state = $3, emergency_stop = $4,
            trading_control_reason = $5, trading_control_changed_at = now(), trading_control_changed_by = $2,
            updated_at = now()
         WHERE id = $1 AND user_id = $2",
    )
    .bind(account_id)
    .bind(user_id)
    .bind(new_state)
    .bind(emergency)
    .bind(&reason)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    sqlx::query(
        "INSERT INTO audit_log (actor_user_id, action, target, metadata) VALUES ($1,$2,$3,$4)",
    )
    .bind(user_id)
    .bind(action)
    .bind(account_id.to_string())
    .bind(json!({
        "previous_state": prev.0,
        "new_state": new_state,
        "reason": reason,
        "operator_id": user_id,
        "trading_account_id": account_id,
        "detail": extra,
    }))
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    // Apply the new mode to the GDSM engines now (cancels are requested immediately;
    // the worker makes them effective). A failure here is not fatal: the worker applies
    // the persisted mode on its next tick.
    if let Err(err) =
        crate::gdsm::control::apply_account_control_now(&state.pool.get(), user_id, account_id)
            .await
    {
        tracing::warn!(account = %account_id, error = %err, "applying account control to GDSM deferred to the worker");
    }
    Ok(())
}

pub async fn activate_kill_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    let reason =
        clean_reason(&body.reason)?.or_else(|| Some("emergency stop (no reason given)".into()));
    pause_operations_for_kill_switch(&state.pool.get(), id)
        .await
        .map_err(internal)?;
    set_account_state(
        &state,
        user.id,
        id,
        STATE_KILL_SWITCH,
        "account_kill_switch_on",
        true,
        reason,
        json!({}),
    )
    .await?;
    Ok(Json(json!({"trading_control_state": STATE_KILL_SWITCH})))
}

pub async fn deactivate_kill_switch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    let rec = require_reconciled(&state, user.id, id).await?;
    set_account_state(
        &state,
        user.id,
        id,
        STATE_NORMAL,
        "account_kill_switch_off",
        false,
        clean_reason(&body.reason)?,
        json!({ "reconciliation_ok": rec["ok"], "reconciled_at": rec["at"] }),
    )
    .await?;
    Ok(Json(json!({"trading_control_state": STATE_NORMAL})))
}

pub async fn activate_soft_close(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    set_account_state(
        &state,
        user.id,
        id,
        STATE_SOFT_CLOSE,
        "account_soft_close_on",
        true,
        clean_reason(&body.reason)?,
        json!({}),
    )
    .await?;
    Ok(Json(json!({"trading_control_state": STATE_SOFT_CLOSE})))
}

pub async fn deactivate_soft_close(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    let rec = require_reconciled(&state, user.id, id).await?;
    set_account_state(
        &state,
        user.id,
        id,
        STATE_NORMAL,
        "account_soft_close_off",
        false,
        clean_reason(&body.reason)?,
        json!({ "reconciliation_ok": rec["ok"], "reconciled_at": rec["at"] }),
    )
    .await?;
    Ok(Json(json!({"trading_control_state": STATE_NORMAL})))
}

pub async fn resume_trading(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirm != Some(true) {
        return Err(bad("confirmation required"));
    }
    let mut tx = begin_as(&state.pool.get(), Some(user.id), "user")
        .await
        .map_err(internal)?;
    let current: String = sqlx::query_scalar(
        "SELECT trading_control_state FROM trading_accounts WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    let parsed = TradingControlState::parse(&current).unwrap_or(TradingControlState::Normal);
    if !crate::trading_control::resume_requires_confirmation(parsed) {
        return Err(bad("account is already in normal trading mode"));
    }
    if current == STATE_HARD_CLOSE_IN_PROGRESS {
        return Err(bad("wait for hard close to finish or activate kill switch"));
    }
    drop(tx);
    let rec = require_reconciled(&state, user.id, id).await?;
    set_account_state(
        &state,
        user.id,
        id,
        STATE_NORMAL,
        "account_trading_resumed",
        false,
        clean_reason(&body.reason)?,
        json!({ "reconciliation_ok": rec["ok"], "reconciled_at": rec["at"] }),
    )
    .await?;
    Ok(Json(json!({"trading_control_state": STATE_NORMAL})))
}

pub async fn hard_close_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let pool = state.pool.get();
    let mut preview = preview_hard_close(&pool, user.id, id, None, &state.polymarket)
        .await
        .map_err(|e| bad(e.to_string()))?;
    let gdsm = crate::gdsm::liquidation_ops::preview_account(&pool, &state.polymarket, user.id, id)
        .await
        .map_err(internal)?;
    preview["gdsm"] = gdsm;
    let valid = crate::gdsm::liquidation_ops::PREVIEW_MAX_AGE_SECS;
    let mut tx = begin_as(&pool, Some(user.id), "user")
        .await
        .map_err(internal)?;
    load_account(&mut tx, user.id, id).await?;
    let (pid, generated_at, valid_until): (
        Uuid,
        chrono::DateTime<chrono::Utc>,
        chrono::DateTime<chrono::Utc>,
    ) = sqlx::query_as(
        "INSERT INTO liquidation_previews (user_id, trading_account_id, valid_until, preview)
             VALUES ($1, $2, now() + make_interval(secs => $3), $4)
             RETURNING id, generated_at, valid_until",
    )
    .bind(user.id)
    .bind(id)
    .bind(valid as f64)
    .bind(&preview)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    preview["preview_id"] = json!(pid);
    preview["generated_at"] = json!(generated_at);
    preview["valid_until"] = json!(valid_until);
    Ok(Json(preview))
}

#[derive(Deserialize)]
pub struct HardCloseBody {
    pub confirmation: Option<String>,
    /// The Liquidation Preview the operator confirmed; must still be valid.
    pub preview_id: Option<Uuid>,
    #[serde(default)]
    pub reason: Option<String>,
}

pub async fn start_hard_close_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<HardCloseBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    if body.confirmation.as_deref() != Some("CLOSE ALL") {
        return Err(bad("type CLOSE ALL to confirm hard close"));
    }
    let idempotency = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let reason = clean_reason(&body.reason)?;
    let Some(preview_id) = body.preview_id else {
        return Err(bad(
            "a current Liquidation Preview is required: calculate the preview and confirm it",
        ));
    };
    let pool = state.pool.get();
    {
        let mut tx = begin_as(&pool, Some(user.id), "user")
            .await
            .map_err(internal)?;
        let row: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT trading_account_id, valid_until > now() FROM liquidation_previews
             WHERE id = $1 AND user_id = $2",
        )
        .bind(preview_id)
        .bind(user.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        match row {
            Some((acct, _)) if acct != id => {
                return Err(bad("the preview belongs to a different account"))
            }
            Some((_, true)) => {}
            Some((_, false)) => {
                return Err(ApiError(
                    axum::http::StatusCode::CONFLICT,
                    "the Liquidation Preview is stale: recalculate it before confirming HARD CLOSE"
                        .into(),
                ))
            }
            None => return Err(bad("unknown preview")),
        }
    }
    let op_id = start_hard_close(&pool, user.id, id, None, idempotency)
        .await
        .map_err(|e| bad(e.to_string()))?;
    {
        let mut tx = begin_as(&pool, Some(user.id), "user")
            .await
            .map_err(internal)?;
        sqlx::query(
            "UPDATE hard_close_operations o SET
                preview = p.preview, preview_generated_at = p.generated_at,
                reason = COALESCE(o.reason, $3)
             FROM liquidation_previews p
             WHERE o.id = $1 AND p.id = $2 AND o.preview IS NULL",
        )
        .bind(op_id)
        .bind(preview_id)
        .bind(&reason)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
    }
    let _ = process_pending_operations(
        &state.pool.get(),
        &BooksAdapter(&state.polymarket),
        &state.polymarket,
        state.cfg.fee_rate,
        state.cfg.fee_exponent,
    )
    .await;
    Ok(Json(json!({"operation_id": op_id})))
}

pub async fn get_hard_close(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, op_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    let data = get_operation(&state.pool.get(), user.id, id, None, op_id)
        .await
        .map_err(|e| bad(e.to_string()))?;
    Ok(Json(data))
}

pub async fn retry_hard_close(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, op_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user = require_user(&state, &headers, Some("user"))?;
    retry_operation(&state.pool.get(), user.id, id, None, op_id)
        .await
        .map_err(|e| bad(e.to_string()))?;
    let _ = process_pending_operations(
        &state.pool.get(),
        &BooksAdapter(&state.polymarket),
        &state.polymarket,
        state.cfg.fee_rate,
        state.cfg.fee_exponent,
    )
    .await;
    Ok(Json(json!({"operation_id": op_id, "retrying": true})))
}

pub(crate) struct BooksAdapter<'a>(pub(crate) &'a crate::polymarket::http::PublicClient);

#[async_trait::async_trait]
impl crate::pipeline::Books for BooksAdapter<'_> {
    async fn book(&self, token_id: &str) -> Result<crate::engine::OrderBook, String> {
        self.0.order_book(token_id).await
    }
    async fn fee(&self, token_id: &str) -> Option<crate::engine::FeeSchedule> {
        self.0.fee_schedule(token_id).await
    }
}
