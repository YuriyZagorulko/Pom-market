//! Deterministic fill scenarios for the paper execution model.
//!
//! A child module of `engine`, so it drives the real private `apply_trades` and the
//! public `step`. Nothing here changes a queue rule or an execution assumption: every
//! case states what the model must do and checks it. The rules under test:
//!
//! * a sell-aggressor print below our limit fills `min(remaining, print size left)`;
//! * a print at our limit first consumes `queue_ahead` (displayed size ahead of us
//!   when we joined) and fills only the excess; the queue estimate shrinks either way;
//! * a print above our limit, on the other leg, or with a buy aggressor never fills;
//! * a print at or before the placement second never fills (strict boundary);
//! * a print at or after `cancel_effective_ts` never fills; one before it does;
//! * every `(print, order)` pair is decided once, across ticks and restarts.

use super::*;
use crate::gdsm::selection::fixtures::rich_snap;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn cfg() -> GdsmConfig {
    paper_10k()
}

/// A usable book for market `c1` observed at `now`.
fn frame(now: i64, trades: Vec<Print>) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = "c1".into();
    snap.trades = trades;
    snap.book_ts = now;
    snap.jump = zero();
    snap
}

fn print(id: &str, leg: Leg, price: &str, size: &str, ts: i64, aggressor: Aggressor) -> Print {
    Print {
        id: id.into(),
        leg,
        price: d(price),
        size: d(size),
        ts,
        aggressor,
    }
}

fn sell(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
    print(id, leg, price, size, ts, Aggressor::Sell)
}

/// Rests a YES bid at `limit` for `shares`, `ahead` shares displayed ahead of it.
fn resting(state: &mut EngineState, id: &str, limit: &str, shares: &str, ahead: &str, placed: i64) {
    let reserve = d(limit) * d(shares) * d("1.1");
    state.orders.push(RestingOrder {
        id: id.into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: d(limit),
        original_shares: d(shares),
        reserved_usd: reserve,
        status: OrderStatus::Open,
        placed_ts: placed,
        queue_ahead: Some(d(ahead)),
        queue_estimated: true,
        updated_at: placed,
        ..Default::default()
    });
    state.capital.available -= reserve;
    state.capital.reserved += reserve;
}

fn empty_report() -> StepReport {
    StepReport {
        funnel: Default::default(),
        regime: Regime::Quiet,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    }
}

/// Runs the fill matcher alone for one observation.
fn deliver(state: &mut EngineState, now: i64, trades: Vec<Print>) -> StepReport {
    let mut report = empty_report();
    apply_trades(
        state,
        &cfg(),
        SimMode::Conservative,
        now,
        Regime::Quiet,
        &[frame(now, trades)],
        &mut report,
    );
    report
}

fn order<'a>(state: &'a EngineState, id: &str) -> &'a RestingOrder {
    state
        .orders
        .iter()
        .find(|o| o.id == id)
        .expect("order exists")
}

fn rejected(report: &StepReport, action: &str) -> usize {
    report.audits.iter().filter(|a| a.action == action).count()
}

fn yes_shares(state: &EngineState) -> Decimal {
    state
        .markets
        .get("c1")
        .map(|m| m.yes_shares)
        .unwrap_or(zero())
}

// 1
#[test]
fn s01_eligible_print_clears_the_queue_and_fills_the_excess() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("p1", Leg::Yes, "0.40", "130", T0 + 3)],
    );
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(
        report.new_fills[0].shares,
        d("30"),
        "130 traded, 100 was ahead"
    );
    assert_eq!(report.new_fills[0].quality, FillQuality::EstimatedQueue);
    let o = order(&state, "o1");
    assert_eq!(o.filled_shares, d("30"));
    assert_eq!(o.status, OrderStatus::Partial);
    assert_eq!(o.queue_ahead, Some(zero()));
    assert_eq!(yes_shares(&state), d("30"));
    assert!(state.capital.identity_ok());
}

