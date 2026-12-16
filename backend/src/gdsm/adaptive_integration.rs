//! Deterministic `gdsm::step` coverage for adaptive unpaired management.
//! The fixture is in-memory. It does not open a database or touch a running strategy.

use rust_decimal::Decimal;

use super::engine::InventoryPhase;
use super::engine::{
    dec, legacy_policy_paper_10k, step, Aggressor, Book, EngineState, Inventory, Leg, Level,
    MarketSnap, OrderSide, OrderStatus, Print, QuoteMode, Regime, SimMode, StepInput, StepReport,
};
use super::GdsmConfig;

fn cfg_fee(fee_bps: i32) -> GdsmConfig {
    let mut cfg = legacy_policy_paper_10k();
    cfg.adaptive_unpaired = true;
    cfg.fee_bps = fee_bps;
    // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered by
    // `late_print_scenarios.rs` (F1 2026-12-11).
    cfg.late_print_grace_secs = 0;
    cfg
}

fn cfg() -> GdsmConfig {
    cfg_fee(0)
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

fn book_ask_only(ask: &str, asz: &str) -> Book {
    Book {
        bids: vec![],
        asks: vec![Level {
            price: dec(ask),
            size: dec(asz),
        }],
        tick_size: dec("0.01"),
    }
}

fn snap_at(now: i64, yes: Book, no: Book, trades: Vec<Print>, book_ts: i64) -> MarketSnap {
    MarketSnap {
        condition_id: "c-adapt".into(),
        event_group: "eg".into(),
        title: "adaptive fixture".into(),
        yes_token: "yes".into(),
        no_token: "no".into(),
        liquidity_usd: dec("5000"),
        yes,
        no,
        trades,
        data_ok: true,
        book_ts,
        venue_confirmed_ts: 0,
        jump: Decimal::ZERO,
        volatility: dec("0.01"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: Decimal::ZERO,
    }
}

fn snap(now: i64, yes: Book, no: Book) -> MarketSnap {
    snap_at(now, yes, no, vec![], now)
}

/// 100 YES at $0.50. Cash is the complement so capital identity holds.
fn unpaired(now: i64, age_secs: i64) -> EngineState {
    let mut state = EngineState::new(dec("10000"));
    let since = now - age_secs;
    let mut inv = Inventory::new("c-adapt", "eg", "adaptive fixture");
    inv.yes_shares = dec("100");
    inv.yes_cost = dec("50");
    inv.first_fill_ts = Some(since);
    inv.unpaired_since = Some(since);
    inv.last_fill_ts = Some(since);
    inv.phase = InventoryPhase::SecondLegCompletion;
    state.markets.insert("c-adapt".into(), inv);
    state.capital.invested = dec("50");
    state.capital.available = dec("9950");
    state
}

fn tick(state: &mut EngineState, cfg: &GdsmConfig, now: i64, snap: &MarketSnap) -> StepReport {
    step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: cfg,
            snaps: std::slice::from_ref(snap),
        },
    )
}

fn reload(state: &EngineState) -> EngineState {
    let raw = serde_json::to_value(state).expect("serialize");
    serde_json::from_value(raw).expect("reload")
}

fn decision(state: &EngineState) -> Option<String> {
    state
        .markets
        .get("c-adapt")
        .and_then(|m| m.last_residual.as_ref())
        .map(|e| e.decision.clone())
}

fn live_orders(state: &EngineState, side: OrderSide) -> Vec<&super::engine::RestingOrder> {
    state
        .orders
        .iter()
        .filter(|o| o.condition_id == "c-adapt" && o.side == side && o.live())
        .collect()
}

fn assert_identity(state: &EngineState) {
    assert!(
        state.capital.identity_ok(),
        "available {} reserved {} invested {} realized {} bankroll {}",
        state.capital.available,
        state.capital.reserved,
        state.capital.invested,
        state.capital.realized,
        state.capital.bankroll
    );
}

/// Bid 0.70 is $0.20/share. Opposite ask 0.40 is only $0.10/share, so the sale wins.
fn rich_yes(now: i64) -> MarketSnap {
    snap(
        now,
        book("0.70", "200", "0.76", "200"),
        book("0.34", "300", "0.40", "300"),
    )
}

fn dump(label: &str, state: &EngineState) {
    let phase = state
        .markets
        .get("c-adapt")
        .map(|m| format!("{:?}", m.phase));
    let shares = state
        .markets
        .get("c-adapt")
        .map(|m| (m.yes_shares, m.no_shares));
    let orders: Vec<_> = state
        .orders
        .iter()
        .map(|o| {
            format!(
                "{} {:?} {:?} {:?} limit {} size {} filled {} reserved {} post_only {} status {:?} cancel {:?}",
                o.id,
                o.leg,
                o.side,
                o.leg_role,
                o.limit,
                o.original_shares,
                o.filled_shares,
                o.reserved_usd,
                o.post_only,
                o.status,
                o.cancellation_reason
            )
        })
        .collect();
    let economics = state.markets.get("c-adapt").and_then(|m| {
        m.last_residual.as_ref().map(|e| {
            format!(
                "action={:?} pair={:?} pair_pnl={:?} unwind={:?} roi={:?} rejected={:?} next={:?} reason={}",
                e.action,
                e.estimated_pair_cost,
                e.expected_pair_profit,
                e.estimated_unwind_pnl,
                e.sell_roi,
                e.rejected,
                e.next_review_secs,
                e.rejection_reason
            )
        })
    });
    let line = format!(
        "TRACE {label} decision={:?} phase={phase:?} shares={shares:?} available={} reserved={} invested={} realized={} economics={economics:?} orders={orders:?}",
        decision(state),
        state.capital.available,
        state.capital.reserved,
        state.capital.invested,
        state.capital.realized
    );
    eprintln!("{line}");
    let _ = std::fs::write(format!("/tmp/gdsm-adapt-{label}.txt"), line);
}

