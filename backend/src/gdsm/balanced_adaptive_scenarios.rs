//! Balanced Adaptive (2026-12-16): first-leg choice, pair-relative sizing, full-remainder
//! second leg, completion reserve and refusal diagnostics.
//!
//! A child module of `engine`. Everything runs in memory through `step`: no database, no
//! network, no worker. The scenarios check mechanics and accounting invariants. They say
//! nothing about profitability: the books are scripted, not recorded.

use super::*;
use crate::gdsm::pair_entry::{self, completion_need, FirstLegQuote, FirstLegSelection, PriceBand};
use crate::gdsm::profiles::{profile_config, with_first_leg_variant, FirstLegVariant, Profile};

const T0: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn bk(bid: &str, ask: &str, size: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d(size),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d(size),
        }],
        tick_size: d("0.01"),
    }
}

fn mk(cid: &str, now: i64, yes: Book, no: Book) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: format!("g-{cid}"),
        title: format!("Balanced Adaptive fixture {cid}"),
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

/// Mid-priced market whose best bids sum to 0.97: a first leg can rest at its touch.
fn mid(cid: &str, now: i64) -> MarketSnap {
    mk(
        cid,
        now,
        bk("0.47", "0.50", "2000"),
        bk("0.50", "0.53", "2000"),
    )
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

/// Balanced Adaptive at `bankroll`, without late-print grace so cancels are in step.
fn balanced(bankroll: &str) -> GdsmConfig {
    let mut c = profile_config(Profile::BalancedAdaptive, d(bankroll));
    c.late_print_grace_secs = 0;
    c
}

fn fresh(bankroll: &str) -> EngineState {
    EngineState::new(d(bankroll))
}

/// Every invariant the cash accounting has to hold after any step.
fn check_books(st: &EngineState, c: &GdsmConfig, at: &str) {
    assert!(st.capital.identity_ok(), "{at}: cash identity");
    assert!(st.capital.available >= zero(), "{at}: negative cash");
    assert!(st.capital.reserved >= zero(), "{at}: negative reserve");
    let live: Decimal = st
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    assert_eq!(
        st.capital.reserved, live,
        "{at}: reserve differs from live orders"
    );
    assert!(
        st.capital.deployed() <= c.max_deployed_usd + d("0.0000001"),
        "{at}: deployed {} above max {}",
        st.capital.deployed(),
        c.max_deployed_usd
    );
    for o in st
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
    {
        assert!(o.post_only, "{at}: order {} is not post-only", o.id);
    }
}

fn run(st: &mut EngineState, c: &GdsmConfig, now: i64, snaps: &[MarketSnap]) -> StepReport {
    let report = step(
        st,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: c,
            snaps,
        },
    );
    check_books(st, c, &format!("t={}", now - T0));
    for snap in snaps {
        for leg in [Leg::Yes, Leg::No] {
            let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
            let Some(ask) = book.best_ask().map(|l| l.price) else {
                continue;
            };
            for id in &report.placed {
                if let Some(o) = st
                    .orders
                    .iter()
                    .find(|o| &o.id == id && o.condition_id == snap.condition_id && o.leg == leg)
                {
                    assert!(
                        o.limit < ask,
                        "order {} at {} crosses ask {ask}",
                        o.id,
                        o.limit
                    );
                }
            }
        }
    }
    report
}

fn live_buys(st: &EngineState, cid: &str, leg: Leg) -> Vec<RestingOrder> {
    st.orders
        .iter()
        .filter(|o| o.condition_id == cid && o.leg == leg && o.side == OrderSide::Buy && o.live())
        .cloned()
        .collect()
}

fn all_live(st: &EngineState, cid: &str) -> Vec<RestingOrder> {
    let mut v = live_buys(st, cid, Leg::Yes);
    v.extend(live_buys(st, cid, Leg::No));
    v
}

fn rejected(report: &StepReport, action: &str) -> bool {
    report.audits.iter().any(|a| a.action == action)
}

fn actions(report: &StepReport) -> Vec<String> {
    report
        .audits
        .iter()
        .filter(|a| a.action.starts_with("REJECT"))
        .map(|a| format!("{}: {}", a.action, a.decision_reason))
        .collect()
}

/// One-sided state: `shares` of `leg` bought for `cost`.
fn held(bankroll: &str, cid: &str, leg: Leg, shares: &str, cost: &str) -> EngineState {
    let mut st = fresh(bankroll);
    hold(&mut st, cid, leg, shares, cost);
    st
}