// 2
#[test]
fn s02_print_too_small_to_clear_the_queue_does_not_fill_but_advances_it() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("p1", Leg::Yes, "0.40", "60", T0 + 3)],
    );
    assert!(report.new_fills.is_empty());
    assert_eq!(rejected(&report, "REJECT_FILL_PRICE"), 1);
    let o = order(&state, "o1");
    assert_eq!(o.filled_shares, zero());
    assert_eq!(o.status, OrderStatus::Open);
    assert_eq!(o.queue_ahead, Some(d("40")), "60 of the 100 ahead traded");
    assert_eq!(yes_shares(&state), zero());
    assert!(state.capital.identity_ok());
}

// 3
#[test]
fn s03_print_through_the_limit_fills_without_waiting_for_the_queue() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("p1", Leg::Yes, "0.39", "20", T0 + 3)],
    );
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(report.new_fills[0].shares, d("20"));
    // A resting maker bid trades at its own limit; the 0.39 print is recorded separately.
    assert_eq!(report.new_fills[0].price, d("0.40"));
    assert_eq!(report.new_fills[0].print_price, Some(d("0.39")));
    assert_eq!(report.new_fills[0].quality, FillQuality::ConfirmedThrough);
    assert_eq!(order(&state, "o1").queue_ahead, Some(d("100")));
}

// 4
#[test]
fn s04_partial_then_multiple_fills_complete_the_order_once() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    let r1 = deliver(
        &mut state,
        T0 + 5,
        vec![sell("p1", Leg::Yes, "0.39", "20", T0 + 3)],
    );
    assert_eq!(r1.new_fills[0].shares, d("20"));
    assert_eq!(order(&state, "o1").status, OrderStatus::Partial);
    let r2 = deliver(
        &mut state,
        T0 + 10,
        vec![
            sell("p2", Leg::Yes, "0.39", "15", T0 + 7),
            sell("p3", Leg::Yes, "0.38", "40", T0 + 8),
        ],
    );
    let shares: Vec<Decimal> = r2.new_fills.iter().map(|f| f.shares).collect();
    assert_eq!(
        shares,
        vec![d("15"), d("15")],
        "the last print only fills what is left"
    );
    let o = order(&state, "o1");
    assert_eq!(o.filled_shares, d("50"));
    assert_eq!(o.status, OrderStatus::Filled);
    assert_eq!(
        o.reserved_usd,
        zero(),
        "leftover reserve is released on a full fill"
    );
    assert_eq!(yes_shares(&state), d("50"));
    let r3 = deliver(
        &mut state,
        T0 + 15,
        vec![sell("p4", Leg::Yes, "0.30", "99", T0 + 12)],
    );
    assert!(r3.new_fills.is_empty(), "a filled order takes nothing more");
    assert!(state.capital.identity_ok());
}

// 5
#[test]
fn s05_queue_estimate_drains_across_prints_before_any_fill() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let mut fills = vec![];
    for (i, size) in ["40", "40", "40"].iter().enumerate() {
        let ts = T0 + 2 + i as i64;
        let r = deliver(
            &mut state,
            ts + 1,
            vec![sell(&format!("p{i}"), Leg::Yes, "0.40", size, ts)],
        );
        fills.push(r.new_fills.iter().map(|f| f.shares).sum::<Decimal>());
    }
    assert_eq!(
        fills,
        vec![zero(), zero(), d("20")],
        "120 traded at our price, 100 ahead"
    );
    assert_eq!(order(&state, "o1").queue_ahead, Some(zero()));
}

// 6
#[test]
fn s06_price_side_and_leg_must_match_the_resting_bid() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![
            sell("above", Leg::Yes, "0.41", "100", T0 + 2),
            print("lift", Leg::Yes, "0.39", "100", T0 + 3, Aggressor::Buy),
            sell("other-leg", Leg::No, "0.39", "100", T0 + 3),
            print(
                "unknown",
                Leg::Yes,
                "0.39",
                "100",
                T0 + 4,
                Aggressor::Unknown,
            ),
        ],
    );
    assert!(report.new_fills.is_empty());
    assert_eq!(rejected(&report, "REJECT_FILL_PRICE"), 1);
    assert_eq!(rejected(&report, "REJECT_FILL_BUY_AGGRESSOR"), 1);
    assert_eq!(rejected(&report, "REJECT_FILL_MISSING_AGGRESSOR"), 1);
    assert_eq!(order(&state, "o1").filled_shares, zero());
    assert_eq!(yes_shares(&state), zero());
}

