//! Late-print grace (F1, 2026-12-11): the public trade feed lags the book.
//!
//! A sweep through our bid reaches the book first. The book move triggers a safety cancel
//! (`CANCEL_STALE_FIRST_LEG`), and the prints that traded through the bid arrive 15–45 s
//! later. Before this change the cancel was finalized at `cancel_effective_ts` and the late
//! prints were never matched to the order: the model dropped exactly the adverse fills.
//!
//! Now a cancelled order stays `CancelPending` (holding its reserve) for
//! `late_print_grace_secs` after `cancel_effective_ts`. In that window it fills only from
//! prints stamped **before** `cancel_effective_ts`; the queue, aggressor, partial-fill and
//! once-only rules are unchanged. Nothing that traded after the cancel can fill it, and
//! nothing reaches the engine before the feed delivers it (no look-ahead).
//!
//! A child module of `engine`: everything runs in memory, no database, no network.

use super::*;
use crate::gdsm::selection::fixtures::rich_snap;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn cfg(grace: i64) -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c.late_print_grace_secs = grace;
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

/// Rests a buy on `leg` with exactly `limit * shares` reserved, as `place_leg` does at 0 fees.
fn resting(
    state: &mut EngineState,
    id: &str,
    leg: Leg,
    limit: &str,
    shares: &str,
    ahead: &str,
    placed: i64,
) {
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

/// The book moved through our bid: schedule the safety cancel exactly as the engine does
/// (`CancelPending`, effective after `cancel_delay_secs`).
fn stale_cancel(state: &mut EngineState, c: &GdsmConfig, now: i64) -> i64 {
    let mut report = empty_report();
    let only: BTreeSet<String> = ["c1".to_string()].into_iter().collect();
    cancel_all(
        state,
        now,
        c,
        &mut report,
        Regime::Quiet,
        "CANCEL_STALE_FIRST_LEG",
        "CANCEL_STALE_FIRST_LEG: limit is 2 ticks above the best bid (threshold 2)",
        "c1",
        Some(&only),
    );
    now + c.cancel_delay_secs
}

/// One worker tick of the fill/cancel core, in `step`'s order: prints first, then cancels.
fn tick(state: &mut EngineState, c: &GdsmConfig, now: i64, trades: Vec<Print>) -> StepReport {
    let mut report = empty_report();
    apply_trades(
        state,
        c,
        SimMode::Conservative,
        now,
        Regime::Quiet,
        &[frame(now, trades)],
        &mut report,
    );
    apply_cancels(state, now, c, &mut report, Regime::Quiet);
    assert!(
        state.capital.identity_ok(),
        "capital identity broken at {now}"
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

fn shares(state: &EngineState, leg: Leg) -> Decimal {
    state
        .markets
        .get("c1")
        .map(|m| {
            if leg == Leg::Yes {
                m.yes_shares
            } else {
                m.no_shares
            }
        })
        .unwrap_or(zero())
}

fn filled_total(report: &StepReport) -> Decimal {
    report.new_fills.iter().map(|f| f.shares).sum()
}

fn reload(state: &EngineState) -> EngineState {
    let mut s: EngineState =
        serde_json::from_value(serde_json::to_value(state).expect("serialize"))
            .expect("deserialize");
    normalize_engine_after_load(&mut s);
    s
}

/// Order rests at 0.40 x 100 (YES, 50 ahead), the book sweeps through it at T0+60 and the
/// prints traded between T0+55 and T0+59. Returns the effective cancel time.
fn swept(state: &mut EngineState, c: &GdsmConfig) -> i64 {
    resting(state, "o1", Leg::Yes, "0.40", "100", "50", T0);
    stale_cancel(state, c, T0 + 60)
}

fn sweep_prints() -> Vec<Print> {
    vec![
        sell("p-at", Leg::Yes, "0.40", "70", T0 + 55), // 50 ahead of us, 20 for us
        sell("p-thru", Leg::Yes, "0.38", "200", T0 + 58), // through our limit: the rest
    ]
}

// 1 ─ feed lag 15 s
#[test]
fn l01_prints_arriving_15s_after_the_cancel_still_fill_the_order() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    // The next tick has no prints yet: the order must not be finalized.
    tick(&mut st, &c, effective + 1, vec![]);
    assert_eq!(order(&st, "o1").status, OrderStatus::CancelPending);
    assert_eq!(
        order(&st, "o1").reserved_usd,
        d("40"),
        "reserve held during the grace"
    );
    // The prints land 15 s after the sweep.
    let r = tick(&mut st, &c, T0 + 75, sweep_prints());
    assert_eq!(filled_total(&r), d("100"));
    assert_eq!(order(&st, "o1").status, OrderStatus::Filled);
    assert_eq!(shares(&st, Leg::Yes), d("100"));
    assert!(
        r.new_fills.iter().all(|f| f.price == d("0.40")),
        "maker fills at its limit"
    );
    assert_eq!(st.capital.invested, d("40"));
    assert_eq!(st.capital.reserved, zero());
}

// 2 ─ feed lag 45 s
#[test]
fn l02_prints_arriving_45s_after_the_cancel_still_fill_the_order() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    for now in [effective + 1, T0 + 70, T0 + 80, T0 + 90, T0 + 100] {
        tick(&mut st, &c, now, vec![]);
        assert_eq!(
            order(&st, "o1").status,
            OrderStatus::CancelPending,
            "at {now}"
        );
    }
    let r = tick(&mut st, &c, T0 + 105, sweep_prints());
    assert_eq!(filled_total(&r), d("100"));
    assert_eq!(order(&st, "o1").status, OrderStatus::Filled);
}

// 1+2 at the edge of the CDN cache: prints served 300 s+ late (max-age=300) still fill under
// the default grace.
#[test]
fn l02b_prints_held_by_the_cdn_cache_for_310s_still_fill_under_the_default_grace() {
    let c = cfg(DEFAULT_LATE_PRINT_GRACE_SECS);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let mut now = effective + 1;
    while now < T0 + 58 + 310 {
        tick(&mut st, &c, now, vec![]);
        assert_eq!(
            order(&st, "o1").status,
            OrderStatus::CancelPending,
            "at {now}"
        );
        now += 10;
    }
    let r = tick(&mut st, &c, T0 + 58 + 310, sweep_prints());
    assert_eq!(filled_total(&r), d("100"));
    assert_eq!(order(&st, "o1").status, OrderStatus::Filled);
}

// 1+2 counterfactual: the old model (grace 0) drops the same fill
#[test]
fn l03_without_the_grace_the_same_sweep_is_lost() {
    let c = cfg(0);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    tick(&mut st, &c, effective + 1, vec![]);
    assert_eq!(order(&st, "o1").status, OrderStatus::Cancelled);
    let r = tick(&mut st, &c, T0 + 75, sweep_prints());
    assert!(
        r.new_fills.is_empty(),
        "the pre-fix model never matches the late prints"
    );
    assert_eq!(shares(&st, Leg::Yes), zero());
}

// 3 ─ price passes through the limit
#[test]
fn l04_a_print_through_the_limit_fills_the_whole_remainder_at_the_limit() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    resting(&mut st, "o1", Leg::No, "0.08", "500", "9000", T0);
    let effective = stale_cancel(&mut st, &c, T0 + 30);
    let r = tick(
        &mut st,
        &c,
        effective + 20,
        vec![sell("p", Leg::No, "0.06", "800", T0 + 29)],
    );
    assert_eq!(
        filled_total(&r),
        d("500"),
        "the queue ahead is irrelevant below our limit"
    );
    assert_eq!(r.new_fills[0].price, d("0.08"));
    assert_eq!(r.new_fills[0].print_price, Some(d("0.06")));
    assert_eq!(order(&st, "o1").status, OrderStatus::Filled);
}

