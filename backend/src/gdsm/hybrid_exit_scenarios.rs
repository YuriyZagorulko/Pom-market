//! Hybrid exit (SELL / MERGE / HOLD): decision, order, safety and persistence tests.
//!
//! A child module of `engine`. Everything runs in memory through `step`: no database, no
//! network, no worker. The books and prints are scripted; the tests prove the mechanics
//! and the financial invariants, not a market return.

use super::*;
use crate::gdsm::hybrid_exit::{
    self, buy_claims, sell_claims, ExitAction, ExitMode, HybridExitConfig, LossExitConfig,
};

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

fn mk(now: i64, yes: (&str, &str), no: (&str, &str)) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "g1".into(),
        title: "Hybrid exit fixture".into(),
        yes_token: "c1-yes".into(),
        no_token: "c1-no".into(),
        yes: bk(yes.0, yes.1),
        no: bk(no.0, no.1),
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

/// Hold-first with fixed wide caps and the hybrid exit at its defaults.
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
    c.late_print_grace_secs = 0;
    c.hybrid_exit = HybridExitConfig::default();
    // The scripted books carry no trade flow, so the entry engine opens nothing: these
    // scenarios are about the exit from a position that is already held. A scenario
    // about re-entry switches the entry back on (`entering`).
    c.maker_quoting.refuse_negative_ev = true;
    c
}

/// `c` with first purchases allowed on a book without flow.
fn entering(c: &GdsmConfig) -> GdsmConfig {
    let mut c = c.clone();
    c.maker_quoting.refuse_negative_ev = false;
    c
}

fn with(c: &GdsmConfig, f: impl FnOnce(&mut HybridExitConfig)) -> GdsmConfig {
    let mut c = c.clone();
    f(&mut c.hybrid_exit);
    c
}

fn loss(sell: bool, merge: bool) -> LossExitConfig {
    LossExitConfig {
        allow_sell: sell,
        allow_merge: merge,
        max_loss_pct: d("0.2"),
        loss_budget_usd: d("100"),
        near_resolution_secs: Some(2 * DAY),
        exposure_pressure_pct: None,
    }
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

fn run(state: &mut EngineState, c: &GdsmConfig, now: i64, snap: MarketSnap) -> StepReport {
    let report = step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: c,
            snaps: &[snap],
        },
    );
    assert!(state.capital.identity_ok(), "capital identity at {now}");
    assert_claims(state);
    report
}

/// `shares` of YES bought for `cost`.
fn held(shares: &str, cost: &str) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "Hybrid exit fixture");
    inv.add(Leg::Yes, d(shares), d(cost), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d(cost);
    st.capital.invested += d(cost);
    st
}

/// The share invariant: asks on the held leg plus bids on the missing leg never claim
/// more than is unpaired, and the two legs are never both in excess.
fn assert_claims(st: &EngineState) {
    for (cid, inv) in &st.markets {
        for leg in [Leg::Yes, Leg::No] {
            let unpaired = inv.unpaired(leg);
            let asks = sell_claims(st, cid, leg);
            if asks > zero() {
                let bids = buy_claims(st, cid, leg.other());
                assert!(
                    asks + bids <= unpaired + d("0.0000001"),
                    "{cid} {leg:?}: asks {asks} + opposite bids {bids} exceed unpaired {unpaired}"
                );
            }
        }
    }
}

fn asks(st: &EngineState) -> Vec<RestingOrder> {
    st.orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell && o.live())
        .cloned()
        .collect()
}

fn resting_asks(st: &EngineState) -> Vec<RestingOrder> {
    asks(st)
        .into_iter()
        .filter(|o| o.status != OrderStatus::CancelPending)
        .collect()
}

fn bids(st: &EngineState, leg: Leg) -> Vec<RestingOrder> {
    st.orders
        .iter()
        .filter(|o| o.side == OrderSide::Buy && o.leg == leg && o.live())
        .cloned()
        .collect()
}

fn resting_bids(st: &EngineState, leg: Leg) -> Vec<RestingOrder> {
    bids(st, leg)
        .into_iter()
        .filter(|o| o.status != OrderStatus::CancelPending)
        .collect()
}

fn decision(st: &EngineState) -> hybrid_exit::ExitDecision {
    st.markets["c1"]
        .hybrid
        .as_ref()
        .and_then(|m| m.decision.clone())
        .expect("hybrid decision")
}

// =====================================================================================
// Decision
// =====================================================================================

#[test]
fn h1_a_profitable_ask_is_chosen_on_a_tie_and_its_fill_books_the_profit() {
    let c = cfg();
    let mut st = held("100", "40");
    // Mirrored books: an ask at 0.46 and a NO bid at 0.54 both net 0.46 per share.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let dn = decision(&st);
    assert_eq!((dn.action, dn.mode), (ExitAction::Sell, ExitMode::Profit));
    assert_eq!(dn.sell.as_ref().unwrap().net_per_share, d("0.46"));
    assert_eq!(dn.merge.as_ref().unwrap().net_per_share, d("0.46"));
    assert_eq!(dn.merge.as_ref().unwrap().capital_per_share, d("0.54"));
    let a = resting_asks(&st);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].limit, d("0.46"));
    assert_eq!(a[0].original_shares, d("100"));
    assert_eq!(a[0].leg_role, OrderLegRole::HybridExit);
    assert!(a[0].post_only);
    assert_eq!(
        a[0].queue_ahead,
        Some(d("5000")),
        "joined behind the displayed ask"
    );
    assert!(
        bids(&st, Leg::No).is_empty(),
        "the sold shares are not bid for"
    );
    assert!(
        bids(&st, Leg::Yes).is_empty(),
        "the held leg is never bought again"
    );

    // A buyer lifts through the ask: a maker fill at the ask's own limit.
    let mut s = mk(T0 + 20, ("0.45", "0.47"), ("0.53", "0.55"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.47",
        "100",
        T0 + 20,
        Aggressor::Buy,
    )];
    let r = run(&mut st, &c, T0 + 20, s);
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].price, d("0.46"));
    let inv = &st.markets["c1"];
    assert_eq!(inv.yes_shares, zero());
    assert_eq!(inv.realized, d("6"));
    assert_eq!(st.capital.realized, d("6"));
    assert_eq!(st.capital.invested, zero());
    assert_eq!(st.hybrid.stats.profit_sell_fills, 1);
    assert_eq!(st.hybrid.stats.profit_sell_pnl, d("6"));
    assert_eq!(st.hybrid.loss_spent_usd, zero());
    let exit = inv.hybrid.as_ref().unwrap().last_exit.clone().unwrap();
    assert_eq!((exit.leg, exit.price), (Leg::Yes, d("0.46")));
    assert!(asks(&st).is_empty());
}