// 7
#[test]
fn s07_print_before_placement_never_fills() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("old", Leg::Yes, "0.30", "100", T0 - 10)],
    );
    assert!(report.new_fills.is_empty());
    assert_eq!(rejected(&report, "REJECT_FILL_BEFORE_ORDER"), 1);
}

// 8 (regression for the same-second boundary)
#[test]
fn s08_print_in_the_placement_second_never_fills() {
    // The paper loop reads prints, then decides and stamps `placed_ts = now`. A print
    // stamped in that second was already on the tape the decision saw.
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("same", Leg::Yes, "0.30", "100", T0)],
    );
    assert!(report.new_fills.is_empty());
    assert_eq!(rejected(&report, "REJECT_FILL_BEFORE_ORDER"), 1);
    let report = deliver(
        &mut state,
        T0 + 6,
        vec![sell("next", Leg::Yes, "0.30", "10", T0 + 1)],
    );
    assert_eq!(report.new_fills.len(), 1, "one second later it is eligible");
}

// 9
#[test]
fn s09_print_after_placement_fills() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    let report = deliver(
        &mut state,
        T0 + 5,
        vec![sell("p1", Leg::Yes, "0.39", "10", T0 + 4)],
    );
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(
        report.new_fills[0].ts,
        T0 + 4,
        "the fill carries the venue print time"
    );
}

// 10
#[test]
fn s10_print_after_the_cancel_is_effective_never_fills() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    state.orders[0].status = OrderStatus::CancelPending;
    state.orders[0].cancel_effective_ts = Some(T0 + 10);
    let report = deliver(
        &mut state,
        T0 + 12,
        vec![
            sell("at", Leg::Yes, "0.30", "10", T0 + 10),
            sell("after", Leg::Yes, "0.30", "10", T0 + 11),
        ],
    );
    assert!(report.new_fills.is_empty());
    assert_eq!(rejected(&report, "REJECT_FILL_ORDER_CANCELLED"), 2);
}

// 11
#[test]
fn s11_cancel_racing_a_print_fills_only_what_traded_before_the_cancel() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "0", T0);
    state.orders[0].status = OrderStatus::CancelPending;
    state.orders[0].cancel_effective_ts = Some(T0 + 10);
    // Both prints arrive in one late observation, out of order.
    let report = deliver(
        &mut state,
        T0 + 14,
        vec![
            sell("late", Leg::Yes, "0.39", "10", T0 + 11),
            sell("early", Leg::Yes, "0.39", "8", T0 + 9),
        ],
    );
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(report.new_fills[0].shares, d("8"));
    assert_eq!(report.new_fills[0].ts, T0 + 9);
    let o = order(&state, "o1");
    assert_eq!(
        o.status,
        OrderStatus::CancelPending,
        "a fill does not undo the cancel"
    );
    assert_eq!(o.filled_shares, d("8"));
    assert!(state.capital.identity_ok());
}

// 12
#[test]
fn s12_duplicate_delivery_is_decided_once() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let p = sell("p1", Leg::Yes, "0.40", "130", T0 + 3);
    let r1 = deliver(&mut state, T0 + 5, vec![p.clone(), p.clone()]);
    assert_eq!(r1.new_fills.len(), 1);
    let queue = order(&state, "o1").queue_ahead;
    let r2 = deliver(&mut state, T0 + 6, vec![p]);
    assert!(r2.new_fills.is_empty());
    assert!(r2.audits.is_empty(), "a decided pair is skipped silently");
    assert_eq!(order(&state, "o1").filled_shares, d("30"));
    assert_eq!(
        order(&state, "o1").queue_ahead,
        queue,
        "the queue is not consumed twice"
    );
    // A rejected pair is decided once too: the queue does not drain again.
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let small = sell("s1", Leg::Yes, "0.40", "30", T0 + 3);
    deliver(&mut state, T0 + 5, vec![small.clone()]);
    deliver(&mut state, T0 + 6, vec![small]);
    assert_eq!(order(&state, "o1").queue_ahead, Some(d("70")));
}

