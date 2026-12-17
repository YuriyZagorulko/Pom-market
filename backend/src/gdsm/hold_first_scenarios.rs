//! Hold-First Residual Management: strategy, order-management, risk and lifecycle tests,
//! plus deterministic offline replays shaped on the five worked examples of the research
//! (`te0n2-research/position-management/IMPLEMENTATION-SPECIFICATION.md`, examples 1-5).
//!
//! A child module of `engine`. Everything runs in memory through `step`: no database, no
//! network, no worker, no running strategy.
//!
//! The replays use the research's entry price, position size, path shape and resolution.
//! The intermediate daily prices are a scripted path through those points, not recorded
//! ticks; the assertions are on hold-first's invariants and on the final settled P&L.

use super::*;
use crate::gdsm::hold_first::{
    self, check_unpaired_limits, held_leg_buy_refusal, market_commitment, HoldFirstDecision,
    CANCEL_STALE_SECOND_LEG, REJECT_QUOTE_AVERAGE_DOWN, REJECT_QUOTE_HELD_LEG_ADD,
};

const T0: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn bk(bid: &str, ask: &str, tick: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d("5000"),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d("5000"),
        }],
        tick_size: d(tick),
    }
}

fn mk(cid: &str, now: i64, yes: Book, no: Book) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: "g1".into(),
        title: format!("Hold-first fixture {cid}"),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        yes,
        no,
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: d("0.01"),
        liquidity_usd: d("50000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: T0 + 60 * DAY,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
    }
}

/// YES held; the NO book is given directly.
fn snap_no(now: i64, no_bid: &str, no_ask: &str) -> MarketSnap {
    mk(
        "c1",
        now,
        bk("0.38", "0.40", "0.01"),
        bk(no_bid, no_ask, "0.01"),
    )
}

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c.capital_cost_bps = 0;
    c.merge_fee_per_share = zero();
    // This suite tests hold-first mechanics with fixed, wide caps; a test that needs a cap
    // sets it. Dynamic bankroll-based caps are tested in `exposure_limits_scenarios`.
    c.exposure_limits_pct = None;
    c.max_unpaired_per_market_usd = d("2000");
    c.max_event_group_unpaired_usd = d("3000");
    c.max_unpaired_total_usd = d("3000");
    c.shared_event_exposure_usd = None;
    // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered by
    // `late_print_scenarios.rs` (F1 2026-12-11).
    c.late_print_grace_secs = 0;
    c
}

fn sell(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
    Print {
        id: id.into(),
        leg,
        price: d(price),
        size: d(size),
        ts,
        aggressor: Aggressor::Sell,
    }
}

fn run(
    state: &mut EngineState,
    c: &GdsmConfig,
    mode: QuoteMode,
    now: i64,
    snaps: &[MarketSnap],
) -> StepReport {
    let report = step(
        state,
        StepInput {
            now,
            mode,
            sim: SimMode::Conservative,
            config: c,
            snaps,
        },
    );
    assert!(
        state.capital.identity_ok(),
        "capital identity broken at {now}"
    );
    report
}

fn hybrid(state: &mut EngineState, c: &GdsmConfig, now: i64, snap: MarketSnap) -> StepReport {
    run(state, c, QuoteMode::Hybrid, now, &[snap])
}

/// One-sided state: `shares` of `leg` bought for `cost`, first fill at `ts`.
fn held(cid: &str, leg: Leg, shares: &str, cost: &str, ts: i64) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new(cid, "g1", "Hold-first fixture");
    inv.add(leg, d(shares), d(cost), ts);
    inv.first_fill_ts = Some(ts);
    st.markets.insert(cid.into(), inv);
    st.capital.available -= d(cost);
    st.capital.invested += d(cost);
    st
}

fn reload(state: &EngineState) -> EngineState {
    let mut s: EngineState = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
    normalize_engine_after_load(&mut s);
    s
}

fn live_buys(st: &EngineState, cid: &str, leg: Leg) -> Vec<RestingOrder> {
    st.orders
        .iter()
        .filter(|o| o.condition_id == cid && o.leg == leg && o.side == OrderSide::Buy && o.live())
        .cloned()
        .collect()
}

fn resting_buys(st: &EngineState, cid: &str, leg: Leg) -> Vec<RestingOrder> {
    live_buys(st, cid, leg)
        .into_iter()
        .filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::Partial))
        .collect()
}

fn sells(st: &EngineState) -> usize {
    st.orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell)
        .count()
}

fn record(st: &EngineState, cid: &str) -> hold_first::HoldFirstRecord {
    st.hold_first.records.get(cid).cloned().unwrap_or_else(|| {
        panic!(
            "no hold-first record for {cid}: {:?}",
            st.hold_first.records
        )
    })
}

// =====================================================================================
// Strategy: pair economics (C)
// =====================================================================================

#[test]
fn c1_ceiling_and_edge_are_independent_and_the_cap_is_not_097() {
    let c = cfg();
    assert_eq!(c.max_pair_cost, d("0.98"));
    assert_eq!(c.min_net_edge, d("0.01"));
    // 0.98 - avg, not 0.97 - avg.
    assert_eq!(max_second_leg_price(&c, d("0.48")), Some(d("0.50")));
    assert_ne!(max_second_leg_price(&c, d("0.48")), Some(d("0.49")));
    assert_eq!(max_second_leg_price(&c, d("0.476")), Some(d("0.504")));
    // Every all-in pair from 0.976 to 0.980 passes; 0.981 fails on the ceiling.
    for milli in 976..=980 {
        let all_in = Decimal::new(milli, 3);
        assert!(
            pair_ok(&c, d("0.48"), all_in - d("0.48")),
            "{all_in} must pass"
        );
    }
    assert!(!pair_ok(&c, d("0.48"), d("0.501")), "0.981 must fail");
    // A pair at the cap passes `pair_ok` for every average on a 0.001 grid.
    for milli in 10..=970 {
        let avg = Decimal::new(milli, 3);
        let cap = max_second_leg_price(&c, avg).unwrap();
        assert!(pair_ok(&c, avg, cap), "avg {avg} cap {cap}");
        assert!(!pair_ok(&c, avg, cap + d("0.001")), "avg {avg} cap+tick");
    }
}

#[test]
fn c2_a_larger_edge_binds_on_its_own_and_fees_only_tighten() {
    let mut c = cfg();
    c.min_net_edge = d("0.03");
    // 1 - 0.03 = 0.97 < 0.98: now the edge binds.
    assert_eq!(max_second_leg_price(&c, d("0.48")), Some(d("0.49")));
    let mut f = cfg();
    f.fee_bps = 100;
    let cap = max_second_leg_price(&f, d("0.48")).unwrap();
    assert!(cap < d("0.50"));
    assert!(pair_ok(&f, d("0.48"), cap));
    // No room at all.
    assert_eq!(max_second_leg_price(&cfg(), d("0.98")), None);
}

// =====================================================================================
// Strategy: second leg at the touch (A, B)
// =====================================================================================