#[test]
fn h2_the_second_leg_is_chosen_when_it_nets_more_and_then_merges() {
    let c = cfg();
    let mut st = held("100", "40");
    // The NO bid is at 0.50: completing nets 0.50 per share, an ask at 0.46 nets 0.46.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    let dn = decision(&st);
    assert_eq!((dn.action, dn.mode), (ExitAction::Merge, ExitMode::Profit));
    assert!(asks(&st).is_empty());
    let b = resting_bids(&st, Leg::No);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].limit, d("0.50"));
    assert_eq!(b[0].original_shares, d("100"));

    let mut s = mk(T0 + 20, ("0.44", "0.46"), ("0.50", "0.56"));
    s.trades = vec![print(
        "p1",
        Leg::No,
        "0.49",
        "100",
        T0 + 20,
        Aggressor::Sell,
    )];
    let r = run(&mut st, &c, T0 + 20, s);
    assert_eq!(r.new_merges.len(), 1);
    assert_eq!(r.new_merges[0].pnl, d("10"));
    assert_eq!(st.hybrid.stats.loss_merges, 0);
    assert!(asks(&st).is_empty() && bids(&st, Leg::No).is_empty());
}

#[test]
fn h3_under_water_the_position_is_held_and_only_a_take_profit_ask_rests() {
    let c = cfg();
    let mut st = held("100", "40");
    // Ask 0.38 is below the floor 0.42; the NO touch 0.62 is above the cap 0.58.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.36", "0.38"), ("0.62", "0.64")),
    );
    let dn = decision(&st);
    assert_eq!((dn.action, dn.mode), (ExitAction::Hold, ExitMode::Profit));
    assert!(!dn.sell.as_ref().unwrap().eligible && !dn.merge.as_ref().unwrap().eligible);
    let a = resting_asks(&st);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].limit, d("0.42"), "avg 0.40 + max(0.02, 2% of 0.40)");
    assert_eq!(a[0].leg_role, OrderLegRole::HybridExit);
    assert!(bids(&st, Leg::No).is_empty());

    // Without the take-profit ask nothing rests at all.
    let off = with(&c, |h| h.rest_take_profit = false);
    let mut st = held("100", "40");
    run(
        &mut st,
        &off,
        T0 + 10,
        mk(T0 + 10, ("0.36", "0.38"), ("0.62", "0.64")),
    );
    assert_eq!(decision(&st).action, ExitAction::Hold);
    assert!(asks(&st).is_empty() && bids(&st, Leg::No).is_empty());
}

#[test]
fn h4_the_profit_floor_is_the_larger_of_the_two_minimums_after_fees() {
    let c = with(&cfg(), |h| {
        h.min_profit_per_share = d("0.01");
        h.min_profit_roi = d("0.10");
    });
    let mut st = held("100", "40");
    // 10% of 0.40 is 0.04: 0.43 is not enough, 0.44 is.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.41", "0.43"), ("0.62", "0.64")),
    );
    assert_eq!(decision(&st).action, ExitAction::Hold);
    assert_eq!(resting_asks(&st)[0].limit, d("0.44"));

    let mut fee = c.clone();
    fee.fee_bps = 100;
    let mut st = held("100", "40");
    run(
        &mut st,
        &fee,
        T0 + 10,
        mk(T0 + 10, ("0.41", "0.43"), ("0.62", "0.64")),
    );
    // 0.44 / 0.99 = 0.4444…, on the tick 0.45: the fee is paid by the price, not the floor.
    assert_eq!(resting_asks(&st)[0].limit, d("0.45"));
}

#[test]
fn h6_a_resting_second_leg_is_not_withdrawn_for_an_ask_of_equal_value() {
    let c = cfg();
    let mut st = held("100", "40");
    // The second leg is clearly better and rests.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    let id = resting_bids(&st, Leg::No)[0].id.clone();
    // The books now mirror: an ask would net the same. The bid stays, no ask is added.
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.48", "0.50"), ("0.50", "0.52")),
    );
    assert_eq!(decision(&st).action, ExitAction::Merge);
    assert_eq!(resting_bids(&st, Leg::No)[0].id, id);
    assert!(asks(&st).is_empty());
}

#[test]
fn h5_a_route_is_kept_while_the_other_is_not_better_by_a_tick() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Sell);
    let id = resting_asks(&st)[0].id.clone();
    // The NO bid slips one tick: MERGE nets 0.47 against 0.46. Not enough to switch.
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.44", "0.46"), ("0.53", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Sell);
    assert_eq!(resting_asks(&st)[0].id, id, "the ask is not churned");
    // Three ticks: the second leg is clearly better.
    run(
        &mut st,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.44", "0.46"), ("0.51", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Merge);
    assert!(resting_asks(&st).is_empty());
}

// =====================================================================================
// Shares are claimed once
// =====================================================================================

#[test]
fn s1_a_bid_waits_until_the_withdrawn_ask_can_no_longer_fill() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let ask = resting_asks(&st)[0].id.clone();
    // MERGE becomes clearly better: the ask is withdrawn, and while its cancel is pending
    // no second leg is placed for the same shares.
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Merge);
    let pending = asks(&st);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].status, OrderStatus::CancelPending);
    assert!(bids(&st, Leg::No).is_empty());

    // A print inside the cancel delay still fills the ask: the shares are sold, once.
    let mut s = mk(T0 + 21, ("0.44", "0.46"), ("0.50", "0.56"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.47",
        "100",
        T0 + 21,
        Aggressor::Buy,
    )];
    let r = run(&mut st, &c, T0 + 21, s);
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].order_id, ask);
    assert_eq!(st.markets["c1"].yes_shares, zero());
    assert_eq!(st.markets["c1"].no_shares, zero());
    run(
        &mut st,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    assert!(
        bids(&st, Leg::No).is_empty(),
        "nothing is left to complete: no opposite position is opened"
    );
}