// 4 ─ the cancel took effect before the trade: no artificial fill
#[test]
fn l05_a_print_at_or_after_the_effective_cancel_never_fills() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let r = tick(
        &mut st,
        &c,
        effective + 30,
        vec![
            sell("at", Leg::Yes, "0.30", "500", effective),
            sell("after", Leg::Yes, "0.30", "500", effective + 5),
        ],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(
        r.audits
            .iter()
            .filter(|a| a.action == "REJECT_FILL_ORDER_CANCELLED")
            .count(),
        2
    );
    // Grace over: finalized, nothing filled, the whole reserve released.
    let fin = tick(&mut st, &c, effective + 180, vec![]);
    assert_eq!(order(&st, "o1").status, OrderStatus::Cancelled);
    assert!(fin
        .audits
        .iter()
        .any(|a| a.action == "CANCEL_ORDER_EFFECTIVE"));
    assert_eq!(st.capital.reserved, zero());
    assert_eq!(st.capital.available, d("10000"));
}

#[test]
fn l06_a_print_that_arrives_after_the_grace_is_not_applied() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    tick(&mut st, &c, effective + 180, vec![]);
    assert_eq!(order(&st, "o1").status, OrderStatus::Cancelled);
    let r = tick(&mut st, &c, effective + 200, sweep_prints());
    assert!(
        r.new_fills.is_empty(),
        "a terminal order never changes again"
    );
    assert_eq!(st.capital.reserved, zero());
}

