//! The paper fill model against the CTF Exchange's three match types (2026-12-19).
//!
//! A resting order is filled by a taker on its own token (COMPLEMENTARY: a buy against a
//! sell) and also by a taker on the other token of the market: two buys are matched by
//! minting a set (MINT: a NO buyer at `q` fills a YES bid at `1 − q` or more), and two
//! sells by merging one (MERGE: a NO seller at `q` fills a YES ask at `1 − q` or less).
//! The public tape has one row per match, the taker's, so a resting order sees the print
//! of the other leg mirrored (`mirror_print`). Every case is decided once per print and
//! per transaction; mirrored prints obey the same queue, price-time priority, placement
//! and cancel rules as direct ones.

use super::*;
use crate::gdsm::selection::fixtures::rich_snap;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn cfg() -> GdsmConfig {
    paper_10k()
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

/// A taker row as the Data API builds its id: `<tx>:<asset>:<price>:<size>:<ts>`.
fn tx_print(tx: &str, leg: Leg, price: &str, size: &str, ts: i64, aggressor: Aggressor) -> Print {
    print(
        &format!("{tx}:{leg:?}:{price}:{size}:{ts}"),
        leg,
        price,
        size,
        ts,
        aggressor,
    )
}

fn resting_on(
    state: &mut EngineState,
    id: &str,
    leg: Leg,
    limit: &str,
    shares: &str,
    ahead: &str,
    placed: i64,
) {
    let reserve = d(limit) * d(shares) * d("1.1");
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
    state.orders.iter().find(|o| o.id == id).unwrap()
}

fn filled(state: &EngineState) -> Decimal {
    state.orders.iter().map(|o| o.filled_shares).sum()
}

// ---- the mirror ------------------------------------------------------------------------

#[test]
fn m01_the_mirror_of_a_print_is_the_other_leg_at_the_complement_with_the_side_flipped() {
    let p = print("p", Leg::No, "0.58", "100", T0, Aggressor::Buy);
    let m = mirror_print(&p);
    assert_eq!((m.leg, m.price, m.size), (Leg::Yes, d("0.42"), d("100")));
    assert_eq!(m.aggressor, Aggressor::Sell);
    let unknown = print("u", Leg::No, "0.58", "100", T0, Aggressor::Unknown);
    assert_eq!(mirror_print(&unknown).aggressor, Aggressor::Unknown);
}

#[test]
fn m02_only_a_mint_or_a_merge_reaches_the_other_leg() {
    let bid = RestingOrder {
        id: "b".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: d("0.42"),
        ..Default::default()
    };
    let ask = RestingOrder {
        side: OrderSide::Sell,
        ..bid.clone()
    };
    let no_buy = print("a", Leg::No, "0.58", "10", T0, Aggressor::Buy);
    let no_sell = print("b", Leg::No, "0.58", "10", T0, Aggressor::Sell);
    let yes_sell = print("c", Leg::Yes, "0.42", "10", T0, Aggressor::Sell);
    assert_eq!(print_for_order(&no_buy, &bid).unwrap().1, MatchPath::Mint);
    assert!(
        print_for_order(&no_sell, &bid).is_none(),
        "a NO seller never fills a YES bid"
    );
    assert_eq!(print_for_order(&no_sell, &ask).unwrap().1, MatchPath::Merge);
    assert!(
        print_for_order(&no_buy, &ask).is_none(),
        "a NO buyer never fills a YES ask"
    );
    assert_eq!(
        print_for_order(&yes_sell, &bid).unwrap().1,
        MatchPath::Direct
    );
}

// ---- BUY orders --------------------------------------------------------------------------

#[test]
fn m03_a_no_buyer_fills_a_yes_bid_by_minting() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    // A taker buys 100 NO at 0.58: a YES bid at 0.42 is the other half of the set.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xa1",
            Leg::No,
            "0.58",
            "100",
            T0 + 3,
            Aggressor::Buy,
        )],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].shares, d("100"));
    assert_eq!(
        r.new_fills[0].price,
        d("0.42"),
        "a maker trades at its own limit"
    );
    assert_eq!(order(&st, "o1").status, OrderStatus::Filled);
    assert_eq!(st.stats.fills_mint, 1);
    assert_eq!(st.stats.fills_direct, 0);
    assert!(st.capital.identity_ok());
}