#[test]
fn sell_places_one_post_only_ask_above_the_bid_then_a_partial_print_reduces_inventory() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    let market = rich_yes(now);
    let report = tick(&mut state, &cfg, now, &market);
    dump("sell-decision", &state);
    eprintln!("TRACE sell-notes {:?}", report.notes);
    assert_eq!(
        decision(&state).as_deref(),
        Some("sell"),
        "{:?}",
        report.notes
    );
    let sells = live_orders(&state, OrderSide::Sell);
    assert_eq!(sells.len(), 1, "placed {:?}", report.placed);
    assert!(sells[0].post_only);
    assert_eq!(sells[0].limit, dec("0.71"));
    assert_eq!(sells[0].original_shares, dec("100"));
    assert!(live_orders(&state, OrderSide::Buy).is_empty());
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&state);

    let reloaded = reload(&state);
    assert_eq!(decision(&reloaded).as_deref(), Some("sell"));
    assert_eq!(live_orders(&reloaded, OrderSide::Sell).len(), 1);
    let mut state = reloaded;
    let again = tick(&mut state, &cfg, now + 5, &rich_yes(now + 5));
    assert!(again
        .placed
        .iter()
        .all(|id| !id.starts_with("sell-") || live_orders(&state, OrderSide::Sell).len() == 1));
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);

    let mut filling = rich_yes(now + 10);
    filling.trades.push(Print {
        id: "print-partial".into(),
        leg: Leg::Yes,
        price: dec("0.72"),
        size: dec("40"),
        ts: now + 10,
        aggressor: Aggressor::Buy,
    });
    let filled = tick(&mut state, &cfg, now + 10, &filling);
    assert_eq!(filled.new_fills.len(), 1, "{:?}", filled.notes);
    assert_eq!(filled.new_fills[0].shares, dec("40"));
    // The resting 0.71 ask trades at its own limit; the 0.72 print is recorded beside it.
    assert_eq!(filled.new_fills[0].price, dec("0.71"));
    assert_eq!(filled.new_fills[0].print_price, Some(dec("0.72")));
    dump("sell-partial", &state);
    assert_eq!(filled.new_fills[0].fee, Decimal::ZERO);
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(state.capital.invested, dec("30"));
    assert_eq!(state.capital.available, dec("9978.4"));
    assert_eq!(state.capital.realized, dec("8.4"));
    assert_eq!(state.capital.reserved, Decimal::ZERO);
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
    assert_eq!(
        live_orders(&state, OrderSide::Sell)[0].status,
        OrderStatus::Partial
    );
    assert_identity(&state);
    let after = reload(&state);
    assert_eq!(after.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(after.capital.available, dec("9978.4"));
    assert_eq!(live_orders(&after, OrderSide::Sell).len(), 1);
    let mut after = after;
    tick(&mut after, &cfg, now + 20, &rich_yes(now + 20));
    assert_eq!(live_orders(&after, OrderSide::Sell).len(), 1);
    assert_identity(&after);
}

#[test]
fn sell_fill_subtracts_the_configured_fee() {
    let cfg = cfg_fee(100);
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    assert_eq!(decision(&state).as_deref(), Some("sell"));
    let mut filling = rich_yes(now + 10);
    filling.trades.push(Print {
        id: "print-fee".into(),
        leg: Leg::Yes,
        price: dec("0.72"),
        size: dec("40"),
        ts: now + 10,
        aggressor: Aggressor::Buy,
    });
    let filled = tick(&mut state, &cfg, now + 10, &filling);
    assert_eq!(filled.new_fills.len(), 1);
    assert_eq!(filled.new_fills[0].fee, dec("0.284"));
    assert_eq!(state.capital.realized, dec("8.116"));
    assert_eq!(state.capital.invested, dec("30"));
    assert_eq!(state.capital.available, dec("9978.116"));
    assert_identity(&state);
    let restored = reload(&state);
    assert_eq!(restored.capital.realized, dec("8.116"));
    assert_eq!(restored.markets["c-adapt"].yes_shares, dec("60"));
}