fn hold(st: &mut EngineState, cid: &str, leg: Leg, shares: &str, cost: &str) {
    let mut inv = Inventory::new(cid, &format!("g-{cid}"), "Balanced Adaptive fixture");
    inv.add(leg, d(shares), d(cost), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert(cid.into(), inv);
    st.capital.available -= d(cost);
    st.capital.invested += d(cost);
}

fn venue_min(st: &mut EngineState, cid: &str, shares: &str) {
    for leg in [Leg::Yes, Leg::No] {
        st.venue_min_order
            .insert(crate::gdsm::dust::leg_key(cid, leg), d(shares));
    }
}

fn reload(state: &EngineState) -> EngineState {
    let mut s: EngineState = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
    normalize_engine_after_load(&mut s);
    s
}

// =====================================================================================
// Pair-relative sizing: bankroll $100 and $10,000, cheap and expensive first leg
// =====================================================================================

#[test]
fn bankroll_100_opens_one_pair_at_the_venue_minimum() {
    let c = balanced("100");
    let mut st = fresh("100");
    venue_min(&mut st, "c1", "5");
    let report = run(&mut st, &c, T0, &[mid("c1", T0)]);
    let orders = all_live(&st, "c1");
    assert_eq!(orders.len(), 1, "{:?}", actions(&report));
    let o = &orders[0];
    // $5 pair budget / 0.98 maximum pair cost = 5 shares: exactly the venue minimum.
    assert_eq!(o.original_shares, d("5"));
    assert!(o.reserved_usd <= d("5"));
    // The pair can be completed inside the budget: first leg + worst second leg <= $5.
    let cap = max_second_leg_price(&c, o.limit).unwrap();
    assert!(o.original_shares * (o.limit + cap) <= d("5"));
}

#[test]
fn bankroll_10000_sizes_the_first_leg_from_the_pair_budget() {
    let c = balanced("10000");
    let budget = pair_entry::pair_budget(&c, d("10000")).unwrap();
    assert_eq!(budget, d("80"));
    let mut st = fresh("10000");
    let report = run(&mut st, &c, T0, &[mid("c1", T0)]);
    let orders = all_live(&st, "c1");
    assert_eq!(orders.len(), 1, "{:?}", actions(&report));
    let o = &orders[0];
    // floor(80 / 0.98) = 81 shares, whichever leg opens.
    assert_eq!(o.original_shares, d("81"));
    let cap = max_second_leg_price(&c, o.limit).unwrap();
    assert!(o.original_shares * (o.limit + cap) <= budget);
    assert!(report
        .notes
        .iter()
        .any(|n| n.contains("pair_sizing: budget=80")));
}

/// A cheap first leg used to buy `clip / price` shares (800 at 0.05 for a $40 clip), which
/// then needed ~$740 of the expensive leg behind a $40 order cap. Pair sizing buys the same
/// number of shares at any price, so the completion always fits the pair budget.
#[test]
fn cheap_and_expensive_first_legs_get_the_same_pair_shares() {
    let now = T0;
    let tail = |cid: &str| {
        mk(
            cid,
            now,
            bk("0.05", "0.09", "5000"),
            bk("0.90", "0.95", "5000"),
        )
    };

    // Control: the earlier rule on the same market.
    let mut control = paper_10k();
    control.late_print_grace_secs = 0;
    let mut st = fresh("10000");
    run(&mut st, &control, now, &[tail("c1")]);
    let legacy = all_live(&st, "c1");
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].leg, Leg::Yes);
    assert_eq!(legacy[0].original_shares, d("800"), "40 / 0.05");
    let legacy_cap = max_second_leg_price(&control, legacy[0].limit).unwrap();
    assert!(
        legacy[0].original_shares * legacy_cap > d("700"),
        "completion needs > $700"
    );

    // Pair sizing, cheap leg forced first.
    let mut cheap = with_first_leg_variant(balanced("10000"), FirstLegVariant::Control);
    cheap.first_leg_quote = FirstLegQuote::BestBid;
    let mut st = fresh("10000");
    let report = run(&mut st, &cheap, now, &[tail("c1")]);
    let o = all_live(&st, "c1");
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    assert_eq!(o[0].leg, Leg::Yes);
    assert_eq!(o[0].original_shares, d("81"));
    assert_eq!(o[0].reserved_usd, d("4.05"));
    let cap = max_second_leg_price(&cheap, o[0].limit).unwrap();
    assert!(o[0].original_shares * (o[0].limit + cap) <= d("80"));

    // Pair sizing, expensive leg first: same shares, the cash split is the mirror image.
    let mut st = fresh("10000");
    hold(&mut st, "other", Leg::Yes, "1", "0.5");
    let size =
        pair_entry::first_leg_pair_size(&cheap, &tail("c1"), Leg::No, d("0.90"), d("80")).unwrap();
    assert_eq!(size.shares, d("81"));
    assert_eq!(size.completion_budget_usd, d("81") * d("0.08"));
}

// =====================================================================================
// First-leg choice
// =====================================================================================

/// YES 0.30 / NO 0.67 with a long queue on the NO bid. The control opens the cheaper leg
/// (YES) and then has to complete on NO behind that queue. The economics rank opens NO,
/// whose completion (YES) has the short queue.
#[test]
fn economics_opens_the_leg_with_the_better_completion_side_not_the_cheaper_one() {
    let now = T0;
    let snap = || {
        mk(
            "c1",
            now,
            bk("0.30", "0.33", "200"),
            bk("0.67", "0.70", "50000"),
        )
    };

    let mut control = with_first_leg_variant(balanced("10000"), FirstLegVariant::Control);
    control.first_leg_quote = FirstLegQuote::BestBid;
    let mut st = fresh("10000");
    run(&mut st, &control, now, &[snap()]);
    assert_eq!(all_live(&st, "c1")[0].leg, Leg::Yes);

    let c = balanced("10000");
    assert_eq!(c.first_leg_selection, FirstLegSelection::Economics);
    let mut st = fresh("10000");
    let report = run(&mut st, &c, now, &[snap()]);
    let o = all_live(&st, "c1");
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    assert_eq!(o[0].leg, Leg::No);
    assert_eq!(o[0].limit, d("0.67"));
    assert!(report
        .notes
        .iter()
        .any(|n| n.contains("first_leg_choice=No") && n.contains("not a probability")));
}

/// The rank is symmetric: with the queues swapped the cheaper leg opens. Nothing prefers the
/// expensive leg as such.
#[test]
fn economics_does_not_force_the_expensive_leg() {
    let now = T0;
    let snap = mk(
        "c1",
        now,
        bk("0.30", "0.33", "50000"),
        bk("0.67", "0.70", "200"),
    );
    let c = balanced("10000");
    let mut st = fresh("10000");
    run(&mut st, &c, now, &[snap]);
    assert_eq!(all_live(&st, "c1")[0].leg, Leg::Yes);
}

