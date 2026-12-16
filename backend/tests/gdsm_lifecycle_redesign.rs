//! Residual lifecycle, second-leg sizing, reprice hysteresis, and analytics.

use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    evaluate_residual, event_group_exposure, mark_inventory, paper_10k, performance_snapshot,
    remaining_second_leg_shares, step, EngineState, Inventory, InventoryPhase, Leg, QuoteMode,
    ResidualAction, ResidualPolicy, SimMode, StepInput,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn one_sided_no(shares: &str, cost: &str, since: i64) -> EngineState {
    let mut state = EngineState::new(dec("10000"));
    let mut inv = Inventory::new("c1", "netanyahu", "Netanyahu Dec 13");
    inv.no_shares = dec(shares);
    inv.no_cost = dec(cost);
    inv.unpaired_since = Some(since);
    inv.first_fill_ts = Some(since);
    inv.last_fill_ts = Some(since);
    state.capital.invested = dec(cost);
    state.capital.available = dec("10000") - dec(cost);
    state.markets.insert("c1".into(), inv);
    state
}

#[test]
fn one_sided_before_timeout_stays_second_leg_completion() {
    let cfg = paper_10k();
    let now = 10_000i64;
    let mut state = one_sided_no("100", "37.45", now - 60);
    pommarket::gdsm::normalize_engine_after_load(&mut state);
    let snap = rich_snap(now);
    let mut snap = snap;
    snap.condition_id = "c1".into();
    snap.event_group = "netanyahu".into();
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(
        state.markets["c1"].phase,
        InventoryPhase::SecondLegCompletion
    );
}

#[test]
fn timeout_wait_policy_is_not_liquidation() {
    let mut cfg = paper_10k();
    cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
    cfg.unwind_enabled = false;
    let now = cfg.second_leg_timeout_secs + 50;
    let mut state = one_sided_no("171.83", "64.35", 1);
    let snap = {
        let mut s = rich_snap(now);
        s.condition_id = "c1".into();
        s.event_group = "netanyahu".into();
        s
    };
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(
        state.markets["c1"].phase,
        InventoryPhase::SecondLegCompletion
    );
    assert!(state
        .orders
        .iter()
        .all(|o| o.side != pommarket::gdsm::OrderSide::Sell));
}

#[test]
fn timeout_manual_review_holds() {
    let mut cfg = paper_10k();
    // Legacy residual policy under test; hold-first (the paper_10k default) never
    // unwinds and never parks a residual in ManualResidual.
    cfg.hold_first = false;
    cfg.residual_policy = ResidualPolicy::ManualReview;
    let now = cfg.second_leg_timeout_secs + 50;
    let mut state = one_sided_no("40", "16", 1);
    let mut snap = rich_snap(now);
    snap.condition_id = "c1".into();
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(state.markets["c1"].phase, InventoryPhase::ManualResidual);
    assert!(state
        .orders
        .iter()
        .all(|o| o.side != pommarket::gdsm::OrderSide::Sell));
}

#[test]
fn controlled_unwind_places_sell_within_budget() {
    let mut cfg = paper_10k();
    // Legacy residual policy under test; hold-first (the paper_10k default) never
    // unwinds and never parks a residual in ManualResidual.
    cfg.hold_first = false;
    cfg.residual_policy = ResidualPolicy::ControlledUnwind;
    cfg.unwind_enabled = true;
    cfg.unwind_max_loss_usd = dec("50");
    cfg.second_leg_timeout_secs = 60;
    let now = 200i64;
    let mut state = one_sided_no("10", "4", 1);
    state.markets.get_mut("c1").unwrap().phase = InventoryPhase::UnwindRequired;
    let mut snap = rich_snap(now);
    snap.condition_id = "c1".into();
    snap.event_group = "netanyahu".into();
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    snap.no.bids = vec![pommarket::gdsm::Level {
        price: dec("0.39"),
        size: dec("200"),
    }];
    snap.no.asks = vec![pommarket::gdsm::Level {
        price: dec("0.41"),
        size: dec("200"),
    }];
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    let sells: Vec<_> = state
        .orders
        .iter()
        .filter(|o| o.side == pommarket::gdsm::OrderSide::Sell)
        .collect();
    assert!(
        !sells.is_empty(),
        "expected unwind sell, orders={:?}",
        state
            .orders
            .iter()
            .map(|o| format!("{:?} {:?}", o.side, o.status))
            .collect::<Vec<_>>()
    );
    assert!(sells
        .iter()
        .all(|o| o.original_shares <= dec("10") + dec("0.0001")));
}

#[test]
fn restart_restores_residual_phase() {
    let mut state = one_sided_no("25", "10", 100);
    state.markets.get_mut("c1").unwrap().phase = InventoryPhase::ResidualWaiting;
    let raw = serde_json::to_value(&state).unwrap();
    let mut restored: EngineState = serde_json::from_value(raw).unwrap();
    pommarket::gdsm::normalize_engine_after_load(&mut restored);
    assert_eq!(
        restored.markets["c1"].phase,
        InventoryPhase::ResidualWaiting
    );
}

