//! Geopolitical Dual-Sided + Merge. Paper quotes only.
//! Decision, inventory, and merge math live here and are shared by the
//! paper runtime and by replay. Nothing in this module sends a live order.

mod engine;
mod runtime;
mod store;

pub use engine::{
    paper_10k, release_orders, replay, screen_market, step, Aggressor, Book, EngineState, FillQuality,
    FillRecord, GdsmConfig, Leg, Level, MarketSnap, OrderStatus, Print, QuoteMode, RestingOrder, SimMode, StepInput,
};
pub use runtime::{
    collect_snaps, scan_gamma, scan_gamma_detail, tick_running, CollectedSnaps, GammaScan,
};
pub use store::{
    add_market, apply_snaps, compare_modes, create_strategy, get_strategy, list_admin, list_strategies,
    patch_strategy, remove_market, set_status, CreateGdsm, ListedMarket, PatchGdsm, StrategyRow,
};
