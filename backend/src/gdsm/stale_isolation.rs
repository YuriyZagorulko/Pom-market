//! Per-market book freshness. One stale book must not halt the other markets.

use std::str::FromStr;

use rust_decimal::Decimal;

use super::engine::{
    release_orders_for_market, step, EngineState, MarketSnap, OrderSide, OrderStatus, QuoteMode,
    Regime, SimMode, StepInput, StepReport,
};
use super::paper_10k;
use super::selection::fixtures::rich_snap;

fn money(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn market(now: i64, id: &str, age_secs: i64) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = id.into();
    snap.yes_token = format!("{id}-yes");
    snap.no_token = format!("{id}-no");
    snap.book_ts = now - age_secs;
    snap.jump = Decimal::ZERO;
    snap.volatility = money("0.01");
    snap
}

fn live_buys(state: &EngineState, id: &str) -> Vec<String> {
    state
        .orders
        .iter()
        .filter(|order| {
            order.condition_id == id
                && order.side == OrderSide::Buy
                && matches!(
                    order.status,
                    OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
                )
        })
        .map(|order| order.id.clone())
        .collect()
}

fn tick(state: &mut EngineState, now: i64, snaps: &[MarketSnap]) -> StepReport {
    let cfg = paper_10k();
    step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps,
        },
    )
}

fn economics_unchanged() {
    let cfg = paper_10k();
    assert_eq!(cfg.max_pair_cost, money("0.98"));
    assert_eq!(cfg.min_net_edge, money("0.01"));
    assert_eq!(cfg.book_stale_secs, 15);
    assert_eq!(cfg.min_depth_usd, money("50"));
    assert_eq!(cfg.max_clip_usd, money("40"));
}

#[test]
fn one_stale_market_does_not_halt_eight_fresh_markets() {
    economics_unchanged();
    let now = 1_700_000_000i64;
    let mut snaps = Vec::new();
    for index in 0..8 {
        snaps.push(market(now, &format!("fresh-{index}"), 0));
    }
    snaps.push(market(now, "stale", 16));
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = tick(&mut state, now, &snaps);
    assert_ne!(report.regime, Regime::Halted);
    assert_eq!(report.regime, Regime::Quiet);
    assert!(live_buys(&state, "stale").is_empty());
    assert!(report
        .audits
        .iter()
        .any(|row| row.condition_id == "stale" && row.action == "STALE_BOOK"));
    for index in 0..8 {
        let id = format!("fresh-{index}");
        assert!(
            !live_buys(&state, &id).is_empty(),
            "{id} was not quoted while another book was stale"
        );
    }
    assert!(state.capital.identity_ok());
    assert_eq!(state.capital.bankroll, Decimal::from(10_000));
}

#[test]
fn several_stale_markets_do_not_block_an_unrelated_fresh_market() {
    let now = 1_700_000_000i64;
    let snaps = vec![
        market(now, "stale-a", 30),
        market(now, "stale-b", 90),
        market(now, "fresh", 0),
    ];
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = tick(&mut state, now, &snaps);
    assert_eq!(report.regime, Regime::Quiet);
    assert_eq!(
        state.stats.book_states.get("stale_unconfirmed").copied(),
        Some(2)
    );
    assert_eq!(state.stats.book_states.get("active").copied(), Some(1));
    assert!(live_buys(&state, "stale-a").is_empty());
    assert!(live_buys(&state, "stale-b").is_empty());
    assert!(!live_buys(&state, "fresh").is_empty());
    assert!(state.capital.identity_ok());
}

#[test]
fn every_stale_book_halts_and_places_nothing() {
    let now = 1_700_000_000i64;
    let snaps = vec![market(now, "a", 16), market(now, "b", 40)];
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = tick(&mut state, now, &snaps);
    assert_eq!(report.regime, Regime::Halted);
    assert!(report.placed.is_empty());
    assert!(state.orders.iter().all(|order| !order.live()));
    assert!(report
        .audits
        .iter()
        .any(|row| row.action == "REGIME_DATA_HALT"));
    assert!(state.capital.identity_ok());
}

