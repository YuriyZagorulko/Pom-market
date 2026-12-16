//! Isolated Historical Capture V2 prototype.
//!
//! `pom-clob-capture` starts this recorder when `CAPTURE_RECORDER=v2`.
//! The production capture compose file selects v2. The store is `<capture>/v2`
//! and does not modify V1 files.

pub mod analytics;
pub mod backfill;
pub mod book;
pub mod catalog;
pub mod collector;
pub mod compact;
pub mod dedup;
pub mod durability;
pub mod event;
pub mod execution;
pub mod fidelity;
pub mod lifecycle;
pub mod normalize;
pub mod replay;
pub mod retention;
pub mod service;
pub mod status;
pub mod store;
pub mod trades;

pub use backfill::{run as backfill_trades, BackfillError, Limits as BackfillLimits};
pub use book::{BookRegistry, Quality, TokenBook};
pub use compact::{Options as CompactOptions, Report as CompactReport};
pub use event::{CaptureEvent, Codec, Layout, LiquidityEffect};
pub use fidelity::{decide, ReplayMode};
pub use store::{Config, Error, PushOutcome, Store};