#[test]
fn s2_when_the_ask_is_gone_unfilled_the_second_leg_takes_the_shares() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    assert!(bids(&st, Leg::No).is_empty());
    run(
        &mut st,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    assert!(asks(&st).is_empty(), "the cancel is effective");
    let b = resting_bids(&st, Leg::No);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].original_shares, d("100"));
}

#[test]
fn s3_an_ask_waits_until_the_withdrawn_bid_can_no_longer_fill() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    let bid = resting_bids(&st, Leg::No)[0].id.clone();
    // The ask side improves well above what the bid can net: SELL.
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.53", "0.55"), ("0.50", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Sell);
    assert_eq!(bids(&st, Leg::No)[0].status, OrderStatus::CancelPending);
    assert!(asks(&st).is_empty(), "the bid can still fill: no ask yet");

    // The bid fills inside its cancel delay: the pair is merged and nothing is sold.
    let mut s = mk(T0 + 21, ("0.53", "0.55"), ("0.50", "0.56"));
    s.trades = vec![print(
        "p1",
        Leg::No,
        "0.49",
        "100",
        T0 + 21,
        Aggressor::Sell,
    )];
    let r = run(&mut st, &c, T0 + 21, s);
    assert_eq!(r.new_fills[0].order_id, bid);
    assert_eq!(r.new_merges.len(), 1);
    run(
        &mut st,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.53", "0.55"), ("0.50", "0.56")),
    );
    assert!(asks(&st).is_empty(), "no shares are left to sell");
    assert_eq!(st.markets["c1"].yes_shares, zero());
    assert_eq!(st.markets["c1"].no_shares, zero());
}

#[test]
fn s4_a_partial_fill_of_the_withdrawn_bid_leaves_only_the_rest_for_the_ask() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.53", "0.55"), ("0.50", "0.56")),
    );
    let mut s = mk(T0 + 21, ("0.53", "0.55"), ("0.50", "0.56"));
    s.trades = vec![print("p1", Leg::No, "0.49", "30", T0 + 21, Aggressor::Sell)];
    let r = run(&mut st, &c, T0 + 21, s);
    assert_eq!(r.new_merges[0].shares, d("30"));
    run(
        &mut st,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.53", "0.55"), ("0.50", "0.56")),
    );
    let a = resting_asks(&st);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].original_shares, d("70"));
    assert_eq!(st.markets["c1"].yes_shares, d("70"));
}

#[test]
fn s5_a_partial_sale_offers_a_fraction_and_the_rest_goes_to_the_second_leg() {
    let c = with(&cfg(), |h| h.sell_fraction = d("0.4"));
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let a = resting_asks(&st);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].original_shares, d("40"));
    let b = resting_bids(&st, Leg::No);
    assert_eq!(b.len(), 1, "the other 60 shares may be completed");
    assert_eq!(b[0].original_shares, d("60"));

    // 25 of the 40 are bought: the ask keeps its remainder, the bid its 60.
    let mut s = mk(T0 + 20, ("0.44", "0.46"), ("0.54", "0.56"));
    s.trades = vec![print("p1", Leg::Yes, "0.47", "25", T0 + 20, Aggressor::Buy)];
    run(&mut st, &c, T0 + 20, s);
    assert_eq!(st.markets["c1"].yes_shares, d("75"));
    assert_eq!(asks(&st)[0].remaining(), d("15"));
    assert_eq!(st.hybrid.stats.profit_sell_shares, d("25"));
    assert_eq!(
        st.markets["c1"].avg(Leg::Yes),
        d("0.40"),
        "the cost basis is unchanged"
    );
}

#[test]
fn s6_a_remainder_too_small_to_trade_is_sold_with_the_rest() {
    let c = with(&cfg(), |h| h.sell_fraction = d("0.97"));
    let mut st = held("100", "40");
    st.venue_min_order.insert("c1:yes".into(), d("5"));
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    assert_eq!(
        resting_asks(&st)[0].original_shares,
        d("100"),
        "3 shares are below the venue minimum of 5"
    );
}

#[test]
fn s7_a_scripted_storm_of_books_and_prints_never_double_claims_or_flips_the_position() {
    for (name, c) in [
        ("profit", with(&cfg(), |h| h.sell_fraction = d("0.5"))),
        (
            "loss",
            with(&cfg(), |h| {
                h.sell_fraction = d("0.5");
                let mut l = loss(true, true);
                l.near_resolution_secs = Some(90 * DAY);
                h.loss_exit = Some(l);
            }),
        ),
    ] {
        let mut st = held("200", "80");
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut sold_at_loss_in_profit_mode = false;
        for i in 0..400 {
            let now = T0 + 10 + i * 3;
            let yes_bid = 30 + next(25) as i64;
            let spread = 1 + next(3) as i64;
            let no_skew = next(5) as i64;
            let px = |c: i64| format!("0.{c:02}");
            let yes = (px(yes_bid), px(yes_bid + spread));
            let no = (px(100 - yes_bid - spread - no_skew), px(100 - yes_bid));
            let mut s = mk(now, (&yes.0, &yes.1), (&no.0, &no.1));
            let mut trades = vec![];
            if next(3) == 0 {
                trades.push(print(
                    &format!("{name}-y{i}"),
                    Leg::Yes,
                    &px(yes_bid + spread + next(3) as i64),
                    &format!("{}", 5 + next(60)),
                    now,
                    Aggressor::Buy,
                ));
            }
            if next(3) == 0 {
                trades.push(print(
                    &format!("{name}-n{i}"),
                    Leg::No,
                    &px((100 - yes_bid - spread - no_skew - next(3) as i64).max(1)),
                    &format!("{}", 5 + next(60)),
                    now,
                    Aggressor::Sell,
                ));
            }
            s.trades = trades;
            let r = run(&mut st, &c, now, s);
            let inv = &st.markets["c1"];
            if inv.yes_shares <= zero() && inv.no_shares <= zero() {
                // Fully closed. What follows is a new entry, which other suites cover.
                break;
            }
            assert!(
                inv.no_shares <= inv.yes_shares + d("0.0000001"),
                "{name} step {i}: an opposite position appeared: yes {} no {}",
                inv.yes_shares,
                inv.no_shares
            );
            assert!(inv.yes_shares >= zero() && inv.no_shares >= zero());
            assert!(
                bids(&st, Leg::Yes).is_empty(),
                "{name}: the held leg was bid"
            );
            for f in &r.new_fills {
                let o = st.orders.iter().find(|o| o.id == f.order_id);
                if o.is_some_and(|o| o.leg_role == OrderLegRole::HybridExit) && f.price <= d("0.40")
                {
                    sold_at_loss_in_profit_mode = true;
                }
            }
        }
        assert!(
            !sold_at_loss_in_profit_mode,
            "{name}: a profit ask sold below cost"
        );
        let inv = &st.markets["c1"];
        let closed = d("200") - inv.yes_shares;
        assert!(closed > zero(), "{name}: the storm closed nothing");
        assert!(st.hybrid.stats.profit_sell_pnl >= zero());
        if name == "profit" {
            assert_eq!(st.hybrid.loss_spent_usd, zero());
            assert_eq!(
                st.hybrid.stats.loss_sell_fills + st.hybrid.stats.loss_merges,
                0
            );
            assert!(st.capital.realized > zero());
        } else {
            assert!(
                st.hybrid.loss_spent_usd <= d("100"),
                "the loss budget holds"
            );
        }
    }
}