// 13
#[test]
fn s13_out_of_order_delivery_gives_the_same_total() {
    let prints = [
        sell("a", Leg::Yes, "0.40", "70", T0 + 2),
        sell("b", Leg::Yes, "0.40", "50", T0 + 3),
        sell("c", Leg::Yes, "0.39", "5", T0 + 4),
    ];
    let mut forward = EngineState::new(d("10000"));
    resting(&mut forward, "o1", "0.40", "50", "100", T0);
    for (i, p) in prints.iter().enumerate() {
        deliver(&mut forward, T0 + 10 + i as i64, vec![p.clone()]);
    }
    let mut backward = EngineState::new(d("10000"));
    resting(&mut backward, "o1", "0.40", "50", "100", T0);
    for (i, p) in prints.iter().rev().enumerate() {
        deliver(&mut backward, T0 + 10 + i as i64, vec![p.clone()]);
    }
    assert_eq!(order(&forward, "o1").filled_shares, d("25"));
    assert_eq!(order(&backward, "o1").filled_shares, d("25"));
    assert_eq!(yes_shares(&forward), yes_shares(&backward));
    assert!(forward.capital.identity_ok() && backward.capital.identity_ok());
}

// 14
#[test]
fn s14_restart_recovery_does_not_refill_and_keeps_the_queue() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    let p1 = sell("p1", Leg::Yes, "0.40", "110", T0 + 3);
    deliver(&mut state, T0 + 5, vec![p1.clone()]);
    let saved = serde_json::to_vec(&state).unwrap();
    let mut restored: EngineState = serde_json::from_slice(&saved).unwrap();
    assert_eq!(restored, state);
    // The venue returns the same print again after the restart, plus a new one.
    let report = deliver(
        &mut restored,
        T0 + 8,
        vec![p1, sell("p2", Leg::Yes, "0.40", "5", T0 + 7)],
    );
    assert_eq!(report.new_fills.len(), 1);
    assert_eq!(report.new_fills[0].shares, d("5"));
    assert_eq!(order(&restored, "o1").filled_shares, d("15"));
    assert_eq!(restored.fills.len(), 2);
    assert!(restored.capital.identity_ok());
}

/// Places a first bid through `step` on an active book and returns the YES bid.
fn placed_by_step(state: &mut EngineState) -> RestingOrder {
    let cfg = cfg();
    let report = step(
        state,
        StepInput {
            now: T0,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[frame(T0, vec![])],
        },
    );
    assert!(!report.placed.is_empty(), "the active book must be quoted");
    state
        .orders
        .iter()
        .find(|o| o.leg == Leg::Yes && o.live())
        .expect("a YES bid rests")
        .clone()
}

