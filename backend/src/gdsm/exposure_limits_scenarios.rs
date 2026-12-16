//! Dynamic exposure limits (`gdsm/exposure_limits.rs`): the four unpaired caps as a share of
//! the configured bankroll. A child of `hold_first_scenarios`, reusing its in-memory fixtures:
//! no database, no network, no worker.

use super::*;
use crate::gdsm::exposure_limits::{
    self, effective_config, materialize, resolve, validate_for_start, ExposureLimitPercentages,
    EXPOSURE_LIMITS_INVALID,
};

/// Hold-first fixture config with the approved dynamic caps (5 / 5 / 5 / 21 %) and a fixed
/// $40 clip, so one first leg reserves exactly $40.
fn dyn_cfg() -> GdsmConfig {
    let mut c = cfg();
    c.exposure_limits_pct = Some(ExposureLimitPercentages::standard());
    c.min_clip_usd = d("40");
    c.max_clip_usd = d("40");
    c
}

fn funded(bankroll: &str) -> EngineState {
    EngineState::new(d(bankroll))
}

fn flat(cid: &str, group: &str, now: i64) -> MarketSnap {
    let mut s = mk(
        cid,
        now,
        bk("0.40", "0.42", "0.01"),
        bk("0.55", "0.57", "0.01"),
    );
    s.event_group = group.into();
    s
}

fn live_reserve(st: &EngineState) -> Decimal {
    st.orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
        .map(|o| o.reserved_usd)
        .sum()
}

fn live_markets(st: &EngineState) -> std::collections::BTreeSet<String> {
    st.orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
        .map(|o| o.condition_id.clone())
        .collect()
}

fn audit_limit(r: &StepReport, action: &str) -> Option<Decimal> {
    r.audits
        .iter()
        .filter(|a| a.action == action)
        .flat_map(|a| a.checks.iter())
        .find(|k| !k.passed)
        .and_then(|k| k.limit.as_deref())
        .map(d)
}

// ---- formula ----------------------------------------------------------------------------

#[test]
fn e1_limits_scale_with_the_bankroll() {
    let p = ExposureLimitPercentages::standard();
    for (bankroll, market, total) in [
        ("100", "5", "21"),
        ("1000", "50", "210"),
        ("2500", "125", "525"),
        ("10000", "500", "2100"),
        ("20000", "1000", "4200"),
    ] {
        let r = resolve(&p, d(bankroll)).unwrap();
        assert_eq!(
            r.max_unpaired_per_market_usd,
            d(market),
            "market @ {bankroll}"
        );
        assert_eq!(
            r.max_event_group_unpaired_usd,
            d(market),
            "event @ {bankroll}"
        );
        assert_eq!(
            r.shared_event_exposure_usd,
            d(market),
            "owner-wide event @ {bankroll}"
        );
        assert_eq!(r.max_unpaired_total_usd, d(total), "total @ {bankroll}");
        assert_eq!(r.bankroll_usd, d(bankroll));
    }
}

#[test]
fn e2_rounding_is_down_to_the_cent() {
    let r = resolve(&ExposureLimitPercentages::standard(), d("333.33")).unwrap();
    assert_eq!(
        r.max_unpaired_per_market_usd,
        d("16.66"),
        "16.6665 rounds down"
    );
    assert_eq!(r.max_unpaired_total_usd, d("69.99"), "69.9993 rounds down");
}

