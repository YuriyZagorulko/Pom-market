//! Market rotation planner (F3): admission gate, exclusion guards, limits, restart, flapping.

use super::*;
use crate::gdsm::engine::{EngineState, Inventory, Leg, OrderSide, OrderStatus, RestingOrder};
use rust_decimal::Decimal;
use std::str::FromStr;

const NOW: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn cfg() -> MarketRotationConfig {
    MarketRotationConfig::recommended()
}

/// Metrics with a given best-leg estimate on YES (NO without flow) and healthy activity.
fn metrics(days: Option<f64>, trades: u32, active_days: u32) -> FlowMetrics {
    FlowMetrics {
        computed_at: NOW,
        window_days: 7,
        trades,
        active_days,
        yes: LegFlow {
            best_bid: Some(d("0.40")),
            bid_size: d("100"),
            sell_volume_at_or_below_bid: d("1"),
            est_days_to_fill: days,
        },
        no: LegFlow::default(),
        tape_complete: true,
    }
}

fn good() -> FlowMetrics {
    metrics(Some(2.0), 120, 7)
}

fn dead() -> FlowMetrics {
    metrics(Some(45.0), 30, 5)
}

/// A universe market admitted 4 days ago with two bad evaluations 25 h apart.
fn bad_market(state: &mut RotationState, id: &str) {
    let c = cfg();
    state.note_admitted(id, NOW - 4 * 86_400);
    state.record_evaluation(id, dead(), NOW - 25 * 3600, &c);
    state.record_evaluation(id, dead(), NOW, &c);
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn engine() -> EngineState {
    EngineState::new(d("10000"))
}

fn live_order(st: &mut EngineState, market: &str, side: OrderSide) {
    st.orders.push(RestingOrder {
        id: format!("o-{market}-{side:?}"),
        condition_id: market.into(),
        leg: Leg::Yes,
        side,
        limit: d("0.4"),
        original_shares: d("10"),
        reserved_usd: Decimal::ZERO,
        status: OrderStatus::Open,
        ..Default::default()
    });
}

fn tape(prints: &[(i64, bool, bool, &str, &str)]) -> Vec<TapePrint> {
    prints
        .iter()
        .map(|(ago, yes, sell, price, size)| TapePrint {
            ts: NOW - ago,
            yes: *yes,
            sell: *sell,
            price: d(price),
            size: d(size),
        })
        .collect()
}

// ── flow metric ────────────────────────────────────────────────────────────────────────────

#[test]
fn f01_flow_counts_only_sells_at_or_below_the_bid_inside_the_window() {
    let prints = tape(&[
        (3600, true, true, "0.40", "70"),         // counts
        (2 * 86_400, true, true, "0.35", "70"),   // counts (through the bid)
        (3 * 86_400, true, true, "0.45", "500"),  // above the bid: no
        (4 * 86_400, true, false, "0.30", "500"), // BUY aggressor: no
        (5 * 86_400, false, true, "0.30", "500"), // other leg: no
        (8 * 86_400, true, true, "0.30", "500"),  // outside the window: no
    ]);
    let m = compute_flow(&prints, Some((d("0.40"), d("40"))), None, NOW, &cfg(), true);
    assert_eq!(m.trades, 5);
    assert_eq!(m.active_days, 5);
    assert_eq!(m.yes.sell_volume_at_or_below_bid, d("140"));
    // (40 ahead + 100 reference) / (140 / 7 per day) = 7 days.
    assert!((m.yes.est_days_to_fill.unwrap() - 7.0).abs() < 1e-9);
    assert_eq!(m.no.est_days_to_fill, None, "no book, no estimate");
    assert_eq!(m.best_est_days(), m.yes.est_days_to_fill);
}

// ── 1. admission of a suitable market / 2. rejection of an unsuitable one ─────────────────

#[test]
fn a01_a_liquid_regular_market_is_admitted() {
    assert_eq!(admission_check(&good(), &cfg()), Ok(()));
    assert_eq!(
        admission_check(&metrics(Some(7.0), 20, 4), &cfg()),
        Ok(()),
        "boundaries inclusive"
    );
}

#[test]
fn a02_thin_irregular_or_slow_markets_are_rejected() {
    let c = cfg();
    assert_eq!(
        admission_check(&metrics(Some(1.0), 19, 7), &c),
        Err("flow_trades_below_min")
    );
    assert_eq!(
        admission_check(&metrics(Some(1.0), 200, 3), &c),
        Err("flow_active_days_below_min")
    );
    assert_eq!(
        admission_check(&metrics(Some(7.1), 200, 7), &c),
        Err("flow_est_days_above_max")
    );
    assert_eq!(
        admission_check(&metrics(None, 200, 7), &c),
        Err("flow_est_days_above_max")
    );
}

// ── 3. exclusion of a > 30-day market ──────────────────────────────────────────────────────

#[test]
fn x01_a_confirmed_dead_market_is_drained_for_a_three_times_better_candidate() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.drains.len(), 1);
    assert_eq!(plan.drains[0].market, "dead");
    assert_eq!(plan.drains[0].candidate, "cand");
    assert!(plan.refusals.is_empty());
}