fn step_at(state: &mut EngineState, snap: MarketSnap) -> StepReport {
    let cfg = cfg();
    step(
        state,
        StepInput {
            now: snap.book_ts.max(T0),
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    )
}

// 15
#[test]
fn s15_quiet_book_confirmed_by_the_venue_still_fills() {
    let mut state = EngineState::new(d("10000"));
    let bid = placed_by_step(&mut state);
    let later = T0 + 40;
    // Unchanged for 40 s but served uncached 1 s ago: quiet, not stale.
    let mut quiet = frame(later, vec![sell("q1", Leg::Yes, "0.30", "5", T0 + 20)]);
    quiet.book_ts = T0;
    quiet.venue_confirmed_ts = later - 1;
    let report = step(
        &mut state,
        StepInput {
            now: later,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg(),
            snaps: &[quiet],
        },
    );
    let fill = report
        .new_fills
        .iter()
        .find(|f| f.order_id == bid.id)
        .expect("the quiet book's resting bid matches the print");
    assert_eq!(fill.shares, d("5"));
    assert!(report.placed.is_empty(), "a quiet hold never places");
    assert!(state.capital.identity_ok());
}

// 16
#[test]
fn s16_stale_cancel_then_later_prints_never_fill() {
    let mut state = EngineState::new(d("10000"));
    let bid = placed_by_step(&mut state);
    let later = T0 + 40;
    // Unchanged for 40 s and no venue evidence: stale. The bid is cancelled, and the
    // print riding on the stale observation is not matched.
    let mut stale = frame(later, vec![sell("s1", Leg::Yes, "0.30", "5", T0 + 20)]);
    stale.book_ts = T0;
    let report = step(
        &mut state,
        StepInput {
            now: later,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg(),
            snaps: &[stale],
        },
    );
    assert!(report.new_fills.is_empty());
    let effective = order(&state, &bid.id)
        .cancel_effective_ts
        .expect("the stale book cancels the bid");
    // Later, fresh books carry prints after the cancel took effect.
    for k in 1..=3 {
        let ts = effective.max(later) + 5 * k;
        let report = step_at(
            &mut state,
            frame(
                ts,
                vec![sell(&format!("late{k}"), Leg::Yes, "0.30", "50", ts - 1)],
            ),
        );
        assert!(
            !report.new_fills.iter().any(|f| f.order_id == bid.id),
            "a cancelled bid never fills"
        );
    }
    assert_eq!(order(&state, &bid.id).filled_shares, zero());
    assert!(state.capital.identity_ok());
}

// 17 (regression for out-of-order book responses)
#[test]
fn s17_an_older_book_response_never_replaces_a_newer_one() {
    let mut state = EngineState::new(d("10000"));
    let bid = placed_by_step(&mut state);
    step_at(&mut state, frame(T0 + 5, vec![]));
    assert_eq!(state.last_book_ts.get("c1"), Some(&(T0 + 5)));
    // A response the venue stamped earlier than one already used, carrying a print.
    let mut older = frame(T0 + 6, vec![sell("o", Leg::Yes, "0.30", "5", T0 + 2)]);
    older.book_ts = T0 + 3;
    let report = step(
        &mut state,
        StepInput {
            now: T0 + 6,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg(),
            snaps: &[older],
        },
    );
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("BOOK_TS_REGRESSION c1")));
    assert!(
        report.new_fills.is_empty(),
        "nothing is matched on an out-of-order response"
    );
    assert!(
        report.placed.is_empty(),
        "nothing is quoted on an out-of-order response"
    );
    assert_eq!(
        state.last_book_ts.get("c1"),
        Some(&(T0 + 5)),
        "the newer clock is kept"
    );
    assert!(
        order(&state, &bid.id).cancel_effective_ts.is_some(),
        "safe cancel path"
    );
}

// End to end: placement -> queue position -> non-filling print -> eligible print ->
// fill -> persisted state -> recovery -> redelivery is a no-op.
#[test]
fn e2e_placement_queue_print_fill_persist_recover() {
    let mut state = EngineState::new(d("10000"));
    let bid = placed_by_step(&mut state);
    let displayed = frame(T0, vec![]).yes.best_bid().unwrap().size;
    assert_eq!(bid.placed_ts, T0);
    assert_eq!(
        bid.queue_ahead,
        Some(displayed),
        "joined behind the displayed size"
    );

    // A print at our price smaller than the queue: correctly no fill.
    let small = sell("e1", Leg::Yes, &bid.limit.to_string(), "300", T0 + 2);
    let r1 = step_at(&mut state, frame(T0 + 3, vec![small.clone()]));
    assert!(r1.new_fills.iter().all(|f| f.order_id != bid.id));
    assert_eq!(
        order(&state, &bid.id).queue_ahead,
        Some((displayed - d("300")).max(zero()))
    );

    // Enough volume at our price to clear the rest of the queue: fill the excess.
    let left = order(&state, &bid.id).queue_ahead.unwrap();
    let big_size = left + d("7");
    let big = sell(
        "e2",
        Leg::Yes,
        &bid.limit.to_string(),
        &big_size.to_string(),
        T0 + 4,
    );
    let r2 = step_at(&mut state, frame(T0 + 5, vec![small.clone(), big.clone()]));
    let fill = r2
        .new_fills
        .iter()
        .find(|f| f.order_id == bid.id)
        .expect("the excess over the queue fills");
    assert_eq!(fill.shares, d("7").min(bid.original_shares));
    assert_eq!(fill.quality, FillQuality::EstimatedQueue);
    let filled = order(&state, &bid.id).filled_shares;
    assert_eq!(filled, fill.shares);

    // Persist and recover, as the store does between ticks.
    let saved = serde_json::to_value(&state).unwrap();
    let mut recovered: EngineState = serde_json::from_value(saved).unwrap();
    assert_eq!(recovered, state);
    let r3 = step_at(&mut recovered, frame(T0 + 8, vec![small, big]));
    assert!(
        r3.new_fills.iter().all(|f| f.order_id != bid.id),
        "no refill after recovery"
    );
    assert_eq!(order(&recovered, &bid.id).filled_shares, filled);
    assert_eq!(recovered.fills.len(), state.fills.len());
    assert!(recovered.capital.identity_ok());
}