#[test]
fn e3_an_invalid_bankroll_or_share_is_refused_never_replaced() {
    let p = ExposureLimitPercentages::standard();
    for bad in ["0", "-1", "-10000"] {
        let err = resolve(&p, d(bad)).unwrap_err();
        assert!(err.contains("positive configured bankroll"), "{err}");
        assert!(
            validate_for_start(&dyn_cfg(), d(bad)).is_err(),
            "start refused @ {bad}"
        );
        let mut c = dyn_cfg();
        assert!(
            materialize(&mut c, d(bad)).is_err(),
            "create/patch refused @ {bad}"
        );
    }
    for pct in ["0", "-5", "100.01"] {
        let mut q = p.clone();
        q.max_unpaired_total_pct = d(pct);
        assert!(resolve(&q, d("10000")).is_err(), "share {pct} refused");
    }
    let mut full = p.clone();
    full.max_unpaired_total_pct = d("100");
    assert!(
        resolve(&full, d("10000")).is_ok(),
        "100 % is the upper bound, allowed"
    );
    // A fixed-dollar strategy is not affected by the bankroll check.
    let mut fixed = dyn_cfg();
    fixed.exposure_limits_pct = None;
    assert!(validate_for_start(&fixed, d("0")).is_ok());
}

#[test]
fn e4_create_writes_the_derived_dollars_and_no_old_value_survives() {
    let mut c = paper_10k();
    materialize(&mut c, d("2500")).unwrap();
    assert_eq!(c.max_unpaired_per_market_usd, d("125"));
    assert_eq!(c.max_event_group_unpaired_usd, d("125"));
    assert_eq!(c.shared_event_exposure_usd, Some(d("125")));
    assert_eq!(c.max_unpaired_total_usd, d("525"));
    // A stored value that disagrees with the bankroll is overwritten, not kept as a fallback.
    let mut stale = paper_10k();
    stale.max_unpaired_per_market_usd = d("2000");
    stale.max_unpaired_total_usd = d("3000");
    stale.shared_event_exposure_usd = None;
    let (eff, res) = effective_config(&stale, d("1000")).unwrap();
    assert!(res.is_ok());
    assert_eq!(eff.max_unpaired_per_market_usd, d("50"));
    assert_eq!(eff.max_unpaired_total_usd, d("210"));
    assert_eq!(eff.shared_event_exposure_usd, Some(d("50")));
    // Stored configs that predate the field keep fixed dollars.
    let mut v = serde_json::to_value(paper_10k()).unwrap();
    v.as_object_mut().unwrap().remove("exposure_limits_pct");
    let old: GdsmConfig = serde_json::from_value(v).unwrap();
    assert!(old.exposure_limits_pct.is_none());
    assert!(effective_config(&old, d("1000")).is_none());
    // Round trip keeps the shares.
    let back: GdsmConfig =
        serde_json::from_value(serde_json::to_value(paper_10k()).unwrap()).unwrap();
    assert_eq!(
        back.exposure_limits_pct,
        Some(ExposureLimitPercentages::standard())
    );
}

#[test]
fn e5_the_view_shows_dollars_and_shares() {
    let v = exposure_limits::view(&dyn_cfg(), d("2500"));
    assert_eq!(v.mode, "dynamic");
    assert_eq!(v.max_unpaired_per_market_usd, d("125"));
    assert_eq!(v.shared_event_exposure_usd, Some(d("125")));
    assert_eq!(v.max_unpaired_total_usd, d("525"));
    assert_eq!(v.percentages, Some(ExposureLimitPercentages::standard()));
    assert!(v.error.is_none());
    let bad = exposure_limits::view(&dyn_cfg(), d("0"));
    assert!(bad.error.is_some());
    assert_eq!(
        bad.max_unpaired_total_usd,
        zero(),
        "closed caps are shown as zero"
    );
    let r = resolve(&ExposureLimitPercentages::standard(), d("10000")).unwrap();
    assert_eq!(
        exposure_limits::describe(&r),
        "bankroll $10000: market $500 (5%), event $500 (5%), owner-wide event $500 (5%), total $2100 (21%)"
    );
    // Metrics carry the same view.
    let m = super::super::super::metrics::compute(&funded("1000"), &dyn_cfg(), T0);
    let lim = m.exposure_limits.expect("limits in strategy metrics");
    assert_eq!(lim.max_unpaired_per_market_usd, d("50"));
    assert_eq!(lim.max_unpaired_total_usd, d("210"));
}