#[test]
fn a_stale_market_is_quoted_again_when_its_book_is_fresh() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    let first = tick(
        &mut state,
        now,
        &[market(now, "back", 16), market(now, "other", 0)],
    );
    assert_ne!(first.regime, Regime::Halted);
    assert!(live_buys(&state, "back").is_empty());
    assert!(!live_buys(&state, "other").is_empty());
    let other_before = live_buys(&state, "other");
    let second = tick(
        &mut state,
        now + 5,
        &[market(now + 5, "back", 0), market(now + 5, "other", 0)],
    );
    assert_eq!(second.regime, Regime::Quiet);
    assert!(
        !live_buys(&state, "back").is_empty(),
        "a fresh book must restore the market without a restart"
    );
    assert_eq!(live_buys(&state, "other"), other_before);
    assert!(state.capital.identity_ok());
}

#[test]
fn a_saved_halt_does_not_suppress_a_fresh_book() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    state.regime = Regime::Halted;
    let report = tick(&mut state, now, &[market(now, "fresh", 0)]);
    assert_eq!(report.regime, Regime::Quiet);
    assert!(!live_buys(&state, "fresh").is_empty());
    assert!(state.capital.identity_ok());
}

#[test]
fn the_fifteen_second_line_still_separates_fresh_from_stale() {
    economics_unchanged();
    let now = 1_700_000_000i64;
    let mut fresh = EngineState::new(Decimal::from(10_000));
    let aged = tick(&mut fresh, now, &[market(now, "edge", 15)]);
    assert_ne!(aged.regime, Regime::Halted);
    assert!(!live_buys(&fresh, "edge").is_empty());
    let mut stale = EngineState::new(Decimal::from(10_000));
    let late = tick(&mut stale, now, &[market(now, "edge", 16)]);
    assert_eq!(late.regime, Regime::Halted);
    assert!(live_buys(&stale, "edge").is_empty());
}

#[test]
fn a_stale_cancel_does_not_touch_a_healthy_bid_and_recovery_replaces_once() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(
        &mut state,
        now,
        &[market(now, "keep", 0), market(now, "drop", 0)],
    );
    let keep = live_buys(&state, "keep");
    let drop = live_buys(&state, "drop");
    assert!(!keep.is_empty());
    assert_eq!(drop.len(), keep.len());
    let cancel = tick(
        &mut state,
        now + 1,
        &[market(now + 1, "keep", 0), market(now + 1, "drop", 16)],
    );
    assert_ne!(cancel.regime, Regime::Halted);
    assert_eq!(live_buys(&state, "keep"), keep);
    assert!(drop.iter().all(|id| {
        state
            .orders
            .iter()
            .any(|order| order.id == *id && order.status == OrderStatus::CancelPending)
    }));
    let cfg = paper_10k();
    // The cancelled bid is finalized only after the late-print grace (F1): until then it
    // still counts as live on its leg, and no replacement may stack on top of it.
    let back = now + 1 + cfg.cancel_delay_secs + cfg.late_print_grace_secs + 1;
    let restored = tick(
        &mut state,
        back,
        &[market(back, "keep", 0), market(back, "drop", 0)],
    );
    assert_eq!(restored.regime, Regime::Quiet);
    assert_eq!(live_buys(&state, "keep"), keep);
    let again = live_buys(&state, "drop");
    assert_eq!(
        again.len(),
        drop.len(),
        "recovery must not stack a second live bid"
    );
    assert!(again.iter().all(|id| !drop.contains(id)));
    let third = tick(
        &mut state,
        back + 18,
        &[market(back + 18, "keep", 0), market(back + 18, "drop", 0)],
    );
    assert!(third.placed.is_empty());
    assert_eq!(live_buys(&state, "keep"), keep);
    assert_eq!(live_buys(&state, "drop"), again);
    assert!(state.capital.identity_ok());
}

#[test]
fn a_new_market_does_not_cancel_an_existing_bid() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(&mut state, now, &[market(now, "old", 0)]);
    let old = live_buys(&state, "old");
    tick(
        &mut state,
        now + 2,
        &[market(now + 2, "old", 0), market(now + 2, "new", 0)],
    );
    assert_eq!(live_buys(&state, "old"), old);
    assert!(!live_buys(&state, "new").is_empty());
    assert!(state.capital.identity_ok());
}