#[test]
fn b1_second_leg_rests_at_the_unshaded_touch_inside_the_cap() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    // cap = 0.98 - 0.40 = 0.58; NO touch 0.55.
    let r = hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    let no = resting_buys(&st, "c1", Leg::No);
    assert_eq!(no.len(), 1, "{:?}", r.notes);
    assert_eq!(
        no[0].limit,
        d("0.55"),
        "joins the touch, never shaded below it"
    );
    assert_eq!(no[0].leg_role, OrderLegRole::SecondLeg);
    assert!(no[0].post_only);
    assert!(
        no[0].original_shares <= d("100"),
        "never more than the unpaired size"
    );
    assert!(
        resting_buys(&st, "c1", Leg::Yes).is_empty(),
        "no add to the held leg"
    );
    let rec = record(&st, "c1");
    assert_eq!(rec.decision, HoldFirstDecision::PlaceSecondLeg);
    assert_eq!(rec.second_leg_cap, Some(d("0.58")));
    assert_eq!(rec.entry_price, Some(d("0.40")));
    assert_eq!(rec.held_leg, Some(Leg::Yes));
    assert_eq!(rec.missing_leg, Some(Leg::No));
    assert_eq!(rec.pair_cost_at_bid, Some(d("0.95")));
    assert!(rec.order_action.starts_with("placed "));
    assert_eq!(
        rec.risk_limits,
        "market<=2000 event<=3000 owner_event<=3000 total<=3000"
    );
}

#[test]
fn b2_touch_above_the_cap_holds_with_no_bid() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    let snap = snap_no(T0 + 10, "0.60", "0.62");
    let detail = hold_first::second_leg_touch_bid_detail(&c, &snap, Leg::No, d("0.40"));
    assert_eq!(
        detail.as_ref().unwrap_err().block,
        hold_first::SecondLegBidBlock::TouchAboveCap
    );
    let report = hybrid(&mut st, &c, T0 + 10, snap);
    assert!(
        report
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_SECOND_LEG_ABOVE_CAP"),
        "the intentional HOLD is reported as above-cap, not an invalid post-only price"
    );
    assert!(
        live_buys(&st, "c1", Leg::No).is_empty(),
        "no bid resting at the cap below the touch"
    );
    assert_eq!(sells(&st), 0);
    let rec = record(&st, "c1");
    assert_eq!(rec.decision, HoldFirstDecision::Hold);
    assert!(rec.reason.contains("above the cap"), "{}", rec.reason);
}

#[test]
fn b3_touch_exactly_at_the_cap_is_allowed() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.58", "0.60"));
    let no = resting_buys(&st, "c1", Leg::No);
    assert_eq!(no.len(), 1);
    assert_eq!(no[0].limit, d("0.58"));
    assert!(
        pair_ok(&c, d("0.40"), no[0].limit),
        "0.98 all-in, edge 0.02"
    );
}

// =====================================================================================
// Order management: stale bids, idempotency, partial fills (B, 6)
// =====================================================================================

fn placed_at_055() -> (GdsmConfig, EngineState, String) {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    let id = resting_buys(&st, "c1", Leg::No)[0].id.clone();
    (c, st, id)
}

fn order<'a>(st: &'a EngineState, id: &str) -> &'a RestingOrder {
    st.orders.iter().find(|o| o.id == id).unwrap()
}

#[test]
fn o1_a_falling_touch_cancels_the_stale_bid_at_once_then_rejoins() {
    let (c, mut st, id) = placed_at_055();
    // Five seconds later the NO touch is three ticks lower. Smart min-age (120 s) and
    // confirm (45 s) would hold an ordinary replace; the safety cancel does not wait.
    let r = hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.52", "0.54"));
    assert_eq!(order(&st, &id).status, OrderStatus::CancelPending);
    assert!(r.cancelled.contains(&id));
    let meta = st.cancel_meta.get(&id).unwrap();
    assert_eq!(meta.class, "stale");
    assert!(
        meta.reason.starts_with(CANCEL_STALE_SECOND_LEG),
        "{}",
        meta.reason
    );
    assert_eq!(st.hold_first.stats.stale_second_leg_cancels, 1);
    assert_eq!(
        record(&st, "c1").decision,
        HoldFirstDecision::CancelStaleSecondLeg
    );
    // Idempotent: the next step before the cancel is effective schedules nothing new.
    let r2 = hybrid(&mut st, &c, T0 + 16, snap_no(T0 + 16, "0.52", "0.54"));
    assert!(!r2.cancelled.contains(&id));
    assert_eq!(st.hold_first.stats.stale_second_leg_cancels, 1);
    assert!(
        resting_buys(&st, "c1", Leg::No).is_empty(),
        "cancel first, then place"
    );
    // After the cancel delay: a new bid at the new touch.
    hybrid(&mut st, &c, T0 + 20, snap_no(T0 + 20, "0.52", "0.54"));
    assert_eq!(order(&st, &id).status, OrderStatus::Cancelled);
    let no = resting_buys(&st, "c1", Leg::No);
    assert_eq!(no.len(), 1);
    assert_eq!(no[0].limit, d("0.52"));
    assert!(st.capital.identity_ok());
}

#[test]
fn o2_a_one_tick_move_does_not_churn() {
    let (c, mut st, id) = placed_at_055();
    for k in 1..=20 {
        let now = T0 + 10 + k * 30;
        let bid = if k % 2 == 0 { "0.54" } else { "0.55" };
        let r = hybrid(&mut st, &c, now, snap_no(now, bid, "0.57"));
        assert!(r.cancelled.is_empty(), "step {k}: {:?}", r.notes);
    }
    assert!(order(&st, &id).live());
    assert_eq!(st.hold_first.stats.stale_second_leg_cancels, 0);
    assert_eq!(st.stats.orders_placed, 1);
}

#[test]
fn o3_a_touch_that_rises_above_the_cap_withdraws_the_bid_left_behind() {
    let (c, mut st, id) = placed_at_055();
    // NO touch jumps to 0.62 (cap 0.58): our 0.55 bid is 7 ticks behind and can only fill
    // if NO falls back through it.
    hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.62", "0.64"));
    assert_eq!(order(&st, &id).status, OrderStatus::CancelPending);
    assert!(st.cancel_meta[&id]
        .reason
        .contains("rose above the second-leg cap"));
    // While the touch stays above the cap nothing new is placed.
    hybrid(&mut st, &c, T0 + 20, snap_no(T0 + 20, "0.62", "0.64"));
    assert!(live_buys(&st, "c1", Leg::No).is_empty());
    assert_eq!(record(&st, "c1").decision, HoldFirstDecision::Hold);
}

#[test]
fn o4_a_touch_that_rises_inside_the_cap_is_not_a_stale_cancel() {
    let (c, mut st, id) = placed_at_055();
    let r = hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.57", "0.59"));
    assert!(!r.cancelled.contains(&id) || st.cancel_meta[&id].class != "stale");
    assert_eq!(st.hold_first.stats.stale_second_leg_cancels, 0);
}