#[test]
fn buy_second_leg_is_chosen_when_the_ask_beats_a_small_bid() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 3 * 86_400);
    let market = snap(
        now,
        book("0.52", "200", "0.58", "200"),
        book("0.40", "200", "0.44", "200"),
    );
    let report = tick(&mut state, &cfg, now, &market);
    dump("buy-decision", &state);
    eprintln!("TRACE buy-notes {:?}", report.notes);
    assert_eq!(
        decision(&state).as_deref(),
        Some("buy_second_leg"),
        "notes {:?}",
        report.notes
    );
    let buys = live_orders(&state, OrderSide::Buy);
    assert_eq!(buys.len(), 1, "buy decision must persist one order");
    assert!(buys[0].post_only && buys[0].leg == Leg::No && buys[0].limit < dec("0.44"));
    let buy_limit = buys[0].limit;
    assert!(live_orders(&state, OrderSide::Sell).is_empty());
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_eq!(state.markets["c-adapt"].no_shares, Decimal::ZERO);
    assert_identity(&state);
    let mut state = reload(&state);
    assert_eq!(decision(&state).as_deref(), Some("buy_second_leg"));
    let before = live_orders(&state, OrderSide::Buy).len();
    tick(
        &mut state,
        &cfg,
        now + 5,
        &snap(
            now + 5,
            book("0.52", "200", "0.58", "200"),
            book("0.40", "200", "0.44", "200"),
        ),
    );
    assert_eq!(live_orders(&state, OrderSide::Buy).len(), before);
    assert_identity(&state);
    let mut filling = snap(
        now + 10,
        book("0.52", "200", "0.58", "200"),
        book("0.40", "200", "0.44", "200"),
    );
    filling.trades.push(Print {
        id: "print-second-leg".into(),
        leg: Leg::No,
        price: buy_limit - dec("0.01"),
        size: dec("40"),
        ts: now + 10,
        aggressor: Aggressor::Sell,
    });
    let filled = tick(&mut state, &cfg, now + 10, &filling);
    dump("buy-partial", &state);
    assert_eq!(filled.new_fills.len(), 1, "{:?}", filled.notes);
    assert_eq!(filled.new_fills[0].shares, dec("40"));
    assert_eq!(filled.new_fills[0].price, buy_limit);
    assert_eq!(
        filled.new_fills[0].print_price,
        Some(buy_limit - dec("0.01"))
    );
    // The print completes 40 pairs. step merges them in the same tick.
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(state.markets["c-adapt"].no_shares, Decimal::ZERO);
    // Booked at the limit: 40 x 0.01 less merge profit than the old print-price fill.
    assert_eq!(state.capital.realized, dec("4.00"));
    assert_eq!(state.capital.invested, dec("30"));
    assert_eq!(state.capital.available, dec("9950"));
    // Reserve released at the limit: what remains equals remaining shares x limit.
    assert_eq!(state.capital.reserved, dec("24.00"));
    assert_eq!(live_orders(&state, OrderSide::Buy).len(), 1);
    assert_identity(&state);
    let restored = reload(&state);
    assert_eq!(restored.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(restored.markets["c-adapt"].no_shares, Decimal::ZERO);
    assert_eq!(restored.capital.reserved, state.capital.reserved);
    assert_eq!(restored.capital.invested, state.capital.invested);
    let mut restored = restored;
    tick(
        &mut restored,
        &cfg,
        now + 20,
        &snap(
            now + 20,
            book("0.52", "200", "0.58", "200"),
            book("0.40", "200", "0.44", "200"),
        ),
    );
    assert_eq!(live_orders(&restored, OrderSide::Buy).len(), 1);
    assert_identity(&restored);
}

