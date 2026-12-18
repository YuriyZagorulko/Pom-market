//! Position-level risk view and alerts.
//!
//! Alerts are informational. No alert sells, cancels or changes a mode: the policy
//! `ALERT_POLICY` is fixed to `notify_only`, and nothing in this module mutates state.

use chrono::Utc;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

use super::analytics::MarketMark;
use super::engine::{dec, EngineState, Inventory, OrderSide};
use super::liquidation::live_orders;
use super::store::persisted_from_json;

/// What alerts may do. Only `notify_only` exists: alerts never trigger orders.
pub const ALERT_POLICY: &str = "notify_only";

pub const STALE_MARK_SECS: i64 = 600;
pub const UNPAIRED_ALERT_SECS: i64 = 3600;
pub const RESOLUTION_SOON_SECS: i64 = 24 * 3600;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Alert {
    pub code: &'static str,
    /// `info`, `warning` or `critical`.
    pub severity: &'static str,
    pub message: String,
}

fn alert(code: &'static str, severity: &'static str, message: String) -> Alert {
    Alert {
        code,
        severity,
        message,
    }
}

/// Alerts for one position. Pure: the same inputs always give the same alerts.
pub fn position_alerts(
    inv: &Inventory,
    mark: Option<&MarketMark>,
    end_ts: Option<i64>,
    live_buy_orders: usize,
    account_blocks_buys: bool,
    now: i64,
) -> Vec<Alert> {
    let mut out = Vec::new();
    let eps = dec("0.0000001");
    if inv.yes_shares <= eps && inv.no_shares <= eps {
        return out;
    }
    let cost = inv.yes_cost + inv.no_cost;
    let unpaired = (inv.yes_shares - inv.no_shares).abs();
    if super::residuals::residual_phase(inv.phase) {
        out.push(alert(
            "residual",
            "warning",
            format!(
                "position is in residual phase {:?}: manual review",
                inv.phase
            ),
        ));
    }
    if unpaired > eps {
        let age = inv.unpaired_since.map(|t| now - t).unwrap_or(0);
        if age >= UNPAIRED_ALERT_SECS {
            out.push(alert(
                "unpaired_exposure",
                "warning",
                format!("{unpaired} unpaired shares for {}h", age / 3600),
            ));
        }
        if let Some(end) = end_ts {
            if end > now && end - now <= RESOLUTION_SOON_SECS {
                out.push(alert(
                    "resolution_soon",
                    "warning",
                    format!(
                        "market ends in {}h with {unpaired} unpaired shares",
                        (end - now) / 3600
                    ),
                ));
            }
        }
    }
    match mark {
        None => out.push(alert(
            "no_mark",
            "warning",
            "no valuation recorded for this position yet".into(),
        )),
        Some(m) => {
            let liquidity = if m.unavailable {
                "none"
            } else {
                super::residuals::classify_liquidity(m.executable_bid_value, m.mid_value)
            };
            if liquidity == "none" {
                out.push(alert(
                    "no_bid",
                    "critical",
                    "no executable bid: the position cannot currently be sold".into(),
                ));
            } else if m.executable_bid_value.is_none() {
                out.push(alert(
                    "thin_book",
                    "critical",
                    "bid depth cannot absorb the whole position: only part of it can be sold now"
                        .into(),
                ));
            }
            if now - m.ts > STALE_MARK_SECS {
                out.push(alert(
                    "stale_mark",
                    "warning",
                    format!("valuation is {}s old", now - m.ts),
                ));
            }
            if let Some(mid) = m.mid_value {
                if cost > Decimal::ZERO {
                    let ratio = mid / cost;
                    if ratio < dec("0.5") {
                        out.push(alert(
                            "drawdown",
                            "critical",
                            format!("mark {mid} is below 50% of cost {cost}"),
                        ));
                    } else if ratio < dec("0.8") {
                        out.push(alert(
                            "drawdown",
                            "warning",
                            format!("mark {mid} is below 80% of cost {cost}"),
                        ));
                    }
                }
            }
        }
    }
    if account_blocks_buys && live_buy_orders > 0 {
        out.push(alert(
            "orders_while_blocked",
            "critical",
            format!("{live_buy_orders} buy orders still resting while the account blocks buys (cancels pending)"),
        ));
    }
    out
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "critical" => 2,
        "warning" => 1,
        _ => 0,
    }
}