/// A rank that flips between two steps must not open a second first-leg bid on the other leg.
#[test]
fn a_resting_first_leg_keeps_its_leg_when_the_rank_flips() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.30", "0.33", "200"),
            bk("0.67", "0.70", "50000"),
        )],
    );
    assert_eq!(all_live(&st, "c1")[0].leg, Leg::No);
    run(
        &mut st,
        &c,
        T0 + 10,
        &[mk(
            "c1",
            T0 + 10,
            bk("0.30", "0.33", "50000"),
            bk("0.67", "0.70", "200"),
        )],
    );
    let live = all_live(&st, "c1");
    assert_eq!(live.len(), 1, "one first-leg bid per market");
    assert_eq!(live[0].leg, Leg::No);
}

/// Mid-range: a tail market is refused when the range penalty outweighs its edge, and
/// accepted when the edge is large. The range is a preference, not a ban.
#[test]
fn mid_range_is_a_soft_preference() {
    let c = with_first_leg_variant(balanced("10000"), FirstLegVariant::MidRange);
    assert_eq!(
        c.first_leg_preferred,
        Some(PriceBand {
            min: d("0.35"),
            max: d("0.65"),
            penalty_per_10c: d("0.005"),
        })
    );
    // Thin edge (bids sum 0.97) at the tail: refused with its own reason.
    let mut st = fresh("10000");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.05", "0.08", "2000"),
            bk("0.92", "0.95", "2000"),
        )],
    );
    assert!(all_live(&st, "c1").is_empty());
    assert!(
        rejected(&report, "REJECT_QUOTE_FIRST_LEG_SCORE"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("first_leg_score"), Some(&1));

    // Same tail price with a cheap pair (bids sum 0.93, asks 1.05): accepted. At 0.30 from
    // the range the pair has to cost at most 0.98 - 0.015 = 0.965.
    let mut st = fresh("10000");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c2",
            T0,
            bk("0.05", "0.11", "2000"),
            bk("0.88", "0.94", "2000"),
        )],
    );
    assert_eq!(all_live(&st, "c2").len(), 1, "{:?}", actions(&report));

    // A mid-priced market carries no penalty.
    let mut st = fresh("10000");
    run(&mut st, &c, T0, &[mid("c3", T0)]);
    assert_eq!(all_live(&st, "c3").len(), 1);
}

// =====================================================================================
// First-leg quote modes and post-only
// =====================================================================================

#[test]
fn quote_modes_place_at_the_stated_offset_and_stay_post_only() {
    let now = T0;
    // Bids sum 0.95, so every offset below keeps its completion path.
    let snap = || {
        mk(
            "c1",
            now,
            bk("0.45", "0.50", "2000"),
            bk("0.50", "0.55", "2000"),
        )
    };
    for (mode, yes_limit) in [
        (FirstLegQuote::BestBid, "0.45"),
        (FirstLegQuote::BidMinusOne, "0.44"),
        (FirstLegQuote::BidMinusTwo, "0.43"),
        (FirstLegQuote::BidPlusOne, "0.46"),
    ] {
        let mut c = with_first_leg_variant(balanced("10000"), FirstLegVariant::Control);
        c.first_leg_quote = mode;
        let mut st = fresh("10000");
        let report = run(&mut st, &c, now, &[snap()]);
        let o = all_live(&st, "c1");
        assert_eq!(o.len(), 1, "{mode:?}: {:?}", actions(&report));
        assert_eq!(o[0].leg, Leg::Yes, "{mode:?}");
        assert_eq!(o[0].limit, d(yes_limit), "{mode:?}");
        assert!(o[0].post_only && o[0].limit < d("0.50"), "{mode:?}");
        // The next step leaves the bid where it is: the reprice target is the same price.
        let again = run(
            &mut st,
            &c,
            now + 5,
            &[{
                let mut s = snap();
                s.book_ts = now + 5;
                s
            }],
        );
        assert!(
            again.cancelled.is_empty(),
            "{mode:?} churns: {:?}",
            again.notes
        );
        assert_eq!(all_live(&st, "c1")[0].limit, d(yes_limit), "{mode:?}");
    }
}

#[test]
fn bid_plus_one_never_reaches_the_ask() {
    let mut c = with_first_leg_variant(balanced("10000"), FirstLegVariant::Control);
    c.first_leg_quote = FirstLegQuote::BidPlusOne;
    // One-tick spread on YES: bid + 1 tick is the ask, so there is no improved price.
    let mut st = fresh("10000");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.45", "0.46", "2000"),
            bk("0.50", "0.55", "2000"),
        )],
    );
    assert!(all_live(&st, "c1").is_empty(), "{:?}", report.placed);
    assert!(rejected(
        &report,
        "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE"
    ));
}

/// Best bid enters only where the two best bids already fit the pair ceiling. Where they
/// do not (0.49 + 0.50 = 0.99), it stays out instead of walking below the touch.
#[test]
fn best_bid_does_not_walk_below_the_touch() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.49", "0.50", "2000"),
            bk("0.50", "0.51", "2000"),
        )],
    );
    assert!(all_live(&st, "c1").is_empty());
    assert!(rejected(
        &report,
        "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE"
    ));
    assert_eq!(st.stats.refusals.get("pair_economics"), Some(&1));
}

// =====================================================================================
// Second leg: full remainder, partial fills, no overbuy
// =====================================================================================

