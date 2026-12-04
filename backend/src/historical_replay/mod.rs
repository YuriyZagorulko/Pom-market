//! Worker-driven GDSM historical replay over capture Parquet.
//! Reuses `historical_backtest::run_gdsm` and `gdsm::step`; no live CLOB orders.

mod analytics;
mod backfill;
mod config;
mod launch;
mod report;
mod store;
mod worker;

pub use analytics::summarize;
pub use backfill::{count_runs_needing_backfill, rebuild_analytics_for_run};
pub use config::apply_replay_gdsm_defaults;
pub use launch::queue_replay_from_config;
pub use report::{build_analytics_report, ANALYTICS_VERSION};
pub use store::{
    append_decisions, append_journal, claim_run, count_decisions, create_run, get_run,
    get_run_worker, list_decisions, list_journal, list_runs, patch_run, set_analytics_report,
    set_audit_summary, set_user_status, ReplayRunRow, WorkerClaim,
};
pub use worker::tick_replay_runs;

pub const BATCH_STEPS_DEFAULT: usize = 120;