#[test]
fn x02_one_leg_below_the_exclusion_threshold_keeps_the_market() {
    let mut s = RotationState::default();
    let mut m = dead();
    m.no.est_days_to_fill = Some(20.0);
    s.note_admitted("m", NOW - 4 * 86_400);
    s.record_evaluation("m", m.clone(), NOW - 25 * 3600, &cfg());
    s.record_evaluation("m", m, NOW, &cfg());
    assert_eq!(s.evaluations["m"].bad_streak, 0);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["m"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty() && plan.refusals.is_empty());
}

// ── 4. no exclusion with a position ────────────────────────────────────────────────────────

#[test]
fn x03_a_market_with_shares_or_a_hold_first_record_is_never_drained() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let mut e = engine();
    let mut inv = Inventory::new("dead", "g", "t");
    inv.yes_shares = d("10");
    e.markets.insert("dead".into(), inv);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty());
    assert_eq!(plan.refusals, vec![("dead".to_string(), "position_open")]);

    let mut e = engine();
    e.hold_first
        .records
        .insert("dead".into(), Default::default());
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.refusals, vec![("dead".to_string(), "position_open")]);
}

// ── 5. no exclusion (removal) while an order is live ───────────────────────────────────────

#[test]
fn x04_a_draining_market_is_removed_only_after_its_last_order_is_gone() {
    let mut s = RotationState::default();
    s.draining.insert(
        "m".into(),
        DrainRecord {
            started_at: NOW - 60,
            reason: "r".into(),
            old_metrics: dead(),
            candidate: "cand".into(),
            candidate_metrics: good(),
        },
    );
    let mut e = engine();
    live_order(&mut e, "m", OrderSide::Buy);
    e.orders[0].status = OrderStatus::CancelPending; // inside its delay / late-print grace
    let plan = plan_rotation(&cfg(), &s, &ids(&["m"]), &e, &[], NOW);
    assert!(
        plan.completes.is_empty(),
        "live (cancel pending) order blocks removal"
    );
    assert_eq!(removal_blocker(&e, "m"), Some("order_live"));

    e.orders[0].status = OrderStatus::Cancelled;
    e.pending_replaces
        .push(crate::gdsm::engine::PendingReplace {
            condition_id: "m".into(),
            leg: Leg::Yes,
            limit: d("0.4"),
            queued_ts: NOW,
            target_shares: None,
            replaces_order_id: None,
        });
    assert_eq!(removal_blocker(&e, "m"), Some("pending_replace"));
    e.pending_replaces.clear();
    let plan = plan_rotation(&cfg(), &s, &ids(&["m"]), &e, &[], NOW);
    assert_eq!(plan.completes, vec!["m".to_string()]);
}

