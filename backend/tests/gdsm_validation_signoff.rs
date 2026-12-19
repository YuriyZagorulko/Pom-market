//! GDSM lifecycle sign-off: replay metrics and adversarial scenarios.
//! Synthetic tapes only unless `CLOB_CAPTURE_DATA_DIR` is set (never fabricate historical evidence).

use pommarket::gdsm::{
    normalize_engine_after_load, paper_10k, performance_snapshot, step, Book, EngineState,
    GdsmConfig, Inventory, InventoryPhase, Leg, Level, OrderSide, OrderStatus, QuoteMode,
    RestingOrder, SimMode, StepInput,
};
use pommarket::historical_backtest::{
    load_events, run_gdsm, run_gdsm_with_records, write_synthetic_tape, EventFilter,
    ReplayIntegrityMode, RunSpec, StepAuditEnvelope,
};
use rust_decimal::Decimal;
use std::str::FromStr;

const NETANYAHU_CID: &str = "0x1cea3bf2fbcf0d8919909e902c86c7e19db01e868053c991490831f097b54538";

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

#[derive(Debug, Clone)]
struct ReplayMetrics {
    label: String,
    fills: u64,
    merges: u64,
    cancelled: u64,
    orders: u64,
    realized: Decimal,
    unpaired: Decimal,
    max_drawdown: Decimal,
    second_leg_samples: usize,
}

fn metrics(label: &str, out: &pommarket::historical_backtest::RunOutput) -> ReplayMetrics {
    ReplayMetrics {
        label: label.into(),
        fills: out.state.fills.len() as u64,
        merges: out.state.merges.len() as u64,
        cancelled: out.state.stats.cancelled,
        orders: out.state.orders.len() as u64,
        realized: out.state.capital.realized,
        unpaired: out.state.unpaired_total(),
        max_drawdown: out.state.max_drawdown,
        second_leg_samples: out.state.stats.second_leg_secs.len(),
    }
}

fn cfg() -> GdsmConfig {
    paper_10k()
}

fn netanyahu_spec(cfg: GdsmConfig) -> RunSpec {
    RunSpec {
        capital: dec("10000"),
        markets: vec![pommarket::historical_backtest::MarketSpec {
            condition_id: NETANYAHU_CID.into(),
            yes_token: "yes-net".into(),
            no_token: "no-net".into(),
            title: "Netanyahu out by Dec 13".into(),
            event_group: "netanyahu".into(),
            end_ts: 1_765_000_000,
            tags: vec!["geopolitics".into()],
        }],
        quote_mode: QuoteMode::Hybrid,
        sim_mode: SimMode::Conservative,
        config: cfg,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    }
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

fn seed_netanyahu_no(state: &mut EngineState, now: i64) {
    let mut inv = Inventory::new(NETANYAHU_CID, "netanyahu", "Netanyahu Dec 13");
    inv.no_shares = dec("171.83");
    inv.no_cost = dec("64.35");
    inv.unpaired_since = Some(now - 86_400);
    inv.first_fill_ts = Some(now - 86_400);
    inv.last_fill_ts = Some(now - 86_400);
    inv.phase = InventoryPhase::SecondLegCompletion;
    state.markets.insert(NETANYAHU_CID.into(), inv);
    state.capital.invested = dec("64.35");
    state.capital.available = dec("9935.65");
}

#[test]
fn replay_on_the_synthetic_tape_is_deterministic_and_keeps_the_cash_identity() {
    let dir = std::env::temp_dir().join(format!("gdsm-signoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    let events = load_events(&dir, &EventFilter::default()).unwrap();
    let first = run_gdsm(events.clone(), &netanyahu_spec(cfg()), None).unwrap();
    let second = run_gdsm(events, &netanyahu_spec(cfg()), None).unwrap();
    assert!(first.state.capital.identity_ok());
    let (a, b) = (metrics("first", &first), metrics("second", &second));
    eprintln!("SIGNOFF synthetic replay: {a:?}");
    assert_eq!(
        (
            a.fills,
            a.merges,
            a.cancelled,
            a.orders,
            a.realized,
            a.unpaired
        ),
        (
            b.fills,
            b.merges,
            b.cancelled,
            b.orders,
            b.realized,
            b.unpaired
        )
    );
    assert_eq!(a.max_drawdown, b.max_drawdown);
    assert_eq!(a.second_leg_samples, b.second_leg_samples);
}

#[test]
fn netanyahu_one_sided_synthetic_lifecycle() {
    let cfg = cfg();
    let now = 2_000_000i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now);
    let avg_no = state.markets[NETANYAHU_CID].avg(Leg::No);
    let cap = pommarket::gdsm::max_second_leg_price(&cfg, avg_no).unwrap();
    assert!(cap <= dec("0.595") + dec("0.02"));
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
    snap.event_group = "netanyahu".into();
    snap.title = "Netanyahu Dec 13".into();
    snap.no = book("0.36", "500", "0.39", "500");
    snap.yes = book("0.58", "500", "0.65", "500");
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
    let yes_orders: Vec<_> = state
        .orders
        .iter()
        .filter(|o| o.leg == Leg::Yes && o.side == OrderSide::Buy && o.live())
        .collect();
    for o in &yes_orders {
        assert!(o.limit <= cap, "YES bid {} above cap {}", o.limit, cap);
    }
}

#[test]
fn scenario_uneconomic_second_leg_no_buy() {
    let cfg = cfg();
    let now = 100i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now);
    let cap =
        pommarket::gdsm::max_second_leg_price(&cfg, state.markets[NETANYAHU_CID].avg(Leg::No))
            .unwrap();
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
    snap.yes = book("0.58", "100", "0.70", "100");
    snap.no = book("0.36", "100", "0.38", "100");
    let ask = snap.yes.best_ask().unwrap().price;
    assert!(ask > cap);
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
    assert!(state
        .orders
        .iter()
        .all(|o| o.leg != Leg::Yes || !o.live() || o.limit <= cap));
}

#[test]
fn scenario_one_sided_book_still_offers_a_profitable_sale() {
    let cfg = cfg();
    let now = 200_000i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now);
    state.markets.get_mut(NETANYAHU_CID).unwrap().phase = InventoryPhase::UnwindRequired;
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    snap.no = book("0.38", "200", "0.41", "200");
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
    assert!(state
        .orders
        .iter()
        .any(|o| o.side == OrderSide::Sell && o.live()));
}