/// The local audit's case: 571 shares of YES at 0.07, NO touch 0.90 inside the cap 0.91.
/// The old clip cap placed 44 shares ($40); the full-remainder order covers all 571.
#[test]
fn second_leg_order_covers_the_whole_remainder_beyond_the_old_clip() {
    let snap = |now: i64| {
        mk(
            "c1",
            now,
            bk("0.07", "0.09", "5000"),
            bk("0.90", "0.93", "5000"),
        )
    };

    let mut legacy = paper_10k();
    legacy.late_print_grace_secs = 0;
    let mut st = held("10000", "c1", Leg::Yes, "571", "39.97");
    run(&mut st, &legacy, T0 + 60, &[snap(T0 + 60)]);
    let old = live_buys(&st, "c1", Leg::No);
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].original_shares, d("44"), "floor(40 / 0.90)");

    let c = balanced("10000");
    let mut st = held("10000", "c1", Leg::Yes, "571", "39.97");
    let report = run(&mut st, &c, T0 + 60, &[snap(T0 + 60)]);
    let new = live_buys(&st, "c1", Leg::No);
    assert_eq!(new.len(), 1, "{:?}", actions(&report));
    assert_eq!(new[0].original_shares, d("571"));
    assert_eq!(new[0].limit, d("0.90"));
    assert_eq!(new[0].reserved_usd, d("513.90"));
    assert!(new[0].reserved_usd > d("40"));
    assert_eq!(new[0].leg_role, OrderLegRole::SecondLeg);
    assert!(pair_ok(&c, d("0.07"), new[0].limit));

    // A second step places nothing more for the same remainder.
    let again = run(&mut st, &c, T0 + 70, &[snap(T0 + 70)]);
    assert!(again.placed.is_empty());
    assert_eq!(live_buys(&st, "c1", Leg::No).len(), 1);
    assert!(rejected(&again, "REJECT_QUOTE_SECOND_LEG_FILLED"));
    assert!(st.stats.refusals.contains_key("second_leg_covered"));
}

#[test]
fn full_fill_then_full_second_leg_then_merge_frees_the_capital() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    run(&mut st, &c, T0, &[mid("c1", T0)]);
    let first = all_live(&st, "c1")[0].clone();
    assert_eq!(first.original_shares, d("81"));

    // The whole first leg trades through.
    let mut s1 = mid("c1", T0 + 10);
    let through = (first.limit - d("0.01")).to_string();
    s1.trades = vec![sell("p1", first.leg, &through, "500", T0 + 5)];
    let r1 = run(&mut st, &c, T0 + 10, &[s1]);
    assert_eq!(
        r1.new_fills.iter().map(|f| f.shares).sum::<Decimal>(),
        d("81")
    );
    let second_leg = first.leg.other();
    let second = live_buys(&st, "c1", second_leg);
    assert_eq!(second.len(), 1, "{:?}", actions(&r1));
    assert_eq!(
        second[0].original_shares,
        d("81"),
        "the whole remainder, not a clip"
    );
    assert!(pair_ok(
        &c,
        if first.leg == Leg::Yes {
            first.limit
        } else {
            second[0].limit
        },
        if first.leg == Leg::Yes {
            second[0].limit
        } else {
            first.limit
        },
    ));

    // The second leg trades through: the pair merges and the cash comes back with the edge.
    let before = st.capital.available;
    let mut s2 = mid("c1", T0 + 20);
    let through = (second[0].limit - d("0.01")).to_string();
    s2.trades = vec![sell("p2", second_leg, &through, "500", T0 + 15)];
    let r2 = run(&mut st, &c, T0 + 20, &[s2]);
    assert_eq!(r2.new_merges.len(), 1, "{:?}", r2.notes);
    assert_eq!(r2.new_merges[0].shares, d("81"));
    assert!(r2.new_merges[0].pnl > zero());
    assert!(st.capital.available > before);
    assert_eq!(st.capital.realized, r2.new_merges[0].pnl);

    // Freed capital is reused: the market can open again.
    let r3 = run(&mut st, &c, T0 + 30, &[mid("c1", T0 + 30)]);
    assert_eq!(all_live(&st, "c1").len(), 1, "{:?}", actions(&r3));
    assert!(st.capital.equity() >= d("10000"));
}

#[test]
fn partial_first_fill_gets_a_second_leg_for_exactly_the_filled_shares() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    run(&mut st, &c, T0, &[mid("c1", T0)]);
    let first = all_live(&st, "c1")[0].clone();
    let mut s1 = mid("c1", T0 + 10);
    let through = (first.limit - d("0.01")).to_string();
    s1.trades = vec![sell("p1", first.leg, &through, "30", T0 + 5)];
    let r1 = run(&mut st, &c, T0 + 10, &[s1]);
    assert_eq!(
        r1.new_fills.iter().map(|f| f.shares).sum::<Decimal>(),
        d("30")
    );
    let inv = st.markets.get("c1").unwrap();
    assert_eq!(inv.unpaired(first.leg), d("30"));
    let second: Decimal = live_buys(&st, "c1", first.leg.other())
        .iter()
        .map(|o| o.remaining())
        .sum();
    assert_eq!(second, d("30"), "never more than the unpaired shares");
}

/// A fractional remainder is completed in whole shares; what is left under one share is
/// dust and is not chased.
#[test]
fn rounding_dust_is_not_chased() {
    let c = balanced("10000");
    let snap = |now: i64| {
        mk(
            "c1",
            now,
            bk("0.40", "0.43", "5000"),
            bk("0.50", "0.53", "5000"),
        )
    };
    let mut st = held("10000", "c1", Leg::Yes, "100.6", "40.24");
    run(&mut st, &c, T0 + 60, &[snap(T0 + 60)]);
    let o = live_buys(&st, "c1", Leg::No);
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].original_shares, d("100"));

    let mut s = snap(T0 + 70);
    s.trades = vec![sell("p", Leg::No, "0.49", "500", T0 + 65)];
    run(&mut st, &c, T0 + 70, &[s]);
    let report = run(&mut st, &c, T0 + 80, &[snap(T0 + 80)]);
    assert!(
        live_buys(&st, "c1", Leg::No).is_empty(),
        "{:?}",
        report.placed
    );
    let inv = st.markets.get("c1").unwrap();
    assert!(inv.unpaired(Leg::Yes) < Decimal::ONE);
}

