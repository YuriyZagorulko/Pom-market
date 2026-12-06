//! Shared-capital Historical Replay regression: many markets, one engine, one wallet.
//!
//! A single replay run over N selected markets must fund ONE GDSM engine with the
//! configured capital (not N x capital), process the markets chronologically on the
//! same wallet, and conserve capital across per-market inventory.

use pommarket::gdsm::{paper_10k, QuoteMode, SimMode};
use pommarket::historical_backtest::{
    load_events, run_gdsm, write_multi_market_tape, EventFilter, MarketSpec, ReplayIntegrityMode,
    RunSpec,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

fn shared_spec(markets: Vec<MarketSpec>, capital: Decimal) -> RunSpec {
    let mut config = paper_10k();
    config.all_binary = true;
    config.fee_bps = 0;
    config.max_daily_loss_usd = Decimal::ZERO;
    config.min_clip_usd = dec("10");
    config.max_clip_usd = dec("40");
    RunSpec {
        capital,
        markets,
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: SimMode::Conservative,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    }
}

#[test]
fn thirty_markets_share_one_wallet_and_conserve_capital() {
    let dir = std::env::temp_dir().join(format!("replay-shared-capital-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let markets = write_multi_market_tape(&dir, 30).unwrap();
    assert_eq!(markets.len(), 30);
    let events = load_events(&dir, &EventFilter::default()).unwrap();
    assert!(!events.is_empty(), "multi-market tape must load");

    let capital = dec("1000");
    let spec = shared_spec(markets, capital);
    let output = run_gdsm(events, &spec, None).unwrap();

    // One logical run, one engine, one wallet: capital is not multiplied by markets.
    assert_eq!(output.report.initial_capital, capital);
    assert_eq!(output.state.capital.bankroll, capital);
    // One engine over one shared clock: the replay advances 4 seconds, not 4 x 30.
    assert_eq!(
        output.report.next_step, 4,
        "selected markets must share one chronological timeline"
    );
    assert!(
        (2..=30).contains(&output.state.markets.len()),
        "multiple markets must be tracked inside the single engine (got {})",
        output.state.markets.len()
    );
    assert!(!output.report.strategy_version.is_empty());

    let c = &output.state.capital;
    assert!(
        c.available <= capital,
        "available cash {} cannot exceed the funded wallet {capital}",
        c.available
    );
    // Conservation: cash + reserved + invested == bankroll + realized PnL.
    let lhs = c.available + c.reserved + c.invested;
    let rhs = c.bankroll + c.realized;
    assert_eq!(
        lhs, rhs,
        "shared wallet must conserve capital (available {} + reserved {} + invested {} != bankroll {} + realized {})",
        c.available, c.reserved, c.invested, c.bankroll, c.realized
    );

    // Per-market inventory is funded from the same wallet, not from a private balance.
    let inventory_cost: Decimal = output
        .state
        .markets
        .values()
        .map(|market| market.yes_cost + market.no_cost)
        .sum();
    assert_eq!(
        inventory_cost, c.invested,
        "per-market cost basis must add up to the single wallet's invested capital"
    );

    // One chronological timeline over every selected market.
    assert!(
        output.report.next_step > 0,
        "replay must advance the shared clock"
    );
    assert!(output.report.open_inventory.len() <= 30);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn capital_is_not_multiplied_per_market() {
    let dir = std::env::temp_dir().join(format!("replay-shared-capital-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let markets = write_multi_market_tape(&dir, 3).unwrap();
    let events = load_events(&dir, &EventFilter::default()).unwrap();
    let capital = dec("250");
    let output = run_gdsm(events, &shared_spec(markets, capital), None).unwrap();
    assert_eq!(output.report.initial_capital, capital);
    assert_ne!(
        output.report.initial_capital,
        capital * Decimal::from(3),
        "capital must not be replicated per selected market"
    );
    let _ = std::fs::remove_dir_all(dir);
}
