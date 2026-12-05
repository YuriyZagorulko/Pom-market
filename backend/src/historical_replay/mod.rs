//! Worker-driven GDSM historical replay over capture Parquet.
//! Reuses `historical_backtest::run_gdsm` and `gdsm::step`; no live CLOB orders.

mod analytics;
mod backfill;
mod config;
mod fingerprint;
mod launch;
mod limits;
mod progress;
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
    checkpoint_in_batch, finish_run_with_journal, persist_replay_batch, set_audit_summary,
    set_user_status,
    update_running_progress, ReplayRunRow, WorkerClaim,
};
pub use fingerprint::fingerprint_from_catalog;
pub use limits::ReplayLimits;
pub use progress::{
    build_progress, estimate_eta_seconds, merge_stored_progress, process_rss_bytes, ProgressInput,
    STAGE_CATALOG, STAGE_CHUNK_LOAD, STAGE_COMPLETED, STAGE_FAILED, STAGE_FINALIZE, STAGE_GDSM,
    STAGE_HISTORICAL, STAGE_PREP, STAGE_QUEUED, STAGE_RESULTS,
};
pub use worker::{run_replay_worker_loop, tick_replay_runs, ReplayWorkerSettings};

pub const BATCH_STEPS_DEFAULT: usize = 120;