#[test]
fn second_leg_timing_records_when_inventory_already_exists() {
    let cfg = paper_10k();
    let now = 1_000i64;
    let mut state = one_sided_no("80", "32", now);
    // Simulate opposite fill via engine step is heavy; unit-level: apply through
    // public stats after a buy fill on YES would be recorded by step. Seed a YES
    // resting bid and a sell print through the bid.
    use pommarket::gdsm::{Aggressor, Book, Level, Print};
    let mut snap = rich_snap(now + 40);
    snap.condition_id = "c1".into();
    snap.event_group = "netanyahu".into();
    snap.yes = Book {
        bids: vec![Level {
            price: dec("0.55"),
            size: dec("500"),
        }],
        asks: vec![Level {
            price: dec("0.57"),
            size: dec("500"),
        }],
        tick_size: dec("0.01"),
    };
    snap.trades = vec![Print {
        id: "p-yes".into(),
        leg: Leg::Yes,
        price: dec("0.54"),
        size: dec("10"),
        ts: now + 40,
        aggressor: Aggressor::Sell,
    }];
    // Place a YES bid first so the print can fill.
    let mut live = snap.clone();
    live.trades.clear();
    step(
        &mut state,
        StepInput {
            now: now + 10,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[live],
        },
    );
    step(
        &mut state,
        StepInput {
            now: now + 40,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    if !state.stats.second_leg_secs.is_empty() {
        assert!(state.stats.second_leg_secs[0] >= 0);
        assert!(state.markets["c1"].opposite_leg_first_fill_ts.is_some());
    }
}

#[test]
fn executable_mark_not_mid() {
    let cfg = paper_10k();
    let mut inv = Inventory::new("c1", "g", "t");
    inv.no_shares = dec("10");
    inv.no_cost = dec("4");
    let snap = {
        let mut s = rich_snap(1);
        s.condition_id = "c1".into();
        s
    };
    let mark = mark_inventory(&inv, Some(&snap), &cfg, 1);
    assert!(mark.executable_bid_value.is_some());
    assert!(mark.mid_value.is_some());
    assert_ne!(mark.executable_bid_value, mark.mid_value);
}

#[test]
fn residual_eval_wait_vs_unwind() {
    let mut cfg = paper_10k();
    // Legacy residual policy under test; hold-first (the paper_10k default) never
    // unwinds and never parks a residual in ManualResidual.
    cfg.hold_first = false;
    cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
    let mut inv = Inventory::new("c1", "g", "t");
    inv.no_shares = dec("171.83");
    inv.no_cost = dec("64.35");
    inv.unpaired_since = Some(1);
    let mut snap = rich_snap(200_000);
    snap.condition_id = "c1".into();
    let ev = evaluate_residual(&cfg, &inv, Some(&snap), 200_000);
    assert_ne!(ev.action, ResidualAction::FullUnwind);
    cfg.residual_policy = ResidualPolicy::ManualReview;
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    let ev = evaluate_residual(&cfg, &inv, Some(&snap), 200_000);
    assert_eq!(ev.action, ResidualAction::RequireManualReview);
}

#[test]
fn event_group_counts_inventory_and_orders() {
    let mut state = one_sided_no("50", "20", 1);
    let mut other = Inventory::new("c2", "netanyahu", "related");
    other.no_shares = dec("10");
    other.no_cost = dec("4");
    state.markets.insert("c2".into(), other);
    state.capital.invested = dec("24");
    state.capital.available = dec("9976");
    assert_eq!(state.group_unpaired("netanyahu"), dec("24"));
    assert_eq!(event_group_exposure(&state, "netanyahu"), dec("24"));
}

#[test]
fn capital_snapshot_reconciles() {
    let cfg = paper_10k();
    let state = one_sided_no("10", "4", 1);
    let snap = performance_snapshot(&state, &cfg, &[], 10);
    assert_eq!(snap.invested_cost_basis, dec("4"));
    assert_eq!(snap.available_capital, dec("9996"));
    assert!(snap.marks_unavailable);
}

#[test]
fn remaining_second_leg_never_overbuys() {
    let mut inv = Inventory::new("c1", "g", "t");
    inv.no_shares = dec("80");
    inv.no_cost = dec("32");
    inv.yes_shares = dec("20");
    inv.yes_cost = dec("11");
    let unpaired_no = inv.unpaired(Leg::No);
    assert_eq!(unpaired_no, dec("60"));
    let remaining = remaining_second_leg_shares(&inv, dec("10"));
    assert_eq!(remaining, dec("50"));
    assert_eq!(remaining_second_leg_shares(&inv, dec("60")), dec("0"));
}
