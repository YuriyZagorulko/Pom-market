//! Manual residual management: registry, dashboard, detail view and operator actions.
//!
//! The registry (`gdsm_residuals`) is derived from the engine inventory in the same
//! transaction that changes it, so its status always matches the paper position:
//! a residual becomes RESOLVED only when the engine holds no shares and no live
//! order for that market. Rows are never deleted. Operator actions are idempotent
//! (one row per `(residual, idempotency_key)`), audited, and executed with the same
//! liquidation functions as HARD CLOSE.

use std::collections::BTreeMap;

use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;
use crate::polymarket::http::PublicClient;
use crate::trading_control::TradingControlState;

use super::engine::{
    dec, max_second_leg_price, AccountControl, EngineState, GdsmConfig, Inventory, InventoryPhase,
    Leg, OrderLegRole, OrderSide,
};
use super::liquidation::{
    self, estimate_sell, execute_merge, execute_sell, live_orders, request_cancels, value_market,
    BookQuote, LiquidationPolicy, SellRequest,
};
use super::store::{insert_journal, lock_owner, lock_parts, save_locked, ListedMarket, Persisted};

fn eps() -> Decimal {
    dec("0.0000001")
}

pub const STATUSES: &[&str] = &[
    "open",
    "acknowledged",
    "monitoring",
    "action_pending",
    "partially_resolved",
    "resolved",
    "needs_attention",
];

/// Engine phases that need an operator decision.
pub fn residual_phase(phase: InventoryPhase) -> bool {
    matches!(
        phase,
        InventoryPhase::ManualResidual
            | InventoryPhase::UnwindRequired
            | InventoryPhase::UnwindInProgress
            | InventoryPhase::ResidualReview
    )
}

fn phase_reason(inv: &Inventory) -> String {
    let base = match inv.phase {
        InventoryPhase::ManualResidual => "manual intervention required",
        InventoryPhase::UnwindRequired => "unwind required (second leg not completed)",
        InventoryPhase::UnwindInProgress => "unwind in progress",
        InventoryPhase::ResidualReview => "second-leg acquisition window elapsed",
        _ => "residual position",
    };
    match inv
        .last_residual
        .as_ref()
        .map(|r| r.rejection_reason.as_str())
    {
        Some(detail) if !detail.is_empty() => format!("{base}: {detail}"),
        _ => base.to_string(),
    }
}

fn held(inv: &Inventory) -> bool {
    inv.yes_shares > eps() || inv.no_shares > eps()
}

#[allow(clippy::too_many_arguments)]
async fn record_action(
    tx: &mut crate::db::Tx<'_>,
    residual_id: Uuid,
    user_id: Uuid,
    actor: Option<Uuid>,
    action: &str,
    key: &str,
    status: &str,
    result: Value,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO gdsm_residual_actions
            (residual_id, user_id, actor_id, action, idempotency_key, status, result, completed_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, now())
         ON CONFLICT (residual_id, idempotency_key) DO NOTHING",
    )
    .bind(residual_id)
    .bind(user_id)
    .bind(actor)
    .bind(action)
    .bind(key)
    .bind(status)
    .bind(result)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Bring the registry in line with one strategy's engine state. Called inside the