// ---- enforcement through `step` -------------------------------------------------------------

#[test]
fn e6_a_100_dollar_bankroll_blocks_a_40_dollar_first_leg() {
    let c = dyn_cfg();
    let mut st = funded("100");
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert!(live_markets(&st).is_empty(), "{:?}", r.notes);
    assert_eq!(
        audit_limit(&r, "REJECT_QUOTE_UNPAIRED_MARKET"),
        Some(d("5"))
    );
    let rec = record(&st, "c1");
    assert_eq!(rec.decision, HoldFirstDecision::RiskLimitBlocked);
    assert!(
        rec.risk_limits
            .starts_with("market<=5 event<=5 owner_event<=5 total<=21"),
        "{}",
        rec.risk_limits
    );
    assert!(rec.risk_limits.contains("dynamic 5%/5%/5%/21% of bankroll"));
}

#[test]
fn e7_boundary_equal_to_the_cap_is_allowed_one_cent_over_is_not() {
    let c = dyn_cfg();
    // $800 × 5 % = $40.00: the $40 clip fits exactly.
    let mut at = funded("800");
    run(
        &mut at,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert_eq!(live_markets(&at).len(), 1);
    assert_eq!(live_reserve(&at), d("40"));
    // $799.80 × 5 % = $39.99: one cent short.
    let mut under = funded("799.80");
    let r = run(
        &mut under,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert!(live_markets(&under).is_empty());
    assert_eq!(
        audit_limit(&r, "REJECT_QUOTE_UNPAIRED_MARKET"),
        Some(d("39.99"))
    );
}

#[test]
fn e8_one_step_cannot_exceed_the_total_cap_across_many_markets() {
    // $1,000: per market/event $50, total $210. Ten flat markets in ten events, one step.
    let c = dyn_cfg();
    let mut st = funded("1000");
    let snaps: Vec<_> = (0..10)
        .map(|i| flat(&format!("m{i}"), &format!("g{i}"), T0))
        .collect();
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0, &snaps);
    assert_eq!(live_markets(&st).len(), 5, "{:?}", r.notes);
    assert_eq!(
        live_reserve(&st),
        d("200"),
        "5 × $40 ≤ $210; a sixth would be $240"
    );
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_UNPAIRED_TOTAL"));
    assert_eq!(
        audit_limit(&r, "REJECT_QUOTE_UNPAIRED_TOTAL"),
        Some(d("210"))
    );
    // The next step does not place more either.
    let r2 = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0 + 5,
        &snaps
            .iter()
            .map(|s| {
                let mut s = s.clone();
                s.book_ts = T0 + 5;
                s
            })
            .collect::<Vec<_>>(),
    );
    assert!(live_reserve(&st) <= d("210"), "{:?}", r2.notes);
}

#[test]
fn e9_the_event_cap_scales_too() {
    // $2,500: event cap $125. Four markets in one event: three $40 clips ($120) fit.
    let c = dyn_cfg();
    let mut st = funded("2500");
    let snaps: Vec<_> = (0..4).map(|i| flat(&format!("m{i}"), "g1", T0)).collect();
    let r = run(&mut st, &c, QuoteMode::Asymmetric, T0, &snaps);
    assert_eq!(live_markets(&st).len(), 3, "{:?}", r.notes);
    assert_eq!(audit_limit(&r, "REJECT_QUOTE_EVENT_GROUP"), Some(d("125")));
    // $20,000: event cap $1,000, so all four fit.
    let mut big = funded("20000");
    run(&mut big, &c, QuoteMode::Asymmetric, T0, &snaps);
    assert_eq!(live_markets(&big).len(), 4);
}

