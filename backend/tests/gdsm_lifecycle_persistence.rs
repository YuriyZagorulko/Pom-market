//! Engine JSON round-trip for inventory phases and order sides (simulated restart).

use pommarket::gdsm::{
    normalize_engine_after_load, EngineState, Inventory, InventoryPhase, Leg, OrderSide,
    OrderStatus, Persisted, RestingOrder,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn round_trip_engine(mut state: EngineState) -> EngineState {
    let raw = serde_json::to_value(&state).expect("serialize engine");
    state = serde_json::from_value(raw).expect("deserialize engine");
    normalize_engine_after_load(&mut state);
    state
}

fn round_trip_persisted(persisted: Persisted) -> Persisted {
    let raw = serde_json::to_value(&persisted).expect("serialize persisted");
    let mut out: Persisted = serde_json::from_value(raw).expect("deserialize persisted");
    normalize_engine_after_load(&mut out.engine);
    out
}

fn sample_inventory(phase: InventoryPhase) -> Inventory {
    let mut inv = match phase {
        InventoryPhase::Normal => {
            let mut i = Inventory::new("c1", "eg", "t");
            i.yes_shares = dec("10");
            i.no_shares = dec("10");
            i.yes_cost = dec("4");
            i.no_cost = dec("5");
            i
        }
        InventoryPhase::SecondLegCompletion => {
            let mut i = Inventory::new("c1", "eg", "t");
            i.no_shares = dec("40");
            i.no_cost = dec("16");
            i.unpaired_since = Some(1_000);
            i
        }
        InventoryPhase::PairedMergeEligible => {
            let mut i = Inventory::new("c1", "eg", "t");
            i.yes_shares = dec("30");
            i.no_shares = dec("30");
            i.yes_cost = dec("12");
            i.no_cost = dec("15");
            i.unpaired_since = Some(500);
            i
        }
        InventoryPhase::ManualResidual
        | InventoryPhase::UnwindRequired
        | InventoryPhase::ResidualWaiting
        | InventoryPhase::ResidualReview
        | InventoryPhase::ResidualClosed
        | InventoryPhase::FirstLegPending
        | InventoryPhase::SecondLegPending
        | InventoryPhase::MergePending
        | InventoryPhase::Merged => {
            let mut i = Inventory::new("c1", "eg", "t");
            i.no_shares = dec("25");
            i.no_cost = dec("10");
            i.unpaired_since = Some(100);
            i.phase = phase;
            i
        }
        InventoryPhase::UnwindInProgress => {
            let mut i = Inventory::new("c1", "eg", "t");
            i.no_shares = dec("25");
            i.no_cost = dec("10");
            i.unpaired_since = Some(100);
            i.phase = InventoryPhase::UnwindInProgress;
            i
        }
        InventoryPhase::Flat => Inventory::new("c1", "eg", "t"),
    };
    inv.phase = phase;
    inv
}

#[test]
fn inventory_phase_round_trips_through_engine_json() {
    for phase in [
        InventoryPhase::Normal,
        InventoryPhase::SecondLegCompletion,
        InventoryPhase::PairedMergeEligible,
        InventoryPhase::ManualResidual,
        InventoryPhase::UnwindRequired,
        InventoryPhase::UnwindInProgress,
        InventoryPhase::Flat,
    ] {
        let inv = sample_inventory(phase);
        let realized = inv.realized;
        let yes = inv.yes_shares;
        let no = inv.no_shares;
        let mut state = EngineState::new(dec("10000"));
        state.markets.insert("c1".into(), inv);
        state.capital.invested = yes * dec("0.4") + no * dec("0.4");
        state.capital.available = dec("10000") - state.capital.invested;
        state.capital.realized = realized;
        let restored = round_trip_engine(state);
        let got = restored.markets.get("c1").expect("market");
        assert_eq!(got.phase, phase, "phase mismatch for {phase:?}");
        assert_eq!(got.yes_shares, yes);
        assert_eq!(got.no_shares, no);
        assert_eq!(got.realized, realized);
        assert!(restored.capital.identity_ok());
    }
}

#[test]
fn order_side_buy_and_sell_round_trip() {
    let mut state = EngineState::new(dec("10000"));
    state.orders.push(RestingOrder {
        id: "buy-1".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: dec("0.40"),
        original_shares: dec("10"),
        filled_shares: Decimal::ZERO,
        reserved_usd: dec("4"),
        status: OrderStatus::Open,
        placed_ts: 1,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                       ..Default::default()
                                   });
    state.orders.push(RestingOrder {
        id: "sell-1".into(),
        condition_id: "c1".into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.55"),
        original_shares: dec("25"),
        filled_shares: dec("5"),
        reserved_usd: Decimal::ZERO,
        status: OrderStatus::Partial,
        placed_ts: 2,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                       ..Default::default()
                                   });
    state.capital.reserved = dec("4");
    state.capital.available = dec("9996");
    let restored = round_trip_engine(state);
    assert_eq!(restored.orders.len(), 2);
    let buy = restored.orders.iter().find(|o| o.id == "buy-1").unwrap();
    let sell = restored.orders.iter().find(|o| o.id == "sell-1").unwrap();
    assert_eq!(buy.side, OrderSide::Buy);
    assert_eq!(sell.side, OrderSide::Sell);
    assert_eq!(sell.filled_shares, dec("5"));
    assert!(restored.capital.identity_ok());
}

#[test]
fn legacy_engine_json_defaults_phase_and_side() {
    let mut state = EngineState::new(dec("10000"));
    state.markets.insert(
        "c1".into(),
        sample_inventory(InventoryPhase::SecondLegCompletion),
    );
    state.orders.push(RestingOrder {
        id: "ord-1".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: dec("0.58"),
        original_shares: dec("30"),
        filled_shares: Decimal::ZERO,
        reserved_usd: dec("4"),
        status: OrderStatus::Open,
        placed_ts: 100,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                       ..Default::default()
                                   });
    state.capital.reserved = dec("4");
    state.capital.available = dec("9980");
    state.capital.invested = dec("16");
    let mut value = serde_json::to_value(&state).expect("serialize");
    value["markets"]["c1"]
        .as_object_mut()
        .unwrap()
        .remove("phase");
    value["orders"][0].as_object_mut().unwrap().remove("side");
    let mut restored: EngineState = serde_json::from_value(value).expect("legacy parse");
    normalize_engine_after_load(&mut restored);
    assert_eq!(restored.markets["c1"].phase, InventoryPhase::Normal);
    assert_eq!(restored.orders[0].side, OrderSide::Buy);
    assert!(restored.capital.identity_ok());
}

#[test]
fn persisted_wrapper_round_trip_matches_store_path() {
    let mut persisted = Persisted {
        engine: EngineState::new(dec("10000")),
        universe: vec![],
    };
    persisted.engine.markets.insert(
        "c1".into(),
        sample_inventory(InventoryPhase::UnwindInProgress),
    );
    persisted.engine.orders.push(RestingOrder {
        id: "sell-x".into(),
        condition_id: "c1".into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.44"),
        original_shares: dec("25"),
        filled_shares: Decimal::ZERO,
        reserved_usd: Decimal::ZERO,
        status: OrderStatus::Open,
        placed_ts: 50,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                                  ..Default::default()
                                              });
    let restored = round_trip_persisted(persisted);
    assert_eq!(
        restored.engine.markets["c1"].phase,
        InventoryPhase::UnwindInProgress
    );
    assert_eq!(restored.engine.orders.len(), 1);
    assert_eq!(restored.engine.orders[0].side, OrderSide::Sell);
}

#[test]
fn restart_preserves_resting_sell_without_duplicating_on_next_step() {
    use pommarket::gdsm::fixtures::rich_snap;
    use pommarket::gdsm::{step, QuoteMode, SimMode, StepInput};

    let mut cfg = pommarket::gdsm::paper_10k();
    cfg.unwind_enabled = true;
    cfg.unwind_max_loss_usd = dec("20");
    let mut persisted = Persisted {
        engine: EngineState::new(dec("10000")),
        universe: vec![],
    };
    let cid = "cond-excellent";
    let mut inv = Inventory::new(cid, "iran", "Ceasefire");
    inv.no_shares = dec("25");
    inv.no_cost = dec("10");
    inv.phase = InventoryPhase::UnwindInProgress;
    inv.unpaired_since = Some(1);
    persisted.engine.markets.insert(cid.into(), inv);
    persisted.engine.orders.push(RestingOrder {
        id: "sell-only".into(),
        condition_id: cid.into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.44"),
        original_shares: dec("25"),
        filled_shares: Decimal::ZERO,
        reserved_usd: Decimal::ZERO,
        status: OrderStatus::Open,
        placed_ts: 10,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                                  ..Default::default()
                                              });
    persisted.engine.capital.invested = dec("10");
    persisted.engine.capital.available = dec("9990");
    let mut restored = round_trip_persisted(persisted);
    let now = 9_000_000i64;
    let snap = rich_snap(now);
    for _ in 0..2 {
        let _ = step(
            &mut restored.engine,
            StepInput {
                now,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
    }
    let live_sells = restored
        .engine
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell && o.live())
        .count();
    assert_eq!(live_sells, 1);
}