#[test]
fn o5_a_print_inside_the_cancel_delay_still_fills_and_merges() {
    let (c, mut st, id) = placed_at_055();
    hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.52", "0.54"));
    let effective = order(&st, &id).cancel_effective_ts.unwrap();
    assert_eq!(effective, T0 + 15 + c.cancel_delay_secs);
    let mut f = snap_no(T0 + 16, "0.52", "0.54");
    f.trades = vec![sell("p1", Leg::No, "0.51", "500", T0 + 16)];
    let r = hybrid(&mut st, &c, T0 + 16, f);
    let fill = r
        .new_fills
        .iter()
        .find(|x| x.order_id == id)
        .expect("fill inside the delay");
    assert_eq!(
        fill.price,
        d("0.55"),
        "a maker fill trades at its own limit"
    );
    assert_eq!(r.new_merges.len(), 1);
    let m = &r.new_merges[0];
    assert!((m.yes_cost + m.no_cost) / m.shares <= d("0.98"));
    assert_eq!(st.hold_first.stats.second_leg_fill_events, 1);
}

#[test]
fn o6_a_partial_fill_counts_only_what_filled() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    let id = resting_buys(&st, "c1", Leg::No)[0].id.clone();
    let mut f = snap_no(T0 + 20, "0.55", "0.57");
    f.trades = vec![sell("p1", Leg::No, "0.54", "30", T0 + 20)];
    hybrid(&mut st, &c, T0 + 20, f);
    let o = order(&st, &id);
    assert_eq!(o.filled_shares, d("30"));
    assert_eq!(o.status, OrderStatus::Partial);
    // 30 matched and merged, 70 YES still held; the unfilled remainder is not inventory.
    let inv = &st.markets["c1"];
    assert_eq!(inv.yes_shares, d("70"));
    assert_eq!(inv.no_shares, zero());
    assert_eq!(st.merges.len(), 1);
    assert_eq!(st.merges[0].shares, d("30"));
    // Commitment counts only the held 70 YES; the second-leg reserve reduces exposure.
    assert_eq!(market_commitment(&st, "c1", None), d("28.00"));
}

#[test]
fn o7_a_queued_replace_is_repriced_to_the_touch_in_hand() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    st.pending_replaces.push(PendingReplace {
        condition_id: "c1".into(),
        leg: Leg::No,
        limit: d("0.57"),
        queued_ts: T0,
        target_shares: Some(d("50")),
        replaces_order_id: None,
    });
    // The book moved down since the replace was queued: 0.57 would be above the touch.
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.53", "0.55"));
    let no = resting_buys(&st, "c1", Leg::No);
    assert_eq!(no.len(), 1);
    assert_eq!(no[0].limit, d("0.53"));
}

// =====================================================================================
// Strategy: no averaging down (D), no exits (A, E), tail release off (F)
// =====================================================================================

#[test]
fn d1_the_held_leg_is_never_bought_again_but_the_missing_leg_is() {
    let c = cfg();
    let st = held("c1", Leg::Yes, "100", "50", T0);
    let inv = st.markets.get("c1");
    let below = held_leg_buy_refusal(&c, inv, Leg::Yes, d("0.30")).unwrap();
    assert_eq!(below.0, REJECT_QUOTE_AVERAGE_DOWN);
    let above = held_leg_buy_refusal(&c, inv, Leg::Yes, d("0.55")).unwrap();
    assert_eq!(above.0, REJECT_QUOTE_HELD_LEG_ADD);
    assert!(
        held_leg_buy_refusal(&c, inv, Leg::No, d("0.40")).is_none(),
        "second leg allowed"
    );
    let mut legacy = c.clone();
    legacy.hold_first = false;
    assert!(held_leg_buy_refusal(&legacy, inv, Leg::Yes, d("0.30")).is_none());
}

#[test]
fn d2_a_replace_that_would_average_down_is_dropped() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "10", "4", T0);
    st.pending_replaces.push(PendingReplace {
        condition_id: "c1".into(),
        leg: Leg::Yes,
        limit: d("0.39"),
        queued_ts: T0,
        target_shares: Some(d("30")),
        replaces_order_id: None,
    });
    let f = mk(
        "c1",
        T0 + 10,
        bk("0.39", "0.42", "0.01"),
        bk("0.70", "0.72", "0.01"),
    );
    hybrid(&mut st, &c, T0 + 10, f);
    assert!(live_buys(&st, "c1", Leg::Yes).is_empty());
    assert!(st.pending_replaces.is_empty());
    assert_eq!(st.hold_first.stats.average_down_refusals, 1);
}

#[test]
fn d3_asymmetric_and_sequential_never_bid_a_collapsing_held_leg() {
    for mode in [
        QuoteMode::Asymmetric,
        QuoteMode::Sequential,
        QuoteMode::Simultaneous,
        QuoteMode::Hybrid,
    ] {
        let c = cfg();
        let mut st = held("c1", Leg::Yes, "100", "50", T0);
        for k in 0..10 {
            let now = T0 + k * DAY;
            let y = Decimal::new(45 - 4 * k, 2);
            let f = mk(
                "c1",
                now,
                bk(&y.to_string(), &(y + d("0.02")).to_string(), "0.01"),
                bk(
                    &(one() - y - d("0.02")).to_string(),
                    &(one() - y).to_string(),
                    "0.01",
                ),
            );
            run(&mut st, &c, mode, now, &[f]);
            assert!(
                live_buys(&st, "c1", Leg::Yes).is_empty(),
                "{mode:?} day {k}"
            );
        }
        assert_eq!(st.markets["c1"].yes_shares, d("100"));
        assert_eq!(sells(&st), 0);
    }
}

#[test]
fn a1_no_loss_trailing_or_time_exit_and_no_residual_review() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "50", T0);
    // YES collapses to 0.03; NO at 0.95 is far above the 0.48 cap. Days 0 .. 59, crossing
    // the 48 h legacy timeout, the 14-day review and the 30-day window.
    for day in [0, 1, 2, 3, 7, 14, 15, 29, 30, 31, 45, 59] {
        let now = T0 + day * DAY + 1;
        let f = mk(
            "c1",
            now,
            bk("0.03", "0.05", "0.01"),
            bk("0.95", "0.97", "0.01"),
        );
        let r = hybrid(&mut st, &c, now, f);
        assert_eq!(sells(&st), 0, "day {day}: {:?}", r.notes);
        let phase = st.markets["c1"].phase;
        assert!(
            !matches!(
                phase,
                InventoryPhase::ResidualReview
                    | InventoryPhase::ManualResidual
                    | InventoryPhase::UnwindRequired
                    | InventoryPhase::UnwindInProgress
            ),
            "day {day}: {phase:?}"
        );
        assert_eq!(st.markets["c1"].yes_shares, d("100"));
        assert_eq!(record(&st, "c1").decision, HoldFirstDecision::Hold);
    }
    // 14 days only raises the review flag.
    assert!(st.markets["c1"].capital_review);
}

