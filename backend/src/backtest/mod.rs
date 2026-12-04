//! Historical backtesting. This ledger never writes live or paper orders, fills, or positions.
//!
//! Copy decisions reuse `raw_copy_notional` and `simulate_copy_fill`. A leader action is not
//! invented from a price. Market making is not a strategy here; the queue simulator is ready for one.

mod engine;
mod leader_archive;
mod leader_store;
mod marketlens_l2;
mod provider;
mod store;
mod worker;

pub use leader_archive::{
    archive_leader_trades, inspect_archive, sample_transactions, verify_fills_against_receipt,
    ArchiveOutcome, ArchiveRequest, DataApiTrades, QualityReport, RoleCheck, ScriptedPages,
    TradePage, TradePages, ORDER_FILLED_TOPIC,
};
pub use leader_store::{get_archive, upsert_archive, ArchiveRow};

pub use engine::{
    run_backtest, Event, EventKind, Level, QueueModel, RunConfig, RunInput, RunReport,
    StrategySnap, ENGINE_VERSION,
};
pub use marketlens_l2::{
    archive_market, dry_run, ingest_local, key_status, prepare_engine_events, replay_file,
    DryRequest, FetchRequest, L2Outcome, MarketMeta, MarketlensHttp, ScriptedL2,
};
pub use provider::{
    coverage_for, marketlens_plan, marketlens_preflight, sample_dataset, MarketlensPlan,
};
pub use store::{cancel_run, create_run, get_run, list_runs, sample_coverage, CreateRun, RunRow};
pub use worker::process_backtests;