#[test]
fn hold_when_neither_the_bid_nor_the_ask_clears_the_conservative_rule() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let age = 20 * 86_400;
    let mut state = unpaired(now, age);
    let market = snap(
        now,
        book("0.55", "200", "0.61", "200"),
        book("0.64", "200", "0.70", "200"),
    );
    let orders_before = state.orders.len();
    let report = tick(&mut state, &cfg, now, &market);
    dump("hold-decision", &state);
    eprintln!("TRACE hold-notes {:?}", report.notes);
    assert_eq!(
        decision(&state).as_deref(),
        Some("hold"),
        "{:?}",
        report.notes
    );
    let reason = state.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .rejection_reason
        .clone();
    assert!(reason.contains("not a reason to trade"), "{reason}");
    assert!(reason.contains("sell rejected"), "{reason}");
    assert!(reason.contains("buy_second_leg rejected"), "{reason}");
    let residual = state.markets["c-adapt"].last_residual.as_ref().unwrap();
    assert_eq!(residual.estimated_pair_cost, Some(dec("1.20")));
    assert_eq!(residual.expected_pair_profit, Some(dec("-20")));
    assert_eq!(state.capital.available, dec("9950"));
    assert_eq!(state.capital.reserved, Decimal::ZERO);
    assert_eq!(state.capital.invested, dec("50"));
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_eq!(
        state.markets["c-adapt"].phase,
        InventoryPhase::SecondLegCompletion
    );
    assert_identity(&state);
    let before_json = serde_json::to_value(&state).unwrap();
    let mut state = reload(&state);
    assert_eq!(serde_json::to_value(&state).unwrap(), before_json);
    tick(
        &mut state,
        &cfg,
        now + 30,
        &snap(
            now + 30,
            book("0.55", "200", "0.61", "200"),
            book("0.64", "200", "0.70", "200"),
        ),
    );
    dump("hold-second", &state);
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    assert_eq!(
        live_orders(&state, OrderSide::Buy).len(),
        state
            .orders
            .iter()
            .filter(|o| o.side == OrderSide::Buy)
            .count()
    );
    assert_identity(&state);
    assert_eq!(
        state.orders.len(),
        orders_before,
        "HOLD must not place an order; observed {}",
        state
            .orders
            .iter()
            .map(|o| format!(
                "{:?} {:?} {} x {} reserved {}",
                o.side, o.leg, o.limit, o.original_shares, o.reserved_usd
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

#[test]
fn the_higher_per_share_result_wins_and_a_tie_keeps_the_pair() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut sell_state = unpaired(now, 86_400);
    tick(
        &mut sell_state,
        &cfg,
        now,
        &snap(
            now,
            book("0.70", "200", "0.76", "200"),
            book("0.38", "200", "0.44", "200"),
        ),
    );
    dump("compare-sell", &sell_state);
    assert_eq!(decision(&sell_state).as_deref(), Some("sell"));
    assert_eq!(live_orders(&sell_state, OrderSide::Sell).len(), 1);
    assert!(live_orders(&sell_state, OrderSide::Buy).is_empty());

    let mut buy_state = unpaired(now, 86_400);
    let buy_book = snap(
        now,
        book("0.56", "200", "0.62", "200"),
        book("0.34", "300", "0.40", "300"),
    );
    tick(&mut buy_state, &cfg, now, &buy_book);
    dump("compare-buy", &buy_state);
    assert_eq!(decision(&buy_state).as_deref(), Some("buy_second_leg"));
    assert!(live_orders(&buy_state, OrderSide::Sell).is_empty());

    let mut tie = unpaired(now, 86_400);
    tick(
        &mut tie,
        &cfg,
        now,
        &snap(
            now,
            book("0.58", "200", "0.64", "200"),
            book("0.36", "300", "0.42", "300"),
        ),
    );
    dump("compare-tie", &tie);
    assert_eq!(decision(&tie).as_deref(), Some("buy_second_leg"));
    assert!(live_orders(&tie, OrderSide::Sell).is_empty());
    assert_identity(&tie);
    let tie = reload(&tie);
    assert_eq!(decision(&tie).as_deref(), Some("buy_second_leg"));
}

#[test]
fn an_empty_bid_holds_and_a_stale_book_halts_before_the_adaptive_decision() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut empty = unpaired(now, 86_400);
    let market = snap(
        now,
        book_ask_only("0.60", "50"),
        book("0.64", "200", "0.70", "200"),
    );
    let report = tick(&mut empty, &cfg, now, &market);
    dump("empty-decision", &empty);
    eprintln!(
        "TRACE empty-notes {:?} regime {:?}",
        report.notes, report.regime
    );
    assert_eq!(report.regime, Regime::Quiet);
    assert_eq!(
        decision(&empty).as_deref(),
        Some("hold"),
        "{:?}",
        report.notes
    );
    assert_eq!(empty.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&empty);
    let before_json = serde_json::to_value(&empty).unwrap();
    let mut empty = reload(&empty);
    assert_eq!(serde_json::to_value(&empty).unwrap(), before_json);
    tick(
        &mut empty,
        &cfg,
        now + 5,
        &snap(
            now + 5,
            book_ask_only("0.60", "50"),
            book("0.64", "200", "0.70", "200"),
        ),
    );
    dump("empty-second", &empty);
    assert_eq!(decision(&empty).as_deref(), Some("hold"));
    assert_identity(&empty);
    assert!(
        empty.orders.is_empty(),
        "empty bid HOLD must not place an order; observed {}",
        empty
            .orders
            .iter()
            .map(|o| format!(
                "{:?} {:?} {} x {}",
                o.side, o.leg, o.limit, o.original_shares
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

#[test]
fn a_stale_book_records_hold_and_does_not_trade() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut stale = unpaired(now, 86_400);
    let mut stale_book = snap_at(
        now,
        book("0.70", "200", "0.76", "200"),
        book("0.34", "300", "0.40", "300"),
        vec![],
        now - 60,
    );
    stale_book.trades.push(Print {
        id: "stale-print".into(),
        leg: Leg::Yes,
        price: dec("0.80"),
        size: dec("40"),
        ts: now,
        aggressor: Aggressor::Buy,
    });
    let stale_report = tick(&mut stale, &cfg, now, &stale_book);
    dump("stale-decision", &stale);
    assert_eq!(stale_report.regime, Regime::Halted);
    assert!(stale_report.new_fills.is_empty());
    assert_eq!(decision(&stale).as_deref(), Some("hold"));
    let reason = &stale.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .rejection_reason;
    assert!(reason.contains("stale"), "{reason}");
    assert!(stale.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .estimated_pair_cost
        .is_none());
    assert!(stale.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .expected_pair_profit
        .is_none());
    assert!(stale.orders.is_empty());
    assert_eq!(stale.markets["c-adapt"].yes_shares, dec("100"));
    assert_eq!(stale.capital.available, dec("9950"));
    assert_eq!(stale.capital.invested, dec("50"));
    assert_eq!(stale.capital.realized, Decimal::ZERO);
    assert_identity(&stale);
    let stale = reload(&stale);
    assert_eq!(decision(&stale).as_deref(), Some("hold"));
    assert!(stale.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .rejection_reason
        .contains("stale"));
    assert_eq!(stale.markets["c-adapt"].yes_shares, dec("100"));
    assert!(stale.orders.is_empty());
}

#[test]
fn an_invalid_book_records_hold_and_does_not_trade() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    let mut market = rich_yes(now);
    market.data_ok = false;
    market.trades.push(Print {
        id: "bad-print".into(),
        leg: Leg::Yes,
        price: dec("0.80"),
        size: dec("40"),
        ts: now,
        aggressor: Aggressor::Buy,
    });
    let report = tick(&mut state, &cfg, now, &market);
    assert_eq!(report.regime, Regime::Halted);
    assert!(report.new_fills.is_empty());
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    let reason = &state.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .rejection_reason;
    assert!(reason.contains("unavailable"), "{reason}");
    assert!(state.orders.is_empty());
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_eq!(state.capital.available, dec("9950"));
    assert_eq!(state.capital.invested, dec("50"));
    assert_identity(&state);
    let state = reload(&state);
    assert!(state.markets["c-adapt"]
        .last_residual
        .as_ref()
        .unwrap()
        .rejection_reason
        .contains("unavailable"));
}

#[test]
fn a_second_step_and_a_reload_do_not_add_another_live_sell() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
    let mut state = reload(&state);
    tick(&mut state, &cfg, now + 8, &rich_yes(now + 8));
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
    let ids: Vec<_> = state.orders.iter().map(|o| o.id.clone()).collect();
    let mut state = reload(&state);
    tick(&mut state, &cfg, now + 16, &rich_yes(now + 16));
    let ids_after: Vec<_> = live_orders(&state, OrderSide::Sell)
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(ids_after.len(), 1);
    assert!(ids.contains(&ids_after[0]));
    assert_identity(&state);
}

#[test]
fn residual_review_replaces_the_adaptive_path_at_the_thirty_day_window() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut before = unpaired(now, cfg.second_leg_window_secs - 1);
    let calm = snap(
        now,
        book("0.40", "200", "0.46", "200"),
        book("0.50", "200", "0.56", "200"),
    );
    tick(&mut before, &cfg, now, &calm);
    assert_eq!(
        before.markets["c-adapt"].phase,
        InventoryPhase::SecondLegCompletion
    );
    assert_eq!(decision(&before).as_deref(), Some("hold"));

    let mut state = unpaired(now, cfg.second_leg_window_secs);
    state.orders.push(super::engine::RestingOrder {
        id: "buy-no".into(),
        condition_id: "c-adapt".into(),
        leg: Leg::No,
        side: OrderSide::Buy,
        limit: dec("0.40"),
        original_shares: dec("10"),
        status: OrderStatus::Open,
        placed_ts: now - 100,
        reserved_usd: dec("4"),
        post_only: true,
        ..Default::default()
    });
    state.capital.reserved = dec("4");
    state.capital.available = dec("9946");
    let shares_before = state.markets["c-adapt"].yes_shares;
    let report = tick(&mut state, &cfg, now, &calm);
    dump("review-decision", &state);
    eprintln!("TRACE review-notes {:?}", report.notes);
    assert_eq!(
        state.markets["c-adapt"].phase,
        InventoryPhase::ResidualReview
    );
    assert!(
        decision(&state).is_none(),
        "adaptive decision must not be written from ResidualReview"
    );
    assert_eq!(state.markets["c-adapt"].yes_shares, shares_before);
    assert_eq!(
        state
            .orders
            .iter()
            .find(|o| o.id == "buy-no")
            .unwrap()
            .status,
        OrderStatus::CancelPending
    );
    assert!(
        report.notes.iter().any(|n| n.contains("residual review"))
            || state.orders.iter().any(|o| o.side == OrderSide::Sell),
        "residual review documents its own exit policy: {:?}",
        report.notes
    );
    assert_identity(&state);
    let state = reload(&state);
    assert_eq!(
        state.markets["c-adapt"].phase,
        InventoryPhase::ResidualReview
    );
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert!(decision(&state).is_none());
    let mut state = state;
    let released = tick(&mut state, &cfg, now + cfg.cancel_delay_secs, &calm);
    dump("review-released", &state);
    eprintln!("TRACE review-released-notes {:?}", released.notes);
    assert_eq!(
        state
            .orders
            .iter()
            .find(|o| o.id == "buy-no")
            .unwrap()
            .status,
        OrderStatus::Cancelled
    );
    assert_eq!(state.capital.reserved, Decimal::ZERO);
    assert_eq!(state.capital.available, dec("9950"));
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert!(decision(&state).is_none());
    assert_identity(&state);

    let mut aged = unpaired(now, 40 * 86_400);
    tick(&mut aged, &cfg, now, &calm);
    dump("review-40d", &aged);
    assert_eq!(
        aged.markets["c-adapt"].phase,
        InventoryPhase::ResidualReview
    );
    assert!(decision(&aged).is_none());
    assert!(aged.orders.is_empty());
    assert_eq!(aged.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&aged);

    let mut room = unpaired(now, 40 * 86_400);
    tick(
        &mut room,
        &cfg,
        now,
        &snap(
            now,
            book("0.55", "200", "0.61", "200"),
            book("0.64", "200", "0.70", "200"),
        ),
    );
    dump("review-40d-ask", &room);
    assert_eq!(
        room.markets["c-adapt"].phase,
        InventoryPhase::ResidualReview
    );
    assert!(decision(&room).is_none());
    let sells = live_orders(&room, OrderSide::Sell);
    assert_eq!(sells.len(), 1);
    assert!(sells[0].post_only);
    assert_eq!(sells[0].limit, dec("0.56"));
    assert_eq!(room.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&room);
}

#[test]
fn a_deep_loss_near_resolution_holds_and_places_no_ask() {
    // Bid 0.20 on a $0.50 cost basis (-60%) two days before resolution. Under the removed
    // percentage rule this sold; now the profit rule alone decides, and a loss is not a sale.
    let cfg = cfg();
    let now = 1_700_000_000;
    for life in [2 * 86_400, 3_600, 10 * 86_400] {
        let mut loss = unpaired(now, 86_400);
        let mut deep = snap(
            now,
            book("0.20", "400", "0.26", "400"),
            book("0.84", "100", "0.90", "100"),
        );
        deep.end_ts = now + life;
        let report = tick(&mut loss, &cfg, now, &deep);
        assert_ne!(
            decision(&loss).as_deref(),
            Some("sell"),
            "{:?}",
            report.notes
        );
        assert!(live_orders(&loss, OrderSide::Sell).is_empty());
        assert!(report.cancelled.is_empty());
        assert_eq!(loss.markets["c-adapt"].yes_shares, dec("100"));
        assert_eq!(loss.capital.realized, Decimal::ZERO);
        assert_identity(&loss);
    }

    let mut modest = unpaired(now, 86_400);
    let mut modest_book = snap(
        now,
        book("0.30", "400", "0.36", "400"),
        book("0.84", "100", "0.90", "100"),
    );
    modest_book.end_ts = now + 10 * 86_400;
    tick(&mut modest, &cfg, now, &modest_book);
    dump("modest-loss", &modest);
    assert_eq!(decision(&modest).as_deref(), Some("hold"));
    assert!(live_orders(&modest, OrderSide::Sell).is_empty());
    assert!(live_orders(&modest, OrderSide::Buy).is_empty());
    assert_eq!(modest.capital.reserved, Decimal::ZERO);
    assert_eq!(modest.capital.available, dec("9950"));
    assert_eq!(modest.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&modest);
}

#[test]
fn hold_keeps_an_existing_resting_bid_and_does_not_add_another() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 20 * 86_400);
    state.orders.push(super::engine::RestingOrder {
        id: "bid-kept".into(),
        condition_id: "c-adapt".into(),
        leg: Leg::No,
        side: OrderSide::Buy,
        limit: dec("0.40"),
        original_shares: dec("10"),
        reserved_usd: dec("4"),
        status: OrderStatus::Open,
        placed_ts: now - 50,
        post_only: true,
        ..Default::default()
    });
    state.capital.reserved = dec("4");
    state.capital.available = dec("9946");
    let market = snap(
        now,
        book("0.55", "200", "0.61", "200"),
        book("0.64", "200", "0.70", "200"),
    );
    tick(&mut state, &cfg, now, &market);
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    assert_eq!(live_orders(&state, OrderSide::Buy).len(), 1);
    assert_eq!(live_orders(&state, OrderSide::Buy)[0].id, "bid-kept");
    assert!(live_orders(&state, OrderSide::Sell).is_empty());
    assert_eq!(state.capital.reserved, dec("4"));
    assert_eq!(state.capital.available, dec("9946"));
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&state);
    let mut state = reload(&state);
    tick(
        &mut state,
        &cfg,
        now + 20,
        &snap(
            now + 20,
            book("0.55", "200", "0.61", "200"),
            book("0.64", "200", "0.70", "200"),
        ),
    );
    assert_eq!(live_orders(&state, OrderSide::Buy).len(), 1);
    assert_eq!(live_orders(&state, OrderSide::Buy)[0].id, "bid-kept");
    assert_identity(&state);
}

