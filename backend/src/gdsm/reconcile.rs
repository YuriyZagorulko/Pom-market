//! Reconciliation of one GDSM paper engine state.
//!
//! GDSM's "exchange" is the paper order book inside `engine_state`. Reconciling
//! means proving that the positions, orders and cash it reports are internally
//! consistent and match the full fill and merge history, and that the account
//! control is respected. A failed check blocks new trading for the account
//! (see `control::effective_control`) until a later reconciliation passes.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{dec, AccountControl, EngineState, Leg, OrderSide, OrderStatus};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReconcileCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReconcileReport {
    pub ok: bool,
    pub at: i64,
    pub checks: Vec<ReconcileCheck>,
    /// Open, partially filled or cancel-pending orders.
    pub live_orders: usize,
    pub live_buy_orders: usize,
    /// Orders whose cancel was requested but is not effective yet.
    pub pending_cancels: usize,
    /// Open or partially filled buys that the account control does not permit. Must be zero
    /// once the control has been enforced.
    pub forbidden_buy_orders: usize,
    pub positions: usize,
}

fn tolerance() -> Decimal {
    dec("0.000001")
}

fn check(checks: &mut Vec<ReconcileCheck>, name: &str, passed: bool, detail: String) {
    checks.push(ReconcileCheck {
        name: name.into(),
        passed,
        detail,
    });
}

/// The four pre-trade checks depend only on balances, inventory and live orders.
pub(super) fn live_checks(state: &EngineState) -> Vec<ReconcileCheck> {
    let mut checks = Vec::new();
    let cap = &state.capital;
    check(
        &mut checks,
        "cash_identity",
        cap.identity_ok(),
        format!(
            "bankroll {} + realized {} vs available {} + reserved {} + invested {}",
            cap.bankroll, cap.realized, cap.available, cap.reserved, cap.invested
        ),
    );

    let live_reserved: Decimal = state
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    let reserved_ok = (cap.reserved - live_reserved).abs() <= dec("0.01");
    check(
        &mut checks,
        "reserved_matches_orders",
        reserved_ok,
        format!("reserved {} vs live orders {}", cap.reserved, live_reserved),
    );

    let negative: Vec<String> = state
        .markets
        .values()
        .filter(|m| {
            m.yes_shares < Decimal::ZERO
                || m.no_shares < Decimal::ZERO
                || m.yes_cost < Decimal::ZERO
                || m.no_cost < Decimal::ZERO
        })
        .map(|m| m.condition_id.clone())
        .collect();
    check(
        &mut checks,
        "no_negative_inventory",
        negative.is_empty(),
        if negative.is_empty() {
            "no negative shares or cost".into()
        } else {
            format!("negative inventory in {}", negative.join(", "))
        },
    );

    let mut legs: BTreeMap<(&str, Leg, OrderSide), usize> = BTreeMap::new();
    for order in state.orders.iter().filter(|o| o.live()) {
        *legs
            .entry((order.condition_id.as_str(), order.leg, order.side))
            .or_default() += 1;
    }
    let duplicates: Vec<String> = legs
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|((c, l, s), n)| format!("{c} {l:?} {s:?} x{n}"))
        .collect();
    check(
        &mut checks,
        "no_duplicate_live_orders",
        duplicates.is_empty(),
        if duplicates.is_empty() {
            "at most one live order per market, leg and side".into()
        } else {
            duplicates.join("; ")
        },
    );

    checks
}

