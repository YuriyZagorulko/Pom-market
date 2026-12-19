//! Stable machine-readable reason codes for selection reports.

pub const META_BLOCKLIST: &str = "meta_blocklist";
pub const META_CLOSED: &str = "meta_closed";
pub const META_NEG_RISK: &str = "meta_neg_risk";
pub const META_NOT_BINARY: &str = "meta_not_binary";
pub const META_CATEGORY: &str = "meta_category";
pub const META_ELECTIONS: &str = "meta_elections";
pub const META_HORIZON: &str = "meta_horizon";
pub const META_INVALID: &str = "meta_invalid";

pub const MARKET_MISSING_CONDITION: &str = "market_missing_condition";
pub const MARKET_MISSING_TOKENS: &str = "market_missing_tokens";

pub const SNAP_UNAVAILABLE: &str = "snap_unavailable";
pub const SNAP_STALE: &str = "snap_stale";
pub const SNAP_INVALID_BOOK: &str = "snap_invalid_book";

pub const SCREEN_FAILED: &str = "screen_failed";
pub const ECON_NO_POST_ONLY: &str = "econ_no_post_only_bid";
pub const ECON_PAIR_FAIL: &str = "econ_pair_not_ok";
/// Market opportunity scoring: the expected value of a first leg is not positive.
pub const OPPORTUNITY_NEGATIVE: &str = "opportunity_negative_expected_value";

pub const DATA_TAPE_MISSING: &str = "data_tape_missing";
pub const DATA_TAPE_PARTIAL: &str = "data_tape_partial";
pub const TIER_CAPPED_DATA: &str = "tier_capped_data_quality";

pub const SCORE_LOW: &str = "score_below_tier";

pub const UNIVERSE_DUPLICATE: &str = "universe_duplicate";
pub const UNIVERSE_MAX_CONCURRENT: &str = "universe_max_concurrent";
pub const UNIVERSE_UNPAIRED_TOTAL: &str = "universe_unpaired_total";
pub const UNIVERSE_EVENT_GROUP: &str = "universe_event_group_cap";
pub const UNIVERSE_DEPLOY_CAPITAL: &str = "universe_deploy_capital";
pub const UNIVERSE_MIN_CLIP: &str = "universe_min_clip_room";

pub const REMOVE_OPEN_ORDERS: &str = "remove_open_orders";
pub const REMOVE_UNPAIRED_INVENTORY: &str = "remove_unpaired_inventory";

pub const APPLY_REVALIDATE_CLOB: &str = "apply_revalidate_clob_unavailable";
pub const APPLY_REVALIDATE_PAIR: &str = "apply_revalidate_pair_not_ok";
pub const APPLY_REVALIDATE_TAPE: &str = "apply_revalidate_tape_not_dual";
pub const APPLY_REVALIDATE_CAPITAL: &str = "apply_revalidate_capital";
pub const APPLY_REVALIDATE_FENCE: &str = "apply_revalidate_fence_lost";

// Execution suitability — orthogonal to market quality (tier/score/tape). A market can be
// `Excellent` on data quality and still be unable to complete a GDSM pair.
pub const EXEC_NOT_EXECUTABLE: &str = "exec_not_executable";
pub const EXEC_NO_POST_ONLY_BID: &str = "exec_no_post_only_bid";
pub const EXEC_NO_SIMULTANEOUS_PAIR: &str = "exec_no_simultaneous_pair";
pub const EXEC_SECOND_LEG_CAP_FAILED: &str = "exec_second_leg_cap_failed";
pub const EXEC_LIQUIDITY_FAILED: &str = "exec_executable_liquidity_failed";
pub const EXEC_EXPOSURE_LIMIT: &str = "exec_exposure_limit";
pub const EXEC_RESIDUAL_HORIZON: &str = "exec_residual_horizon_failed";

pub fn meta_code_from_err(msg: &str) -> &'static str {
    if msg.contains("blocklist") {
        META_BLOCKLIST
    } else if msg.contains("closed") || msg.contains("resolved") {
        META_CLOSED
    } else if msg.contains("neg risk") {
        META_NEG_RISK
    } else if msg.contains("binary") {
        META_NOT_BINARY
    } else if msg.contains("election") {
        META_ELECTIONS
    } else if msg.contains("category") {
        META_CATEGORY
    } else if msg.contains("horizon") {
        META_HORIZON
    } else {
        META_INVALID
    }
}