#[test]
fn unknown_queue_never_fills_at_touch_but_confirmed_through_still_fills_with_timestamps() {
    let mut state = EngineState::new(d("10000"));
    resting(&mut state, "o1", "0.40", "50", "100", T0);
    state.orders[0].queue_ahead = None;
    let rejected = deliver(
        &mut state,
        T0 + 30,
        vec![sell("p1", Leg::Yes, "0.40", "30", T0 + 3)],
    );
    assert!(rejected.new_fills.is_empty());
    assert!(rejected
        .audits
        .iter()
        .any(|a| a.action == "REJECT_FILL_QUEUE_UNKNOWN"));
    assert_eq!(state.stats.fills_rejected_conservative, 1);
    assert_eq!(
        order(&state, "o1").queue_ahead,
        None,
        "unknown stays unknown"
    );

    // A print strictly through the limit is confirmed regardless of queue.
    state.orders[0].status = OrderStatus::CancelPending;
    state.orders[0].cancel_requested_ts = Some(T0 + 18);
    state.orders[0].cancel_effective_ts = Some(T0 + 20);
    let filled = deliver(
        &mut state,
        T0 + 31,
        vec![sell("p2", Leg::Yes, "0.39", "10", T0 + 5)],
    );
    assert_eq!(filled.new_fills.len(), 1);
    assert_eq!(filled.new_fills[0].quality, FillQuality::ConfirmedThrough);
    assert_eq!(filled.new_fills[0].observed_ts, Some(T0 + 31));
    assert_eq!(filled.new_fills[0].cancel_effective_ts, Some(T0 + 20));
    assert_eq!(filled.new_fills[0].cancel_requested_ts, Some(T0 + 18));
    assert_eq!(state.stats.fills_before_effective_cancel, 1);
    assert!(state.stats.late_arriving_trade_events >= 1);
    assert!(state.capital.identity_ok());
}

#[test]
fn displayed_queue_ahead_sums_levels_and_is_unknown_when_improving() {
    let book = Book {
        bids: vec![
            Level {
                price: d("0.39"),
                size: d("100"),
            },
            Level {
                price: d("0.38"),
                size: d("50"),
            },
        ],
        asks: vec![Level {
            price: d("0.41"),
            size: d("100"),
        }],
        tick_size: d("0.01"),
    };
    assert_eq!(displayed_queue_ahead(&book, d("0.39")), Some(d("100")));
    assert_eq!(displayed_queue_ahead(&book, d("0.38")), Some(d("150")));
    assert_eq!(
        displayed_queue_ahead(&book, d("0.40")),
        None,
        "improving the best bid has no displayed queue at that price"
    );
}

#[test]
fn placement_guard_rejects_a_crossing_or_missing_post_only_price() {
    let mut state = EngineState::new(d("10000"));
    let now = T0;
    let snap = frame(now, vec![]);
    let mut report = empty_report();
    place_leg_internal(
        &mut state,
        &cfg(),
        now,
        &snap,
        Leg::Yes,
        d("0.43"), // equals the best ask: crossing, not post-only
        None,
        Regime::Quiet,
        &mut report,
        false,
        None,
    );
    assert!(state.orders.is_empty());
    assert!(report
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_POST_ONLY_CROSS"));

    let mut missing = snap.clone();
    missing.yes.asks.clear();
    let mut report2 = empty_report();
    place_leg_internal(
        &mut state,
        &cfg(),
        now,
        &missing,
        Leg::Yes,
        d("0.39"),
        None,
        Regime::Quiet,
        &mut report2,
        false,
        None,
    );
    assert!(state.orders.is_empty());
    assert!(report2
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_BOOK_MISSING"));
}