#[test]
fn m04_a_no_buyer_below_the_complement_does_not_reach_the_yes_bid() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    // 0.57 + 0.42 = 0.99: no set can be minted.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xa2",
            Leg::No,
            "0.57",
            "100",
            T0 + 3,
            Aggressor::Buy,
        )],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(filled(&st), zero());
}

#[test]
fn m05_a_mirrored_print_at_the_limit_waits_for_the_queue_like_a_direct_one() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "50", "100", T0);
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xa3",
            Leg::No,
            "0.58",
            "60",
            T0 + 3,
            Aggressor::Buy,
        )],
    );
    assert!(r.new_fills.is_empty(), "60 of the 100 ahead traded");
    assert_eq!(order(&st, "o1").queue_ahead, Some(d("40")));
    let r = deliver(
        &mut st,
        T0 + 9,
        vec![tx_print(
            "0xa4",
            Leg::No,
            "0.58",
            "70",
            T0 + 7,
            Aggressor::Buy,
        )],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(
        r.new_fills[0].shares,
        d("30"),
        "40 left ahead, 30 for the order"
    );
    assert_eq!(order(&st, "o1").status, OrderStatus::Partial);
}

#[test]
fn m06_one_print_is_shared_in_price_then_time_priority_never_overfilled() {
    let mut st = EngineState::new(d("10000"));
    // Two YES bids of ours and one NO bid of ours.
    resting_on(&mut st, "late", Leg::Yes, "0.42", "40", "0", T0 + 1);
    resting_on(&mut st, "high", Leg::Yes, "0.43", "40", "0", T0 + 2);
    resting_on(&mut st, "early", Leg::Yes, "0.42", "40", "0", T0);
    // A NO buyer of 60 at 0.60 reaches every YES bid at 0.40 or more.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xb1",
            Leg::No,
            "0.60",
            "60",
            T0 + 3,
            Aggressor::Buy,
        )],
    );
    let got: Vec<(String, Decimal)> = r
        .new_fills
        .iter()
        .map(|f| (f.order_id.clone(), f.shares))
        .collect();
    assert_eq!(
        got,
        vec![
            ("high".to_string(), d("40")),
            ("early".to_string(), d("20"))
        ],
        "the higher bid first, then the earlier of two at one price"
    );
    assert_eq!(filled(&st), d("60"), "never more than the print");
}

#[test]
fn m07_a_direct_seller_and_a_mint_buyer_share_nothing_and_each_fill_once() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![
            tx_print("0xc1", Leg::Yes, "0.42", "30", T0 + 2, Aggressor::Sell),
            tx_print("0xc2", Leg::No, "0.58", "30", T0 + 3, Aggressor::Buy),
        ],
    );
    assert_eq!(r.new_fills.len(), 2);
    assert_eq!(filled(&st), d("60"));
    assert_eq!((st.stats.fills_direct, st.stats.fills_mint), (1, 1));
}

#[test]
fn m08_one_transaction_seen_on_both_tokens_fills_an_order_once() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    // The same match delivered twice: as the NO taker's row and as a YES row (another
    // stream, or a maker row). One transaction, one fill.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![
            tx_print("0xd1", Leg::No, "0.58", "50", T0 + 3, Aggressor::Buy),
            tx_print("0xd1", Leg::Yes, "0.42", "50", T0 + 3, Aggressor::Sell),
        ],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(filled(&st), d("50"));
    assert_eq!(st.stats.prints_duplicate_tx, 1);
    // Delivered again on the next observation: still nothing new.
    let r = deliver(
        &mut st,
        T0 + 9,
        vec![tx_print(
            "0xd1",
            Leg::No,
            "0.58",
            "50",
            T0 + 3,
            Aggressor::Buy,
        )],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(filled(&st), d("50"));
}

