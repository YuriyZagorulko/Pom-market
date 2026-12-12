//! Quiet books versus stale books.
//!
//! A book that has not changed for `book_stale_secs` is quiet when the venue served
//! that same book uncached within `book_stale_secs` (`venue_confirmed_ts`). A quiet
//! book keeps its resting bids and still matches prints, but nothing new is quoted.
//! Without that venue evidence an unchanged book is stale, exactly as before.

use std::str::FromStr;

use rust_decimal::Decimal;

use super::engine::{
    step, Aggressor, EngineState, MarketSnap, OrderSide, OrderStatus, Print, QuoteMode, Regime,
    SimMode, StepInput, StepReport,
};
use super::paper_10k;
use super::selection::fixtures::rich_snap;

fn money(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

/// A book that last changed `age_secs` ago. `confirmed_age` is how long ago the venue
/// last served it uncached; `None` means the venue gave no such evidence.
fn market(now: i64, id: &str, age_secs: i64, confirmed_age: Option<i64>) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = id.into();
    snap.yes_token = format!("{id}-yes");
    snap.no_token = format!("{id}-no");
    snap.book_ts = now - age_secs;
    snap.venue_confirmed_ts = confirmed_age.map(|age| now - age).unwrap_or(0);
    snap.jump = Decimal::ZERO;
    snap.volatility = money("0.01");
    snap
}

fn live_buys(state: &EngineState, id: &str) -> Vec<(String, OrderStatus)> {
    state
        .orders
        .iter()
        .filter(|order| {
            order.condition_id == id
                && order.side == OrderSide::Buy
                && matches!(
                    order.status,
                    OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
                )
        })
        .map(|order| (order.id.clone(), order.status))
        .collect()
}

fn resting(state: &EngineState, id: &str) -> Vec<String> {
    live_buys(state, id)
        .into_iter()
        .filter(|(_, status)| matches!(status, OrderStatus::Open | OrderStatus::Partial))
        .map(|(id, _)| id)
        .collect()
}

fn tick(state: &mut EngineState, now: i64, snaps: &[MarketSnap]) -> StepReport {
    let cfg = paper_10k();
    step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps,
        },
    )
}

/// Places a first bid on an active book and returns the engine and its bid ids.
fn quoted(now: i64, id: &str) -> (EngineState, Vec<String>) {
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(&mut state, now, &[market(now, id, 0, Some(0))]);
    let bids = resting(&state, id);
    assert!(!bids.is_empty(), "the active book must be quoted first");
    (state, bids)
}

#[test]
fn the_boundary_is_still_fifteen_seconds() {
    assert_eq!(paper_10k().book_stale_secs, 15);
}

#[test]
fn a_quiet_book_the_venue_confirmed_keeps_its_resting_bid() {
    let now = 1_700_000_000i64;
    let (mut state, bids) = quoted(now, "quiet");
    let later = now + 40;
    // No change for 40 seconds, but the venue served this book 1 second ago.
    let report = tick(&mut state, later, &[market(later, "quiet", 40, Some(1))]);
    assert_ne!(report.regime, Regime::Halted);
    assert_eq!(
        resting(&state, "quiet"),
        bids,
        "the quiet bid must stay resting"
    );
    assert!(report.cancelled.is_empty());
    assert!(report.placed.is_empty(), "a quiet book is not quoted again");
    assert!(report
        .audits
        .iter()
        .any(|row| row.condition_id == "quiet" && row.action == "QUIET_BOOK_HOLD"));
    assert!(!report
        .audits
        .iter()
        .any(|row| row.condition_id == "quiet" && row.action == "STALE_BOOK"));
    assert!(state.capital.identity_ok());
}

#[test]
fn an_unchanged_book_without_venue_evidence_is_stale_and_cancelled() {
    let now = 1_700_000_000i64;
    let (mut state, bids) = quoted(now, "silent");
    let later = now + 40;
    let report = tick(&mut state, later, &[market(later, "silent", 40, None)]);
    assert_eq!(report.regime, Regime::Halted);
    assert!(resting(&state, "silent").is_empty());
    assert!(bids.iter().all(|id| state
        .orders
        .iter()
        .any(|order| order.id == *id && order.status == OrderStatus::CancelPending)));
    assert!(state.capital.identity_ok());
}

#[test]
fn a_sixteen_second_old_book_or_confirmation_is_stale() {
    let now = 1_700_000_000i64;
    let later = now + 16;

    // Book 16 s unchanged, no venue evidence: stale.
    let (mut no_evidence, _) = quoted(now, "edge");
    tick(&mut no_evidence, later, &[market(later, "edge", 16, None)]);
    assert!(resting(&no_evidence, "edge").is_empty());

    // Book 16 s unchanged and the venue's last serve is also 16 s old: stale.
    let (mut old_evidence, _) = quoted(now, "edge");
    tick(
        &mut old_evidence,
        later,
        &[market(later, "edge", 16, Some(16))],
    );
    assert!(resting(&old_evidence, "edge").is_empty());

    // Book 16 s unchanged, venue served it 15 s ago: quiet, bid kept.
    let (mut at_line, bids) = quoted(now, "edge");
    tick(&mut at_line, later, &[market(later, "edge", 16, Some(15))]);
    assert_eq!(resting(&at_line, "edge"), bids);
}

