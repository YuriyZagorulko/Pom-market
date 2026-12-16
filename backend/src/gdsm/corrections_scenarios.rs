//! Regression scenarios for the 2026-12-10 paper-strategy corrections.
//!
//! A child module of `engine` (like `fill_scenarios`), so it can drive the private fill
//! matcher as well as the public `step`. Everything is in memory: no database, no network,
//! no running strategy.
//!
//! * `g*`: simulator price integrity (fill cases 1-8 of the correction brief).
//! * `f*`: tick-size-aware pricing.
//! * `h*`: stale and unsupported orders.
//! * `a_` .. `e_`: strategy scenarios A-E. F, G and H are the groups above.

use super::*;

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn bk(bid: &str, ask: &str, tick: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d("500"),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d("500"),
        }],
        tick_size: d(tick),
    }
}

fn mk(now: i64, yes: Book, no: Book) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "g1".into(),
        title: "Corrections fixture".into(),
        yes_token: "yes".into(),
        no_token: "no".into(),
        yes,
        no,
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: d("0.01"),
        liquidity_usd: d("5000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
    }
}

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.fee_bps = 0;
    // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered by
    // `late_print_scenarios.rs` (F1 2026-12-11).
    c.late_print_grace_secs = 0;
    c
}

fn sell_print(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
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
    cfg: &GdsmConfig,
    mode: QuoteMode,
    now: i64,
    snap: MarketSnap,
) -> StepReport {
    step(
        state,
        StepInput {
            now,
            mode,
            sim: SimMode::Conservative,
            config: cfg,
            snaps: &[snap],
        },
    )
}

fn reload(state: &EngineState) -> EngineState {
    let mut s: EngineState = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
    normalize_engine_after_load(&mut s);
    s
}

fn live_buys(state: &EngineState, leg: Leg) -> Vec<RestingOrder> {
    state
        .orders
        .iter()
        .filter(|o| o.leg == leg && o.side == OrderSide::Buy && o.live())
        .cloned()
        .collect()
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

/// A resting YES buy reserving exactly `limit * shares` (fee 0).
fn rest_yes(state: &mut EngineState, id: &str, limit: &str, shares: &str, ahead: &str) {
    let reserve = d(limit) * d(shares);
    state.orders.push(RestingOrder {
        id: id.into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: d(limit),
        original_shares: d(shares),
        reserved_usd: reserve,
        status: OrderStatus::Open,
        placed_ts: T0,
        queue_ahead: Some(d(ahead)),
        queue_estimated: true,
        updated_at: T0,
        leg_role: OrderLegRole::FirstLeg,
        ..Default::default()
    });
    state.capital.available -= reserve;
    state.capital.reserved += reserve;
}

/// The fill matcher alone, for one observation of market `c1`.
fn deliver(state: &mut EngineState, now: i64, trades: Vec<Print>) -> StepReport {
    let mut report = empty_report();
    let mut snap = mk(now, bk("0.47", "0.53", "0.01"), bk("0.45", "0.49", "0.01"));
    snap.trades = trades;
    apply_trades(
        state,
        &cfg(),
        SimMode::Conservative,
        now,
        Regime::Quiet,
        &[snap],
        &mut report,
    );
    report
}

fn order<'a>(state: &'a EngineState, id: &str) -> &'a RestingOrder {
    state.orders.iter().find(|o| o.id == id).unwrap()
}

// ------------------------------------------------------------------------------------------
// G: simulator price integrity
// ------------------------------------------------------------------------------------------

// 1
#[test]
fn g1_a_050_bid_hit_by_a_048_sale_fills_at_050_not_048() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p", Leg::Yes, "0.48", "100", T0 + 3)],
    );
    assert_eq!(r.new_fills.len(), 1);
    let f = &r.new_fills[0];
    assert_eq!(
        f.price,
        d("0.50"),
        "a resting maker bid trades at its own limit"
    );
    assert_eq!(
        f.print_price,
        Some(d("0.48")),
        "the print price is kept for audit"
    );
    assert_eq!(f.notional, d("50"));
    assert_eq!(st.markets["c1"].avg(Leg::Yes), d("0.50"));
    assert_eq!(st.capital.invested, d("50"));
    assert_eq!(st.capital.reserved, zero());
    assert_eq!(st.capital.available, d("9950"));
    assert!(st.capital.identity_ok());
}

