//! Historical backtests over the capture archive.
//! The GDSM decision path is `gdsm::step`. This module restores books and prints,
//! then lets that function place, fill, and merge. It does not send orders.

#[cfg(test)]
mod audit;
mod catalog;
mod execute;
mod replay;
mod replay_integrity;
mod merge_fanin;
mod merge_stats;
mod segment_stream;
mod streaming;
mod store;

pub use catalog::{
    list_sorted_parquet_paths_for_filter, load_catalog, refresh_catalog, segment_entry_matches_filter,
    segment_shas_for_filter, Catalog, Contribution, MarketEntry, SegmentEntry, TokenEntry,
};
pub use execute::{
    assumptions, catalog_period_overlaps_request, group_seconds, idempotency_key, preflight,
    run_gdsm, run_gdsm_streaming,
    run_gdsm_with_records, ReplayExecutionProgress, ReplaySnapshot, SecondGrouper, synthetic_spec,
    write_stress_tape, write_synthetic_tape, Coverage, ExecutionModel, HistoricalReport, MarketSpec,
    Preflight, Resume,
    RunOutput, RunSpec, StepAuditEnvelope, StepRecord, STRATEGY_VERSION,
};
pub use replay::{
    load_events, load_segment_events, sort_events, visible_book, EventFilter, ReplayEvent, ReplayKind,
};
pub use segment_stream::{
    list_sorted_parquet_paths, EventOrderKey, StreamBudget, TapeCursor,
};
pub use segment_stream::tape_fingerprint;
pub use merge_fanin::{FanInPrepListener, FanInPrepSnapshot};
pub use merge_stats::{reset_merge_stats, snapshot_merge_stats};
pub use streaming::{scan_tape_metrics, FallibleMerge, MergedReplayEvents, TapeScanMetrics};
pub use replay_integrity::{
    assess_tape, on_gap_event, on_snapshot_after_gap, ReplayIntegrityMode, ReplayIntegrityReport,
};
pub use store::{find_by_fingerprint, finish_run, get_run, list_runs, start_run, HistoricalRunRow};