/// transaction that saved the state.
pub(crate) async fn sync_from_engine(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    account_id: Uuid,
    strategy_id: Uuid,
    persisted: &Persisted,
    now: i64,
) -> Result<(), String> {
    let engine = &persisted.engine;
    let open: Vec<(Uuid, String, String, Decimal, Decimal)> = sqlx::query_as(
        "SELECT id, condition_id, status, initial_yes_shares, initial_no_shares
         FROM gdsm_residuals WHERE strategy_id = $1 AND status <> 'resolved'",
    )
    .bind(strategy_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let tracked: BTreeMap<&str, &(Uuid, String, String, Decimal, Decimal)> =
        open.iter().map(|row| (row.1.as_str(), row)).collect();

    let mut live_counts = BTreeMap::<&str, i32>::new();
    for order in engine.orders.iter().filter(|order| order.live()) {
        *live_counts.entry(&order.condition_id).or_default() += 1;
    }
    let live_for = |market: &str| live_counts.get(market).copied().unwrap_or_default();
    let new = engine
        .markets
        .iter()
        .filter(|(cid, inv)| {
            !tracked.contains_key(cid.as_str()) && held(inv) && residual_phase(inv.phase)
        })
        .map(|(cid, inv)| {
            json!({
                "cid": cid, "title": inv.title, "phase": inv.phase.operator_label(),
                "reason": phase_reason(inv), "yes": inv.yes_shares, "no": inv.no_shares,
                "cost": inv.yes_cost + inv.no_cost, "live": live_for(cid),
            })
        })
        .collect::<Vec<_>>();
    let mut actions = Vec::new();
    if !new.is_empty() {
        let inserted: Vec<(Uuid, String)> = sqlx::query_as(
            "INSERT INTO gdsm_residuals
                (user_id, trading_account_id, strategy_id, condition_id, market_title, status, source,
                 engine_phase, reason, opened_at, initial_yes_shares, initial_no_shares, initial_cost_usd,
                 yes_shares, no_shares, cost_usd, live_orders, last_seen_at)
             SELECT $1, $2, $3, r.cid, r.title, 'open', 'engine_phase', r.phase, r.reason,
                    now(), r.yes, r.no, r.cost, r.yes, r.no, r.cost, r.live, now()
             FROM jsonb_to_recordset($4) r(cid text, title text, phase text, reason text,
                                           yes numeric, no numeric, cost numeric, live integer)
             ON CONFLICT (strategy_id, condition_id) WHERE status <> 'resolved' DO NOTHING
             RETURNING id, engine_phase",
        ).bind(user_id).bind(account_id).bind(strategy_id).bind(json!(new))
            .fetch_all(&mut **tx).await.map_err(|err| err.to_string())?;
        for (id, phase) in inserted {
            actions.push(
                json!({"id": id, "action": "opened", "key": format!("auto-open:{id}"),
                               "result": {"engine_phase": phase, "ts": now}}),
            );
        }
    }
    let mut updates = Vec::with_capacity(open.len());
    for (rid, cid, status, initial_yes, initial_no) in &open {
        let inv = engine.markets.get(cid);
        let (yes, no, cost) = inv
            .map(|m| (m.yes_shares, m.no_shares, m.yes_cost + m.no_cost))
            .unwrap_or_default();
        let live = live_for(cid);
        let flat = yes <= eps() && no <= eps();
        let smaller = yes + no + eps() < *initial_yes + *initial_no;
        let next = if flat && live == 0 {
            "resolved"
        } else if status == "action_pending" && live == 0 {
            if smaller {
                "partially_resolved"
            } else {
                "monitoring"
            }
        } else if smaller && matches!(status.as_str(), "open" | "acknowledged" | "monitoring") {
            "partially_resolved"
        } else {
            status.as_str()
        };
        updates.push(
            json!({"id": rid, "yes": yes, "no": no, "cost": cost, "live": live,
                            "phase": inv.map(|m| m.phase.operator_label()), "status": next}),
        );
        if next != status {
            actions.push(json!({"id": rid, "action": "status_change",
                "key": format!("auto:{rid}:{status}->{next}:{now}"),
                "result": {"from": status, "to": next, "yes_shares": yes, "no_shares": no, "live_orders": live}}));
        }
    }
    if !updates.is_empty() {
        sqlx::query(
            "UPDATE gdsm_residuals g SET
                yes_shares = r.yes, no_shares = r.no, cost_usd = r.cost, live_orders = r.live,
                engine_phase = COALESCE(r.phase, g.engine_phase), status = r.status,
                resolved_at = CASE WHEN r.status = 'resolved' THEN now() ELSE g.resolved_at END,
                resolved_reason = CASE WHEN r.status = 'resolved'
                    THEN 'position verified flat in the engine inventory: 0 YES, 0 NO, no live orders'
                    ELSE g.resolved_reason END,
                last_seen_at = now(), updated_at = now()
             FROM jsonb_to_recordset($1) r(id uuid, yes numeric, no numeric, cost numeric,
                                          live integer, phase text, status text)
             WHERE g.id = r.id AND
              (g.yes_shares, g.no_shares, g.cost_usd, g.live_orders, g.engine_phase, g.status)
                 IS DISTINCT FROM (r.yes, r.no, r.cost, r.live, COALESCE(r.phase, g.engine_phase), r.status)",
        ).bind(json!(updates)).execute(&mut **tx).await.map_err(|err| err.to_string())?;
        sqlx::query(
            "UPDATE gdsm_residuals SET last_seen_at = now()
             WHERE strategy_id = $1 AND status <> 'resolved'
               AND last_seen_at < now() - interval '60 seconds'",
        )
        .bind(strategy_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    if !actions.is_empty() {
        sqlx::query(
            "INSERT INTO gdsm_residual_actions
                (residual_id, user_id, action, idempotency_key, status, result, completed_at)
             SELECT r.id, $1, r.action, r.key, 'executed', r.result, now()
             FROM jsonb_to_recordset($2) r(id uuid, action text, key text, result jsonb)
             ON CONFLICT (residual_id, idempotency_key) DO NOTHING",
        )
        .bind(user_id)
        .bind(json!(actions))
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Open (or escalate) a residual for a position HARD CLOSE could not fully close.
pub(crate) async fn escalate(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    account_id: Uuid,
    strategy_id: Uuid,
    inv: &Inventory,
    source: &str,
    reason: &str,
) -> Result<(), String> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO gdsm_residuals
            (user_id, trading_account_id, strategy_id, condition_id, market_title, status, source,
             engine_phase, reason, initial_yes_shares, initial_no_shares, initial_cost_usd,
             yes_shares, no_shares, cost_usd)
         VALUES ($1, $2, $3, $4, $5, 'needs_attention', $6, $7, $8, $9, $10, $11, $9, $10, $11)
         ON CONFLICT (strategy_id, condition_id) WHERE status <> 'resolved'
         DO UPDATE SET status = 'needs_attention',
                       reason = EXCLUDED.reason,
                       yes_shares = EXCLUDED.yes_shares,
                       no_shares = EXCLUDED.no_shares,
                       cost_usd = EXCLUDED.cost_usd,
                       updated_at = now()
         RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(strategy_id)
    .bind(&inv.condition_id)
    .bind(&inv.title)
    .bind(source)
    .bind(inv.phase.operator_label())
    .bind(reason)
    .bind(inv.yes_shares)
    .bind(inv.no_shares)
    .bind(inv.yes_cost + inv.no_cost)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if let Some(rid) = id {
        record_action(
            tx,
            rid,
            user_id,
            None,
            "escalated",
            &format!("escalate:{rid}:{}", Utc::now().timestamp_millis()),
            "executed",
            json!({ "source": source, "reason": reason }),
        )
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ResidualFilter {
    pub account_id: Option<Uuid>,
    pub strategy_id: Option<Uuid>,
    /// Substring of the market title or condition id.
    pub market: Option<String>,
    /// One status, or `active` (everything except resolved, the default) or `all`.
    pub status: Option<String>,
    pub min_exposure_usd: Option<Decimal>,
    pub min_age_hours: Option<i64>,
    pub max_age_hours: Option<i64>,
    /// `none` (no executable bid on a held leg), `thin`, or `ok`.
    pub liquidity: Option<String>,
    /// `risk` (default: exposure then age), `age`, `pnl`.
    pub sort: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResidualRow {
    pub id: Uuid,
    pub status: String,
    pub source: String,
    pub reason: String,
    pub engine_phase: Option<String>,
    pub market_title: Option<String>,
    pub condition_id: String,
    pub strategy_id: Uuid,
    pub strategy_name: String,
    pub account_id: Uuid,
    pub account_name: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub paired_shares: Decimal,
    pub invested_usd: Decimal,
    pub estimated_value_usd: Option<Decimal>,
    pub executable_value_usd: Option<Decimal>,
    pub unrealized_pnl_usd: Option<Decimal>,
    /// `ok`, `thin` (executable bid value below half the mark) or `none`.
    pub liquidity: String,
    pub mark_ts: Option<i64>,
    pub opened_at: chrono::DateTime<Utc>,
    pub age_secs: i64,
    pub live_orders: i32,
    pub acknowledged_at: Option<chrono::DateTime<Utc>>,
    pub resolved_at: Option<chrono::DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct ResidualDbRow {
    id: Uuid,
    status: String,
    source: String,
    reason: String,
    engine_phase: Option<String>,
    market_title: Option<String>,
    condition_id: String,
    strategy_id: Uuid,
    strategy_name: String,
    account_id: Uuid,
    account_name: String,
    yes_shares: Decimal,
    no_shares: Decimal,
    cost_usd: Decimal,
    opened_at: chrono::DateTime<Utc>,
    live_orders: i32,
    acknowledged_at: Option<chrono::DateTime<Utc>>,
    resolved_at: Option<chrono::DateTime<Utc>>,
    mark: Value,
}

/// Liquidity of a residual from its stored mark. `executable_bid_value` is None both when
/// no bid exists and when the bid depth cannot absorb the whole position; a two-sided book
/// (`mid_value` present) in the second case is thin, not empty.
pub(crate) fn classify_liquidity(exec: Option<Decimal>, mid: Option<Decimal>) -> &'static str {
    match (exec, mid) {
        (None, Some(m)) if m > Decimal::ZERO => "thin",
        (None, _) => "none",
        (Some(e), _) if e <= Decimal::ZERO => "none",
        (Some(e), Some(m)) if m > Decimal::ZERO && e * Decimal::from(2) < m => "thin",
        _ => "ok",
    }
}

pub async fn list(
    pool: &PgPool,
    user_id: Uuid,
    filter: &ResidualFilter,
) -> Result<Vec<ResidualRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let status = filter.status.clone().unwrap_or_else(|| "active".into());
    if status != "active" && status != "all" && !STATUSES.contains(&status.as_str()) {
        return Err(format!("unknown status filter {status}"));
    }
    let rows: Vec<ResidualDbRow> = sqlx::query_as(
        // The state of each strategy is put together once, not once per residual row.
        "WITH g AS MATERIALIZED (
             SELECT id, name, gdsm_state_doc(id, engine_state)->'engine'->'marks' AS marks
             FROM gdsm_strategies
             WHERE user_id = $1 AND ($3::uuid IS NULL OR id = $3)
         )
         SELECT r.id, r.status, r.source, r.reason, r.engine_phase, r.market_title, r.condition_id,
                r.strategy_id, g.name AS strategy_name, r.trading_account_id AS account_id, a.name AS account_name,
                r.yes_shares, r.no_shares, r.cost_usd, r.opened_at, r.live_orders,
                r.acknowledged_at, r.resolved_at,
                COALESCE(g.marks->r.condition_id, 'null'::jsonb) AS mark
         FROM gdsm_residuals r
         JOIN g ON g.id = r.strategy_id
         JOIN trading_accounts a ON a.id = r.trading_account_id
         WHERE r.user_id = $1
           AND ($2::uuid IS NULL OR r.trading_account_id = $2)
           AND ($3::uuid IS NULL OR r.strategy_id = $3)
           AND ($4::text IS NULL OR r.condition_id ILIKE '%' || $4 || '%' OR r.market_title ILIKE '%' || $4 || '%')
           AND ($5 = 'all' OR ($5 = 'active' AND r.status <> 'resolved') OR r.status = $5)
         ORDER BY r.opened_at DESC
         LIMIT 500",
    )
    .bind(user_id)
    .bind(filter.account_id)
    .bind(filter.strategy_id)
    .bind(filter.market.as_deref().filter(|m| !m.trim().is_empty()))
    .bind(&status)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let now = Utc::now();
    let mut out: Vec<ResidualRow> = rows
        .into_iter()
        .map(|row| {
            let mark: Option<super::analytics::MarketMark> = serde_json::from_value(row.mark).ok();
            let mid = mark.as_ref().and_then(|m| m.mid_value);
            let exec = mark.as_ref().and_then(|m| m.executable_bid_value);
            let liquidity = classify_liquidity(exec, mid);
            ResidualRow {
                id: row.id,
                status: row.status,
                source: row.source,
                reason: row.reason,
                engine_phase: row.engine_phase,
                market_title: row.market_title,
                condition_id: row.condition_id,
                strategy_id: row.strategy_id,
                strategy_name: row.strategy_name,
                account_id: row.account_id,
                account_name: row.account_name,
                paired_shares: row.yes_shares.min(row.no_shares),
                yes_shares: row.yes_shares,
                no_shares: row.no_shares,
                invested_usd: row.cost_usd,
                estimated_value_usd: mid,
                executable_value_usd: exec,
                unrealized_pnl_usd: mid.map(|m| m - row.cost_usd),
                liquidity: liquidity.into(),
                mark_ts: mark.as_ref().map(|m| m.ts),
                opened_at: row.opened_at,
                age_secs: (now - row.opened_at).num_seconds().max(0),
                live_orders: row.live_orders,
                acknowledged_at: row.acknowledged_at,
                resolved_at: row.resolved_at,
            }
        })
        .filter(|r| filter.min_exposure_usd.is_none_or(|m| r.invested_usd >= m))
        .filter(|r| filter.min_age_hours.is_none_or(|h| r.age_secs >= h * 3600))
        .filter(|r| filter.max_age_hours.is_none_or(|h| r.age_secs <= h * 3600))
        .filter(|r| {
            filter
                .liquidity
                .as_deref()
                .is_none_or(|l| l.is_empty() || l == r.liquidity)
        })
        .collect();
    match filter.sort.as_deref().unwrap_or("risk") {
        "age" => out.sort_by_key(|r| std::cmp::Reverse(r.age_secs)),
        "pnl" => out.sort_by(|a, b| {
            a.unrealized_pnl_usd
                .unwrap_or(Decimal::MIN)
                .cmp(&b.unrealized_pnl_usd.unwrap_or(Decimal::MIN))
        }),
        _ => out.sort_by(|a, b| {
            let rank = |r: &ResidualRow| match r.status.as_str() {
                "needs_attention" => 0,
                "open" => 1,
                "action_pending" => 2,
                "partially_resolved" => 3,
                "acknowledged" | "monitoring" => 4,
                _ => 5,
            };
            rank(a)
                .cmp(&rank(b))
                .then(b.invested_usd.cmp(&a.invested_usd))
                .then(b.age_secs.cmp(&a.age_secs))
        }),
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Detail
// ---------------------------------------------------------------------------

struct Loaded {
    residual: Value,
    strategy_id: Uuid,
    account_id: Uuid,
    condition_id: String,
    strategy_name: String,
    strategy_status: String,
    account_name: String,
    account_state: String,
    cfg: GdsmConfig,
    persisted: Persisted,
}

async fn load(pool: &PgPool, user_id: Uuid, rid: Uuid) -> Result<Loaded, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity)]
    let row: Option<(
        Value,
        Uuid,
        Uuid,
        String,
        String,
        String,
        String,
        String,
        Value,
        Value,
    )> = sqlx::query_as(
        "SELECT to_jsonb(r), r.strategy_id, r.trading_account_id, r.condition_id,
                    g.name, g.status, a.name, a.trading_control_state, g.config, gdsm_read_engine(g.id, gdsm_state_doc(g.id, g.engine_state)) AS engine_state
             FROM gdsm_residuals r
             JOIN gdsm_strategies g ON g.id = r.strategy_id
             JOIN trading_accounts a ON a.id = r.trading_account_id
             WHERE r.id = $1 AND r.user_id = $2",
    )
    .bind(rid)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((
        residual,
        strategy_id,
        account_id,
        condition_id,
        sname,
        sstatus,
        aname,
        astate,
        cfg,
        state,
    )) = row
    else {
        return Err("residual not found".into());
    };
    Ok(Loaded {
        residual,
        strategy_id,
        account_id,
        condition_id,
        strategy_name: sname,
        strategy_status: sstatus,
        account_name: aname,
        account_state: astate,
        cfg: serde_json::from_value(cfg).map_err(|e| e.to_string())?,
        persisted: super::store::persisted_from_json(state)?,
    })
}

fn listed<'a>(persisted: &'a Persisted, condition_id: &str) -> Option<&'a ListedMarket> {
    persisted
        .universe
        .iter()
        .find(|m| m.condition_id == condition_id)
}

fn token_ids(persisted: &Persisted, condition_id: &str) -> (String, String) {
    listed(persisted, condition_id)
        .map(|m| (m.yes_token.clone(), m.no_token.clone()))
        .unwrap_or_default()
}

/// Acquisition history from the engine's own fills (not averages stored elsewhere).
pub fn acquisition_history(engine: &EngineState, condition_id: &str) -> Value {
    let side_of: BTreeMap<&str, (OrderSide, String)> = engine
        .orders
        .iter()
        .map(|o| (o.id.as_str(), (o.side, format!("{:?}", o.leg_role))))
        .collect();
    let mut fills = Vec::new();
    let mut agg: BTreeMap<(&'static str, &'static str), (Decimal, Decimal, Decimal, u32)> =
        BTreeMap::new();
    for f in engine
        .fills
        .iter()
        .filter(|f| f.condition_id == condition_id)
    {
        let (side, role) = side_of
            .get(f.order_id.as_str())
            .cloned()
            .unwrap_or((OrderSide::Buy, "unknown".into()));
        let side_label = if side == OrderSide::Sell {
            "SELL"
        } else {
            "BUY"
        };
        let leg = liquidation::leg_name(f.leg);
        let e = agg.entry((side_label, leg)).or_default();
        e.0 += f.shares;
        e.1 += f.notional;
        e.2 += f.fee;
        e.3 += 1;
        fills.push(json!({
            "ts": f.ts,
            "outcome": leg,
            "side": side_label,
            "role": role,
            "shares": f.shares,
            "price": f.price,
            "cost": f.notional,
            "fee": f.fee,
            "order_id": f.order_id,
            "fill_id": f.id,
            "quality": f.quality,
        }));
    }
    let summary = |side: &'static str, leg: &'static str| {
        let (shares, notional, fee, n) = agg.get(&(side, leg)).cloned().unwrap_or_default();
        json!({
            "shares": shares,
            "notional": notional,
            "fees": fee,
            "fills": n,
            "average_price": (shares > Decimal::ZERO).then(|| notional / shares),
        })
    };
    let merges: Vec<Value> = engine
        .merges
        .iter()
        .filter(|m| m.condition_id == condition_id)
        .map(|m| json!(m))
        .collect();
    let orders: Vec<Value> = engine
        .orders
        .iter()
        .filter(|o| o.condition_id == condition_id)
        .map(|o| {
            json!({
                "id": o.id,
                "outcome": liquidation::leg_name(o.leg),
                "side": if o.side == OrderSide::Sell { "SELL" } else { "BUY" },
                "role": o.leg_role,
                "limit": o.limit,
                "shares": o.original_shares,
                "filled": o.filled_shares,
                "status": o.status,
                "time_in_force": o.time_in_force,
                "placed_ts": o.placed_ts,
                "cancel_effective_ts": o.cancel_effective_ts,
                "cancellation_reason": o.cancellation_reason,
                "live": o.live(),
            })
        })
        .collect();
    json!({
        "fills": fills,
        "bought": { "YES": summary("BUY", "YES"), "NO": summary("BUY", "NO") },
        "sold": { "YES": summary("SELL", "YES"), "NO": summary("SELL", "NO") },
        "merges": merges,
        "fill_count": engine.fills.iter().filter(|f| f.condition_id == condition_id).count(),
        "orders": orders,
        "open_orders": engine.orders.iter().filter(|o| o.condition_id == condition_id && o.live()).count(),
    })
}

fn control_for(account_state: &str, cfg: &GdsmConfig) -> AccountControl {
    super::control::effective_control(account_state, false, false, cfg)
}

/// Decision-support scenarios. Numbers come from the current executable book; none of them
/// is an instruction.
pub fn scenarios(
    inv: &Inventory,
    yes: Option<&BookQuote>,
    no: Option<&BookQuote>,
    cfg: &GdsmConfig,
    policy: &LiquidationPolicy,
    account_state: &str,
    now: i64,
) -> Value {
    let valuation = value_market(inv, yes, no, cfg, policy, now);
    let sell_yes = estimate_sell(yes, inv.yes_shares, None, policy, cfg.fee_bps, now);
    let sell_no = estimate_sell(no, inv.no_shares, None, policy, cfg.fee_bps, now);
    let cost = inv.yes_cost + inv.no_cost;
    let paired = inv.paired();
    let merge_collateral = paired * (Decimal::ONE - cfg.merge_fee_per_share);
    let merge_cost = paired * (inv.avg(Leg::Yes) + inv.avg(Leg::No));

    // Complete the second leg: buy the deficit leg at the ask, then merge everything paired.
    let deficit = if inv.unpaired(Leg::Yes) > eps() {
        Some(Leg::No)
    } else if inv.unpaired(Leg::No) > eps() {
        Some(Leg::Yes)
    } else {
        None
    };
    let control = control_for(account_state, cfg);
    let completion = deficit.map(|leg| {
        let needed = inv.unpaired(leg.other());
        let cap = max_second_leg_price(cfg, inv.avg(leg.other()));
        let book = match leg {
            Leg::Yes => yes,
            Leg::No => no,
        };
        let vwap = book.and_then(|q| q.book.ask_vwap(needed));
        let permitted = match control {
            AccountControl::Run => (true, "account is in RUN".to_string()),
            AccountControl::ReduceOnly { complete_second_leg: true } => (
                true,
                "SOFT CLOSE permits a risk-reducing second leg for this strategy".to_string(),
            ),
            other => (
                false,
                format!("account control {} does not permit new buys", other.label()),
            ),
        };
        let within_cap = match (vwap, cap) {
            (Some(v), Some(c)) => v <= c,
            _ => false,
        };
        let buy_cost = vwap.map(|v| v * needed);
        let fee = buy_cost.map(|c| super::engine::fee_on(c, cfg.fee_bps));
        let total_pairs = paired + needed;
        let pnl = buy_cost.map(|c| {
            total_pairs * (Decimal::ONE - cfg.merge_fee_per_share)
                - (total_pairs * inv.avg(leg.other()) + paired * inv.avg(leg) + c + fee.unwrap_or_default())
        });
        json!({
            "leg": liquidation::leg_name(leg),
            "shares_needed": needed,
            "ask_vwap": vwap,
            "max_second_leg_price": cap,
            "economically_viable": within_cap,
            "permitted": permitted.0,
            "permission_reason": permitted.1,
            "estimated_cost": buy_cost,
            "estimated_fee": fee,
            "estimated_pnl_after_merge": pnl,
            "note": if vwap.is_none() { "the visible asks cannot fill the size" } else if !within_cap { "ask is above the strategy's second-leg cap (max_pair_cost - average cost - min_net_edge)" } else { "ask is within the strategy's second-leg cap" },
        })
    });
    json!({
        "valuation": valuation,
        "options": [
            {
                "key": "hold",
                "label": "Hold and wait",
                "proceeds": Value::Null,
                "realized_pnl": Value::Null,
                "unrealized_pnl": valuation.unrealized_pnl,
                "note": "no trade; exposure and mark risk stay",
            },
            {
                "key": "complete_second_leg",
                "label": "Complete the second leg",
                "detail": completion,
                "note": if deficit.is_none() { "no unpaired exposure to complete" } else { "decision support only: the residual page does not place buy orders" },
            },
            {
                "key": "merge",
                "label": "Merge paired positions",
                "shares": paired,
                "proceeds": merge_collateral,
                "realized_pnl": merge_collateral - merge_cost,
                "available": paired > eps(),
            },
            {
                "key": "sell_yes",
                "label": "Sell YES",
                "estimate": sell_yes,
                "realized_pnl": (sell_yes.fillable > eps()).then(|| sell_yes.net - sell_yes.fillable * inv.avg(Leg::Yes)),
            },
            {
                "key": "sell_no",
                "label": "Sell NO",
                "estimate": sell_no,
                "realized_pnl": (sell_no.fillable > eps()).then(|| sell_no.net - sell_no.fillable * inv.avg(Leg::No)),
            },
            {
                "key": "sell_both",
                "label": "Sell both sides / close the residual",
                "scenario": valuation.recommended_scenario(),
                "recommended": valuation.recommended,
                "reason": valuation.recommendation_reason,
            },
            {
                "key": "monitor",
                "label": "Keep for manual monitoring",
                "unrealized_pnl": valuation.unrealized_pnl,
                "note": "acknowledge or set MONITORING; the position stays open",
            }
        ],
        "cost_basis": cost,
        "pair_cost": inv.pair_cost(),
        "paired": paired,
        "unpaired_yes": inv.unpaired(Leg::Yes),
        "unpaired_no": inv.unpaired(Leg::No),
    })
}

pub async fn detail(
    pool: &PgPool,
    client: &PublicClient,
    user_id: Uuid,
    rid: Uuid,
) -> Result<Value, String> {
    let loaded = load(pool, user_id, rid).await?;
    let now = Utc::now().timestamp();
    let cid = loaded.condition_id.clone();
    let inv = loaded
        .persisted
        .engine
        .markets
        .get(&cid)
        .cloned()
        .unwrap_or_else(|| Inventory::new(&cid, "", ""));
    let (yes_token, no_token) = token_ids(&loaded.persisted, &cid);
    let (quotes, book_errors) =
        super::market_data::fetch_quotes(client, &[yes_token.clone(), no_token.clone()]).await;
    let yes_q = quotes.get(&yes_token);
    let no_q = quotes.get(&no_token);
    let (meta, trades, yes_hist, no_hist) = tokio::join!(
        super::market_data::market_meta(client, &cid),
        super::market_data::recent_trades(client, &cid, &yes_token, &no_token),
        super::market_data::price_history(client, &yes_token),
        super::market_data::price_history(client, &no_token),
    );
    let policy = LiquidationPolicy::default();
    let notes: Vec<Value> = {
        let mut tx = begin_as(pool, Some(user_id), "user")
            .await
            .map_err(|e| e.to_string())?;
        let notes: Vec<(Uuid, Option<Uuid>, String, chrono::DateTime<Utc>)> = sqlx::query_as(
            "SELECT id, author_id, body, created_at FROM gdsm_residual_notes WHERE residual_id = $1 ORDER BY created_at",
        )
        .bind(rid)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        notes
            .into_iter()
            .map(|(id, author, body, at)| json!({"id": id, "author_id": author, "body": body, "created_at": at}))
            .collect()
    };
    let actions = action_history(pool, user_id, rid).await?;
    let book_view = |q: Option<&BookQuote>| -> Value {
        match q {
            None => json!({ "available": false }),
            Some(q) => {
                let mut bids = q.book.bids.clone();
                bids.sort_by_key(|l| std::cmp::Reverse(l.price));
                let mut asks = q.book.asks.clone();
                asks.sort_by_key(|l| l.price);
                json!({
                    "available": true,
                    "best_bid": q.book.best_bid().map(|l| l.price),
                    "best_ask": q.book.best_ask().map(|l| l.price),
                    "spread": q.book.spread(),
                    "bids": bids.into_iter().take(15).collect::<Vec<_>>(),
                    "asks": asks.into_iter().take(15).collect::<Vec<_>>(),
                    "bid_depth_usd": q.book.bid_depth_usd(),
                    "tick": q.book.tick_size,
                    "min_order_size": q.min_order_size,
                    "fetched_at": q.fetched_at,
                    "venue_ts": q.venue_ts,
                    "book_age_secs": q.venue_ts.map(|t| (now - t).max(0)),
                })
            }
        }
    };
    let last_trade = |outcome: &str| -> Option<Decimal> {
        trades
            .as_ref()
            .ok()
            .and_then(|t| t.iter().find(|p| p.outcome == outcome).map(|p| p.price))
    };
    let change = |hist: &Result<Vec<super::market_data::PricePoint>, String>,
                  secs: i64|
     -> Option<Decimal> {
        let h = hist.as_ref().ok()?;
        let last = h.last()?;
        let base = h.iter().rev().find(|p| p.t <= last.t - secs)?;
        Some(last.p - base.p)
    };
    Ok(json!({
        "residual": loaded.residual,
        "strategy": {
            "id": loaded.strategy_id,
            "name": loaded.strategy_name,
            "status": loaded.strategy_status,
            "config": {
                "max_pair_cost": loaded.cfg.max_pair_cost,
                "min_net_edge": loaded.cfg.min_net_edge,
                "fee_bps": loaded.cfg.fee_bps,
                "merge_fee_per_share": loaded.cfg.merge_fee_per_share,
                "residual_policy": loaded.cfg.residual_policy,
                "unwind_enabled": loaded.cfg.unwind_enabled,
                "soft_close_complete_second_leg": loaded.cfg.soft_close_complete_second_leg,
            },
        },
        "account": {
            "id": loaded.account_id,
            "name": loaded.account_name,
            "trading_control_state": loaded.account_state,
        },
        "market": {
            "condition_id": cid,
            "title": listed(&loaded.persisted, &cid).map(|m| m.title.clone()).or(Some(inv.title.clone())),
            "event_group": listed(&loaded.persisted, &cid).map(|m| m.event_group.clone()),
            "yes_token": yes_token,
            "no_token": no_token,
            "end_ts": listed(&loaded.persisted, &cid).map(|m| m.end_ts),
            "tags": listed(&loaded.persisted, &cid).map(|m| m.tags.clone()),
            "in_universe": listed(&loaded.persisted, &cid).is_some(),
            "engine_phase": inv.phase.operator_label(),
            "first_fill_ts": inv.first_fill_ts,
            "last_fill_ts": inv.last_fill_ts,
            "meta": meta,
        },
        "position": {
            "yes_shares": inv.yes_shares,
            "no_shares": inv.no_shares,
            "yes_cost": inv.yes_cost,
            "no_cost": inv.no_cost,
            "yes_avg": inv.avg(Leg::Yes),
            "no_avg": inv.avg(Leg::No),
            "paired": inv.paired(),
            "unpaired_yes": inv.unpaired(Leg::Yes),
            "unpaired_no": inv.unpaired(Leg::No),
            "merged_shares": inv.merged_shares,
            "realized_pnl": inv.realized,
            "last_residual": inv.last_residual,
        },
        "history": acquisition_history(&loaded.persisted.engine, &cid),
        "live_market": {
            "fetched_at": now,
            "yes": book_view(yes_q),
            "no": book_view(no_q),
            "book_errors": book_errors,
            "last_trade": { "YES": last_trade("YES"), "NO": last_trade("NO") },
            "recent_trades": trades.as_ref().ok(),
            "trades_error": trades.as_ref().err(),
            "price_history": {
                "YES": yes_hist.as_ref().ok(),
                "NO": no_hist.as_ref().ok(),
                "error": yes_hist.as_ref().err().or(no_hist.as_ref().err()),
            },
            "change_24h": { "YES": change(&yes_hist, 86_400), "NO": change(&no_hist, 86_400) },
            "stored_mark": loaded.persisted.engine.marks.get(&cid),
        },
        "analysis": scenarios(&inv, yes_q, no_q, &loaded.cfg, &policy, &loaded.account_state, now),
        "policy": policy,
        "notes": notes,
        "actions": actions,
    }))
}

pub async fn action_history(pool: &PgPool, user_id: Uuid, rid: Uuid) -> Result<Vec<Value>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Uuid,
        Option<Uuid>,
        String,
        Value,
        String,
        String,
        Value,
        Option<String>,
        chrono::DateTime<Utc>,
    )> = sqlx::query_as(
        "SELECT id, actor_id, action, params, idempotency_key, status, result, error, created_at
             FROM gdsm_residual_actions WHERE residual_id = $1 ORDER BY created_at, id",
    )
    .bind(rid)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(id, actor, action, params, key, status, result, error, at)| {
                json!({
                    "id": id, "actor_id": actor, "action": action, "params": params,
                    "idempotency_key": key, "status": status, "result": result, "error": error,
                    "created_at": at,
                })
            },
        )
        .collect())
}

