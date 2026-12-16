//! Read-only projection of a GDSM strategy's persistent order book.
//!
//! The engine owns the order lifecycle (`EngineState::orders`); this module only *derives*
//! UI/API rows from it, so there is one source of truth and no second order store. Every number
//! is copied from the order or derived from it plus current inventory — never recomputed with
//! rules that differ from the engine's.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{json, Value};

use super::audit::dec_str;
use super::engine::{EngineState, Leg, OrderSide, OrderStatus};
use super::store::ListedMarket;

/// Order rows for the dashboard, newest first.
///
/// `books` maps `condition_id` to `(yes_best_bid, no_best_bid)` from the latest tick; missing
/// books render as `null` rather than being guessed.
pub fn order_rows(
    engine: &EngineState,
    universe: &[ListedMarket],
    now: i64,
    books: &BTreeMap<String, (Option<Decimal>, Option<Decimal>)>,
) -> Vec<Value> {
    order_page(engine, universe, now, books, 0, usize::MAX)
}

pub(crate) fn order_page(
    engine: &EngineState,
    universe: &[ListedMarket],
    now: i64,
    books: &BTreeMap<String, (Option<Decimal>, Option<Decimal>)>,
    offset: usize,
    limit: usize,
) -> Vec<Value> {
    let tokens: BTreeMap<&str, (&str, &str)> = universe
        .iter()
        .map(|m| {
            (
                m.condition_id.as_str(),
                (m.yes_token.as_str(), m.no_token.as_str()),
            )
        })
        .collect();
    let titles: BTreeMap<&str, &str> = universe
        .iter()
        .map(|m| (m.condition_id.as_str(), m.title.as_str()))
        .collect();

    engine
        .orders
        .iter()
        .rev()
        .skip(offset)
        .take(limit)
        .map(|order| {
            let (yes_token, no_token) = tokens
                .get(order.condition_id.as_str())
                .copied()
                .unwrap_or(("", ""));
            let token_id = if order.leg == Leg::Yes {
                yes_token
            } else {
                no_token
            };
            let other_avg = engine
                .markets
                .get(&order.condition_id)
                .filter(|m| m.shares(order.leg.other()) > Decimal::ZERO)
                .map(|m| m.avg(order.leg.other()));
            let pair_cost = other_avg.map(|avg| order.limit + avg);
            let best_bid = books.get(&order.condition_id).and_then(|(yes, no)| {
                if order.leg == Leg::Yes {
                    *yes
                } else {
                    *no
                }
            });
            json!({
                "order_id": order.id,
                "market_id": order.condition_id,
                "market_title": titles.get(order.condition_id.as_str()).copied().unwrap_or(""),
                "token_id": token_id,
                "outcome": leg_label(order.leg),
                "side": match order.side { OrderSide::Buy => "buy", OrderSide::Sell => "sell" },
                "limit_price": dec_str(order.limit),
                "original_quantity": dec_str(order.original_shares),
                "filled_quantity": dec_str(order.filled_shares),
                "remaining_quantity": dec_str(order.remaining()),
                "average_fill_price": dec_str(order.average_fill_price()),
                "average_fill_cost": dec_str(order.average_fill_cost()),
                "order_type": order.order_type,
                "time_in_force": order.time_in_force,
                "post_only": order.post_only,
                "status": status_label(order.status),
                "created_at": order.placed_ts,
                "updated_at": order.updated_at.max(order.placed_ts),
                "last_repriced_at": order.last_repriced_at,
                "expiration_at": order.expiration_at,
                "cancellation_reason": order.cancellation_reason,
                "replaces_order_id": order.replaces_order_id,
                "reprice_count": order.reprice_count,
                "leg_role": order.leg_role,
                "reserved_usd": dec_str(order.reserved_usd),
                "queue_ahead": order.queue_ahead.map(dec_str),
                "queue_estimated": order.queue_estimated,
                "order_age_secs": (now - order.placed_ts).max(0),
                "time_since_reprice_secs": order.last_repriced_at.map(|ts| (now - ts).max(0)),
                "current_pair_cost": pair_cost.map(dec_str),
                "best_bid": best_bid.map(dec_str),
                "is_open": order.live(),
            })
        })
        .collect()
}

fn leg_label(leg: Leg) -> &'static str {
    match leg {
        Leg::Yes => "yes",
        Leg::No => "no",
    }
}

