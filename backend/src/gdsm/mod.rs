//! Geopolitical Dual-Sided + Merge. Paper quotes only.
//! Decision, inventory, and merge math live here and are shared by the
//! paper runtime and by replay. Nothing in this module sends a live order.

/// Identifies the per-market stale-book build. The worker logs this at startup.
pub const STALE_ISOLATION_REVISION: &str = "gdsm-stale-isolation-v1";

mod analytics;
mod audit;
mod clock_guard;
#[cfg(test)]
mod adaptive_integration;
#[cfg(test)]
mod stale_isolation;
#[cfg(test)]
mod quiet_book;
mod engine;
mod execution;
pub mod exposure;
pub mod exposure_limits;
pub mod metrics;
pub mod positions;
mod feasibility;
pub mod hold_first;
mod inventory_lifecycle;
pub mod control;
pub mod liquidation;
pub mod liquidation_ops;
pub mod market_data;
pub mod reconcile;
pub mod residuals;
pub mod risk;
mod orders;
mod readiness;
pub mod replacement;
mod residual;
pub mod rotation;
pub mod slots;
pub mod dust;
pub mod market_closure;
pub mod resolution;
mod runtime;
mod selection;
/// Retention of the detailed selection journal (`gdsm_selection_decisions`).
pub use selection::retention as selection_retention;
mod store;

pub use analytics::{
    event_group_exposure, mark_inventory, remaining_second_leg_shares,
    snapshot as performance_snapshot, MarketMark, PerformanceSnapshot,
};
pub use audit::{
    dec_str, fill_execution, leg_label, regime_label, AuditCheck, DecisionAudit, EventTrigger,
    ExecutionAudit, MarketContext, PnlSlice, StateSlice, AUDIT_VERSION,
};
pub use engine::{
    book_state, enforce_control_without_books, friction, max_second_leg_price,
    normalize_engine_after_load, pair_ok, paper_10k, paper_strategy_defaults, post_only_bid,
    step_controlled, AccountControl, BookState, OrderLegRole, MAX_SELECTION_SCAN_INTERVAL_SECS,
    MIN_SELECTION_SCAN_INTERVAL_SECS, RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS,
    reconcile_duplicates_after_load, release_orders, release_orders_for_market, replay,
    resting_pair_economics, screen_market,
    screen_market_checks, screen_meta, step, Aggressor, Book, EngineState, FillQuality, FillRecord,
    GdsmConfig, Inventory, InventoryPhase, Leg, Level, MarketSnap, OrderSide, OrderStatus, Print,
    QuoteMode, Regime, RestingOrder, RestingPairEconomics, SelectionMode, SimMode, StepInput,
    TimeInForce,
    StepReport,
};
pub use engine::{valid_tick, OrderEvent, MAX_FIRST_LEG_PASSIVE_TICKS};
pub use execution::{CancelClass, RepriceDecision};
pub use feasibility::{
    assess_second_leg_completion, assess_simultaneous_entry, SecondLegFeasibility,
};
pub use orders::{capital_summary, order_rows};
pub use readiness::{assess_execution_readiness, ExecutionReadiness, ReadinessStatus};
pub use residual::{
    effective_policy, evaluate as evaluate_residual, ResidualAction, ResidualEvaluation,
    ResidualPolicy,
};
pub use runtime::{
    collect_snaps, scan_gamma, scan_gamma_detail, tick_running, CollectStats, CollectedSnaps,
    GammaPageError, GammaScan, GammaScanHealth, MarketObservation,
};
pub use selection::{assign_tier, cap_tier_for_tape, classify_tape, tier_from_score, TapeQuality};
pub use selection::{
    auto_add_eligible, check_universe_add, check_universe_add_listed, check_universe_remove_safe,
    estimate_next_scan_at, evaluate_candidate, merge_listing_metadata, normalize_scan_limits,
    plan_lifecycle, revalidate_auto_add, run_strategy_selection_scan,
    selection_context_from_persisted, selection_surface_label, selection_surface_status,
    tick_selection, ApplyRevalidation, CandidateEvaluation, EvaluateInput, LifecyclePlan,
    SelectionContext, SelectionScanLimits, SelectionScanReport, SelectionSurfaceStatus, Tier,
    SELECTION_SCAN_STALE_SECS,
};
pub use selection::{codes, fixtures};
pub use store::{
    add_market, add_market_worker, apply_snaps, compare_modes, create_strategy, delete_strategy,
    enforce_control_tick, load_shared_exposure,
    finish_selection_scan, get_archived_strategy, get_selection_status, get_strategy,
    insert_selection_decision, list_admin, list_archived_strategies, list_strategies,
    load_engine_view, load_selection_context, patch_strategy, refresh_universe_metadata_worker,
    launch_three_market_paper, recover_orphaned_selection_scans, remove_market,
    remove_market_worker, running_ids_sql,
    load_rotation_state, mark_market_closed_worker, record_market_resolution_worker, remove_closed_market_worker, remove_idle_market_worker,
    remove_rotated_market_worker, save_rotation_state,
    set_rotation_drain_worker,
    selection_run_owns_lock, set_status, try_begin_selection_scan, ArchivedStrategySummary,
    SelectionContextCache, SELECTION_COUNTS_WINDOW_HOURS,
    CreateGdsm, ListedMarket, PatchGdsm,
    Persisted, SelectionLifecycleState, StrategyRow,
};
