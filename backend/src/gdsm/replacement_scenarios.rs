//! Engine-level regression scenarios for smart order replacement.
//!
//! A child module of `engine`, so it drives the real private reprice path
//! (`reprice_resting_for_market`), `apply_pending_replaces` and the public `step`.
//! The quote calculation, entry filters, freshness rule and queue model are not
//! touched by any case: each one states what the replacement layer must decide and
//! checks the resulting order state. The numbered cases follow the brief's list.

use super::*;
use crate::gdsm::replacement::{ReplacementOutcome, ReplacementPolicy, MAX_MIN_AGE_SECS};

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    dec(s)
}

/// Smart policy, touch-based targets (no passive walk) unless a case turns it on.
fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.order_replacement_policy = ReplacementPolicy::Smart;
    c.first_leg_passive_entry = false;
    // Persistence is covered by its own cases below; the others judge one observation.
    c.order_replacement_confirm_secs = 0;
    // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered by
    // `late_print_scenarios.rs` (F1 2026-12-11).
    c.late_print_grace_secs = 0;
    c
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

/// Market `c1`, fresh at `now`, YES book given, NO book 0.50/0.53.
fn frame(now: i64, yes: Book) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "iran".into(),
        title: "Ceasefire".into(),
        yes_token: "yes-t".into(),
        no_token: "no-t".into(),
        yes,
        no: bk("0.50", "0.53", "0.01"),
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: d("0.001"),
        liquidity_usd: d("8000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 30 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
    }
}

/// Rests a YES bid for market `c1`.
fn rest(state: &mut EngineState, id: &str, limit: &str, shares: &str, placed: i64) {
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
        placed_ts: placed,
        queue_ahead: Some(d("100")),
        queue_estimated: true,
        updated_at: placed,
        ..Default::default()
    });
    state.capital.available -= reserve;
    state.capital.reserved += reserve;
}

fn report() -> StepReport {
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

/// One reprice evaluation with YES target `yes_target` (None = no post-only price).
fn evaluate(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    yes_target: Option<&str>,
) -> StepReport {
    let mut r = report();
    reprice_resting_for_market(
        state,
        cfg,
        now,
        snap,
        yes_target.map(d),
        Some(d("0.45")),
        Regime::Quiet,
        &mut r,
    );
    r
}

fn order<'a>(state: &'a EngineState, id: &str) -> &'a RestingOrder {
    state
        .orders
        .iter()
        .find(|o| o.id == id)
        .expect("order exists")
}

fn outcome(r: &StepReport) -> ReplacementOutcome {
    r.replacement_decisions
        .last()
        .expect("a replacement decision was recorded")
        .outcome
}

fn live_yes(state: &EngineState) -> usize {
    state
        .orders
        .iter()
        .filter(|o| o.condition_id == "c1" && o.leg == Leg::Yes && o.live())
        .count()
}

fn run_step(state: &mut EngineState, cfg: &GdsmConfig, now: i64, snap: MarketSnap) -> StepReport {
    step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: cfg,
            snaps: &[snap],
        },
    )
}

// 1. identical price
#[test]
fn identical_price_keeps_the_order_and_its_queue() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.40", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.40"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    assert_eq!(dcs.price_diff_ticks, Some(d("0")));
    assert_eq!(dcs.queue_priority, "preserved");
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
    assert!(state.pending_replaces.is_empty());
}

// 2. one-tick move
#[test]
fn one_tick_move_is_not_material() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.41", "0.43", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.41"));
    assert_eq!(outcome(&r), ReplacementOutcome::KeepExisting);
    assert_eq!(r.replacement_decisions[0].material_threshold_ticks, d("2"));
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
}

// 3. material move
#[test]
fn material_move_replaces_with_cancel_then_place() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::ReplaceOrder);
    assert_eq!(dcs.price_diff_ticks, Some(d("3")));
    assert_eq!(dcs.queue_priority, "lost");
    assert_eq!(dcs.counterfactual, Some(ReplacementOutcome::ReplaceOrder));
    // Not atomic: the old bid is CancelPending, the new one waits for the cancel.
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
    assert_eq!(state.pending_replaces.len(), 1);
    assert_eq!(state.pending_replaces[0].limit, d("0.43"));
    assert_eq!(state.pending_replaces[0].target_shares, Some(d("50")));
    assert_eq!(
        state.pending_replaces[0].replaces_order_id.as_deref(),
        Some("o1")
    );
    assert!(r.audits.iter().any(|a| a.action == "REPRICE_REPLACE"));
}