// ---------------------------------------------------------------------------
// Operator actions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActionRequest {
    /// `cancel_orders`, `merge`, `sell`, `close`, `acknowledge`, `note`, `set_status`.
    pub action: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub confirm: Option<bool>,
    /// `YES` / `NO` for `sell`.
    #[serde(default)]
    pub leg: Option<String>,
    #[serde(default)]
    pub shares: Option<Decimal>,
    /// Minimum acceptable price for `sell` (operator price constraint).
    #[serde(default)]
    pub min_price: Option<Decimal>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug)]
pub enum ActionError {
    BadRequest(String),
    NotFound,
    Conflict(String),
    Internal(String),
}

impl From<String> for ActionError {
    fn from(value: String) -> Self {
        ActionError::Internal(value)
    }
}

fn parse_leg(raw: Option<&str>) -> Result<Leg, ActionError> {
    match raw.map(|s| s.to_ascii_uppercase()) {
        Some(ref s) if s == "YES" => Ok(Leg::Yes),
        Some(ref s) if s == "NO" => Ok(Leg::No),
        _ => Err(ActionError::BadRequest("leg must be YES or NO".into())),
    }
}

fn trading_action(action: &str) -> bool {
    matches!(action, "cancel_orders" | "merge" | "sell" | "close")
}