#[test]
fn x05_a_live_sell_blocks_the_drain() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let mut e = engine();
    live_order(&mut e, "dead", OrderSide::Sell);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.refusals, vec![("dead".to_string(), "sell_order_live")]);
}

#[test]
fn x06_a_resting_first_leg_bid_does_not_block_the_drain_it_is_what_the_drain_withdraws() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let mut e = engine();
    live_order(&mut e, "dead", OrderSide::Buy);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.drains.len(), 1);
    assert!(plan.completes.is_empty());
}

// ── 6. no premature rotation ───────────────────────────────────────────────────────────────

#[test]
fn p01_one_bad_evaluation_or_two_within_a_day_are_not_enough() {
    let c = cfg();
    let mut s = RotationState::default();
    s.note_admitted("m", NOW - 4 * 86_400);
    s.record_evaluation("m", dead(), NOW, &c);
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["m"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty() && plan.refusals.is_empty());

    let mut s = RotationState::default();
    s.note_admitted("m", NOW - 4 * 86_400);
    s.record_evaluation("m", dead(), NOW - 12 * 3600, &c);
    s.record_evaluation("m", dead(), NOW, &c);
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["m"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert!(
        plan.drains.is_empty(),
        "two evaluations 12 h apart are not two days"
    );
}

#[test]
fn p02_a_market_younger_than_72_hours_is_kept() {
    let c = cfg();
    let mut s = RotationState::default();
    s.note_admitted("m", NOW - 48 * 3600);
    s.record_evaluation("m", dead(), NOW - 25 * 3600, &c);
    s.record_evaluation("m", dead(), NOW, &c);
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["m"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.refusals, vec![("m".to_string(), "tenure_below_min")]);
}

#[test]
fn p03_a_quiet_spell_of_hours_does_not_count_a_good_evaluation_resets_the_streak() {
    let c = cfg();
    let mut s = RotationState::default();
    s.record_evaluation("m", dead(), NOW - 50 * 3600, &c);
    s.record_evaluation("m", good(), NOW - 25 * 3600, &c);
    s.record_evaluation("m", dead(), NOW, &c);
    assert_eq!(s.evaluations["m"].bad_streak, 1);
    assert!(
        !s.due_for_evaluation("m", NOW + 3600, &c),
        "evaluated at most daily"
    );
    assert!(s.due_for_evaluation("m", NOW + 86_400, &c));
}

#[test]
fn p04_rotation_is_off_unless_enabled() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let off = MarketRotationConfig::default();
    assert!(!off.enabled);
    let plan = plan_rotation(
        &off,
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan, RotationPlan::default());
}

// ── 7. at most two rotations a day ─────────────────────────────────────────────────────────

#[test]
fn l01_three_dead_markets_and_three_candidates_give_two_drains() {
    let mut s = RotationState::default();
    for id in ["d1", "d2", "d3"] {
        bad_market(&mut s, id);
    }
    let cands = vec![
        ("c1".into(), good()),
        ("c2".into(), good()),
        ("c3".into(), good()),
    ];
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["d1", "d2", "d3"]),
        &engine(),
        &cands,
        NOW,
    );
    assert_eq!(plan.drains.len(), 2);
    assert_eq!(plan.refusals.len(), 1);
    assert_eq!(plan.refusals[0].1, "daily_rotation_limit");
    let used: BTreeSet<_> = plan.drains.iter().map(|d| d.candidate.clone()).collect();
    assert_eq!(used.len(), 2, "one candidate per drain");
}

#[test]
fn l02_drains_in_the_last_24_hours_use_up_the_budget() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    for at in [NOW - 3600, NOW - 7200] {
        s.push_event(RotationEvent {
            at,
            condition_id: "earlier".into(),
            action: "drain_started".into(),
            reason: String::new(),
            old_metrics: None,
            candidate: None,
            candidate_metrics: None,
        });
    }
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(
        plan.refusals,
        vec![("dead".to_string(), "daily_rotation_limit")]
    );
    // A day later the budget is back.
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("cand".into(), good())],
        NOW + 86_400,
    );
    assert_eq!(plan.drains.len(), 1);
}