#[test]
fn an_event_jump_stops_its_group_and_keeps_independent_markets_trading() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(
        &mut state,
        now,
        &[market(now, "quiet", 0), market(now, "jumpy", 0)],
    );
    let quiet = live_buys(&state, "quiet");
    let mut jumped = market(now + 1, "jumpy", 0);
    jumped.jump = money("0.10");
    let mut independent = market(now + 1, "independent", 0);
    independent.event_group = "other".into();
    let report = tick(
        &mut state,
        now + 1,
        &[
            market(now + 1, "quiet", 0),
            jumped,
            market(now + 1, "stale", 16),
            independent,
        ],
    );
    assert_eq!(report.regime, Regime::Event);
    assert!(!live_buys(&state, "independent").is_empty());
    assert!(live_buys(&state, "jumpy").iter().all(|id| state
        .orders
        .iter()
        .any(|o| &o.id == id && o.status == OrderStatus::CancelPending)));
    assert_eq!(live_buys(&state, "quiet"), quiet);
    assert!(state
        .orders
        .iter()
        .filter(|o| o.condition_id == "quiet")
        .all(|o| o.status == OrderStatus::CancelPending));
    assert!(report
        .audits
        .iter()
        .any(|row| row.action == "REGIME_EVENT_HALT"));
    assert!(state.capital.identity_ok());
}

#[test]
fn scoped_event_cancels_related_orders_without_waiting_for_their_book() {
    use super::engine::{step_market_events, AccountControl};
    use std::collections::BTreeMap;

    let now = 1_700_000_000;
    let cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    let related = market(now, "related", 0);
    let mut independent = market(now, "independent", 0);
    independent.event_group = "independent-group".into();
    tick(&mut state, now, &[related.clone(), independent]);
    assert!(!live_buys(&state, "related").is_empty());
    let independent_ids = live_buys(&state, "independent");

    state.event_group_markets = super::engine::event_group_market_map([
        (related.condition_id.clone(), related.event_group.clone()),
        ("independent".into(), "independent-group".into()),
    ]);
    let mut jumped = market(now + 1, "jumpy", 0);
    jumped.jump = money("0.10");
    step_market_events(
        &mut state,
        StepInput {
            now: now + 1,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[jumped],
        },
        AccountControl::Run,
        &BTreeMap::new(),
        true,
    );
    assert!(state
        .orders
        .iter()
        .filter(|order| order.condition_id == "related")
        .all(|order| order.status == OrderStatus::CancelPending));
    assert_eq!(live_buys(&state, "independent"), independent_ids);
    assert!(state.capital.identity_ok());
}

#[test]
fn scoped_completion_keeps_a_slot_when_opening_order_capacity_is_full() {
    use super::engine::{step, step_market_events, AccountControl, Aggressor, Print};
    use std::collections::BTreeMap;

    let now = 1_700_000_000;
    let mut cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    let mut completing = market(now, "completing", 0);
    let mut occupied = market(now, "occupied", 0);
    occupied.event_group = "occupied-group".into();
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Sequential,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[occupied, completing.clone()],
        },
    );
    let bid = state
        .orders
        .iter()
        .find(|order| order.condition_id == "completing")
        .unwrap()
        .clone();
    assert!(!live_buys(&state, "occupied").is_empty());

    cfg.max_open_orders = 1;
    cfg.max_concurrent_markets = 1;
    completing.book_ts = now + 2;
    completing.trades = vec![Print {
        id: "fill-for-completion".into(),
        leg: bid.leg,
        price: bid.limit - money("0.01"),
        size: bid.original_shares,
        ts: now + 1,
        aggressor: Aggressor::Sell,
    }];
    let report = step_market_events(
        &mut state,
        StepInput {
            now: now + 2,
            mode: QuoteMode::Sequential,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[completing],
        },
        AccountControl::Run,
        &BTreeMap::new(),
        true,
    );
    assert_eq!(report.new_fills.len(), 1);
    assert!(!live_buys(&state, "occupied").is_empty());
    assert!(state
        .orders
        .iter()
        .any(|order| order.condition_id == "completing" && order.leg != bid.leg && order.live()));
    assert!(state.capital.identity_ok());
    assert!(!state.technical_reduce_only);
}