/// What an action would do, computed with the same functions it would execute.
pub async fn preview_action(
    pool: &PgPool,
    client: &PublicClient,
    user_id: Uuid,
    rid: Uuid,
    req: &ActionRequest,
) -> Result<Value, ActionError> {
    let loaded = load(pool, user_id, rid).await.map_err(|e| {
        if e == "residual not found" {
            ActionError::NotFound
        } else {
            ActionError::Internal(e)
        }
    })?;
    let now = Utc::now().timestamp();
    let cid = loaded.condition_id.clone();
    let inv = loaded
        .persisted
        .engine
        .markets
        .get(&cid)
        .cloned()
        .unwrap_or_else(|| Inventory::new(&cid, "", ""));
    let (yes_token, no_token) = token_ids(&loaded.persisted, &cid);
    let (quotes, errors) =
        super::market_data::fetch_quotes(client, &[yes_token.clone(), no_token.clone()]).await;
    let policy = LiquidationPolicy::default();
    let blocked = action_blocked(&loaded.account_state, &req.action);
    let body = match req.action.as_str() {
        "sell" => {
            let leg = parse_leg(req.leg.as_deref())?;
            let available = liquidation::sellable_shares(&loaded.persisted.engine, &cid, leg);
            let shares = req.shares.unwrap_or(available);
            let quote = quotes.get(if leg == Leg::Yes {
                &yes_token
            } else {
                &no_token
            });
            let est = estimate_sell(
                quote,
                shares,
                req.min_price,
                &policy,
                loaded.cfg.fee_bps,
                now,
            );
            json!({
                "action": "sell",
                "leg": liquidation::leg_name(leg),
                "requested_shares": shares,
                "available_shares": available,
                "exceeds_position": shares > available + eps(),
                "estimate": est,
                "estimated_realized_pnl": (est.fillable > eps()).then(|| est.net - est.fillable * inv.avg(leg)),
            })
        }
        "merge" => {
            let paired = inv.paired();
            let shares = req.shares.unwrap_or(paired).min(paired);
            json!({
                "action": "merge",
                "shares": shares,
                "collateral": shares * (Decimal::ONE - loaded.cfg.merge_fee_per_share),
                "realized_pnl": shares * (Decimal::ONE - loaded.cfg.merge_fee_per_share)
                    - shares * (inv.avg(Leg::Yes) + inv.avg(Leg::No)),
            })
        }
        "close" => {
            let valuation = value_market(
                &inv,
                quotes.get(&yes_token),
                quotes.get(&no_token),
                &loaded.cfg,
                &policy,
                now,
            );
            json!({ "action": "close", "scenario": valuation.recommended_scenario(), "valuation": valuation })
        }
        "cancel_orders" => json!({
            "action": "cancel_orders",
            "live_orders": live_orders(&loaded.persisted.engine, Some(&cid)),
            "cancel_delay_secs": loaded.cfg.cancel_delay_secs,
            "note": "cancels are requests: an order can still fill until the cancel is effective",
        }),
        other => json!({ "action": other }),
    };
    Ok(json!({
        "preview": body,
        "book_errors": errors,
        "blocked": blocked,
        "generated_at": now,
        "requires_confirmation": trading_action(&req.action),
    }))
}