#[test]
fn m09_a_mirrored_print_before_placement_or_after_the_cancel_never_fills() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print("0xe1", Leg::No, "0.58", "50", T0, Aggressor::Buy)],
    );
    assert!(r.new_fills.is_empty(), "same second as the placement");
    if let Some(o) = st.orders.iter_mut().find(|o| o.id == "o1") {
        o.status = OrderStatus::CancelPending;
        o.cancel_requested_ts = Some(T0 + 8);
        o.cancel_effective_ts = Some(T0 + 10);
    }
    let r = deliver(
        &mut st,
        T0 + 20,
        vec![
            tx_print("0xe2", Leg::No, "0.58", "20", T0 + 9, Aggressor::Buy),
            tx_print("0xe3", Leg::No, "0.58", "20", T0 + 11, Aggressor::Buy),
        ],
    );
    assert_eq!(
        r.new_fills.len(),
        1,
        "only the print before the cancel took effect"
    );
    assert_eq!(filled(&st), d("20"));
}

#[test]
fn m10_an_unknown_aggressor_on_the_other_leg_is_never_mirrored() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xf1",
            Leg::No,
            "0.60",
            "50",
            T0 + 3,
            Aggressor::Unknown,
        )],
    );
    assert!(r.new_fills.is_empty());
}

// ---- SELL orders -------------------------------------------------------------------------

#[test]
fn m11_a_no_seller_fills_a_yes_ask_by_merging() {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "c1-group", "fixture");
    inv.add(Leg::Yes, d("100"), d("40"), T0 - 100);
    inv.first_fill_ts = Some(T0 - 100);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("40");
    st.capital.invested += d("40");
    st.orders.push(RestingOrder {
        id: "ask".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Sell,
        limit: d("0.46"),
        original_shares: d("100"),
        status: OrderStatus::Open,
        placed_ts: T0,
        queue_ahead: Some(d("0")),
        queue_estimated: true,
        updated_at: T0,
        post_only: true,
        leg_role: OrderLegRole::HybridExit,
        ..Default::default()
    });
    // A taker sells 100 NO at 0.53: a YES ask at 0.46 is the other half of a set the
    // exchange merges (0.53 + 0.46 ≤ 1).
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xg1",
            Leg::No,
            "0.53",
            "100",
            T0 + 3,
            Aggressor::Sell,
        )],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].price, d("0.46"));
    assert_eq!(st.markets["c1"].yes_shares, zero());
    assert_eq!(st.stats.fills_merge_match, 1);
    assert!(st.capital.identity_ok());
    // A NO seller at 0.55 (0.55 + 0.46 > 1) would not have reached it.
    let ask = RestingOrder {
        id: "x".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Sell,
        limit: d("0.46"),
        ..Default::default()
    };
    let (seen, _) = print_for_order(
        &print("n", Leg::No, "0.55", "10", T0, Aggressor::Sell),
        &ask,
    )
    .unwrap();
    assert!(
        seen.price < ask.limit,
        "seen as a YES buyer at 0.45, below the ask"
    );
}

// ---- the flow model -----------------------------------------------------------------------

#[test]
fn m12_a_leg_without_prints_of_its_own_sees_the_mirrored_flow() {
    let mut snap = frame(T0, vec![]);
    snap.trades = vec![
        print("a", Leg::No, "0.58", "10", T0 - 10, Aggressor::Buy),
        print("b", Leg::No, "0.60", "10", T0 - 5, Aggressor::Unknown),
    ];
    let yes = crate::gdsm::maker_quote::leg_prints(&snap, Leg::Yes);
    assert_eq!(yes.len(), 1, "the unknown side is not mirrored");
    assert_eq!(yes[0].aggressor, Aggressor::Sell);
    assert_eq!(yes[0].price, d("0.42"));
    let no = crate::gdsm::maker_quote::leg_prints(&snap, Leg::No);
    assert_eq!(no.len(), 2, "its own prints, whatever their side");
}

// ---- sweep averages and one taker per transaction (2026-12-19) ----------------------------

