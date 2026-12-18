//! HARD CLOSE for GDSM paper positions, and the account Liquidation Preview.
//!
//! An account HARD CLOSE (`hard_close_operations`, strategy_id NULL) covers the copy
//! positions (`hard_close.rs`) and every GDSM market position on the account
//! (`gdsm_liquidation_items`). Each worker tick, per strategy and in one transaction:
//!
//! 1. request cancels for every live order; wait until each cancel is effective
//!    (resting orders can still fill until then, and those fills are kept);
//! 2. run the pre-trade safety checks;
//! 3. for every position: merge or sell per `liquidation::value_market`, then sell
//!    with an immediate-or-cancel book walk at the policy limit;
//! 4. record what actually filled, retry the remainder on later ticks (bounded),
//!    and mark the item closed only when the engine holds no shares.
//!
//! Every sell and merge carries an idempotency key, so a retried or duplicated tick
//! cannot sell the same quantity twice. A position that cannot be fully closed ends
//! `partial`, `failed` or `dust`, stays visible, and opens a residual.

use std::collections::BTreeMap;

use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;
use crate::polymarket::http::PublicClient;

use super::engine::{dec, AccountControl, GdsmConfig, Leg, OrderLegRole};
use super::liquidation::{
    self, execute_merge, execute_sell, live_orders, order_shares, request_cancels, sellable_shares,
    settle_due_cancels, value_market, BookQuote, LiquidationPolicy, MarketValuation, SellRequest,
};
use super::store::{
    insert_journal, lock_owner, lock_parts, persisted_from_json, save_locked, Persisted,
};

fn eps() -> Decimal {
    dec("0.0000001")
}

/// Create the GDSM items for an account HARD CLOSE and request every cancel now.
/// Runs inside the transaction that created the operation.
pub async fn create_items(
    tx: &mut crate::db::Tx<'_>,
    op_id: Uuid,
    user_id: Uuid,
    account_id: Uuid,
) -> Result<usize, String> {
    super::store::lock_account_strategies(tx, account_id, user_id).await?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(Uuid, String, Value, Value, Option<chrono::DateTime<Utc>>)> = sqlx::query_as(
        "SELECT id, status, config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state, deleted_at FROM gdsm_strategies
         WHERE trading_account_id = $1 AND user_id = $2 ORDER BY id FOR UPDATE",
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let now = Utc::now().timestamp();
    let mut created = 0;
    for (sid, status, cfg, state, deleted_at) in rows {
        let cfg: GdsmConfig = serde_json::from_value(cfg).map_err(|e| e.to_string())?;
        let mut persisted = persisted_from_json(state)?;
        for (cid, inv) in &persisted.engine.markets {
            if inv.yes_shares <= eps() && inv.no_shares <= eps() {
                continue;
            }
            let (item_status, detail) = if deleted_at.is_some() {
                (
                    "excluded",
                    Some("strategy is archived (soft-deleted): its position is not managed; restore it to liquidate"),
                )
            } else {
                ("pending", None)
            };
            sqlx::query(
                "INSERT INTO gdsm_liquidation_items
                    (operation_id, user_id, strategy_id, condition_id, market_title, status, detail,
                     requested_yes, requested_no, cost_basis_usd, remaining_yes, remaining_no)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $8, $9)
                 ON CONFLICT (operation_id, strategy_id, condition_id) DO NOTHING",
            )
            .bind(op_id)
            .bind(user_id)
            .bind(sid)
            .bind(cid)
            .bind(&inv.title)
            .bind(item_status)
            .bind(detail)
            .bind(inv.yes_shares)
            .bind(inv.no_shares)
            .bind(inv.yes_cost + inv.no_cost)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
            created += 1;
        }
        if deleted_at.is_none() {
            let n = request_cancels(
                &mut persisted.engine,
                &cfg,
                None,
                "account HARD CLOSE: order cancelled before liquidation",
                now,
            );
            if n > 0 {
                save_locked(tx, user_id, sid, &persisted, &status).await?;
            }
        }
    }
    Ok(created)
}