// 4. oscillation
#[test]
fn reversing_the_last_reprice_needs_the_hysteresis_margin() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 30;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.44", "50", T0 - 300);
    state.reprice_trackers.insert(
        "c1:yes".into(),
        RepriceTracker {
            last_reprice_ts: T0 - 300,
            reprices_in_window: 1,
            window_start_ts: T0 - 300,
            last_target: Some(d("0.44")),
            last_direction: 1,
        },
    );
    // Spread 0.40/0.46 = 6 ticks: material 3, reversal needs 3 + 2 = 5.
    let snap = frame(T0, bk("0.40", "0.46", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.41"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::WaitForBetterEvidence);
    assert!(dcs.oscillating);
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);

    let r = evaluate(&mut state, &cfg, T0 + 1, &snap, Some("0.39"));
    assert_eq!(outcome(&r), ReplacementOutcome::ReplaceOrder);
}

#[test]
fn adjacent_price_flips_never_ping_pong() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 3_000);
    let snap = frame(T0, bk("0.40", "0.45", "0.01"));
    for (i, px) in ["0.41", "0.40", "0.41", "0.40", "0.39", "0.40"]
        .iter()
        .enumerate()
    {
        let r = evaluate(&mut state, &cfg, T0 + i as i64 * 20, &snap, Some(px));
        assert_ne!(
            outcome(&r),
            ReplacementOutcome::ReplaceOrder,
            "flip {i} to {px}"
        );
    }
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
    assert_eq!(order(&state, "o1").reprice_count, 0);
}

// 5. cooldown not expired
#[test]
fn young_order_waits_for_the_minimum_age() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 30);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::WaitForBetterEvidence);
    assert!(dcs.cooldown_applies);
    assert_eq!(dcs.cooldown_remaining_secs, 90);
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
    assert!(r.audits.iter().any(|a| a.action == "REPRICE_HOLD"));
}

// 6. cooldown expired
#[test]
fn order_at_the_minimum_age_can_be_replaced() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 120);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    assert_eq!(outcome(&r), ReplacementOutcome::ReplaceOrder);
    assert!(!r.replacement_decisions[0].cooldown_applies);
}

// 7. stale book
#[test]
fn stale_book_cancels_a_young_order_despite_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 5);
    let mut snap = frame(T0, bk("0.40", "0.45", "0.01"));
    snap.book_ts = T0 - (cfg.book_stale_secs + 5);
    let r = run_step(&mut state, &cfg, T0, snap);
    assert_ne!(order(&state, "o1").status, OrderStatus::Open);
    assert!(r
        .audits
        .iter()
        .any(|a| a.decision_reason.contains("stale or invalid book")));
    assert!(
        r.replacement_decisions.is_empty(),
        "safety path never consults the cooldown"
    );
}

// 8. missing evidence
#[test]
fn missing_proposal_keeps_a_valid_bid_instead_of_cancelling() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.40", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, None);
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    assert_eq!(dcs.proposed_price, None);
    assert!(dcs.reason.contains("no proposed quote"));
    assert_eq!(
        dcs.counterfactual,
        Some(ReplacementOutcome::CancelForSafety)
    );
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
}

#[test]
fn one_sided_book_is_not_evidence_to_keep_quoting() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 5);
    let mut snap = frame(T0, bk("0.40", "0.45", "0.01"));
    snap.yes.asks.clear();
    let r = evaluate(&mut state, &cfg, T0, &snap, None);
    assert_eq!(outcome(&r), ReplacementOutcome::CancelForSafety);
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
}

// 9. disconnected book
#[test]
fn disconnected_book_cancels_regardless_of_age() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 1);
    let mut snap = frame(T0, bk("0.40", "0.45", "0.01"));
    snap.data_ok = false;
    run_step(&mut state, &cfg, T0, snap);
    assert_ne!(order(&state, "o1").status, OrderStatus::Open);
}

// 10. post-only violation in the proposal
#[test]
fn proposal_that_would_cross_is_never_used_to_cancel() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.42", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.45"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    assert_eq!(dcs.proposed_post_only_valid, Some(false));
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
}