// =====================================================================================
// Re-entry
// =====================================================================================

#[test]
fn e1_a_new_first_leg_on_the_sold_outcome_waits_and_must_be_cheaper() {
    let c = with(&cfg(), |h| {
        h.reentry_cooldown_secs = 600;
        h.reentry_below_exit_secs = 3600;
    });
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let mut s = mk(T0 + 20, ("0.45", "0.47"), ("0.53", "0.55"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.47",
        "100",
        T0 + 20,
        Aggressor::Buy,
    )];
    run(&mut st, &c, T0 + 20, s);
    let refusal = |now: i64, leg: Leg, limit: &str| {
        hybrid_exit::reentry_refusal(&c, &st, "c1", leg, d(limit), now).map(|r| r.0)
    };
    assert_eq!(
        refusal(T0 + 100, Leg::Yes, "0.30"),
        Some(hybrid_exit::REJECT_QUOTE_REENTRY_COOLDOWN)
    );
    assert_eq!(
        refusal(T0 + 700, Leg::Yes, "0.46"),
        Some(hybrid_exit::REJECT_QUOTE_REENTRY_ABOVE_EXIT)
    );
    assert_eq!(refusal(T0 + 700, Leg::Yes, "0.45"), None);
    assert_eq!(
        refusal(T0 + 100, Leg::No, "0.50"),
        None,
        "the other outcome is free"
    );
    assert_eq!(
        refusal(T0 + 4000, Leg::Yes, "0.60"),
        None,
        "the window has passed"
    );
    // With no rule configured nothing is refused.
    assert_eq!(
        hybrid_exit::reentry_refusal(&cfg(), &st, "c1", Leg::Yes, d("0.60"), T0 + 21),
        None
    );
}

#[test]
fn e2_after_a_full_exit_the_market_can_be_entered_again() {
    let c = entering(&cfg());
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let mut s = mk(T0 + 20, ("0.45", "0.47"), ("0.53", "0.55"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.47",
        "100",
        T0 + 20,
        Aggressor::Buy,
    )];
    run(&mut st, &c, T0 + 20, s);
    assert_eq!(
        st.capital.available + st.capital.reserved,
        d("10006"),
        "the capital is back with the profit"
    );
    let mut placed = false;
    for i in 0..5 {
        let now = T0 + 30 + i * 10;
        run(
            &mut st,
            &c,
            now,
            mk(now, ("0.44", "0.46"), ("0.52", "0.54")),
        );
        placed |= st
            .orders
            .iter()
            .any(|o| o.side == OrderSide::Buy && o.live());
    }
    assert!(placed, "a new first leg is quoted after the exit");
    assert!(asks(&st).is_empty());
}

// =====================================================================================
// Loss exits (research only)
// =====================================================================================

fn near_end(now: i64, yes: (&str, &str), no: (&str, &str)) -> MarketSnap {
    let mut s = mk(now, yes, no);
    s.end_ts = now + DAY;
    s
}

#[test]
fn l1_without_the_research_setting_a_loss_is_never_closed() {
    let c = cfg();
    let mut st = held("100", "40");
    for i in 0..20 {
        let now = T0 + 10 + i * 5;
        let mut s = near_end(now, ("0.34", "0.36"), ("0.62", "0.66"));
        s.trades = vec![
            print(
                &format!("y{i}"),
                Leg::Yes,
                "0.37",
                "50",
                now,
                Aggressor::Buy,
            ),
            print(
                &format!("n{i}"),
                Leg::No,
                "0.61",
                "50",
                now,
                Aggressor::Sell,
            ),
        ];
        run(&mut st, &c, now, s);
    }
    assert_eq!(st.markets["c1"].yes_shares, d("100"));
    assert_eq!(st.markets["c1"].no_shares, zero());
    assert_eq!(st.capital.realized, zero());
    assert!(resting_asks(&st).iter().all(|o| o.limit >= d("0.42")));
    assert!(bids(&st, Leg::No).is_empty());
}

#[test]
fn l2_a_loss_needs_a_risk_reason_not_a_price_or_an_age() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(true, true)));
    let mut st = held("100", "40");
    // 30 days later and 15% under water, but the market is 30 days from its end.
    let now = T0 + 30 * DAY;
    run(
        &mut st,
        &c,
        now,
        mk(now, ("0.32", "0.34"), ("0.64", "0.68")),
    );
    let dn = decision(&st);
    assert_eq!((dn.action, dn.mode), (ExitAction::Hold, ExitMode::Profit));
    assert!(dn.risk_reason.is_none());
    assert!(resting_asks(&st).iter().all(|o| o.limit >= d("0.42")));
    assert!(bids(&st, Leg::No).is_empty());
    assert!(st.markets["c1"]
        .hybrid
        .as_ref()
        .unwrap()
        .loss_grant
        .is_none());
}