#[test]
fn a2_after_thirty_days_the_second_leg_is_still_sought() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    let now = T0 + 31 * DAY;
    hybrid(&mut st, &c, now, snap_no(now, "0.55", "0.57"));
    assert_eq!(resting_buys(&st, "c1", Leg::No).len(), 1);
    assert_ne!(st.markets["c1"].phase, InventoryPhase::ResidualReview);
}

#[test]
fn f1_tail_release_is_disabled() {
    let c = cfg();
    let st = held("c1", Leg::Yes, "100", "50", T0);
    let f = mk(
        "c1",
        T0,
        bk("0.01", "0.02", "0.01"),
        bk("0.97", "0.98", "0.01"),
    );
    assert!(hold_first::tail_release_decision(&c, &st.markets["c1"], &f, T0 + 80 * DAY).is_none());
}

// =====================================================================================
// adaptive_unpaired and residual policies cannot override hold-first (G)
// =====================================================================================

#[test]
fn g1_validation_refuses_adaptive_with_hold_first() {
    let mut c = cfg();
    assert!(hold_first::validate(&c).is_ok());
    c.adaptive_unpaired = true;
    assert!(hold_first::validate(&c).is_err());
    assert!(
        !hold_first::adaptive_selling_enabled(&c),
        "even an unvalidated config never sells"
    );
    let mut t = cfg();
    t.stale_bid_cancel_ticks = zero();
    assert!(hold_first::validate(&t).is_err());
    t.stale_bid_cancel_ticks = d("51");
    assert!(hold_first::validate(&t).is_err());
    t.stale_bid_cancel_ticks = d("50");
    assert!(hold_first::validate(&t).is_ok());
}

#[test]
fn g2_unwind_and_manual_policies_are_neutralised() {
    let mut c = cfg();
    c.residual_policy = super::super::residual::ResidualPolicy::ControlledUnwind;
    c.unwind_enabled = true;
    c.unwind_max_loss_usd = d("50");
    assert_eq!(
        super::super::residual::effective_policy(&c),
        super::super::residual::ResidualPolicy::WaitForSecondLeg
    );
    c.adaptive_unpaired = true; // as if a stored row bypassed validation
    let mut st = held("c1", Leg::Yes, "100", "50", T0);
    for day in 0..6 {
        let now = T0 + day * DAY + 1;
        // A profitable bid that adaptive mode would sell into.
        let f = mk(
            "c1",
            now,
            bk("0.80", "0.82", "0.01"),
            bk("0.17", "0.19", "0.01"),
        );
        hybrid(&mut st, &c, now, f);
    }
    assert_eq!(sells(&st), 0);
    assert_eq!(st.markets["c1"].yes_shares, d("100"));
}

#[test]
fn g3_legacy_phases_and_exit_asks_are_released_but_operator_orders_are_not() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "50", T0);
    st.markets.get_mut("c1").unwrap().phase = InventoryPhase::ManualResidual;
    let ask = |id: &str, role: OrderLegRole| RestingOrder {
        id: id.into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Sell,
        limit: d("0.60"),
        original_shares: d("10"),
        status: OrderStatus::Open,
        placed_ts: T0,
        post_only: true,
        leg_role: role,
        ..Default::default()
    };
    st.orders.push(ask("s-unwind", OrderLegRole::Unwind));
    st.orders.push(ask("s-review", OrderLegRole::ResidualExit));
    st.orders.push(ask("s-manual", OrderLegRole::ManualSell));
    st.orders.push(ask("s-liq", OrderLegRole::Liquidation));
    let f = mk(
        "c1",
        T0 + 10,
        bk("0.50", "0.52", "0.01"),
        bk("0.60", "0.62", "0.01"),
    );
    hybrid(&mut st, &c, T0 + 10, f);
    assert!(matches!(
        st.markets["c1"].phase,
        InventoryPhase::SecondLegCompletion | InventoryPhase::SecondLegPending
    ));
    assert_eq!(order(&st, "s-unwind").status, OrderStatus::CancelPending);
    assert_eq!(order(&st, "s-review").status, OrderStatus::CancelPending);
    assert_eq!(
        order(&st, "s-manual").status,
        OrderStatus::Open,
        "operator sale untouched: {:?} {:?}",
        st.cancel_meta.get("s-manual"),
        order(&st, "s-manual").cancellation_reason
    );
    assert_eq!(
        order(&st, "s-liq").status,
        OrderStatus::Open,
        "HARD CLOSE untouched"
    );
    assert_eq!(st.hold_first.stats.exit_asks_cancelled, 2);
}

// =====================================================================================
// Risk: exposure accounting (section 4)
// =====================================================================================

#[test]
fn r1_a_completing_second_leg_is_never_blocked_by_unpaired_caps() {
    let mut c = cfg();
    c.max_unpaired_per_market_usd = d("10");
    c.max_unpaired_total_usd = d("10");
    c.max_event_group_unpaired_usd = d("10");
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    assert_eq!(
        resting_buys(&st, "c1", Leg::No).len(),
        1,
        "completion reduces exposure"
    );
    // The legacy check counted the completing bid as more unpaired exposure and trapped
    // the residual.
    let mut legacy = c.clone();
    legacy.hold_first = false;
    let mut lst = held("c1", Leg::Yes, "100", "40", T0);
    let r = hybrid(&mut lst, &legacy, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    assert!(resting_buys(&lst, "c1", Leg::No).is_empty());
    assert!(r
        .audits
        .iter()
        .any(|a| a.action.starts_with("REJECT_QUOTE_UNPAIRED")));
}

#[test]
fn r2_first_legs_are_capped_per_event_and_the_block_is_recorded() {
    let mut c = cfg();
    c.max_event_group_unpaired_usd = d("30");
    c.min_clip_usd = d("20");
    c.max_clip_usd = d("20");
    let mut st = EngineState::new(d("10000"));
    let a = mk(
        "c1",
        T0,
        bk("0.40", "0.42", "0.01"),
        bk("0.55", "0.57", "0.01"),
    );
    let b = mk(
        "c2",
        T0,
        bk("0.40", "0.42", "0.01"),
        bk("0.55", "0.57", "0.01"),
    );
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0, &[a, b]);
    let markets: std::collections::BTreeSet<_> = st
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.condition_id.clone())
        .collect();
    assert_eq!(markets.len(), 1, "{:?}", r.notes);
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_EVENT_GROUP"));
    let blocked = if markets.contains("c1") { "c2" } else { "c1" };
    let rec = record(&st, blocked);
    assert_eq!(rec.decision, HoldFirstDecision::RiskLimitBlocked);
    assert!(rec.reason.contains("REJECT_QUOTE_EVENT_GROUP"));
    assert_eq!(st.hold_first.stats.risk_limit_blocks, 1);
}