#[test]
fn a_remainder_below_the_venue_minimum_is_reported_as_dust() {
    let c = balanced("10000");
    let mut st = held("10000", "c1", Leg::Yes, "3", "1.20");
    venue_min(&mut st, "c1", "5");
    let report = run(
        &mut st,
        &c,
        T0 + 60,
        &[mk(
            "c1",
            T0 + 60,
            bk("0.40", "0.43", "5000"),
            bk("0.50", "0.53", "5000"),
        )],
    );
    assert!(live_buys(&st, "c1", Leg::No).is_empty());
    assert!(
        rejected(&report, "REJECT_QUOTE_DUST_RESIDUAL"),
        "{:?}",
        actions(&report)
    );
    assert!(st.stats.refusals.contains_key("dust_residual"));
}

// =====================================================================================
// Cancel-pending, late fills, restart
// =====================================================================================

#[test]
fn cancel_pending_second_leg_blocks_a_duplicate_and_its_late_fill_is_not_overbought() {
    let c = balanced("10000");
    let snap = |now: i64| {
        mk(
            "c1",
            now,
            bk("0.40", "0.43", "5000"),
            bk("0.50", "0.53", "5000"),
        )
    };
    let mut st = held("10000", "c1", Leg::Yes, "100", "40");
    run(&mut st, &c, T0 + 60, &[snap(T0 + 60)]);
    let id = live_buys(&st, "c1", Leg::No)[0].id.clone();

    // The bid is being cancelled; the cancel is not effective yet.
    {
        let o = st.orders.iter_mut().find(|o| o.id == id).unwrap();
        o.status = OrderStatus::CancelPending;
        o.cancel_requested_ts = Some(T0 + 61);
        o.cancel_effective_ts = Some(T0 + 90);
    }
    let r = run(&mut st, &c, T0 + 62, &[snap(T0 + 62)]);
    assert!(
        r.placed.is_empty(),
        "no second order for the same remainder"
    );
    assert_eq!(live_buys(&st, "c1", Leg::No).len(), 1);

    // A print inside the cancel delay still fills it.
    let mut late = snap(T0 + 70);
    late.trades = vec![sell("late", Leg::No, "0.49", "60", T0 + 65)];
    let r = run(&mut st, &c, T0 + 70, &[late]);
    assert_eq!(
        r.new_fills.iter().map(|f| f.shares).sum::<Decimal>(),
        d("60")
    );

    // After the cancel takes effect only the 40 still unpaired are bid for.
    let r = run(&mut st, &c, T0 + 100, &[snap(T0 + 100)]);
    let live: Decimal = live_buys(&st, "c1", Leg::No)
        .iter()
        .map(|o| o.remaining())
        .sum();
    let unpaired = st.markets.get("c1").unwrap().unpaired(Leg::Yes);
    assert!(
        live <= unpaired,
        "live {live} > unpaired {unpaired}: {:?}",
        r.notes
    );
    assert_eq!(live, unpaired);
}

#[test]
fn restart_keeps_orders_reserves_and_places_no_duplicates() {
    let c = balanced("10000");
    let mut st = held("10000", "c1", Leg::Yes, "200", "80");
    let snaps = |now: i64| {
        vec![
            mk(
                "c1",
                now,
                bk("0.40", "0.43", "5000"),
                bk("0.50", "0.53", "5000"),
            ),
            mid("c2", now),
        ]
    };
    run(&mut st, &c, T0 + 60, &snaps(T0 + 60));
    let orders_before: Vec<(String, Decimal, Decimal)> = st
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| (o.id.clone(), o.limit, o.remaining()))
        .collect();
    assert_eq!(orders_before.len(), 2);
    let capital_before = st.capital.clone();
    let need_before = completion_need(&st, &c, None);

    let mut back = reload(&st);
    check_books(&back, &c, "after reload");
    assert_eq!(back.capital, capital_before);
    assert_eq!(completion_need(&back, &c, None), need_before);
    // The config survives a round trip with every new field.
    let cfg_back: GdsmConfig = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
    assert_eq!(cfg_back, c);

    let r = run(&mut back, &cfg_back, T0 + 70, &snaps(T0 + 70));
    assert!(r.placed.is_empty(), "{:?}", r.placed);
    let orders_after: Vec<(String, Decimal, Decimal)> = back
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| (o.id.clone(), o.limit, o.remaining()))
        .collect();
    assert_eq!(orders_after, orders_before);
}

// =====================================================================================
// Completion reserve and capital
// =====================================================================================

