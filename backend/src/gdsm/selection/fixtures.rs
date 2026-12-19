//! Test fixtures for selection (not used in production scan).

use rust_decimal::Decimal;
use std::str::FromStr;

use crate::gdsm::{Aggressor, Book, Leg, Level, MarketSnap, Print};

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

pub fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d(bsz),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d(asz),
        }],
        tick_size: d("0.01"),
    }
}

/// Economic snap similar to engine tests; strong liquidity and pair margin.
pub fn rich_snap(now: i64) -> MarketSnap {
    MarketSnap {
        condition_id: "cond-excellent".into(),
        event_group: "iran".into(),
        title: "Ceasefire by year end".into(),
        yes_token: "yes-t".into(),
        no_token: "no-t".into(),
        liquidity_usd: d("8000"),
        yes: book("0.40", "800", "0.43", "800"),
        no: book("0.52", "800", "0.55", "800"),
        trades: vec![
            sell_print("p1", Leg::Yes, "0.40", "10", now - 60),
            sell_print("p2", Leg::No, "0.52", "10", now - 30),
        ],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: d("0.01"),
        volatility: d("0.01"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 30 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: Decimal::ZERO,
        tape_since: 0,
    }
}

pub fn moderate_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-moderate".into();
    s.yes = book("0.46", "120", "0.48", "120");
    s.no = book("0.48", "120", "0.50", "120");
    s.liquidity_usd = d("600");
    s.trades.clear();
    s
}

pub fn rejected_thin_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-rejected".into();
    s.liquidity_usd = d("5");
    s.yes = book("0.40", "1", "0.80", "1");
    s.no = book("0.55", "1", "0.90", "1");
    s
}

pub fn rich_snap_no_tape(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-no-tape".into();
    s.trades.clear();
    s
}

pub fn rich_snap_partial_tape(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-partial-tape".into();
    s.trades = vec![sell_print("p1", Leg::Yes, "0.40", "10", now - 60)];
    s
}

pub fn stale_book_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-stale".into();
    s.book_ts = now - 3600;
    s
}

pub fn invalid_book_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-invalid-book".into();
    s.yes = Book {
        bids: vec![],
        asks: vec![],
        tick_size: d("0.01"),
    };
    s
}

/// Quality-passing but execution-infeasible: heavily skewed books where the cheap side plus
/// the expensive side's ask cannot complete a pair (2026-12-06 production shape).
pub fn skewed_execution_infeasible_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-skewed".into();
    s.title = "Ceasefire by 2027?".into();
    s.liquidity_usd = d("9000");
    // Bids 0.02 + 0.96 = 0.98 pass pair_ok, but a NO first leg at 0.96 leaves a 0.02 YES
    // cap and no YES ask at or below it. (With 0.95 the corrected 0.03 cap reaches the ask.)
    s.yes = book("0.02", "5000", "0.03", "5000");
    s.no = book("0.96", "5000", "0.97", "5000");
    s.trades = vec![
        sell_print("p1", Leg::Yes, "0.02", "10", now - 60),
        sell_print("p2", Leg::No, "0.96", "10", now - 30),
    ];
    s
}

pub fn pair_fail_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-pair-fail".into();
    s.yes = book("0.50", "500", "0.51", "500");
    s.no = book("0.50", "500", "0.51", "500");
    s.trades.clear();
    s
}

pub fn rejected_wide_spread_snap(now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = "cond-spread".into();
    s.yes = book("0.30", "100", "0.50", "100");
    s.no = book("0.40", "100", "0.60", "100");
    s
}

fn sell_print(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
    Print {
        id: id.into(),
        leg,
        price: d(price),
        size: d(size),
        ts,
        aggressor: Aggressor::Sell,
    }
}