#[test]
fn r3_commitments_are_not_double_counted() {
    let mut st = EngineState::new(d("10000"));
    st.markets
        .insert("c1".into(), Inventory::new("c1", "g1", "t"));
    let bid = |id: &str, leg: Leg, reserve: &str, shares: &str, role: OrderLegRole| RestingOrder {
        id: id.into(),
        condition_id: "c1".into(),
        leg,
        side: OrderSide::Buy,
        limit: d("0.40"),
        original_shares: d(shares),
        reserved_usd: d(reserve),
        status: OrderStatus::Open,
        leg_role: role,
        ..Default::default()
    };
    // Paired entry: two first-leg bids cannot both end unpaired.
    st.orders
        .push(bid("y", Leg::Yes, "20", "50", OrderLegRole::FirstLeg));
    st.orders
        .push(bid("n", Leg::No, "20", "50", OrderLegRole::FirstLeg));
    assert_eq!(market_commitment(&st, "c1", None), d("20"));
    // Held YES 100 @ 0.40 with a completing NO bid: only the held cost counts.
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    st.orders
        .push(bid("n2", Leg::No, "40", "100", OrderLegRole::SecondLeg));
    assert_eq!(market_commitment(&st, "c1", None), d("40"));
    // A second leg bigger than the deficit: the excess 50 shares count (20 of 60 reserve).
    st.orders.clear();
    st.orders
        .push(bid("n3", Leg::No, "60", "150", OrderLegRole::SecondLeg));
    assert_eq!(market_commitment(&st, "c1", None), d("40"));
    let no_side = d("20");
    assert!(market_commitment(&st, "c1", Some((Leg::No, zero()))) >= no_side);
    // Prospective first-leg reserve on the held side adds.
    assert_eq!(
        market_commitment(&st, "c1", Some((Leg::Yes, d("10")))),
        d("50")
    );
}

#[test]
fn r4_paper_10k_uses_the_approved_dynamic_limits() {
    let c = paper_10k();
    assert!(c.hold_first);
    assert_eq!(c.stale_bid_cancel_ticks, d("2"));
    // Owner-approved 2026-12-10: 5 % / 5 % / 5 % / 21 % of the configured bankroll.
    let p = c
        .exposure_limits_pct
        .clone()
        .expect("dynamic limits on by default");
    assert_eq!(
        p,
        super::super::exposure_limits::ExposureLimitPercentages::standard()
    );
    assert_eq!(c.max_unpaired_per_market_usd, d("500"));
    assert_eq!(c.max_event_group_unpaired_usd, d("500"));
    assert_eq!(c.max_unpaired_total_usd, d("2100"));
    assert_eq!(c.shared_event_exposure_usd, Some(d("500")));
    // Fixed caps are enforced the same way when set.
    let mut p = cfg();
    p.max_unpaired_per_market_usd = d("500");
    p.max_event_group_unpaired_usd = d("500");
    p.max_unpaired_total_usd = d("2100");
    let st = held("c1", Leg::Yes, "1000", "490", T0);
    let s = mk(
        "c1",
        T0,
        bk("0.40", "0.42", "0.01"),
        bk("0.55", "0.57", "0.01"),
    );
    let refused = check_unpaired_limits(&st, &p, &s, Leg::Yes, d("50"), d("20")).unwrap_err();
    assert_eq!(refused.code, "REJECT_QUOTE_UNPAIRED_MARKET");
    assert_eq!(refused.limit, d("500"));
    // A completing NO bid passes the same limits.
    assert!(check_unpaired_limits(&st, &p, &s, Leg::No, d("100"), d("55")).is_ok());
}

#[test]
fn r5_stored_configs_without_the_field_stay_off() {
    let mut v = serde_json::to_value(paper_10k()).unwrap();
    let o = v.as_object_mut().unwrap();
    o.remove("hold_first");
    o.remove("stale_bid_cancel_ticks");
    let c: GdsmConfig = serde_json::from_value(v).unwrap();
    assert!(!c.hold_first);
    assert_eq!(c.stale_bid_cancel_ticks, d("2"));
}

// =====================================================================================
// Lifecycle: restart, duplicate logs, completion, metrics (5, 7, 8)
// =====================================================================================

#[test]
fn l1_identical_steps_and_a_restart_do_not_repeat_decisions_or_orders() {
    let (c, mut st, _) = placed_at_055();
    let log_after_place = st.hold_first.log.len();
    for k in 1..=10 {
        let now = T0 + 10 + k * 20;
        hybrid(&mut st, &c, now, snap_no(now, "0.55", "0.57"));
    }
    // PLACE -> SEEK, once.
    assert_eq!(st.hold_first.log.len(), log_after_place + 1);
    assert_eq!(record(&st, "c1").decision, HoldFirstDecision::SeekSecondLeg);
    let mut back = reload(&st);
    assert_eq!(back.hold_first, st.hold_first);
    let orders_before = back.orders.len();
    let r = hybrid(&mut back, &c, T0 + 300, snap_no(T0 + 300, "0.55", "0.57"));
    assert!(r.placed.is_empty());
    assert_eq!(back.orders.len(), orders_before);
    assert_eq!(back.hold_first.log.len(), st.hold_first.log.len());
}

#[test]
fn l1b_an_event_step_for_another_market_writes_nothing_for_this_one() {
    // The event runtime steps one market at a time. A held position on a market outside
    // the batch has no book in that step: it keeps its record and logs nothing.
    let (c, mut st, _) = placed_at_055();
    hybrid(&mut st, &c, T0 + 30, snap_no(T0 + 30, "0.55", "0.57"));
    let record_before = record(&st, "c1");
    let log_before = st.hold_first.log.clone();
    let counts_before = st.hold_first.stats.decision_counts.clone();
    let residual_before = st.residual_log.len();
    for k in 1..=50 {
        let now = T0 + 30 + k * 2;
        let mut other = mk("c2", now, bk("0.38", "0.40", "0.01"), bk("0.55", "0.57", "0.01"));
        other.event_group = "g2".into();
        let report = step_market_events(
            &mut st,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &c,
                snaps: &[other],
            },
            AccountControl::Run,
            &std::collections::BTreeMap::from([("c2".into(), now)]),
            false,
        );
        assert!(report.notes.iter().all(|note| !note.starts_with("c1 hold-first")));
        assert!(st.capital.identity_ok());
    }
    assert_eq!(record(&st, "c1"), record_before);
    assert_eq!(st.hold_first.log, log_before);
    assert_eq!(st.hold_first.stats.decision_counts, counts_before);
    assert!(st.residual_log.len() <= residual_before + 2, "one entry per change of decision");
    // The bid on the held market is untouched.
    assert_eq!(resting_buys(&st, "c1", Leg::No).len(), 1);

    // Its own next observation is evaluated as usual.
    let now = T0 + 200;
    step_market_events(
        &mut st,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &c,
            snaps: &[snap_no(now, "0.55", "0.57")],
        },
        AccountControl::Run,
        &std::collections::BTreeMap::from([("c1".into(), now)]),
        false,
    );
    assert_eq!(record(&st, "c1").ts, now);
}