#[test]
fn completion_need_counts_each_obligation_once() {
    let c = balanced("10000");
    // 100 YES at 0.40: the completion costs at most 100 × 0.58.
    let mut st = held("10000", "c1", Leg::Yes, "100", "40");
    assert_eq!(completion_need(&st, &c, None), d("58"));
    // A resting second-leg bid already holds its cash; only the gap up to the cap remains.
    run(
        &mut st,
        &c,
        T0 + 60,
        &[mk(
            "c1",
            T0 + 60,
            bk("0.40", "0.43", "5000"),
            bk("0.50", "0.53", "5000"),
        )],
    );
    let bid = live_buys(&st, "c1", Leg::No)[0].clone();
    assert_eq!(bid.reserved_usd, d("50"));
    assert_eq!(completion_need(&st, &c, None), d("8"));
    // A prospective first leg elsewhere adds its own worst-case completion.
    assert_eq!(
        completion_need(&st, &c, Some(("c2", Leg::Yes, d("81"), d("0.47")))),
        d("8") + d("81") * d("0.51")
    );
    // The two bids of one paired entry are one obligation, not two.
    let mut paired = fresh("10000");
    let both = completion_need(&paired, &c, Some(("c3", Leg::Yes, d("81"), d("0.47"))));
    paired.orders.push(RestingOrder {
        condition_id: "c3".into(),
        leg: Leg::Yes,
        limit: d("0.47"),
        original_shares: d("81"),
        reserved_usd: d("38.07"),
        ..RestingOrder::default()
    });
    let with_no = completion_need(&paired, &c, Some(("c3", Leg::No, d("81"), d("0.50"))));
    assert!(with_no < both, "{with_no} vs {both}");
}