#[test]
fn scenario_recovery_quotes_second_leg_when_economic() {
    // The second leg is the subject: with a sale allowed the exit engine may prefer SELL.
    let mut cfg = cfg();
    cfg.hybrid_exit.allow_sell = false;
    let now = 300i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now);
    let cap =
        pommarket::gdsm::max_second_leg_price(&cfg, state.markets[NETANYAHU_CID].avg(Leg::No))
            .unwrap();
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
    snap.yes = book("0.54", "500", "0.56", "500");
    assert!(snap.yes.best_ask().unwrap().price <= cap + dec("0.01"));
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
    assert!(state
        .orders
        .iter()
        .any(|o| o.leg == Leg::Yes && o.side == OrderSide::Buy && o.live()));
}

#[test]
fn scenario_an_old_position_is_not_liquidated() {
    let cfg = cfg();
    let now = 200i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, 1);
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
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
        state.markets[NETANYAHU_CID].phase,
        InventoryPhase::SecondLegCompletion
    );
    let avg = state.markets[NETANYAHU_CID].avg(Leg::No);
    assert!(state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell)
        .all(|o| o.limit >= avg));
}

#[test]
fn scenario_partial_second_leg_no_overbuy() {
    let _cfg = cfg();
    let now = 400i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now);
    state.orders.push(RestingOrder {
        id: "yes-partial".into(),
        condition_id: NETANYAHU_CID.into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: dec("0.55"),
        original_shares: dec("80"),
        filled_shares: dec("30"),
        reserved_usd: dec("0"),
        status: OrderStatus::Partial,
        placed_ts: now - 10,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        ..Default::default()
    });
    let need =
        pommarket::gdsm::remaining_second_leg_shares(&state.markets[NETANYAHU_CID], dec("50"));
    assert!(need < dec("171.83"));
    assert!(need > dec("100"));
}