#[test]
fn l3_a_loss_sale_near_the_end_is_a_maker_ask_inside_the_loss_bound() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(true, false)));
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    let dn = decision(&st);
    assert_eq!(
        (dn.action, dn.mode),
        (ExitAction::Sell, ExitMode::LossReduction)
    );
    assert!(dn.risk_reason.as_deref().unwrap().contains("market ends"));
    let a = resting_asks(&st);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].limit, d("0.36"));
    assert_eq!(a[0].leg_role, OrderLegRole::HybridLossExit);
    assert!(a[0].limit > d("0.34"), "never crosses the bid");

    let mut s = near_end(T0 + 20, ("0.34", "0.36"), ("0.62", "0.66"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.37",
        "100",
        T0 + 20,
        Aggressor::Buy,
    )];
    run(&mut st, &c, T0 + 20, s);
    assert_eq!(st.markets["c1"].yes_shares, zero());
    assert_eq!(st.capital.realized, d("-4"));
    assert_eq!(st.hybrid.loss_spent_usd, d("4"));
    assert_eq!(st.hybrid.stats.loss_sell_pnl, d("-4"));
    assert_eq!(st.hybrid.stats.profit_sell_fills, 0);

    // Deeper than the bound (20% of 0.40): no loss ask, the position is held.
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.29", "0.31"), ("0.67", "0.71")),
    );
    assert_eq!(decision(&st).action, ExitAction::Hold);
    assert!(resting_asks(&st)
        .iter()
        .all(|o| o.leg_role == OrderLegRole::HybridExit));
}

#[test]
fn l4_a_loss_merge_near_the_end_completes_the_pair_above_one_dollar_under_a_grant() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(false, true)));
    let mut st = held("100", "40");
    // NO touch 0.62: pair 1.02, above the normal cap 0.58 and inside the grant 1.08.
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    let dn = decision(&st);
    assert_eq!(
        (dn.action, dn.mode),
        (ExitAction::Merge, ExitMode::LossReduction)
    );
    let grant = st.markets["c1"]
        .hybrid
        .as_ref()
        .unwrap()
        .loss_grant
        .clone()
        .unwrap();
    assert_eq!(grant.max_pair_cost, d("1.08"));
    let b = resting_bids(&st, Leg::No);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].limit, d("0.62"));
    assert!(asks(&st).is_empty());

    let mut s = near_end(T0 + 20, ("0.34", "0.36"), ("0.62", "0.66"));
    s.trades = vec![print(
        "p1",
        Leg::No,
        "0.61",
        "100",
        T0 + 20,
        Aggressor::Sell,
    )];
    let r = run(&mut st, &c, T0 + 20, s);
    assert_eq!(
        r.new_merges.len(),
        1,
        "the pair above $1 is merged under the grant"
    );
    assert_eq!(r.new_merges[0].pnl, d("-2"));
    assert_eq!(st.hybrid.loss_spent_usd, d("2"));
    assert_eq!(st.hybrid.stats.loss_merges, 1);
    assert_eq!(st.markets["c1"].yes_shares, zero());
    assert_eq!(st.markets["c1"].no_shares, zero());
    run(
        &mut st,
        &c,
        T0 + 30,
        near_end(T0 + 30, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert!(st.markets["c1"]
        .hybrid
        .as_ref()
        .unwrap()
        .loss_grant
        .is_none());
}

#[test]
fn l5_the_grant_does_not_leak_to_another_market_or_past_its_reason() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(false, true)));
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert_eq!(resting_bids(&st, Leg::No).len(), 1);
    assert!(hybrid_exit::effective_config(&st, &c, "c1").is_some());
    assert!(hybrid_exit::effective_config(&st, &c, "c2").is_none());
    // The end date moves away (the risk reason is gone): the bid above the cap is withdrawn.
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert_eq!(decision(&st).action, ExitAction::Hold);
    assert!(resting_bids(&st, Leg::No).is_empty());
    // While its cancel is pending the grant stays, so a late fill can still be merged.
    assert!(st.markets["c1"]
        .hybrid
        .as_ref()
        .unwrap()
        .loss_grant
        .is_some());
    let mut s = mk(T0 + 21, ("0.34", "0.36"), ("0.62", "0.66"));
    s.trades = vec![print("p1", Leg::No, "0.61", "40", T0 + 21, Aggressor::Sell)];
    let r = run(&mut st, &c, T0 + 21, s);
    assert_eq!(r.new_merges.len(), 1);
    assert_eq!(r.new_merges[0].shares, d("40"));
    run(
        &mut st,
        &c,
        T0 + 40,
        mk(T0 + 40, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert!(st.markets["c1"]
        .hybrid
        .as_ref()
        .unwrap()
        .loss_grant
        .is_none());
    assert_eq!(
        st.markets["c1"].paired(),
        zero(),
        "no pair above $1 is left unmerged"
    );
}

#[test]
fn l6_the_better_loss_route_wins_and_the_budget_bounds_the_size() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(true, true)));
    let mut st = held("100", "40");
    // Ask 0.36 nets 0.36; the NO bid 0.62 nets 0.38.
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert_eq!(decision(&st).action, ExitAction::Merge);

    // A budget of $1 at 4 cents a share covers 25 shares.
    let tight = with(&cfg(), |h| {
        let mut l = loss(true, false);
        l.loss_budget_usd = d("1");
        h.loss_exit = Some(l);
    });
    let mut st = held("100", "40");
    run(
        &mut st,
        &tight,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert_eq!(resting_asks(&st)[0].original_shares, d("25"));
    let mut s = near_end(T0 + 20, ("0.34", "0.36"), ("0.62", "0.66"));
    s.trades = vec![print(
        "p1",
        Leg::Yes,
        "0.37",
        "100",
        T0 + 20,
        Aggressor::Buy,
    )];
    run(&mut st, &tight, T0 + 20, s);
    assert_eq!(st.hybrid.loss_spent_usd, d("1"));
    for i in 0..5 {
        let now = T0 + 30 + i * 10;
        let mut s = near_end(now, ("0.34", "0.36"), ("0.62", "0.66"));
        s.trades = vec![print(
            &format!("q{i}"),
            Leg::Yes,
            "0.37",
            "100",
            now,
            Aggressor::Buy,
        )];
        run(&mut st, &tight, now, s);
    }
    assert_eq!(
        st.markets["c1"].yes_shares,
        d("75"),
        "the budget is spent: the rest is held"
    );
    assert_eq!(st.hybrid.loss_spent_usd, d("1"));
}

#[test]
fn l7_exposure_pressure_is_a_risk_reason() {
    let c = with(&cfg(), |h| {
        let mut l = loss(true, false);
        l.near_resolution_secs = None;
        l.exposure_pressure_pct = Some(d("1"));
        h.loss_exit = Some(l);
    });
    let mut st = held("100", "40");
    // Unpaired cost $40 against 1% of $3000.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    let dn = decision(&st);
    assert_eq!(dn.mode, ExitMode::LossReduction);
    assert!(dn.risk_reason.unwrap().contains("unpaired exposure"));
}