// ── 8. candidate vs existing market ────────────────────────────────────────────────────────

#[test]
fn c01_a_candidate_must_be_three_times_faster_and_pass_admission() {
    let c = cfg();
    let mut s = RotationState::default();
    bad_market(&mut s, "dead"); // 45 days
    let slow = metrics(Some(16.0), 100, 7); // fails admission (> 7 days)
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("slow".into(), slow)],
        NOW,
    );
    assert_eq!(
        plan.refusals,
        vec![("dead".to_string(), "no_better_candidate")]
    );

    let mut strict = c.clone();
    strict.min_improvement_factor = 10; // 6 days * 10 > 45 days
    let ok_admission = metrics(Some(6.0), 100, 7);
    let plan = plan_rotation(
        &strict,
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("six".into(), ok_admission.clone())],
        NOW,
    );
    assert_eq!(
        plan.refusals,
        vec![("dead".to_string(), "no_better_candidate")]
    );

    let fast = metrics(Some(0.5), 300, 7);
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("six".into(), ok_admission), ("fast".into(), fast)],
        NOW,
    );
    assert_eq!(plan.drains[0].candidate, "fast", "the best candidate wins");
}

#[test]
fn c02_a_candidate_already_in_the_universe_is_not_a_replacement() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["dead", "cand"]),
        &engine(),
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(
        plan.refusals,
        vec![("dead".to_string(), "no_better_candidate")]
    );
}

// ── 9. restart recovery ────────────────────────────────────────────────────────────────────

#[test]
fn r01_rotation_state_round_trips_and_split_writes_are_repaired() {
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    s.draining.insert(
        "m".into(),
        DrainRecord {
            started_at: NOW,
            reason: "r".into(),
            old_metrics: dead(),
            candidate: "c".into(),
            candidate_metrics: good(),
        },
    );
    s.cooldown_until.insert("old".into(), NOW + 100);
    let back: RotationState = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    assert_eq!(back, s);
    // A lifecycle row written before F3 has no rotation block.
    let empty: RotationState = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(empty, RotationState::default());

    let mut engine_set = BTreeMap::new();
    engine_set.insert("stray".to_string(), NOW);
    let (set, clear) = reconcile_drains(&s, &engine_set);
    assert_eq!(set, vec!["m".to_string()]);
    assert_eq!(clear, vec!["stray".to_string()]);
}

// ── 10. unpaired positions are never lost ──────────────────────────────────────────────────

#[test]
fn u01_a_position_that_appears_during_a_drain_aborts_it_and_the_market_stays() {
    let mut s = RotationState::default();
    s.draining.insert(
        "m".into(),
        DrainRecord {
            started_at: NOW - 60,
            reason: "r".into(),
            old_metrics: dead(),
            candidate: "c".into(),
            candidate_metrics: good(),
        },
    );
    let mut e = engine();
    let mut inv = Inventory::new("m", "g", "t");
    inv.no_shares = d("25");
    e.markets.insert("m".into(), inv);
    let plan = plan_rotation(&cfg(), &s, &ids(&["m"]), &e, &[], NOW);
    assert_eq!(
        plan.aborts,
        vec![("m".to_string(), "position_opened_during_drain")]
    );
    assert!(plan.completes.is_empty());
}

// ── 11. no endless switching ───────────────────────────────────────────────────────────────