#[test]
fn technical_pressure_blocks_new_first_leg_and_clears_after_step() {
    use super::engine::{step_market_events, AccountControl};
    use std::collections::BTreeMap;

    let now = 1_700_000_000;
    let cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    let snap = market(now, "capacity-new", 0);
    let report = step_market_events(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: std::slice::from_ref(&snap),
        },
        AccountControl::Run,
        &BTreeMap::from([("capacity-new".into(), now)]),
        true,
    );
    assert!(live_buys(&state, "capacity-new").is_empty());
    assert!(report
        .notes
        .iter()
        .any(|note| note.contains("REJECT_QUOTE_TECHNICAL_CAPACITY")));
    assert!(!state.technical_reduce_only);
    let recovered = market(now + 1, "capacity-new", 0);
    step_market_events(
        &mut state,
        StepInput {
            now: now + 1,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: std::slice::from_ref(&recovered),
        },
        AccountControl::Run,
        &BTreeMap::from([("capacity-new".into(), now + 1)]),
        false,
    );
    assert!(!live_buys(&state, "capacity-new").is_empty());
    assert!(state.capital.identity_ok());
}

#[test]
fn technical_pressure_preserves_pending_first_leg_replacement() {
    use super::engine::{step_market_events, AccountControl, Leg, PendingReplace};
    use std::collections::BTreeMap;

    let now = 1_700_000_000;
    let cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    state.pending_replaces.push(PendingReplace {
        condition_id: "capacity-replace".into(),
        leg: Leg::Yes,
        limit: money("0.30"),
        queued_ts: now,
        target_shares: Some(Decimal::from(50)),
        replaces_order_id: Some("cancelled-first-leg".into()),
    });
    let snap = market(now, "capacity-replace", 0);
    step_market_events(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: std::slice::from_ref(&snap),
        },
        AccountControl::Run,
        &BTreeMap::from([("capacity-replace".into(), now)]),
        true,
    );
    assert_eq!(state.pending_replaces.len(), 1);
    assert!(live_buys(&state, "capacity-replace").is_empty());
}

#[test]
fn daily_loss_blocks_quotes_and_is_not_bypassed_by_freshness() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    state.day_stamp = now.div_euclid(86_400);
    state.day_realized_base = Decimal::ZERO;
    state.capital.realized = money("-500");
    state.capital.available = money("9500");
    let report = tick(
        &mut state,
        now,
        &[market(now, "fresh", 0), market(now, "stale", 16)],
    );
    assert!(report.placed.is_empty());
    assert!(live_buys(&state, "fresh").is_empty());
    assert!(report
        .audits
        .iter()
        .any(|row| row.action == "REGIME_DAILY_LOSS_HALT"));
    assert!(state.capital.identity_ok());
    assert_eq!(
        state.capital.available + state.capital.reserved + state.capital.invested,
        state.capital.bankroll + state.capital.realized
    );
}

#[test]
fn a_fill_updates_identity_once_and_the_same_print_does_not_count_again() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(&mut state, now, &[market(now, "fill", 0)]);
    let order = state
        .orders
        .iter()
        .find(|order| order.condition_id == "fill" && order.live())
        .unwrap()
        .clone();
    let mut hit = market(now + 2, "fill", 0);
    hit.trades = vec![super::engine::Print {
        id: "print-once".into(),
        leg: order.leg,
        price: order.limit - money("0.01"),
        size: order.original_shares,
        ts: now + 1,
        aggressor: super::engine::Aggressor::Sell,
    }];
    let report = tick(&mut state, now + 2, &[hit.clone()]);
    assert_eq!(report.new_fills.len(), 1);
    assert!(state.capital.identity_ok());
    let invested = state.capital.invested;
    let again = tick(&mut state, now + 3, &[hit]);
    assert!(again.new_fills.is_empty());
    assert_eq!(state.capital.invested, invested);
    assert!(state.capital.identity_ok());
}