/// Reconcile `state` as it stands under `control`, including the full execution history.
pub fn reconcile(state: &EngineState, control: AccountControl, now: i64) -> ReconcileReport {
    let mut checks = live_checks(state);
    let duplicate_check = checks.pop().expect("live checks include duplicate orders");
    // Shares from the full history: buys - sells - merged, per market and leg.
    let side_of: BTreeMap<&str, OrderSide> = state
        .orders
        .iter()
        .map(|o| (o.id.as_str(), o.side))
        .collect();
    let mut history: BTreeMap<(&str, Leg), Decimal> = BTreeMap::new();
    let mut by_order: BTreeMap<&str, Decimal> = BTreeMap::new();
    let mut orphan_fills = 0usize;
    for fill in &state.fills {
        let Some(side) = side_of.get(fill.order_id.as_str()) else {
            orphan_fills += 1;
            continue;
        };
        let signed = if *side == OrderSide::Sell {
            -fill.shares
        } else {
            fill.shares
        };
        *history
            .entry((fill.condition_id.as_str(), fill.leg))
            .or_default() += signed;
        *by_order.entry(fill.order_id.as_str()).or_default() += fill.shares;
    }
    check(
        &mut checks,
        "fills_reference_orders",
        orphan_fills == 0,
        format!("{orphan_fills} fills without an order"),
    );
    let mut mismatched = Vec::new();
    for (cid, inv) in &state.markets {
        if state.settle_keys.iter().any(|k| k.contains(cid.as_str())) {
            continue;
        }
        for leg in [Leg::Yes, Leg::No] {
            let expected = history
                .get(&(cid.as_str(), leg))
                .copied()
                .unwrap_or_default()
                - inv.merged_shares;
            if (expected - inv.shares(leg)).abs() > tolerance() {
                mismatched.push(format!(
                    "{cid} {leg:?}: held {} vs history {}",
                    inv.shares(leg),
                    expected
                ));
            }
        }
    }
    check(
        &mut checks,
        "inventory_matches_fill_history",
        mismatched.is_empty(),
        if mismatched.is_empty() {
            format!("{} markets match fills and merges", state.markets.len())
        } else {
            mismatched.join("; ")
        },
    );

    let mut bad_orders = Vec::new();
    for order in &state.orders {
        let filled = by_order.get(order.id.as_str()).copied().unwrap_or_default();
        if (filled - order.filled_shares).abs() > tolerance() {
            bad_orders.push(format!(
                "{}: filled {} vs fills {}",
                order.id, order.filled_shares, filled
            ));
        }
        if order.filled_shares > order.original_shares + tolerance() {
            bad_orders.push(format!("{}: overfilled", order.id));
        }
    }
    check(
        &mut checks,
        "orders_match_fills",
        bad_orders.is_empty(),
        if bad_orders.is_empty() {
            format!("{} orders match their fills", state.orders.len())
        } else {
            bad_orders.join("; ")
        },
    );

    checks.push(duplicate_check);

    let live_orders = state.orders.iter().filter(|o| o.live()).count();
    let live_buy_orders = state
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
        .count();
    let pending_cancels = state
        .orders
        .iter()
        .filter(|o| o.live() && o.status == OrderStatus::CancelPending)
        .count();
    let forbidden_buy_orders = state
        .orders
        .iter()
        .filter(|o| {
            o.live()
                && o.side == OrderSide::Buy
                && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
        })
        .filter(|o| match control {
            AccountControl::Run => false,
            AccountControl::ReduceOnly {
                complete_second_leg: true,
            } => state
                .markets
                .get(&o.condition_id)
                .map(|m| o.remaining() > m.unpaired(o.leg.other()) + tolerance())
                .unwrap_or(true),
            _ => true,
        })
        .count();
    let forbidden_sells = if control.blocks_strategy_logic() {
        state
            .orders
            .iter()
            .filter(|o| {
                o.live()
                    && o.side == OrderSide::Sell
                    && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
            })
            .count()
    } else {
        0
    };
    check(
        &mut checks,
        "account_control_respected",
        forbidden_buy_orders == 0 && forbidden_sells == 0,
        format!(
            "control {}: {forbidden_buy_orders} buy and {forbidden_sells} sell orders still resting that it forbids; {pending_cancels} cancels pending",
            control.label()
        ),
    );

    ReconcileReport {
        ok: checks.iter().all(|c| c.passed),
        at: now,
        checks,
        live_orders,
        live_buy_orders,
        pending_cancels,
        forbidden_buy_orders,
        positions: state
            .markets
            .values()
            .filter(|m| m.yes_shares > tolerance() || m.no_shares > tolerance())
            .count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{FillQuality, FillRecord, Inventory, RestingOrder};

    fn filled_state() -> EngineState {
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("0xm", "g", "M");
        inv.yes_shares = dec("10");
        inv.yes_cost = dec("4");
        state.markets.insert("0xm".into(), inv);
        state.capital.available -= dec("4");
        state.capital.invested += dec("4");
        state.orders.push(RestingOrder {
            id: "o1".into(),
            condition_id: "0xm".into(),
            original_shares: dec("10"),
            filled_shares: dec("10"),
            limit: dec("0.4"),
            status: OrderStatus::Filled,
            ..Default::default()
        });
        state.fills.push(FillRecord {
            id: "f1".into(),
            order_id: "o1".into(),
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            price: dec("0.4"),
            shares: dec("10"),
            notional: dec("4"),
            fee: Decimal::ZERO,
            quality: FillQuality::ConfirmedThrough,
            ts: 1,
            print_price: None,
            observed_ts: None,
            cancel_effective_ts: None,
            cancel_requested_ts: None,
        });
        state
    }

    #[test]
    fn consistent_state_passes() {
        let report = reconcile(&filled_state(), AccountControl::Run, 10);
        assert!(report.ok, "{:?}", report.checks);
        assert_eq!(report.positions, 1);
    }

    #[test]
    fn inventory_without_fill_history_fails() {
        let mut state = filled_state();
        state.markets.get_mut("0xm").unwrap().yes_shares = dec("12");
        let report = reconcile(&state, AccountControl::Run, 10);
        assert!(!report.ok);
        assert!(report
            .checks
            .iter()
            .any(|c| c.name == "inventory_matches_fill_history" && !c.passed));
    }

    #[test]
    fn an_open_buy_under_soft_close_fails_until_cancelled() {
        let mut state = filled_state();
        state.capital.available -= dec("5");
        state.capital.reserved += dec("5");
        state.orders.push(RestingOrder {
            id: "o2".into(),
            condition_id: "0xm".into(),
            leg: Leg::No,
            original_shares: dec("10"),
            reserved_usd: dec("5"),
            limit: dec("0.5"),
            ..Default::default()
        });
        let soft = AccountControl::ReduceOnly {
            complete_second_leg: false,
        };
        let report = reconcile(&state, soft, 10);
        assert!(!report.ok);
        assert_eq!(report.forbidden_buy_orders, 1);
        state.orders[1].status = OrderStatus::CancelPending;
        let report = reconcile(&state, soft, 10);
        assert!(report.ok, "{:?}", report.checks);
        assert_eq!(report.pending_cancels, 1);
        // The same bid is a permitted second leg when the policy allows completion.
        state.orders[1].status = OrderStatus::Open;
        let complete = AccountControl::ReduceOnly {
            complete_second_leg: true,
        };
        assert!(reconcile(&state, complete, 10).ok);
    }

    #[test]
    fn duplicate_live_orders_fail() {
        let mut state = EngineState::new(dec("1000"));
        for id in ["a", "b"] {
            state.orders.push(RestingOrder {
                id: id.into(),
                condition_id: "0xm".into(),
                original_shares: dec("10"),
                reserved_usd: dec("1"),
                limit: dec("0.1"),
                ..Default::default()
            });
        }
        state.capital.available -= dec("2");
        state.capital.reserved += dec("2");
        let report = reconcile(&state, AccountControl::Run, 1);
        assert!(report
            .checks
            .iter()
            .any(|c| c.name == "no_duplicate_live_orders" && !c.passed));
    }
}