#[test]
fn l07_prints_from_before_the_order_existed_never_fill() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let r = tick(
        &mut st,
        &c,
        effective + 20,
        vec![sell("old", Leg::Yes, "0.30", "500", T0)],
    );
    assert!(r.new_fills.is_empty());
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_FILL_BEFORE_ORDER"));
}

// 5 ─ partial fill
#[test]
fn l08_a_late_partial_fill_keeps_the_shares_and_releases_only_the_rest() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let r = tick(
        &mut st,
        &c,
        effective + 15,
        vec![sell("small", Leg::Yes, "0.39", "30", T0 + 59)],
    );
    assert_eq!(filled_total(&r), d("30"));
    let o = order(&st, "o1");
    assert_eq!(
        o.status,
        OrderStatus::CancelPending,
        "partial: still inside the grace"
    );
    assert_eq!(o.filled_shares, d("30"));
    assert_eq!(o.reserved_usd, d("28"), "70 x 0.40 still reserved");
    let fin = tick(&mut st, &c, effective + 180, vec![]);
    assert!(fin
        .audits
        .iter()
        .any(|a| a.action == "CANCEL_ORDER_EFFECTIVE"));
    let o = order(&st, "o1");
    assert_eq!(o.status, OrderStatus::Cancelled);
    assert_eq!(o.filled_shares, d("30"));
    assert_eq!(shares(&st, Leg::Yes), d("30"));
    assert_eq!(st.capital.invested, d("12"));
    assert_eq!(st.capital.reserved, zero());
    assert_eq!(st.capital.available, d("9988"));
}

// 6 ─ queue ahead and its change
#[test]
fn l09_a_late_print_at_the_limit_consumes_the_queue_first_and_shrinks_it() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c); // 50 ahead at 0.40
    let r = tick(
        &mut st,
        &c,
        effective + 10,
        vec![sell("q1", Leg::Yes, "0.40", "30", T0 + 50)],
    );
    assert!(r.new_fills.is_empty(), "30 traded, 50 was ahead");
    assert_eq!(order(&st, "o1").queue_ahead, Some(d("20")));
    let r = tick(
        &mut st,
        &c,
        effective + 20,
        vec![sell("q2", Leg::Yes, "0.40", "45", T0 + 57)],
    );
    assert_eq!(filled_total(&r), d("25"), "20 left ahead, 25 for us");
    assert_eq!(order(&st, "o1").queue_ahead, Some(zero()));
}

// 7 ─ the same event delivered again
#[test]
fn l10_the_same_late_print_delivered_twice_fills_once() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let p = sell("dup", Leg::Yes, "0.39", "40", T0 + 58);
    let first = tick(&mut st, &c, effective + 10, vec![p.clone()]);
    let second = tick(&mut st, &c, effective + 20, vec![p.clone()]);
    let third = tick(&mut st, &c, effective + 30, vec![p]);
    assert_eq!(filled_total(&first), d("40"));
    assert!(second.new_fills.is_empty());
    assert!(third.new_fills.is_empty());
    assert_eq!(order(&st, "o1").filled_shares, d("40"));
    assert_eq!(st.fills.len(), 1);
}

