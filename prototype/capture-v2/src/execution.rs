//! Hypothetical passive-order simulator.
//!
//! Public L2 data is aggregated. Queue position is an estimate. A trade at
//! our price is not proof that our order filled, and this module never
//! returns `ConfirmedSourceEvidence` for a hypothetical order.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::book::TokenBook;
use crate::event::{parse_decimal, CaptureEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Conservative,
    Probabilistic,
    Optimistic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderState {
    New,
    Accepted,
    Resting,
    PartiallyFilled,
    Filled,
    CancelPending,
    Cancelled,
    Expired,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Evidence {
    /// Reserved for an execution record that names our order. Public tapes do not.
    ConfirmedSourceEvidence,
    /// Queue estimate was consumed by observed trades, and only the remainder filled us.
    StrongExecutionEvidence,
    ProbableExecution,
    Ambiguous,
    NoExecutionEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatencyAssumption {
    pub network_delay_us: i64,
    /// True only when the delay was measured, not chosen.
    pub measured: bool,
}

impl LatencyAssumption {
    pub fn assumed(network_delay_us: i64) -> Self {
        Self {
            network_delay_us,
            measured: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbabilisticAssumption {
    /// Fraction of an ambiguous size decrease treated as happening ahead of us.
    pub ahead_fraction_bps: i64,
    pub calibrated: bool,
}

impl ProbabilisticAssumption {
    pub fn uncalibrated_half() -> Self {
        Self {
            ahead_fraction_bps: 5_000,
            calibrated: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimFill {
    pub shares: Decimal,
    pub price: Decimal,
    pub at_us: i64,
    pub evidence: Evidence,
    pub simulated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimOrder {
    pub id: String,
    pub token_id: String,
    pub side: String,
    pub price: Decimal,
    pub original: Decimal,
    pub remaining: Decimal,
    pub filled: Decimal,
    pub state: OrderState,
    pub submitted_us: i64,
    pub effective_arrival_us: i64,
    pub queue_ahead: Decimal,
    pub queue_is_estimate: bool,
    pub evidence: Evidence,
    pub fills: Vec<SimFill>,
    pub fee_paid: Decimal,
    pub reserved: Decimal,
    pub latency_measured: bool,
    pub probability_calibrated: bool,
    pub rejection: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Markout {
    pub fill_price: Decimal,
    pub later_mid: Decimal,
    pub signed_move: Decimal,
    pub simulated_fill: bool,
}

pub fn arrive(
    id: &str,
    book: &TokenBook,
    side: &str,
    price: Decimal,
    quantity: Decimal,
    submitted_us: i64,
    latency: &LatencyAssumption,
    tick: Option<Decimal>,
    min_size: Option<Decimal>,
    fee_bps: i64,
) -> SimOrder {
    let mut order = SimOrder {
        id: id.into(),
        token_id: book.token_id.clone(),
        side: side.to_string(),
        price,
        original: quantity,
        remaining: quantity,
        filled: Decimal::ZERO,
        state: OrderState::New,
        submitted_us,
        effective_arrival_us: submitted_us.saturating_add(latency.network_delay_us),
        queue_ahead: Decimal::ZERO,
        queue_is_estimate: true,
        evidence: Evidence::NoExecutionEvidence,
        fills: Vec::new(),
        fee_paid: Decimal::ZERO,
        reserved: price * quantity,
        latency_measured: latency.measured,
        probability_calibrated: false,
        rejection: None,
    };
    if quantity <= Decimal::ZERO {
        return reject(order, "quantity must be positive");
    }
    if let Some(tick) = tick {
        if tick > Decimal::ZERO && (price % tick) != Decimal::ZERO {
            return reject(order, "price is not a multiple of tick size");
        }
    }
    if let Some(min_size) = min_size {
        if quantity < min_size {
            return reject(order, "quantity is below the minimum order size");
        }
    }
    if !book.accepts_deltas() {
        return reject(order, "book is not in a known state");
    }
    let buy = side.eq_ignore_ascii_case("buy") || side.eq_ignore_ascii_case("bid");
    if buy {
        if let Some(ask) = book.best_ask() {
            if price >= ask {
                return reject(order, "passive buy would cross the ask");
            }
        }
        order.queue_ahead = book
            .level("BUY", &price.to_string())
            .unwrap_or(Decimal::ZERO);
    } else {
        if let Some(bid) = book.best_bid() {
            if price <= bid {
                return reject(order, "passive sell would cross the bid");
            }
        }
        order.queue_ahead = book
            .level("SELL", &price.to_string())
            .unwrap_or(Decimal::ZERO);
    }
    order.state = OrderState::Resting;
    let _ = fee_bps;
    order
}

pub fn on_event(
    order: &mut SimOrder,
    event: &CaptureEvent,
    mode: Mode,
    probability: &ProbabilisticAssumption,
    fee_bps: i64,
) {
    if order.state == OrderState::Rejected
        || order.state == OrderState::Cancelled
        || order.state == OrderState::Filled
        || order.state == OrderState::Expired
    {
        return;
    }
    if event.timestamp_received_us < order.effective_arrival_us {
        return;
    }
    if event.token_id.as_deref() != Some(order.token_id.as_str()) {
        return;
    }
    order.probability_calibrated = probability.calibrated;
    match event.event_type.as_str() {
        "trade" | "last_trade_price" => apply_trade(order, event, mode, fee_bps),
        "price_change" => apply_level_change(order, event, mode, probability),
        _ => {}
    }
}

pub fn cancel(order: &mut SimOrder, at_us: i64) {
    if matches!(
        order.state,
        OrderState::Resting | OrderState::PartiallyFilled | OrderState::Accepted
    ) {
        order.state = if at_us < order.effective_arrival_us {
            OrderState::CancelPending
        } else {
            OrderState::Cancelled
        };
    }
}

pub fn expire(order: &mut SimOrder) {
    if matches!(
        order.state,
        OrderState::Resting | OrderState::PartiallyFilled
    ) {
        order.state = OrderState::Expired;
    }
}

pub fn markout(fill_price: Decimal, later_mid: Decimal, buy: bool) -> Markout {
    let signed = if buy {
        later_mid - fill_price
    } else {
        fill_price - later_mid
    };
    Markout {
        fill_price,
        later_mid,
        signed_move: signed,
        simulated_fill: true,
    }
}

fn apply_trade(order: &mut SimOrder, event: &CaptureEvent, mode: Mode, fee_bps: i64) {
    if !trade_hits_our_resting_side(order, event) {
        order.evidence = Evidence::Ambiguous;
        return;
    }
    let Some(price) = event.price.as_deref().and_then(parse_decimal) else {
        return;
    };
    let Some(size) = event.size.as_deref().and_then(parse_decimal) else {
        return;
    };
    if price != order.price || size <= Decimal::ZERO {
        return;
    }
    let mut consume = size;
    if order.queue_ahead > Decimal::ZERO {
        let used = order.queue_ahead.min(consume);
        order.queue_ahead -= used;
        consume -= used;
    }
    if consume <= Decimal::ZERO || order.remaining <= Decimal::ZERO {
        order.evidence = Evidence::Ambiguous;
        return;
    }
    if mode == Mode::Conservative && order.queue_ahead > Decimal::ZERO {
        return;
    }
    let fill_qty = consume.min(order.remaining);
    order.remaining -= fill_qty;
    order.filled += fill_qty;
    let fee = fill_qty * order.price * Decimal::new(fee_bps, 4);
    order.fee_paid += fee;
    order.reserved = order.price * order.remaining;
    order.evidence = match mode {
        Mode::Conservative => Evidence::StrongExecutionEvidence,
        Mode::Probabilistic => Evidence::ProbableExecution,
        Mode::Optimistic => Evidence::ProbableExecution,
    };
    order.fills.push(SimFill {
        shares: fill_qty,
        price: order.price,
        at_us: event.timestamp_received_us,
        evidence: order.evidence,
        simulated: true,
    });
    order.state = if order.remaining == Decimal::ZERO {
        OrderState::Filled
    } else {
        OrderState::PartiallyFilled
    };
}

fn apply_level_change(
    order: &mut SimOrder,
    event: &CaptureEvent,
    mode: Mode,
    probability: &ProbabilisticAssumption,
) {
    let Some(price) = event.price.as_deref().and_then(parse_decimal) else {
        return;
    };
    if price != order.price {
        return;
    }
    let side = event.side.as_deref().unwrap_or("");
    let our_bid = order.side.eq_ignore_ascii_case("buy") || order.side.eq_ignore_ascii_case("bid");
    let same_side = if our_bid {
        side.eq_ignore_ascii_case("buy") || side.eq_ignore_ascii_case("bid")
    } else {
        side.eq_ignore_ascii_case("sell") || side.eq_ignore_ascii_case("ask")
    };
    if !same_side {
        return;
    }
    let Some(delta) = event.delta.as_deref().and_then(parse_decimal) else {
        return;
    };
    if delta >= Decimal::ZERO {
        return;
    }
    let reduction = -delta;
    match mode {
        Mode::Conservative => {
            order.evidence = Evidence::Ambiguous;
        }
        Mode::Optimistic => {
            order.queue_ahead = (order.queue_ahead - reduction).max(Decimal::ZERO);
            order.evidence = Evidence::Ambiguous;
        }
        Mode::Probabilistic => {
            let scaled = reduction * Decimal::new(probability.ahead_fraction_bps, 4);
            order.queue_ahead = (order.queue_ahead - scaled).max(Decimal::ZERO);
            order.evidence = Evidence::Ambiguous;
        }
    }
}

fn trade_hits_our_resting_side(order: &SimOrder, event: &CaptureEvent) -> bool {
    let our_bid = order.side.eq_ignore_ascii_case("buy") || order.side.eq_ignore_ascii_case("bid");
    let taker_sell = event
        .side
        .as_deref()
        .is_some_and(|side| side.eq_ignore_ascii_case("sell"));
    let taker_buy = event
        .side
        .as_deref()
        .is_some_and(|side| side.eq_ignore_ascii_case("buy"));
    let known = match event.event_type.as_str() {
        "last_trade_price" => true,
        "trade" => event.wallet_role.as_deref() == Some("taker_by_query_mode"),
        _ => false,
    };
    if !known {
        return false;
    }
    if our_bid {
        taker_sell
    } else {
        taker_buy
    }
}

fn reject(mut order: SimOrder, reason: &str) -> SimOrder {
    order.state = OrderState::Rejected;
    order.remaining = order.original;
    order.rejection = Some(reason.into());
    order.evidence = Evidence::NoExecutionEvidence;
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::BookRegistry;
    use crate::event::CaptureEvent;
    use rust_decimal::Decimal;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    fn book() -> TokenBook {
        let mut books = BookRegistry::default();
        let mut snap = CaptureEvent::skeleton("clob_ws", "book", "book", 1_000);
        snap.token_id = Some("yes".into());
        snap.bids_json =
            Some(r#"[{"price":"0.40","size":"10"},{"price":"0.39","size":"4"}]"#.into());
        snap.asks_json = Some(r#"[{"price":"0.45","size":"6"}]"#.into());
        snap.tick_size = Some("0.01".into());
        books.observe(&mut snap);
        books.tokens.remove("yes").unwrap()
    }

    fn trade(size: &str, at: i64) -> CaptureEvent {
        let mut event = CaptureEvent::skeleton("data_api_v2", "trade", size, at);
        event.token_id = Some("yes".into());
        event.price = Some("0.40".into());
        event.size = Some(size.into());
        event.side = Some("SELL".into());
        event.wallet_role = Some("taker_by_query_mode".into());
        event.provenance = "BACKFILLED".into();
        event
    }

    #[test]
    fn a_trade_smaller_than_the_displayed_queue_does_not_fill_us() {
        let resting = arrive(
            "o1",
            &book(),
            "BUY",
            dec("0.40"),
            dec("5"),
            2_000,
            &LatencyAssumption::assumed(0),
            Some(dec("0.01")),
            Some(dec("1")),
            0,
        );
        assert_eq!(resting.state, OrderState::Resting);
        assert_eq!(resting.queue_ahead, dec("10"));
        assert!(resting.queue_is_estimate);
        let mut order = resting;
        on_event(
            &mut order,
            &trade("4", 3_000),
            Mode::Conservative,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(order.filled, Decimal::ZERO);
        assert_eq!(order.remaining, dec("5"));
        assert_eq!(order.queue_ahead, dec("6"));
        assert!(order.fills.is_empty());
        assert_ne!(order.evidence, Evidence::ConfirmedSourceEvidence);
    }

    #[test]
    fn conservative_mode_fills_only_the_trade_size_past_the_estimate() {
        let mut order = arrive(
            "o1",
            &book(),
            "BUY",
            dec("0.40"),
            dec("5"),
            2_000,
            &LatencyAssumption::assumed(100),
            Some(dec("0.01")),
            None,
            0,
        );
        assert_eq!(order.effective_arrival_us, 2_100);
        on_event(
            &mut order,
            &trade("12", 2_050),
            Mode::Conservative,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(
            order.filled,
            Decimal::ZERO,
            "trade before arrival is ignored"
        );
        on_event(
            &mut order,
            &trade("12", 3_000),
            Mode::Conservative,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(order.filled, dec("2"));
        assert_eq!(order.remaining, dec("3"));
        assert_eq!(order.state, OrderState::PartiallyFilled);
        assert_eq!(order.evidence, Evidence::StrongExecutionEvidence);
        assert!(order.fills.iter().all(|fill| fill.simulated));
        assert!(order
            .fills
            .iter()
            .all(|fill| fill.evidence != Evidence::ConfirmedSourceEvidence));
    }

    #[test]
    fn an_ambiguous_size_cut_does_not_fill_in_conservative_mode() {
        let mut order = arrive(
            "o1",
            &book(),
            "BUY",
            dec("0.40"),
            dec("5"),
            2_000,
            &LatencyAssumption::assumed(0),
            None,
            None,
            0,
        );
        let mut cut = CaptureEvent::skeleton("clob_ws", "price_change", "cut", 3_000);
        cut.token_id = Some("yes".into());
        cut.side = Some("BUY".into());
        cut.price = Some("0.40".into());
        cut.delta = Some("-10".into());
        on_event(
            &mut order,
            &cut,
            Mode::Conservative,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(order.filled, Decimal::ZERO);
        assert_eq!(order.queue_ahead, dec("10"));
        assert_eq!(order.evidence, Evidence::Ambiguous);
        on_event(
            &mut order,
            &cut,
            Mode::Optimistic,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(order.queue_ahead, Decimal::ZERO);
        assert_eq!(order.filled, Decimal::ZERO);
        assert_ne!(order.evidence, Evidence::ConfirmedSourceEvidence);
    }

    #[test]
    fn a_trade_without_taker_side_evidence_does_not_consume_the_queue() {
        let mut order = arrive(
            "o1",
            &book(),
            "BUY",
            dec("0.40"),
            dec("5"),
            2_000,
            &LatencyAssumption::assumed(0),
            None,
            None,
            0,
        );
        let mut print = trade("12", 3_000);
        print.wallet_role = None;
        on_event(
            &mut order,
            &print,
            Mode::Optimistic,
            &ProbabilisticAssumption::uncalibrated_half(),
            0,
        );
        assert_eq!(order.filled, Decimal::ZERO);
        assert_eq!(order.queue_ahead, dec("10"));
        assert_eq!(order.evidence, Evidence::Ambiguous);
    }

    #[test]
    fn probabilistic_mode_is_labeled_uncalibrated() {
        let assumption = ProbabilisticAssumption::uncalibrated_half();
        assert!(!assumption.calibrated);
        let mut order = arrive(
            "o1",
            &book(),
            "BUY",
            dec("0.40"),
            dec("1"),
            2_000,
            &LatencyAssumption::assumed(0),
            None,
            None,
            0,
        );
        let mut cut = CaptureEvent::skeleton("clob_ws", "price_change", "cut", 3_000);
        cut.token_id = Some("yes".into());
        cut.side = Some("BUY".into());
        cut.price = Some("0.40".into());
        cut.delta = Some("-10".into());
        on_event(&mut order, &cut, Mode::Probabilistic, &assumption, 0);
        assert_eq!(order.queue_ahead, dec("5"));
        assert!(!order.probability_calibrated);
        assert_eq!(order.filled, Decimal::ZERO);
    }

    #[test]
    fn crossing_and_bad_ticks_are_rejected() {
        let crossed = arrive(
            "x",
            &book(),
            "BUY",
            dec("0.45"),
            dec("1"),
            1,
            &LatencyAssumption::assumed(0),
            Some(dec("0.01")),
            None,
            0,
        );
        assert_eq!(crossed.state, OrderState::Rejected);
        let off_tick = arrive(
            "t",
            &book(),
            "BUY",
            dec("0.401"),
            dec("1"),
            1,
            &LatencyAssumption::assumed(0),
            Some(dec("0.01")),
            None,
            0,
        );
        assert_eq!(off_tick.state, OrderState::Rejected);
    }

    #[test]
    fn markout_is_separate_from_the_fill() {
        let report = markout(dec("0.40"), dec("0.37"), true);
        assert_eq!(report.signed_move, dec("-0.03"));
        assert!(report.simulated_fill);
    }
}