/// Free cash that the open positions need for their second legs is not spent on a new
/// first leg. With the reserve switched off the same order is placed.
#[test]
fn insufficient_completion_budget_refuses_the_new_first_leg() {
    let mut c = balanced("100");
    c.completion_reserve_pct = d("100");
    // Wide fixed caps: this test is about cash, not about the unpaired limits.
    c.exposure_limits_pct = None;
    c.shared_event_exposure_usd = None;
    c.max_unpaired_per_market_usd = d("100");
    c.max_event_group_unpaired_usd = d("100");
    c.max_unpaired_total_usd = d("100");
    // Three open first legs of 20 shares at 0.40 took $24; completing them costs up to
    // 60 × 0.58 = $34.80 and only $46 of deployable room is left.
    let build = || {
        let mut st = fresh("100");
        for cid in ["a", "b", "c"] {
            hold(&mut st, cid, Leg::Yes, "20", "8");
        }
        venue_min(&mut st, "new", "5");
        st
    };
    let mut st = build();
    assert_eq!(completion_need(&st, &c, None), d("34.80"));
    let room = c.max_deployed_usd - st.capital.deployed();
    assert_eq!(room, d("46"));

    // Raise the need above the room: the holders' completion now needs more than is free.
    for cid in ["a", "b", "c"] {
        st.markets
            .get_mut(cid)
            .unwrap()
            .add(Leg::Yes, d("10"), d("4"), T0);
        st.capital.available -= d("4");
        st.capital.invested += d("4");
    }
    assert_eq!(completion_need(&st, &c, None), d("52.20"));
    let report = run(&mut st, &c, T0, &[mid("new", T0)]);
    assert!(all_live(&st, "new").is_empty(), "{:?}", report.placed);
    assert!(
        rejected(&report, "REJECT_QUOTE_COMPLETION_RESERVE"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("completion_reserve"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_cash"));

    // Same state without a reserve: the order is placed (the earlier behaviour).
    let mut off = c.clone();
    off.completion_reserve_pct = zero();
    let mut st2 = build();
    for cid in ["a", "b", "c"] {
        st2.markets
            .get_mut(cid)
            .unwrap()
            .add(Leg::Yes, d("10"), d("4"), T0);
        st2.capital.available -= d("4");
        st2.capital.invested += d("4");
    }
    run(&mut st2, &off, T0, &[mid("new", T0)]);
    assert_eq!(all_live(&st2, "new").len(), 1);
}

/// When the reserve leaves room for a smaller pair, the order is shrunk, not refused.
#[test]
fn completion_reserve_shrinks_an_order_that_only_partly_fits() {
    let mut c = balanced("10000");
    c.completion_reserve_pct = d("100");
    c.max_deployed_usd = d("110");
    let mut st = held("10000", "a", Leg::Yes, "100", "40");
    // Room 70, need 58: $12 is free for a new pair. Each share costs 0.47 now and up to 0.51
    // later, so twelve shares fit.
    let report = run(&mut st, &c, T0, &[mid("new", T0)]);
    let o = all_live(&st, "new");
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    assert_eq!(o[0].original_shares, d("12"));
    let room_after = c.max_deployed_usd - st.capital.deployed();
    assert!(room_after >= completion_need(&st, &c, None));
}

#[test]
fn simultaneous_first_leg_fills_each_get_one_second_leg_without_double_reserve() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    let cids = ["m1", "m2", "m3"];
    let snaps = |now: i64| cids.iter().map(|c| mid(c, now)).collect::<Vec<_>>();
    run(&mut st, &c, T0, &snaps(T0));
    let firsts: Vec<RestingOrder> = cids
        .iter()
        .map(|cid| all_live(&st, cid)[0].clone())
        .collect();

    // All three first legs fill in the same step.
    let mut filled = snaps(T0 + 10);
    for (snap, first) in filled.iter_mut().zip(&firsts) {
        let through = (first.limit - d("0.01")).to_string();
        snap.trades = vec![sell(
            &format!("p-{}", snap.condition_id),
            first.leg,
            &through,
            "500",
            T0 + 5,
        )];
    }
    let report = run(&mut st, &c, T0 + 10, &filled);
    assert_eq!(report.new_fills.len(), 3);
    let mut reserved = zero();
    for (cid, first) in cids.iter().zip(&firsts) {
        let second = live_buys(&st, cid, first.leg.other());
        assert_eq!(second.len(), 1, "{cid}: {:?}", actions(&report));
        assert_eq!(second[0].original_shares, first.original_shares);
        assert!(live_buys(&st, cid, first.leg).is_empty());
        reserved += second[0].reserved_usd;
    }
    assert_eq!(st.capital.reserved, reserved);
    assert_eq!(
        st.capital.invested,
        firsts
            .iter()
            .map(|o| o.original_shares * o.limit)
            .sum::<Decimal>()
    );
}

/// Several positions need their second leg and the cash covers only part: orders are placed
/// while cash lasts, the next one is cut to what is left, the last is refused with the cash
/// reason. Cash never goes negative and nothing is reserved twice.
#[test]
fn several_mandatory_second_legs_share_the_cash_that_is_left() {
    let mut c = balanced("1000");
    c.max_deployed_usd = d("1000");
    let mut st = fresh("1000");
    for cid in ["a", "b", "c"] {
        hold(&mut st, cid, Leg::Yes, "700", "280");
    }
    assert_eq!(st.capital.available, d("160"));
    let snaps: Vec<MarketSnap> = ["a", "b", "c"]
        .iter()
        .map(|cid| {
            mk(
                cid,
                T0 + 60,
                bk("0.40", "0.43", "5000"),
                bk("0.50", "0.53", "5000"),
            )
        })
        .collect();
    let report = run(&mut st, &c, T0 + 60, &snaps);
    let sizes: Vec<Decimal> = ["a", "b", "c"]
        .iter()
        .map(|cid| {
            live_buys(&st, cid, Leg::No)
                .iter()
                .map(|o| o.original_shares)
                .sum()
        })
        .collect();
    // $160 at 0.50 buys 320 shares: one order takes them, the others have nothing left.
    assert_eq!(
        sizes.iter().copied().sum::<Decimal>(),
        d("320"),
        "{sizes:?}"
    );
    assert_eq!(st.capital.available, zero());
    assert!(
        rejected(&report, "REJECT_QUOTE_INSUFFICIENT_CASH"),
        "{:?}",
        actions(&report)
    );
    assert!(st.stats.refusals.contains_key("insufficient_cash"));
    assert!(!st.stats.refusals.contains_key("deployed_limit"));
}

// =====================================================================================
// Exposure limits
// =====================================================================================

#[test]
fn first_leg_respects_the_unpaired_caps_and_a_completing_leg_is_exempt() {
    // Fixed dollars so the caps are easy to read: the first leg at 0.47 × 81 = $38.07.
    let mut c = balanced("10000");
    c.exposure_limits_pct = None;
    c.shared_event_exposure_usd = None;
    c.max_unpaired_per_market_usd = d("30");
    c.max_event_group_unpaired_usd = d("5000");
    c.max_unpaired_total_usd = d("5000");
    let mut st = fresh("10000");
    let report = run(&mut st, &c, T0, &[mid("c1", T0)]);
    assert!(all_live(&st, "c1").is_empty());
    // Hybrid refuses the first-leg-only entry before it reaches placement.
    assert!(
        rejected(&report, "REJECT_QUOTE_UNPAIRED_MARKET")
            || report
                .audits
                .iter()
                .any(|a| a.action == "HYBRID_FALLBACK_EXPOSURE_LIMIT"),
        "{:?}",
        report
            .audits
            .iter()
            .map(|a| a.action.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(st.stats.refusals.get("exposure_limit"), Some(&1));

    // A completing second leg far above the same cap is still placed in full.
    let mut st = held("10000", "c2", Leg::Yes, "400", "160");
    let report = run(
        &mut st,
        &c,
        T0 + 60,
        &[mk(
            "c2",
            T0 + 60,
            bk("0.40", "0.43", "5000"),
            bk("0.50", "0.53", "5000"),
        )],
    );
    let o = live_buys(&st, "c2", Leg::No);
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    assert_eq!(o[0].reserved_usd, d("200"));
}

// =====================================================================================
// Minimums, liquidity, diagnostics
// =====================================================================================

#[test]
fn a_pair_below_the_venue_minimum_is_refused_with_its_own_reason() {
    let c = balanced("100");
    let mut st = fresh("100");
    venue_min(&mut st, "c1", "15");
    let report = run(&mut st, &c, T0, &[mid("c1", T0)]);
    assert!(all_live(&st, "c1").is_empty());
    assert!(
        rejected(&report, "REJECT_QUOTE_BELOW_MINIMUM"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("below_venue_minimum"), Some(&1));
}

#[test]
fn order_size_follows_displayed_liquidity() {
    let c = balanced("10000");
    assert_eq!(
        c.pair_sizing.as_ref().unwrap().liquidity_fraction,
        d("0.20")
    );
    // 100 shares displayed on the thinner leg: one order may be 20 % of that.
    let mut st = fresh("10000");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.47", "0.50", "400"),
            bk("0.50", "0.53", "150"),
        )],
    );
    let o = all_live(&st, "c1");
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    assert_eq!(o[0].original_shares, d("30"));

    // Too thin for the smallest order: refused as a liquidity limit, not as a cash problem.
    let mut st = fresh("10000");
    venue_min(&mut st, "c2", "5");
    let report = run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c2",
            T0,
            bk("0.47", "0.50", "200"),
            bk("0.50", "0.53", "150"),
        )],
    );
    let o = all_live(&st, "c2");
    assert_eq!(o.len(), 1, "{:?}", actions(&report));
    let mut thin = c.clone();
    thin.min_depth_usd = d("1");
    let mut st = fresh("10000");
    venue_min(&mut st, "c3", "5");
    let report = run(
        &mut st,
        &thin,
        T0,
        &[mk(
            "c3",
            T0,
            bk("0.47", "0.50", "400"),
            bk("0.50", "0.53", "20"),
        )],
    );
    assert!(all_live(&st, "c3").is_empty());
    assert!(
        rejected(&report, "REJECT_QUOTE_LIQUIDITY_SIZE"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("liquidity_size"), Some(&1));
}