// =====================================================================================
// Settings
// =====================================================================================

#[test]
fn g1_validation() {
    let ok = cfg();
    assert!(hybrid_exit::validate(&ok).is_ok());
    assert!(hybrid_exit::validate(&with(&ok, |h| h.sell_fraction = zero())).is_err());
    assert!(hybrid_exit::validate(&with(&ok, |h| h.sell_fraction = d("1.1"))).is_err());
    assert!(hybrid_exit::validate(&with(&ok, |h| h.min_profit_per_share = d("-0.01"))).is_err());
    assert!(hybrid_exit::validate(&with(&ok, |h| h.reentry_cooldown_secs = -1)).is_err());
    let bad = |f: fn(&mut LossExitConfig)| {
        let mut l = loss(true, true);
        f(&mut l);
        hybrid_exit::validate(&with(&ok, |h| h.loss_exit = Some(l)))
    };
    assert!(bad(|_| {}).is_ok());
    let no_reason = bad(|l| l.near_resolution_secs = None);
    assert!(no_reason.unwrap_err().contains("risk reason"));
    assert!(bad(|l| l.max_loss_pct = d("0.6")).is_err());
    assert!(bad(|l| l.loss_budget_usd = zero()).is_err());
    assert!(bad(|l| {
        l.allow_sell = false;
        l.allow_merge = false;
    })
    .is_err());
}

#[test]
fn g2_loss_exits_are_refused_for_a_stored_strategy_without_the_research_switch() {
    // The test process does not set the switch.
    assert!(std::env::var(hybrid_exit::RESEARCH_LOSS_EXITS_ENV).is_err());
    assert!(hybrid_exit::check_research_gate(&cfg()).is_ok());
    let research = with(&cfg(), |h| h.loss_exit = Some(loss(true, true)));
    let err = hybrid_exit::check_research_gate(&research).unwrap_err();
    assert!(err.contains(hybrid_exit::RESEARCH_LOSS_EXITS_ENV));
}

#[test]
fn g3_no_default_and_no_profile_carries_a_loss_exit() {
    let profile = crate::gdsm::profiles::adaptive_maker_inventory_config(d("10000"));
    for c in [paper_10k(), paper_strategy_defaults(), profile] {
        assert!(c.hybrid_exit.loss_exit.is_none());
        assert!(c.hybrid_exit.allow_sell);
    }
    // A stored config without the block, or with a null one, reads as the defaults.
    let mut json = serde_json::to_value(paper_10k()).unwrap();
    json.as_object_mut().unwrap().remove("hybrid_exit");
    let back: GdsmConfig = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back.hybrid_exit, HybridExitConfig::default());
    json["hybrid_exit"] = serde_json::Value::Null;
    let back: GdsmConfig = serde_json::from_value(json).unwrap();
    assert_eq!(back.hybrid_exit, HybridExitConfig::default());
}

// =====================================================================================
// Books, restarts, persistence
// =====================================================================================

#[test]
fn p1_an_unusable_book_places_nothing_and_decides_nothing() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let id = resting_asks(&st)[0].id.clone();
    // A stale book is the engine's own safety case: resting orders are withdrawn.
    let mut stale = mk(T0 + 20, ("0.20", "0.22"), ("0.78", "0.80"));
    stale.book_ts = T0 - 10_000;
    run(&mut st, &c, T0 + 20, stale);
    let mut down = mk(T0 + 30, ("0.20", "0.22"), ("0.78", "0.80"));
    down.data_ok = false;
    run(&mut st, &c, T0 + 30, down);
    assert!(resting_asks(&st).is_empty());
    assert!(
        st.orders.iter().all(|o| o.id == id),
        "nothing new was placed"
    );
    assert_eq!(
        decision(&st).action,
        ExitAction::Sell,
        "no decision on an unusable book"
    );
    assert_eq!(st.markets["c1"].yes_shares, d("100"));

    let mut st = held("100", "40");
    let mut stale = mk(T0 + 20, ("0.44", "0.46"), ("0.54", "0.56"));
    stale.book_ts = T0 - 10_000;
    run(&mut st, &c, T0 + 20, stale);
    assert!(st.orders.is_empty());
}

