//! PAPER unwind execution scenarios (isolated config; not production defaults).

use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    normalize_engine_after_load, step, Aggressor, Book, EngineState, GdsmConfig, Inventory,
    InventoryPhase, Leg, Level, OrderSide, OrderStatus, Print, QuoteMode, Regime, SimMode,
    StepInput,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn unwind_cfg() -> GdsmConfig {
    let mut cfg = pommarket::gdsm::paper_10k();
    cfg.residual_policy = pommarket::gdsm::ResidualPolicy::ControlledUnwind;
    // Pre-hold-first residual policy: hold-first never places an unwind sell.
    cfg.hold_first = false;
    cfg.unwind_enabled = true;
    cfg.unwind_max_loss_usd = dec("15");
    cfg.second_leg_timeout_secs = 60;
    cfg.min_depth_usd = dec("10");
    cfg.min_liquidity_usd = dec("10");
    cfg.book_stale_secs = 3600;
    cfg
}

fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
    Book {
        bids: vec![Level {
            price: dec(bid),
            size: dec(bsz),
        }],
        asks: vec![Level {
            price: dec(ask),
            size: dec(asz),
        }],
        tick_size: dec("0.01"),
    }
}

const CID: &str = "cond-excellent";

fn one_sided_no_state(shares: Decimal, cost: Decimal, now: i64) -> EngineState {
    let mut state = EngineState::new(dec("10000"));
    let mut inv = Inventory::new(CID, "iran", "Ceasefire");
    inv.no_shares = shares;
    inv.no_cost = cost;
    inv.unpaired_since = Some(now - 120);
    inv.phase = InventoryPhase::UnwindRequired;
    state.markets.insert(CID.into(), inv);
    state.capital.invested = cost;
    state.capital.available = dec("10000") - cost;
    state
}

#[test]
fn unwind_success_buy_aggressor_reduces_inventory() {
    let cfg = unwind_cfg();
    let now = 8_000_000i64;
    let mut state = one_sided_no_state(dec("40"), dec("16"), now);
    let mut snap = rich_snap(now);
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    snap.no = book("0.38", "200", "0.41", "200");
    let report = step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(report.placed.len(), 1);
    let sell = state
        .orders
        .iter()
        .find(|o| o.side == OrderSide::Sell)
        .unwrap();
    assert!(sell.limit >= dec("0.39"));
    let mut hit = rich_snap(now + 1);
    hit.yes.bids.clear();
    hit.yes.asks.clear();
    hit.no = book("0.38", "200", "0.41", "200");
    hit.trades = vec![Print {
        id: "buy-through".into(),
        leg: Leg::No,
        price: dec("0.41"),
        size: dec("40"),
        ts: now + 1,
        aggressor: Aggressor::Buy,
    }];
    let fill_report = step(
        &mut state,
        StepInput {
            now: now + 1,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[hit],
        },
    );
    assert_eq!(fill_report.new_fills.len(), 1);
    assert!(state.markets[CID].no_shares <= dec("0.0001"));
    assert!(state.capital.realized != dec("0"));
    assert!(state.capital.identity_ok());
}

#[test]
fn unwind_no_bid_does_not_invent_fill() {
    let cfg = unwind_cfg();
    let now = 8_100_000i64;
    let mut state = one_sided_no_state(dec("30"), dec("12"), now);
    let mut snap = rich_snap(now);
    snap.no = Book {
        bids: vec![],
        asks: vec![Level {
            price: dec("0.99"),
            size: dec("10"),
        }],
        tick_size: dec("0.01"),
    };
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(state.markets[CID].no_shares, dec("30"));
    assert!(
        state.markets[CID].phase == InventoryPhase::ManualResidual
            || state
                .orders
                .iter()
                .all(|o| o.side != OrderSide::Sell || !o.live())
    );
}

#[test]
fn unwind_respects_loss_budget_floor_on_sell_limit() {
    let mut cfg = unwind_cfg();
    cfg.unwind_max_loss_usd = dec("4");
    let now = 8_200_000i64;
    let shares = dec("40");
    let cost = dec("16");
    let avg = cost / shares;
    let mut state = one_sided_no_state(shares, cost, now);
    let mut snap = rich_snap(now);
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    snap.no = book("0.30", "100", "0.33", "100");
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    let sell = state
        .orders
        .iter()
        .find(|o| o.side == OrderSide::Sell && o.live())
        .expect("sell placed");
    let floor = avg - cfg.unwind_max_loss_usd / shares;
    assert!(sell.limit >= floor - dec("0.01"));
}