#[test]
fn no_available_cash_rejects_the_quote_without_a_fake_pass() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    state.capital.available = Decimal::ZERO;
    state.capital.invested = Decimal::from(10_000);
    let report = tick(&mut state, now, &[market(now, "broke", 0)]);
    assert!(report.placed.is_empty());
    assert!(live_buys(&state, "broke").is_empty());
    assert!(report.audits.iter().any(|row| {
        row.action == "REJECT_QUOTE_CAPITAL_LIMIT"
            && row.decision_reason.to_lowercase().contains("capital")
    }));
    assert!(state.capital.identity_ok());
}

#[test]
fn one_market_limit_rejects_the_second_market() {
    let now = 1_700_000_000i64;
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 1;
    let snaps = vec![market(now, "first", 0), market(now, "second", 0)];
    let mut state = EngineState::new(Decimal::from(10_000));
    let report = step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &snaps,
        },
    );
    assert!(!live_buys(&state, "first").is_empty());
    assert!(live_buys(&state, "second").is_empty());
    assert!(report.audits.iter().any(|row| {
        row.condition_id == "second"
            && (row.action.contains("CONCURRENT")
                || row.decision_reason.to_lowercase().contains("concurrent")
                || row.decision_reason.to_lowercase().contains("position"))
    }));
    assert!(state.capital.identity_ok());
}

#[test]
fn releasing_one_market_keeps_the_other_market_bid() {
    let now = 1_700_000_000i64;
    let mut state = EngineState::new(Decimal::from(10_000));
    tick(
        &mut state,
        now,
        &[market(now, "stay", 0), market(now, "gone", 0)],
    );
    let stay = live_buys(&state, "stay");
    release_orders_for_market(&mut state, "gone").unwrap();
    assert_eq!(live_buys(&state, "stay"), stay);
    assert!(state
        .orders
        .iter()
        .filter(|order| order.condition_id == "gone")
        .all(|order| !matches!(order.status, OrderStatus::Open | OrderStatus::Partial)));
    assert!(state.capital.identity_ok());
}

#[test]
fn partial_observation_cannot_release_another_markets_cancel_reserve() {
    use super::engine::{step_market_events, AccountControl, Aggressor, Print};
    use std::collections::BTreeMap;

    let now = 1_700_000_000;
    let cfg = paper_10k();
    let mut state = EngineState::new(Decimal::from(10_000));
    let old = market(now, "old-cancel", 0);
    tick(&mut state, now, &[old.clone()]);
    let index = state
        .orders
        .iter()
        .position(|order| order.condition_id == "old-cancel")
        .unwrap();
    let old_id = state.orders[index].id.clone();
    let leg = state.orders[index].leg;
    let effective = now + 30;
    state.orders[index].status = OrderStatus::CancelPending;
    state.orders[index].cancel_effective_ts = Some(effective);
    let time = effective + cfg.late_print_grace_secs + 1;
    let independent = market(time, "independent", 0);
    step_market_events(
        &mut state,
        StepInput {
            now: time,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[independent],
        },
        AccountControl::Run,
        &BTreeMap::from([("independent".into(), time)]),
        true,
    );
    assert_eq!(state.orders[index].status, OrderStatus::CancelPending);
    assert!(state.orders[index].reserved_usd > Decimal::ZERO);

    let mut recovered = market(time + 1, "old-cancel", 0);
    recovered.trades = vec![Print {
        id: "late-before-cancel".into(),
        leg,
        price: state.orders[index].limit - money("0.01"),
        size: Decimal::ONE,
        ts: effective - 1,
        aggressor: Aggressor::Sell,
    }];
    let input = |now| StepInput {
        now,
        mode: QuoteMode::Hybrid,
        sim: SimMode::Conservative,
        config: &cfg,
        snaps: std::slice::from_ref(&recovered),
    };
    let report = step_market_events(
        &mut state,
        input(time + 1),
        AccountControl::Run,
        &BTreeMap::from([("old-cancel".into(), time + 1)]),
        true,
    );
    assert!(report
        .new_fills
        .iter()
        .any(|fill| fill.order_id == old_id && fill.shares == Decimal::ONE));
    assert_eq!(state.orders[index].status, OrderStatus::Cancelled);
    let again = step_market_events(
        &mut state,
        input(time + 2),
        AccountControl::Run,
        &BTreeMap::from([("old-cancel".into(), time + 2)]),
        true,
    );
    assert!(again.new_fills.is_empty());
    assert!(state.capital.identity_ok());
}