// 2
#[test]
fn g2_a_trade_at_051_never_fills_a_050_bid() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p", Leg::Yes, "0.51", "100", T0 + 3)],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(order(&st, "o1").filled_shares, zero());
    assert_eq!(st.capital.reserved, d("50"));
    assert!(st.capital.identity_ok());
}

// 3
#[test]
fn g3_partial_fill_books_only_what_traded_at_the_limit() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p", Leg::Yes, "0.48", "40", T0 + 3)],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].shares, d("40"));
    assert_eq!(r.new_fills[0].price, d("0.50"));
    let o = order(&st, "o1");
    assert_eq!(o.status, OrderStatus::Partial);
    assert_eq!(o.remaining(), d("60"));
    assert_eq!(st.capital.reserved, d("30"), "60 remaining x 0.50");
    assert_eq!(st.capital.invested, d("20"));
    assert!(st.capital.identity_ok());
}

// 4
#[test]
fn g4_two_bids_compete_for_one_print_and_never_exceed_its_size() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "a", "0.50", "30", "0");
    rest_yes(&mut st, "b", "0.50", "30", "0");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p", Leg::Yes, "0.48", "40", T0 + 3)],
    );
    let total: Decimal = r.new_fills.iter().map(|f| f.shares).sum();
    assert_eq!(total, d("40"));
    assert!(r.new_fills.iter().all(|f| f.price == d("0.50")));
    assert_eq!(
        order(&st, "a").filled_shares + order(&st, "b").filled_shares,
        d("40")
    );
    assert!(st.capital.identity_ok());
}

// 5
#[test]
fn g5_several_prints_into_one_bid_all_book_at_the_limit() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![
            sell_print("p1", Leg::Yes, "0.49", "20", T0 + 3),
            sell_print("p2", Leg::Yes, "0.47", "30", T0 + 4),
        ],
    );
    assert_eq!(r.new_fills.len(), 2);
    assert!(r.new_fills.iter().all(|f| f.price == d("0.50")));
    let prints: Vec<_> = r.new_fills.iter().map(|f| f.print_price.unwrap()).collect();
    assert!(prints.contains(&d("0.49")) && prints.contains(&d("0.47")));
    assert_eq!(order(&st, "o1").average_fill_price(), d("0.50"));
    assert_eq!(st.capital.invested, d("25"));
    assert!(st.capital.identity_ok());
}

// 6
#[test]
fn g6_a_print_after_the_cancel_is_effective_never_fills() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    st.orders[0].status = OrderStatus::CancelPending;
    st.orders[0].cancel_effective_ts = Some(T0 + 2);
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p", Leg::Yes, "0.45", "100", T0 + 3)],
    );
    assert!(r.new_fills.is_empty());
    assert_eq!(order(&st, "o1").filled_shares, zero());
    assert_eq!(st.stats.fills_after_effective_cancel, 1);
}

// 7
#[test]
fn g7_a_print_exactly_at_the_limit_fills_only_after_the_queue_ahead() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "100");
    let r = deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p1", Leg::Yes, "0.50", "60", T0 + 3)],
    );
    assert!(r.new_fills.is_empty(), "60 traded, 100 was ahead");
    assert_eq!(order(&st, "o1").queue_ahead, Some(d("40")));
    let r = deliver(
        &mut st,
        T0 + 6,
        vec![sell_print("p2", Leg::Yes, "0.50", "70", T0 + 4)],
    );
    assert_eq!(r.new_fills.len(), 1);
    assert_eq!(r.new_fills[0].shares, d("30"));
    assert_eq!(r.new_fills[0].price, d("0.50"));
    assert!(st.capital.identity_ok());
}

