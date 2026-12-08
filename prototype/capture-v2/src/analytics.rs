//! Derived microstructure stats. They are computed from events and are not
//! written back over those events.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::book::BookRegistry;
use crate::event::{parse_decimal, CaptureEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LevelChange {
    SizeIncrease,
    SizeDecrease,
    LevelRemoved,
    TradeObserved,
    AmbiguousReduction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookStats {
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub spread: Option<Decimal>,
    pub mid: Option<Decimal>,
    pub bid_depth: Decimal,
    pub ask_depth: Decimal,
    pub increases: u64,
    pub decreases: u64,
    pub removals: u64,
    pub ambiguous_reductions: u64,
    pub trades: u64,
    pub trade_volume: Decimal,
}

pub fn classify_change(event: &CaptureEvent) -> Option<LevelChange> {
    match event.event_type.as_str() {
        "trade" | "last_trade_price" => Some(LevelChange::TradeObserved),
        "price_change" => match event.liquidity_effect.as_deref() {
            Some("new") | Some("increased") => Some(LevelChange::SizeIncrease),
            Some("removed") => Some(LevelChange::LevelRemoved),
            Some("reduced") => Some(LevelChange::AmbiguousReduction),
            _ => event.delta.as_deref().and_then(parse_decimal).map(|delta| {
                if delta > Decimal::ZERO {
                    LevelChange::SizeIncrease
                } else if delta < Decimal::ZERO {
                    LevelChange::SizeDecrease
                } else {
                    LevelChange::AmbiguousReduction
                }
            }),
        },
        _ => None,
    }
}

pub fn summarize(token_id: &str, events: &[CaptureEvent]) -> BookStats {
    let mut books = BookRegistry::default();
    let mut increases = 0;
    let mut decreases = 0;
    let mut removals = 0;
    let mut ambiguous = 0;
    let mut trades = 0;
    let mut trade_volume = Decimal::ZERO;
    let mut volume_by_price: BTreeMap<String, Decimal> = BTreeMap::new();
    for event in events {
        if event.token_id.as_deref() != Some(token_id) && event.event_type != "gap" {
            continue;
        }
        match classify_change(event) {
            Some(LevelChange::SizeIncrease) => increases += 1,
            Some(LevelChange::SizeDecrease) => decreases += 1,
            Some(LevelChange::LevelRemoved) => removals += 1,
            Some(LevelChange::AmbiguousReduction) => ambiguous += 1,
            Some(LevelChange::TradeObserved) => {
                trades += 1;
                if let Some(size) = event.size.as_deref().and_then(parse_decimal) {
                    trade_volume += size;
                    if let Some(price) = event.price.clone() {
                        *volume_by_price.entry(price).or_insert(Decimal::ZERO) += size;
                    }
                }
            }
            None => {}
        }
        let mut row = event.clone();
        books.observe(&mut row);
    }
    let book = books
        .tokens
        .get(token_id)
        .cloned()
        .unwrap_or_else(|| crate::book::TokenBook::new(token_id));
    let bid_depth = book.bids.values().filter_map(|v| parse_decimal(v)).sum();
    let ask_depth = book.asks.values().filter_map(|v| parse_decimal(v)).sum();
    let best_bid = book.best_bid();
    let best_ask = book.best_ask();
    let spread = match (best_bid, best_ask) {
        (Some(bid), Some(ask)) => Some(ask - bid),
        _ => None,
    };
    let mid = match (best_bid, best_ask) {
        (Some(bid), Some(ask)) => Some((ask + bid) / Decimal::from(2)),
        _ => None,
    };
    let _ = volume_by_price;
    BookStats {
        best_bid,
        best_ask,
        spread,
        mid,
        bid_depth,
        ask_depth,
        increases,
        decreases,
        removals,
        ambiguous_reductions: ambiguous,
        trades,
        trade_volume,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    #[test]
    fn a_smaller_level_is_an_ambiguous_reduction_and_depth_is_the_observed_book() {
        let mut snap = CaptureEvent::skeleton("clob_ws", "book", "b", 1);
        snap.token_id = Some("yes".into());
        snap.bids_json =
            Some(r#"[{"price":"0.40","size":"10"},{"price":"0.30","size":"2"}]"#.into());
        snap.asks_json = Some(r#"[{"price":"0.46","size":"3"}]"#.into());
        let mut cut = CaptureEvent::skeleton("clob_ws", "price_change", "c", 2);
        cut.token_id = Some("yes".into());
        cut.side = Some("BUY".into());
        cut.price = Some("0.40".into());
        cut.size = Some("7".into());
        cut.liquidity_effect = Some("reduced".into());
        let mut print = CaptureEvent::skeleton("data_api_v2", "trade", "t", 3);
        print.token_id = Some("yes".into());
        print.price = Some("0.40".into());
        print.size = Some("1.5".into());
        let stats = summarize("yes", &[snap, cut, print.clone()]);
        assert_eq!(stats.best_bid, Some(dec("0.40")));
        assert_eq!(stats.best_ask, Some(dec("0.46")));
        assert_eq!(stats.spread, Some(dec("0.06")));
        assert_eq!(stats.bid_depth, dec("9"));
        assert_eq!(stats.ambiguous_reductions, 1);
        assert_eq!(stats.trades, 1);
        assert_eq!(stats.trade_volume, dec("1.5"));
        assert_eq!(classify_change(&print), Some(LevelChange::TradeObserved));
    }
}