fn status_label(status: OrderStatus) -> &'static str {
    match status {
        OrderStatus::PendingSubmission => "pending_submission",
        OrderStatus::Open => "open",
        OrderStatus::Partial => "partially_filled",
        OrderStatus::Filled => "filled",
        OrderStatus::CancelPending => "cancel_pending",
        OrderStatus::Cancelled => "cancelled",
        OrderStatus::Expired => "expired",
        OrderStatus::Rejected => "rejected",
    }
}

/// Capital and exposure summary the dashboard shows next to the order list.
pub fn capital_summary(engine: &EngineState) -> Value {
    let mut unpaired = Decimal::ZERO;
    let mut paired = Decimal::ZERO;
    for market in engine.markets.values() {
        unpaired += market.unpaired(Leg::Yes) + market.unpaired(Leg::No);
        paired += market.paired();
    }
    let count = |status: OrderStatus| engine.orders.iter().filter(|o| o.status == status).count();
    json!({
        "available_usd": dec_str(engine.capital.available),
        "reserved_usd": dec_str(engine.capital.reserved),
        "invested_usd": dec_str(engine.capital.invested),
        "deployed_usd": dec_str(engine.capital.deployed()),
        "unpaired_shares": dec_str(unpaired),
        "paired_shares": dec_str(paired),
        "open_orders": engine.orders.iter().filter(|o| o.live()).count(),
        "partially_filled_orders": count(OrderStatus::Partial),
        "filled_orders": count(OrderStatus::Filled),
        "cancelled_orders": count(OrderStatus::Cancelled),
        "expired_orders": count(OrderStatus::Expired),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{
        EngineState, Inventory, OrderLegRole, OrderStatus, RestingOrder, TimeInForce,
    };
    use crate::gdsm::store::ListedMarket;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn market() -> ListedMarket {
        ListedMarket {
            condition_id: "c1".into(),
            event_group: "g".into(),
            title: "Ceasefire".into(),
            yes_token: "yes-token".into(),
            no_token: "no-token".into(),
            end_ts: 2_000_000_000,
            tags: vec![],
            neg_risk: false,
            closed: false,
        }
    }

    #[test]
    fn ledger_exposes_the_full_order_lifecycle() {
        let now = 1_000;
        let mut state = EngineState::new(dec("1000"));
        state.orders.push(RestingOrder {
            id: "ord-c1-no-2".into(),
            condition_id: "c1".into(),
            leg: crate::gdsm::engine::Leg::No,
            limit: dec("0.60"),
            original_shares: dec("100"),
            filled_shares: dec("30"),
            filled_notional: dec("18"),
            filled_cost: dec("18.1"),
            reserved_usd: dec("42"),
            status: OrderStatus::Partial,
            placed_ts: now - 500,
            updated_at: now - 10,
            last_repriced_at: Some(now - 60),
            reprice_count: 1,
            time_in_force: TimeInForce::Gtd,
            expiration_at: Some(now + 3600),
            leg_role: OrderLegRole::SecondLeg,
            queue_ahead: Some(dec("12")),
            ..Default::default()
        });
        state.capital.available -= dec("42");
        state.capital.reserved += dec("42");
        let mut inv = Inventory::new("c1", "g", "Ceasefire");
        inv.yes_shares = dec("100");
        inv.yes_cost = dec("35");
        state.markets.insert("c1".into(), inv);

        let rows = order_rows(&state, &[market()], now, &Default::default());
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["order_id"], "ord-c1-no-2");
        assert_eq!(
            row["token_id"], "no-token",
            "token id resolved from the universe"
        );
        assert_eq!(row["outcome"], "no");
        assert_eq!(row["status"], "partially_filled");
        assert_eq!(row["filled_quantity"], "30");
        assert_eq!(row["remaining_quantity"], "70");
        assert_eq!(row["average_fill_price"], "0.6");
        assert_eq!(row["time_in_force"], "gtd");
        assert_eq!(row["leg_role"], "second_leg");
        assert!(row["post_only"].as_bool().unwrap());
        assert_eq!(row["order_age_secs"], 500);
        assert_eq!(row["time_since_reprice_secs"], 60);
        // Pair cost uses the *filled* cost of the owned YES leg (0.35), not a placeholder.
        assert_eq!(row["current_pair_cost"], "0.95");
        assert!(row["is_open"].as_bool().unwrap());

        let capital = capital_summary(&state);
        assert_eq!(capital["reserved_usd"], "42");
        assert_eq!(capital["partially_filled_orders"], 1);
        assert_eq!(capital["open_orders"], 1);
    }
}