// 8
#[test]
fn g8_cash_reserve_and_position_after_each_fill() {
    let mut st = EngineState::new(d("10000"));
    rest_yes(&mut st, "o1", "0.50", "100", "0");
    assert_eq!(
        (st.capital.available, st.capital.reserved),
        (d("9950"), d("50"))
    );
    deliver(
        &mut st,
        T0 + 5,
        vec![sell_print("p1", Leg::Yes, "0.48", "25", T0 + 3)],
    );
    assert_eq!(st.capital.available, d("9950"));
    assert_eq!(st.capital.reserved, d("37.5"));
    assert_eq!(st.capital.invested, d("12.5"));
    assert_eq!(st.markets["c1"].yes_shares, d("25"));
    assert!(st.capital.identity_ok());
    deliver(
        &mut st,
        T0 + 6,
        vec![sell_print("p2", Leg::Yes, "0.45", "25", T0 + 4)],
    );
    assert_eq!(st.capital.reserved, d("25"));
    assert_eq!(st.capital.invested, d("25"));
    assert_eq!(st.markets["c1"].yes_shares, d("50"));
    assert_eq!(
        st.markets["c1"].yes_cost,
        d("25"),
        "both fills at 0.50, not 0.48/0.45"
    );
    assert!(st.capital.identity_ok());
    // Metrics: no fill above its limit; the price forgone versus the prints is visible.
    let m = super::super::metrics::compute(&st, &cfg(), T0 + 6);
    assert_eq!(m.execution.fills_above_limit, 0);
    assert_eq!(
        m.execution.price_improvement_forgone_usd,
        d("25") * d("0.02") + d("25") * d("0.05")
    );
}

// ------------------------------------------------------------------------------------------
// F: tick-size-aware pricing
// ------------------------------------------------------------------------------------------

#[test]
fn f1_quiet_bid_joins_the_touch_on_each_tick_grid() {
    for (tick, bid, ask) in [
        ("0.01", "0.45", "0.47"),
        ("0.001", "0.452", "0.455"),
        ("0.005", "0.450", "0.460"),
    ] {
        let px = post_only_bid(&bk(bid, ask, tick), Regime::Quiet, zero(), zero()).unwrap();
        assert_eq!(px, d(bid), "tick {tick}");
        assert_eq!((px / d(tick)).fract(), zero(), "on the {tick} grid");
    }
}

#[test]
fn f2_off_grid_prices_round_down_to_the_tick() {
    assert_eq!(floor_to_tick(d("0.4537"), d("0.001")), d("0.453"));
    assert_eq!(floor_to_tick(d("0.457"), d("0.005")), d("0.455"));
    assert_eq!(floor_to_tick(d("0.459"), d("0.01")), d("0.45"));
    let px = post_only_bid(
        &bk("0.4537", "0.4600", "0.001"),
        Regime::Quiet,
        zero(),
        zero(),
    )
    .unwrap();
    assert_eq!(px, d("0.453"));
}

#[test]
fn f3_shading_is_counted_in_ticks_of_the_book_not_in_cents() {
    // Trending shades one tick; a full flow shade (0.01) is one more tick.
    let fine = bk("0.452", "0.455", "0.001");
    let coarse = bk("0.45", "0.47", "0.01");
    assert_eq!(
        post_only_bid(&fine, Regime::Trending, zero(), zero()),
        Some(d("0.451"))
    );
    assert_eq!(
        post_only_bid(&coarse, Regime::Trending, zero(), zero()),
        Some(d("0.44"))
    );
    assert_eq!(
        post_only_bid(&fine, Regime::Quiet, zero(), d("0.01")),
        Some(d("0.451"))
    );
    assert_eq!(
        post_only_bid(&coarse, Regime::Quiet, zero(), d("0.01")),
        Some(d("0.44"))
    );
    // The old flat $0.01 shade would have put the fine-tick bid ten ticks back, at 0.442.
    assert_ne!(
        post_only_bid(&fine, Regime::Quiet, zero(), d("0.01")),
        Some(d("0.442"))
    );
}

#[test]
fn f4_price_boundaries() {
    // Lowest valid price is one tick; shading below it leaves no bid.
    assert_eq!(
        post_only_bid(
            &bk("0.001", "0.003", "0.001"),
            Regime::Quiet,
            zero(),
            zero()
        ),
        Some(d("0.001"))
    );
    assert_eq!(
        post_only_bid(
            &bk("0.001", "0.003", "0.001"),
            Regime::Trending,
            zero(),
            zero()
        ),
        None
    );
    // Top of the range stays strictly below the ask.
    assert_eq!(
        post_only_bid(
            &bk("0.998", "0.999", "0.001"),
            Regime::Quiet,
            zero(),
            zero()
        ),
        Some(d("0.998"))
    );
    // A crossed or locked book has no post-only price.
    assert_eq!(
        post_only_bid(&bk("0.50", "0.50", "0.01"), Regime::Quiet, zero(), zero()),
        None
    );
    assert_eq!(buy_on_tick(&bk("0.45", "0.47", "0.01"), d("0.47")), None);
}

