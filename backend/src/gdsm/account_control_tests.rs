//! Account-level control (SOFT CLOSE / EMERGENCY STOP / HARD CLOSE) in the engine step.
//! These run the real `step` with the same snaps the strategy tests use.

use super::*;

fn cfg() -> GdsmConfig {
    let mut c = paper_10k();
    c.min_clip_usd = dec("10");
    c.max_clip_usd = dec("40");
    c.min_depth_usd = dec("10");
    c.min_liquidity_usd = dec("10");
    c.max_unpaired_per_market_usd = dec("80");
    c.max_unpaired_total_usd = dec("100");
    c.max_event_group_unpaired_usd = dec("100");
    c.max_deployed_usd = dec("200");
    c.reserve_ratio = dec("0.30");
    c.book_stale_secs = 30;
    c.second_leg_timeout_secs = 100;
    // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered by
    // `late_print_scenarios.rs` (F1 2026-12-11).
    c.late_print_grace_secs = 0;
    c
}

fn book(bid: &str, ask: &str) -> Book {
    Book {
        bids: vec![Level {
            price: dec(bid),
            size: dec("500"),
        }],
        asks: vec![Level {
            price: dec(ask),
            size: dec("500"),
        }],
        tick_size: dec("0.01"),
    }
}

fn snap(now: i64) -> MarketSnap {
    MarketSnap {
        condition_id: "c1".into(),
        event_group: "iran".into(),
        title: "Ceasefire".into(),
        yes_token: "yes".into(),
        no_token: "no".into(),
        yes: book("0.40", "0.43"),
        no: book("0.52", "0.55"),
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: dec("0.01"),
        liquidity_usd: dec("5000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 20 * 86400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
    }
}

fn sell_print(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
    Print {
        id: id.into(),
        leg,
        price: dec(price),
        size: dec(size),
        ts,
        aggressor: Aggressor::Sell,
    }
}

fn run(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snaps: &[MarketSnap],
    now: i64,
    control: AccountControl,
) -> StepReport {
    step_controlled(
        state,
        StepInput {
            now,
            mode: QuoteMode::Simultaneous,
            sim: SimMode::Conservative,
            config: cfg,
            snaps,
        },
        control,
    )
}

fn live_buys(state: &EngineState) -> usize {
    state
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy && o.status != OrderStatus::CancelPending)
        .count()
}

fn seed(state: &mut EngineState, leg: Leg, shares: &str, cost: &str, now: i64) {
    let inv = state
        .markets
        .entry("c1".into())
        .or_insert_with(|| Inventory::new("c1", "iran", "Ceasefire"));
    inv.add(leg, dec(shares), dec(cost), now);
    state.capital.available -= dec(cost);
    state.capital.invested += dec(cost);
}

#[test]
fn run_places_both_legs_baseline() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    let r = run(&mut state, &cfg, &[snap(now)], now, AccountControl::Run);
    assert_eq!(r.placed.len(), 2);
    assert_eq!(state.stats.account_control_refusals, 0);
}

#[test]
fn soft_close_places_no_new_entries() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    let r = run(
        &mut state,
        &cfg,
        &[snap(now)],
        now,
        AccountControl::ReduceOnly {
            complete_second_leg: false,
        },
    );
    assert!(
        r.placed.is_empty(),
        "reduce only must not place entries: {:?}",
        r.placed
    );
    assert!(state.stats.account_control_refusals > 0);
    assert_eq!(state.capital.reserved, zero());
    assert!(state.capital.identity_ok());
    // The control is per call: the state is back to Run afterwards (never persisted).
    assert_eq!(state.account_control, AccountControl::Run);
}

#[test]
fn soft_close_cancels_resting_buys_and_still_records_fills_until_effective() {
    let cfg = cfg(); // cancel_delay_secs = 2
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    run(&mut state, &cfg, &[snap(now)], now, AccountControl::Run);
    assert_eq!(live_buys(&state), 2);
    let soft = AccountControl::ReduceOnly {
        complete_second_leg: false,
    };
    let r = run(&mut state, &cfg, &[snap(now + 1)], now + 1, soft);
    assert!(r.placed.is_empty());
    assert_eq!(live_buys(&state), 0, "every buy is cancel-pending");
    assert!(state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Buy)
        .all(|o| o.status == OrderStatus::CancelPending));
    // A print inside the cancel delay still fills the resting order.
    let mut s = snap(now + 2);
    s.trades = vec![sell_print("p1", Leg::Yes, "0.39", "1000", now + 2)];
    let r = run(&mut state, &cfg, &[s], now + 2, soft);
    assert_eq!(r.new_fills.len(), 1, "fill during the cancel delay is kept");
    // After the delay every buy is cancelled and reservations are released.
    run(&mut state, &cfg, &[snap(now + 10)], now + 10, soft);
    assert!(state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Buy)
        .all(|o| !o.live()));
    assert_eq!(state.capital.reserved, zero());
    assert!(state.capital.identity_ok());
}