fn tokens(persisted: &Persisted, cid: &str) -> Option<(String, String)> {
    persisted
        .universe
        .iter()
        .find(|m| m.condition_id == cid)
        .map(|m| (m.yes_token.clone(), m.no_token.clone()))
}

#[derive(Debug)]
struct Item {
    id: Uuid,
    condition_id: String,
    attempts: i32,
    attempt_base: i32,
    last_attempt_at: Option<chrono::DateTime<Utc>>,
    sold_yes: Decimal,
    sold_no: Decimal,
    merged: Decimal,
    executions: Value,
}

/// One worker pass over every active HARD CLOSE that has open GDSM items.
pub async fn process_operations(pool: &PgPool, client: &PublicClient) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let ops: Vec<(Uuid, Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT o.id, o.user_id, o.trading_account_id, a.trading_control_state
         FROM hard_close_operations o
         JOIN gdsm_liquidation_items i ON i.operation_id = o.id
         JOIN trading_accounts a ON a.id = o.trading_account_id
         WHERE o.status IN ('queued', 'in_progress')
           AND i.status IN ('pending', 'cancelling', 'liquidating')",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    for (op_id, user_id, account_id, state) in ops {
        if state == crate::trading_control::STATE_KILL_SWITCH {
            continue;
        }
        if let Err(err) = process_operation(pool, client, op_id, user_id, account_id).await {
            tracing::warn!(operation = %op_id, error = %err, "gdsm hard close tick failed");
        }
        if let Err(err) = crate::hard_close::finalize_operation(pool, op_id).await {
            tracing::warn!(operation = %op_id, error = %err, "hard close finalize failed");
        }
    }
    Ok(())
}

async fn process_operation(
    pool: &PgPool,
    client: &PublicClient,
    op_id: Uuid,
    user_id: Uuid,
    account_id: Uuid,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let strategies: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT strategy_id FROM gdsm_liquidation_items
         WHERE operation_id = $1 AND status IN ('pending', 'cancelling', 'liquidating')
         ORDER BY strategy_id",
    )
    .bind(op_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE hard_close_operations SET status = 'in_progress', started_at = COALESCE(started_at, now()), updated_at = now()
         WHERE id = $1 AND status = 'queued'",
    )
    .bind(op_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    for sid in strategies {
        if let Err(err) = process_strategy(pool, client, op_id, user_id, account_id, sid).await {
            tracing::warn!(operation = %op_id, strategy = %sid, error = %err, "gdsm liquidation step failed; retried next tick");
        }
    }
    Ok(())
}

