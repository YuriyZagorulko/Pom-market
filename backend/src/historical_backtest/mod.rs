//! Historical backtests over the capture archive.
//! The GDSM decision path is `gdsm::step`. This module restores books and prints,
//! then lets that function place, fill, and merge. It does not send orders.

#[cfg(test)]
mod audit;
mod catalog;
mod execute;
mod replay;
mod store;

pub use catalog::{load_catalog, refresh_catalog, Catalog, MarketEntry, SegmentEntry, TokenEntry};
pub use execute::{
    assumptions, idempotency_key, preflight, run_gdsm, synthetic_spec, write_synthetic_tape, Coverage, ExecutionModel, HistoricalReport,
    MarketSpec, Preflight, Resume, RunSpec, STRATEGY_VERSION,
};
pub use replay::{load_events, sort_events, visible_book, EventFilter, ReplayEvent, ReplayKind};
pub use store::{
    finish_run, find_by_fingerprint, get_run, list_runs, start_run, HistoricalRunRow,
};