#[test]
fn existing_bid_at_the_ask_is_cancelled_inside_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 5);
    let snap = frame(T0, bk("0.38", "0.40", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.38"));
    assert_eq!(outcome(&r), ReplacementOutcome::CancelForSafety);
    assert!(!r.replacement_decisions[0].cooldown_applies);
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
}

// 11. partial fill
#[test]
fn partial_fill_replaces_only_the_remaining_shares() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.orders[0].filled_shares = d("20");
    state.orders[0].status = OrderStatus::Partial;
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::ReplaceOrder);
    assert_eq!(dcs.existing_filled, d("20"));
    assert_eq!(dcs.existing_remaining, d("30"));
    assert_eq!(state.pending_replaces[0].target_shares, Some(d("30")));
}

#[test]
fn partial_fill_keeps_the_order_when_the_move_is_small() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.orders[0].filled_shares = d("20");
    state.orders[0].status = OrderStatus::Partial;
    let snap = frame(T0, bk("0.41", "0.43", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.41"));
    assert_eq!(outcome(&r), ReplacementOutcome::KeepExisting);
    assert_eq!(order(&state, "o1").status, OrderStatus::Partial);
}

// 12. fill during evaluation
#[test]
fn fill_in_the_same_tick_is_applied_before_any_replacement() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.orders[0].queue_ahead = None;
    state.orders[0].queue_estimated = false;
    let mut snap = frame(T0, bk("0.44", "0.47", "0.01"));
    snap.trades = vec![Print {
        id: "p1".into(),
        leg: Leg::Yes,
        price: d("0.39"),
        size: d("500"),
        ts: T0 - 10,
        aggressor: Aggressor::Sell,
    }];
    let r = run_step(&mut state, &cfg, T0, snap);
    assert_eq!(order(&state, "o1").status, OrderStatus::Filled);
    assert_eq!(order(&state, "o1").filled_shares, d("50"));
    assert!(r
        .replacement_decisions
        .iter()
        .all(|x| x.existing_order_id.as_deref() != Some("o1")));
    assert!(state
        .pending_replaces
        .iter()
        .all(|p| p.replaces_order_id.as_deref() != Some("o1")));
}

// 13. duplicate concurrent replacement
#[test]
fn a_second_evaluation_cannot_queue_a_second_replacement() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let mut r = report();
    for _ in 0..3 {
        reprice_resting_for_market(
            &mut state,
            &cfg,
            T0,
            &snap,
            Some(d("0.43")),
            Some(d("0.45")),
            Regime::Quiet,
            &mut r,
        );
    }
    assert_eq!(r.replacement_decisions.len(), 1);
    assert_eq!(state.pending_replaces.len(), 1);
    // The next tick sees the order CancelPending and does not evaluate it again.
    let r2 = evaluate(&mut state, &cfg, T0 + 1, &snap, Some("0.44"));
    assert!(r2.replacement_decisions.is_empty());
    assert_eq!(state.pending_replaces.len(), 1);
    assert_eq!(state.pending_replaces[0].limit, d("0.43"));
}

// 14. restart preserves age and state
#[test]
fn restart_keeps_order_age_cooldown_and_direction() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 30);
    state.reprice_trackers.insert(
        "c1:yes".into(),
        RepriceTracker {
            last_reprice_ts: T0 - 200,
            reprices_in_window: 3,
            window_start_ts: T0 - 1_000,
            last_target: Some(d("0.40")),
            last_direction: -1,
        },
    );
    state
        .stats
        .replacement_outcomes
        .insert("KEEP_EXISTING".into(), 7);
    let json = serde_json::to_string(&state).unwrap();
    let mut restored: EngineState = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, state);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    let r = evaluate(&mut restored, &cfg, T0, &snap, Some("0.43"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.existing_age_secs, 30);
    assert_eq!(dcs.cooldown_remaining_secs, 90);
    assert_eq!(dcs.outcome, ReplacementOutcome::WaitForBetterEvidence);
    // The restored direction still marks an upward move as a reversal.
    let mut later = restored.clone();
    later.orders[0].placed_ts = T0 - 500;
    let r = evaluate(&mut later, &cfg, T0, &snap, Some("0.43"));
    assert!(r.replacement_decisions[0].oscillating);
}

