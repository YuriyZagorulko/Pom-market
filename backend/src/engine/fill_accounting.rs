//! Live fills move positions only from confirmed exchange trades.
//! A pre-trade book walk is not an input to this module.

use std::collections::{HashMap, HashSet};

use rust_decimal::Decimal;
use serde::Serialize;

/// One share of tolerance. Polymarket lots are 0.01.
pub fn quantity_tolerance() -> Decimal {
    Decimal::new(1, 2)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExchangeMakerFill {
    pub order_id: String,
    pub asset_id: String,
    pub side_buy: bool,
    pub matched_amount: Decimal,
    pub price: Decimal,
    pub fee_rate_bps: Decimal,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExchangeTrade {
    pub trade_id: String,
    pub status: String,
    pub taker_order_id: String,
    pub asset_id: String,
    pub side_buy: bool,
    pub size: Decimal,
    pub price: Decimal,
    pub fee_rate_bps: Decimal,
    pub transaction_hash: Option<String>,
    pub maker_orders: Vec<ExchangeMakerFill>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BookableFill {
    pub trade_id: String,
    pub side_buy: bool,
    pub shares: Decimal,
    pub price: Decimal,
    pub notional: Decimal,
    pub fee_usd: Option<Decimal>,
    pub fee_status: &'static str,
    pub fee_rate_bps: Decimal,
    pub transaction_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TradeDisposition {
    Book(BookableFill),
    Pending { trade_id: String, status: String },
    Failed { trade_id: String },
    Unrelated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyEffect {
    Booked,
    Duplicate,
    ClosedFlat,
    RejectedOversell,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lot {
    pub shares: Decimal,
    pub cost: Decimal,
    pub realized: Decimal,
}

impl Lot {
    pub fn new() -> Self {
        Self {
            shares: Decimal::ZERO,
            cost: Decimal::ZERO,
            realized: Decimal::ZERO,
        }
    }

    pub fn avg(&self) -> Decimal {
        if self.shares <= Decimal::ZERO {
            Decimal::ZERO
        } else {
            self.cost / self.shares
        }
    }
}

impl Default for Lot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Default)]
pub struct FillLedger {
    seen: HashSet<String>,
    lots: HashMap<String, Lot>,
}

impl FillLedger {
    pub fn lot(&self, token_id: &str) -> Lot {
        self.lots.get(token_id).cloned().unwrap_or_default()
    }

    pub fn seen(&self, trade_id: &str) -> bool {
        self.seen.contains(trade_id)
    }

    /// Apply one confirmed fill. A repeated trade id does not move the lot.
    /// The lot is unchanged if the sell is larger than the open quantity.
    pub fn apply(&mut self, token_id: &str, fill: &BookableFill) -> ApplyEffect {
        if self.seen.contains(&fill.trade_id) {
            return ApplyEffect::Duplicate;
        }
        let lot = self.lots.entry(token_id.to_string()).or_default();
        let fee = fill.fee_usd.unwrap_or(Decimal::ZERO);
        if fill.side_buy {
            lot.shares += fill.shares;
            lot.cost += fill.notional + fee;
            self.seen.insert(fill.trade_id.clone());
            return ApplyEffect::Booked;
        }
        if fill.shares > lot.shares + quantity_tolerance() {
            return ApplyEffect::RejectedOversell;
        }
        let sold = fill.shares.min(lot.shares);
        let released = if lot.shares > Decimal::ZERO {
            (lot.cost * sold / lot.shares).round_dp(8)
        } else {
            Decimal::ZERO
        };
        lot.realized += fill.notional - released - fee;
        lot.shares = (lot.shares - sold).max(Decimal::ZERO);
        lot.cost = (lot.cost - released).max(Decimal::ZERO);
        if lot.shares <= quantity_tolerance() {
            lot.shares = Decimal::ZERO;
            lot.cost = Decimal::ZERO;
        }
        self.seen.insert(fill.trade_id.clone());
        if lot.shares == Decimal::ZERO {
            ApplyEffect::ClosedFlat
        } else {
            ApplyEffect::Booked
        }
    }
}

pub fn unrealized_pnl(shares: Decimal, avg: Decimal, mark: Decimal) -> Decimal {
    ((mark - avg) * shares).round_dp(8)
}

pub fn bookable_from_trade(our_order_id: &str, trade: &ExchangeTrade) -> TradeDisposition {
    let Some(attributed) = attribute(our_order_id, trade) else {
        return TradeDisposition::Unrelated;
    };
    let status = trade.status.trim();
    if status.eq_ignore_ascii_case("failed") {
        return TradeDisposition::Failed {
            trade_id: trade.trade_id.clone(),
        };
    }
    if !status.eq_ignore_ascii_case("confirmed") {
        return TradeDisposition::Pending {
            trade_id: trade.trade_id.clone(),
            status: status.to_string(),
        };
    }
    if attributed.shares <= Decimal::ZERO || attributed.price <= Decimal::ZERO {
        return TradeDisposition::Pending {
            trade_id: trade.trade_id.clone(),
            status: "confirmed_empty".into(),
        };
    }
    let (fee_usd, fee_status) = if attributed.fee_rate_bps <= Decimal::ZERO {
        (Some(Decimal::ZERO), "not_charged")
    } else {
        (None, "unknown")
    };
    TradeDisposition::Book(BookableFill {
        trade_id: trade.trade_id.clone(),
        side_buy: attributed.side_buy,
        shares: attributed.shares,
        price: attributed.price,
        notional: (attributed.shares * attributed.price).round_dp(8),
        fee_usd,
        fee_status,
        fee_rate_bps: attributed.fee_rate_bps,
        transaction_hash: trade.transaction_hash.clone(),
    })
}

struct Attributed {
    side_buy: bool,
    shares: Decimal,
    price: Decimal,
    fee_rate_bps: Decimal,
}

fn attribute(our_order_id: &str, trade: &ExchangeTrade) -> Option<Attributed> {
    if trade.trade_id.trim().is_empty() {
        return None;
    }
    if trade.taker_order_id == our_order_id {
        return Some(Attributed {
            side_buy: trade.side_buy,
            shares: trade.size,
            price: trade.price,
            fee_rate_bps: trade.fee_rate_bps,
        });
    }
    let maker = trade
        .maker_orders
        .iter()
        .find(|order| order.order_id == our_order_id)?;
    Some(Attributed {
        side_buy: maker.side_buy,
        shares: maker.matched_amount,
        price: maker.price,
        fee_rate_bps: maker.fee_rate_bps,
    })
}

/// Confirmed trades may be stored on a legacy walk-book position only as a
/// diagnostic. They must not be added to that position.
pub fn books_onto_position(quantity_reliability: &str) -> bool {
    quantity_reliability != "legacy_walk_book"
}

/// Bookkeeping state from confirmed shares. Exchange status is not an input.
/// `fully_confirmed` requires the confirmed size to reach the order size within one lot.
pub fn accounting_state(
    order_shares: Decimal,
    confirmed_shares: Decimal,
    has_pending_trade: bool,
    post_unknown: bool,
    exchange_accepted: bool,
) -> &'static str {
    if confirmed_shares > Decimal::ZERO {
        if order_shares > Decimal::ZERO && confirmed_shares + quantity_tolerance() >= order_shares {
            "fully_confirmed"
        } else {
            "partially_confirmed"
        }
    } else if post_unknown {
        "unknown"
    } else if exchange_accepted || has_pending_trade {
        "awaiting_confirmation"
    } else {
        "not_confirmed"
    }
}

/// A confirmed fill is stored only when the trade's asset id is exactly the order token.
pub fn confirmed_token_matches(
    order_token: &str,
    our_order_id: &str,
    trade: &ExchangeTrade,
) -> bool {
    let order_token = order_token.trim();
    if order_token.is_empty() {
        return false;
    }
    if trade.taker_order_id == our_order_id {
        return trade.asset_id.trim() == order_token;
    }
    trade
        .maker_orders
        .iter()
        .any(|order| order.order_id == our_order_id && order.asset_id.trim() == order_token)
}

/// The same live POST is never sent again. A retry may proceed only after manual resolution.
pub fn live_retry_blocked(
    operating_mode: &str,
    status: &str,
    accounting: &str,
    post_resolution: Option<&str>,
) -> bool {
    let unresolved = operating_mode == "live_trading"
        && (matches!(accounting, "unknown" | "awaiting_confirmation")
            || post_resolution == Some("needs_review"));
    let in_flight = matches!(
        status,
        "pending" | "submitting" | "submitted" | "partially_filled"
    ) || (status == "unknown" && unresolved);
    unresolved || in_flight
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InventoryFinding {
    pub token_id: String,
    pub kind: &'static str,
    pub local_shares: Decimal,
    pub remote_shares: Decimal,
}

pub fn inventory_findings(
    local: &[(String, Decimal)],
    remote: &[(String, Decimal)],
) -> Vec<InventoryFinding> {
    let mut keys = HashSet::new();
    for (token, _) in local.iter().chain(remote.iter()) {
        keys.insert(token.clone());
    }
    let mut out = Vec::new();
    for token in keys {
        let local_shares = local
            .iter()
            .filter(|(id, _)| id == &token)
            .map(|(_, shares)| *shares)
            .sum::<Decimal>();
        let remote_shares = remote
            .iter()
            .filter(|(id, _)| id == &token)
            .map(|(_, shares)| *shares)
            .sum::<Decimal>();
        let kind = if local_shares <= quantity_tolerance() && remote_shares > quantity_tolerance() {
            "missing_local_position"
        } else if remote_shares <= quantity_tolerance() && local_shares > quantity_tolerance() {
            "stale_local_position"
        } else if (local_shares - remote_shares).abs() > quantity_tolerance() {
            "quantity_mismatch"
        } else {
            continue;
        };
        out.push(InventoryFinding {
            token_id: token,
            kind,
            local_shares,
            remote_shares,
        });
    }
    out.sort_by(|a, b| a.token_id.cmp(&b.token_id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(
        id: &str,
        status: &str,
        order: &str,
        side_buy: bool,
        size: &str,
        price: &str,
    ) -> ExchangeTrade {
        ExchangeTrade {
            trade_id: id.into(),
            status: status.into(),
            taker_order_id: order.into(),
            asset_id: "token".into(),
            side_buy,
            size: size.parse().unwrap(),
            price: price.parse().unwrap(),
            fee_rate_bps: Decimal::ZERO,
            transaction_hash: Some("0xabc".into()),
            maker_orders: Vec::new(),
        }
    }

    fn book(trade: &ExchangeTrade) -> BookableFill {
        match bookable_from_trade("order-1", trade) {
            TradeDisposition::Book(fill) => fill,
            other => panic!("expected book, got {other:?}"),
        }
    }

    #[test]
    fn full_buy_uses_trade_size_not_a_larger_book() {
        let fill = book(&trade("t1", "CONFIRMED", "order-1", true, "20", "0.40"));
        assert_eq!(fill.shares.to_string(), "20");
        assert_eq!(fill.price.to_string(), "0.40");
        let mut ledger = FillLedger::default();
        assert_eq!(ledger.apply("yes", &fill), ApplyEffect::Booked);
        let lot = ledger.lot("yes");
        assert_eq!(lot.shares.to_string(), "20");
        assert_eq!(lot.avg().to_string(), "0.40");
        assert_eq!(ledger.lot("no").shares, Decimal::ZERO);
    }

    #[test]
    fn full_sell_realizes_pnl_and_closes() {
        let mut ledger = FillLedger::default();
        ledger.apply(
            "yes",
            &book(&trade("b", "confirmed", "order-1", true, "10", "0.40")),
        );
        let sell = book(&trade("s", "confirmed", "order-1", false, "10", "0.55"));
        assert_eq!(ledger.apply("yes", &sell), ApplyEffect::ClosedFlat);
        let lot = ledger.lot("yes");
        assert_eq!(lot.shares, Decimal::ZERO);
        assert_eq!(lot.cost, Decimal::ZERO);
        assert_eq!(lot.realized, Decimal::new(15, 1));
    }

    #[test]
    fn partial_buy_and_partial_sell() {
        let mut ledger = FillLedger::default();
        ledger.apply(
            "yes",
            &book(&trade("b1", "confirmed", "order-1", true, "4", "0.40")),
        );
        ledger.apply(
            "yes",
            &book(&trade("b2", "confirmed", "order-1", true, "6", "0.50")),
        );
        assert_eq!(ledger.lot("yes").shares.to_string(), "10");
        assert_eq!(ledger.lot("yes").avg().to_string(), "0.46");
        let sell = book(&trade("s", "confirmed", "order-1", false, "4", "0.70"));
        assert_eq!(ledger.apply("yes", &sell), ApplyEffect::Booked);
        let lot = ledger.lot("yes");
        assert_eq!(lot.shares.to_string(), "6");
        assert!(lot.cost > Decimal::ZERO);
        assert!(lot.realized > Decimal::ZERO);
    }

    #[test]
    fn several_fills_one_order_and_duplicate_trade_id() {
        let mut ledger = FillLedger::default();
        let first = book(&trade("t", "confirmed", "order-1", true, "5", "0.42"));
        assert_eq!(ledger.apply("yes", &first), ApplyEffect::Booked);
        assert_eq!(ledger.apply("yes", &first), ApplyEffect::Duplicate);
        ledger.apply(
            "yes",
            &book(&trade("t2", "confirmed", "order-1", true, "1", "0.43")),
        );
        assert_eq!(ledger.lot("yes").shares.to_string(), "6");
    }

    #[test]
    fn matched_status_does_not_book_and_failed_does_not_book() {
        let pending = bookable_from_trade(
            "order-1",
            &trade("t", "MATCHED", "order-1", true, "5", "0.4"),
        );
        assert!(matches!(pending, TradeDisposition::Pending { .. }));
        let mined =
            bookable_from_trade("order-1", &trade("t", "mined", "order-1", true, "5", "0.4"));
        assert!(matches!(mined, TradeDisposition::Pending { .. }));
        let failed = bookable_from_trade(
            "order-1",
            &trade("t", "FAILED", "order-1", true, "5", "0.4"),
        );
        assert!(matches!(failed, TradeDisposition::Failed { .. }));
    }

    #[test]
    fn maker_partial_is_attributed_by_order_id() {
        let mut trade = trade("t", "confirmed", "someone-else", true, "100", "0.9");
        trade.maker_orders.push(ExchangeMakerFill {
            order_id: "order-1".into(),
            asset_id: "token".into(),
            side_buy: false,
            matched_amount: Decimal::new(3, 0),
            price: Decimal::new(45, 2),
            fee_rate_bps: Decimal::ZERO,
        });
        let fill = book(&trade);
        assert!(!fill.side_buy);
        assert_eq!(fill.shares.to_string(), "3");
        assert_eq!(fill.price.to_string(), "0.45");
    }

    #[test]
    fn replay_after_crash_books_once() {
        let fill = book(&trade("t", "confirmed", "order-1", true, "8", "0.33"));
        let mut durable = FillLedger::default();
        let mut attempt = durable.clone();
        attempt.apply("yes", &fill);
        assert_eq!(durable.lot("yes").shares, Decimal::ZERO);
        assert_eq!(durable.apply("yes", &fill), ApplyEffect::Booked);
        assert_eq!(durable.apply("yes", &fill), ApplyEffect::Duplicate);
        assert_eq!(durable.lot("yes").shares.to_string(), "8");
    }

    #[test]
    fn cancel_keeps_partial_fill() {
        let mut ledger = FillLedger::default();
        ledger.apply(
            "yes",
            &book(&trade("t", "confirmed", "order-1", true, "2", "0.25")),
        );
        assert!(books_onto_position("exchange_confirmed"));
        assert!(!books_onto_position("legacy_walk_book"));
        assert_eq!(ledger.lot("yes").shares.to_string(), "2");
    }

    #[test]
    fn oversell_does_not_invent_a_negative_balance() {
        let mut ledger = FillLedger::default();
        ledger.apply(
            "yes",
            &book(&trade("b", "confirmed", "order-1", true, "2", "0.40")),
        );
        let effect = ledger.apply(
            "yes",
            &book(&trade("s", "confirmed", "order-1", false, "5", "0.80")),
        );
        assert_eq!(effect, ApplyEffect::RejectedOversell);
        assert_eq!(ledger.lot("yes").shares.to_string(), "2");
        assert!(!ledger.seen("s"));
    }

    #[test]
    fn unrealized_uses_mark_not_average() {
        let pnl = unrealized_pnl(
            Decimal::new(10, 0),
            Decimal::new(40, 2),
            Decimal::new(55, 2),
        );
        assert_eq!(pnl, Decimal::new(15, 1));
    }

    #[test]
    fn yes_and_no_are_separate_lots() {
        let mut ledger = FillLedger::default();
        ledger.apply(
            "yes",
            &book(&trade("a", "confirmed", "order-1", true, "3", "0.40")),
        );
        ledger.apply(
            "no",
            &book(&trade("b", "confirmed", "order-1", true, "7", "0.60")),
        );
        assert_eq!(ledger.lot("yes").shares.to_string(), "3");
        assert_eq!(ledger.lot("no").shares.to_string(), "7");
    }

    #[test]
    fn inventory_findings_do_not_propose_a_fill() {
        let local = vec![("yes".into(), Decimal::new(10, 0))];
        let remote = vec![
            ("yes".into(), Decimal::new(4, 0)),
            ("no".into(), Decimal::new(2, 0)),
        ];
        let findings = inventory_findings(&local, &remote);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].kind, "missing_local_position");
        assert_eq!(findings[1].kind, "quantity_mismatch");
    }

    #[test]
    fn unknown_fee_rate_is_not_booked_as_zero() {
        let mut trade = trade("t", "confirmed", "order-1", true, "5", "0.40");
        trade.fee_rate_bps = Decimal::new(30, 0);
        let fill = book(&trade);
        assert_eq!(fill.fee_usd, None);
        assert_eq!(fill.fee_status, "unknown");
    }

    #[test]
    fn accounting_follows_confirmed_shares_not_exchange_status() {
        let ten = Decimal::new(10, 0);
        let almost = Decimal::new(999, 2);
        let short = Decimal::new(998, 2);
        assert_eq!(
            accounting_state(ten, ten, false, false, true),
            "fully_confirmed"
        );
        assert_eq!(
            accounting_state(ten, almost, false, false, true),
            "fully_confirmed"
        );
        assert_eq!(
            accounting_state(ten, short, false, false, true),
            "partially_confirmed"
        );
        assert_eq!(
            accounting_state(ten, Decimal::ZERO, false, false, true),
            "awaiting_confirmation"
        );
        assert_eq!(
            accounting_state(ten, Decimal::ZERO, true, false, true),
            "awaiting_confirmation"
        );
        assert_eq!(
            accounting_state(ten, Decimal::ZERO, false, true, false),
            "unknown"
        );
        assert_eq!(
            accounting_state(ten, Decimal::new(1, 0), false, true, false),
            "partially_confirmed"
        );
        assert_eq!(
            accounting_state(Decimal::ZERO, Decimal::new(1, 0), false, false, true),
            "partially_confirmed"
        );
    }

    #[test]
    fn token_mismatch_does_not_match() {
        let mut trade = trade("t", "confirmed", "order-1", true, "5", "0.4");
        trade.asset_id = "999".into();
        assert!(!confirmed_token_matches("100", "order-1", &trade));
        trade.asset_id = "100".into();
        assert!(confirmed_token_matches("100", "order-1", &trade));
        trade.asset_id.clear();
        assert!(!confirmed_token_matches("100", "order-1", &trade));
    }

    #[test]
    fn unresolved_live_post_blocks_retry_until_manual_resolution() {
        assert!(live_retry_blocked(
            "live_trading",
            "unknown",
            "unknown",
            Some("needs_review")
        ));
        assert!(live_retry_blocked(
            "live_trading",
            "filled",
            "awaiting_confirmation",
            None
        ));
        assert!(!live_retry_blocked(
            "live_trading",
            "unknown",
            "not_confirmed",
            Some("deemed_not_sent")
        ));
        assert!(!live_retry_blocked(
            "paper_trading",
            "filled",
            "fully_confirmed",
            None
        ));
    }

    #[test]
    fn unrelated_order_is_ignored() {
        let trade = trade("t", "confirmed", "other-order", true, "5", "0.40");
        assert_eq!(
            bookable_from_trade("order-1", &trade),
            TradeDisposition::Unrelated
        );
    }
}