async fn process_strategy(
    pool: &PgPool,
    client: &PublicClient,
    op_id: Uuid,
    user_id: Uuid,
    account_id: Uuid,
    sid: Uuid,
) -> Result<(), String> {
    // Read the universe first to fetch books without holding locks.
    let universe_tokens: Vec<String> = {
        let mut tx = begin_as(pool, None, "worker")
            .await
            .map_err(|e| e.to_string())?;
        let state: Value = sqlx::query_scalar(
            "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id = $1",
        )
        .bind(sid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let cids: Vec<String> = sqlx::query_scalar(
            "SELECT condition_id FROM gdsm_liquidation_items
             WHERE operation_id = $1 AND strategy_id = $2 AND status IN ('pending', 'cancelling', 'liquidating')",
        )
        .bind(op_id)
        .bind(sid)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        let persisted = persisted_from_json(state)?;
        cids.iter()
            .filter_map(|c| tokens(&persisted, c))
            .flat_map(|(y, n)| [y, n])
            .collect()
    };
    let (quotes, book_errors) = super::market_data::fetch_quotes(client, &universe_tokens).await;

    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    crate::worker_lease::ensure_held(&mut tx).await?;
    let ctx = super::control::lock_account(&mut tx, account_id, None).await?;
    if ctx.state == crate::trading_control::STATE_KILL_SWITCH {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    lock_owner(&mut tx, sid).await?;
    let (status, _, _, cfg, mut persisted) = lock_parts(&mut tx, sid).await?;
    let items: Vec<Item> = sqlx::query_as::<_, (Uuid, String, i32, i32, Option<chrono::DateTime<Utc>>, Decimal, Decimal, Decimal, Value)>(
        "SELECT id, condition_id, attempts, attempt_base, last_attempt_at,
                sold_yes, sold_no, merged_shares, executions
         FROM gdsm_liquidation_items
         WHERE operation_id = $1 AND strategy_id = $2 AND status IN ('pending', 'cancelling', 'liquidating')
         ORDER BY condition_id FOR UPDATE",
    )
    .bind(op_id)
    .bind(sid)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .map(|r| Item {
        id: r.0,
        condition_id: r.1,
        attempts: r.2,
        attempt_base: r.3,
        last_attempt_at: r.4,
        sold_yes: r.5,
        sold_no: r.6,
        merged: r.7,
        executions: r.8,
    })
    .collect();
    let now = Utc::now().timestamp();
    let policy = LiquidationPolicy::default();
    let token_map: BTreeMap<String, (String, String)> = persisted
        .universe
        .iter()
        .map(|m| {
            (
                m.condition_id.clone(),
                (m.yes_token.clone(), m.no_token.clone()),
            )
        })
        .collect();
    let engine = &mut persisted.engine;

    // 1. Cancels: request, make due ones effective, and wait for every live order to end.
    let requested = request_cancels(
        engine,
        &cfg,
        None,
        "account HARD CLOSE: order cancelled before liquidation",
        now,
    );
    let settled = settle_due_cancels(engine, now);
    let live = live_orders(engine, None);
    let mut journal: Vec<(String, String, Value)> = Vec::new();
    if live > 0 {
        for item in &items {
            sqlx::query(
                "UPDATE gdsm_liquidation_items SET status = 'cancelling', detail = $2, updated_at = now() WHERE id = $1",
            )
            .bind(item.id)
            .bind(format!(
                "waiting for {live} order cancel(s) to become effective; orders can still fill until then"
            ))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        if requested + settled > 0 {
            save_locked(&mut tx, user_id, sid, &persisted, &status).await?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }

    // 2. Pre-trade safety checks on the reconciled state.
    let failures = super::control::pretrade_failures(engine, AccountControl::Liquidating, now);
    if !failures.is_empty() {
        for item in &items {
            sqlx::query(
                "UPDATE gdsm_liquidation_items SET status = 'failed', error = $2, updated_at = now() WHERE id = $1",
            )
            .bind(item.id)
            .bind(format!("reconciliation failed: {}", failures.join("; ")))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if let Some(inv) = engine.markets.get(&item.condition_id) {
                super::residuals::escalate(
                    &mut tx,
                    user_id,
                    account_id,
                    sid,
                    inv,
                    "hard_close",
                    "HARD CLOSE stopped: reconciliation failed",
                )
                .await?;
            }
        }
        save_locked(&mut tx, user_id, sid, &persisted, &status).await?;
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }

    // 3. Liquidate each position.
    for item in items {
        let cid = item.condition_id.clone();
        if item
            .last_attempt_at
            .is_some_and(|t| (now - t.timestamp()) < policy.retry_interval_secs)
        {
            continue;
        }
        let Some(inv) = engine.markets.get(&cid).cloned() else {
            close_item(
                &mut tx,
                &item,
                "closed",
                Some("no position left in the engine"),
                (Decimal::ZERO, Decimal::ZERO),
            )
            .await?;
            continue;
        };
        if inv.yes_shares <= eps() && inv.no_shares <= eps() {
            close_item(
                &mut tx,
                &item,
                "closed",
                None,
                (Decimal::ZERO, Decimal::ZERO),
            )
            .await?;
            continue;
        }
        let toks = token_map.get(&cid).cloned();
        let (yes_q, no_q): (Option<&BookQuote>, Option<&BookQuote>) = match &toks {
            Some((y, n)) => (quotes.get(y), quotes.get(n)),
            None => (None, None),
        };
        let valuation = value_market(&inv, yes_q, no_q, &cfg, &policy, now);
        let attempt = item.attempts + 1;
        let mut exec_log: Vec<Value> = Vec::new();
        let mut merged = Decimal::ZERO;
        let (mut sold_yes, mut sold_no) = (Decimal::ZERO, Decimal::ZERO);
        let (mut proceeds, mut fees, mut pnl) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);

        if valuation.recommended == "merge_then_sell" && inv.paired() > eps() {
            match execute_merge(
                engine,
                &cfg,
                &cid,
                None,
                &format!("hc:{op_id}:{cid}:merge:{attempt}"),
                now,
            ) {
                Ok(rec) => {
                    merged += rec.shares;
                    proceeds += rec.collateral;
                    fees += rec.shares * cfg.merge_fee_per_share;
                    pnl += rec.pnl;
                    exec_log.push(json!({ "attempt": attempt, "type": "merge", "merge": rec, "reason": valuation.recommendation_reason }));
                    journal.push(("merge".into(), format!("{sid}:{}", rec.id), json!(rec)));
                }
                Err(err) => {
                    exec_log.push(json!({ "attempt": attempt, "type": "merge", "error": err }))
                }
            }
        }
        let mut errors = Vec::new();
        for leg in [Leg::Yes, Leg::No] {
            let shares = order_shares(sellable_shares(engine, &cid, leg));
            if shares <= eps() {
                continue;
            }
            let quote = match leg {
                Leg::Yes => yes_q,
                Leg::No => no_q,
            };
            let Some(quote) = quote else {
                let reason = if toks.is_none() {
                    "token ids unknown (market not in the strategy universe)".to_string()
                } else {
                    format!(
                        "order book unavailable: {}",
                        toks.as_ref()
                            .and_then(|(y, n)| book_errors.get(if leg == Leg::Yes { y } else { n }))
                            .cloned()
                            .unwrap_or_else(|| "no response".into())
                    )
                };
                errors.push(format!("{}: {reason}", liquidation::leg_name(leg)));
                exec_log.push(json!({ "attempt": attempt, "type": "sell", "leg": liquidation::leg_name(leg), "error": reason }));
                continue;
            };
            match execute_sell(
                engine,
                &cfg,
                &SellRequest {
                    condition_id: cid.clone(),
                    leg,
                    shares,
                    min_price: None,
                    key: format!("hc:{op_id}:{cid}:{}:{attempt}", liquidation::leg_name(leg)),
                    role: OrderLegRole::Liquidation,
                },
                quote,
                &policy,
                now,
            ) {
                Ok(exec) => {
                    if leg == Leg::Yes {
                        sold_yes += exec.filled;
                    } else {
                        sold_no += exec.filled;
                    }
                    proceeds += exec.gross - exec.fee;
                    fees += exec.fee;
                    pnl += exec.realized_pnl;
                    if exec.unfilled > eps() {
                        errors.push(format!(
                            "{}: {}",
                            liquidation::leg_name(leg),
                            exec.reason
                                .clone()
                                .unwrap_or_else(|| "partially filled".into())
                        ));
                    }
                    for f in engine.fills.iter().filter(|f| f.order_id == exec.order_id) {
                        journal.push(("fill".into(), format!("{sid}:{}", f.id), json!(f)));
                    }
                    exec_log.push(json!({ "attempt": attempt, "type": "sell", "execution": exec }));
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", liquidation::leg_name(leg)));
                    exec_log.push(json!({ "attempt": attempt, "type": "sell", "leg": liquidation::leg_name(leg), "error": err }));
                }
            }
        }
        let after = engine.markets.get(&cid).cloned();
        let (rem_yes, rem_no) = after
            .as_ref()
            .map(|m| (m.yes_shares, m.no_shares))
            .unwrap_or_default();
        let min = yes_q
            .map(|q| q.min_order_size)
            .filter(|m| *m > Decimal::ZERO)
            .unwrap_or(policy.min_order_shares);
        let only_dust = (rem_yes <= eps() || rem_yes + eps() < min)
            && (rem_no <= eps() || rem_no + eps() < min)
            && inv_paired(rem_yes, rem_no) <= eps();
        let flat = rem_yes <= eps() && rem_no <= eps();
        let sold_any =
            item.sold_yes + item.sold_no + item.merged + sold_yes + sold_no + merged > eps();
        let (next, detail): (&str, Option<String>) = if flat {
            ("closed", None)
        } else if only_dust {
            (
                "dust",
                Some(format!(
                    "{rem_yes} YES / {rem_no} NO remain, below the {min}-share minimum order size: cannot be sold"
                )),
            )
        } else if (attempt - item.attempt_base) as u32 >= policy.max_attempts {
            (
                if sold_any { "partial" } else { "failed" },
                Some(format!(
                    "{attempt} attempts exhausted; {rem_yes} YES / {rem_no} NO remain: {}",
                    errors.join("; ")
                )),
            )
        } else {
            (
                "liquidating",
                Some(if errors.is_empty() {
                    format!("attempt {attempt}: remainder retried next tick")
                } else {
                    format!(
                        "attempt {attempt}: {}; retried next tick",
                        errors.join("; ")
                    )
                }),
            )
        };
        let mut log = item.executions.as_array().cloned().unwrap_or_default();
        log.extend(exec_log);
        sqlx::query(
            "UPDATE gdsm_liquidation_items SET
                status = $2, detail = $3, attempts = $4, last_attempt_at = now(),
                merged_shares = merged_shares + $5, sold_yes = sold_yes + $6, sold_no = sold_no + $7,
                remaining_yes = $8, remaining_no = $9,
                proceeds_usd = proceeds_usd + $10, fees_usd = fees_usd + $11, realized_pnl_usd = realized_pnl_usd + $12,
                executions = $13,
                error = CASE WHEN $2 IN ('failed', 'partial', 'dust') THEN $3 ELSE NULL END,
                updated_at = now()
             WHERE id = $1",
        )
        .bind(item.id)
        .bind(next)
        .bind(&detail)
        .bind(attempt)
        .bind(merged)
        .bind(sold_yes)
        .bind(sold_no)
        .bind(rem_yes)
        .bind(rem_no)
        .bind(proceeds)
        .bind(fees)
        .bind(pnl)
        .bind(Value::Array(log))
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if matches!(next, "partial" | "failed" | "dust") {
            if let Some(inv) = after.as_ref() {
                super::residuals::escalate(
                    &mut tx,
                    user_id,
                    account_id,
                    sid,
                    inv,
                    "hard_close",
                    &format!(
                        "HARD CLOSE incomplete: {}",
                        detail.clone().unwrap_or_default()
                    ),
                )
                .await?;
            }
        }
    }
    for (kind, key, payload) in journal {
        insert_journal(&mut tx, user_id, sid, &kind, &key, payload).await?;
    }
    save_locked(&mut tx, user_id, sid, &persisted, &status).await?;
    super::residuals::sync_from_engine(&mut tx, user_id, account_id, sid, &persisted, now).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

fn inv_paired(yes: Decimal, no: Decimal) -> Decimal {
    yes.min(no)
}

/// Markets in a stored engine state that still hold shares.
pub fn open_positions_in_state(state: &Value) -> i64 {
    persisted_from_json(state.clone())
        .map(|p| {
            p.engine
                .markets
                .values()
                .filter(|m| m.yes_shares > eps() || m.no_shares > eps())
                .count() as i64
        })
        .unwrap_or(1)
}

async fn close_item(
    tx: &mut crate::db::Tx<'_>,
    item: &Item,
    status: &str,
    detail: Option<&str>,
    remaining: (Decimal, Decimal),
) -> Result<(), String> {
    sqlx::query(
        "UPDATE gdsm_liquidation_items SET status = $2, detail = $3, remaining_yes = $4, remaining_no = $5, updated_at = now()
         WHERE id = $1",
    )
    .bind(item.id)
    .bind(status)
    .bind(detail)
    .bind(remaining.0)
    .bind(remaining.1)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// GDSM item counts used by `hard_close::finalize_operation`.
pub struct ItemCounts {
    pub open: i64,
    pub closed: i64,
    pub incomplete: i64,
}

pub async fn item_counts(
    tx: &mut crate::db::Tx<'_>,
    op_id: Uuid,
) -> Result<ItemCounts, sqlx::Error> {
    let (open, closed, incomplete): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE status IN ('pending', 'cancelling', 'liquidating')),
                COUNT(*) FILTER (WHERE status = 'closed'),
                COUNT(*) FILTER (WHERE status IN ('partial', 'failed', 'dust', 'excluded'))
         FROM gdsm_liquidation_items WHERE operation_id = $1",
    )
    .bind(op_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ItemCounts {
        open,
        closed,
        incomplete,
    })
}

/// Operation report: what was closed, what remains and why, from the stored items.
pub async fn operation_report(
    tx: &mut crate::db::Tx<'_>,
    op_id: Uuid,
) -> Result<Value, sqlx::Error> {
    #[allow(clippy::type_complexity)]
    let items: Vec<(Uuid, Uuid, String, Option<String>, String, Option<String>, Decimal, Decimal, Decimal, Decimal, Decimal, Decimal, Decimal, Decimal, Decimal, Decimal)> = sqlx::query_as(
        "SELECT id, strategy_id, condition_id, market_title, status, detail,
                requested_yes, requested_no, merged_shares, sold_yes, sold_no, remaining_yes, remaining_no,
                proceeds_usd, fees_usd, realized_pnl_usd
         FROM gdsm_liquidation_items WHERE operation_id = $1 ORDER BY market_title, condition_id",
    )
    .bind(op_id)
    .fetch_all(&mut **tx)
    .await?;
    let executions: Vec<(Uuid, Value)> =
        sqlx::query_as("SELECT id, executions FROM gdsm_liquidation_items WHERE operation_id = $1")
            .bind(op_id)
            .fetch_all(&mut **tx)
            .await?;
    let exec_by: BTreeMap<Uuid, Value> = executions.into_iter().collect();
    let mut closed = 0;
    let mut partial = 0;
    let mut remaining = 0;
    let (mut recovered, mut fees, mut pnl) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
    let mut rows = Vec::new();
    for r in &items {
        match r.4.as_str() {
            "closed" => closed += 1,
            "partial" => {
                partial += 1;
                remaining += 1
            }
            "pending" | "cancelling" | "liquidating" => {}
            _ => remaining += 1,
        }
        recovered += r.13;
        fees += r.14;
        pnl += r.15;
        let prices: Vec<Value> = exec_by
            .get(&r.0)
            .and_then(|v| v.as_array())
            .map(|log| {
                log.iter()
                    .filter_map(|e| e.get("execution"))
                    .map(|e| {
                        json!({
                            "leg": e.get("leg"),
                            "filled": e.get("filled"),
                            "vwap": e.get("vwap"),
                            "limit_price": e.get("limit_price"),
                            "status": e.get("status"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        rows.push(json!({
            "item_id": r.0, "strategy_id": r.1, "condition_id": r.2, "market_title": r.3,
            "status": r.4, "detail": r.5,
            "requested_yes": r.6, "requested_no": r.7, "merged_shares": r.8,
            "sold_yes": r.9, "sold_no": r.10, "remaining_yes": r.11, "remaining_no": r.12,
            "proceeds_usd": r.13, "fees_usd": r.14, "realized_pnl_usd": r.15,
            "execution_prices": prices,
        }));
    }
    Ok(json!({
        "gdsm": {
            "positions": items.len(),
            "closed": closed,
            "partially_closed": partial,
            "remaining": remaining,
            "in_progress": items.iter().filter(|r| matches!(r.4.as_str(), "pending" | "cancelling" | "liquidating")).count(),
            "capital_recovered_usd": recovered,
            "fees_usd": fees,
            "realized_pnl_usd": pnl,
            "items": rows,
        }
    }))
}

// ---------------------------------------------------------------------------
// Liquidation Preview
// ---------------------------------------------------------------------------

/// Simulate closing every GDSM position on the account with the same valuation HARD CLOSE
/// executes. Read-only.
pub async fn preview_account(
    pool: &PgPool,
    client: &PublicClient,
    user_id: Uuid,
    account_id: Uuid,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Uuid,
        String,
        String,
        Value,
        Value,
        Option<chrono::DateTime<Utc>>,
    )> = sqlx::query_as(
        "SELECT g.id, g.name, g.status, g.config, gdsm_read_engine(g.id, gdsm_state_doc(g.id, g.engine_state)) AS engine_state, g.deleted_at
         FROM gdsm_strategies g
         WHERE g.trading_account_id = $1 AND g.user_id = $2
         ORDER BY g.created_at",
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let mut parsed = Vec::new();
    let mut tokens_all = Vec::new();
    for (id, name, status, cfg, state, deleted_at) in rows {
        let cfg: GdsmConfig = serde_json::from_value(cfg).map_err(|e| e.to_string())?;
        let persisted = persisted_from_json(state)?;
        for (cid, inv) in &persisted.engine.markets {
            if inv.yes_shares <= eps() && inv.no_shares <= eps() {
                continue;
            }
            if let Some((y, n)) = tokens(&persisted, cid) {
                tokens_all.push(y);
                tokens_all.push(n);
            }
        }
        parsed.push((id, name, status, cfg, persisted, deleted_at));
    }
    let (quotes, book_errors) = super::market_data::fetch_quotes(client, &tokens_all).await;
    let now = Utc::now().timestamp();
    let policy = LiquidationPolicy::default();
    let mut positions = Vec::new();
    let mut strategies = Vec::new();
    let mut totals = Totals::default();
    for (id, name, status, cfg, persisted, deleted_at) in &parsed {
        let cap = &persisted.engine.capital;
        totals.deployed += cap.deployed();
        totals.cash += cap.available + cap.reserved;
        totals.equity_now += cap.equity();
        totals.realized += cap.realized;
        totals.invested += cap.invested;
        let mut strategy_positions = 0;
        for (cid, inv) in &persisted.engine.markets {
            if inv.yes_shares <= eps() && inv.no_shares <= eps() {
                continue;
            }
            strategy_positions += 1;
            let toks = tokens(persisted, cid);
            let (yq, nq) = match &toks {
                Some((y, n)) => (quotes.get(y), quotes.get(n)),
                None => (None, None),
            };
            let v: MarketValuation = value_market(inv, yq, nq, cfg, &policy, now);
            let chosen = v.recommended_scenario().clone();
            totals.add(&v, &chosen, deleted_at.is_some());
            positions.push(json!({
                "strategy_id": id,
                "strategy_name": name,
                "archived": deleted_at.is_some(),
                "yes_token": toks.as_ref().map(|t| t.0.clone()),
                "no_token": toks.as_ref().map(|t| t.1.clone()),
                "valuation": v,
                "estimated_proceeds_usd": chosen.proceeds,
                "estimated_fees_usd": chosen.fees,
                "estimated_slippage_usd": chosen.slippage_usd,
                "estimated_realized_pnl_usd": chosen.realized_pnl,
                "can_liquidate": v.liquidatable,
                "book_errors": toks.as_ref().map(|(y, n)| json!({
                    "yes": book_errors.get(y), "no": book_errors.get(n)
                })),
            }));
        }
        strategies.push(json!({
            "id": id,
            "name": name,
            "status": status,
            "archived": deleted_at.is_some(),
            "positions": strategy_positions,
            "capital": cap,
            "live_orders": live_orders(&persisted.engine, None),
        }));
    }
    let freshest = quotes.values().map(|q| q.fetched_at).max();
    let oldest = quotes.values().map(|q| q.fetched_at).min();
    Ok(json!({
        "generated_at": now,
        "valid_for_secs": PREVIEW_MAX_AGE_SECS,
        "policy": policy,
        "strategies": strategies,
        "positions": positions,
        "totals": {
            "capital_deployed_usd": totals.deployed,
            "position_cost_usd": totals.invested,
            "mark_to_market_usd": totals.mark,
            "mark_complete": !totals.mark_missing,
            "unrealized_pnl_usd": totals.unrealized,
            "realized_pnl_to_date_usd": totals.realized,
            "estimated_liquidation_proceeds_usd": totals.proceeds,
            "estimated_fees_usd": totals.fees,
            "estimated_slippage_usd": totals.slippage,
            "estimated_liquidation_pnl_usd": totals.liq_pnl,
            "current_equity_usd": totals.equity_now,
            "estimated_final_equity_usd": totals.cash + totals.proceeds + totals.retained_cost,
            "retained_position_cost_usd": totals.retained_cost,
            "positions": positions.len(),
            "not_liquidatable": totals.not_liquidatable,
            "partially_liquidatable": totals.partial,
            "archived_positions": totals.archived,
        },
        "data": {
            "books_requested": tokens_all.len(),
            "books_loaded": quotes.len(),
            "book_errors": book_errors.len(),
            "oldest_book_fetched_at": oldest,
            "newest_book_fetched_at": freshest,
            "reliable": book_errors.is_empty() && totals.unreliable == 0,
            "unreliable_positions": totals.unreliable,
        },
        "disclaimer": "Estimates walk the current displayed bid depth at the HARD CLOSE limit. They are not guaranteed execution results. Realized P&L to date is actual; unrealized P&L is against the current mark; liquidation P&L is an estimate.",
    }))
}

/// How long a preview may be used to confirm HARD CLOSE.
pub const PREVIEW_MAX_AGE_SECS: i64 = 120;

#[derive(Default)]
struct Totals {
    deployed: Decimal,
    cash: Decimal,
    equity_now: Decimal,
    realized: Decimal,
    invested: Decimal,
    mark: Decimal,
    mark_missing: bool,
    unrealized: Decimal,
    proceeds: Decimal,
    fees: Decimal,
    slippage: Decimal,
    liq_pnl: Decimal,
    retained_cost: Decimal,
    not_liquidatable: usize,
    partial: usize,
    archived: usize,
    unreliable: usize,
}

impl Totals {
    fn add(&mut self, v: &MarketValuation, s: &liquidation::ScenarioEstimate, archived: bool) {
        match v.mark_value {
            Some(m) => {
                self.mark += m;
                self.unrealized += m - v.cost_basis;
            }
            None => self.mark_missing = true,
        }
        if archived {
            self.archived += 1;
            self.retained_cost += v.cost_basis;
            return;
        }
        self.proceeds += s.proceeds;
        self.fees += s.fees;
        self.slippage += s.slippage_usd;
        self.liq_pnl += s.realized_pnl;
        self.retained_cost += (v.cost_basis - s.cost_disposed).max(Decimal::ZERO);
        match v.liquidatable {
            liquidation::Liquidatable::None => self.not_liquidatable += 1,
            liquidation::Liquidatable::Partial => self.partial += 1,
            _ => {}
        }
        if !v.data_reliable {
            self.unreliable += 1;
        }
    }
}