#[test]
fn f5_missing_or_invalid_tick_metadata_never_prices_a_bid() {
    for tick in ["0", "-0.01", "0.003", "0.5", "0.15"] {
        assert_eq!(valid_tick(d(tick)), None, "tick {tick}");
        let b = bk("0.45", "0.47", tick);
        assert!(!b.valid(), "tick {tick}");
        assert_eq!(
            post_only_bid(&b, Regime::Quiet, zero(), zero()),
            None,
            "tick {tick}"
        );
        assert_eq!(buy_on_tick(&b, d("0.45")), None, "tick {tick}");
    }
    for tick in ["0.1", "0.01", "0.005", "0.001", "0.0001"] {
        assert_eq!(valid_tick(d(tick)), Some(d(tick)));
    }
}

#[test]
fn f6_engine_quotes_on_the_grid_of_each_book() {
    let c = cfg();
    for (tick, yes, no) in [
        (
            "0.01",
            bk("0.40", "0.43", "0.01"),
            bk("0.52", "0.55", "0.01"),
        ),
        (
            "0.001",
            bk("0.402", "0.405", "0.001"),
            bk("0.521", "0.524", "0.001"),
        ),
    ] {
        let mut st = EngineState::new(d("10000"));
        let r = run(&mut st, &c, QuoteMode::Hybrid, T0, mk(T0, yes, no));
        assert!(!r.placed.is_empty(), "tick {tick}: {:?}", r.notes);
        for o in st.orders.iter().filter(|o| o.live()) {
            assert_eq!(
                (o.limit / d(tick)).fract(),
                zero(),
                "tick {tick}: limit {}",
                o.limit
            );
        }
    }
}

#[test]
fn f7_a_book_without_tick_metadata_is_not_quoted() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    let r = run(
        &mut st,
        &c,
        QuoteMode::Hybrid,
        T0,
        mk(T0, bk("0.40", "0.43", "0"), bk("0.52", "0.55", "0.01")),
    );
    assert!(r.placed.is_empty(), "{:?}", r.notes);
    assert!(st.orders.is_empty());
}

// ------------------------------------------------------------------------------------------
// Strategy scenarios A-E
// ------------------------------------------------------------------------------------------

/// A: both legs inside the ceiling at the bids: both rest, both fill, the pair merges at a
/// pair cost inside `max_pair_cost`.
#[test]
fn a_valid_pair_rests_both_legs_and_merges_inside_the_ceiling() {
    let c = cfg();
    let mut st = EngineState::new(d("10000"));
    run(
        &mut st,
        &c,
        QuoteMode::Hybrid,
        T0,
        mk(T0, bk("0.40", "0.43", "0.01"), bk("0.52", "0.55", "0.01")),
    );
    let yes = live_buys(&st, Leg::Yes);
    let no = live_buys(&st, Leg::No);
    assert_eq!((yes.len(), no.len()), (1, 1));
    assert!(pair_ok(&c, yes[0].limit, no[0].limit));
    let mut f = mk(
        T0 + 5,
        bk("0.40", "0.43", "0.01"),
        bk("0.52", "0.55", "0.01"),
    );
    f.trades = vec![
        sell_print("y", Leg::Yes, "0.39", "5000", T0 + 4),
        sell_print("n", Leg::No, "0.51", "5000", T0 + 4),
    ];
    let r = run(&mut st, &c, QuoteMode::Hybrid, T0 + 5, f);
    assert!(!r.new_merges.is_empty(), "{:?}", r.notes);
    for m in &st.merges {
        let cost = (m.yes_cost + m.no_cost) / m.shares;
        assert!(cost <= c.max_pair_cost, "pair cost {cost}");
    }
    for fill in &st.fills {
        let o = st.orders.iter().find(|o| o.id == fill.order_id).unwrap();
        assert_eq!(fill.price, o.limit);
    }
    assert!(st.capital.identity_ok());
}

/// B: the missing side cannot be bought inside the ceiling at any passive price the first
/// leg may use: no first leg is placed, in any quote mode.
#[test]
fn b_no_first_leg_without_a_completion_path() {
    let c = cfg();
    for mode in [
        QuoteMode::Hybrid,
        QuoteMode::Asymmetric,
        QuoteMode::Sequential,
    ] {
        let mut st = EngineState::new(d("10000"));
        let r = run(
            &mut st,
            &c,
            mode,
            T0,
            mk(T0, bk("0.40", "0.42", "0.01"), bk("0.70", "0.73", "0.01")),
        );
        assert!(r.placed.is_empty(), "{mode:?}: {:?}", r.notes);
        assert!(st.orders.is_empty());
    }
}