#[test]
fn s01_hysteresis_and_cooldown_stop_flapping() {
    let c = cfg();
    // Between the admission (7 d) and exclusion (30 d) thresholds a market is neither
    // admitted nor excluded.
    let middle = metrics(Some(15.0), 100, 7);
    assert!(admission_check(&middle, &c).is_err());
    assert!(!middle.both_legs_above(f64::from(c.exclude_est_days)));
    // A rotated-out market is not a candidate during its cooldown.
    let mut s = RotationState::default();
    bad_market(&mut s, "dead");
    s.cooldown_until.insert("back".into(), NOW + 3600);
    let plan = plan_rotation(
        &c,
        &s,
        &ids(&["dead"]),
        &engine(),
        &[("back".into(), good())],
        NOW,
    );
    assert_eq!(
        plan.refusals,
        vec![("dead".to_string(), "no_better_candidate")]
    );
    assert!(s.in_cooldown("back", NOW));
    assert!(!s.in_cooldown("back", NOW + 3600));
    // Validation refuses a config without hysteresis or without the two-day confirmation.
    let mut bad = c.clone();
    bad.exclude_est_days = bad.max_admit_est_days;
    assert!(bad.validate().is_err());
    let mut bad = c.clone();
    bad.min_bad_evaluations = 1;
    assert!(bad.validate().is_err());
    assert!(c.validate().is_ok());
}

#[test]
fn s02_refusals_are_logged_once_a_day_per_reason() {
    let mut s = RotationState::default();
    assert!(s.should_log_refusal("m", "no_better_candidate", NOW));
    s.last_refusal
        .insert("m".into(), ("no_better_candidate".into(), NOW));
    assert!(!s.should_log_refusal("m", "no_better_candidate", NOW + 600));
    assert!(s.should_log_refusal("m", "daily_rotation_limit", NOW + 600));
    assert!(s.should_log_refusal("m", "no_better_candidate", NOW + 86_400));
}

#[test]
fn s03_history_is_capped() {
    let mut s = RotationState::default();
    for i in 0..(HISTORY_CAP + 10) {
        s.push_event(RotationEvent {
            at: i as i64,
            condition_id: "m".into(),
            action: "refused".into(),
            reason: String::new(),
            old_metrics: None,
            candidate: None,
            candidate_metrics: None,
        });
    }
    assert_eq!(s.history.len(), HISTORY_CAP);
    assert_eq!(s.history[0].at, 10);
}

#[test]
fn u02_positionless_unfilled_orders_drain_only_after_min_tenure_for_qualified_candidate() {
    let mut s = RotationState::default();
    s.note_admitted("unfilled", NOW - 73 * 3600);
    let mut e = engine();
    live_order(&mut e, "unfilled", OrderSide::Buy);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["unfilled"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert_eq!(plan.drains.len(), 1, "{plan:?}");
    assert_eq!(plan.drains[0].market, "unfilled");
    assert_eq!(plan.drains[0].candidate, "cand");
    assert!(plan.drains[0].reason.contains("no fills or merges"));

    // Younger than the minimum 72 h tenure: kept.
    let mut young = RotationState::default();
    young.note_admitted("unfilled", NOW - 48 * 3600);
    let plan = plan_rotation(
        &cfg(),
        &young,
        &ids(&["unfilled"]),
        &e,
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty());
    assert_eq!(
        plan.refusals,
        vec![("unfilled".to_string(), "tenure_below_min")]
    );

    // A partial/any fill or a position protects the market from this path.
    let mut filled = e.clone();
    filled.fills.push(crate::gdsm::engine::FillRecord {
        id: "f".into(),
        order_id: "o".into(),
        condition_id: "unfilled".into(),
        leg: Leg::Yes,
        price: d("0.4"),
        shares: d("1"),
        notional: d("0.4"),
        fee: Decimal::ZERO,
        quality: crate::gdsm::engine::FillQuality::ConfirmedThrough,
        ts: NOW,
        print_price: Some(d("0.4")),
        observed_ts: Some(NOW),
        cancel_effective_ts: None,
        cancel_requested_ts: None,
    });
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["unfilled"]),
        &filled,
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty());
    let mut positioned = e.clone();
    let mut inv = Inventory::new("unfilled", "g", "t");
    inv.yes_shares = d("1");
    positioned.markets.insert("unfilled".into(), inv);
    let plan = plan_rotation(
        &cfg(),
        &s,
        &ids(&["unfilled"]),
        &positioned,
        &[("cand".into(), good())],
        NOW,
    );
    assert!(plan.drains.is_empty());
}