#[test]
fn p2_a_restart_keeps_the_orders_the_decision_and_the_budget_and_repeats_nothing() {
    let c = with(&cfg(), |h| h.loss_exit = Some(loss(false, true)));
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        near_end(T0 + 10, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    let json = serde_json::to_value(&st).unwrap();
    let mut back: EngineState = serde_json::from_value(json).unwrap();
    normalize_engine_after_load(&mut back);
    assert_eq!(back.markets["c1"].hybrid, st.markets["c1"].hybrid);
    assert_eq!(back.orders.len(), st.orders.len());
    let before = back.orders.clone();
    run(
        &mut back,
        &c,
        T0 + 12,
        near_end(T0 + 12, ("0.34", "0.36"), ("0.62", "0.66")),
    );
    assert_eq!(
        back.orders, before,
        "the restart places and cancels nothing"
    );

    // A restart with an ask whose cancel is pending finishes the cancel once.
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    let mut back: EngineState = serde_json::from_value(serde_json::to_value(&st).unwrap()).unwrap();
    normalize_engine_after_load(&mut back);
    run(
        &mut back,
        &c,
        T0 + 30,
        mk(T0 + 30, ("0.44", "0.46"), ("0.50", "0.56")),
    );
    assert!(asks(&back).is_empty());
    assert_eq!(resting_bids(&back, Leg::No).len(), 1);
    assert_eq!(back.hybrid.stats.asks_cancelled, 1);
}

#[test]
fn p3_a_step_that_changes_no_decision_is_not_a_durable_change() {
    let c = cfg();
    let mut st = held("100", "40");
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    let before = st.clone();
    run(
        &mut st,
        &c,
        T0 + 12,
        mk(T0 + 12, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    assert_ne!(
        before.markets["c1"].hybrid, st.markets["c1"].hybrid,
        "the decision's clock moved"
    );
    assert_eq!(crate::gdsm::step_cache::durable_change(&before, &st), None);

    // A change of the decision is durable.
    let before = st.clone();
    run(
        &mut st,
        &c,
        T0 + 20,
        mk(T0 + 20, ("0.36", "0.38"), ("0.62", "0.64")),
    );
    assert_eq!(decision(&st).action, ExitAction::Hold);
    assert!(crate::gdsm::step_cache::durable_change(&before, &st).is_some());
}

#[test]
fn p4_soft_close_keeps_the_exit_and_an_emergency_stop_leaves_it_to_the_stop() {
    let c = cfg();
    let mut st = held("100", "40");
    let snap = mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56"));
    step_controlled(
        &mut st,
        StepInput {
            now: T0 + 10,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &c,
            snaps: &[snap],
        },
        AccountControl::ReduceOnly {
            complete_second_leg: true,
        },
    );
    assert_eq!(
        resting_asks(&st).len(),
        1,
        "a sale reduces: SOFT CLOSE keeps it"
    );
    let snap = mk(T0 + 20, ("0.44", "0.46"), ("0.54", "0.56"));
    step_controlled(
        &mut st,
        StepInput {
            now: T0 + 20,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &c,
            snaps: &[snap],
        },
        AccountControl::Emergency,
    );
    assert!(
        resting_asks(&st).is_empty(),
        "EMERGENCY STOP cancels every order"
    );
    assert!(st.capital.identity_ok());
}

// =====================================================================================
// Neg-risk markets (2026-12-19): BUY → SELL and HOLD only
// =====================================================================================

#[test]
fn n1_a_neg_risk_position_is_never_merged_nor_completed_by_the_other_leg() {
    let c = cfg();
    let mut st = held("100", "40");
    // The same mirrored books as h1: in an ordinary market MERGE nets as much as SELL.
    let mut snap = mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56"));
    snap.neg_risk = true;
    run(&mut st, &c, T0 + 10, snap.clone());
    let dn = decision(&st);
    assert_eq!(dn.action, ExitAction::Sell, "{dn:?}");
    assert!(
        dn.merge.as_ref().is_none_or(|m| !m.eligible),
        "MERGE is not a route in a neg-risk market: {dn:?}"
    );
    assert_eq!(resting_asks(&st).len(), 1);
    assert!(bids(&st, Leg::No).is_empty(), "no second-leg bid");
    // Later steps, even with no profitable sale, never bid the other leg.
    for k in 1..5 {
        let now = T0 + 10 + k * 60;
        let mut s = mk(now, ("0.30", "0.33"), ("0.62", "0.66"));
        s.neg_risk = true;
        run(&mut st, &c, now, s);
        assert!(bids(&st, Leg::No).is_empty(), "step {k}");
    }
    assert_eq!(st.merges.len(), 0);
}

#[test]
fn n2_a_paired_neg_risk_market_is_not_merged() {
    let c = cfg();
    let mut st = held("100", "40");
    let inv = st.markets.get_mut("c1").unwrap();
    inv.add(Leg::No, d("100"), d("50"), T0);
    inv.neg_risk = true;
    st.capital.available -= d("50");
    st.capital.invested += d("50");
    let mut snap = mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56"));
    snap.neg_risk = true;
    run(&mut st, &c, T0 + 10, snap);
    assert!(
        st.merges.is_empty(),
        "a neg-risk pair is sold or held, never merged"
    );
}

#[test]
fn n3_a_thin_other_leg_does_not_block_a_purchase_of_a_tradable_leg() {
    let c = paper_10k();
    let now = T0;
    let mut snap = mk(now, ("0.44", "0.46"), ("0.54", "0.56"));
    // NO: one share at the bid and a wide spread.
    snap.no = Book {
        bids: vec![Level {
            price: d("0.40"),
            size: d("1"),
        }],
        asks: vec![Level {
            price: d("0.60"),
            size: d("1"),
        }],
        tick_size: d("0.01"),
    };
    assert!(leg_tradable(&snap, &c, Leg::Yes).is_ok());
    assert!(leg_tradable(&snap, &c, Leg::No).is_err());
    let checks = screen_market_checks(&snap, &c, now);
    assert!(
        checks.iter().all(|k| k.passed),
        "{:?}",
        checks.iter().filter(|k| !k.passed).collect::<Vec<_>>()
    );
    // Both legs thin: the market is screened out.
    snap.yes = snap.no.clone();
    let checks = screen_market_checks(&snap, &c, now);
    assert!(checks.iter().any(|k| !k.passed));
}

// =====================================================================================
// Second leg before the touch reaches its cap, adaptive exits, SELL with MERGE (2026-12-19)
// =====================================================================================

/// `shares` of NO bought for `cost`.
fn held_no(shares: &str, cost: &str) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "Hybrid exit fixture");
    inv.add(Leg::No, d(shares), d(cost), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d(cost);
    st.capital.invested += d(cost);
    st
}

fn thin_asks(mut snap: MarketSnap, leg: Leg, size: &str) -> MarketSnap {
    let b = if leg == Leg::Yes {
        &mut snap.yes
    } else {
        &mut snap.no
    };
    for l in &mut b.asks {
        l.size = d(size);
    }
    snap
}

/// The owner's control case: 100 NO bought at 0.74, YES 0.30 / 0.33. A pair needs YES at
/// 0.24 or less (0.98 − 0.74). No YES bid is reserved while the touch is 0.30; the take-
/// profit ask on NO at 0.76 rests instead. It is the same order seen from the other token:
/// a YES seller at 0.24 fills it through a MERGE match, and the pair's result (0.02 a
/// share) is booked without any cash tied up in a YES bid.
#[test]
fn x1_the_early_second_leg_is_the_take_profit_ask_on_the_held_leg() {
    let c = cfg();
    let mut st = held_no("100", "74");
    let snap = thin_asks(
        mk(T0 + 10, ("0.30", "0.33"), ("0.67", "0.70")),
        Leg::No,
        "20",
    );
    run(&mut st, &c, T0 + 10, snap);
    let dn = decision(&st);
    assert_eq!(dn.action, ExitAction::Hold, "{dn:?}");
    assert!(
        bids(&st, Leg::Yes).is_empty(),
        "no cash reserved for YES at 0.24"
    );
    let ask = resting_asks(&st);
    assert_eq!(ask.len(), 1);
    assert_eq!((ask[0].leg, ask[0].limit), (Leg::No, d("0.76")));
    let reserved_before = st.capital.reserved;

    // A YES seller at 0.25 is the NO buyer at 0.75: below the ask, nothing fills.
    let mut s = thin_asks(
        mk(T0 + 40, ("0.30", "0.33"), ("0.67", "0.70")),
        Leg::No,
        "20",
    );
    s.trades = vec![print(
        "y25",
        Leg::Yes,
        "0.25",
        "200",
        T0 + 30,
        Aggressor::Sell,
    )];
    run(&mut st, &c, T0 + 40, s);
    assert_eq!(st.markets["c1"].no_shares, d("100"));

    // YES falls to 0.24 and a seller of 200 trades there: through the MERGE match the NO
    // ask at 0.76 is filled after the 20 shares displayed ahead of it.
    let mut s = thin_asks(
        mk(T0 + 70, ("0.23", "0.25"), ("0.75", "0.77")),
        Leg::No,
        "20",
    );
    s.trades = vec![print(
        "y24",
        Leg::Yes,
        "0.24",
        "200",
        T0 + 60,
        Aggressor::Sell,
    )];
    run(&mut st, &c, T0 + 70, s);
    assert_eq!(st.markets["c1"].no_shares, zero(), "the position is closed");
    assert!(st.stats.fills_merge_match >= 1);
    assert_eq!(st.merges.len(), 0, "no second leg was bought");
    assert!(st.capital.reserved <= reserved_before);
    assert!(
        (st.capital.realized - d("2")).abs() < d("0.0001"),
        "0.02 a share: {}",
        st.capital.realized
    );
}

/// A second leg inside its cap is priced by `decide_second_leg`: without a flow estimate it
/// joins the touch, and whatever it chooses stays at or below the cap and below the ask.
#[test]
fn x2_the_second_leg_is_priced_adaptively_and_never_above_its_cap() {
    let c = cfg();
    let mut st = held("100", "40");
    // YES held at 0.40, the cap for NO is 0.58. NO 0.50 / 0.53: MERGE nets 0.50 a share,
    // SELL at 0.46 nets less.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.50", "0.53")),
    );
    assert_eq!(decision(&st).action, ExitAction::Merge);
    let b = resting_bids(&st, Leg::No);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].limit, d("0.50"), "no flow estimate: the touch");
    let diag = st.maker_markets["c1"]
        .buy
        .clone()
        .expect("second-leg decision");
    assert_eq!(diag.code, "second_leg_uncertain");
    // NO sellers keep printing at the touch, behind the 5,000 displayed ahead of the bid:
    // the flow is now estimated, and whatever price it picks stays inside the pair's cap
    // and post-only.
    let mut codes = vec![];
    for k in 1..12 {
        let now = T0 + 10 + k * 400;
        let mut s = mk(now, ("0.44", "0.46"), ("0.50", "0.53"));
        s.trades = vec![print(
            &format!("n{k}"),
            Leg::No,
            "0.50",
            "50",
            now - 30,
            Aggressor::Sell,
        )];
        run(&mut st, &c, now, s);
        assert_eq!(decision(&st).action, ExitAction::Merge, "step {k}");
        let live = resting_bids(&st, Leg::No);
        assert!(live.len() <= 1, "step {k}: one second-leg bid");
        for o in live {
            assert!(o.limit <= d("0.58"), "step {k}: {} above the cap", o.limit);
            assert!(o.limit < d("0.53"), "step {k}: crosses the ask");
            assert!(
                o.original_shares <= d("100"),
                "step {k}: more than unpaired"
            );
        }
        let diag = st.maker_markets["c1"].buy.clone().unwrap();
        for cand in diag.candidates.iter().filter(|c| c.eligible) {
            assert!(
                cand.price <= d("0.58") && cand.price < d("0.53"),
                "{cand:?}"
            );
        }
        codes.push(diag.code.clone());
    }
    assert!(
        codes.iter().any(|c| c != "second_leg_uncertain"),
        "the estimate takes over once prints are observed: {codes:?}"
    );
}