#[test]
fn state_saved_before_these_fields_existed_still_loads() {
    let state = EngineState::new(d("10000"));
    let mut value = serde_json::to_value(&state).unwrap();
    let stats = value["stats"].as_object_mut().unwrap();
    stats.remove("replacement_outcomes");
    stats.remove("replacements_failed");
    let restored: EngineState = serde_json::from_value(value).unwrap();
    assert!(restored.stats.replacement_outcomes.is_empty());
    let cfg_json = serde_json::to_value(paper_10k()).unwrap();
    let mut obj = cfg_json.as_object().unwrap().clone();
    obj.retain(|k, _| !k.starts_with("order_replacement_"));
    let old: GdsmConfig = serde_json::from_value(serde_json::Value::Object(obj)).unwrap();
    assert_eq!(old.order_replacement_policy, ReplacementPolicy::Legacy);
    assert_eq!(old.order_replacement_min_age_secs, 120);
}

// 15. cancel timeout / uncertain cancel
#[test]
fn no_new_bid_is_placed_until_the_old_cancel_is_effective() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.cancel_delay_secs = 5;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
    for t in 1..5 {
        let r = run_step(
            &mut state,
            &cfg,
            T0 + t,
            frame(T0 + t, bk("0.43", "0.45", "0.01")),
        );
        assert!(
            r.placed.iter().all(|id| order(&state, id).leg != Leg::Yes),
            "no YES bid placed while the cancel is unconfirmed (t+{t})"
        );
        assert_eq!(live_yes(&state), 1);
        assert_eq!(state.pending_replaces.len(), 1);
    }
    let r = run_step(
        &mut state,
        &cfg,
        T0 + 6,
        frame(T0 + 6, bk("0.43", "0.45", "0.01")),
    );
    assert_eq!(order(&state, "o1").status, OrderStatus::Cancelled);
    let yes_placed: Vec<_> = r
        .placed
        .iter()
        .filter(|id| order(&state, id).leg == Leg::Yes)
        .collect();
    assert_eq!(yes_placed.len(), 1);
    let new = order(&state, yes_placed[0]);
    assert_eq!(new.limit, d("0.43"));
    assert_eq!(new.replaces_order_id.as_deref(), Some("o1"));
    assert_eq!(live_yes(&state), 1);
}

#[test]
fn a_fill_before_the_cancel_lands_still_counts() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.cancel_delay_secs = 5;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.orders[0].queue_ahead = None;
    let snap = frame(T0, bk("0.43", "0.45", "0.01"));
    evaluate(&mut state, &cfg, T0, &snap, Some("0.43"));
    let mut next = frame(T0 + 2, bk("0.43", "0.45", "0.01"));
    next.trades = vec![Print {
        id: "p-late".into(),
        leg: Leg::Yes,
        price: d("0.39"),
        size: d("20"),
        ts: T0 + 1,
        aggressor: Aggressor::Sell,
    }];
    run_step(&mut state, &cfg, T0 + 2, next);
    assert_eq!(order(&state, "o1").filled_shares, d("20"));
    let pending = &state.pending_replaces[0];
    assert!(pending.target_shares.unwrap() <= d("30"));
}

// 16. placement failure
#[test]
fn dropped_replacement_is_recorded_as_a_failure() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    // The old YES bid is already cancelled; its replacement is queued.
    state.pending_replaces.push(PendingReplace {
        condition_id: "c1".into(),
        leg: Leg::Yes,
        limit: d("0.47"),
        queued_ts: T0 - 3,
        target_shares: Some(d("30")),
        replaces_order_id: Some("o1".into()),
    });
    // Meanwhile a NO bid at 0.52 rests: 0.47 + 0.52 breaks the pair ceiling.
    state.orders.push(RestingOrder {
        id: "no1".into(),
        condition_id: "c1".into(),
        leg: Leg::No,
        side: OrderSide::Buy,
        limit: d("0.52"),
        original_shares: d("30"),
        reserved_usd: d("15.6"),
        status: OrderStatus::Open,
        placed_ts: T0 - 300,
        updated_at: T0 - 300,
        ..Default::default()
    });
    state.capital.available -= d("15.6");
    state.capital.reserved += d("15.6");
    let mut snap = frame(T0, bk("0.46", "0.49", "0.01"));
    snap.no = bk("0.52", "0.55", "0.01");
    let mut r = report();
    apply_pending_replaces(
        &mut state,
        &cfg,
        QuoteMode::Hybrid,
        T0,
        Regime::Quiet,
        &[snap],
        &mut r,
    );
    assert!(r.placed.is_empty());
    assert!(state.pending_replaces.is_empty());
    assert!(r
        .notes
        .iter()
        .any(|n| n.contains("pending replace dropped")));
    assert_eq!(
        state.stats.replacements_failed.get("pair_economics"),
        Some(&1)
    );
}