#[test]
fn e10_spending_cash_does_not_shrink_the_caps_or_trap_the_position() {
    // Bankroll $1,000; the held YES leg cost $40 and $900 more of cash is tied up elsewhere.
    let c = dyn_cfg();
    let mut st = funded("1000");
    let mut inv = Inventory::new("c1", "g1", "fixture");
    inv.add(Leg::Yes, d("100"), d("40"), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("940");
    st.capital.invested += d("940");
    let (eff, _) = effective_config(&c, st.capital.bankroll).unwrap();
    assert_eq!(
        eff.max_unpaired_per_market_usd,
        d("50"),
        "caps follow the bankroll, not cash"
    );
    let r = hybrid(&mut st, &c, T0 + 10, snap_no(T0 + 10, "0.55", "0.57"));
    assert_eq!(
        resting_buys(&st, "c1", Leg::No).len(),
        1,
        "completion still allowed: {:?}",
        r.notes
    );
}

#[test]
fn e11_a_changed_bankroll_changes_the_caps_on_the_next_step() {
    let mut c = dyn_cfg();
    c.min_clip_usd = d("60");
    c.max_clip_usd = d("60");
    let mut st = funded("1000");
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert!(live_markets(&st).is_empty(), "$60 > 5 % of $1,000");
    assert_eq!(
        audit_limit(&r, "REJECT_QUOTE_UNPAIRED_MARKET"),
        Some(d("50"))
    );
    // Owner raises the bankroll to $2,000 (cash identity kept).
    st.capital.bankroll = d("2000");
    st.capital.available += d("1000");
    run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0 + 5,
        &[flat("c1", "g1", T0 + 5)],
    );
    assert_eq!(live_reserve(&st), d("60"), "$60 ≤ 5 % of $2,000");
    // And back down: the existing order is not cancelled by the cap, new ones are blocked.
    st.capital.bankroll = d("1000");
    st.capital.available -= d("1000");
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0 + 10,
        &[flat("c1", "g1", T0 + 10), flat("c2", "g2", T0 + 10)],
    );
    assert!(!live_markets(&st).contains("c2"), "{:?}", r.notes);
}

#[test]
fn e12_an_invalid_bankroll_fails_closed_in_the_step() {
    let c = dyn_cfg();
    // A zero bankroll (cash identity kept: nothing funded).
    let mut st = funded("0");
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c2", "g2", T0)],
    );
    assert!(
        r.notes
            .iter()
            .any(|n| n.starts_with(EXPOSURE_LIMITS_INVALID)),
        "{:?}",
        r.notes
    );
    assert!(
        live_markets(&st).is_empty(),
        "no new first leg without a valid bankroll"
    );
    // The closed caps still let a completing second leg through (it reduces exposure).
    let (closed, res) = effective_config(&c, zero()).unwrap();
    assert!(res.is_err());
    assert_eq!(closed.max_unpaired_per_market_usd, zero());
    let held_st = held("c1", Leg::Yes, "100", "40", T0);
    let s = snap_no(T0, "0.55", "0.57");
    assert!(check_unpaired_limits(&held_st, &closed, &s, Leg::No, d("100"), d("55")).is_ok());
    assert!(check_unpaired_limits(
        &held_st,
        &closed,
        &flat("c2", "g2", T0),
        Leg::Yes,
        d("50"),
        d("20")
    )
    .is_err());
}