/// Reason an action is refused in the account's current mode, if it is.
fn action_blocked(account_state: &str, action: &str) -> Option<String> {
    if !trading_action(action) || action == "cancel_orders" {
        return None;
    }
    match TradingControlState::parse(account_state) {
        Some(TradingControlState::KillSwitch) => Some(
            "EMERGENCY STOP is active: no orders can be submitted. Move the account to SOFT CLOSE to reduce positions.".into(),
        ),
        Some(TradingControlState::HardCloseInProgress) => {
            Some("HARD CLOSE is in progress and owns liquidation for this account.".into())
        }
        None => Some(format!("unknown account state {account_state}")),
        _ => None,
    }
}

pub async fn execute_action(
    pool: &PgPool,
    client: &PublicClient,
    actor: Uuid,
    rid: Uuid,
    req: ActionRequest,
) -> Result<Value, ActionError> {
    let key = req
        .idempotency_key
        .clone()
        .filter(|k| !k.trim().is_empty() && k.len() <= 200)
        .ok_or_else(|| ActionError::BadRequest("idempotency_key is required".into()))?;
    if trading_action(&req.action) && req.confirm != Some(true) {
        return Err(ActionError::BadRequest(
            "confirmation required: preview the action, then submit with confirm=true".into(),
        ));
    }
    if !matches!(
        req.action.as_str(),
        "cancel_orders" | "merge" | "sell" | "close" | "acknowledge" | "note" | "set_status"
    ) {
        return Err(ActionError::BadRequest(format!(
            "unknown action {}",
            req.action
        )));
    }
    if let Some(existing) = existing_action(pool, actor, rid, &key).await? {
        return Ok(existing);
    }
    // Books are read before the transaction so no lock is held across network calls.
    let quotes = if matches!(req.action.as_str(), "sell" | "close") {
        let loaded = load(pool, actor, rid).await.map_err(|e| {
            if e == "residual not found" {
                ActionError::NotFound
            } else {
                ActionError::Internal(e)
            }
        })?;
        let (y, n) = token_ids(&loaded.persisted, &loaded.condition_id);
        super::market_data::fetch_quotes(client, &[y, n]).await.0
    } else {
        BTreeMap::new()
    };
    match run_action(pool, actor, rid, &key, &req, &quotes).await {
        Ok(value) => Ok(value),
        Err(err) => {
            let (status, message) = match &err {
                ActionError::BadRequest(m) | ActionError::Conflict(m) => ("rejected", m.clone()),
                ActionError::Internal(m) => ("failed", m.clone()),
                ActionError::NotFound => return Err(err),
            };
            record_failure(pool, actor, rid, &key, &req, status, &message).await;
            Err(err)
        }
    }
}