#[test]
fn proposal_failing_economics_never_cancels_the_valid_bid() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.orders.push(RestingOrder {
        id: "no1".into(),
        condition_id: "c1".into(),
        leg: Leg::No,
        side: OrderSide::Buy,
        limit: d("0.52"),
        original_shares: d("30"),
        reserved_usd: d("15.6"),
        status: OrderStatus::Open,
        placed_ts: T0 - 300,
        updated_at: T0 - 300,
        ..Default::default()
    });
    let mut snap = frame(T0, bk("0.47", "0.50", "0.01"));
    snap.no = bk("0.52", "0.55", "0.01");
    // A 0.47 YES against the live 0.52 NO breaks the pair: the proposal is invalid.
    let mut r = report();
    reprice_resting_for_market(
        &mut state,
        &cfg,
        T0,
        &snap,
        Some(d("0.47")),
        None,
        Regime::Quiet,
        &mut r,
    );
    let dcs = r
        .replacement_decisions
        .iter()
        .find(|x| x.existing_order_id.as_deref() == Some("o1"))
        .unwrap();
    assert_ne!(dcs.outcome, ReplacementOutcome::ReplaceOrder);
    assert!(state.pending_replaces.is_empty());
}

// 17. reconciliation finds an existing order
#[test]
fn reconciled_order_at_the_quote_is_kept_not_duplicated() {
    let mut cfg = cfg();
    cfg.first_leg_passive_entry = true;
    let snap0 = frame(T0, bk("0.40", "0.45", "0.01"));
    let mut fresh = EngineState::new(d("10000"));
    let r0 = run_step(&mut fresh, &cfg, T0, snap0);
    let Some(first) = r0.placed.iter().find_map(|id| {
        fresh
            .orders
            .iter()
            .find(|o| &o.id == id && o.leg == Leg::Yes)
            .cloned()
    }) else {
        panic!("the quote places a YES bid on this book");
    };
    // A restarted worker reloads the same bid from storage under its own id.
    let mut state = EngineState::new(d("10000"));
    rest(
        &mut state,
        "restored-yes",
        &first.limit.to_string(),
        "30",
        T0 - 600,
    );
    let r = run_step(
        &mut state,
        &cfg,
        T0 + 10,
        frame(T0 + 10, bk("0.40", "0.45", "0.01")),
    );
    assert_eq!(order(&state, "restored-yes").status, OrderStatus::Open);
    assert_eq!(live_yes(&state), 1);
    assert!(r.placed.iter().all(|id| order(&state, id).leg != Leg::Yes));
}