#[test]
fn unwind_partial_fill_keeps_inventory_and_phase() {
    let cfg = unwind_cfg();
    let now = 8_300_000i64;
    let mut state = one_sided_no_state(dec("40"), dec("16"), now);
    state.orders.push(pommarket::gdsm::RestingOrder {
        id: "sell-partial".into(),
        condition_id: CID.into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.42"),
        original_shares: dec("40"),
        filled_shares: dec("0"),
        reserved_usd: dec("0"),
        status: OrderStatus::Open,
        placed_ts: now - 5,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                                        ..Default::default()
                                                    });
    state.markets.get_mut(CID).unwrap().phase = InventoryPhase::UnwindInProgress;
    let mut hit = rich_snap(now);
    hit.no = book("0.38", "200", "0.42", "200");
    hit.trades = vec![Print {
        id: "partial".into(),
        leg: Leg::No,
        price: dec("0.43"),
        size: dec("15"),
        ts: now,
        aggressor: Aggressor::Buy,
    }];
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[hit],
        },
    );
    assert_eq!(state.markets[CID].no_shares, dec("25"));
    assert!(state.markets[CID].yes_shares <= dec("0.0001"));
    assert!(
        state
            .orders
            .iter()
            .any(|o| o.side == OrderSide::Sell && o.live()),
        "residual sell should remain"
    );
    assert!(state.capital.identity_ok());
}

#[test]
fn unwind_full_fill_flattens_inventory() {
    let cfg = unwind_cfg();
    let now = 8_350_000i64;
    let mut state = one_sided_no_state(dec("20"), dec("8"), now);
    state.orders.push(pommarket::gdsm::RestingOrder {
        id: "sell-full".into(),
        condition_id: CID.into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.43"),
        original_shares: dec("20"),
        filled_shares: dec("0"),
        reserved_usd: dec("0"),
        status: OrderStatus::Open,
        placed_ts: now - 1,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                                        ..Default::default()
                                                    });
    state.markets.get_mut(CID).unwrap().phase = InventoryPhase::UnwindInProgress;
    let mut hit = rich_snap(now);
    hit.trades = vec![Print {
        id: "full-exit".into(),
        leg: Leg::No,
        price: dec("0.44"),
        size: dec("20"),
        ts: now,
        aggressor: Aggressor::Buy,
    }];
    step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[hit],
        },
    );
    assert!(state.markets[CID].no_shares <= dec("0.0001"));
    assert!(!state
        .orders
        .iter()
        .any(|o| o.side == OrderSide::Sell && o.live()));
    assert!(state.capital.identity_ok());
}

#[test]
fn unwind_restart_does_not_duplicate_sell_order() {
    let cfg = unwind_cfg();
    let now = 8_400_000i64;
    let mut state = one_sided_no_state(dec("25"), dec("10"), now);
    state.orders.push(pommarket::gdsm::RestingOrder {
        id: "sell-live".into(),
        condition_id: CID.into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.44"),
        original_shares: dec("25"),
        filled_shares: dec("0"),
        reserved_usd: dec("0"),
        status: OrderStatus::Open,
        placed_ts: now - 1,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                                        ..Default::default()
                                                    });
    state.markets.get_mut(CID).unwrap().phase = InventoryPhase::UnwindInProgress;
    let raw = serde_json::to_vec(&state).unwrap();
    let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
    normalize_engine_after_load(&mut restored);
    let snap = rich_snap(now);
    for tick in 0..2 {
        step(
            &mut restored,
            StepInput {
                now: now + tick,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
    }
    let live_sells = restored
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell && o.live())
        .count();
    assert_eq!(live_sells, 1);
}

#[test]
fn timed_out_market_does_not_set_portfolio_reduce_only() {
    let mut cfg = unwind_cfg();
    cfg.unwind_enabled = false;
    let now = 8_500_000i64;
    let mut state = EngineState::new(dec("10000"));
    let mut expired = Inventory::new(CID, "eg", "Expired");
    expired.no_shares = dec("10");
    expired.no_cost = dec("4");
    expired.unpaired_since = Some(now - cfg.second_leg_timeout_secs - 5);
    state.markets.insert("c1".into(), expired);
    state.capital.invested = dec("4");
    state.capital.available = dec("9996");
    let snap = rich_snap(now);
    let report = step(
        &mut state,
        StepInput {
            now,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    assert_eq!(report.regime, Regime::Quiet);
}