async fn existing_action(
    pool: &PgPool,
    user_id: Uuid,
    rid: Uuid,
    key: &str,
) -> Result<Option<Value>, ActionError> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| ActionError::Internal(e.to_string()))?;
    let row: Option<(Uuid, String, String, Value, Option<String>)> = sqlx::query_as(
        "SELECT id, action, status, result, error FROM gdsm_residual_actions
         WHERE residual_id = $1 AND idempotency_key = $2",
    )
    .bind(rid)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ActionError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ActionError::Internal(e.to_string()))?;
    Ok(row.map(|(id, action, status, result, error)| {
        json!({
            "action_id": id, "action": action, "status": status, "result": result,
            "error": error, "duplicate": true,
        })
    }))
}

async fn record_failure(
    pool: &PgPool,
    actor: Uuid,
    rid: Uuid,
    key: &str,
    req: &ActionRequest,
    status: &str,
    message: &str,
) {
    let Ok(mut tx) = begin_as(pool, Some(actor), "user").await else {
        return;
    };
    let _ = sqlx::query(
        "INSERT INTO gdsm_residual_actions
            (residual_id, user_id, actor_id, action, params, idempotency_key, status, error, completed_at)
         SELECT r.id, r.user_id, $2, $3, $4, $5, $6, $7, now() FROM gdsm_residuals r WHERE r.id = $1
         ON CONFLICT (residual_id, idempotency_key) DO NOTHING",
    )
    .bind(rid)
    .bind(actor)
    .bind(&req.action)
    .bind(serde_json::to_value(req).unwrap_or_default())
    .bind(key)
    .bind(status)
    .bind(message)
    .execute(&mut *tx)
    .await;
    let _ = sqlx::query(
        "INSERT INTO audit_log (actor_user_id, action, target, metadata) VALUES ($1, $2, $3, $4)",
    )
    .bind(actor)
    .bind(format!("gdsm_residual_{}_{}", req.action, status))
    .bind(rid.to_string())
    .bind(json!({ "idempotency_key": key, "error": message }))
    .execute(&mut *tx)
    .await;
    let _ = tx.commit().await;
}