// 8 ─ restart inside the grace
#[test]
fn l11_a_restart_inside_the_grace_still_applies_the_late_prints_once() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    tick(&mut st, &c, effective + 1, vec![]);
    let mut back = reload(&st);
    assert_eq!(order(&back, "o1").status, OrderStatus::CancelPending);
    let r = tick(&mut back, &c, T0 + 90, sweep_prints());
    assert_eq!(filled_total(&r), d("100"));
    // A second restart replays the same feed window: nothing is counted again.
    let mut again = reload(&back);
    let r2 = tick(&mut again, &c, T0 + 100, sweep_prints());
    assert!(r2.new_fills.is_empty());
    assert_eq!(again.fills.len(), 2);
    assert_eq!(shares(&again, Leg::Yes), d("100"));
}

#[test]
fn l12_a_restart_after_a_long_outage_matches_prints_before_finalizing() {
    // The worker was down for longer than the grace. On the first tick back the feed window
    // still holds the sweep: `step` matches prints before it finalizes cancels.
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    let mut back = reload(&st);
    let r = tick(&mut back, &c, effective + 3_600, sweep_prints());
    assert_eq!(filled_total(&r), d("100"));
    assert_eq!(order(&back, "o1").status, OrderStatus::Filled);
}

#[test]
fn l13_an_older_stored_config_gets_the_default_grace() {
    let mut v = serde_json::to_value(paper_10k()).expect("serialize");
    v.as_object_mut()
        .expect("object")
        .remove("late_print_grace_secs");
    let c: GdsmConfig = serde_json::from_value(v).expect("deserialize");
    assert_eq!(c.late_print_grace_secs, DEFAULT_LATE_PRINT_GRACE_SECS);
    assert!(validate_late_print_grace(&c).is_ok());
    let mut bad = c.clone();
    bad.late_print_grace_secs = -1;
    assert!(validate_late_print_grace(&bad).is_err());
    bad.late_print_grace_secs = MAX_LATE_PRINT_GRACE_SECS + 1;
    assert!(validate_late_print_grace(&bad).is_err());
}

#[test]
fn l14_the_lifetime_statistic_ends_at_the_effective_cancel_not_at_finalization() {
    let c = cfg(180);
    let mut st = EngineState::new(d("10000"));
    let effective = swept(&mut st, &c);
    tick(&mut st, &c, effective + 180, vec![]);
    assert_eq!(st.stats.order_lifetimes_secs, vec![effective - T0]);
}

// End to end through `step`: a hold-first second-leg bid left behind by a falling touch.

fn bk(bid: &str, ask: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d("5000"),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d("5000"),
        }],
        tick_size: d("0.01"),
    }
}

fn snap_no(now: i64, no_bid: &str, no_ask: &str, trades: Vec<Print>) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "g1".into(),
        title: "late print fixture".into(),
        yes_token: "c1-yes".into(),
        no_token: "c1-no".into(),
        yes: bk("0.38", "0.40"),
        no: bk(no_bid, no_ask),
        trades,
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: d("0.01"),
        liquidity_usd: d("50000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: T0 + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
        tape_since: 0,
    }
}

fn hold_first_cfg(grace: i64) -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c.capital_cost_bps = 0;
    c.merge_fee_per_share = zero();
    c.exposure_limits_pct = None;
    c.max_unpaired_per_market_usd = d("2000");
    c.max_event_group_unpaired_usd = d("3000");
    c.max_unpaired_total_usd = d("3000");
    c.shared_event_exposure_usd = None;
    c.late_print_grace_secs = grace;
    c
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

/// 100 YES held at 0.40; the second-leg NO bid rests at 0.55 (cap 0.58).
fn second_leg_resting(c: &GdsmConfig) -> (EngineState, String) {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "late print fixture");
    inv.add(Leg::Yes, d("100"), d("40"), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("40");
    st.capital.invested += d("40");
    run(
        &mut st,
        c,
        T0 + 10,
        snap_no(T0 + 10, "0.55", "0.57", vec![]),
    );
    let id = st
        .orders
        .iter()
        .find(|o| o.leg == Leg::No && o.live())
        .expect("second-leg bid placed")
        .id
        .clone();
    (st, id)
}

