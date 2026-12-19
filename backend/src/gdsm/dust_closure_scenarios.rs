//! Residual dust and closed-market handling inside the paper step (2026-12-12).
//!
//! Child module of `engine`: runs through `step` and the engine's own cancel / merge paths, in
//! memory. Fixtures mirror the 14 h audit: a 0.01-share residual left after two merges
//! (Iran airspace market) and a resolved market whose book answers 404 (Moscow air traffic).

use super::*;
use crate::gdsm::hold_first::HoldFirstDecision;
use crate::gdsm::positions::CompletionStatus;

const T0: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn d(s: &str) -> Decimal {
    dec(s)
}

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

fn mk(now: i64, yes: Book, no: Book) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "g1".into(),
        title: "dust/closure fixture".into(),
        yes_token: "c1-yes".into(),
        no_token: "c1-no".into(),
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
        tape_since: 0,
    }
}

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c.capital_cost_bps = 0;
    c.merge_fee_per_share = zero();
    c.exposure_limits_pct = None;
    c.max_unpaired_per_market_usd = d("2000");
    c.max_event_group_unpaired_usd = d("3000");
    c.max_unpaired_total_usd = d("3000");
    c.shared_event_exposure_usd = None;
    c
}

fn run(st: &mut EngineState, c: &GdsmConfig, now: i64, snaps: &[MarketSnap]) -> StepReport {
    let r = step(
        st,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: c,
            snaps,
        },
    );
    assert!(st.capital.identity_ok(), "capital identity broken at {now}");
    r
}

fn held(yes: &str, yes_cost: &str, no: &str, no_cost: &str) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "dust/closure fixture");
    inv.yes_shares = d(yes);
    inv.yes_cost = d(yes_cost);
    inv.no_shares = d(no);
    inv.no_cost = d(no_cost);
    inv.first_fill_ts = Some(T0 - 3_600);
    let cost = d(yes_cost) + d(no_cost);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= cost;
    st.capital.invested += cost;
    st
}

