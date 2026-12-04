//! Second-leg completion feasibility before opening new inventory (first-leg gate).

use serde::Serialize;

use super::engine::{
    buy_on_tick, max_second_leg_price, pair_ok, post_only_bid, Book, GdsmConfig, Leg, MarketSnap,
    Regime,
};
use rust_decimal::Decimal;

fn zero() -> Decimal {
    Decimal::ZERO
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SecondLegFeasibility {
    pub feasible: bool,
    pub code: &'static str,
    pub detail: String,
}

impl SecondLegFeasibility {
    fn reject(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            feasible: false,
            code,
            detail: detail.into(),
        }
    }

    fn ok(detail: impl Into<String>) -> Self {
        Self {
            feasible: true,
            code: "ok",
            detail: detail.into(),
        }
    }
}

/// After leg `first` fills near `first_limit`, can the opposite leg be bid post-only within pair economics?
pub fn assess_second_leg_completion(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_avg: Decimal,
    clip_shares: Decimal,
) -> SecondLegFeasibility {
    if first_avg <= zero() {
        return SecondLegFeasibility::reject("missing_avg", "first leg average unset");
    }
    let Some(max_cap) = max_second_leg_price(cfg, first_avg) else {
        return SecondLegFeasibility::reject(
            "no_second_leg_cap",
            "max_second_leg_price is zero at this average",
        );
    };
    let second = first.other();
    let book = match second {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let Some(ask) = book.best_ask().map(|l| l.price) else {
        return SecondLegFeasibility::reject("missing_opposite_ask", "opposite leg has no ask");
    };
    if ask > max_cap + book.tick_size {
        return SecondLegFeasibility::reject(
            "opposite_ask_above_cap",
            format!("ask={ask} above max_second_leg={max_cap}"),
        );
    }
    let flow = (snap.signed_flow.abs() / Decimal::from(1000)).min(Decimal::new(1, 2));
    let raw = post_only_bid(book, Regime::Quiet, zero(), flow);
    let Some(post_only) = raw.and_then(|px| buy_on_tick(book, px)) else {
        return SecondLegFeasibility::reject(
            "no_post_only_opposite",
            "no valid post-only bid on opposite leg",
        );
    };
    let economic_bid = post_only.min(max_cap);
    let economic_bid = match buy_on_tick(book, economic_bid) {
        Some(px) => px,
        None => {
            return SecondLegFeasibility::reject(
                "economic_bid_not_post_only",
                format!("capped bid {economic_bid} is not post-only (ask={ask} max_cap={max_cap})"),
            );
        }
    };
    let pair_prices = match first {
        Leg::Yes => (first_avg, economic_bid),
        Leg::No => (economic_bid, first_avg),
    };
    if !pair_ok(cfg, pair_prices.0, pair_prices.1) {
        return SecondLegFeasibility::reject(
            "pair_not_ok_at_cap",
            format!("yes={} no={} breaks pair_ok", pair_prices.0, pair_prices.1),
        );
    }
    if opposite_bid_depth_usd(book, economic_bid) < cfg.min_depth_usd {
        return SecondLegFeasibility::reject(
            "insufficient_opposite_depth",
            format!(
                "opposite bid depth below min_depth_usd={}",
                cfg.min_depth_usd
            ),
        );
    }
    SecondLegFeasibility::ok(format!(
        "economic_bid={economic_bid} ask={ask} max_cap={max_cap}"
    ))
}

/// Simultaneous entry: require both directions feasible if either leg fills first.
pub fn assess_simultaneous_entry(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    yes_limit: Decimal,
    no_limit: Decimal,
    clip_shares: Decimal,
) -> SecondLegFeasibility {
    if !pair_ok(cfg, yes_limit, no_limit) {
        return SecondLegFeasibility::reject(
            "pair_not_ok",
            format!("yes={yes_limit} no={no_limit}"),
        );
    }
    let yes_first = assess_second_leg_completion(snap, cfg, Leg::Yes, yes_limit, clip_shares);
    if !yes_first.feasible {
        return SecondLegFeasibility::reject("yes_first_path", yes_first.detail);
    }
    let no_first = assess_second_leg_completion(snap, cfg, Leg::No, no_limit, clip_shares);
    if !no_first.feasible {
        return SecondLegFeasibility::reject("no_first_path", no_first.detail);
    }
    SecondLegFeasibility::ok("both single-leg completion paths feasible".to_string())
}

fn opposite_bid_depth_usd(book: &Book, at_or_below: Decimal) -> Decimal {
    book.bids
        .iter()
        .filter(|l| l.price <= at_or_below)
        .map(|l| l.price * l.size)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{dec, paper_10k, Book, Level, MarketSnap};

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level {
                price: dec(bid),
                size: dec(bsz),
            }],
            asks: vec![Level {
                price: dec(ask),
                size: dec(asz),
            }],
            tick_size: dec("0.01"),
        }
    }

    fn snap(now: i64, yes: Book, no: Book) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes,
            no,
            trades: vec![],
            data_ok: true,
            book_ts: now,
            jump: zero(),
            volatility: dec("0.01"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        }
    }

    #[test]
    fn opposite_ask_above_cap_rejects_first_leg_path() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let avg_no = dec("0.3745");
        let max_yes = max_second_leg_price(&cfg, avg_no).unwrap();
        let yes = book("0.58", "500", "0.64", "500");
        assert!(dec("0.64") > max_yes);
        let s = snap(now, yes, book("0.36", "500", "0.39", "500"));
        let out = assess_second_leg_completion(&s, &cfg, Leg::No, avg_no, dec("40"));
        assert!(!out.feasible);
        assert_eq!(out.code, "opposite_ask_above_cap");
    }

    #[test]
    fn balanced_book_allows_feasible_first_leg() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let out = assess_second_leg_completion(&s, &cfg, Leg::Yes, dec("0.40"), dec("30"));
        assert!(out.feasible, "{}", out.detail);
    }

    #[test]
    fn simultaneous_requires_both_directions() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let yes = book("0.40", "800", "0.43", "800");
        let no = book("0.52", "800", "0.55", "800");
        let s = snap(now, yes, no);
        assert!(assess_simultaneous_entry(&s, &cfg, dec("0.40"), dec("0.52"), dec("30")).feasible);
        let trap = snap(
            now,
            book("0.58", "500", "0.64", "500"),
            book("0.36", "500", "0.39", "500"),
        );
        assert!(
            !assess_simultaneous_entry(&trap, &cfg, dec("0.36"), dec("0.58"), dec("30")).feasible
        );
    }
}