#[test]
fn scenario_correlated_event_group_exposure() {
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, 1);
    let mut other = Inventory::new("c2", "netanyahu", "related");
    other.no_shares = dec("20");
    other.no_cost = dec("8");
    state.markets.insert("c2".into(), other);
    state.orders.push(RestingOrder {
        id: "buy-c2".into(),
        condition_id: "c2".into(),
        leg: Leg::No,
        side: OrderSide::Buy,
        limit: dec("0.40"),
        original_shares: dec("10"),
        filled_shares: dec("0"),
        reserved_usd: dec("4"),
        status: OrderStatus::Open,
        placed_ts: 1,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        ..Default::default()
    });
    let exposure = pommarket::gdsm::event_group_exposure(&state, "netanyahu");
    let target = dec("64.35") + dec("8") + dec("4");
    assert!(
        exposure + dec("0.01") >= target,
        "event group exposure {exposure} should cover unpaired inventory plus reserved buy"
    );
}

#[test]
fn scenario_restart_keeps_one_sell_order() {
    let cfg = cfg();
    let now = 500i64;
    let mut state = EngineState::new(dec("10000"));
    seed_netanyahu_no(&mut state, now - 120);
    state.markets.get_mut(NETANYAHU_CID).unwrap().phase = InventoryPhase::UnwindInProgress;
    state.orders.push(RestingOrder {
        id: "sell-1".into(),
        condition_id: NETANYAHU_CID.into(),
        leg: Leg::No,
        side: OrderSide::Sell,
        limit: dec("0.39"),
        original_shares: dec("171.83"),
        filled_shares: dec("0"),
        reserved_usd: dec("0"),
        status: OrderStatus::Open,
        placed_ts: now - 5,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        ..Default::default()
    });
    let raw = serde_json::to_value(&state).unwrap();
    let mut restored: EngineState = serde_json::from_value(raw).unwrap();
    normalize_engine_after_load(&mut restored);
    let mut snap = pommarket::gdsm::fixtures::rich_snap(now);
    snap.condition_id = NETANYAHU_CID.into();
    snap.yes.bids.clear();
    snap.yes.asks.clear();
    snap.no = book("0.38", "500", "0.41", "500");
    step(
        &mut restored,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[snap],
        },
    );
    let sells: Vec<_> = restored
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell && o.live())
        .collect();
    assert_eq!(sells.len(), 1);
}

#[test]
fn capture_data_inventory_for_signoff() {
    let dir = std::env::var("CLOB_CAPTURE_DATA_DIR").unwrap_or_default();
    let paths = [
        "/var/lib/pommarket-capture",
        "/data/market_capture",
        "/mnt/pommarket-clob/market_capture",
    ];
    if dir.is_empty() {
        eprintln!(
            "BLOCKED: CLOB_CAPTURE_DATA_DIR unset — Netanyahu historical replay unavailable."
        );
        for p in paths {
            eprintln!(
                "  checked mount: {p} exists={}",
                std::path::Path::new(p).is_dir()
            );
        }
        eprintln!("  To connect: export CLOB_CAPTURE_DATA_DIR=/path/to/market_capture (catalog/index.json + segments/)");
        return;
    }
    let root = std::path::Path::new(&dir);
    if !root.is_dir() {
        eprintln!("BLOCKED: CLOB_CAPTURE_DATA_DIR={dir} is not a directory");
        return;
    }
    let index = root.join("catalog/index.json");
    eprintln!("capture dir={dir} index_exists={}", index.is_file());
    if index.is_file() {
        let text = std::fs::read_to_string(&index).unwrap_or_default();
        if text.contains(NETANYAHU_CID) {
            eprintln!("FOUND Netanyahu condition in catalog index");
        } else {
            eprintln!("Netanyahu condition NOT in catalog index (search manually in segments)");
        }
    }
}

#[test]
fn replay_with_audit_trail_enabled() {
    let dir = std::env::temp_dir().join(format!("gdsm-audit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    let events = load_events(&dir, &EventFilter::default()).unwrap();
    let mut audit: Option<Vec<StepAuditEnvelope>> = Some(Vec::new());
    let out =
        run_gdsm_with_records(events, &netanyahu_spec(cfg()), None, &mut None, &mut audit).unwrap();
    let audits = audit.unwrap_or_default();
    assert!(!audits.is_empty());
    let perf = performance_snapshot(&out.state, &cfg(), &[], 0);
    assert!(out.state.capital.identity_ok());
    let _ = perf;
    eprintln!(
        "audit steps={} fills={} cancels={}",
        audits.len(),
        out.state.fills.len(),
        out.state.stats.cancelled
    );
}