// 18. different tick sizes
#[test]
fn threshold_is_measured_in_the_books_own_ticks() {
    let cfg = cfg();
    // 0.001 tick, 25-tick spread: threshold ceil(25 * 0.5) = 13 ticks.
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.050", "200", T0 - 600);
    let snap = frame(T0, bk("0.050", "0.075", "0.001"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.055"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.tick_size, d("0.001"));
    assert_eq!(dcs.spread_ticks, Some(d("25")));
    assert_eq!(dcs.material_threshold_ticks, d("13"));
    assert_eq!(dcs.price_diff_ticks, Some(d("5")));
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    // The same 0.005 move would be half a tick on a 0.01 book; 0.01 there is 1 tick.
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o2", "0.04", "200", T0 - 600);
    let snap = frame(T0, bk("0.05", "0.06", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.05"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.material_threshold_ticks, d("2"));
    assert_eq!(dcs.price_diff_ticks, Some(d("1")));
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
}

// 19. very low prices
#[test]
fn low_priced_thin_book_without_a_passive_target_keeps_the_bid() {
    let mut cfg = cfg();
    cfg.first_leg_passive_entry = true;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.002", "2000", T0 - 300);
    let snap = frame(T0, bk("0.002", "0.004", "0.001"));
    let r = evaluate(&mut state, &cfg, T0, &snap, None);
    assert_eq!(outcome(&r), ReplacementOutcome::KeepExisting);
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
    // The legacy policy cancels this still-valid bid: the churn this change removes.
    let mut legacy_cfg = cfg.clone();
    legacy_cfg.order_replacement_policy = ReplacementPolicy::Legacy;
    let mut legacy = EngineState::new(d("10000"));
    rest(&mut legacy, "o1", "0.002", "2000", T0 - 300);
    evaluate(&mut legacy, &legacy_cfg, T0, &snap, None);
    assert_eq!(order(&legacy, "o1").status, OrderStatus::CancelPending);
}

// 20. liquid markets
#[test]
fn tight_liquid_book_uses_the_two_tick_floor() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    for (target, expect) in [
        ("0.48", ReplacementOutcome::KeepExisting),
        ("0.49", ReplacementOutcome::ReplaceOrder),
        ("0.50", ReplacementOutcome::ReplaceOrder),
    ] {
        let mut state = EngineState::new(d("10000"));
        rest(&mut state, "o1", "0.47", "100", T0 - 300);
        let snap = frame(T0, bk("0.50", "0.51", "0.01"));
        let r = evaluate(&mut state, &cfg, T0, &snap, Some(target));
        let dcs = &r.replacement_decisions[0];
        assert_eq!(dcs.spread_ticks, Some(d("1")));
        assert_eq!(dcs.material_threshold_ticks, d("2"));
        assert_eq!(dcs.outcome, expect, "target {target}");
    }
}

// 21. risk halt overrides the cooldown
#[test]
fn daily_loss_halt_cancels_inside_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    cfg.max_daily_loss_usd = d("1");
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 2);
    state.capital.realized = d("-5");
    state.capital.available -= d("5");
    state.day_stamp = T0.div_euclid(86_400);
    state.day_realized_base = zero();
    let r = run_step(&mut state, &cfg, T0, frame(T0, bk("0.40", "0.45", "0.01")));
    assert_ne!(order(&state, "o1").status, OrderStatus::Open);
    assert!(r.notes.iter().any(|n| n.contains("daily loss")));
}

#[test]
fn event_jump_cancels_inside_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 2);
    let mut snap = frame(T0, bk("0.40", "0.45", "0.01"));
    snap.jump = cfg.event_jump + d("0.01");
    let r = run_step(&mut state, &cfg, T0, snap);
    assert_eq!(r.regime, Regime::Event);
    assert_ne!(order(&state, "o1").status, OrderStatus::Open);
}

#[test]
fn reduce_only_cancels_the_heavy_leg_inside_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 2);
    let inv = state
        .markets
        .entry("c1".into())
        .or_insert_with(|| Inventory::new("c1", "iran", "Ceasefire"));
    inv.add(Leg::Yes, d("20"), d("8"), T0 - 100);
    let snap = frame(T0, bk("0.40", "0.45", "0.01"));
    let mut r = report();
    reprice_resting_for_market(
        &mut state,
        &cfg,
        T0,
        &snap,
        Some(d("0.40")),
        Some(d("0.45")),
        Regime::ReduceOnly,
        &mut r,
    );
    assert_eq!(outcome(&r), ReplacementOutcome::CancelForSafety);
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
}

#[test]
fn uneconomic_existing_bid_is_cancelled_inside_the_cooldown() {
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = 3_600;
    let mut state = EngineState::new(d("10000"));
    // NO inventory averaging 0.55: a 0.47 YES bid makes the pair cost > 0.98.
    let inv = state
        .markets
        .entry("c1".into())
        .or_insert_with(|| Inventory::new("c1", "iran", "Ceasefire"));
    inv.add(Leg::No, d("40"), d("22"), T0 - 100);
    rest(&mut state, "o1", "0.47", "40", T0 - 2);
    let snap = frame(T0, bk("0.47", "0.50", "0.01"));
    let r = evaluate(&mut state, &cfg, T0, &snap, None);
    let dcs = &r.replacement_decisions[0];
    assert!(!dcs.existing_economics_ok);
    assert_eq!(dcs.outcome, ReplacementOutcome::CancelForSafety);
    assert_eq!(order(&state, "o1").status, OrderStatus::CancelPending);
}

// 22. no duplicate active orders after recovery
#[test]
fn recovery_mid_replacement_ends_with_exactly_one_bid() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.cancel_delay_secs = 2;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    evaluate(
        &mut state,
        &cfg,
        T0,
        &frame(T0, bk("0.43", "0.45", "0.01")),
        Some("0.43"),
    );
    // Crash and restore between the cancel request and the replacement placement.
    let json = serde_json::to_string(&state).unwrap();
    let mut restored: EngineState = serde_json::from_str(&json).unwrap();
    for t in [1, 3, 4, 10, 20] {
        run_step(
            &mut restored,
            &cfg,
            T0 + t,
            frame(T0 + t, bk("0.43", "0.45", "0.01")),
        );
        assert!(
            live_yes(&restored) <= 1,
            "at most one live YES bid at t+{t}"
        );
        let open = restored
            .orders
            .iter()
            .filter(|o| {
                o.leg == Leg::Yes && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
            })
            .count();
        assert!(open <= 1);
    }
    assert_eq!(order(&restored, "o1").status, OrderStatus::Cancelled);
    assert!(restored.pending_replaces.is_empty());
    assert_eq!(live_yes(&restored), 1);
}

