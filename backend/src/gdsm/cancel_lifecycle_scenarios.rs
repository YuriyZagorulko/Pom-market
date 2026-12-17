//! Cancel lifecycle under the event runtime: timestamps, the finalisation deadline, late
//! and partial fills, restart, and a market that is no longer observed.

use std::collections::BTreeMap;
use std::str::FromStr;

use rust_decimal::Decimal;

use super::engine::{
    step, step_market_events, AccountControl, Aggressor, EngineState, MarketSnap, OrderStatus,
    Print, QuoteMode, SimMode, StepInput, StepReport,
};
use super::paper_10k;
use super::runtime::TRADE_LOOKBACK_SECS;
use super::selection::fixtures::rich_snap;

const T0: i64 = 1_700_000_000;

fn money(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn market(now: i64, id: &str, age_secs: i64) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = id.into();
    snap.yes_token = format!("{id}-yes");
    snap.no_token = format!("{id}-no");
    snap.event_group = format!("{id}-group");
    snap.book_ts = now - age_secs;
    snap.jump = Decimal::ZERO;
    snap.volatility = money("0.01");
    snap
}

/// One event transaction: only `snaps` are observed, `tapes` holds the complete-tape
/// watermark of each market whose prints were read.
fn event(
    state: &mut EngineState,
    now: i64,
    snaps: &[MarketSnap],
    tapes: &[(&str, i64)],
) -> StepReport {
    let cfg = paper_10k();
    let tapes: BTreeMap<String, i64> = tapes.iter().map(|(id, ts)| ((*id).into(), *ts)).collect();
    step_market_events(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps,
        },
        AccountControl::Run,
        &tapes,
        false,
    )
}

/// A strategy with resting bids on `ids`, placed at `T0`.
fn quoted(ids: &[&str]) -> EngineState {
    let cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    let snaps: Vec<MarketSnap> = ids.iter().map(|id| market(T0, id, 0)).collect();
    step(
        &mut state,
        StepInput {
            now: T0,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &snaps,
        },
    );
    for id in ids {
        assert!(
            state
                .orders
                .iter()
                .any(|order| order.condition_id == *id && order.live()),
            "{id} has no resting bid"
        );
    }
    state
}

fn orders_of<'a>(
    state: &'a EngineState,
    id: &'a str,
) -> impl Iterator<Item = &'a super::engine::RestingOrder> {
    state
        .orders
        .iter()
        .filter(move |order| order.condition_id == id)
}

/// Cancels the bids of `id` through a stale book observed at `now`.
fn cancel_by_stale_book(state: &mut EngineState, id: &str, now: i64) {
    event(state, now, &[market(now, id, 40)], &[]);
    assert!(orders_of(state, id).all(|order| order.status == OrderStatus::CancelPending));
}

fn grace() -> i64 {
    paper_10k().late_print_grace_secs
}

#[test]
fn a_cancel_records_when_it_was_asked_scheduled_and_finalised_and_why() {
    let mut state = quoted(&["m"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "m", asked);
    let delay = paper_10k().cancel_delay_secs;
    for order in orders_of(&state, "m") {
        assert_eq!(order.cancel_requested_ts, Some(asked));
        assert_eq!(order.cancel_effective_ts, Some(asked + delay));
        assert_eq!(order.cancel_scheduled_effective_ts, Some(asked + delay));
        assert_eq!(order.cancel_finalized_ts, None);
        let meta = &state.cancel_meta[&order.id];
        assert!(
            meta.reason.contains("(stale_unconfirmed)"),
            "the reason names the book state: {}",
            meta.reason
        );
    }
    // A second bad observation does not move the request time.
    event(&mut state, asked + 5, &[market(asked + 5, "m", 45)], &[]);
    assert!(orders_of(&state, "m").all(|order| order.cancel_requested_ts == Some(asked)));

    let done = asked + delay + grace() + 1;
    event(&mut state, done, &[market(done, "m", 0)], &[("m", done)]);
    for order in orders_of(&state, "m").filter(|order| order.cancel_requested_ts.is_some()) {
        assert_eq!(order.status, OrderStatus::Cancelled);
        assert_eq!(order.cancel_requested_ts, Some(asked));
        assert_eq!(order.cancel_scheduled_effective_ts, Some(asked + delay));
        assert_eq!(order.cancel_finalized_ts, Some(done));
        assert_eq!(order.reserved_usd, Decimal::ZERO);
        assert!(order
            .cancellation_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("(stale_unconfirmed)")));
    }
    assert!(state.capital.identity_ok());
}

