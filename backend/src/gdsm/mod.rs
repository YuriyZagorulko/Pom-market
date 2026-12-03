//! Geopolitical Dual-Sided + Merge. Paper quotes only.
//! Decision, inventory, and merge math live here and are shared by the
//! paper runtime and by replay. Nothing in this module sends a live order.

mod audit;
mod engine;
mod runtime;
mod selection;
mod store;

pub use audit::{
    dec_str, fill_execution, leg_label, regime_label, AuditCheck, DecisionAudit, EventTrigger, ExecutionAudit,
    MarketContext, PnlSlice, StateSlice, AUDIT_VERSION,
};
pub use engine::{
    friction, max_second_leg_price, pair_ok, paper_10k, post_only_bid, release_orders, replay, resting_pair_economics, screen_market,
    normalize_engine_after_load, reconcile_duplicates_after_load, screen_market_checks, screen_meta, step,
    Aggressor, Book, EngineState, FillQuality, FillRecord, GdsmConfig,
    SelectionMode,
    Inventory, Leg, Level, MarketSnap, OrderStatus, Print, QuoteMode, Regime, RestingOrder, RestingPairEconomics,
    SimMode, StepInput, StepReport,
};
pub use selection::{
    assign_tier, cap_tier_for_tape, classify_tape, tier_from_score, TapeQuality,
};
pub use selection::{
    auto_add_eligible, check_universe_add, check_universe_add_listed, check_universe_remove_safe,
    evaluate_candidate, merge_listing_metadata, revalidate_auto_add, ApplyRevalidation,
    normalize_scan_limits, plan_lifecycle, run_strategy_selection_scan, selection_context_from_persisted,
    tick_selection, CandidateEvaluation, EvaluateInput, LifecyclePlan, SelectionContext,
    SelectionScanLimits, SelectionScanReport, SelectionSurfaceStatus, Tier, SELECTION_SCAN_STALE_SECS,
    estimate_next_scan_at, selection_surface_label, selection_surface_status,
};
pub use selection::{codes, fixtures};
pub use runtime::{
    collect_snaps, scan_gamma, scan_gamma_detail, tick_running, CollectedSnaps, GammaScan,
};
pub use store::{
    add_market, apply_snaps, compare_modes, create_strategy, get_strategy, list_admin, list_strategies,
    delete_strategy, load_selection_context, patch_strategy, remove_market, set_status, CreateGdsm, ListedMarket,
    Persisted,
    PatchGdsm, SelectionLifecycleState, add_market_worker, finish_selection_scan,
    insert_selection_decision, refresh_universe_metadata_worker, remove_market_worker,
    selection_run_owns_lock, try_begin_selection_scan,     get_selection_status, running_ids_sql,
    StrategyRow,
};
