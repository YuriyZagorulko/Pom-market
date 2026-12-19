//! Resolved-market valuation (2026-12-12). Fixture mirrors the live case: the Russia × Ukraine
//! ceasefire market resolved YES while the strategy held 121 NO shares bought for 18.15 after
//! 145 shares had already been merged.

use super::*;
use crate::gdsm::engine::{
    mark_market_closed, paper_10k, step, Book, GdsmConfig, Level, MarketSnap, QuoteMode, SimMode,
    StepInput,
};
use crate::gdsm::market_closure::{classify_clob_market, classify_fetch, MarketClosure};
use serde_json::json;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    c
}

/// A strategy holding `yes`/`no` shares at the given costs in market `cid`, funded from cash.
fn holding(st: &mut EngineState, cid: &str, yes: &str, yes_cost: &str, no: &str, no_cost: &str) {
    let mut inv = Inventory::new(cid, "g", "resolution fixture");
    inv.yes_shares = d(yes);
    inv.yes_cost = d(yes_cost);
    inv.no_shares = d(no);
    inv.no_cost = d(no_cost);
    let cost = d(yes_cost) + d(no_cost);
    st.markets.insert(cid.into(), inv);
    st.capital.available -= cost;
    st.capital.invested += cost;
}

/// The live ceasefire position: 121 NO at 18.15 after 145 merged pairs (realized 3.88).
fn ceasefire() -> EngineState {
    let mut st = EngineState::new(d("10000"));
    holding(&mut st, "cf", "0", "0", "121", "18.15");
    let inv = st.markets.get_mut("cf").unwrap();
    inv.merged_shares = d("145");
    inv.realized = d("3.88");
    st.capital.realized += d("3.88");
    st.capital.available += d("3.88");
    assert!(st.capital.identity_ok());
    st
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

fn snap(cid: &str, now: i64) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: "g2".into(),
        title: "open market".into(),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        yes: bk("0.40", "0.42"),
        no: bk("0.57", "0.59"),
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: Decimal::ZERO,
        volatility: d("0.01"),
        liquidity_usd: d("50000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: Decimal::ZERO,
        tape_since: 0,
    }
}

