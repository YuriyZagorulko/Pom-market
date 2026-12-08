//! Public CLOB market capture. This module does not call `run_backtest` and does not write live or paper rows.

mod analytics;
mod archive;
mod audit;
mod drive;
mod gap_reasons;
mod logic;
pub mod market_data;
pub mod market_data_store;
mod mount_guard;
pub(crate) mod parquet;
mod recovery;
mod retention;
mod segment_lock;
mod store;
mod v2_tokens;

pub use archive::{
    accept_archived_page, archive_rtds_frame, archive_wallets, commit_confirmed_range,
    next_confirmed_range, note_gap, rewind_for_reorg, run_data_api_archive, run_polygon_archive,
    run_rtds_archive, ApiCursor, ArchiveRow, ChainCursor, PolygonJob, DEFAULT_BLOCK_SPAN,
    DEFAULT_CONFIRMATIONS, LEADER_DATASET,
};
pub use audit::{audit_dir, AuditOptions, AuditReport, KindCounts, PartAudit};
pub use drive::{run_drive, DriveEvent, DriveOptions, DriveReport, PartRecord, Progress};
pub use gap_reasons::{event_label_for_gap, normalize_reason, NormalizedGapReason};
pub use logic::{
    adapt_events, disk_decision, fact_key, initial_subscribe, merge_targets, parse_frame,
    settle_status, CapturedRow, DesiredToken, DiskDecision, Frame, SCHEMA_VERSION,
};
pub use mount_guard::{
    is_mount_point, resolve_capture_dir, CAPTURE_GID, CAPTURE_UID, MARKER_NAME,
    PRODUCTION_DISK_UUID, PRODUCTION_HOST_DATA_DIR, PRODUCTION_HOST_MOUNT,
};
pub use recovery::{
    manifest_path, reconcile_capture, unrecoverable_outage, RecoveryGap, RecoveryReport,
    SegmentManifest,
};
pub use v2_tokens::{load_capture_v2_tokens, subscription_should_restart, TokenLoad};
pub use store::{
    add_watch, close_open_gaps, close_session, desired_tokens, finish_supervisor_operation, gaps,
    health, insert_gap, insert_segment, interrupt_capturing, open_gap_count, open_session,
    outcomes_by_watchlist, record_supervisor_reconcile, remove_watch, replace_watch_outcomes,
    request_recording_start, request_recording_stop, segments, set_gamma_event_recording,
    set_settings, set_watch_recording, set_watch_retention, settings, strategy_market_tokens,
    supervisor_state, sync_subscriptions, update_segment, update_watch, upsert_watch, watchlist,
    write_health, GapRow, Health, SegmentRow, SegmentWrite, Settings, SupervisorState,
    WatchOutcome, WatchRow,
};