async fn run_action(
    pool: &PgPool,
    actor: Uuid,
    rid: Uuid,
    key: &str,
    req: &ActionRequest,
    quotes: &BTreeMap<String, BookQuote>,
) -> Result<Value, ActionError> {
    let mut tx = begin_as(pool, Some(actor), "user")
        .await
        .map_err(|e| ActionError::Internal(e.to_string()))?;
    let row: Option<(Uuid, Uuid, Uuid, String, String)> = sqlx::query_as(
        "SELECT user_id, strategy_id, trading_account_id, condition_id, status
         FROM gdsm_residuals WHERE id = $1 AND user_id = $2",
    )
    .bind(rid)
    .bind(actor)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ActionError::Internal(e.to_string()))?;
    let Some((owner, strategy_id, account_id, cid, status)) = row else {
        return Err(ActionError::NotFound);
    };
    // Claim the idempotency key inside the transaction. A concurrent request with the same
    // key waits on the unique index and then sees the committed result.
    let claimed: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO gdsm_residual_actions (residual_id, user_id, actor_id, action, params, idempotency_key, status)
         VALUES ($1, $2, $3, $4, $5, $6, 'pending')
         ON CONFLICT (residual_id, idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(rid)
    .bind(owner)
    .bind(actor)
    .bind(&req.action)
    .bind(serde_json::to_value(req).unwrap_or_default())
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ActionError::Internal(e.to_string()))?;
    let Some(action_id) = claimed else {
        drop(tx);
        return existing_action(pool, actor, rid, key)
            .await?
            .ok_or_else(|| ActionError::Conflict("action with this key is in progress".into()));
    };

    let (result, action_status) = match req.action.as_str() {
        "acknowledge" => {
            sqlx::query(
                "UPDATE gdsm_residuals SET
                    status = CASE WHEN status IN ('open', 'needs_attention') THEN 'acknowledged' ELSE status END,
                    acknowledged_at = now(), acknowledged_by = $2, updated_at = now()
                 WHERE id = $1",
            )
            .bind(rid)
            .bind(actor)
            .execute(&mut *tx)
            .await
            .map_err(|e| ActionError::Internal(e.to_string()))?;
            (
                json!({ "acknowledged": true, "note": "acknowledged does not close the position" }),
                "executed",
            )
        }
        "note" => {
            let body = req.note.clone().unwrap_or_default();
            let body = body.trim();
            if body.is_empty() || body.len() > 4000 {
                return Err(ActionError::BadRequest(
                    "note must be 1-4000 characters".into(),
                ));
            }
            let note_id: Uuid = sqlx::query_scalar(
                "INSERT INTO gdsm_residual_notes (residual_id, user_id, author_id, body) VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(rid)
            .bind(owner)
            .bind(actor)
            .bind(body)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| ActionError::Internal(e.to_string()))?;
            (json!({ "note_id": note_id }), "executed")
        }
        "set_status" => {
            let next = req.status.clone().unwrap_or_default();
            if !matches!(
                next.as_str(),
                "open" | "acknowledged" | "monitoring" | "needs_attention"
            ) {
                return Err(ActionError::BadRequest(
                    "status can be set to open, acknowledged, monitoring or needs_attention; RESOLVED is set only when the position is verified flat".into(),
                ));
            }
            if status == "resolved" {
                return Err(ActionError::BadRequest(
                    "a resolved residual is history and cannot change".into(),
                ));
            }
            sqlx::query("UPDATE gdsm_residuals SET status = $2, updated_at = now() WHERE id = $1")
                .bind(rid)
                .bind(&next)
                .execute(&mut *tx)
                .await
                .map_err(|e| ActionError::Internal(e.to_string()))?;
            (json!({ "from": status, "to": next }), "executed")
        }
        _ => {
            if status == "resolved" {
                return Err(ActionError::BadRequest(
                    "the residual is resolved; nothing to trade".into(),
                ));
            }
            trade(
                &mut tx,
                actor,
                owner,
                account_id,
                strategy_id,
                rid,
                &cid,
                key,
                req,
                quotes,
            )
            .await?
        }
    };
    sqlx::query(
        "UPDATE gdsm_residual_actions SET status = $2, result = $3, completed_at = now() WHERE id = $1",
    )
    .bind(action_id)
    .bind(action_status)
    .bind(&result)
    .execute(&mut *tx)
    .await
    .map_err(|e| ActionError::Internal(e.to_string()))?;
    sqlx::query(
        "INSERT INTO audit_log (actor_user_id, action, target, metadata) VALUES ($1, $2, $3, $4)",
    )
    .bind(actor)
    .bind(format!("gdsm_residual_{}", req.action))
    .bind(rid.to_string())
    .bind(json!({
        "residual_id": rid,
        "strategy_id": strategy_id,
        "condition_id": cid,
        "idempotency_key": key,
        "status": action_status,
        "result": result,
    }))
    .execute(&mut *tx)
    .await
    .map_err(|e| ActionError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ActionError::Internal(e.to_string()))?;
    Ok(json!({
        "action_id": action_id,
        "action": req.action,
        "status": action_status,
        "result": result,
        "duplicate": false,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn trade(
    tx: &mut crate::db::Tx<'_>,
    actor: Uuid,
    owner: Uuid,
    account_id: Uuid,
    strategy_id: Uuid,
    rid: Uuid,
    cid: &str,
    key: &str,
    req: &ActionRequest,
    quotes: &BTreeMap<String, BookQuote>,
) -> Result<(Value, &'static str), ActionError> {
    let ctx = super::control::lock_account(tx, account_id, Some(owner))
        .await
        .map_err(ActionError::Internal)?;
    if ctx.account_type != "paper" {
        return Err(ActionError::BadRequest(
            "GDSM residual actions are paper-only".into(),
        ));
    }
    if let Some(reason) = action_blocked(&ctx.state, &req.action) {
        return Err(ActionError::Conflict(reason));
    }
    if ctx.global_kill && req.action != "cancel_orders" {
        return Err(ActionError::Conflict("the global kill switch is on".into()));
    }
    lock_owner(tx, strategy_id)
        .await
        .map_err(ActionError::Internal)?;
    let (strategy_status, _, _, cfg, mut persisted) = lock_parts(tx, strategy_id)
        .await
        .map_err(ActionError::BadRequest)?;
    let now = Utc::now().timestamp();
    let policy = LiquidationPolicy::default();
    let action_key = format!("residual:{rid}:{key}");
    let (yes_token, no_token) = token_ids(&persisted, cid);
    let quote_for = |leg: Leg| -> Option<&BookQuote> {
        quotes.get(if leg == Leg::Yes {
            &yes_token
        } else {
            &no_token
        })
    };
    let engine = &mut persisted.engine;
    let mut journal: Vec<(String, String, Value)> = Vec::new();
    let (result, status) = match req.action.as_str() {
        "cancel_orders" => {
            let n = request_cancels(
                engine,
                &cfg,
                Some(cid),
                "operator cancel from residual page",
                now,
            );
            if n > 0 {
                sqlx::query("UPDATE gdsm_residuals SET status = 'action_pending', updated_at = now() WHERE id = $1")
                    .bind(rid)
                    .execute(&mut **tx)
                    .await
                    .map_err(|e| ActionError::Internal(e.to_string()))?;
            }
            (
                json!({
                    "cancels_requested": n,
                    "cancel_effective_after_secs": cfg.cancel_delay_secs,
                    "note": "orders stay cancel-pending (and can fill) until the cancel is effective",
                }),
                "executed",
            )
        }
        "merge" => {
            let rec = execute_merge(engine, &cfg, cid, req.shares, &action_key, now)
                .map_err(ActionError::BadRequest)?;
            journal.push((
                "merge".into(),
                format!("{strategy_id}:{}", rec.id),
                json!(rec),
            ));
            (json!({ "merge": rec }), "executed")
        }
        "sell" => {
            let leg = parse_leg(req.leg.as_deref())?;
            let shares = req
                .shares
                .ok_or_else(|| ActionError::BadRequest("shares is required for sell".into()))?;
            if shares <= Decimal::ZERO {
                return Err(ActionError::BadRequest("shares must be positive".into()));
            }
            if let Some(p) = req.min_price {
                if p <= Decimal::ZERO || p >= Decimal::ONE {
                    return Err(ActionError::BadRequest(
                        "min_price must be between 0 and 1".into(),
                    ));
                }
            }
            let quote = quote_for(leg).ok_or_else(|| {
                ActionError::Conflict(
                    "order book unavailable: refresh market data and try again".into(),
                )
            })?;
            let exec = execute_sell(
                engine,
                &cfg,
                &SellRequest {
                    condition_id: cid.into(),
                    leg,
                    shares,
                    min_price: req.min_price,
                    key: action_key.clone(),
                    role: OrderLegRole::ManualSell,
                },
                quote,
                &policy,
                now,
            )
            .map_err(ActionError::BadRequest)?;
            for f in engine.fills.iter().filter(|f| f.order_id == exec.order_id) {
                journal.push(("fill".into(), format!("{strategy_id}:{}", f.id), json!(f)));
            }
            let st = match exec.status.as_str() {
                "filled" | "already_executed" => "executed",
                _ => "partial",
            };
            (json!({ "sell": exec }), st)
        }
        "close" => {
            let inv = engine
                .markets
                .get(cid)
                .cloned()
                .ok_or_else(|| ActionError::BadRequest("no position in this market".into()))?;
            let valuation = value_market(
                &inv,
                quote_for(Leg::Yes),
                quote_for(Leg::No),
                &cfg,
                &policy,
                now,
            );
            let scenario = valuation.recommended_scenario().clone();
            let request_n = request_cancels(
                engine,
                &cfg,
                Some(cid),
                "operator close from residual page",
                now,
            );
            let mut steps = Vec::new();
            if scenario.merge_shares > eps() {
                let rec = execute_merge(
                    engine,
                    &cfg,
                    cid,
                    Some(scenario.merge_shares),
                    &format!("{action_key}:merge"),
                    now,
                )
                .map_err(ActionError::BadRequest)?;
                journal.push((
                    "merge".into(),
                    format!("{strategy_id}:{}", rec.id),
                    json!(rec),
                ));
                steps.push(json!({ "merge": rec }));
            }
            let mut complete = true;
            for leg in [Leg::Yes, Leg::No] {
                let shares =
                    liquidation::order_shares(liquidation::sellable_shares(engine, cid, leg));
                if shares <= eps() {
                    continue;
                }
                let Some(quote) = quote_for(leg) else {
                    complete = false;
                    steps.push(json!({ "leg": liquidation::leg_name(leg), "error": "order book unavailable" }));
                    continue;
                };
                match execute_sell(
                    engine,
                    &cfg,
                    &SellRequest {
                        condition_id: cid.into(),
                        leg,
                        shares,
                        min_price: None,
                        key: format!("{action_key}:{}", liquidation::leg_name(leg)),
                        role: OrderLegRole::ManualSell,
                    },
                    quote,
                    &policy,
                    now,
                ) {
                    Ok(exec) => {
                        if exec.unfilled > eps() {
                            complete = false;
                        }
                        for f in engine.fills.iter().filter(|f| f.order_id == exec.order_id) {
                            journal.push((
                                "fill".into(),
                                format!("{strategy_id}:{}", f.id),
                                json!(f),
                            ));
                        }
                        steps.push(json!({ "sell": exec }));
                    }
                    Err(err) => {
                        complete = false;
                        steps.push(json!({ "leg": liquidation::leg_name(leg), "error": err }));
                    }
                }
            }
            let remaining = engine
                .markets
                .get(cid)
                .map(|m| (m.yes_shares, m.no_shares))
                .unwrap_or_default();
            (
                json!({
                    "scenario": scenario.name,
                    "cancels_requested": request_n,
                    "steps": steps,
                    "remaining_yes": remaining.0,
                    "remaining_no": remaining.1,
                    "complete": complete && remaining.0 <= eps() && remaining.1 <= eps(),
                }),
                if complete { "executed" } else { "partial" },
            )
        }
        other => return Err(ActionError::BadRequest(format!("unknown action {other}"))),
    };
    for (kind, jkey, payload) in journal {
        insert_journal(tx, owner, strategy_id, &kind, &jkey, payload)
            .await
            .map_err(ActionError::Internal)?;
    }
    save_locked(tx, owner, strategy_id, &persisted, &strategy_status)
        .await
        .map_err(ActionError::Internal)?;
    sync_from_engine(tx, owner, account_id, strategy_id, &persisted, now)
        .await
        .map_err(ActionError::Internal)?;
    let _ = actor;
    Ok((result, status))
}

#[cfg(test)]
mod liquidity_tests {
    use super::classify_liquidity;
    use rust_decimal::Decimal;

    fn d(v: i64) -> Option<Decimal> {
        Some(Decimal::from(v))
    }

    #[test]
    fn no_bid_at_all_is_none() {
        assert_eq!(classify_liquidity(None, None), "none");
        assert_eq!(classify_liquidity(d(0), d(10)), "none");
    }

    #[test]
    fn depth_short_of_the_position_is_thin() {
        assert_eq!(classify_liquidity(None, d(22)), "thin");
        assert_eq!(classify_liquidity(d(4), d(10)), "thin");
    }

    #[test]
    fn full_depth_is_ok() {
        assert_eq!(classify_liquidity(d(9), d(10)), "ok");
    }
}