fn run(st: &mut EngineState, c: &GdsmConfig, now: i64, snaps: &[MarketSnap]) {
    step(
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
}

fn clob(cid: &str, yes_winner: bool, no_winner: bool) -> serde_json::Value {
    json!({
        "condition_id": cid, "closed": true, "accepting_orders": false,
        "tokens": [
            {"outcome": "Yes", "winner": yes_winner, "price": if yes_winner {1} else {0}},
            {"outcome": "No", "winner": no_winner, "price": if no_winner {1} else {0}},
        ]
    })
}

/// What the sweep records: only a confirmed single winner.
fn winner_to_record(v: &MarketClosure) -> Option<Leg> {
    match v {
        MarketClosure::Closed { winner } => *winner,
        _ => None,
    }
}

#[test]
fn r01_resolved_yes_values_losing_no_shares_at_zero() {
    let st = ceasefire();
    let v = valuation(&st.markets["cf"], Leg::Yes);
    assert_eq!(v.redemption_value, Decimal::ZERO);
    assert_eq!(v.cost, d("18.15"));
    assert_eq!(v.valuation_pnl, d("-18.15"));
    assert_eq!(
        v.no_cost,
        d("18.15"),
        "acquisition cost preserved in the record"
    );
}

#[test]
fn r02_resolved_no_values_losing_yes_shares_at_zero() {
    let mut st = EngineState::new(d("10000"));
    holding(&mut st, "m", "80", "24", "0", "0");
    let v = valuation(&st.markets["m"], Leg::No);
    assert_eq!(v.redemption_value, Decimal::ZERO);
    assert_eq!(v.valuation_pnl, d("-24"));
}

#[test]
fn r03_winning_shares_are_valued_at_redemption() {
    let mut st = EngineState::new(d("10000"));
    holding(&mut st, "w", "0", "0", "50", "41");
    let v = valuation(&st.markets["w"], Leg::No);
    assert_eq!(v.redemption_value, d("50"));
    assert_eq!(v.valuation_pnl, d("9"));
    // A paired remainder: one side redeems, the other is worthless.
    holding(&mut st, "p", "10", "4", "10", "5.5");
    let v = valuation(&st.markets["p"], Leg::Yes);
    assert_eq!(v.redemption_value, d("10"));
    assert_eq!(v.valuation_pnl, d("0.5"));
}

#[test]
fn r04_unresolved_markets_keep_book_marks() {
    let c = cfg();
    let mut st = ceasefire();
    holding(&mut st, "open", "100", "40", "0", "0");
    let mut reference = st.clone();
    run(&mut st, &c, T0, &[snap("open", T0)]);
    run(&mut reference, &c, T0, &[snap("open", T0)]);
    assert_eq!(st.marks["open"], reference.marks["open"]);
    assert_eq!(
        st.marks["open"].mid_value,
        Some(d("41")),
        "mid 0.41 x 100 from the book"
    );
    assert!(
        st.marks["cf"].unavailable,
        "no resolution recorded: closed book stays unmarked"
    );
    assert_eq!(summary(&st), ResolutionSummary::default());
}

#[test]
fn r05_temporary_failures_and_missing_metadata_never_resolve() {
    for verdict in [
        classify_fetch("cf", Err("order book HTTP 404 Not Found".into())),
        classify_fetch("cf", Err("HTTP 503 Service Unavailable".into())),
        classify_fetch("cf", Err("timed out after 15s".into())),
        classify_clob_market(
            "cf",
            &json!({"condition_id": "cf", "closed": true, "accepting_orders": false}),
        ),
        classify_clob_market("cf", &clob("cf", false, false)),
        classify_clob_market("cf", &clob("cf", true, true)),
        classify_clob_market(
            "cf",
            &json!({"condition_id": "cf", "closed": true, "accepting_orders": true, "tokens": [{"outcome":"Yes","winner":true}]}),
        ),
        classify_clob_market("cf", &clob("other", true, false)),
        classify_clob_market("cf", &json!({"condition_id": "cf", "closed": false})),
    ] {
        assert_eq!(winner_to_record(&verdict), None, "{verdict:?}");
    }
    assert_eq!(
        winner_to_record(&classify_clob_market("cf", &clob("cf", true, false))),
        Some(Leg::Yes)
    );
    assert_eq!(
        winner_to_record(&classify_clob_market("cf", &clob("cf", false, true))),
        Some(Leg::No)
    );
}

#[test]
fn r06_engine_marks_the_resolved_position_and_leaves_the_cash_ledger_alone() {
    let c = cfg();
    let mut st = ceasefire();
    let capital_before = st.capital.clone();
    let inv_before = st.markets["cf"].clone();
    mark_market_closed(&mut st, "cf", T0);
    assert!(record_resolution(&mut st, "cf", Leg::Yes, "test", T0));
    run(&mut st, &c, T0 + 1, &[]);
    let mark = &st.marks["cf"];
    assert!(!mark.unavailable);
    assert_eq!(mark.mid_value, Some(Decimal::ZERO));
    assert_eq!(mark.executable_bid_value, Some(Decimal::ZERO));
    assert_eq!(
        st.capital, capital_before,
        "no cash moved, nothing realized"
    );
    assert_eq!(
        st.markets["cf"].no_shares, inv_before.no_shares,
        "position not deleted"
    );
    assert_eq!(
        st.markets["cf"].no_cost, inv_before.no_cost,
        "acquisition cost preserved"
    );
    assert_eq!(
        st.markets["cf"].merged_shares,
        d("145"),
        "merge history intact"
    );
    assert!(st.settle_keys.is_empty(), "no settlement");
}

#[test]
fn r07_repeated_runs_recognise_the_loss_exactly_once() {
    let c = cfg();
    let mut st = ceasefire();
    mark_market_closed(&mut st, "cf", T0);
    assert!(record_resolution(&mut st, "cf", Leg::Yes, "test", T0));
    let first = st.resolved_markets["cf"].clone();
    for i in 0..5 {
        assert!(!record_resolution(&mut st, "cf", Leg::Yes, "again", T0 + i));
        assert!(!record_resolution(
            &mut st,
            "cf",
            Leg::No,
            "conflicting",
            T0 + i
        ));
        run(&mut st, &c, T0 + 10 + i, &[]);
    }
    assert_eq!(st.resolved_markets["cf"], first, "first recognition stands");
    let m = crate::gdsm::metrics::compute(&st, &c, T0 + 100);
    assert_eq!(m.financial.resolution_valuation_pnl, d("-18.15"), "not 5 x");
    assert_eq!(m.financial.resolved_positions, 1);
    assert_eq!(summary(&st).valuation_pnl, d("-18.15"));
    let back: EngineState = serde_json::from_value(serde_json::to_value(&st).unwrap()).unwrap();
    assert_eq!(
        summary(&back).valuation_pnl,
        d("-18.15"),
        "same after a restart"
    );
}

#[test]
fn r08_capital_reconciles_exactly() {
    let c = cfg();
    let mut st = ceasefire();
    holding(&mut st, "open", "100", "40", "0", "0");
    mark_market_closed(&mut st, "cf", T0);
    record_resolution(&mut st, "cf", Leg::Yes, "test", T0);
    run(&mut st, &c, T0 + 1, &[snap("open", T0 + 1)]);
    let cap = &st.capital;
    assert_eq!(
        cap.available + cap.reserved + cap.invested,
        cap.bankroll + cap.realized
    );
    assert_eq!(cap.invested, d("58.15"), "invested stays at cost");
    let f = crate::gdsm::metrics::compute(&st, &c, T0 + 1).financial;
    assert_eq!(f.equity_at_cost, cap.equity());
    assert_eq!(f.valued_equity, cap.equity() - d("18.15"));
    assert_eq!(f.realized, d("3.88"), "resolution is not trading P&L");
    // Marked equity: cash + open market at mid (41) + resolved position at redemption (0).
    let cash = cap.available + cap.reserved;
    assert_eq!(f.marked_equity_mid, Some(cash + d("41")));
    // Unrealized = marked equity - cost equity: open market (41 - 40) plus resolution (-18.15).
    assert_eq!(f.unrealized_mid, Some(d("41") - d("58.15")));
    assert_eq!(
        f.unrealized_mid.unwrap() - f.resolution_valuation_pnl,
        d("41") - d("40"),
        "the open market's unrealized is unchanged by the resolution line"
    );
    let perf = crate::gdsm::analytics::operator_view(&st, &c, T0 + 1);
    assert_eq!(
        perf["performance"]["resolution_valuation_pnl"],
        json!("-18.15")
    );
}

#[test]
fn r09_a_flat_resolved_market_contributes_nothing() {
    let mut st = EngineState::new(d("10000"));
    holding(&mut st, "flat", "0", "0", "0", "0");
    mark_market_closed(&mut st, "flat", T0);
    assert!(record_resolution(&mut st, "flat", Leg::Yes, "test", T0));
    assert_eq!(summary(&st), ResolutionSummary::default());
    assert_eq!(valued_equity(&st), st.capital.equity());
}

#[test]
fn r10_old_states_without_the_field_load() {
    let mut old = serde_json::to_value(&EngineState::new(d("10000"))).unwrap();
    old.as_object_mut().unwrap().remove("resolved_markets");
    let loaded: EngineState = serde_json::from_value(old).unwrap();
    assert!(loaded.resolved_markets.is_empty());
}