fn one_sided_yes(now: i64) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "Corrections fixture");
    inv.yes_shares = d("100");
    inv.yes_cost = d("50");
    inv.first_fill_ts = Some(now - 3_600);
    inv.unpaired_since = Some(now - 3_600);
    inv.last_fill_ts = Some(now - 3_600);
    inv.phase = InventoryPhase::SecondLegCompletion;
    st.markets.insert("c1".into(), inv);
    st.capital.invested = d("50");
    st.capital.available = d("9950");
    st
}

fn adaptive() -> GdsmConfig {
    let mut c = cfg();
    // The adaptive scorer cannot run under hold-first (`hold_first::validate`).
    c.hold_first = false;
    c.adaptive_unpaired = true;
    c
}

/// C: 100 YES at 0.50. While the NO bid is above the completion cap nothing is bought;
/// once it comes back inside the cap a passive NO bid rests, capped.
#[test]
fn c_completion_resumes_when_the_missing_side_becomes_attractive() {
    let c = adaptive();
    let cap = max_second_leg_price(&c, d("0.50")).unwrap();
    let mut st = one_sided_yes(T0);
    run(
        &mut st,
        &c,
        QuoteMode::Hybrid,
        T0,
        mk(T0, bk("0.47", "0.48", "0.01"), bk("0.56", "0.60", "0.01")),
    );
    assert_eq!(
        st.markets["c1"].last_residual.as_ref().unwrap().decision,
        "hold"
    );
    assert!(live_buys(&st, Leg::No).is_empty());
    assert_eq!(
        st.unpaired_report["c1"].status,
        super::super::positions::CompletionStatus::WaitingForMissingSide
    );

    let inside = floor_to_tick(cap, d("0.01"));
    let back = mk(
        T0 + 600,
        bk("0.47", "0.48", "0.01"),
        bk(
            &inside.to_string(),
            &(inside + d("0.04")).to_string(),
            "0.01",
        ),
    );
    let r = run(&mut st, &c, QuoteMode::Hybrid, T0 + 600, back);
    assert_eq!(
        st.markets["c1"].last_residual.as_ref().unwrap().decision,
        "rest_second_leg",
        "{:?}",
        r.notes
    );
    let no = live_buys(&st, Leg::No);
    assert_eq!(no.len(), 1, "{:?}", r.notes);
    assert!(no[0].limit <= cap, "limit {} cap {cap}", no[0].limit);
    assert!(no[0].original_shares <= d("100"));
    assert!(
        st.orders.iter().all(|o| o.side == OrderSide::Buy),
        "no sale"
    );
    assert_eq!(
        st.unpaired_report["c1"].status,
        super::super::positions::CompletionStatus::PassiveCompletionAvailable
    );
}

/// D: the missing side moves away after entry. The report marks the adverse move and the
/// unrealised loss; nothing is sold and no completion bid is raised above the cap.
#[test]
fn d_adverse_move_is_reassessed_without_a_forced_trade() {
    let c = adaptive();
    let cap = max_second_leg_price(&c, d("0.50")).unwrap();
    let inside = floor_to_tick(cap, d("0.01"));
    let mut st = one_sided_yes(T0);
    run(
        &mut st,
        &c,
        QuoteMode::Hybrid,
        T0,
        mk(
            T0,
            bk("0.47", "0.48", "0.01"),
            bk(
                &inside.to_string(),
                &(inside + d("0.04")).to_string(),
                "0.01",
            ),
        ),
    );
    let first_gap = st.unpaired_report["c1"].completion_gap_ticks;
    assert_eq!(first_gap, Some(zero()));
    let away = mk(
        T0 + 900,
        bk("0.38", "0.40", "0.01"),
        bk("0.60", "0.62", "0.01"),
    );
    run(&mut st, &c, QuoteMode::Hybrid, T0 + 900, away);
    let row = &st.unpaired_report["c1"];
    assert!(row.adverse_move);
    assert_eq!(
        row.status,
        super::super::positions::CompletionStatus::WaitingForMissingSide
    );
    assert!(
        row.unrealized_mid.unwrap() < zero(),
        "marked loss is visible"
    );
    assert_eq!(row.age_secs, Some(3_600 + 900));
    assert!(
        st.orders.iter().all(|o| o.side == OrderSide::Buy),
        "no forced sale"
    );
    assert!(
        live_buys(&st, Leg::No).iter().all(|o| o.limit <= cap),
        "never above the cap"
    );
    // Drawdown follows the marks although nothing was realised.
    assert_eq!(st.capital.realized, zero());
    assert!(st.max_drawdown > zero());
}

