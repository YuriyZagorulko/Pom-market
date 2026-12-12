//! Market rotation drain inside the paper step (F3, 2026-12-11).
//!
//! A draining market gets no new first leg; its resting first-leg bid is cancelled through the
//! normal cancel delay and late-print grace (so a sweep that already happened still fills); a
//! bid that completes an existing unpaired position keeps resting. Child module of `engine`.

use super::*;
use crate::gdsm::selection::fixtures::rich_snap;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c
}

fn frame(now: i64, trades: Vec<Print>) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = "c1".into();
    snap.trades = trades;
    snap.book_ts = now;
    snap.jump = zero();
    snap
}

fn run(st: &mut EngineState, c: &GdsmConfig, now: i64, snap: MarketSnap) -> StepReport {
    let r = step(
        st,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: c,
            snaps: &[snap],
        },
    );
    assert!(st.capital.identity_ok(), "capital identity broken at {now}");
    r
}

fn resting(state: &mut EngineState, id: &str, leg: Leg, limit: &str, shares: &str, placed: i64) {
    let reserve = d(limit) * d(shares);
    state.orders.push(RestingOrder {
        id: id.into(),
        condition_id: "c1".into(),
        leg,
        side: OrderSide::Buy,
        limit: d(limit),
        original_shares: d(shares),
        reserved_usd: reserve,
        status: OrderStatus::Open,
        placed_ts: placed,
        queue_ahead: Some(zero()),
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

fn live_buys(st: &EngineState) -> usize {
    st.orders
        .iter()
        .filter(|o| o.condition_id == "c1" && o.side == OrderSide::Buy && o.live())
        .count()
}

#[test]
fn r01_a_normal_market_gets_a_first_leg_but_a_draining_one_does_not() {
    let c = cfg();
    let mut normal = EngineState::new(d("10000"));
    run(&mut normal, &c, T0, frame(T0, vec![]));
    assert!(live_buys(&normal) > 0, "fixture market quotes a first leg");

    let mut draining = EngineState::new(d("10000"));
    draining.rotation_draining.insert("c1".into(), T0 - 10);
    let r = run(&mut draining, &c, T0, frame(T0, vec![]));
    assert_eq!(
        live_buys(&draining),
        0,
        "no new first leg on a draining market"
    );
    assert!(
        r.audits.iter().any(|a| a.action == "REJECT_ROTATION_DRAIN"),
        "the refusal is audited"
    );
    assert_eq!(draining.capital.reserved, zero());
}

#[test]
fn r02_the_resting_first_leg_is_cancelled_with_delay_and_grace_and_late_prints_still_fill() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    resting(&mut st, "o1", Leg::Yes, "0.40", "100", T0 - 600);
    st.rotation_draining.insert("c1".into(), T0);
    let mut report = empty_report();
    enforce_rotation_drain(&mut st, &c, T0, &mut report, Regime::Quiet);
    let o = st.orders.iter().find(|o| o.id == "o1").unwrap();
    assert_eq!(o.status, OrderStatus::CancelPending);
    assert_eq!(o.cancel_effective_ts, Some(T0 + c.cancel_delay_secs));
    assert_eq!(
        st.cancel_meta.get("o1").map(|m| m.class.as_str()),
        Some("lifecycle")
    );
    // Inside the grace the order is still live, so the market is not removable yet.
    let mut report = empty_report();
    apply_cancels(&mut st, T0 + 60, &c, &mut report, Regime::Quiet);
    assert!(st.orders[0].live());
    assert_eq!(
        crate::gdsm::rotation::removal_blocker(&st, "c1"),
        Some("order_live")
    );
    // A sweep stamped before the cancel arrives late (CDN lag) and fills the bid.
    let mut report = empty_report();
    let sweep = Print {
        id: "p1".into(),
        leg: Leg::Yes,
        price: d("0.38"),
        size: d("500"),
        ts: T0 + 1,
        aggressor: Aggressor::Sell,
    };
    apply_trades(
        &mut st,
        &c,
        SimMode::Conservative,
        T0 + 200,
        Regime::Quiet,
        &[frame(T0 + 200, vec![sweep])],
        &mut report,
    );
    assert_eq!(st.markets.get("c1").unwrap().yes_shares, d("100"));
    assert!(st.capital.identity_ok());
    // The position now blocks the rotation: the planner aborts the drain.
    assert!(crate::gdsm::rotation::has_position(&st, "c1"));
}

#[test]
fn r03_a_completing_second_leg_keeps_resting_on_a_draining_market() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "drain fixture");
    inv.add(Leg::Yes, d("100"), d("40"), T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("40");
    st.capital.invested += d("40");
    resting(&mut st, "second", Leg::No, "0.55", "100", T0);
    st.rotation_draining.insert("c1".into(), T0);
    assert_eq!(rotation_buy_cap(&st, "c1", Leg::No), Ok(Some(d("100"))));
    assert!(
        rotation_buy_cap(&st, "c1", Leg::Yes).is_err(),
        "no averaging into the held leg"
    );
    let mut report = empty_report();
    enforce_rotation_drain(&mut st, &c, T0 + 5, &mut report, Regime::Quiet);
    assert_eq!(
        st.orders[0].status,
        OrderStatus::Open,
        "the completing bid is kept"
    );
    assert!(report.cancelled.is_empty());
}

#[test]
fn r04_an_oversized_second_leg_is_withdrawn_but_the_position_is_untouched() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "drain fixture");
    inv.add(Leg::Yes, d("50"), d("20"), T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("20");
    st.capital.invested += d("20");
    resting(&mut st, "second", Leg::No, "0.55", "100", T0);
    st.rotation_draining.insert("c1".into(), T0);
    let mut report = empty_report();
    enforce_rotation_drain(&mut st, &c, T0 + 5, &mut report, Regime::Quiet);
    assert_eq!(st.orders[0].status, OrderStatus::CancelPending);
    assert_eq!(
        st.markets.get("c1").unwrap().yes_shares,
        d("50"),
        "position kept"
    );
    assert!(st.capital.identity_ok());
}

#[test]
fn r05_the_drain_set_survives_a_restart() {
    let mut st = EngineState::new(d("10000"));
    st.rotation_draining.insert("c1".into(), T0);
    let json = serde_json::to_value(&st).unwrap();
    let back: EngineState = serde_json::from_value(json).unwrap();
    assert_eq!(back.rotation_draining.get("c1"), Some(&T0));
    // An engine state saved before F3 loads with an empty drain set.
    let mut old = serde_json::to_value(&EngineState::new(d("10000"))).unwrap();
    old.as_object_mut().unwrap().remove("rotation_draining");
    let loaded: EngineState = serde_json::from_value(old).unwrap();
    assert!(loaded.rotation_draining.is_empty());
}