#[test]
fn stale_pending_replace_with_a_live_bid_never_doubles_up() {
    let cfg = cfg();
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.40", "50", T0 - 300);
    state.pending_replaces.push(PendingReplace {
        condition_id: "c1".into(),
        leg: Leg::Yes,
        limit: d("0.42"),
        queued_ts: T0 - 50,
        target_shares: Some(d("50")),
        replaces_order_id: Some("gone".into()),
    });
    for t in 0..5 {
        run_step(
            &mut state,
            &cfg,
            T0 + t,
            frame(T0 + t, bk("0.40", "0.45", "0.01")),
        );
        assert_eq!(live_yes(&state), 1);
    }
}

// Shadow mode changes nothing and records both views.
#[test]
fn shadow_policy_acts_exactly_like_legacy_and_records_the_smart_view() {
    let mut legacy_cfg = cfg();
    legacy_cfg.first_leg_passive_entry = true;
    legacy_cfg.order_replacement_policy = ReplacementPolicy::Legacy;
    let mut shadow_cfg = legacy_cfg.clone();
    shadow_cfg.order_replacement_policy = ReplacementPolicy::Shadow;
    let mut a = EngineState::new(d("10000"));
    let mut b = EngineState::new(d("10000"));
    rest(&mut a, "o1", "0.002", "2000", T0 - 300);
    rest(&mut b, "o1", "0.002", "2000", T0 - 300);
    let snap = frame(T0, bk("0.002", "0.004", "0.001"));
    evaluate(&mut a, &legacy_cfg, T0, &snap, None);
    let r = evaluate(&mut b, &shadow_cfg, T0, &snap, None);
    assert_eq!(a.orders, b.orders);
    assert_eq!(a.pending_replaces, b.pending_replaces);
    let dcs = &r.replacement_decisions[0];
    assert!(dcs.shadow);
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    assert_eq!(
        dcs.counterfactual,
        Some(ReplacementOutcome::CancelForSafety)
    );
}

#[test]
fn shadow_steps_match_legacy_steps_over_a_sequence() {
    let mut legacy_cfg = cfg();
    legacy_cfg.first_leg_passive_entry = true;
    legacy_cfg.order_replacement_policy = ReplacementPolicy::Legacy;
    let mut shadow_cfg = legacy_cfg.clone();
    shadow_cfg.order_replacement_policy = ReplacementPolicy::Shadow;
    let books = [
        ("0.40", "0.45"),
        ("0.41", "0.45"),
        ("0.44", "0.47"),
        ("0.40", "0.47"),
        ("0.38", "0.42"),
        ("0.38", "0.42"),
    ];
    let mut a = EngineState::new(d("10000"));
    let mut b = EngineState::new(d("10000"));
    let mut recorded = 0;
    for (i, (bid, ask)) in books.iter().enumerate() {
        let now = T0 + i as i64 * 40;
        let ra = run_step(&mut a, &legacy_cfg, now, frame(now, bk(bid, ask, "0.01")));
        let rb = run_step(&mut b, &shadow_cfg, now, frame(now, bk(bid, ask, "0.01")));
        assert_eq!(ra.placed.len(), rb.placed.len(), "tick {i}");
        assert_eq!(ra.cancelled, rb.cancelled, "tick {i}");
        assert!(ra.replacement_decisions.is_empty());
        recorded += rb.replacement_decisions.len();
        let strip = |s: &EngineState| {
            s.orders
                .iter()
                .map(|o| (o.limit, o.status, o.leg))
                .collect::<Vec<_>>()
        };
        assert_eq!(strip(&a), strip(&b), "tick {i}");
    }
    assert!(recorded > 0, "shadow recorded decisions");
}