#[test]
fn soft_close_still_merges_pairs() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    seed(&mut state, Leg::Yes, "50", "20", now);
    seed(&mut state, Leg::No, "50", "26", now);
    let r = run(
        &mut state,
        &cfg,
        &[snap(now + 1)],
        now + 1,
        AccountControl::ReduceOnly {
            complete_second_leg: false,
        },
    );
    assert_eq!(
        r.new_merges.len(),
        1,
        "reduce only keeps merging: {:?}",
        r.notes
    );
    assert!(r.placed.is_empty());
    assert!(state.capital.identity_ok());
}

#[test]
fn soft_close_second_leg_completion_is_opt_in_and_capped() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    seed(&mut state, Leg::Yes, "30", "12", now);
    // Not allowed by default.
    let r = run(
        &mut state,
        &cfg,
        &[snap(now + 1)],
        now + 1,
        AccountControl::ReduceOnly {
            complete_second_leg: false,
        },
    );
    assert!(r.placed.is_empty());
    // Allowed when the policy explicitly permits it: only the NO leg, at most the unpaired YES.
    let r = run(
        &mut state,
        &cfg,
        &[snap(now + 2)],
        now + 2,
        AccountControl::ReduceOnly {
            complete_second_leg: true,
        },
    );
    assert!(
        !r.placed.is_empty(),
        "completion bid expected: {:?}",
        r.notes
    );
    for o in state
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
    {
        assert_eq!(o.leg, Leg::No, "only the completing leg may rest");
        assert!(
            o.original_shares <= dec("30"),
            "capped at unpaired shares: {}",
            o.original_shares
        );
    }
}

#[test]
fn emergency_stop_blocks_everything_and_does_not_merge_or_sell() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    run(&mut state, &cfg, &[snap(now)], now, AccountControl::Run);
    seed(&mut state, Leg::Yes, "50", "20", now);
    seed(&mut state, Leg::No, "50", "26", now);
    let before_sells = state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell)
        .count();
    let r = run(
        &mut state,
        &cfg,
        &[snap(now + 1)],
        now + 1,
        AccountControl::Emergency,
    );
    assert!(r.placed.is_empty());
    assert!(r.new_merges.is_empty(), "emergency stop never merges");
    assert_eq!(
        state
            .orders
            .iter()
            .filter(|o| o.side == OrderSide::Sell)
            .count(),
        before_sells
    );
    assert_eq!(live_buys(&state), 0);
    // Shares are untouched: no automatic selling.
    let inv = state.markets.get("c1").unwrap();
    assert!(inv.yes_shares >= dec("50") && inv.no_shares >= dec("50"));
    assert!(state.capital.identity_ok());
}

#[test]
fn hard_close_control_blocks_strategy_entries() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    let r = run(
        &mut state,
        &cfg,
        &[snap(now)],
        now,
        AccountControl::Liquidating,
    );
    assert!(r.placed.is_empty());
}

#[test]
fn control_without_books_cancels_resting_orders() {
    let cfg = cfg();
    let now = 1_000_000;
    let mut state = EngineState::new(dec("10000"));
    run(&mut state, &cfg, &[snap(now)], now, AccountControl::Run);
    let r = enforce_control_without_books(&mut state, &cfg, now + 1, AccountControl::Emergency);
    assert!(!r.cancelled.is_empty() || !r.order_events.is_empty());
    assert_eq!(live_buys(&state), 0);
    enforce_control_without_books(&mut state, &cfg, now + 10, AccountControl::Emergency);
    assert!(state.orders.iter().all(|o| !o.live()));
    assert_eq!(state.capital.reserved, zero());
    assert!(state.capital.identity_ok());
}

#[test]
fn account_buy_cap_codes() {
    let mut state = EngineState::new(dec("100"));
    state.account_control = AccountControl::Emergency;
    assert_eq!(
        account_buy_cap(&state, "c1", Leg::Yes).unwrap_err().0,
        "REJECT_ACCOUNT_EMERGENCY_STOP"
    );
    state.account_control = AccountControl::Liquidating;
    assert_eq!(
        account_buy_cap(&state, "c1", Leg::Yes).unwrap_err().0,
        "REJECT_ACCOUNT_HARD_CLOSE"
    );
    state.account_control = AccountControl::ReduceOnly {
        complete_second_leg: false,
    };
    assert_eq!(
        account_buy_cap(&state, "c1", Leg::Yes).unwrap_err().0,
        "REJECT_ACCOUNT_REDUCE_ONLY"
    );
    state.account_control = AccountControl::Run;
    assert_eq!(account_buy_cap(&state, "c1", Leg::Yes).unwrap(), None);
}