fn calm(now: i64) -> MarketSnap {
    snap(
        now,
        book("0.55", "200", "0.61", "200"),
        book("0.64", "200", "0.70", "200"),
    )
}

fn committed_yes(state: &EngineState) -> Decimal {
    super::inventory_lifecycle::shares_committed_to_sells(state, "c-adapt", Leg::Yes)
}

fn sells_by_status(state: &EngineState, status: OrderStatus) -> usize {
    state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell && o.status == status)
        .count()
}

#[test]
fn hold_after_a_partial_sell_withdraws_the_rest_of_the_ask_and_opens_no_bid() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    let mut filling = rich_yes(now + 10);
    filling.trades.push(Print {
        id: "print-then-hold".into(),
        leg: Leg::Yes,
        price: dec("0.72"),
        size: dec("40"),
        ts: now + 10,
        aggressor: Aggressor::Buy,
    });
    tick(&mut state, &cfg, now + 10, &filling);
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(committed_yes(&state), dec("60"));
    let held = tick(&mut state, &cfg, now + 30, &calm(now + 30));
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    assert!(live_orders(&state, OrderSide::Buy).is_empty());
    assert_eq!(held.cancelled.len(), 1, "{:?}", held.notes);
    assert_eq!(sells_by_status(&state, OrderStatus::CancelPending), 1);
    let pending = state
        .orders
        .iter()
        .find(|o| o.side == OrderSide::Sell)
        .unwrap();
    assert_eq!(pending.filled_shares, dec("40"));
    assert!(pending
        .cancellation_reason
        .as_deref()
        .unwrap_or("")
        .contains("adaptive decision changed to hold"));
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(state.capital.realized, dec("8.4"));
    assert_identity(&state);
    let mut state = reload(&state);
    let later = tick(&mut state, &cfg, now + 40, &calm(now + 40));
    assert!(
        later.cancelled.is_empty(),
        "no second cancel: {:?}",
        later.cancelled
    );
    assert!(live_orders(&state, OrderSide::Sell).is_empty());
    assert_eq!(sells_by_status(&state, OrderStatus::Cancelled), 1);
    assert_eq!(committed_yes(&state), Decimal::ZERO);
    assert!(live_orders(&state, OrderSide::Buy).is_empty());
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("60"));
    assert_eq!(state.capital.realized, dec("8.4"));
    assert_eq!(state.capital.reserved, Decimal::ZERO);
    assert_identity(&state);
}