fn live_buys(engine: &EngineState, cid: &str) -> usize {
    engine
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy && o.condition_id == cid)
        .count()
}

/// Every open GDSM position of the user (optionally one account), with alerts, riskiest first.
pub async fn positions_risk(
    pool: &PgPool,
    user_id: Uuid,
    account_id: Option<Uuid>,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Uuid,
        String,
        Uuid,
        String,
        String,
        Value,
        Option<chrono::DateTime<Utc>>,
    )> = sqlx::query_as(
        "SELECT g.id, g.name, a.id, a.name, a.trading_control_state, gdsm_read_engine(g.id, gdsm_state_doc(g.id, g.engine_state)) AS engine_state, g.deleted_at
             FROM gdsm_strategies g JOIN trading_accounts a ON a.id = g.trading_account_id
             WHERE g.user_id = $1 AND ($2::uuid IS NULL OR a.id = $2)
             ORDER BY a.name, g.name",
    )
    .bind(user_id)
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let global_kill = super::control::global_kill(&mut tx).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let now = Utc::now().timestamp();
    let mut positions = Vec::new();
    for (sid, sname, aid, aname, astate, state, deleted_at) in rows {
        let persisted = persisted_from_json(state)?;
        let blocks = global_kill
            || crate::trading_control::TradingControlState::parse(&astate)
                .map(|s| s.blocks_buy())
                .unwrap_or(true);
        for (cid, inv) in &persisted.engine.markets {
            if inv.yes_shares <= dec("0.0000001") && inv.no_shares <= dec("0.0000001") {
                continue;
            }
            let mark = persisted.engine.marks.get(cid);
            let end_ts = persisted
                .universe
                .iter()
                .find(|m| &m.condition_id == cid)
                .map(|m| m.end_ts);
            let buys = live_buys(&persisted.engine, cid);
            let alerts = position_alerts(inv, mark, end_ts, buys, blocks, now);
            let cost = inv.yes_cost + inv.no_cost;
            let worst = alerts
                .iter()
                .map(|a| severity_rank(a.severity))
                .max()
                .unwrap_or(0);
            positions.push((
                worst,
                cost,
                json!({
                    "strategy_id": sid,
                    "strategy_name": sname,
                    "archived": deleted_at.is_some(),
                    "account_id": aid,
                    "account_name": aname,
                    "account_state": astate,
                    "condition_id": cid,
                    "market_title": inv.title,
                    "phase": inv.phase,
                    "yes_shares": inv.yes_shares,
                    "no_shares": inv.no_shares,
                    "paired_shares": inv.paired(),
                    "unpaired_shares": (inv.yes_shares - inv.no_shares).abs(),
                    "cost_usd": cost,
                    "mark_mid_usd": mark.and_then(|m| m.mid_value),
                    "mark_executable_usd": mark.and_then(|m| m.executable_bid_value),
                    "unrealized_pnl_usd": mark.and_then(|m| m.mid_value).map(|v| v - cost),
                    "mark_ts": mark.map(|m| m.ts),
                    "end_ts": end_ts,
                    "first_fill_ts": inv.first_fill_ts,
                    "unpaired_since": inv.unpaired_since,
                    "live_orders": live_orders(&persisted.engine, Some(cid)),
                    "live_buy_orders": buys,
                    "alerts": alerts,
                }),
            ));
        }
    }
    positions.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let critical = positions.iter().filter(|p| p.0 == 2).count();
    let warning = positions.iter().filter(|p| p.0 == 1).count();
    Ok(json!({
        "generated_at": now,
        "alert_policy": ALERT_POLICY,
        "alert_policy_note": "Alerts are notifications only. No alert places, cancels or sells an order.",
        "counts": { "positions": positions.len(), "critical": critical, "warning": warning },
        "positions": positions.into_iter().map(|p| p.2).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::InventoryPhase;

    fn inv(yes: &str, no: &str) -> Inventory {
        let mut i = Inventory::new("c1", "g", "Market");
        i.yes_shares = dec(yes);
        i.no_shares = dec(no);
        i.yes_cost = dec(yes) * dec("0.4");
        i.no_cost = dec(no) * dec("0.5");
        i
    }

    fn mark(mid: &str, exec: Option<&str>, ts: i64) -> MarketMark {
        MarketMark {
            mid_value: Some(dec(mid)),
            executable_bid_value: exec.map(dec),
            unwind_proceeds_after_fees: None,
            unavailable: false,
            ts,
        }
    }

    #[test]
    fn flat_position_has_no_alerts() {
        assert!(position_alerts(&inv("0", "0"), None, None, 0, false, 100).is_empty());
    }

    #[test]
    fn healthy_paired_position_has_no_alerts() {
        let i = inv("10", "10"); // cost 9
        let m = mark("9.5", Some("9.0"), 1000);
        assert!(position_alerts(&i, Some(&m), Some(10_000_000), 0, false, 1000).is_empty());
    }

    #[test]
    fn no_bid_is_critical_and_stale_mark_warns() {
        let i = inv("10", "10");
        let mut m = mark("9", None, 0);
        m.mid_value = None; // one-sided book: no bid at all
        let a = position_alerts(&i, Some(&m), None, 0, false, STALE_MARK_SECS + 1);
        assert!(a
            .iter()
            .any(|x| x.code == "no_bid" && x.severity == "critical"));
        assert!(!a.iter().any(|x| x.code == "thin_book"));
        assert!(a.iter().any(|x| x.code == "stale_mark"));
    }

    #[test]
    fn depth_short_of_the_position_is_thin_not_no_bid() {
        let i = inv("10", "10");
        let a = position_alerts(&i, Some(&mark("9", None, 0)), None, 0, false, 0);
        assert!(a
            .iter()
            .any(|x| x.code == "thin_book" && x.severity == "critical"));
        assert!(!a.iter().any(|x| x.code == "no_bid"));
    }

    #[test]
    fn drawdown_thresholds() {
        let i = inv("10", "10"); // cost 9
        let w = position_alerts(&i, Some(&mark("6", Some("6"), 0)), None, 0, false, 0);
        assert!(w
            .iter()
            .any(|x| x.code == "drawdown" && x.severity == "warning"));
        let c = position_alerts(&i, Some(&mark("4", Some("4"), 0)), None, 0, false, 0);
        assert!(c
            .iter()
            .any(|x| x.code == "drawdown" && x.severity == "critical"));
    }

    #[test]
    fn unpaired_and_resolution_soon() {
        let mut i = inv("10", "0");
        i.unpaired_since = Some(0);
        i.phase = InventoryPhase::ResidualReview;
        let now = UNPAIRED_ALERT_SECS;
        let a = position_alerts(
            &i,
            Some(&mark("4", Some("3.9"), now)),
            Some(now + 3600),
            0,
            false,
            now,
        );
        let codes: Vec<_> = a.iter().map(|x| x.code).collect();
        assert!(codes.contains(&"unpaired_exposure"));
        assert!(codes.contains(&"resolution_soon"));
        assert!(codes.contains(&"residual"));
    }

    #[test]
    fn resting_buys_under_blocked_account_are_critical() {
        let i = inv("10", "10");
        let a = position_alerts(&i, Some(&mark("9", Some("9"), 0)), None, 2, true, 0);
        assert!(a.iter().any(|x| x.code == "orders_while_blocked"));
        let b = position_alerts(&i, Some(&mark("9", Some("9"), 0)), None, 2, false, 0);
        assert!(!b.iter().any(|x| x.code == "orders_while_blocked"));
    }
}