#[test]
fn e13_a_partial_fill_counts_filled_cost_plus_the_remaining_reserve() {
    // $1,000: event cap $50. A $40 first leg on c1 fills half; c2 in the same event is
    // blocked because $20 filled + $20 still reserved + $40 new = $80 > $50.
    let c = dyn_cfg();
    let mut st = funded("1000");
    run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    let id = st.orders.iter().find(|o| o.live()).unwrap().id.clone();
    let leg = st.orders.iter().find(|o| o.id == id).unwrap().leg;
    let mut s = flat("c1", "g1", T0 + 5);
    let price = st.orders.iter().find(|o| o.id == id).unwrap().limit;
    s.trades = vec![Print {
        id: "p1".into(),
        leg,
        price: price - d("0.01"),
        size: d("50"),
        ts: T0 + 5,
        aggressor: Aggressor::Sell,
    }];
    run(&mut st, &c, QuoteMode::Asymmetric, T0 + 5, &[s]);
    let o = st.orders.iter().find(|o| o.id == id).unwrap();
    assert_eq!(o.status, OrderStatus::Partial);
    assert_eq!(o.filled_shares, d("50"));
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0 + 10,
        &[flat("c1", "g1", T0 + 10), flat("c2", "g1", T0 + 10)],
    );
    assert!(!live_markets(&st).contains("c2"), "{:?}", r.notes);
    assert_eq!(audit_limit(&r, "REJECT_QUOTE_EVENT_GROUP"), Some(d("50")));
    assert!(
        hold_first::market_commitment(&st, "c1", None) <= d("40"),
        "filled + remaining = $40"
    );
}

#[test]
fn e14_owner_wide_event_cap_is_five_percent_of_this_strategy_bankroll() {
    // Another running strategy of the owner already holds $15 in event g1.
    let c = dyn_cfg();
    let mut st = funded("1000");
    st.shared_exposure.by_event.insert("g1".into(), d("15"));
    st.shared_exposure.strategies = 1;
    let r = run(
        &mut st,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert!(
        live_markets(&st).is_empty(),
        "$15 + $40 > $50: {:?}",
        r.notes
    );
    assert!(r
        .audits
        .iter()
        .any(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE"));
    // $10 elsewhere: $10 + $40 = $50, exactly at the cap.
    let mut ok = funded("1000");
    ok.shared_exposure.by_event.insert("g1".into(), d("10"));
    ok.shared_exposure.strategies = 1;
    run(
        &mut ok,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert_eq!(live_markets(&ok).len(), 1);
    // The same sibling exposure does not block a $20,000 strategy (owner-wide cap $1,000).
    let mut big = funded("20000");
    big.shared_exposure.by_event.insert("g1".into(), d("900"));
    big.shared_exposure.strategies = 1;
    run(
        &mut big,
        &c,
        QuoteMode::Asymmetric,
        T0,
        &[flat("c1", "g1", T0)],
    );
    assert_eq!(live_markets(&big).len(), 1);
}

#[test]
fn e15_two_strategies_with_different_bankrolls_get_their_own_caps() {
    let c = dyn_cfg();
    let snaps: Vec<_> = (0..10)
        .map(|i| flat(&format!("m{i}"), &format!("g{i}"), T0))
        .collect();
    let mut small = funded("1000");
    let mut large = funded("20000");
    run(&mut small, &c, QuoteMode::Asymmetric, T0, &snaps);
    run(&mut large, &c, QuoteMode::Asymmetric, T0, &snaps);
    assert_eq!(live_reserve(&small), d("200"), "total cap $210");
    assert_eq!(
        live_reserve(&large),
        d("400"),
        "ten clips, total cap $4,200 not reached"
    );
}

#[test]
fn e16_both_bids_of_a_paired_entry_count_once() {
    // $1,000: market cap $50. A Simultaneous entry posts YES and NO, $40 each. Only one of the
    // two can end unpaired, so the commitment is $40, not $80.
    let c = dyn_cfg();
    let mut st = funded("1000");
    let r = run(
        &mut st,
        &c,
        QuoteMode::Simultaneous,
        T0,
        &[flat("c1", "g1", T0)],
    );
    let legs: Vec<_> = st
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.leg)
        .collect();
    assert_eq!(
        legs.len(),
        2,
        "{:?} {:?}",
        r.notes,
        r.audits
            .iter()
            .map(|a| a.action.clone())
            .collect::<Vec<_>>()
    );
    assert!(hold_first::market_commitment(&st, "c1", None) <= d("50"));
}