#[test]
fn sell_to_hold_cancels_the_exit_ask_once_and_frees_its_shares() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    assert_eq!(decision(&state).as_deref(), Some("sell"));
    let ask_id = live_orders(&state, OrderSide::Sell)[0].id.clone();
    assert_eq!(committed_yes(&state), dec("100"));
    let capital_before = state.capital.clone();

    let first = tick(&mut state, &cfg, now + 10, &calm(now + 10));
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    assert_eq!(first.cancelled, vec![ask_id.clone()]);
    // Inside the cancel delay a second HOLD sends nothing new.
    let second = tick(&mut state, &cfg, now + 11, &calm(now + 11));
    assert!(second.cancelled.is_empty(), "{:?}", second.cancelled);
    assert_eq!(sells_by_status(&state, OrderStatus::CancelPending), 1);

    let settled = tick(&mut state, &cfg, now + 20, &calm(now + 20));
    assert!(settled.cancelled.is_empty());
    assert!(settled
        .order_events
        .iter()
        .any(|e| e.order_id == ask_id && e.kind == "cancelled"));
    assert!(live_orders(&state, OrderSide::Sell).is_empty());
    assert_eq!(committed_yes(&state), Decimal::ZERO);
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_eq!(state.capital.reserved, capital_before.reserved);
    assert_eq!(state.capital.available, capital_before.available);
    assert_eq!(state.capital.realized, Decimal::ZERO);
    assert!(state.cancel_meta.get(&ask_id).is_some());
    assert_identity(&state);
}