fn resting(st: &mut EngineState, id: &str, leg: Leg, limit: &str, shares: &str, placed: i64) {
    let reserve = d(limit) * d(shares);
    st.orders.push(RestingOrder {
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
    st.capital.available -= reserve;
    st.capital.reserved += reserve;
}

fn live(st: &EngineState) -> Vec<&RestingOrder> {
    st.orders
        .iter()
        .filter(|o| o.condition_id == "c1" && o.live())
        .collect()
}

/// A book where completing a YES-held position with NO is economic (YES 0.06 + NO 0.55).
fn cheap_no(now: i64) -> MarketSnap {
    mk(now, bk("0.05", "0.07"), bk("0.54", "0.56"))
}

// ---------------------------------------------------------------- dust

#[test]
fn d01_a_0_01_share_residual_is_dust_with_exact_accounting() {
    let c = cfg();
    let mut st = held("0.01", "0.0006", "0", "0");
    let invested = st.capital.invested;
    run(&mut st, &c, T0, &[cheap_no(T0)]);
    let row = st.unpaired_report.get("c1").expect("dust stays reported");
    assert_eq!(row.status, CompletionStatus::ResidualDust);
    assert!(row.dust);
    assert_eq!(row.unpaired_shares, d("0.01"));
    assert_eq!(row.unpaired_cost, d("0.0006"), "exact cost kept");
    assert_eq!(st.capital.invested, invested, "nothing written off");
    assert_eq!(st.markets["c1"].yes_shares, d("0.01"), "nothing discarded");
    let rec = &st.hold_first.records["c1"];
    assert_eq!(rec.decision, HoldFirstDecision::ResidualDust);
    assert!(
        !st.orders.iter().any(|o| o.leg == Leg::No && o.live()),
        "no order chases the dust"
    );
}

#[test]
fn d02_dust_closes_the_episode_once_and_stays_closed() {
    let c = cfg();
    let mut st = held("0.01", "0.0006", "0", "0");
    for i in 0..5 {
        run(&mut st, &c, T0 + i * 10, &[cheap_no(T0 + i * 10)]);
    }
    assert_eq!(st.hold_first.stats.completed_episodes, 1);
    assert_eq!(st.hold_first.stats.dust_residual_episodes, 1);
    let m = crate::gdsm::hold_first::compute_metrics(&st, T0 + 60);
    assert_eq!(m.dust_residual_positions, 1);
    assert_eq!(
        m.unpaired_capital_usd,
        d("0.0006"),
        "dust capital still reported"
    );
}

#[test]
fn d03_a_no_residual_below_the_venue_minimum_is_dust() {
    let c = cfg();
    let mut st = held("0", "0", "3", "1.65");
    st.venue_min_order
        .insert(crate::gdsm::dust::leg_key("c1", Leg::Yes), d("5"));
    // Venue minimum is refreshed from the worker's reads; tests set the engine field directly.
    let snap = mk(T0, bk("0.40", "0.42"), bk("0.50", "0.52"));
    run(&mut st, &c, T0, &[snap]);
    assert_eq!(
        st.unpaired_report["c1"].status,
        CompletionStatus::ResidualDust
    );
    assert_eq!(st.unpaired_report["c1"].min_tradable_shares, Some(d("5")));
    assert_eq!(
        st.hold_first.records["c1"].decision,
        HoldFirstDecision::ResidualDust
    );
}

#[test]
fn d04_a_meaningful_residual_is_not_dust_and_is_still_completed() {
    let c = cfg();
    let mut st = held("50", "3", "0", "0");
    st.venue_min_order
        .insert(crate::gdsm::dust::leg_key("c1", Leg::No), d("5"));
    run(&mut st, &c, T0, &[cheap_no(T0)]);
    let row = &st.unpaired_report["c1"];
    assert!(!row.dust);
    assert_ne!(row.status, CompletionStatus::ResidualDust);
    assert_ne!(
        st.hold_first.records["c1"].decision,
        HoldFirstDecision::ResidualDust
    );
    let second: Vec<_> = st
        .orders
        .iter()
        .filter(|o| o.leg == Leg::No && o.live())
        .collect();
    assert!(
        !second.is_empty(),
        "the completing bid is placed for a real position"
    );
    assert!(second.iter().all(|o| o.original_shares <= d("50")));
}

#[test]
fn d05_without_a_venue_minimum_three_shares_are_tradable() {
    let c = cfg();
    let mut st = held("3", "0.18", "0", "0");
    run(&mut st, &c, T0, &[cheap_no(T0)]);
    assert!(!st.unpaired_report["c1"].dust);
    assert_eq!(st.unpaired_report["c1"].min_tradable_shares, Some(d("1")));
}

#[test]
fn d06_dust_after_a_merge_creates_no_pairs_and_reconciles() {
    let c = cfg();
    // The audit's Iran market: YES 100.01 @ 0.06, NO 100 bought for 59.50.
    let mut st = held("100.01", "6.0006", "100", "59.50");
    let merged = merge_market_test(&mut st, &c, "c1", T0).expect("100 pairs merge");
    assert_eq!(merged.shares, d("100"), "dust is never merged");
    assert_eq!(merged.collateral, d("100"));
    let inv = &st.markets["c1"];
    assert_eq!(inv.yes_shares, d("0.01"));
    assert_eq!(inv.no_shares, zero());
    assert!(st.capital.identity_ok());
    assert!(
        merge_market_test(&mut st, &c, "c1", T0 + 1).is_none(),
        "the residual cannot be merged again"
    );
    run(&mut st, &c, T0 + 10, &[cheap_no(T0 + 10)]);
    assert_eq!(
        st.unpaired_report["c1"].status,
        CompletionStatus::ResidualDust
    );
    // realized = merge proceeds - cost of the merged pairs; the dust's cost stays invested.
    let dust_cost = st.unpaired_report["c1"].unpaired_cost;
    assert_eq!(st.capital.invested, dust_cost);
    assert_eq!(st.capital.realized, merged.pnl);
    assert!(st.capital.identity_ok());
}

#[test]
fn d07_dust_still_counts_as_a_position_for_removal() {
    let mut st = held("0.01", "0.0006", "0", "0");
    st.unpaired_report.clear();
    assert_eq!(
        crate::gdsm::rotation::removal_blocker(&st, "c1"),
        Some("position_open"),
        "conservative: shares of any size keep a market in the universe"
    );
}

#[test]
fn d08_the_order_path_refuses_to_size_an_order_to_dust() {
    let c = cfg();
    let mut st = held("0.01", "0.0006", "0", "0");
    let report = run(&mut st, &c, T0, &[cheap_no(T0)]);
    assert!(
        !report
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_CLIP_ZERO" && a.condition_id == "c1"),
        "the dust guard answers before the zero-clip path"
    );
    assert!(live(&st).iter().all(|o| o.original_shares >= d("1")));
    assert!(
        report
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_DUST_RESIDUAL" && a.condition_id == "c1"),
        "the refusal is audited: {:?}",
        report
            .audits
            .iter()
            .map(|a| a.action.as_str())
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------- closed markets

#[test]
fn k01_a_closed_market_withdraws_its_resting_order_through_delay_and_grace() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    resting(&mut st, "o1", Leg::Yes, "0.10", "300", T0 - 600);
    assert!(mark_market_closed(&mut st, "c1", T0));
    // The book is gone (404): the step runs with no snapshot for the market.
    let r = run(&mut st, &c, T0, &[]);
    assert!(r.cancelled.is_empty() || r.cancelled.iter().all(|id| id == "o1"));
    let o = &st.orders[0];
    assert_eq!(o.status, OrderStatus::CancelPending);
    assert_eq!(o.cancel_effective_ts, Some(T0 + c.cancel_delay_secs));
    assert_eq!(st.cancel_meta["o1"].class, "lifecycle");
    assert_eq!(
        crate::gdsm::rotation::removal_blocker(&st, "c1"),
        Some("order_live")
    );
    // Still live inside the late-print grace.
    run(&mut st, &c, T0 + c.cancel_delay_secs + 60, &[]);
    assert!(st.orders[0].live());
    // After the grace the reserve is released and nothing blocks removal.
    run(
        &mut st,
        &c,
        T0 + c.cancel_delay_secs + c.late_print_grace_secs + 1,
        &[],
    );
    assert_eq!(st.orders[0].status, OrderStatus::Cancelled);
    assert_eq!(st.capital.reserved, zero());
    assert_eq!(crate::gdsm::rotation::removal_blocker(&st, "c1"), None);
}

#[test]
fn k02_nothing_new_is_placed_on_a_closed_market() {
    let c = cfg();
    let mut open = EngineState::new(d("10000"));
    let snap = crate::gdsm::selection::fixtures::rich_snap(T0);
    let mut snap = snap;
    snap.condition_id = "c1".into();
    snap.jump = zero();
    run(&mut open, &c, T0, &[snap.clone()]);
    assert!(!live(&open).is_empty(), "the fixture quotes when open");

    let mut closed = EngineState::new(d("10000"));
    mark_market_closed(&mut closed, "c1", T0 - 5);
    let r = run(&mut closed, &c, T0, &[snap]);
    assert!(live(&closed).is_empty());
    assert!(r.audits.iter().any(|a| a.action == "REJECT_MARKET_CLOSED"));
    assert_eq!(closed.capital.reserved, zero());
}

#[test]
fn k03_a_print_from_before_the_close_still_fills_in_the_grace_and_then_blocks_removal() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    resting(&mut st, "o1", Leg::Yes, "0.10", "100", T0 - 600);
    mark_market_closed(&mut st, "c1", T0);
    run(&mut st, &c, T0, &[]);
    let late = Print {
        id: "late".into(),
        leg: Leg::Yes,
        price: d("0.09"),
        size: d("500"),
        ts: T0 - 30,
        aggressor: Aggressor::Sell,
    };
    let mut report = StepReport {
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
    };
    let mut snap = mk(T0 + 200, bk("0.08", "0.10"), bk("0.88", "0.90"));
    snap.trades = vec![late];
    apply_trades(
        &mut st,
        &c,
        SimMode::Conservative,
        T0 + 200,
        Regime::Quiet,
        &[snap],
        &mut report,
    );
    assert_eq!(
        st.markets["c1"].yes_shares,
        d("100"),
        "F1 grace still credits the earlier print"
    );
    assert!(st.capital.identity_ok());
    assert_eq!(
        crate::gdsm::rotation::removal_blocker(&st, "c1"),
        Some("position_open")
    );
}

#[test]
fn k04_a_closed_market_with_a_position_keeps_it_untouched() {
    let c = cfg();
    let mut st = held("120", "30", "0", "0");
    mark_market_closed(&mut st, "c1", T0);
    for i in 0..3 {
        run(&mut st, &c, T0 + i * 600, &[]);
    }
    let inv = &st.markets["c1"];
    assert_eq!(inv.yes_shares, d("120"));
    assert_eq!(inv.yes_cost, d("30"));
    assert_eq!(st.capital.invested, d("30"));
    assert_eq!(
        st.capital.realized,
        zero(),
        "no settlement or write-off happens here"
    );
    assert_eq!(
        crate::gdsm::rotation::removal_blocker(&st, "c1"),
        Some("position_open")
    );
}

#[test]
fn k05_marking_is_idempotent() {
    let mut st = EngineState::new(d("10000"));
    assert!(mark_market_closed(&mut st, "c1", T0));
    assert!(!mark_market_closed(&mut st, "c1", T0 + 999));
    assert_eq!(st.closed_markets["c1"], T0, "first confirmation time kept");
    let c = cfg();
    for i in 0..3 {
        run(&mut st, &c, T0 + i, &[]);
    }
    assert_eq!(st.closed_markets.len(), 1);
}

#[test]
fn k06_new_fields_survive_a_restart_and_old_states_load() {
    let mut st = EngineState::new(d("10000"));
    mark_market_closed(&mut st, "c1", T0);
    st.venue_min_order.insert("c1:no".into(), d("5"));
    let back: EngineState = serde_json::from_value(serde_json::to_value(&st).unwrap()).unwrap();
    assert_eq!(back.closed_markets, st.closed_markets);
    assert_eq!(back.venue_min_order, st.venue_min_order);
    let mut old = serde_json::to_value(&EngineState::new(d("10000"))).unwrap();
    let o = old.as_object_mut().unwrap();
    o.remove("closed_markets");
    o.remove("venue_min_order");
    // Persisted hold-first stats and unpaired rows from before this change also load.
    let loaded: EngineState = serde_json::from_value(old).unwrap();
    assert!(loaded.closed_markets.is_empty());
    assert!(loaded.venue_min_order.is_empty());
}