#[test]
fn m13_a_sweep_average_through_the_bid_fills_only_past_the_queue() {
    let mut st = EngineState::new(d("10000"));
    // 100 shares displayed at or above our 0.50 when the bid was placed.
    resting_on(&mut st, "o1", Leg::Yes, "0.50", "100", "100", T0);
    // A seller of 150 that swept 0.51 and 0.50 down to 0.48: the Data API reports one row
    // at the volume-weighted 0.493, a price between ticks. It proves the sweep crossed 0.50,
    // not that 150 shares traded there: the queue ahead goes first.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xs1",
            Leg::Yes,
            "0.493",
            "150",
            T0 + 3,
            Aggressor::Sell,
        )],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(filled(&st), d("50"), "not the whole 100 of a trade-through");
    assert_eq!(r.new_fills[0].quality, FillQuality::EstimatedQueue);
    assert_eq!(st.stats.prints_sweep_average, 1);
}

#[test]
fn m14_a_sweep_average_that_does_not_cross_the_bid_fills_nothing() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.50", "100", "0", T0);
    // Average 0.505: the sweep may have stopped at 0.51, above our bid.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xs2",
            Leg::Yes,
            "0.505",
            "500",
            T0 + 3,
            Aggressor::Sell,
        )],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(filled(&st), zero());
}

#[test]
fn m15_float_noise_on_a_tick_is_that_tick() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.50", "100", "100", T0);
    // 0.4999999 is the API's float for 0.50: a print at our limit, not through it.
    deliver(
        &mut st,
        T0 + 5,
        vec![tx_print(
            "0xs3",
            Leg::Yes,
            "0.4999999",
            "150",
            T0 + 3,
            Aggressor::Sell,
        )],
    );
    assert_eq!(filled(&st), d("50"));
    assert_eq!(st.stats.prints_sweep_average, 0);
}

#[test]
fn m16_rows_of_one_transaction_share_one_taker_size_across_orders() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    resting_on(&mut st, "o2", Leg::Yes, "0.41", "100", "0", T0);
    // One taker sold 100 YES at 0.40. The same transaction arrives again as its NO row
    // (the mirror). The first row fills o1; the second must not hand o2 another 100.
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![
            tx_print("0xs4", Leg::Yes, "0.40", "100", T0 + 3, Aggressor::Sell),
            tx_print("0xs4", Leg::No, "0.60", "100", T0 + 3, Aggressor::Buy),
        ],
    );
    assert_eq!(r.new_fills.len(), 1, "{:?}", r.new_fills);
    assert_eq!(filled(&st), d("100"));
    assert_eq!(order(&st, "o1").filled_shares, d("100"));
    assert_eq!(order(&st, "o2").filled_shares, zero());
}

#[test]
fn m17_two_takers_in_two_transactions_each_fill() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.42", "100", "0", T0);
    // Two separate taker orders (two transactions) of 40 each: both fill, 80 in all.
    deliver(
        &mut st,
        T0 + 5,
        vec![
            tx_print("0xs5", Leg::Yes, "0.41", "40", T0 + 3, Aggressor::Sell),
            tx_print("0xs6", Leg::No, "0.59", "40", T0 + 4, Aggressor::Buy),
        ],
    );
    assert_eq!(filled(&st), d("80"));
}

#[test]
fn m18_a_print_without_a_transaction_is_judged_at_its_own_price() {
    let mut st = EngineState::new(d("10000"));
    resting_on(&mut st, "o1", Leg::Yes, "0.50", "100", "100", T0);
    // A socket or replay print (no transaction in its id) carries one match's price, here
    // with a replay's configured slippage: below the bid, it trades through it.
    deliver(
        &mut st,
        T0 + 5,
        vec![print(
            "ws-1",
            Leg::Yes,
            "0.4905",
            "150",
            T0 + 3,
            Aggressor::Sell,
        )],
    );
    assert_eq!(filled(&st), d("100"));
    assert_eq!(st.stats.prints_sweep_average, 0);
}