#[test]
fn hold_to_sell_places_one_fresh_ask_only_after_the_old_one_is_gone() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    let old = live_orders(&state, OrderSide::Sell)[0].id.clone();
    tick(&mut state, &cfg, now + 10, &calm(now + 10));
    // SELL returns before the cancel is effective: the pending ask still claims the shares,
    // so no second ask is stacked on top of it.
    let back = tick(&mut state, &cfg, now + 11, &rich_yes(now + 11));
    assert_eq!(decision(&state).as_deref(), Some("sell"));
    assert!(back.placed.is_empty(), "{:?}", back.placed);
    assert!(back.cancelled.is_empty());
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
    assert!(committed_yes(&state) <= dec("100"));
    // Once the old cancel is effective the SELL decision places exactly one new ask.
    let fresh = tick(&mut state, &cfg, now + 20, &rich_yes(now + 20));
    assert_eq!(fresh.placed.len(), 1, "{:?}", fresh.notes);
    let sells = live_orders(&state, OrderSide::Sell);
    assert_eq!(sells.len(), 1);
    assert_ne!(sells[0].id, old);
    assert_eq!(sells[0].status, OrderStatus::Open);
    assert_eq!(committed_yes(&state), dec("100"));
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&state);
}

#[test]
fn a_print_inside_the_cancel_delay_still_fills_and_the_cancel_closes_the_rest() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    tick(&mut state, &cfg, now, &rich_yes(now));
    tick(&mut state, &cfg, now + 10, &calm(now + 10));
    assert_eq!(sells_by_status(&state, OrderStatus::CancelPending), 1);
    // The cancel is not effective until now + 12: a buyer lifting the ask at now + 11 trades,
    // as it would against a venue cancel still in flight.
    let mut racing = calm(now + 11);
    racing.trades.push(Print {
        id: "race".into(),
        leg: Leg::Yes,
        price: dec("0.72"),
        size: dec("30"),
        ts: now + 11,
        aggressor: Aggressor::Buy,
    });
    let raced = tick(&mut state, &cfg, now + 11, &racing);
    assert_eq!(raced.new_fills.len(), 1, "{:?}", raced.notes);
    assert!(raced.cancelled.is_empty());
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("70"));
    assert_eq!(committed_yes(&state), dec("70"));
    tick(&mut state, &cfg, now + 20, &calm(now + 20));
    let ask = state
        .orders
        .iter()
        .find(|o| o.side == OrderSide::Sell)
        .unwrap();
    assert_eq!(ask.status, OrderStatus::Cancelled);
    assert_eq!(ask.filled_shares, dec("30"));
    assert_eq!(committed_yes(&state), Decimal::ZERO);
    assert_eq!(state.markets["c-adapt"].yes_shares, dec("70"));
    assert_eq!(state.capital.realized, dec("6.3"));
    assert_identity(&state);
}

