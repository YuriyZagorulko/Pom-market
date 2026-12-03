//! Public CLOB market capture. This module does not call `run_backtest` and does not write live or paper rows.

mod analytics;
mod archive;
mod drive;
mod gap_reasons;
mod segment_lock;
mod logic;
pub mod market_data;
pub mod market_data_store;
mod retention;
mod mount_guard;
pub(crate) mod parquet;
mod recovery;
mod store;

pub use archive::{
    accept_archived_page, archive_rtds_frame, archive_wallets, commit_confirmed_range, next_confirmed_range, note_gap, rewind_for_reorg, run_data_api_archive, run_polygon_archive,
    run_rtds_archive, ArchiveRow, ApiCursor, ChainCursor, PolygonJob, DEFAULT_BLOCK_SPAN, DEFAULT_CONFIRMATIONS, LEADER_DATASET,
};
pub use drive::{run_drive, DriveEvent, DriveOptions, DriveReport, PartRecord, Progress};
pub use mount_guard::{
    is_mount_point, resolve_capture_dir, CAPTURE_GID, CAPTURE_UID, MARKER_NAME, PRODUCTION_DISK_UUID, PRODUCTION_HOST_DATA_DIR,
    PRODUCTION_HOST_MOUNT,
};
pub use gap_reasons::{event_label_for_gap, normalize_reason, NormalizedGapReason};
pub use logic::{
    adapt_events, disk_decision, fact_key, initial_subscribe, merge_targets, parse_frame, settle_status, CapturedRow, DesiredToken,
    DiskDecision, Frame, SCHEMA_VERSION,
};
pub use recovery::{reconcile_capture, unrecoverable_outage, RecoveryGap, RecoveryReport};
pub use store::{
    add_watch, close_open_gaps, close_session, desired_tokens, finish_supervisor_operation, gaps, health, insert_gap, insert_segment,
    strategy_market_tokens,
    open_gap_count,
    interrupt_capturing, open_session, outcomes_by_watchlist, record_supervisor_reconcile, remove_watch, replace_watch_outcomes,
    request_recording_start, request_recording_stop, segments, set_settings, set_watch_recording, settings, supervisor_state, sync_subscriptions,
    set_gamma_event_recording, set_watch_retention, update_segment, update_watch, upsert_watch, watchlist, write_health, GapRow, Health, SegmentRow, SegmentWrite, Settings,
    SupervisorState, WatchOutcome, WatchRow,
};