#[test]
fn every_safety_cancel_ignores_the_longest_cooldown() {
    // A one-hour minimum age, the maximum allowed, never delays any safety path.
    let mut cfg = cfg();
    cfg.order_replacement_min_age_secs = MAX_MIN_AGE_SECS;
    cfg.reprice_cooldown_secs = 3_600;
    type Mutation = Box<dyn Fn(&mut MarketSnap)>;
    let cases: Vec<(&str, Mutation)> = vec![
        ("stale", Box::new(|s: &mut MarketSnap| s.book_ts -= 600)),
        (
            "disconnected",
            Box::new(|s: &mut MarketSnap| s.data_ok = false),
        ),
        ("event", Box::new(|s: &mut MarketSnap| s.jump = d("0.50"))),
        (
            "crossed",
            Box::new(|s: &mut MarketSnap| s.yes = bk("0.38", "0.40", "0.01")),
        ),
    ];
    for (name, mutate) in cases {
        let mut state = EngineState::new(d("10000"));
        rest(&mut state, "o1", "0.40", "50", T0 - 1);
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: T0 - 1,
                reprices_in_window: 99,
                window_start_ts: T0 - 1,
                last_target: Some(d("0.40")),
                last_direction: 1,
            },
        );
        let mut snap = frame(T0, bk("0.40", "0.45", "0.01"));
        mutate(&mut snap);
        run_step(&mut state, &cfg, T0, snap);
        assert_ne!(
            order(&state, "o1").status,
            OrderStatus::Open,
            "{name}: safety cancel was blocked"
        );
    }
}

#[test]
fn strategy_hold_competitive_bid_is_respected_by_smart() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.hold_competitive_bid = true;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.058", "100", T0 - 10_000);
    // The passive target walked 3 ticks lower; the strategy asks to hold the post-only bid.
    let snap = frame(T0, bk("0.065", "0.068", "0.001"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.055"));
    let dcs = &r.replacement_decisions[0];
    assert_eq!(dcs.outcome, ReplacementOutcome::KeepExisting);
    assert_eq!(dcs.counterfactual, Some(ReplacementOutcome::KeepExisting));
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
    // A higher target is not covered by the hold and is judged on materiality.
    let r = evaluate(&mut state, &cfg, T0 + 1, &snap, Some("0.064"));
    assert_eq!(outcome(&r), ReplacementOutcome::ReplaceOrder);
}

#[test]
fn a_one_tick_shading_flip_never_moves_the_bid() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.order_replacement_confirm_secs = 45;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.022", "500", T0 - 10_000);
    let snap = frame(T0, bk("0.032", "0.039", "0.001"));
    // Observed in production: the target dropped 10 ticks for one tick, then came back.
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.012"));
    assert_eq!(outcome(&r), ReplacementOutcome::WaitForBetterEvidence);
    let r = evaluate(&mut state, &cfg, T0 + 24, &snap, Some("0.022"));
    assert_eq!(outcome(&r), ReplacementOutcome::KeepExisting);
    assert!(state.replacement_candidates.is_empty());
    assert_eq!(order(&state, "o1").status, OrderStatus::Open);
}

#[test]
fn a_persistent_material_move_replaces_after_the_confirmation_time() {
    let mut cfg = cfg();
    cfg.reprice_cooldown_secs = 0;
    cfg.order_replacement_confirm_secs = 45;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.022", "500", T0 - 10_000);
    let snap = frame(T0, bk("0.032", "0.039", "0.001"));
    for t in [0, 24] {
        let r = evaluate(&mut state, &cfg, T0 + t, &snap, Some("0.012"));
        assert_eq!(
            outcome(&r),
            ReplacementOutcome::WaitForBetterEvidence,
            "t+{t}"
        );
    }
    // The candidate survives a restart.
    let json = serde_json::to_string(&state).unwrap();
    let mut state: EngineState = serde_json::from_str(&json).unwrap();
    let r = evaluate(&mut state, &cfg, T0 + 48, &snap, Some("0.013"));
    assert_eq!(outcome(&r), ReplacementOutcome::ReplaceOrder);
    assert!(state.replacement_candidates.is_empty());
}

#[test]
fn persistence_never_delays_a_safety_cancel() {
    let mut cfg = cfg();
    cfg.order_replacement_confirm_secs = 600;
    let mut state = EngineState::new(d("10000"));
    rest(&mut state, "o1", "0.040", "500", T0 - 10_000);
    let snap = frame(T0, bk("0.038", "0.040", "0.001"));
    let r = evaluate(&mut state, &cfg, T0, &snap, Some("0.038"));
    assert_eq!(outcome(&r), ReplacementOutcome::CancelForSafety);
}