/// E2: a paired Hybrid / Simultaneous entry places both bids as first legs and both count in
/// the owner-wide aggregate, so both are checked (they were exempt before the DB test caught it).
#[test]
fn e2_owner_wide_cap_also_covers_paired_hybrid_and_simultaneous_entries() {
    let c = cfg();
    let frame = || mk(T0, bk("0.48", "0.50", "0.01"), bk("0.46", "0.48", "0.01"));
    for mode in [QuoteMode::Hybrid, QuoteMode::Simultaneous] {
        let mut alone = EngineState::new(d("10000"));
        run(&mut alone, &c, mode, T0, frame());
        let entered: Vec<_> = alone.orders.iter().filter(|o| o.live()).collect();
        assert!(!entered.is_empty(), "{mode:?}: control entered nothing");
        assert!(entered.iter().all(|o| o.leg_role == OrderLegRole::FirstLeg));

        // A sibling (empty) is running and another holds the event right up to the cap.
        let mut held = Inventory::new("c9", "g1", "Same event, other market");
        held.no_shares = d("5998");
        held.no_cost = d("2999");
        let mut st = EngineState::new(d("10000"));
        st.shared_exposure = super::super::exposure::contribution([&held], [], |_| None);
        let r = run(&mut st, &c, mode, T0, frame());
        assert!(
            st.orders.iter().all(|o| !o.live()),
            "{mode:?}: {:?}",
            r.notes
        );
        assert!(r
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE"));

        let mut st = EngineState::new(d("10000"));
        st.shared_exposure.unreadable = 1;
        run(&mut st, &c, mode, T0, frame());
        assert!(
            st.orders.iter().all(|o| !o.live()),
            "{mode:?}: unreadable sibling"
        );
    }
}

/// E: another strategy of the same owner already holds the event / outcome. A new first leg
/// that would break the owner-wide cap is refused; this strategy's ledger is untouched.
#[test]
fn e_owner_wide_concentration_blocks_a_new_first_leg() {
    let c = cfg();
    let frame = || mk(T0, bk("0.48", "0.50", "0.01"), bk("0.51", "0.53", "0.01"));
    // Alone, a passive first leg is placed (Asymmetric: one leg at a time).
    let mut alone = EngineState::new(d("10000"));
    run(&mut alone, &c, QuoteMode::Asymmetric, T0, frame());
    assert_eq!(alone.orders.iter().filter(|o| o.live()).count(), 1);

    // Sibling holds 1995 of YES on c1: the outcome cap (max_unpaired_per_market_usd 2000).
    let mut sibling_inv = Inventory::new("c1", "g1", "Corrections fixture");
    sibling_inv.yes_shares = d("3990");
    sibling_inv.yes_cost = d("1995");
    let sibling = super::super::exposure::contribution([&sibling_inv], [], |_| None);
    let mut st = EngineState::new(d("10000"));
    st.shared_exposure = sibling.clone();
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0, frame());
    assert!(st.orders.iter().all(|o| !o.live()), "{:?}", r.notes);
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE"));
    assert_eq!(
        st.capital.available,
        d("10000"),
        "this strategy's ledger is unchanged"
    );

    // Same exposure on the *other* outcome of another market in the event: event cap 3000.
    let mut other = Inventory::new("c9", "g1", "Same event, other market");
    other.no_shares = d("5980");
    other.no_cost = d("2990");
    let mut st = EngineState::new(d("10000"));
    st.shared_exposure = super::super::exposure::contribution([&other], [], |_| None);
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0, frame());
    assert!(st.orders.iter().all(|o| !o.live()));
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE"
            && a.checks
                .iter()
                .any(|k| k.name == "shared_event_exposure_usd")));

    // A sibling whose state could not be read blocks new first legs (unknown is not zero).
    let mut st = EngineState::new(d("10000"));
    st.shared_exposure.unreadable = 1;
    run(&mut st, &c, QuoteMode::Asymmetric, T0, frame());
    assert!(st.orders.iter().all(|o| !o.live()));

    // A different event is not affected.
    let mut st = EngineState::new(d("10000"));
    let mut elsewhere = Inventory::new("c7", "g7", "Unrelated");
    elsewhere.no_shares = d("5980");
    elsewhere.no_cost = d("2990");
    st.shared_exposure = super::super::exposure::contribution([&elsewhere], [], |_| None);
    run(&mut st, &c, QuoteMode::Asymmetric, T0, frame());
    assert_eq!(st.orders.iter().filter(|o| o.live()).count(), 1);
}