/// With `sell_fraction` 0.5 a SELL ask and a second-leg bid rest at the same time on
/// different shares. One print that reaches both (a NO seller: our NO bid directly, our
/// YES ask through MERGE) fills both from its one size, and never more YES is sold or NO
/// bought than the unpaired 100.
#[test]
fn x3_a_sell_and_a_second_leg_never_claim_more_than_the_unpaired_shares() {
    let c = with(&cfg(), |h| h.sell_fraction = d("0.5"));
    let mut st = held("100", "40");
    // SELL and MERGE equal: SELL (no edge for MERGE). Half is offered by the ask.
    run(
        &mut st,
        &c,
        T0 + 10,
        mk(T0 + 10, ("0.44", "0.46"), ("0.54", "0.56")),
    );
    assert_eq!(decision(&st).action, ExitAction::Sell);
    let sold = sell_claims(&st, "c1", Leg::Yes);
    assert_eq!(sold, d("50"));
    // NO moves to 0.50: MERGE becomes better; the free half goes to a second leg while the
    // ask keeps its 50.
    run(
        &mut st,
        &c,
        T0 + 40,
        mk(T0 + 40, ("0.44", "0.46"), ("0.50", "0.53")),
    );
    let asks_now = sell_claims(&st, "c1", Leg::Yes);
    let bids_now = buy_claims(&st, "c1", Leg::No);
    assert!(asks_now + bids_now <= d("100"), "{asks_now} + {bids_now}");
    // A NO seller of 500 at 0.45 reaches every order at once.
    let mut s = mk(T0 + 70, ("0.44", "0.46"), ("0.50", "0.53"));
    s.trades = vec![print(
        "ns",
        Leg::No,
        "0.45",
        "500",
        T0 + 60,
        Aggressor::Sell,
    )];
    run(&mut st, &c, T0 + 70, s);
    let inv = &st.markets["c1"];
    let sold_yes: Decimal = st
        .fills
        .iter()
        .filter(|f| {
            st.orders
                .iter()
                .any(|o| o.id == f.order_id && o.side == OrderSide::Sell)
        })
        .map(|f| f.shares)
        .sum();
    let merged: Decimal = st.merges.iter().map(|m| m.shares).sum();
    assert!(
        sold_yes + merged <= d("100") + d("0.0000001"),
        "sold {sold_yes} + merged {merged}"
    );
    assert!(
        inv.no_shares <= inv.yes_shares + d("0.0000001"),
        "no NO bought beyond the YES held"
    );
}
