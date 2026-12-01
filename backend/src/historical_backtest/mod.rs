//! Historical backtests over the capture archive.
//! The GDSM decision path is `gdsm::step`. This module restores books and prints,
//! then lets that function place, fill, and merge. It does not send orders.

#[cfg(test)]
mod audit;
mod catalog;
mod execute;
mod replay;
mod replay_integrity;
mod store;

pub use catalog::{load_catalog, refresh_catalog, Catalog, MarketEntry, SegmentEntry, TokenEntry};
pub use execute::{
    assumptions, group_seconds, idempotency_key, preflight, run_gdsm, run_gdsm_with_records, synthetic_spec, write_synthetic_tape,
    Coverage, ExecutionModel, HistoricalReport, MarketSpec, Preflight, Resume, RunSpec, StepAuditEnvelope, StepRecord,
    STRATEGY_VERSION,
};
pub use replay::{load_events, sort_events, visible_book, EventFilter, ReplayEvent, ReplayKind};
pub use replay_integrity::{assess_tape, on_gap_event, on_snapshot_after_gap, ReplayIntegrityMode, ReplayIntegrityReport};
pub use store::{
    finish_run, find_by_fingerprint, get_run, list_runs, start_run, HistoricalRunRow,
};