// ------------------------------------------------------------------------------------------
// H: stale and unsupported orders
// ------------------------------------------------------------------------------------------

/// Opens a passive YES first leg (0.47 against a 0.51 NO bid: 0.98 all-in, edge 0.02) and
/// returns the state. Before the 2026-12-10 cap correction the edge was subtracted twice
/// and the walk stopped one tick lower, at 0.46.
fn opened_first_leg(c: &GdsmConfig) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    run(
        &mut st,
        c,
        QuoteMode::Asymmetric,
        T0,
        mk(T0, bk("0.48", "0.50", "0.01"), bk("0.51", "0.53", "0.01")),
    );
    let yes = live_buys(&st, Leg::Yes);
    assert_eq!(yes.len(), 1);
    assert_eq!(yes[0].limit, d("0.47"));
    st
}

/// YES moved to 0.60: no first-leg price is feasible and the 0.47 bid is 13 ticks back.
fn moved(now: i64) -> MarketSnap {
    mk(now, bk("0.60", "0.62", "0.01"), bk("0.51", "0.53", "0.01"))
}

#[test]
fn h1_no_target_outside_the_band_is_confirmed_then_cancelled_once() {
    let c = cfg();
    let mut st = opened_first_leg(&c);
    let id = live_buys(&st, Leg::Yes)[0].id.clone();
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, moved(T0 + 10));
    assert!(
        order(&st, &id).live() && order(&st, &id).status != OrderStatus::CancelPending,
        "{:?}",
        r.notes
    );
    assert_eq!(st.no_target_since.get(&id), Some(&(T0 + 10)));
    let at = T0 + 10 + c.order_replacement_confirm_secs;
    let r = run(&mut st, &c, QuoteMode::Asymmetric, at, moved(at));
    assert_eq!(
        order(&st, &id).status,
        OrderStatus::CancelPending,
        "{:?}",
        r.notes
    );
    // Idempotent: the same observation again changes nothing and cancels nothing twice.
    let before = (st.capital.clone(), st.orders.clone());
    let r = run(&mut st, &c, QuoteMode::Asymmetric, at, moved(at));
    assert!(r.cancelled.is_empty());
    assert_eq!(st.capital, before.0);
    assert_eq!(st.orders.len(), before.1.len());
    // Once the cancel is effective the reserve is back and the clock is gone.
    let done = at + c.cancel_delay_secs + 1;
    run(&mut st, &c, QuoteMode::Asymmetric, done, moved(done));
    assert!(!order(&st, &id).live());
    assert!(!st.no_target_since.contains_key(&id));
    assert!(st.capital.identity_ok());
}

#[test]
fn h2_a_target_that_returns_resets_the_clock_and_keeps_the_bid() {
    let c = cfg();
    let mut st = opened_first_leg(&c);
    let id = live_buys(&st, Leg::Yes)[0].id.clone();
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, moved(T0 + 10));
    assert!(st.no_target_since.contains_key(&id));
    let back = mk(
        T0 + 20,
        bk("0.48", "0.50", "0.01"),
        bk("0.51", "0.53", "0.01"),
    );
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 20, back);
    assert!(!st.no_target_since.contains_key(&id));
    assert!(order(&st, &id).live());
}

#[test]
fn h3_restart_keeps_the_no_target_clock_and_cancels_on_schedule() {
    let c = cfg();
    let mut st = opened_first_leg(&c);
    let id = live_buys(&st, Leg::Yes)[0].id.clone();
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, moved(T0 + 10));
    let mut st = reload(&st);
    assert_eq!(
        st.no_target_since.get(&id),
        Some(&(T0 + 10)),
        "the clock survives a restart"
    );
    let at = T0 + 10 + c.order_replacement_confirm_secs;
    run(&mut st, &c, QuoteMode::Asymmetric, at, moved(at));
    assert_eq!(order(&st, &id).status, OrderStatus::CancelPending);
}