#[test]
fn l1c_repeated_residual_evaluations_are_logged_once_and_the_latest_is_kept() {
    let (c, mut st, _) = placed_at_055();
    for k in 1..=200 {
        let now = T0 + 10 + k * 5;
        hybrid(&mut st, &c, now, snap_no(now, "0.55", "0.57"));
    }
    let entries = st.residual_log.iter().filter(|e| e.condition_id == "c1").count();
    assert!(entries <= 3, "{entries} residual entries for an unchanged decision");
    // The same decision again: the latest evaluation replaces the stored one, the log
    // does not grow. A different decision is logged.
    let mut next = st.markets["c1"].last_residual.clone().expect("latest evaluation kept");
    let before = st.residual_log.len();
    next.ts += 1_000;
    crate::gdsm::residual::record_evaluation(&mut st, next.clone());
    assert_eq!(st.residual_log.len(), before);
    assert_eq!(st.markets["c1"].last_residual.as_ref().unwrap().ts, next.ts);
    next.ts += 1;
    next.rejection_reason = "a different reason".into();
    crate::gdsm::residual::record_evaluation(&mut st, next.clone());
    assert_eq!(st.residual_log.len(), before + 1);
    assert_eq!(st.residual_log.last().unwrap().ts, next.ts);
}

#[test]
fn l2_an_older_engine_state_without_hold_first_loads() {
    let (_, st, _) = placed_at_055();
    let mut v = serde_json::to_value(&st).unwrap();
    v.as_object_mut().unwrap().remove("hold_first");
    let back: EngineState = serde_json::from_value(v).unwrap();
    assert!(back.hold_first.records.is_empty());
    assert_eq!(back.hold_first.stats, Default::default());
}

#[test]
fn l3_completion_is_recorded_once_and_metrics_follow() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "50", "20", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    let id = resting_buys(&st, "c1", Leg::No)[0].id.clone();
    assert_eq!(order(&st, &id).original_shares, d("50"));
    let mut f = snap_no(T0 + 3_610, "0.55", "0.57");
    f.trades = vec![sell("p1", Leg::No, "0.54", "50", T0 + 3_610)];
    let r = hybrid(&mut st, &c, T0 + 3_610, f);
    assert_eq!(r.new_merges.len(), 1);
    assert_eq!(record(&st, "c1").decision, HoldFirstDecision::PairCompleted);
    let m = hold_first::compute_metrics(&st, T0 + 3_610);
    assert_eq!(m.unpaired_positions, 0);
    assert_eq!(m.unpaired_capital_usd, zero());
    assert_eq!(m.unpaired_episodes, 1);
    assert_eq!(m.completed_episodes, 1);
    assert_eq!(m.completion_rate, Some(Decimal::ONE));
    assert_eq!(m.median_completion_secs, Some(3_610));
    assert_eq!(m.avg_pair_cost, Some(d("0.95")));
    assert_eq!(m.pair_cost_buckets.get("0.95-0.97"), Some(&1));
    assert_eq!(m.second_leg_placements, 1);
    assert_eq!(m.second_leg_fill_events, 1);
    assert_eq!(m.fills_per_placement, Some(Decimal::ONE));
    // The next step drops the finished record without another log line.
    let log = st.hold_first.log.len();
    hybrid(&mut st, &c, T0 + 3_620, snap_no(T0 + 3_620, "0.55", "0.57"));
    assert!(!st.hold_first.records.contains_key("c1"));
    assert_eq!(st.hold_first.log.len(), log);
    assert_eq!(
        hold_first::compute_metrics(&st, T0 + 3_620).completed_episodes,
        1
    );
}

#[test]
fn l4_metrics_split_capital_by_market_and_event() {
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    let mut inv = Inventory::new("c2", "g2", "t2");
    inv.add(Leg::No, d("50"), d("30"), T0 + 100);
    inv.first_fill_ts = Some(T0 + 100);
    st.markets.insert("c2".into(), inv);
    let m = hold_first::compute_metrics(&st, T0 + 1_000);
    assert_eq!(m.unpaired_positions, 2);
    assert_eq!(m.unpaired_capital_usd, d("70"));
    assert_eq!(m.capital_by_market["c1"], d("40"));
    assert_eq!(m.capital_by_event["g2"], d("30"));
    assert_eq!(m.avg_unpaired_age_secs, Some(950));
    assert_eq!(m.median_unpaired_age_secs, Some(950));
}

#[test]
fn l5_disabled_hold_first_writes_no_records() {
    let mut c = cfg();
    c.hold_first = false;
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    assert!(st.hold_first.records.is_empty());
    assert!(st.hold_first.log.is_empty());
}

// =====================================================================================
// Deterministic replays of the research examples
// =====================================================================================

/// Daily path for a held YES leg. Books are `y / y + spread` and `1 - y - spread / 1 - y`
/// on `tick`. Asserts the hold-first invariants on every step and returns the state.
fn replay(
    shares: &str,
    cost: &str,
    path: &[&str],
    tick: &str,
    spread: &str,
) -> (EngineState, Vec<Decimal>) {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, shares, cost, T0 - DAY);
    let avg = st.markets["c1"].avg(Leg::Yes);
    let cap = max_second_leg_price(&c, avg);
    let mut second_leg_limits = Vec::new();
    let spread = d(spread);
    let t = d(tick);
    for (i, y) in path.iter().enumerate() {
        let now = T0 + i as i64 * DAY;
        let y = d(y);
        let no_bid = one() - y - spread;
        let f = mk(
            "c1",
            now,
            bk(&y.to_string(), &(y + spread).to_string(), tick),
            bk(&no_bid.to_string(), &(one() - y).to_string(), tick),
        );
        let r = hybrid(&mut st, &c, now, f);
        // A. never a sale; D. never a buy on the held leg.
        assert_eq!(sells(&st), 0, "day {i}");
        assert!(
            live_buys(&st, "c1", Leg::Yes).is_empty(),
            "day {i}: add to the held leg"
        );
        assert_eq!(
            st.markets["c1"].yes_shares + st.merges.iter().map(|m| m.shares).sum::<Decimal>(),
            d(shares)
        );
        // B. every new second-leg bid is at the touch and inside the cap.
        for id in &r.placed {
            let o = order(&st, id);
            assert_eq!(o.leg, Leg::No);
            assert_eq!(o.limit, no_bid, "day {i}: not at the touch");
            assert!(
                cap.is_some_and(|cap| o.limit <= cap),
                "day {i}: above the cap"
            );
            second_leg_limits.push(o.limit);
        }
        // B. no resting bid two or more ticks off the touch on the wrong side.
        for o in resting_buys(&st, "c1", Leg::No) {
            assert!(
                o.limit - no_bid < d("2") * t,
                "day {i}: stale bid {} vs touch {no_bid}",
                o.limit
            );
        }
    }
    (st, second_leg_limits)
}

fn settle_pnl(st: &mut EngineState, winner: Leg, now: i64) -> Decimal {
    let realized_before = st.capital.realized;
    settle(st, "c1", winner, now).unwrap();
    st.capital.realized - realized_before
}

