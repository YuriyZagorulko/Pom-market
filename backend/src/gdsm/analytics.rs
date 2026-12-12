//! Trading performance, capital efficiency, and mark-to-market (not mid-as-liquidation).

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::engine::{
    dec, friction, EngineState, GdsmConfig, Inventory, InventoryPhase, Leg, MarketSnap, OrderSide,
    OrderStatus,
};
use super::residual::{bid_side_vwap, heavy_leg};

fn zero() -> Decimal {
    Decimal::ZERO
}

fn min_d(a: Decimal, b: Decimal) -> Decimal {
    if a < b {
        a
    } else {
        b
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct QuoteBlock {
    pub action: String,
    pub reason: String,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct CancelMeta {
    pub class: String,
    pub reason: String,
    pub placed_ts: i64,
    pub improvement_ticks: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct MarketMark {
    pub mid_value: Option<Decimal>,
    pub executable_bid_value: Option<Decimal>,
    pub unwind_proceeds_after_fees: Option<Decimal>,
    pub unavailable: bool,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct PerformanceSnapshot {
    pub first_leg_fills: u64,
    pub second_leg_fills: u64,
    pub completed_pairs: u64,
    pub partially_paired: u64,
    pub unpaired_positions: u64,
    pub residual_positions: u64,
    pub residual_age_secs_max: Option<i64>,
    pub merge_count: u64,
    pub merge_pnl: Decimal,
    pub unwind_pnl: Decimal,
    pub realized_pnl: Decimal,
    pub unrealized_mid: Option<Decimal>,
    pub unrealized_executable: Option<Decimal>,
    pub net_pnl_mid: Option<Decimal>,
    pub net_pnl_executable: Option<Decimal>,
    pub available_capital: Decimal,
    pub reserved_capital: Decimal,
    pub invested_cost_basis: Decimal,
    pub mark_to_market_mid: Option<Decimal>,
    pub executable_liquidation: Option<Decimal>,
    pub unwind_proceeds: Option<Decimal>,
    pub capital_utilization: Decimal,
    pub capital_tied_residual: Decimal,
    pub utilization_by_market: BTreeMap<String, Decimal>,
    pub utilization_by_event: BTreeMap<String, Decimal>,
    pub order_fill_rate: Option<Decimal>,
    pub cancellation_to_fill_ratio: Option<Decimal>,
    pub avg_order_lifetime_secs: Option<Decimal>,
    pub avg_second_leg_secs: Option<Decimal>,
    pub pair_completion_rate: Option<Decimal>,
    pub marks_unavailable: bool,
    /// Valuation of resolved positions at redemption minus their cost (2026-12-12). Already
    /// inside `unrealized_*` / `net_pnl_*`; shown so it is never mistaken for trading P&L.
    #[serde(default)]
    pub resolution_valuation_pnl: Decimal,
    /// Cost-basis equity corrected by `resolution_valuation_pnl`.
    #[serde(default)]
    pub valued_equity: Decimal,
}

pub fn mid_price(snap: &MarketSnap, leg: Leg) -> Option<Decimal> {
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let bid = book.best_bid()?.price;
    let ask = book.best_ask()?.price;
    Some((bid + ask) / dec("2"))
}

pub fn mark_inventory(
    inv: &Inventory,
    snap: Option<&MarketSnap>,
    cfg: &GdsmConfig,
    now: i64,
) -> MarketMark {
    let Some(snap) = snap else {
        return MarketMark {
            unavailable: true,
            ts: now,
            ..MarketMark::default()
        };
    };
    let mut mid = zero();
    let mut exe = zero();
    let mut unwind = zero();
    let mut mid_ok = true;
    let mut exe_ok = true;
    for (leg, shares) in [(Leg::Yes, inv.yes_shares), (Leg::No, inv.no_shares)] {
        if shares <= dec("0.0000001") {
            continue;
        }
        match mid_price(snap, leg) {
            Some(px) => mid += px * shares,
            None => mid_ok = false,
        }
        let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
        match bid_side_vwap(book, shares) {
            Some(px) => {
                let notional = px * shares;
                let fee = notional * Decimal::from(cfg.fee_bps) / Decimal::from(10_000);
                exe += notional;
                unwind += notional - fee;
            }
            None => exe_ok = false,
        }
    }
    MarketMark {
        mid_value: if mid_ok { Some(mid) } else { None },
        executable_bid_value: if exe_ok { Some(exe) } else { None },
        unwind_proceeds_after_fees: if exe_ok { Some(unwind) } else { None },
        unavailable: !mid_ok && !exe_ok,
        ts: now,
    }
}

pub fn is_residual_phase(phase: InventoryPhase) -> bool {
    matches!(
        phase,
        InventoryPhase::ManualResidual
            | InventoryPhase::ResidualWaiting
            | InventoryPhase::UnwindRequired
            | InventoryPhase::UnwindInProgress
            | InventoryPhase::ResidualClosed
    )
}

pub fn snapshot(
    state: &EngineState,
    cfg: &GdsmConfig,
    snaps: &[MarketSnap],
    now: i64,
) -> PerformanceSnapshot {
    let snap_by: BTreeMap<&str, &MarketSnap> =
        snaps.iter().map(|s| (s.condition_id.as_str(), s)).collect();
    let mut first_leg_fills = 0u64;
    let mut second_leg_fills = 0u64;
    for inv in state.markets.values() {
        if inv.first_fill_ts.is_some() {
            first_leg_fills += 1;
        }
        if inv.opposite_leg_first_fill_ts.is_some() {
            second_leg_fills += 1;
        }
    }
    let mut completed_pairs = 0u64;
    let mut partially_paired = 0u64;
    let mut unpaired_positions = 0u64;
    let mut residual_positions = 0u64;
    let mut residual_age_max: Option<i64> = None;
    let mut tied = zero();
    let mut util_m = BTreeMap::new();
    let mut util_e: BTreeMap<String, Decimal> = BTreeMap::new();
    let mut mid_sum = zero();
    let mut exe_sum = zero();
    let mut unwind_sum = zero();
    let mut mid_ok = true;
    let mut exe_ok = true;
    let mut any_mark = false;

    for inv in state.markets.values() {
        let paired = inv.paired();
        let unpaired = inv.unpaired(Leg::Yes) + inv.unpaired(Leg::No);
        if paired > dec("0.0000001") && unpaired <= dec("0.0000001") {
            completed_pairs += 1;
        } else if paired > dec("0.0000001") {
            partially_paired += 1;
        } else if unpaired > dec("0.0000001") {
            unpaired_positions += 1;
        }
        if is_residual_phase(inv.phase) && unpaired > dec("0.0000001") {
            residual_positions += 1;
            if let Some(age) = inv.unpaired_since.map(|t| now - t) {
                residual_age_max = Some(residual_age_max.map(|m| m.max(age)).unwrap_or(age));
            }
            tied += inv.unpaired_cost();
        }
        let invested = inv.yes_cost + inv.no_cost;
        util_m.insert(inv.condition_id.clone(), invested);
        *util_e.entry(inv.event_group.clone()).or_insert(zero()) += invested;
        let mark = match state.resolved_markets.get(&inv.condition_id) {
            Some(res) => super::resolution::resolution_mark(inv, res.winner, now),
            None => mark_inventory(
                inv,
                snap_by.get(inv.condition_id.as_str()).copied(),
                cfg,
                now,
            ),
        };
        any_mark = true;
        match mark.mid_value {
            Some(v) => mid_sum += v,
            None => mid_ok = false,
        }
        match mark.executable_bid_value {
            Some(v) => exe_sum += v,
            None => exe_ok = false,
        }
        match mark.unwind_proceeds_after_fees {
            Some(v) => unwind_sum += v,
            None => {}
        }
    }

    let bankroll = state.capital.bankroll;
    let deployed = state.capital.deployed();
    let util = if bankroll > zero() {
        deployed / bankroll
    } else {
        zero()
    };
    let fills = state.fills.len() as u64;
    let buy_fills = state
        .fills
        .iter()
        .filter(|f| {
            !state
                .orders
                .iter()
                .any(|o| o.id == f.order_id && o.side == OrderSide::Sell)
        })
        .count() as u64;
    let placed_like = state.stats.orders_placed.max(state.orders.len() as u64);
    let fill_rate = if placed_like > 0 {
        Some(Decimal::from(fills) / Decimal::from(placed_like))
    } else {
        None
    };
    let ctf = if fills > 0 {
        Some(Decimal::from(state.stats.cancelled) / Decimal::from(fills.max(1)))
    } else if state.stats.cancelled > 0 {
        None
    } else {
        Some(zero())
    };
    let avg_life = if !state.stats.order_lifetimes_secs.is_empty() {
        let n = Decimal::from(state.stats.order_lifetimes_secs.len() as u64);
        let s: i64 = state.stats.order_lifetimes_secs.iter().sum();
        Some(Decimal::from(s) / n)
    } else {
        None
    };
    let avg_second = if !state.stats.second_leg_secs.is_empty() {
        let n = Decimal::from(state.stats.second_leg_secs.len() as u64);
        let s: i64 = state.stats.second_leg_secs.iter().sum();
        Some(Decimal::from(s) / n)
    } else {
        None
    };
    let markets_traded = state
        .markets
        .values()
        .filter(|m| m.yes_shares + m.no_shares + m.merged_shares > zero())
        .count() as u64;
    let pair_rate = if markets_traded > 0 {
        Some(Decimal::from(state.stats.markets_paired) / Decimal::from(markets_traded))
    } else {
        None
    };

    let unwind_pnl: Decimal = state
        .fills
        .iter()
        .filter(|f| {
            state
                .orders
                .iter()
                .any(|o| o.id == f.order_id && o.side == OrderSide::Sell)
        })
        .map(|f| {
            // Approximate: sell notional already in realized via reduce.
            zero()
        })
        .sum();
    let _ = (buy_fills, unwind_pnl, friction(cfg, dec("0.5"), dec("0.5")));

    let unreal_mid = if any_mark && mid_ok {
        Some(mid_sum - state.capital.invested)
    } else {
        None
    };
    let unreal_exe = if any_mark && exe_ok {
        Some(exe_sum - state.capital.invested)
    } else {
        None
    };

    PerformanceSnapshot {
        first_leg_fills,
        second_leg_fills,
        completed_pairs,
        partially_paired,
        unpaired_positions,
        residual_positions,
        residual_age_secs_max: residual_age_max,
        merge_count: state.merges.len() as u64,
        merge_pnl: state.stats.merge_pnl,
        unwind_pnl: state.stats.unwind_pnl,
        realized_pnl: state.capital.realized,
        unrealized_mid: unreal_mid,
        unrealized_executable: unreal_exe,
        net_pnl_mid: unreal_mid.map(|u| state.capital.realized + u),
        net_pnl_executable: unreal_exe.map(|u| state.capital.realized + u),
        available_capital: state.capital.available,
        reserved_capital: state.capital.reserved,
        invested_cost_basis: state.capital.invested,
        mark_to_market_mid: if mid_ok && any_mark {
            Some(mid_sum)
        } else {
            None
        },
        executable_liquidation: if exe_ok && any_mark {
            Some(exe_sum)
        } else {
            None
        },
        unwind_proceeds: if exe_ok && any_mark {
            Some(unwind_sum)
        } else {
            None
        },
        capital_utilization: util,
        capital_tied_residual: tied,
        utilization_by_market: util_m,
        utilization_by_event: util_e,
        order_fill_rate: fill_rate,
        cancellation_to_fill_ratio: ctf,
        avg_order_lifetime_secs: avg_life,
        avg_second_leg_secs: avg_second,
        pair_completion_rate: pair_rate,
        marks_unavailable: any_mark && (!mid_ok || !exe_ok) || snaps.is_empty(),
        resolution_valuation_pnl: super::resolution::summary(state).valuation_pnl,
        valued_equity: super::resolution::valued_equity(state),
    }
}

/// Event-group exposure: unpaired inventory + reserved live orders (no double count).
pub fn event_group_exposure(state: &EngineState, group: &str) -> Decimal {
    let unpaired = state.group_unpaired(group);
    let pending = state
        .orders
        .iter()
        .filter(|o| o.live())
        .filter(|o| {
            state
                .markets
                .get(&o.condition_id)
                .map(|m| m.event_group == group)
                .unwrap_or(false)
        })
        .map(|o| {
            if o.side == OrderSide::Buy && o.reserved_usd <= zero() {
                o.limit * o.remaining()
            } else {
                o.reserved_usd
            }
        })
        .sum::<Decimal>();
    unpaired + pending
}

pub fn remaining_second_leg_shares(inv: &Inventory, live_second_remaining: Decimal) -> Decimal {
    let Some(heavy) = heavy_leg(inv) else {
        return zero();
    };
    (inv.unpaired(heavy) - live_second_remaining).max(zero())
}

pub fn live_buy_remaining(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    state
        .orders
        .iter()
        .filter(|o| {
            o.condition_id == condition_id && o.leg == leg && o.side == OrderSide::Buy && o.live()
        })
        .map(|o| o.remaining())
        .sum()
}

/// Overlay the last persisted marks onto a performance snapshot.
///
/// Missing or `unavailable` marks stay missing. This does not invent a mid,
/// bid, or last-trade substitute. `marks_unavailable` is true only when some
/// share-bearing position lacks a complete stored mid or executable bid.
pub fn apply_persisted_marks(state: &EngineState, perf: &mut PerformanceSnapshot) {
    let eps = dec("0.0000001");
    let mut any = false;
    let mut mid_ok = true;
    let mut exe_ok = true;
    let mut mid_sum = zero();
    let mut exe_sum = zero();
    let mut unwind_sum = zero();
    for inv in state.markets.values() {
        if inv.yes_shares + inv.no_shares <= eps {
            continue;
        }
        any = true;
        let Some(mark) = state.marks.get(&inv.condition_id) else {
            mid_ok = false;
            exe_ok = false;
            continue;
        };
        if mark.unavailable {
            mid_ok = false;
            exe_ok = false;
            continue;
        }
        match mark.mid_value {
            Some(v) => mid_sum += v,
            None => mid_ok = false,
        }
        match mark.executable_bid_value {
            Some(v) => exe_sum += v,
            None => exe_ok = false,
        }
        if let Some(v) = mark.unwind_proceeds_after_fees {
            unwind_sum += v;
        }
    }
    if !any {
        perf.marks_unavailable = false;
        perf.unrealized_mid = None;
        perf.unrealized_executable = None;
        perf.net_pnl_mid = None;
        perf.net_pnl_executable = None;
        perf.mark_to_market_mid = None;
        perf.executable_liquidation = None;
        perf.unwind_proceeds = None;
        return;
    }
    perf.marks_unavailable = !mid_ok || !exe_ok;
    perf.mark_to_market_mid = mid_ok.then_some(mid_sum);
    perf.executable_liquidation = exe_ok.then_some(exe_sum);
    perf.unwind_proceeds = exe_ok.then_some(unwind_sum);
    perf.unrealized_mid = mid_ok.then_some(mid_sum - state.capital.invested);
    perf.unrealized_executable = exe_ok.then_some(exe_sum - state.capital.invested);
    perf.net_pnl_mid = perf.unrealized_mid.map(|u| state.capital.realized + u);
    perf.net_pnl_executable = perf
        .unrealized_executable
        .map(|u| state.capital.realized + u);
}

pub fn operator_view(state: &EngineState, cfg: &GdsmConfig, now: i64) -> serde_json::Value {
    let mut perf = snapshot(state, cfg, &[], now);
    apply_persisted_marks(state, &mut perf);
    let markets: Vec<serde_json::Value> = state
        .markets
        .values()
        .map(|m| {
            serde_json::json!({
                "condition_id": m.condition_id,
                "title": m.title,
                "event_group": m.event_group,
                "phase": format!("{:?}", m.phase),
                "lifecycle": m.phase.operator_label(),
                "yes_shares": m.yes_shares,
                "no_shares": m.no_shares,
                "unpaired_cost": m.unpaired_cost(),
                "residual_age_secs": m.unpaired_since.map(|t| (now - t).max(0)),
                "quote_block": state.quote_blocks.get(&m.condition_id),
                "last_residual": m.last_residual,
                "mark": state.marks.get(&m.condition_id),
            })
        })
        .collect();
    let mut group_exposure: BTreeMap<String, Decimal> = BTreeMap::new();
    for m in state.markets.values() {
        group_exposure
            .entry(m.event_group.clone())
            .or_insert_with(|| event_group_exposure(state, &m.event_group));
    }
    let last_cancels: Vec<serde_json::Value> = state
        .cancel_meta
        .iter()
        .take(32)
        .map(|(id, meta)| {
            serde_json::json!({
                "order_id": id,
                "class": meta.class,
                "reason": meta.reason,
            })
        })
        .collect();
    serde_json::json!({
        "performance": perf,
        "markets": markets,
        "quote_blocks": state.quote_blocks,
        "residual_policy": cfg.residual_policy,
        "event_group_exposure": group_exposure,
        "last_cancellations": last_cancels,
        "open_orders": state.orders.iter().filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending)).count(),
        // 2026-12-10: execution / pair / unpaired / financial metrics, the unpaired lifecycle
        // report and the marked equity curve. Unavailable values are null, never zero.
        "strategy_metrics": super::metrics::compute(state, cfg, now),
        // Unpaired caps in force: dollars, and shares of the configured bankroll when dynamic.
        "exposure_limits": super::exposure_limits::view(cfg, state.capital.bankroll),
        "unpaired_positions": state.unpaired_report.values().collect::<Vec<_>>(),
        "equity_curve": state.equity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{paper_10k, Book, EngineState, Inventory, Level, MarketSnap};

    fn snap() -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "g".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("1000"),
            yes: Book {
                bids: vec![Level {
                    price: dec("0.40"),
                    size: dec("100"),
                }],
                asks: vec![Level {
                    price: dec("0.42"),
                    size: dec("100"),
                }],
                tick_size: dec("0.01"),
            },
            no: Book {
                bids: vec![Level {
                    price: dec("0.55"),
                    size: dec("100"),
                }],
                asks: vec![Level {
                    price: dec("0.57"),
                    size: dec("100"),
                }],
                tick_size: dec("0.01"),
            },
            trades: vec![],
            data_ok: true,
            book_ts: 1,
            venue_confirmed_ts: 0,
            jump: zero(),
            volatility: zero(),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: 9_999,
            tags: vec![],
            binary: true,
            signed_flow: zero(),
        }
    }

    #[test]
    fn executable_mark_is_bid_not_mid() {
        let cfg = paper_10k();
        let mut inv = Inventory::new("c1", "g", "t");
        inv.no_shares = dec("10");
        inv.no_cost = dec("4");
        let mark = mark_inventory(&inv, Some(&snap()), &cfg, 10);
        assert_eq!(mark.executable_bid_value, Some(dec("5.5")));
        assert_eq!(mark.mid_value, Some(dec("5.6")));
        assert!(!mark.unavailable);
    }

    #[test]
    fn missing_book_is_unavailable() {
        let cfg = paper_10k();
        let mut inv = Inventory::new("c1", "g", "t");
        inv.no_shares = dec("10");
        inv.no_cost = dec("4");
        let mark = mark_inventory(&inv, None, &cfg, 10);
        assert!(mark.unavailable);
        assert!(mark.executable_bid_value.is_none());
    }

    #[test]
    fn remaining_second_leg_never_overbuys() {
        let mut inv = Inventory::new("c1", "g", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("40");
        assert_eq!(remaining_second_leg_shares(&inv, dec("20")), dec("80"));
        assert_eq!(remaining_second_leg_shares(&inv, dec("100")), zero());
        assert_eq!(remaining_second_leg_shares(&inv, dec("120")), zero());
    }

    #[test]
    fn snapshot_does_not_fabricate_unrealized_without_books() {
        let cfg = paper_10k();
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.no_shares = dec("10");
        inv.no_cost = dec("4");
        state.capital.invested = dec("4");
        state.capital.available = dec("9996");
        state.markets.insert("c1".into(), inv);
        let snap = snapshot(&state, &cfg, &[], 50);
        assert!(snap.unrealized_executable.is_none());
        assert!(snap.marks_unavailable);
    }

    #[test]
    fn operator_view_uses_persisted_marks_instead_of_an_empty_book() {
        let cfg = paper_10k();
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.yes_shares = dec("20");
        inv.yes_cost = dec("13.8");
        state.capital.invested = dec("13.8");
        state.capital.available = dec("9986.2");
        state.markets.insert("c1".into(), inv);
        state.marks.insert(
            "c1".into(),
            MarketMark {
                mid_value: Some(dec("14")),
                executable_bid_value: Some(dec("13")),
                unwind_proceeds_after_fees: Some(dec("12.5")),
                unavailable: false,
                ts: 50,
            },
        );
        let view = operator_view(&state, &cfg, 60);
        let perf = &view["performance"];
        assert_eq!(perf["marks_unavailable"], false);
        assert_eq!(perf["unrealized_mid"], serde_json::json!("0.2"));
        assert_eq!(perf["unrealized_executable"], serde_json::json!("-0.8"));
        assert_eq!(perf["invested_cost_basis"], serde_json::json!("13.8"));
    }

    #[test]
    fn operator_view_keeps_marks_unavailable_when_the_stored_mark_is() {
        let cfg = paper_10k();
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.yes_shares = dec("20");
        inv.yes_cost = dec("13.8");
        state.capital.invested = dec("13.8");
        state.markets.insert("c1".into(), inv);
        state.marks.insert(
            "c1".into(),
            MarketMark {
                mid_value: None,
                executable_bid_value: None,
                unwind_proceeds_after_fees: None,
                unavailable: true,
                ts: 50,
            },
        );
        let view = operator_view(&state, &cfg, 60);
        assert_eq!(view["performance"]["marks_unavailable"], true);
        assert!(view["performance"]["unrealized_mid"].is_null());
        assert!(view["performance"]["unrealized_executable"].is_null());
    }
}