#[test]
fn a_hold_step_that_is_not_saved_is_retried_with_a_single_cancel() {
    // A paper cancel cannot be refused by a venue; the failure it can meet is a step whose
    // save fails. The store then keeps the pre-step state, and the next step must issue the
    // cancel exactly once from there — and nothing more once that step is saved.
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut saved = unpaired(now, 86_400);
    tick(&mut saved, &cfg, now, &rich_yes(now));
    let mut lost = reload(&saved);
    let lost_report = tick(&mut lost, &cfg, now + 10, &calm(now + 10));
    assert_eq!(lost_report.cancelled.len(), 1);
    drop(lost);

    let mut retry = reload(&saved);
    let retried = tick(&mut retry, &cfg, now + 11, &calm(now + 11));
    assert_eq!(retried.cancelled.len(), 1);
    assert_eq!(sells_by_status(&retry, OrderStatus::CancelPending), 1);
    let mut after = reload(&retry);
    let again = tick(&mut after, &cfg, now + 12, &calm(now + 12));
    assert!(again.cancelled.is_empty(), "{:?}", again.cancelled);
    let settled = tick(&mut after, &cfg, now + 20, &calm(now + 20));
    assert!(settled.cancelled.is_empty(), "{:?}", settled.cancelled);
    assert!(live_orders(&after, OrderSide::Sell).is_empty());
    assert_eq!(sells_by_status(&after, OrderStatus::Cancelled), 1);
    assert_eq!(after.markets["c-adapt"].yes_shares, dec("100"));
    assert_identity(&after);
}

#[test]
fn a_residual_review_ask_is_not_withdrawn_by_the_adaptive_hold() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    state.orders.push(super::engine::RestingOrder {
        id: "sell-review".into(),
        condition_id: "c-adapt".into(),
        leg: Leg::Yes,
        side: OrderSide::Sell,
        limit: dec("0.66"),
        original_shares: dec("10"),
        status: OrderStatus::Open,
        placed_ts: now - 5,
        leg_role: super::engine::OrderLegRole::ResidualExit,
        post_only: true,
        ..Default::default()
    });
    let report = tick(&mut state, &cfg, now, &calm(now));
    assert_eq!(decision(&state).as_deref(), Some("hold"));
    assert!(report.cancelled.is_empty());
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
}

#[test]
fn decision_vwap_and_the_resting_limit_are_different_prices() {
    let cfg = cfg();
    let now = 1_700_000_000;
    let mut state = unpaired(now, 86_400);
    let mut yes = book("0.70", "40", "0.76", "200");
    yes.bids.push(super::engine::Level {
        price: dec("0.60"),
        size: dec("80"),
    });
    let market = snap(now, yes, book("0.34", "300", "0.40", "300"));
    tick(&mut state, &cfg, now, &market);
    let ev = state.markets["c-adapt"].last_residual.as_ref().unwrap();
    assert_eq!(
        decision(&state).as_deref(),
        Some("sell"),
        "{}",
        ev.rejection_reason
    );
    assert_eq!(ev.estimated_unwind_pnl, Some(dec("14")));
    assert_eq!(live_orders(&state, OrderSide::Sell).len(), 1);
    assert_eq!(live_orders(&state, OrderSide::Sell)[0].limit, dec("0.71"));
    let mut filling = market.clone();
    filling.book_ts = now + 10;
    filling.end_ts = now + 10 + 60 * 86_400;
    filling.trades.push(Print {
        id: "vwap-partial".into(),
        leg: Leg::Yes,
        price: dec("0.72"),
        size: dec("40"),
        ts: now + 10,
        aggressor: Aggressor::Buy,
    });
    let filled = tick(&mut state, &cfg, now + 10, &filling);
    assert_eq!(filled.new_fills.len(), 1);
    // The resting 0.71 ask trades at its own limit; the 0.72 print is recorded beside it.
    assert_eq!(filled.new_fills[0].price, dec("0.71"));
    assert_eq!(filled.new_fills[0].print_price, Some(dec("0.72")));
    assert_eq!(state.capital.realized, dec("8.4"));
    assert_ne!(state.capital.realized, dec("8"));
    assert_identity(&state);

    let mut tight = unpaired(now, 86_400);
    tick(
        &mut tight,
        &cfg,
        now,
        &snap(
            now,
            book("0.70", "200", "0.71", "200"),
            book("0.34", "300", "0.40", "300"),
        ),
    );
    assert_eq!(decision(&tight).as_deref(), Some("sell"));
    assert_eq!(live_orders(&tight, OrderSide::Sell)[0].limit, dec("0.71"));
}