#[test]
fn x1_spain_world_cup_holds_through_the_rise_and_wins() {
    // Example 1: YES @ 0.135, $175, price rose, Spain won. Research hold: +$1,125.
    // 175 / 0.135 = 1296.3; 1296 shares for $174.96.
    let path = [
        "0.135", "0.130", "0.150", "0.200", "0.350", "0.600", "0.850", "0.970",
    ];
    let (mut st, limits) = replay("1296", "174.96", &path, "0.001", "0.010");
    // From day 2 the NO touch is inside the 0.845 cap and is joined, then left behind as
    // NO keeps falling; each time the stale bid is withdrawn and the new touch joined.
    assert!(!limits.is_empty());
    assert!(st.hold_first.stats.stale_second_leg_cancels >= 1);
    assert!(st.merges.is_empty(), "no prints: the position is held");
    let pnl = settle_pnl(&mut st, Leg::Yes, T0 + 10 * DAY);
    assert_eq!(pnl, d("1121.04"));
}

#[test]
fn x2_government_shutdown_holds_the_drawdown_and_never_adds() {
    // Example 2: YES @ 0.752, $1,316, fell to 0.425 (-43%), recovered and won.
    // Research hold: +$434; a stop sold at 0.425 for -$572; an add was lucky.
    let path = [
        "0.752", "0.700", "0.600", "0.500", "0.425", "0.500", "0.700", "0.900", "0.980",
    ];
    let (mut st, _) = replay("1750", "1316", &path, "0.001", "0.010");
    assert_eq!(
        st.hold_first.stats.average_down_refusals + st.hold_first.stats.held_leg_add_refusals,
        0,
        "Hybrid never even proposes the held leg"
    );
    let pnl = settle_pnl(&mut st, Leg::Yes, T0 + 10 * DAY);
    assert_eq!(pnl, d("434"));
}

#[test]
fn x3_fed_slide_holds_to_a_loss_without_a_tail_release() {
    // Example 3: YES @ 0.450, $495, slid to about 0.15 and resolved NO. Research hold: -$495.
    let path = [
        "0.450", "0.400", "0.300", "0.200", "0.150", "0.145", "0.145",
    ];
    let (mut st, limits) = replay("1100", "495", &path, "0.001", "0.010");
    // NO never comes inside the 0.53 cap: no completion bid at all.
    assert!(limits.is_empty());
    assert_eq!(record(&st, "c1").decision, HoldFirstDecision::Hold);
    let pnl = settle_pnl(&mut st, Leg::No, T0 + 10 * DAY);
    assert_eq!(pnl, d("-495"));
}

#[test]
fn x4_iran_ceasefire_refuses_the_double_down() {
    // Example 4: YES @ 0.289, $2,334, fell to 0.17, resolved NO. Research hold: -$2,334;
    // doubling at 0.20 lost -$3,968. 8076 shares for $2,333.96.
    let path = ["0.289", "0.250", "0.200", "0.170", "0.170", "0.170"];
    let (mut st, limits) = replay("8076", "2333.96", &path, "0.001", "0.010");
    assert!(limits.is_empty());
    let c = cfg();
    let refusal = held_leg_buy_refusal(&c, st.markets.get("c1"), Leg::Yes, d("0.20")).unwrap();
    assert_eq!(refusal.0, REJECT_QUOTE_AVERAGE_DOWN);
    let pnl = settle_pnl(&mut st, Leg::No, T0 + 10 * DAY);
    assert_eq!(pnl, d("-2333.96"));
}

#[test]
fn x5_iranian_blockade_holds_the_tail_and_wins() {
    // Example 5: YES @ 0.230, $101, fell to 0.0765 for more than 72 h, then won.
    // Research: tail release would have sold for -$68; flag off held for +$339.
    let path = [
        "0.230", "0.150", "0.100", "0.076", "0.076", "0.076", "0.076", "0.300", "0.600", "0.950",
    ];
    let (mut st, _) = replay("439", "101", &path, "0.001", "0.010");
    let pnl = settle_pnl(&mut st, Leg::Yes, T0 + 12 * DAY);
    assert_eq!(pnl, d("338"));
}

#[test]
fn x6_a_resting_completion_fills_only_at_its_own_touch_price() {
    // Same rise as example 1 but with sellers at the touch on day 3: the bid placed at that
    // day's touch fills at its limit, and the merged pair is inside 0.98.
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "13.5", T0 - DAY);
    let mut placed = None;
    // Day 1 joins 0.840; day 2 that bid is stale (NO fell to 0.790) and is withdrawn; day 3
    // joins 0.790; day 4 sellers trade through it.
    for (i, y) in ["0.135", "0.150", "0.200", "0.200", "0.200"]
        .iter()
        .enumerate()
    {
        let now = T0 + i as i64 * DAY;
        let y = d(y);
        let no_bid = one() - y - d("0.010");
        let mut f = mk(
            "c1",
            now,
            bk(&y.to_string(), &(y + d("0.010")).to_string(), "0.001"),
            bk(&no_bid.to_string(), &(one() - y).to_string(), "0.001"),
        );
        if i == 4 {
            f.trades = vec![sell(
                "p",
                Leg::No,
                &(no_bid - d("0.001")).to_string(),
                "1000",
                now,
            )];
        }
        let r = hybrid(&mut st, &c, now, f);
        if let Some(id) = r.placed.first() {
            placed = Some(order(&st, id).limit);
        }
    }
    assert_eq!(placed, Some(d("0.790")));
    assert_eq!(st.hold_first.stats.stale_second_leg_cancels, 1);
    assert_eq!(st.merges.len(), 1);
    let m = &st.merges[0];
    // One $40 clip at 0.79 buys 50 NO.
    assert_eq!(m.shares, d("50"));
    assert_eq!((m.yes_cost + m.no_cost) / m.shares, d("0.925"));
}

#[test]
fn g4_replacement_never_treats_a_resting_sell_as_a_bid() {
    // Pre-existing defect fixed with hold-first: `reprice_resting_for_market` picked the first
    // open order on a leg whatever its side, so an operator ManualSell above the ask was
    // cancelled as "existing bid is at or through the ask". Checked with hold-first off.
    let mut c = cfg();
    c.hold_first = false;
    let mut st = held("c1", Leg::Yes, "100", "50", T0);
    st.orders.push(RestingOrder {
        id: "s-manual".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Sell,
        limit: d("0.60"),
        original_shares: d("10"),
        status: OrderStatus::Open,
        placed_ts: T0,
        post_only: true,
        leg_role: OrderLegRole::ManualSell,
        ..Default::default()
    });
    let f = mk(
        "c1",
        T0 + 10,
        bk("0.50", "0.52", "0.01"),
        bk("0.45", "0.47", "0.01"),
    );
    hybrid(&mut st, &c, T0 + 10, f);
    assert_eq!(order(&st, "s-manual").status, OrderStatus::Open);
}

#[test]
fn m1_strategy_metrics_carry_the_hold_first_section_only_when_enabled() {
    let (c, st, _) = placed_at_055();
    let m = crate::gdsm::metrics::compute(&st, &c, T0 + 20);
    let hf = m.hold_first.expect("hold-first section");
    assert_eq!(hf.unpaired_positions, 1);
    assert_eq!(hf.second_leg_placements, 1);
    let mut legacy = c.clone();
    legacy.hold_first = false;
    let m = crate::gdsm::metrics::compute(&st, &legacy, T0 + 20);
    assert!(m.hold_first.is_none());
    assert!(serde_json::to_value(&m)
        .unwrap()
        .get("hold_first")
        .is_none());
}