#[test]
fn a_venue_clock_older_than_the_book_change_is_not_evidence() {
    let now = 1_700_000_000i64;
    let (mut state, _) = quoted(now, "odd");
    let later = now + 20;
    let mut snap = market(later, "odd", 20, None);
    // Served before the book's own last change: says nothing about the book now.
    snap.venue_confirmed_ts = snap.book_ts - 1;
    tick(&mut state, later, &[snap]);
    assert!(resting(&state, "odd").is_empty());
}

#[test]
fn a_disconnected_feed_cancels_even_with_a_recent_venue_clock_and_recovery_quotes_once() {
    let now = 1_700_000_000i64;
    let (mut state, bids) = quoted(now, "feed");
    let later = now + 5;
    let mut down = market(later, "feed", 0, Some(0));
    down.data_ok = false;
    let report = tick(&mut state, later, &[down]);
    assert_eq!(report.regime, Regime::Halted);
    assert!(resting(&state, "feed").is_empty());

    let cfg = paper_10k();
    // Recovery waits for the cancelled bid to be finalized after the late-print grace (F1).
    let back = later + cfg.cancel_delay_secs + cfg.late_print_grace_secs + 1;
    tick(&mut state, back, &[market(back, "feed", 0, Some(0))]);
    let again = resting(&state, "feed");
    assert_eq!(
        again.len(),
        bids.len(),
        "recovery must not stack a second bid"
    );
    assert!(again.iter().all(|id| !bids.contains(id)));

    let steady = back + 1;
    let report = tick(&mut state, steady, &[market(steady, "feed", 0, Some(0))]);
    assert!(report.placed.is_empty());
    assert_eq!(resting(&state, "feed"), again);
    assert!(state.capital.identity_ok());
}

#[test]
fn a_quiet_book_fills_a_resting_bid_from_a_later_sell_print_only() {
    let now = 1_700_000_000i64;
    let (mut state, _) = quoted(now, "print");
    let order = state
        .orders
        .iter()
        .find(|order| order.condition_id == "print" && order.live())
        .unwrap()
        .clone();
    let later = now + 40;
    let mut snap = market(later, "print", 40, Some(1));
    snap.trades = vec![
        // Before the bid existed: never ours.
        Print {
            id: "before".into(),
            leg: order.leg,
            price: order.limit - money("0.01"),
            size: order.original_shares,
            ts: order.placed_ts - 1,
            aggressor: Aggressor::Sell,
        },
        // After placement, through the bid: a fill on a quiet but current book.
        Print {
            id: "after".into(),
            leg: order.leg,
            price: order.limit - money("0.01"),
            size: order.original_shares,
            ts: now + 20,
            aggressor: Aggressor::Sell,
        },
    ];
    let invested_before = state.capital.invested;
    let report = tick(&mut state, later, &[snap.clone()]);
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(report.new_fills[0].ts, now + 20);
    assert!(state.capital.invested > invested_before);
    assert!(state.capital.identity_ok());

    let again = tick(
        &mut state,
        later + 1,
        &[market(later + 1, "print", 41, Some(0))],
    );
    assert!(
        again.new_fills.is_empty(),
        "the same prints do not fill twice"
    );
}

#[test]
fn a_stale_book_does_not_fill_even_from_a_later_print() {
    let now = 1_700_000_000i64;
    let (mut state, _) = quoted(now, "dead");
    let order = state
        .orders
        .iter()
        .find(|order| order.condition_id == "dead" && order.live())
        .unwrap()
        .clone();
    let later = now + 40;
    let mut snap = market(later, "dead", 40, None);
    snap.trades = vec![Print {
        id: "after".into(),
        leg: order.leg,
        price: order.limit - money("0.01"),
        size: order.original_shares,
        ts: now + 20,
        aggressor: Aggressor::Sell,
    }];
    let report = tick(&mut state, later, &[snap]);
    assert!(report.new_fills.is_empty());
}

#[test]
fn a_new_market_on_a_quiet_book_is_not_quoted() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = tick(&mut state, now, &[market(now, "new", 40, Some(0))]);
    assert_ne!(report.regime, Regime::Halted);
    assert!(report.placed.is_empty());
    assert!(live_buys(&state, "new").is_empty());
}

#[test]
fn quiet_markets_do_not_halt_the_book_and_a_stale_one_still_cancels() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(
        &mut state,
        now,
        &[market(now, "q", 0, Some(0)), market(now, "s", 0, Some(0))],
    );
    let quiet_bids = resting(&state, "q");
    assert!(!quiet_bids.is_empty());
    let later = now + 30;
    let report = tick(
        &mut state,
        later,
        &[
            market(later, "q", 30, Some(2)),
            market(later, "s", 30, None),
        ],
    );
    assert_ne!(report.regime, Regime::Halted);
    assert_eq!(resting(&state, "q"), quiet_bids);
    assert!(resting(&state, "s").is_empty());
    assert!(report
        .audits
        .iter()
        .any(|row| row.condition_id == "s" && row.action == "STALE_BOOK"));
    assert!(state.capital.identity_ok());
}

#[test]
fn an_event_jump_still_stops_quoting_with_venue_evidence_present() {
    let now = 1_700_000_000i64;
    let mut jumped = market(now, "jump", 0, Some(0));
    jumped.jump = money("0.20");
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = tick(&mut state, now, &[jumped]);
    assert_eq!(report.regime, Regime::Event);
    assert!(report.placed.is_empty());
}