/// Free cash and the configured deployment limit are reported apart. The old
/// `insufficient_capital` bucket no longer exists.
#[test]
fn refusal_buckets_separate_cash_from_the_deployed_limit() {
    // Plenty of cash, `max_deployed_usd` exhausted.
    let mut c = balanced("10000");
    c.max_deployed_usd = d("41");
    let mut st = held("10000", "a", Leg::Yes, "100", "40");
    let report = run(&mut st, &c, T0, &[mid("new", T0)]);
    assert!(
        rejected(&report, "REJECT_QUOTE_DEPLOYED_LIMIT"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("deployed_limit"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_cash"));
    assert!(!st.stats.refusals.contains_key("insufficient_capital"));

    // Legacy sizing keeps its action code and now lands in the right bucket too.
    let mut legacy = paper_10k();
    legacy.max_deployed_usd = d("45");
    let mut st = held("10000", "a", Leg::Yes, "100", "40");
    let report = run(&mut st, &legacy, T0, &[mid("new", T0)]);
    assert!(
        rejected(&report, "REJECT_QUOTE_CAPITAL_LIMIT"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("deployed_limit"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_capital"));
}

/// One stale book among fresh ones is refused as `stale_book`, and a technical-capacity pause
/// is counted under its own name, not as a capital or strategy refusal.
#[test]
fn stale_book_and_technical_capacity_have_their_own_buckets() {
    let c = balanced("10000");
    let mut stale = mid("s", T0);
    stale.book_ts = T0 - 10_000;
    let mut st = fresh("10000");
    let report = run(&mut st, &c, T0, &[stale, mid("ok", T0)]);
    assert!(all_live(&st, "s").is_empty());
    assert_eq!(all_live(&st, "ok").len(), 1, "{:?}", actions(&report));
    assert_eq!(
        st.stats.refusals.get("stale_book"),
        Some(&1),
        "{:?}",
        st.stats.refusals
    );

    let mut st = fresh("10000");
    st.technical_reduce_only = true;
    run(&mut st, &c, T0, &[mid("c1", T0)]);
    assert!(all_live(&st, "c1").is_empty());
    assert_eq!(st.stats.refusals.get("technical_capacity"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_cash"));
    assert!(!st.stats.refusals.contains_key("deployed_limit"));
}

// =====================================================================================
// Control arm
// =====================================================================================

/// A stored config without the new fields behaves as before: cheaper leg, tick walk, dollar
/// clip, clip-capped second leg, no completion reserve.
#[test]
fn stored_config_without_the_new_fields_keeps_the_earlier_behaviour() {
    let mut json = serde_json::to_value(paper_10k()).unwrap();
    let obj = json.as_object_mut().unwrap();
    for key in [
        "pair_sizing",
        "second_leg_full_remainder",
        "completion_reserve_pct",
        "first_leg_selection",
        "first_leg_quote",
        "first_leg_preferred",
    ] {
        assert!(!obj.contains_key(key));
    }
    let mut c: GdsmConfig = serde_json::from_value(json).unwrap();
    assert_eq!(c, paper_10k());
    c.late_print_grace_secs = 0;

    // Tick walk: 0.49 + 0.50 breaks the ceiling at the touch, so the bid rests one tick down.
    let mut st = fresh("10000");
    run(
        &mut st,
        &c,
        T0,
        &[mk(
            "c1",
            T0,
            bk("0.49", "0.50", "2000"),
            bk("0.50", "0.51", "2000"),
        )],
    );
    let o = all_live(&st, "c1");
    assert_eq!(o.len(), 1);
    assert_eq!((o[0].leg, o[0].limit), (Leg::Yes, d("0.48")));
    assert_eq!(o[0].original_shares, d("83"), "floor(40 / 0.48)");
}

/// A leg whose own bid is too thin to open is not a candidate, so the other leg opens the
/// pair. Admission (`selection::execution`) relies on this when it accepts a market on its
/// second-cheapest leg.
#[test]
fn a_leg_that_cannot_be_opened_is_not_a_candidate() {
    let c = balanced("10000");
    let st = fresh("10000");
    let side = |bid: &str, size: &str, ask: &str| Book {
        bids: vec![
            Level {
                price: d(bid),
                size: d(size),
            },
            Level {
                price: d(bid) - d("0.01"),
                size: d("2000"),
            },
        ],
        asks: vec![Level {
            price: d(ask),
            size: d("2000"),
        }],
        tick_size: d("0.01"),
    };
    // Both books are deep one tick down, so the market screen passes. At the touch YES
    // holds $45 (< min_depth_usd 50) and NO holds $107.
    let mut snap = mk(
        "open",
        T0,
        side("0.30", "150", "0.33"),
        side("0.67", "160", "0.70"),
    );
    let choice = pair_entry::choose_first_leg(&st, &c, &snap, T0, d("0.30"), d("0.67"), None);
    assert_eq!(choice.candidates.len(), 1, "{}", choice.note());
    assert_eq!(choice.leg, Leg::No, "{}", choice.note());
    assert_eq!(choice.limit, Some(d("0.67")));
    let report = run(&mut fresh("10000"), &c, T0, &[snap.clone()]);
    assert_eq!(report.placed.len(), 1, "{:?}", report.notes);

    // Neither leg can open: no price, no order.
    snap.no.bids[0].size = d("60");
    let choice = pair_entry::choose_first_leg(&st, &c, &snap, T0, d("0.30"), d("0.67"), None);
    assert!(choice.candidates.is_empty() && choice.limit.is_none());
    let report = run(&mut fresh("10000"), &c, T0, &[snap]);
    assert!(report.placed.is_empty(), "{:?}", report.notes);
}