fn swept_through_step(grace: i64) -> (EngineState, String, StepReport) {
    let c = hold_first_cfg(grace);
    let (mut st, id) = second_leg_resting(&c);
    // T0+15: the NO touch fell to 0.52 (sellers hit 0.55..0.53 between T0+12 and T0+14).
    // The book shows it now; the feed has not delivered the prints yet.
    let r = run(
        &mut st,
        &c,
        T0 + 15,
        snap_no(T0 + 15, "0.52", "0.54", vec![]),
    );
    assert!(
        r.cancelled.contains(&id),
        "hold-first stale safety cancel: {:?}",
        r.notes
    );
    run(
        &mut st,
        &c,
        T0 + 25,
        snap_no(T0 + 25, "0.52", "0.54", vec![]),
    );
    // T0+30: the prints arrive, 16-18 s late.
    let late = vec![
        sell("s1", Leg::No, "0.55", "5000", T0 + 12), // 5000 displayed ahead: all consumed by the queue
        sell("s2", Leg::No, "0.54", "60", T0 + 13),
        sell("s3", Leg::No, "0.53", "200", T0 + 14),
    ];
    let r = run(&mut st, &c, T0 + 30, snap_no(T0 + 30, "0.52", "0.54", late));
    (st, id, r)
}

#[test]
fn l15_step_end_to_end_the_late_sweep_completes_the_pair_and_merges() {
    let (st, id, r) = swept_through_step(180);
    let filled: Decimal = r
        .new_fills
        .iter()
        .filter(|f| f.order_id == id)
        .map(|f| f.shares)
        .sum();
    assert!(
        filled > zero(),
        "late prints must fill the cancelled bid: {:?}",
        r.notes
    );
    assert!(r.new_fills.iter().all(|f| f.price == d("0.55")));
    let inv = st.markets.get("c1").expect("inventory");
    // NO started at zero; merged pairs move NO shares into `merged_shares`.
    assert_eq!(inv.no_shares + inv.merged_shares, filled);
    assert!(st.capital.identity_ok());
}

#[test]
fn l16_step_end_to_end_the_pre_fix_model_loses_the_same_sweep() {
    let (st, id, r) = swept_through_step(0);
    assert!(r.new_fills.iter().all(|f| f.order_id != id));
    assert_eq!(order(&st, &id).status, OrderStatus::Cancelled);
    assert_eq!(st.markets["c1"].no_shares, zero());
}

#[test]
fn l17_step_no_replacement_stacks_on_a_bid_inside_the_grace() {
    let c = hold_first_cfg(180);
    let (mut st, id) = second_leg_resting(&c);
    run(
        &mut st,
        &c,
        T0 + 15,
        snap_no(T0 + 15, "0.52", "0.54", vec![]),
    );
    for now in [T0 + 25, T0 + 60, T0 + 120, T0 + 190] {
        run(&mut st, &c, now, snap_no(now, "0.52", "0.54", vec![]));
        let live: Vec<_> = st
            .orders
            .iter()
            .filter(|o| o.leg == Leg::No && o.live())
            .collect();
        assert_eq!(live.len(), 1, "at {now}");
        assert_eq!(
            live[0].id, id,
            "at {now}: only the cancelled bid, still in its grace"
        );
    }
    // Grace over (effective T0+17, grace 180): finalized and one new bid at the touch.
    run(
        &mut st,
        &c,
        T0 + 200,
        snap_no(T0 + 200, "0.52", "0.54", vec![]),
    );
    assert_eq!(order(&st, &id).status, OrderStatus::Cancelled);
    let live: Vec<_> = st
        .orders
        .iter()
        .filter(|o| o.leg == Leg::No && o.live())
        .collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].limit, d("0.52"));
}

// The two episodes of the 2026-12-10 paper run, replayed with their recorded numbers
// (order, queue, cancel decision tick, tape timestamps, tick at which the feed first
// delivered the prints). Source: reports/validation/trading-bot-10h-snapshot-2026-12-11.