#[test]
fn h4_partial_fill_then_cancel_keeps_the_shares_and_releases_the_rest() {
    let c = cfg();
    let mut st = opened_first_leg(&c);
    let id = live_buys(&st, Leg::Yes)[0].id.clone();
    let mut f = mk(
        T0 + 5,
        bk("0.48", "0.50", "0.01"),
        bk("0.51", "0.53", "0.01"),
    );
    f.trades = vec![sell_print("p", Leg::Yes, "0.45", "10", T0 + 4)];
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 5, f);
    assert_eq!(order(&st, &id).filled_shares, d("10"));
    assert_eq!(st.markets["c1"].yes_shares, d("10"));
    let at = T0 + 10 + c.order_replacement_confirm_secs;
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, moved(T0 + 10));
    run(&mut st, &c, QuoteMode::Asymmetric, at, moved(at));
    let done = at + c.cancel_delay_secs + 1;
    run(&mut st, &c, QuoteMode::Asymmetric, done, moved(done));
    assert!(!order(&st, &id).live());
    assert_eq!(st.markets["c1"].yes_shares, d("10"));
    assert_eq!(st.capital.invested, d("4.7"), "10 x 0.47");
    assert!(live_buys(&st, Leg::Yes).is_empty());
    assert!(st.capital.identity_ok());
}

#[test]
fn h5_invalid_tick_metadata_cancels_the_resting_bid() {
    let c = cfg();
    let mut st = opened_first_leg(&c);
    let id = live_buys(&st, Leg::Yes)[0].id.clone();
    let mut bad = mk(
        T0 + 10,
        bk("0.48", "0.50", "0.01"),
        bk("0.51", "0.53", "0.01"),
    );
    bad.yes.tick_size = zero();
    let mut cancelled_at = None;
    for k in 0..=(c.book_stale_secs / 5 + 2) {
        let now = T0 + 10 + k * 5;
        let mut f = bad.clone();
        f.book_ts = now;
        run(&mut st, &c, QuoteMode::Asymmetric, now, f);
        if !order(&st, &id).live() || order(&st, &id).status == OrderStatus::CancelPending {
            cancelled_at = Some(now);
            break;
        }
    }
    assert!(
        cancelled_at.is_some(),
        "a bid on a book without tick metadata must be cancelled"
    );
    assert!(live_buys(&st, Leg::Yes)
        .iter()
        .all(|o| o.status == OrderStatus::CancelPending));
}

#[test]
fn h6_ineligible_market_and_stopped_strategy_release_their_bids() {
    let c = cfg();
    // Market removed from the universe.
    let mut st = opened_first_leg(&c);
    release_orders_for_market(&mut st, "c1").unwrap();
    assert!(st.orders.iter().all(|o| !o.live()));
    assert_eq!(st.capital.reserved, zero());
    assert!(st.capital.identity_ok());
    // Emergency stop on the account: every bid is cancelled, nothing new is placed.
    let mut st = opened_first_leg(&c);
    step_controlled(
        &mut st,
        StepInput {
            now: T0 + 10,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &c,
            snaps: &[mk(
                T0 + 10,
                bk("0.48", "0.50", "0.01"),
                bk("0.51", "0.53", "0.01"),
            )],
        },
        AccountControl::Emergency,
    );
    assert!(st
        .orders
        .iter()
        .all(|o| !o.live() || o.status == OrderStatus::CancelPending));
}

#[test]
fn h7_a_rolled_back_step_retried_gives_the_same_result() {
    // The store runs each step in one transaction: a failed save rolls everything back and
    // the next tick recomputes from the stored state. Same input -> same orders and capital.
    let c = cfg();
    let mut st = opened_first_leg(&c);
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 10, moved(T0 + 10));
    let saved = st.clone();
    let at = T0 + 10 + c.order_replacement_confirm_secs;
    let mut first = saved.clone();
    run(&mut first, &c, QuoteMode::Asymmetric, at, moved(at));
    let mut retry = reload(&saved);
    run(&mut retry, &c, QuoteMode::Asymmetric, at, moved(at));
    assert_eq!(first.capital, retry.capital);
    let statuses = |s: &EngineState| {
        s.orders
            .iter()
            .map(|o| (o.id.clone(), o.status))
            .collect::<Vec<_>>()
    };
    assert_eq!(statuses(&first), statuses(&retry));
}