#[test]
fn an_empty_book_is_reported_as_no_data_not_as_an_invalid_tick() {
    let mut state = quoted(&["m"]);
    let now = T0 + 20;
    let mut blank = market(now, "m", 0);
    blank.yes.bids.clear();
    blank.yes.asks.clear();
    blank.no.bids.clear();
    blank.no.asks.clear();
    blank.book_ts = 0;
    blank.data_ok = false;
    event(&mut state, now, &[blank], &[]);
    assert_eq!(state.stats.book_states.get("no_data").copied(), Some(1));
    assert!(orders_of(&state, "m").all(|order| {
        order.status == OrderStatus::CancelPending
            && state.cancel_meta[&order.id].reason.contains("(no_data)")
    }));
}

#[test]
fn a_quiet_market_keeps_its_cancel_pending_until_a_complete_tape_covers_the_grace() {
    let mut state = quoted(&["quiet", "busy"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "quiet", asked);
    let held: Decimal = orders_of(&state, "quiet").map(|o| o.reserved_usd).sum();
    assert!(held > Decimal::ZERO);
    let effective = asked + paper_10k().cancel_delay_secs;

    // No stream events and no prints for the quiet market: other markets keep stepping.
    for offset in [1, 200, grace() + 5, grace() + 300] {
        let now = effective + offset;
        event(&mut state, now, &[market(now, "busy", 0)], &[("busy", now)]);
        assert!(orders_of(&state, "quiet").all(|o| o.status == OrderStatus::CancelPending));
        assert_eq!(
            orders_of(&state, "quiet")
                .map(|o| o.reserved_usd)
                .sum::<Decimal>(),
            held
        );
    }
    // A failed tape read leaves no watermark: still pending, reserve kept.
    let now = effective + grace() + 310;
    event(&mut state, now, &[market(now, "quiet", 0)], &[]);
    assert!(orders_of(&state, "quiet")
        .filter(|o| o.cancel_requested_ts.is_some())
        .all(|o| o.status == OrderStatus::CancelPending && o.reserved_usd > Decimal::ZERO));
    assert_eq!(state.stats.cancels_finalized_without_tape_proof, 0);

    // The first complete tape inside the provable window finalises it.
    let now = effective + grace() + 320;
    event(
        &mut state,
        now,
        &[market(now, "quiet", 0)],
        &[("quiet", now)],
    );
    assert!(orders_of(&state, "quiet")
        .filter(|o| o.cancel_requested_ts.is_some())
        .all(|o| o.status == OrderStatus::Cancelled && o.reserved_usd == Decimal::ZERO));
    assert_eq!(state.stats.cancels_finalized_without_tape_proof, 0);
    assert!(state.capital.identity_ok());
}

#[test]
fn a_cancel_whose_proof_window_was_missed_is_finalised_at_the_deadline_once() {
    let mut state = quoted(&["lost", "busy"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "lost", asked);
    let effective = asked + paper_10k().cancel_delay_secs;
    let deadline = effective + grace() + TRADE_LOOKBACK_SECS;
    let ids: Vec<String> = orders_of(&state, "lost").map(|o| o.id.clone()).collect();
    let held: Decimal = orders_of(&state, "lost").map(|o| o.reserved_usd).sum();
    assert!(held > Decimal::ZERO);

    // One second before the deadline nothing is released, with or without a late tape.
    let now = deadline - 1;
    event(&mut state, now, &[market(now, "busy", 0)], &[("busy", now)]);
    assert!(orders_of(&state, "lost").all(|o| o.status == OrderStatus::CancelPending));
    let available = state.capital.available;

    // At the deadline the order is finalised although its market is not observed at all.
    let report = event(
        &mut state,
        deadline,
        &[market(deadline, "busy", 0)],
        &[("busy", deadline)],
    );
    for id in &ids {
        let order = state.orders.iter().find(|o| &o.id == id).unwrap();
        assert_eq!(order.status, OrderStatus::Cancelled);
        assert_eq!(order.reserved_usd, Decimal::ZERO);
        assert_eq!(order.cancel_finalized_ts, Some(deadline));
    }
    assert_eq!(
        state.stats.cancels_finalized_without_tape_proof,
        ids.len() as u64
    );
    assert!(report
        .notes
        .iter()
        .any(|note| note.starts_with("CANCEL_FINALIZED_WITHOUT_TAPE_PROOF")));
    // The reserve came back; at most one new clip was quoted on the observed market.
    assert!(
        state.capital.available >= available + held - paper_10k().max_clip_usd * Decimal::from(2)
    );
    assert!(state.capital.identity_ok());

    // Released once: a later step, and a late tape for the market, change nothing.
    let later = deadline + 30;
    let mut back = market(later, "lost", 0);
    back.trades = vec![Print {
        id: "after-deadline".into(),
        leg: state.orders.iter().find(|o| o.id == ids[0]).unwrap().leg,
        price: money("0.01"),
        size: Decimal::from(1000),
        ts: effective - 1,
        aggressor: Aggressor::Sell,
    }];
    let again = event(&mut state, later, &[back], &[("lost", later)]);
    assert!(again
        .new_fills
        .iter()
        .all(|fill| !ids.contains(&fill.order_id)));
    assert_eq!(
        state.stats.cancels_finalized_without_tape_proof,
        ids.len() as u64
    );
    assert!(state.capital.identity_ok());
}

#[test]
fn a_late_print_from_before_the_cancel_fills_once_and_the_rest_is_released_once() {
    let mut state = quoted(&["m"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "m", asked);
    let effective = asked + paper_10k().cancel_delay_secs;
    let order = orders_of(&state, "m").next().unwrap().clone();
    let part = (order.original_shares / Decimal::from(4)).round_dp(2);
    let print = |id: &str, ts: i64| Print {
        id: id.into(),
        leg: order.leg,
        price: order.limit - money("0.01"),
        size: part,
        ts,
        aggressor: Aggressor::Sell,
    };

    // During the grace: a print from before the effective cancel fills, one from after
    // it does not.
    let now = effective + 60;
    let mut snap = market(now, "m", 0);
    snap.trades = vec![
        print("before", effective - 1),
        print("after", effective + 1),
    ];
    let report = event(&mut state, now, &[snap.clone()], &[("m", now)]);
    let fills: Vec<_> = report
        .new_fills
        .iter()
        .filter(|f| f.order_id == order.id)
        .collect();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].shares, part);
    let after_fill = state
        .orders
        .iter()
        .find(|o| o.id == order.id)
        .unwrap()
        .clone();
    assert_eq!(after_fill.status, OrderStatus::CancelPending);
    assert!(after_fill.reserved_usd > Decimal::ZERO);
    assert!(after_fill.reserved_usd < order.reserved_usd);
    assert!(state.capital.identity_ok());

    // The same prints again: nothing.
    let now = effective + 90;
    let mut repeat = market(now, "m", 0);
    repeat.trades = snap.trades.clone();
    let report = event(&mut state, now, &[repeat], &[("m", now)]);
    assert!(report.new_fills.iter().all(|f| f.order_id != order.id));

    // After the grace the unfilled remainder is released, exactly once.
    let invested = state.capital.invested;
    let now = effective + grace() + 1;
    event(&mut state, now, &[market(now, "m", 0)], &[("m", now)]);
    let done = state
        .orders
        .iter()
        .find(|o| o.id == order.id)
        .unwrap()
        .clone();
    assert_eq!(done.status, OrderStatus::Cancelled);
    assert_eq!(done.reserved_usd, Decimal::ZERO);
    assert_eq!(done.filled_shares, part);
    assert_eq!(state.capital.invested, invested);
    assert!(state.capital.identity_ok());
    let total = state.capital.available + state.capital.reserved + state.capital.invested;
    let now = now + 10;
    event(&mut state, now, &[market(now, "m", 0)], &[("m", now)]);
    // New quotes move cash between available and reserved only.
    assert_eq!(
        state.capital.available + state.capital.reserved + state.capital.invested,
        total
    );
    assert!(state.capital.identity_ok());
}

#[test]
fn a_restart_keeps_pending_cancels_their_times_and_their_reserve() {
    let mut state = quoted(&["m", "other"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "m", asked);
    let effective = asked + paper_10k().cancel_delay_secs;

    // Restart before finalisation: the state is all that survives.
    let saved = serde_json::to_string(&state).unwrap();
    let mut restored: EngineState = serde_json::from_str(&saved).unwrap();
    assert_eq!(serde_json::to_string(&restored).unwrap(), saved);
    for order in orders_of(&restored, "m") {
        assert_eq!(order.status, OrderStatus::CancelPending);
        assert_eq!(order.cancel_requested_ts, Some(asked));
        assert_eq!(order.cancel_scheduled_effective_ts, Some(effective));
        assert!(order.reserved_usd > Decimal::ZERO);
    }
    // After the restart the worker has no book yet. The first observations of other
    // markets do not release anything.
    let now = effective + 30;
    event(
        &mut restored,
        now,
        &[market(now, "other", 0)],
        &[("other", now)],
    );
    assert!(orders_of(&restored, "m").all(|o| o.status == OrderStatus::CancelPending));
    assert!(orders_of(&restored, "other").any(|o| o.live()));

    // Restart again after the effective time, then the normal finalisation.
    let mut again: EngineState =
        serde_json::from_str(&serde_json::to_string(&restored).unwrap()).unwrap();
    let now = effective + grace() + 2;
    event(&mut again, now, &[market(now, "m", 0)], &[("m", now)]);
    assert!(orders_of(&again, "m")
        .filter(|o| o.cancel_requested_ts.is_some())
        .all(|o| o.status == OrderStatus::Cancelled && o.cancel_finalized_ts == Some(now)));
    assert!(again.capital.identity_ok());
}

#[test]
fn an_order_saved_by_the_previous_release_still_finalises() {
    // The previous release wrote neither `cancel_scheduled_effective_ts` nor
    // `cancel_finalized_ts`, and left `cancel_requested_ts` empty.
    let mut state = quoted(&["m"]);
    let asked = T0 + 100;
    cancel_by_stale_book(&mut state, "m", asked);
    let mut raw = serde_json::to_value(&state).unwrap();
    for order in raw["orders"].as_array_mut().unwrap() {
        let order = order.as_object_mut().unwrap();
        order.remove("cancel_scheduled_effective_ts");
        order.remove("cancel_finalized_ts");
        order.insert("cancel_requested_ts".into(), serde_json::Value::Null);
    }
    raw["stats"]
        .as_object_mut()
        .unwrap()
        .remove("cancels_finalized_without_tape_proof");
    let mut old: EngineState = serde_json::from_value(raw).unwrap();
    let now = asked + paper_10k().cancel_delay_secs + grace() + 1;
    event(&mut old, now, &[market(now, "m", 0)], &[("m", now)]);
    assert!(orders_of(&old, "m")
        .filter(|o| o.cancel_finalized_ts.is_some())
        .all(|o| o.status == OrderStatus::Cancelled && o.reserved_usd == Decimal::ZERO));
    assert!(orders_of(&old, "m").any(|o| o.cancel_finalized_ts == Some(now)));
    assert!(old.capital.identity_ok());
}

#[test]
fn an_unobserved_market_keeps_resting_orders_until_a_safety_observation_arrives() {
    // The runtime's recovery window: the market is simply not stepped. Its bid stays, a
    // print that traded through it meanwhile is matched when the book is back.
    let mut state = quoted(&["held", "busy"]);
    let order = orders_of(&state, "held").next().unwrap().clone();
    for offset in [5, 12, 20, 29] {
        let now = T0 + offset;
        event(&mut state, now, &[market(now, "busy", 0)], &[("busy", now)]);
        let kept = state.orders.iter().find(|o| o.id == order.id).unwrap();
        assert_eq!(kept.status, OrderStatus::Open);
        assert_eq!(kept.limit, order.limit);
        assert_eq!(kept.cancel_requested_ts, None);
    }
    let now = T0 + 31;
    let mut back = market(now, "held", 0);
    back.trades = vec![Print {
        id: "during-recovery".into(),
        leg: order.leg,
        price: order.limit - money("0.01"),
        size: order.original_shares,
        ts: T0 + 15,
        aggressor: Aggressor::Sell,
    }];
    let report = event(&mut state, now, &[back.clone()], &[("held", now)]);
    assert_eq!(
        report
            .new_fills
            .iter()
            .filter(|f| f.order_id == order.id)
            .count(),
        1
    );
    let report = event(&mut state, now + 1, &[back], &[("held", now + 1)]);
    assert!(report.new_fills.iter().all(|f| f.order_id != order.id));
    assert!(state.capital.identity_ok());
}

#[test]
fn a_regressed_book_clock_is_named_as_such_in_the_cancel_reason() {
    let mut state = quoted(&["m"]);
    // A fresh book whose source clock is behind the one already acted on (T0).
    let now = T0 + 3;
    event(&mut state, now, &[market(now, "m", 5)], &[]);
    assert!(orders_of(&state, "m").all(|order| {
        order.status == OrderStatus::CancelPending
            && state.cancel_meta[&order.id]
                .reason
                .contains("(book_ts_regression)")
    }));
}
