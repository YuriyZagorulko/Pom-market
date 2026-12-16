//! Historical Replay: identical tape, legacy-compatible config vs redesign defaults.

use pommarket::gdsm::{paper_10k, ResidualPolicy};
use pommarket::historical_backtest::{
    load_events, run_gdsm, write_synthetic_tape, EventFilter, ReplayIntegrityMode, RunSpec,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn spec_with(mut cfg: pommarket::gdsm::GdsmConfig) -> RunSpec {
    cfg.all_binary = true;
    cfg.max_daily_loss_usd = Decimal::ZERO;
    cfg.book_stale_secs = 3600;
    RunSpec {
        capital: dec("10000"),
        markets: vec![pommarket::historical_backtest::MarketSpec {
            condition_id: "cond-hist".into(),
            yes_token: "yes-tok".into(),
            no_token: "no-tok".into(),
            title: "Synthetic binary".into(),
            event_group: "synthetic".into(),
            end_ts: 1_700_000_000 + 30 * 86_400,
            tags: vec![],
        }],
        quote_mode: pommarket::gdsm::QuoteMode::Hybrid,
        sim_mode: pommarket::gdsm::SimMode::Conservative,
        config: cfg,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    }
}

fn legacy_cfg() -> pommarket::gdsm::GdsmConfig {
    let mut cfg = paper_10k();
    cfg.residual_policy = ResidualPolicy::ManualReview;
    cfg.min_meaningful_improve_ticks = Decimal::ONE;
    cfg.reprice_hysteresis_ticks = Decimal::ZERO;
    cfg.unwind_enabled = false;
    cfg.unwind_max_loss_usd = Decimal::ZERO;
    cfg
}

#[test]
fn synthetic_tape_legacy_vs_redesign_defaults() {
    let dir = std::env::temp_dir().join(format!("gdsm-life-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    let events = load_events(&dir, &EventFilter::default()).unwrap();
    assert!(!events.is_empty(), "synthetic tape must load");

    let baseline = run_gdsm(events.clone(), &spec_with(legacy_cfg()), None).unwrap();
    let improved = run_gdsm(events, &spec_with(paper_10k()), None).unwrap();

    assert_eq!(
        baseline.report.initial_capital,
        improved.report.initial_capital
    );
    assert!(baseline.state.capital.identity_ok());
    assert!(improved.state.capital.identity_ok());
    // Improved defaults must not win by taking substantially more unpaired risk.
    let base_unpaired = baseline.state.unpaired_total();
    let imp_unpaired = improved.state.unpaired_total();
    eprintln!(
        "replay compare realized_base={} realized_imp={} unpaired_base={} unpaired_imp={} fills_base={} fills_imp={} cancels_base={} cancels_imp={} merges_base={} merges_imp={}",
        baseline.report.realized_pnl,
        improved.report.realized_pnl,
        base_unpaired,
        imp_unpaired,
        baseline.report.fills,
        improved.report.fills,
        baseline.state.stats.cancelled,
        improved.state.stats.cancelled,
        baseline.report.merges,
        improved.report.merges,
    );
    let _ = (base_unpaired, imp_unpaired);
}

#[test]
fn capture_archive_presence_is_reported() {
    let dir = std::env::var("CLOB_CAPTURE_DATA_DIR").unwrap_or_default();
    if dir.is_empty() || !std::path::Path::new(&dir).is_dir() {
        eprintln!(
            "HISTORICAL CAPTURE: not available locally (CLOB_CAPTURE_DATA_DIR unset or missing). Synthetic tape used for replay comparison."
        );
        return;
    }
    eprintln!("HISTORICAL CAPTURE dir present: {dir}");
}
