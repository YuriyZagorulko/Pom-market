//! Worker-driven GDSM historical replay over capture Parquet.
//! Reuses `historical_backtest::run_gdsm` and `gdsm::step`; no live CLOB orders.

mod analytics;
mod backfill;
mod config;
mod config_hash;
mod deletion;
mod fingerprint;
mod launch;
mod limits;
mod memory;
mod pagination;
mod progress;
mod report;
mod stall;
mod store;
mod worker;

pub use analytics::{summarize, SummaryBuilder};
pub use backfill::{count_runs_needing_backfill, rebuild_analytics_for_run};
pub use config::apply_replay_gdsm_defaults;
pub use config_hash::{config_fingerprint, CreateRunOutcome};
pub use deletion::{
    is_active as replay_status_is_active, is_deletable as replay_status_is_deletable,
    normalize_bulk_ids, BulkDeleteReport, BulkRejection, BulkSelection, DeleteOutcome,
    RejectReason, MAX_BULK_DELETE,
};
pub use fingerprint::fingerprint_from_catalog;
pub use launch::queue_replay_from_config;
pub use limits::ReplayLimits;
pub use memory::{release_retained_memory, HeapUsage};
pub use pagination::{
    last_page, normalize_page_query, pagination_meta, total_pages, PageQuery, PaginationMeta,
    DEFAULT_PAGE_SIZE, PAGE_SIZE_OPTIONS,
};
pub use progress::{
    build_progress, estimate_eta_seconds, merge_stored_progress, process_rss_bytes, ProgressInput,
    STAGE_CATALOG, STAGE_CHUNK_LOAD, STAGE_CLAIMING, STAGE_COMPLETED, STAGE_ENGINE_INIT,
    STAGE_FAILED, STAGE_FINALIZE, STAGE_GDSM, STAGE_HISTORICAL, STAGE_PREP, STAGE_QUEUED,
    STAGE_RESULTS, STAGE_TAPE_SCAN,
};
pub use report::{build_analytics_report, AnalyticsBuilder, ANALYTICS_VERSION};
pub use stall::{
    assess_run_health, RunHealth, RunHealthInput, RunHealthReport, DEFAULT_LOCK_STALE_SECS,
};
pub use store::{
    append_decisions, append_journal, checkpoint_in_batch, claim_run, count_active_replay_jobs,
    count_decisions, count_foreign_active_replay_jobs, create_or_get_active_run, create_run,
    delete_run, finish_run_with_journal, get_run, get_run_worker, list_decisions, list_journal,
    list_runs, list_runs_page, patch_run, persist_replay_batch, run_status_worker,
    set_analytics_report, set_audit_summary, set_user_status, touch_lock, update_running_progress,
    CreateRunOptions, ReplayPage, ReplayRunRow, WorkerClaim, ACTIVE_REPLAY_STATUSES,
};
pub use worker::{
    resolve_tape_metrics, run_replay_worker_loop, tick_replay_runs, ReplayWorkerSettings,
};

pub const BATCH_STEPS_DEFAULT: usize = 120;