// =====================================================================================
// Additional cases from the brief's test list
// =====================================================================================

#[test]
fn a0_falls_of_5_20_and_50_percent_are_held() {
    for (fall, y) in [("5%", "0.475"), ("20%", "0.400"), ("50%", "0.250")] {
        let c = cfg();
        let mut st = held("c1", Leg::Yes, "100", "50", T0);
        for day in 0..4 {
            let now = T0 + day * DAY + 1;
            let y = d(y);
            let f = mk(
                "c1",
                now,
                bk(&y.to_string(), &(y + d("0.01")).to_string(), "0.001"),
                bk(
                    &(one() - y - d("0.01")).to_string(),
                    &(one() - y).to_string(),
                    "0.001",
                ),
            );
            hybrid(&mut st, &c, now, f);
        }
        assert_eq!(sells(&st), 0, "{fall}");
        assert_eq!(st.markets["c1"].yes_shares, d("100"), "{fall}");
        assert!(live_buys(&st, "c1", Leg::Yes).is_empty(), "{fall}: no add");
    }
}

#[test]
fn o8_a_stale_book_cancels_the_second_leg_and_places_nothing() {
    let (c, mut st, id) = placed_at_055();
    // The venue book stops moving and there is no venue confirmation: the existing
    // unusable-book rule cancels the market's bids.
    let mut f = snap_no(T0 + 100, "0.55", "0.57");
    f.book_ts = T0 + 100 - c.book_stale_secs - 5;
    let r = hybrid(&mut st, &c, T0 + 100, f);
    assert!(r.cancelled.contains(&id));
    assert!(r.placed.is_empty());
    assert_eq!(sells(&st), 0);
}

#[test]
fn o9_a_partial_fill_inside_the_cancel_delay_keeps_the_shares_and_drops_the_rest() {
    let (c, mut st, id) = placed_at_055();
    hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.52", "0.54"));
    let mut f = snap_no(T0 + 16, "0.52", "0.54");
    f.trades = vec![sell("p1", Leg::No, "0.51", "20", T0 + 16)];
    hybrid(&mut st, &c, T0 + 16, f);
    assert_eq!(order(&st, &id).filled_shares, d("20"));
    hybrid(&mut st, &c, T0 + 20, snap_no(T0 + 20, "0.52", "0.54"));
    let o = order(&st, &id);
    assert_eq!(o.status, OrderStatus::Cancelled);
    assert_eq!(o.reserved_usd, zero(), "unfilled remainder released");
    assert_eq!(st.markets["c1"].yes_shares, d("80"), "20 paired and merged");
    let next = resting_buys(&st, "c1", Leg::No);
    assert_eq!(next.len(), 1);
    assert!(
        next[0].original_shares <= d("80"),
        "replacement sized to the new deficit"
    );
    assert_eq!(next[0].limit, d("0.52"));
}

#[test]
fn o10_a_restart_with_a_pending_cancel_finishes_it_once() {
    let (c, mut st, id) = placed_at_055();
    hybrid(&mut st, &c, T0 + 15, snap_no(T0 + 15, "0.52", "0.54"));
    let mut back = reload(&st);
    assert_eq!(order(&back, &id).status, OrderStatus::CancelPending);
    let r = hybrid(&mut back, &c, T0 + 16, snap_no(T0 + 16, "0.52", "0.54"));
    assert!(
        !r.cancelled.contains(&id),
        "not cancelled twice after a restart"
    );
    hybrid(&mut back, &c, T0 + 20, snap_no(T0 + 20, "0.52", "0.54"));
    assert_eq!(order(&back, &id).status, OrderStatus::Cancelled);
    assert_eq!(resting_buys(&back, "c1", Leg::No).len(), 1);
    assert_eq!(back.hold_first.stats.stale_second_leg_cancels, 1);
}

#[test]
fn r6_the_aggregate_limit_blocks_a_new_first_leg_elsewhere() {
    let mut c = cfg();
    c.max_unpaired_total_usd = d("50");
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    st.markets.get_mut("c1").unwrap().event_group = "g-other".into();
    let fresh = mk(
        "c2",
        T0 + 10,
        bk("0.40", "0.42", "0.01"),
        bk("0.55", "0.57", "0.01"),
    );
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, &[fresh]);
    assert!(live_buys(&st, "c2", Leg::Yes).is_empty() && live_buys(&st, "c2", Leg::No).is_empty());
    assert!(
        r.audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_UNPAIRED_TOTAL"),
        "{:?}",
        r.notes
    );
    assert_eq!(
        record(&st, "c2").decision,
        HoldFirstDecision::RiskLimitBlocked
    );
}

#[test]
fn r7_insufficient_cash_refuses_the_second_leg_without_corrupting_state() {
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    // Leave only $1 of cash: a $15 minimum clip cannot be reserved.
    let spare = st.capital.available - d("1");
    st.capital.available -= spare;
    st.capital.invested += spare;
    let r = hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    assert!(live_buys(&st, "c1", Leg::No).is_empty(), "{:?}", r.notes);
    assert_eq!(record(&st, "c1").decision, HoldFirstDecision::Hold);
    assert!(st.capital.identity_ok());
}

#[test]
fn x7_two_held_positions_in_one_event_are_managed_separately() {
    // Multiple correlated positions: two markets of one event, each held on one side.
    let c = cfg();
    let mut st = held("c1", Leg::Yes, "100", "40", T0);
    let mut inv = Inventory::new("c2", "g1", "Hold-first fixture c2");
    inv.add(Leg::No, d("100"), d("30"), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c2".into(), inv);
    st.capital.available -= d("30");
    st.capital.invested += d("30");
    let a = snap_no(T0 + 10, "0.55", "0.57");
    // c2 holds NO @ 0.30: YES cap 0.68, YES touch 0.70 is above it.
    let b = mk(
        "c2",
        T0 + 10,
        bk("0.70", "0.72", "0.01"),
        bk("0.27", "0.29", "0.01"),
    );
    run(&mut st, &c, QuoteMode::Hybrid, T0 + 10, &[a, b]);
    assert_eq!(resting_buys(&st, "c1", Leg::No).len(), 1);
    assert!(live_buys(&st, "c2", Leg::Yes).is_empty());
    assert_eq!(
        record(&st, "c1").decision,
        HoldFirstDecision::PlaceSecondLeg
    );
    assert_eq!(record(&st, "c2").decision, HoldFirstDecision::Hold);
    // Event commitment = both held legs; the completing c1 bid adds nothing.
    assert_eq!(record(&st, "c1").event_commitment_usd, d("70"));
    let m = hold_first::compute_metrics(&st, T0 + 10);
    assert_eq!(m.capital_by_event["g1"], d("70"));
}

#[path = "exposure_limits_scenarios.rs"]
mod exposure_limits_scenarios;
