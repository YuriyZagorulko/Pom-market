//! Completing a pair: the second leg covers the whole remainder, a partial first fill
//! gets a second leg for exactly the filled shares, dust is not chased, a cancel that is
//! still pending blocks a duplicate, and a restart places nothing twice.
//!
//! A child module of `engine`. Everything runs in memory through `step`: no database, no
//! network, no worker. The scenarios check mechanics and accounting invariants. They say
//! nothing about profitability: the books are scripted, not recorded.

use super::*;
use crate::gdsm::profiles::adaptive_maker_inventory_config;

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
        tape_since: 0,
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

/// The same market a moment earlier, with NO two ticks higher: the best bids sum to 0.99,
/// above the pair ceiling, so one leg is bid (YES, the cheaper one) and not a pair. When
/// NO comes down to `mid`, the second leg fits its cap at the touch.
fn opening(cid: &str, now: i64) -> MarketSnap {
    mk(
        cid,
        now,
        bk("0.47", "0.50", "2000"),
        bk("0.52", "0.55", "2000"),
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

/// The strategy profile at `bankroll` with the entry valuation off, so a scripted book
/// with no tape still opens a position, and without late-print grace so cancels are in
/// step.
fn balanced(bankroll: &str) -> GdsmConfig {
    let mut c = adaptive_maker_inventory_config(d(bankroll));
    c.maker_quoting = crate::gdsm::maker_quote::MakerQuotingConfig::mechanics();
    c.late_print_grace_secs = 0;
    // This suite is about the second leg and MERGE; the SELL exit has its own suite.
    c.hybrid_exit.allow_sell = false;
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
            let ask = book.best_ask().map(|l| l.price);
            let bid = book.best_bid().map(|l| l.price);
            for id in &report.placed {
                let Some(o) = st
                    .orders
                    .iter()
                    .find(|o| &o.id == id && o.condition_id == snap.condition_id && o.leg == leg)
                else {
                    continue;
                };
                // Post-only on both sides: a bid rests below the ask, an ask above the bid.
                if o.side == OrderSide::Buy {
                    if let Some(ask) = ask {
                        assert!(
                            o.limit < ask,
                            "bid {} at {} crosses ask {ask}",
                            o.id,
                            o.limit
                        );
                    }
                } else if let Some(bid) = bid {
                    assert!(
                        o.limit > bid,
                        "ask {} at {} crosses bid {bid}",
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
// Second leg: full remainder, partial fills, no overbuy
// =====================================================================================

/// 571 shares of YES at 0.07, NO touch 0.90 inside the cap 0.91: the second leg covers all
/// 571, far above one order's notional.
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
    run(&mut st, &c, T0, &[opening("c1", T0)]);
    assert_eq!(all_live(&st, "c1").len(), 1, "one leg, not a pair");
    let first = all_live(&st, "c1")[0].clone();
    // One order of the profile: $50 at 0.47.
    assert_eq!(first.original_shares, d("106"));

    // The whole first leg trades through.
    let mut s1 = mid("c1", T0 + 10);
    let through = (first.limit - d("0.01")).to_string();
    s1.trades = vec![sell("p1", first.leg, &through, "500", T0 + 5)];
    let r1 = run(&mut st, &c, T0 + 10, &[s1]);
    assert_eq!(
        r1.new_fills.iter().map(|f| f.shares).sum::<Decimal>(),
        d("106")
    );
    let second_leg = first.leg.other();
    let second = live_buys(&st, "c1", second_leg);
    assert_eq!(second.len(), 1, "{:?}", actions(&r1));
    assert_eq!(second[0].original_shares, d("106"), "the whole remainder");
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
    assert_eq!(r2.new_merges[0].shares, d("106"));
    assert!(r2.new_merges[0].pnl > zero());
    assert!(st.capital.available > before);
    assert_eq!(st.capital.realized, r2.new_merges[0].pnl);

    // Freed capital is reused: the market can open again.
    let r3 = run(&mut st, &c, T0 + 30, &[mid("c1", T0 + 30)]);
    assert!(!all_live(&st, "c1").is_empty(), "{:?}", actions(&r3));
    assert!(st.capital.equity() >= d("10000"));
}

#[test]
fn partial_first_fill_gets_a_second_leg_for_exactly_the_filled_shares() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    run(&mut st, &c, T0, &[opening("c1", T0)]);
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
            opening("c2", now),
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

    let mut back = reload(&st);
    check_books(&back, &c, "after reload");
    assert_eq!(back.capital, capital_before);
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
fn simultaneous_first_leg_fills_each_get_one_second_leg_without_double_reserve() {
    let c = balanced("10000");
    let mut st = fresh("10000");
    let cids = ["m1", "m2", "m3"];
    let snaps = |now: i64| cids.iter().map(|c| mid(c, now)).collect::<Vec<_>>();
    let opened: Vec<MarketSnap> = cids.iter().map(|c| opening(c, T0)).collect();
    run(&mut st, &c, T0, &opened);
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
    // Fixed dollars so the caps are easy to read: one order is $50, the market limit $30.
    let mut c = balanced("10000");
    c.exposure_limits_pct = None;
    c.shared_event_exposure_usd = None;
    c.max_unpaired_per_market_usd = d("30");
    c.max_event_group_unpaired_usd = d("5000");
    c.max_unpaired_total_usd = d("5000");
    let mut st = fresh("10000");
    let report = run(&mut st, &c, T0, &[opening("c1", T0)]);
    assert!(all_live(&st, "c1").is_empty());
    assert!(
        rejected(&report, "REJECT_QUOTE_UNPAIRED_MARKET"),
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

/// Free cash and the configured deployment limit are reported apart. The old
/// `insufficient_capital` bucket no longer exists.
#[test]
fn refusal_buckets_separate_cash_from_the_deployed_limit() {
    // Plenty of cash, `max_deployed_usd` exhausted.
    let mut c = balanced("10000");
    c.max_deployed_usd = d("41");
    let mut st = held("10000", "a", Leg::Yes, "100", "40");
    let report = run(&mut st, &c, T0, &[opening("new", T0)]);
    assert!(
        rejected(&report, "REJECT_QUOTE_CAPITAL_LIMIT"),
        "{:?}",
        actions(&report)
    );
    assert_eq!(st.stats.refusals.get("deployed_limit"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_cash"));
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
    let report = run(&mut st, &c, T0, &[stale, opening("ok", T0)]);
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
    run(&mut st, &c, T0, &[opening("c1", T0)]);
    assert!(all_live(&st, "c1").is_empty());
    assert_eq!(st.stats.refusals.get("technical_capacity"), Some(&1));
    assert!(!st.stats.refusals.contains_key("insufficient_cash"));
    assert!(!st.stats.refusals.contains_key("deployed_limit"));
}

// =====================================================================================
// Control arm
// =====================================================================================
