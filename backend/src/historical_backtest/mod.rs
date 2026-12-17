//! Historical backtests over the capture archive.
//! The GDSM decision path is `gdsm::step`. This module restores books and prints,
//! then lets that function place, fill, and merge. It does not send orders.

#[cfg(test)]
mod audit;
mod audit_spool;
mod catalog;
mod catalog_validation;
mod execute;
mod merge_fanin;
mod merge_stats;
mod replay;
mod replay_integrity;
mod segment_stream;
mod store;
mod streaming;
mod v2_source;

pub use audit_spool::AuditSpool;
pub use catalog::{
    list_sorted_parquet_paths_for_filter, load_catalog, refresh_catalog,
    segment_entry_matches_filter, segment_shas_for_filter, Catalog, Contribution, MarketEntry,
    SegmentEntry, TokenEntry,
};
pub use catalog_validation::{
    catalog_validation_probe, reset_catalog_validation_probe, validate_for_replay,
    validate_for_replay_with_progress, validate_scope_paths, CatalogIssue, CatalogValidation,
};
pub use execute::{
    assumptions, catalog_period_overlaps_request, group_seconds, idempotency_key, preflight,
    run_gdsm, run_gdsm_streaming, run_gdsm_with_records, synthetic_spec, write_multi_market_tape,
    write_stress_tape, write_synthetic_tape, BookFreshnessCounters, Coverage, ExecutionModel,
    ReplayInitialization,
    HistoricalReport, MarketSpec, Preflight, ReplayExecutionProgress, ReplaySnapshot, Resume,
    RunOutput, RunSpec, SecondGrouper, StepAuditEnvelope, StepRecord, STRATEGY_VERSION,
};
pub use merge_fanin::{
    FanInPrepListener, FanInPrepSnapshot, CANCELLED_MSG as REPLAY_PREP_CANCELLED,
};
pub use merge_stats::{reset_merge_stats, snapshot_merge_stats};
pub use replay::{
    load_events, load_segment_events, sort_events, visible_book, EventFilter, ReplayEvent,
    ReplayKind,
};
pub use replay_integrity::{
    assess_tape, on_gap_event, on_snapshot_after_gap, ReplayIntegrityMode, ReplayIntegrityReport,
};
pub use segment_stream::tape_fingerprint;
pub use segment_stream::{
    list_sorted_parquet_paths, segment_identity, EventOrderKey, StreamBudget, TapeCursor,
};
pub use store::{find_by_fingerprint, finish_run, get_run, list_runs, start_run, HistoricalRunRow};
pub use streaming::{
    reset_tape_scan_probe, scan_tape_metrics, scan_tape_metrics_with_progress, tape_scan_probe,
    FallibleMerge, MergedReplayEvents, TapeScanMetrics, TapeScanProgress,
};
pub use v2_source::{
    classify, run_gdsm_v2, run_gdsm_v2_with_limits, v2_dataset_id, v2_root, write_multi_market_v2_tape,
    write_synthetic_v2_tape, AuditStore, ReplaySource, V1_RETIRED,
};

/// `(files hashed, bytes hashed)` for the capture archive since the last reset.
///
/// A replay must leave this at zero: only the explicit integrity check is allowed to
/// read whole segments for a checksum.
pub fn archive_hash_probe() -> (u64, u64) {
    crate::clob_capture::parquet::hash_probe()
}

pub fn reset_archive_hash_probe() {
    crate::clob_capture::parquet::reset_hash_probe();
}