/// `ord-0x4ec8…-no-1`: NO 0.08 x 500, 62.91 displayed ahead, placed 19:15:25 UTC.
/// Stale cancel decided on the 21:51:01 tick; the prints first reached the worker on the
/// 21:51:20 tick.
fn episode_no1(grace: i64) -> (EngineState, Decimal) {
    let c = cfg(grace);
    let mut st = EngineState::new(d("10000"));
    resting(
        &mut st,
        "no-1",
        Leg::No,
        "0.08",
        "500",
        "62.91",
        1_796_930_125,
    );
    let decision = 1_796_939_461; // 21:51:01
    stale_cancel(&mut st, &c, decision);
    tick(&mut st, &c, 1_796_939_470, vec![]); // 21:51:10: feed has nothing yet
    let tape = vec![
        sell("0xa", Leg::No, "0.08", "100.01", 1_796_939_436),
        sell("0xb", Leg::No, "0.07", "271.24", 1_796_939_438),
        print(
            "0xc",
            Leg::No,
            "0.08",
            "89.625",
            1_796_939_451,
            Aggressor::Buy,
        ),
        sell("0xd", Leg::No, "0.07", "147.92", 1_796_939_459),
        sell("0xe", Leg::No, "0.06", "99.99", 1_796_939_460),
    ];
    let r = tick(&mut st, &c, 1_796_939_480, tape); // 21:51:20
    let filled = filled_total(&r);
    tick(
        &mut st,
        &c,
        decision + 2 + MAX_LATE_PRINT_GRACE_SECS + 1,
        vec![],
    );
    (st, filled)
}

/// `ord-0xbd73…-yes-3`: YES 0.27 x 148, 770 ahead, placed 19:17:19 UTC. Stale cancel decided on
/// the 20:01:39 tick (effective 20:01:41); prints first delivered on the 20:01:56 tick.
fn episode_yes3(grace: i64) -> (EngineState, Decimal) {
    let c = cfg(grace);
    let mut st = EngineState::new(d("10000"));
    resting(
        &mut st,
        "yes-3",
        Leg::Yes,
        "0.27",
        "148",
        "770",
        1_796_929_039,
    );
    let decision = 1_796_932_899; // 20:01:39
    stale_cancel(&mut st, &c, decision);
    tick(&mut st, &c, 1_796_932_908, vec![]); // 20:01:48
    let tape = vec![
        sell("0xf", Leg::Yes, "0.2", "0.02", 1_796_932_898), // before the cancel: fills
        sell("0x10", Leg::Yes, "0.2", "20.0", 1_796_932_901), // at the effective second: refused
    ];
    let r = tick(&mut st, &c, 1_796_932_916, tape); // 20:01:56
    let filled = filled_total(&r);
    tick(
        &mut st,
        &c,
        decision + 2 + MAX_LATE_PRINT_GRACE_SECS + 1,
        vec![],
    );
    (st, filled)
}

#[test]
fn l18_episode_no1_old_model_loses_500_shares_new_model_fills_them() {
    let (old, old_filled) = episode_no1(0);
    assert_eq!(old_filled, zero());
    assert_eq!(
        old.markets.get("c1").map(|m| m.no_shares).unwrap_or(zero()),
        zero()
    );
    let (new, new_filled) = episode_no1(DEFAULT_LATE_PRINT_GRACE_SECS);
    // 100.01 at the limit: 62.91 ahead, 37.10 for us; 271.24 and 147.92 at 0.07; 43.74 of the
    // 0.06 print completes the 500. The BUY-aggressor print never fills a bid.
    assert_eq!(new_filled, d("500"));
    assert_eq!(order(&new, "no-1").status, OrderStatus::Filled);
    assert_eq!(new.capital.invested, d("40"));
    assert!(new.capital.identity_ok());
}

#[test]
fn l19_episode_yes3_only_the_print_before_the_cancel_fills() {
    let (_, old_filled) = episode_yes3(0);
    assert_eq!(old_filled, zero());
    let (new, new_filled) = episode_yes3(DEFAULT_LATE_PRINT_GRACE_SECS);
    // The 20-share print is stamped at the effective second and is refused: no
    // artificial fill. The 0.02-share print traded while the bid still rested.
    assert_eq!(new_filled, d("0.02"));
    let o = order(&new, "yes-3");
    assert_eq!(o.status, OrderStatus::Cancelled);
    assert_eq!(o.filled_shares, d("0.02"));
    assert_eq!(new.capital.reserved, zero());
    assert!(new.capital.identity_ok());
}
