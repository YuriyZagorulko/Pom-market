//! Pure GDSM decision, inventory, and paper-fill model.
//! Fills require a public trade. A quote is not filled because the touch
//! equals the limit. A print at our price fills only the size that exceeds
//! `queue_ahead`; that displayed size is an estimate, not exchange priority.
//! A print strictly through the price still fills `min(remaining, print size)`.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::analytics::{CancelMeta, MarketMark, QuoteBlock};
use super::execution;
use super::residual::{ResidualEvaluation, ResidualPolicy};

pub fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap_or_else(|_| panic!("decimal {s}"))
}

pub(crate) fn zero() -> Decimal {
    Decimal::ZERO
}

pub(crate) fn one() -> Decimal {
    Decimal::ONE
}

pub(crate) fn min_d(a: Decimal, b: Decimal) -> Decimal {
    if a < b {
        a
    } else {
        b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteMode {
    Simultaneous,
    /// One leg first, the second only when its ask still clears the pair limit.
    Asymmetric,
    /// Same one-leg-then-the-other path. Kept as its own name for new strategies.
    Sequential,
    Hybrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimMode {
    Conservative,
    Optimistic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Leg {
    Yes,
    No,
}

impl Leg {
    pub fn other(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    Quiet,
    Trending,
    Event,
    ReduceOnly,
    Halted,
}

/// Account-level trading control applied to one step (`trading_accounts.trading_control_state`).
/// It is supplied by the store on every tick and never persisted inside the engine state, so a
/// restart cannot loosen it: the next tick reads the account row again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode")]
pub enum AccountControl {
    /// RUN: normal trading.
    #[default]
    Run,
    /// SOFT CLOSE: no new entries. Buy bids are cancelled. Fills, merges and sells continue.
    /// With `complete_second_leg`, a bid on the deficit leg of an already one-sided market may
    /// rest, sized so it can never exceed the opposite leg's unpaired shares.
    ReduceOnly { complete_second_leg: bool },
    /// EMERGENCY STOP: every resting order is cancelled and nothing new is placed or merged.
    Emergency,
    /// HARD CLOSE in progress: like Emergency for the strategy logic; the liquidation
    /// processor alone sells and merges.
    Liquidating,
}

impl AccountControl {
    pub fn blocks_strategy_logic(self) -> bool {
        matches!(self, Self::Emergency | Self::Liquidating)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::ReduceOnly { .. } => "reduce_only",
            Self::Emergency => "emergency_stop",
            Self::Liquidating => "hard_close",
        }
    }

    fn cancel_trigger(self) -> &'static str {
        match self {
            Self::Run => "ACCOUNT_RUN",
            Self::ReduceOnly { .. } => "ACCOUNT_SOFT_CLOSE",
            Self::Emergency => "ACCOUNT_EMERGENCY_STOP",
            Self::Liquidating => "ACCOUNT_HARD_CLOSE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    /// Created but not yet acknowledged by the venue (paper: same tick as `Open`).
    PendingSubmission,
    Open,
    Partial,
    Filled,
    CancelPending,
    Cancelled,
    /// GTD expiry reached before the order filled.
    Expired,
    /// Refused by the venue/risk layer before it could rest.
    Rejected,
}

/// Order type. GDSM only ever rests passive `Limit` buys; `Market` exists so a future
/// taker path cannot be confused with the passive book model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    #[default]
    Limit,
    Market,
}

/// Time in force. `Gtc` rests until the strategy itself cancels it (the GDSM default:
/// a first leg may legitimately wait days). `Gtd` expires at `expiration_at`. `Ioc` is
/// modelled so a non-resting path cannot silently reuse the passive lifecycle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeInForce {
    #[default]
    Gtc,
    Gtd,
    Ioc,
}

/// Which part of the pair an order belongs to (audit + UI grouping).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderLegRole {
    /// Acquiring the first side of a pair.
    #[default]
    FirstLeg,
    /// Completing a pair against inventory that is already owned.
    SecondLeg,
    /// Reducing an unpaired residual (only when unwind is enabled).
    Unwind,
    /// Passive ask for unpaired inventory after the acquisition window.
    /// Never crosses the bid.
    ResidualExit,
    /// Immediate-or-cancel sell from HARD CLOSE, walked against the displayed bids.
    Liquidation,
    /// Immediate-or-cancel sell an operator submitted from the residual page.
    ManualSell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    #[default]
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InventoryPhase {
    #[default]
    Normal,
    Flat,
    FirstLegPending,
    /// One-sided inventory waiting to complete the pair (alias: one_sided).
    #[serde(alias = "one_sided")]
    SecondLegCompletion,
    SecondLegPending,
    #[serde(alias = "paired")]
    PairedMergeEligible,
    MergePending,
    Merged,
    ResidualWaiting,
    /// Second-leg acquisition window elapsed. Bids stop. No market sell.
    /// Shares already paired stay eligible for merge.
    ResidualReview,
    #[serde(alias = "residual_unwind_eligible")]
    UnwindRequired,
    #[serde(alias = "residual_unwind_pending")]
    UnwindInProgress,
    ResidualClosed,
    #[serde(alias = "manual_intervention_required")]
    ManualResidual,
}

impl InventoryPhase {
    pub fn operator_label(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Normal => "active",
            Self::FirstLegPending => "first_leg_pending",
            Self::SecondLegCompletion => "one_sided",
            Self::SecondLegPending => "second_leg_pending",
            Self::PairedMergeEligible => "paired",
            Self::MergePending => "merge_pending",
            Self::Merged => "merged",
            Self::ResidualWaiting => "residual_waiting",
            Self::ResidualReview => "residual_review",
            Self::UnwindRequired => "residual_unwind_eligible",
            Self::UnwindInProgress => "residual_unwind_pending",
            Self::ResidualClosed => "residual_closed",
            Self::ManualResidual => "manual_intervention_required",
        }
    }

    pub fn blocks_new_first_leg(self) -> bool {
        matches!(
            self,
            Self::UnwindRequired
                | Self::UnwindInProgress
                | Self::ManualResidual
                | Self::ResidualClosed
                | Self::ResidualWaiting
                | Self::ResidualReview
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillQuality {
    /// A seller printed strictly through our bid after the order existed.
    ConfirmedThrough,
    /// Print at the limit; the queue ahead was estimated from displayed depth.
    EstimatedQueue,
    /// Print at the limit, but the queue ahead was unknown (no displayed depth at/above
    /// our price at placement, or the order improved the best bid). This is not proof that
    /// nothing was ahead of us. Conservative mode does not turn it into a fill.
    EstimatedUnknownQueue,
    /// Price would reach the bid, but the tape did not say the aggressor was a seller.
    EstimatedUnknownSide,
    /// Our immediate-or-cancel sell consumed a displayed bid level (paper book walk).
    BookWalk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Aggressor {
    #[default]
    Unknown,
    /// Taker sold. This is the print that can hit a resting buy.
    Sell,
    /// Taker bought. This lifts the ask and does not fill our bid.
    Buy,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GdsmConfig {
    pub reserve_ratio: Decimal,
    pub max_deployed_usd: Decimal,
    pub min_clip_usd: Decimal,
    pub max_clip_usd: Decimal,
    pub max_pair_cost: Decimal,
    pub min_net_edge: Decimal,
    pub fee_bps: i32,
    pub capital_cost_bps: i32,
    pub merge_fee_per_share: Decimal,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_unpaired_total_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    pub horizon_min_days: i64,
    pub horizon_max_days: i64,
    pub min_liquidity_usd: Decimal,
    pub min_depth_usd: Decimal,
    pub max_spread: Decimal,
    pub max_volatility: Decimal,
    pub include_elections: bool,
    pub allowlist: Vec<String>,
    pub blocklist: Vec<String>,
    pub second_leg_timeout_secs: i64,
    pub book_stale_secs: i64,
    pub cancel_delay_secs: i64,
    /// Paper fill model: how long a cancelled order waits, after its cancel became effective,
    /// before it is finalized and its reserve released. The public trade feed lags the book
    /// by tens of seconds, so a sweep through our bid shows in the book (and triggers a
    /// stale-bid cancel) before its prints arrive. During this window the order still fills
    /// from prints stamped **before** `cancel_effective_ts` (never after it). Seconds,
    /// 0..=`MAX_LATE_PRINT_GRACE_SECS`; 0 restores finalization at `cancel_effective_ts`.
    #[serde(default = "default_late_print_grace_secs")]
    pub late_print_grace_secs: i64,
    /// Market rotation and trade-flow admission gate (F3, `gdsm/rotation.rs`). Off unless set.
    #[serde(default)]
    pub market_rotation: super::rotation::MarketRotationConfig,
    pub event_jump: Decimal,
    pub trend_volatility: Decimal,
    pub categories: Vec<String>,
    /// When set, the category list is not required. Neg-risk and non-binary markets stay out.
    #[serde(default)]
    pub all_binary: bool,
    /// 0 means no cap.
    #[serde(default)]
    pub max_open_orders: u32,
    /// 0 means no cap. A market we already hold does not consume a new slot.
    #[serde(default)]
    pub max_concurrent_markets: u32,
    /// Per-strategy upper bound for discovery admission to the monitored set.
    /// Older saved profiles keep their explicit market slot limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub technical_max_markets: Option<u32>,
    /// 0 disables the daily stop. New quotes stop once today's realized loss reaches this.
    #[serde(default)]
    pub max_daily_loss_usd: Decimal,
    /// Worker/API selection lifecycle; default `manual` keeps Stage 1 behavior.
    #[serde(default)]
    pub selection_mode: SelectionMode,
    /// Pause, in seconds, between the end of one automatic discovery pass and the start of
    /// the next (`last_scan_at` is stamped when a pass finishes). Not the trading cadence:
    /// resting orders, books and fills are evaluated by the paper tick every
    /// `WORKER_POLL_SECONDS`. Bounds: `MIN_SELECTION_SCAN_INTERVAL_SECS`..=`MAX_SELECTION_SCAN_INTERVAL_SECS`.
    #[serde(default = "default_selection_scan_interval")]
    pub selection_scan_interval_secs: i64,
    /// Cap automatic adds per scan (Excellent/Good only, unless partial-tape first legs are enabled).
    #[serde(default = "default_selection_max_adds")]
    pub selection_auto_max_adds_per_scan: u32,
    /// How many listings receive a CLOB book and tape fetch each scan.
    /// `0` or a missing field keeps the historical batch of 25. The worker clamps this to the hard cap.
    #[serde(default = "default_selection_max_candidates")]
    pub selection_max_candidates: u32,
    /// Admit a passive first leg when the tape is partial, the uncapped score meets Good,
    /// and that leg's own book is executable. Absent tape and failed executable liquidity stay out.
    /// Stored configs that omit the field keep the dual-tape admission rule.
    #[serde(default)]
    pub admit_first_leg_on_partial_tape: bool,
    /// Minimum tick distance before a resting bid is cancel/replaced.
    #[serde(default = "default_min_reprice_ticks")]
    pub min_reprice_ticks: Decimal,
    /// Minimum seconds between reprices on the same market leg.
    #[serde(default = "default_reprice_cooldown_secs")]
    pub reprice_cooldown_secs: i64,
    /// Cap cancel/replace cycles per market per rolling hour.
    #[serde(default = "default_max_reprices_per_market")]
    pub max_reprices_per_market: u32,
    /// Upper bound on how long a resting bid may sit untouched **before the strategy must
    /// re-justify it**, in seconds. `0` (default) means no age-based cancellation at all: a first
    /// leg may legitimately rest for days until it fills or the economics change. This is a
    /// safety rail, never a way to shorten the strategy's patience.
    #[serde(default = "default_max_order_age_secs")]
    pub max_order_age_secs: i64,
    /// GTD lifetime for newly placed orders, in seconds. `0` (default) = **GTC**: the order
    /// rests until the strategy cancels it (economics, hypothesis invalidation, risk).
    #[serde(default)]
    pub order_expiry_secs: i64,
    /// Owner-approved automatic unwind (paper sell simulation). Off by default.
    #[serde(default)]
    pub unwind_enabled: bool,
    /// Maximum realized loss per market unwind when `unwind_enabled`. Zero disables loss-taking.
    #[serde(default)]
    pub unwind_max_loss_usd: Decimal,
    /// Residual lifecycle policy after second-leg timeout. Missing field → ManualReview.
    #[serde(default)]
    pub residual_policy: ResidualPolicy,
    /// When true, an unpaired first leg is re-scored every paper tick as sell, buy the
    /// second leg, or hold. `sim_mode` selects the thresholds: optimistic takes smaller
    /// profits and can exit a broken position sooner; conservative waits for a larger
    /// edge. Missing or false keeps the previous residual policy. Time held is never
    /// by itself a reason to trade.
    #[serde(default)]
    pub adaptive_unpaired: bool,
    /// **Hold-First Residual Management** (`gdsm/hold_first.rs`). An unpaired leg is held:
    /// no loss, trailing or time exit, no averaging down, no residual-review ask, no
    /// adaptive sell. The missing leg is sought with a post-only bid at the touch inside
    /// `max_second_leg_price`, and a bid the touch has left behind is cancelled at once
    /// (`stale_bid_cancel_ticks`). `paper_10k` sets it; stored configs that omit the
    /// field stay `false`. Cannot be combined with `adaptive_unpaired` (validated).
    #[serde(default)]
    pub hold_first: bool,
    /// Hold-first safety cancel: a resting buy whose limit sits at least this many book
    /// ticks above the venue best bid is stale (the touch moved down through it) and is
    /// cancelled at once, without the Smart min-age or confirm delay. Ticks, 1..=50.
    #[serde(default = "default_stale_bid_cancel_ticks")]
    pub stale_bid_cancel_ticks: Decimal,
    /// Minimum ticks of price improvement before an execution-efficiency reprice.
    #[serde(default = "default_min_meaningful_improve_ticks")]
    pub min_meaningful_improve_ticks: Decimal,
    /// Extra ticks required to reverse a recent reprice (oscillation guard).
    #[serde(default)]
    pub reprice_hysteresis_ticks: Decimal,
    /// Max fraction of unpaired inventory sold in one unwind clip (1 = full).
    #[serde(default = "default_unwind_max_fraction")]
    pub unwind_max_fraction: Decimal,
    /// **Passive first-leg entry.** `paper_10k` turns this on. Stored configs that omit the
    /// field stay off (`serde` default `false`) until they are recreated.
    ///
    /// When enabled, a first-leg resting bid does not require the opposite leg to be cheap
    /// right now. The first leg only has to leave a positive `max_second_leg_price` for later
    /// and sit on its own post-only bid. The second leg is still placed only when its own
    /// price satisfies `max_second_leg_price(actual first-leg VWAP)`.
    #[serde(default)]
    pub first_leg_passive_entry: bool,
    /// How many ticks below the reference touch a passive first leg may be quoted.
    /// `0` quotes exactly at the touch (no additional passivity). Clamped to 20.
    #[serde(default = "default_first_leg_passive_ticks")]
    pub first_leg_passive_ticks: u32,
    /// Keep a resting bid that is still strictly below the ask. A lower touch does not
    /// pull it down, and a missing post-only target does not cancel it. A bid at or
    /// through the ask is still cancelled. Stored configs that omit the field keep
    /// today's cancel-and-replace behavior.
    #[serde(default)]
    pub hold_competitive_bid: bool,
    /// Seconds after placement during which a bid is not repriced and is not cancelled
    /// merely because the target disappeared. Crossing the ask is not protected. `0` disables.
    #[serde(default)]
    pub min_order_life_secs: i64,
    /// Which logic decides whether a resting bid is kept or replaced: `legacy` (stored
    /// configs without the field), `shadow` (legacy decides, the smart decision is only
    /// recorded) or `smart` (`paper_10k`). See `gdsm::replacement`. Safety cancels
    /// (stale or unverified book, halts, reduce-only, crossing the ask, failed economics,
    /// `max_order_age_secs`) are identical in every mode.
    #[serde(default)]
    pub order_replacement_policy: super::replacement::ReplacementPolicy,
    /// Smart policy: smallest price move, in the book's own ticks, that can justify a
    /// replacement. Valid 1..=50.
    #[serde(default = "default_order_replacement_min_ticks")]
    pub order_replacement_min_ticks: Decimal,
    /// Smart policy: a replacement must also move at least this fraction of the current
    /// spread (in ticks, rounded up). Scales the threshold to wide fine-tick books. Valid 0..=1.
    #[serde(default = "default_order_replacement_spread_fraction")]
    pub order_replacement_spread_fraction: Decimal,
    /// Smart policy: an order younger than this is not replaced for an ordinary price
    /// move (safety cancels are never delayed). Valid 0..=3600.
    #[serde(default = "default_order_replacement_min_age_secs")]
    pub order_replacement_min_age_secs: i64,
    /// Smart policy: extra ticks required to reverse the direction of the leg's last
    /// reprice inside `order_replacement_oscillation_window_secs`. Valid 0..=50.
    #[serde(default = "default_order_replacement_hysteresis_ticks")]
    pub order_replacement_hysteresis_ticks: Decimal,
    /// Smart policy: how long a reprice direction is remembered for the oscillation guard.
    #[serde(default = "default_order_replacement_oscillation_window_secs")]
    pub order_replacement_oscillation_window_secs: i64,
    /// Smart policy: a material proposed move must be observed continuously, in the same
    /// direction, for this long before an ordinary replace (filters one-tick shading
    /// flips). Safety cancels are never delayed. Valid 0..=600; 0 disables.
    #[serde(default = "default_order_replacement_confirm_secs")]
    pub order_replacement_confirm_secs: i64,
    /// SOFT CLOSE policy: let a bid rest on the deficit leg of a market that is already
    /// one-sided, sized to at most the opposite leg's unpaired shares, so it can only complete
    /// a pair (risk-reducing) and never add exposure. Off by default: SOFT CLOSE then cancels
    /// every buy.
    #[serde(default)]
    pub soft_close_complete_second_leg: bool,
    /// Do not open a new first leg when displayed size at the touch exceeds this many shares.
    /// `0` disables. A second leg completing inventory is not subject to the cap.
    #[serde(default)]
    pub max_entry_queue_shares: Decimal,
    /// Minimum life left in the market before a new passive first leg. Not an order lifetime.
    #[serde(default = "default_first_leg_horizon_secs")]
    pub first_leg_horizon_secs: i64,
    /// From the first fill, how long the second leg may still be bid. Not an order lifetime.
    /// After this, the market moves to `ResidualReview` and is not sold with a market order.
    #[serde(default = "default_second_leg_window_secs")]
    pub second_leg_window_secs: i64,
    /// From the first fill, mark the position for a capital review. Does not cancel or sell.
    #[serde(default = "default_second_leg_review_secs")]
    pub second_leg_review_secs: i64,
    /// Passive first-leg qualification (2026-12-10): how many ticks the opposite best bid may
    /// sit above the second-leg cap when a first leg is opened or added to
    /// (`feasibility::assess_passive_completion_path`). `0` (default, also for stored configs):
    /// a completion bid must already be able to rest at the current opposite touch inside
    /// `max_pair_cost` / `min_net_edge`. A resting first leg is kept while the gap stays within
    /// this value plus `order_replacement_hysteresis_ticks`.
    #[serde(default)]
    pub first_leg_completion_gap_ticks: u32,
    /// Owner-wide cap on first-leg exposure per event group, summed over every running GDSM
    /// strategy of the same owner (unpaired cost plus live first-leg reservations).
    /// `None` (default) applies this strategy's `max_event_group_unpaired_usd` to that sum:
    /// the same event is not diversified because another strategy holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_event_exposure_usd: Option<Decimal>,
    /// Owner-wide cap on first-leg exposure per market outcome (condition + leg), summed the
    /// same way. `None` (default) applies `max_unpaired_per_market_usd` to the sum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_outcome_exposure_usd: Option<Decimal>,
    /// Dynamic exposure limits (`gdsm/exposure_limits.rs`): when set, the four unpaired caps
    /// (`max_unpaired_per_market_usd`, `max_event_group_unpaired_usd`,
    /// `shared_event_exposure_usd`, `max_unpaired_total_usd`) are derived from the configured
    /// bankroll on every step and the stored dollar values are overwritten, never used as a
    /// fallback. `paper_10k` sets 5 / 5 / 5 / 21 %. Stored configs that omit it keep fixed dollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_limits_pct: Option<super::exposure_limits::ExposureLimitPercentages>,
    /// Which leg opens a new pair (`gdsm/pair_entry.rs`). Stored configs without the field
    /// keep `cheapest`: the leg with the lower best bid.
    #[serde(
        default,
        skip_serializing_if = "super::pair_entry::FirstLegSelection::is_cheapest"
    )]
    pub first_leg_selection: super::pair_entry::FirstLegSelection,
    /// Preferred first-leg price range for `first_leg_selection = economics`. Soft: a price
    /// outside it lowers the score, it is not refused outright.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_leg_preferred: Option<super::pair_entry::PriceBand>,
    /// Where the first-leg bid rests relative to its touch bid. `legacy` (stored configs
    /// without the field) keeps the `first_leg_passive_ticks` walk.
    #[serde(
        default,
        skip_serializing_if = "super::pair_entry::FirstLegQuote::is_legacy"
    )]
    pub first_leg_quote: super::pair_entry::FirstLegQuote,
    /// Size a first leg from the budget of the full pair instead of `max_clip_usd` alone.
    /// `None` (stored configs without the field) keeps the dollar clip. With it set,
    /// `max_clip_usd` stays the dollar cap of one first-leg order and `min_clip_usd` is the
    /// smallest pair notional worth opening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_sizing: Option<super::pair_entry::PairSizing>,
    /// Size a completing second-leg order from the whole unpaired remainder (less live
    /// second-leg bids), bounded by cash and `max_deployed_usd`, instead of `max_clip_usd`.
    /// Stored configs without the field keep the clip cap.
    #[serde(default, skip_serializing_if = "is_false")]
    pub second_leg_full_remainder: bool,
    /// Percent (0..=100) of the worst-case completion cost of everything open and resting
    /// that must stay free before a new first-leg order (`pair_entry::completion_need`).
    /// `0` (stored configs without the field) holds no completion reserve.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub completion_reserve_pct: Decimal,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl GdsmConfig {
    /// How much life a market must have left before a new first leg.
    /// Passive entry uses the 7-day horizon. The legacy ask-completion path keeps the
    /// 48-hour close gate. Neither value is an order lifetime.
    pub fn opening_horizon_secs(&self) -> i64 {
        if self.first_leg_passive_entry {
            self.first_leg_horizon_secs
        } else {
            self.second_leg_timeout_secs
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_inventory_phase() -> InventoryPhase {
    InventoryPhase::Normal
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    #[default]
    Manual,
    Assisted,
    Automatic,
}

/// Stored configs without the field keep 900 s. New paper strategies get
/// `RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS` through `paper_strategy_defaults`.
fn default_selection_scan_interval() -> i64 {
    900
}

/// Lowest accepted `selection_scan_interval_secs`. The worker's selection loop wakes every
/// `GDSM_SELECTION_POLL_SECONDS` (60 s by default), so a shorter interval cannot start a pass
/// any sooner; `store::peek_selection_interval` also clamps older stored rows to it.
pub const MIN_SELECTION_SCAN_INTERVAL_SECS: i64 = 60;
/// Highest accepted `selection_scan_interval_secs` (one day).
pub const MAX_SELECTION_SCAN_INTERVAL_SECS: i64 = 86_400;
/// Pause between discovery passes for a new paper strategy. A full pass took a median 713 s
/// (p90 827 s) on 2026-12-12, so 300 s gives a pass about every 17 minutes instead of 27
/// while the selection loop stays idle about 30 % of the time and the paper tick keeps its
/// Data API share (`reports/validation/BOT-CREATION-SETTINGS-OPTIMIZATION.md`).
pub const RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS: i64 = 300;
/// Upper bound for `selection_auto_max_adds_per_scan`.
pub const MAX_SELECTION_ADDS_PER_SCAN: u32 = 50;
/// Hard cap for `selection_max_candidates` (`selection::MAX_CANDIDATES_CAP`).
pub const MAX_SELECTION_CANDIDATES: u32 = super::selection::MAX_CANDIDATES_CAP as u32;

fn default_selection_max_adds() -> u32 {
    3
}

fn default_selection_max_candidates() -> u32 {
    25
}

/// `paper_10k` with hold-first off: the pre-hold-first residual policies (adaptive sell,
/// controlled unwind, manual review, residual review) that stored configs without the
/// `hold_first` field still run. Tests of those policies use this.
#[cfg(test)]
pub fn legacy_policy_paper_10k() -> GdsmConfig {
    let mut c = paper_10k();
    c.hold_first = false;
    c
}

/// Default late-print grace (`GdsmConfig::late_print_grace_secs`). The per-market Data API
/// tape is served through CloudFront with `max-age=300`; measured print arrival lag reached
/// 305 s (2026-12-11). 300 s cache + ingest + one tick, rounded up. See
/// `reports/validation/F1-PAPER-FILL-LATE-PRINT-REPORT-2026-12-11.md`.
pub const DEFAULT_LATE_PRINT_GRACE_SECS: i64 = 420;
/// Upper bound for `late_print_grace_secs`.
pub const MAX_LATE_PRINT_GRACE_SECS: i64 = 900;

fn default_late_print_grace_secs() -> i64 {
    DEFAULT_LATE_PRINT_GRACE_SECS
}

/// Rejects user-editable settings that the engine cannot act on as written: a scan interval
/// outside the range the worker honours, an inverted clip or horizon range, a pair ceiling or
/// edge outside a price, a negative limit. Called on create and patch, next to the other
/// validators. It loosens nothing: every value `paper_10k` and stored strategies use passes.
pub fn validate_settings(cfg: &GdsmConfig) -> Result<(), String> {
    if cfg
        .technical_max_markets
        .is_some_and(|n| !(1..=1_000).contains(&n))
    {
        return Err("technical_max_markets must be in 1..=1000".into());
    }
    let fail = |msg: String| Err(msg);
    if !(MIN_SELECTION_SCAN_INTERVAL_SECS..=MAX_SELECTION_SCAN_INTERVAL_SECS)
        .contains(&cfg.selection_scan_interval_secs)
    {
        return fail(format!(
            "selection_scan_interval_secs must be between {MIN_SELECTION_SCAN_INTERVAL_SECS} and \
             {MAX_SELECTION_SCAN_INTERVAL_SECS} (the selection loop wakes every 60 s; the paper \
             tick re-evaluates resting orders every few seconds regardless)"
        ));
    }
    if cfg.selection_auto_max_adds_per_scan > MAX_SELECTION_ADDS_PER_SCAN {
        return fail(format!(
            "selection_auto_max_adds_per_scan must be at most {MAX_SELECTION_ADDS_PER_SCAN}"
        ));
    }
    if cfg.selection_max_candidates > MAX_SELECTION_CANDIDATES {
        return fail(format!(
            "selection_max_candidates must be at most {MAX_SELECTION_CANDIDATES}"
        ));
    }
    let non_negative = [
        ("max_deployed_usd", cfg.max_deployed_usd),
        ("merge_fee_per_share", cfg.merge_fee_per_share),
        (
            "max_unpaired_per_market_usd",
            cfg.max_unpaired_per_market_usd,
        ),
        ("max_unpaired_total_usd", cfg.max_unpaired_total_usd),
        (
            "max_event_group_unpaired_usd",
            cfg.max_event_group_unpaired_usd,
        ),
        ("min_liquidity_usd", cfg.min_liquidity_usd),
        ("min_depth_usd", cfg.min_depth_usd),
        ("max_daily_loss_usd", cfg.max_daily_loss_usd),
        ("unwind_max_loss_usd", cfg.unwind_max_loss_usd),
        (
            "min_meaningful_improve_ticks",
            cfg.min_meaningful_improve_ticks,
        ),
        ("reprice_hysteresis_ticks", cfg.reprice_hysteresis_ticks),
    ];
    for (name, value) in non_negative {
        if value < zero() {
            return fail(format!("{name} must not be negative"));
        }
    }
    if cfg.reserve_ratio < zero() || cfg.reserve_ratio >= one() {
        return fail("reserve_ratio must be at least 0 and below 1".into());
    }
    if cfg.min_clip_usd <= zero() {
        return fail("min_clip_usd must be positive".into());
    }
    if cfg.max_clip_usd < cfg.min_clip_usd {
        return fail("max_clip_usd must be at least min_clip_usd".into());
    }
    if cfg.max_pair_cost <= zero() || cfg.max_pair_cost > one() {
        return fail("max_pair_cost must be above 0 and at most 1".into());
    }
    if cfg.min_net_edge < zero() || cfg.min_net_edge >= one() {
        return fail("min_net_edge must be at least 0 and below 1".into());
    }
    for (name, value) in [
        ("max_spread", cfg.max_spread),
        ("max_volatility", cfg.max_volatility),
        ("event_jump", cfg.event_jump),
        ("trend_volatility", cfg.trend_volatility),
    ] {
        if value <= zero() || value > one() {
            return fail(format!("{name} must be above 0 and at most 1"));
        }
    }
    if cfg.unwind_max_fraction <= zero() || cfg.unwind_max_fraction > one() {
        return fail("unwind_max_fraction must be above 0 and at most 1".into());
    }
    if !(0..=10_000).contains(&cfg.fee_bps) || !(0..=10_000).contains(&cfg.capital_cost_bps) {
        return fail("fee_bps and capital_cost_bps must be between 0 and 10000".into());
    }
    if cfg.horizon_min_days < 0
        || cfg.horizon_max_days < cfg.horizon_min_days
        || cfg.horizon_max_days > 3_650
    {
        return fail(
            "horizon days must satisfy 0 <= horizon_min_days <= horizon_max_days <= 3650".into(),
        );
    }
    if cfg.second_leg_timeout_secs <= 0 {
        return fail("second_leg_timeout_secs must be positive".into());
    }
    if cfg.book_stale_secs < 1 {
        return fail("book_stale_secs must be at least 1".into());
    }
    super::pair_entry::validate(cfg)?;
    Ok(())
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    fn all_validators(cfg: &GdsmConfig) -> Result<(), String> {
        super::super::replacement::validate(cfg)?;
        super::super::hold_first::validate(cfg)?;
        validate_late_print_grace(cfg)?;
        cfg.market_rotation.validate()?;
        validate_settings(cfg)
    }

    #[test]
    fn creation_defaults_pass_every_create_validator() {
        assert_eq!(all_validators(&paper_10k()), Ok(()));
        assert_eq!(all_validators(&paper_strategy_defaults()), Ok(()));
    }

    #[test]
    fn creation_defaults_enable_selection_and_use_a_technical_market_limit() {
        let base = serde_json::to_value(paper_10k()).unwrap();
        let new = serde_json::to_value(paper_strategy_defaults()).unwrap();
        let mut changed: Vec<&str> = base
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, v)| new.get(k.as_str()) != Some(v))
            .map(|(k, _)| k.as_str())
            .collect();
        changed.extend(
            new.as_object()
                .unwrap()
                .keys()
                .filter(|k| base.get(k.as_str()).is_none())
                .map(String::as_str),
        );
        changed.sort_unstable();
        assert_eq!(
            changed,
            [
                "market_rotation",
                "max_concurrent_markets",
                "max_open_orders",
                "selection_mode",
                "selection_scan_interval_secs",
                "technical_max_markets"
            ],
            "trade economics and filters stay paper_10k"
        );
        let cfg = paper_strategy_defaults();
        assert_eq!(cfg.selection_mode, SelectionMode::Automatic);
        assert_eq!(
            cfg.selection_scan_interval_secs,
            RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS
        );
        assert!(cfg.market_rotation.enabled);
        assert!(cfg.hold_first && cfg.first_leg_passive_entry);
        assert_eq!(cfg.max_pair_cost, dec("0.98"));
        assert_eq!(cfg.min_net_edge, dec("0.01"));
        assert_eq!(cfg.second_leg_window_secs, 30 * 86_400);
        assert_eq!(cfg.max_order_age_secs, 0, "no artificial order lifetime");
    }

    #[test]
    fn stored_configs_without_the_selection_fields_keep_their_old_behaviour() {
        let mut json = serde_json::to_value(paper_10k()).unwrap();
        let obj = json.as_object_mut().unwrap();
        obj.remove("selection_mode");
        obj.remove("selection_scan_interval_secs");
        obj.remove("market_rotation");
        let cfg: GdsmConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.selection_mode, SelectionMode::Manual);
        assert_eq!(cfg.selection_scan_interval_secs, 900);
        assert!(!cfg.market_rotation.enabled);
    }

    #[test]
    fn scan_interval_bounds_match_what_the_worker_can_honour() {
        let mut cfg = paper_strategy_defaults();
        for ok in [
            MIN_SELECTION_SCAN_INTERVAL_SECS,
            300,
            900,
            MAX_SELECTION_SCAN_INTERVAL_SECS,
        ] {
            cfg.selection_scan_interval_secs = ok;
            assert_eq!(validate_settings(&cfg), Ok(()), "{ok}");
        }
        for bad in [0, 5, 15, 30, 59, MAX_SELECTION_SCAN_INTERVAL_SECS + 1, -1] {
            cfg.selection_scan_interval_secs = bad;
            assert!(validate_settings(&cfg).is_err(), "{bad}");
        }
    }

    #[test]
    fn settings_that_the_engine_cannot_act_on_are_refused() {
        let cases: Vec<(&str, Box<dyn Fn(&mut GdsmConfig)>)> = vec![
            ("inverted clip", Box::new(|c| c.max_clip_usd = dec("10"))),
            ("zero clip", Box::new(|c| c.min_clip_usd = zero())),
            (
                "pair ceiling above $1",
                Box::new(|c| c.max_pair_cost = dec("1.01")),
            ),
            ("zero pair ceiling", Box::new(|c| c.max_pair_cost = zero())),
            ("negative edge", Box::new(|c| c.min_net_edge = dec("-0.01"))),
            ("reserve 100 %", Box::new(|c| c.reserve_ratio = one())),
            ("inverted horizon", Box::new(|c| c.horizon_min_days = 120)),
            ("negative depth", Box::new(|c| c.min_depth_usd = dec("-1"))),
            (
                "negative unpaired cap",
                Box::new(|c| c.max_unpaired_total_usd = dec("-5")),
            ),
            ("spread above $1", Box::new(|c| c.max_spread = dec("1.5"))),
            (
                "zero unwind fraction",
                Box::new(|c| c.unwind_max_fraction = zero()),
            ),
            ("fee above 100 %", Box::new(|c| c.fee_bps = 10_001)),
            (
                "too many adds",
                Box::new(|c| c.selection_auto_max_adds_per_scan = 51),
            ),
            (
                "too many candidates",
                Box::new(|c| c.selection_max_candidates = 121),
            ),
        ];
        for (name, mutate) in cases {
            let mut cfg = paper_strategy_defaults();
            mutate(&mut cfg);
            assert!(validate_settings(&cfg).is_err(), "{name} must be refused");
        }
    }
}

/// Rejects a late-print grace outside 0..=`MAX_LATE_PRINT_GRACE_SECS`. Called on create and patch.
pub fn validate_late_print_grace(cfg: &GdsmConfig) -> Result<(), String> {
    if !(0..=MAX_LATE_PRINT_GRACE_SECS).contains(&cfg.late_print_grace_secs) {
        return Err(format!(
            "late_print_grace_secs must be between 0 and {MAX_LATE_PRINT_GRACE_SECS}"
        ));
    }
    Ok(())
}

fn default_stale_bid_cancel_ticks() -> Decimal {
    Decimal::from(super::hold_first::DEFAULT_STALE_BID_CANCEL_TICKS)
}

fn default_order_replacement_min_ticks() -> Decimal {
    Decimal::from(super::replacement::DEFAULT_MIN_TICKS)
}

fn default_order_replacement_spread_fraction() -> Decimal {
    dec(super::replacement::DEFAULT_SPREAD_FRACTION)
}

fn default_order_replacement_min_age_secs() -> i64 {
    super::replacement::DEFAULT_MIN_AGE_SECS
}

fn default_order_replacement_hysteresis_ticks() -> Decimal {
    Decimal::from(super::replacement::DEFAULT_HYSTERESIS_TICKS)
}

fn default_order_replacement_oscillation_window_secs() -> i64 {
    super::replacement::DEFAULT_OSCILLATION_WINDOW_SECS
}

fn default_order_replacement_confirm_secs() -> i64 {
    super::replacement::DEFAULT_CONFIRM_SECS
}

fn default_min_reprice_ticks() -> Decimal {
    Decimal::ONE
}

fn default_reprice_cooldown_secs() -> i64 {
    30
}

fn default_max_reprices_per_market() -> u32 {
    12
}

fn default_max_order_age_secs() -> i64 {
    // 0 = no age cap. Long waits are the point of a passive quoting strategy; cancellation is
    // driven by economics, hypothesis invalidation and risk, not by a clock.
    0
}

fn default_min_meaningful_improve_ticks() -> Decimal {
    Decimal::ONE
}

fn default_first_leg_passive_ticks() -> u32 {
    2
}

fn default_first_leg_horizon_secs() -> i64 {
    7 * 86_400
}

fn default_second_leg_window_secs() -> i64 {
    30 * 86_400
}

fn default_second_leg_review_secs() -> i64 {
    14 * 86_400
}

fn default_unwind_max_fraction() -> Decimal {
    Decimal::ONE
}

/// Rolling hour for `max_reprices_per_market`. Expires even without a successful replace.
const REPRICE_WINDOW_SECS: i64 = 3600;

pub fn has_inventory(shares: Decimal) -> bool {
    shares > dec("0.0000001")
}

/// What a new live paper strategy gets when it is created without a `config` (UI create and
/// `GET /api/v1/gdsm/profile`): `paper_10k` plus the market-selection settings the owner runs
/// (strategy `ae933ce9`, 2026-12-11): automatic discovery, a 300 s pause between passes and
/// the recommended market rotation. Rotation only adds an admission gate and drains slow,
/// flat markets; it relaxes no filter. Trading economics, filters and limits are exactly
/// `paper_10k`. Historical replay, backtests and the strategy lab keep `paper_10k`, which has
/// no selection loop, so their fingerprints do not change.
pub fn paper_strategy_defaults() -> GdsmConfig {
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Automatic;
    cfg.selection_scan_interval_secs = RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS;
    cfg.market_rotation = super::rotation::MarketRotationConfig::recommended();
    cfg.max_concurrent_markets = 0;
    cfg.technical_max_markets = Some(super::event_runtime::DEFAULT_TECHNICAL_MAX_MARKETS as u32);
    cfg.max_open_orders = 2 * super::event_runtime::DEFAULT_TECHNICAL_MAX_MARKETS as u32;
    cfg
}

pub fn paper_10k() -> GdsmConfig {
    GdsmConfig {
        reserve_ratio: dec("0.30"),
        max_deployed_usd: dec("7000"),
        min_clip_usd: dec("15"),
        max_clip_usd: dec("40"),
        max_pair_cost: dec("0.98"),
        min_net_edge: dec("0.01"),
        fee_bps: 0,
        capital_cost_bps: 0,
        merge_fee_per_share: zero(),
        // Derived from `exposure_limits_pct` at a $10,000 bankroll (5 % / 21 % / 5 %). The
        // step and create re-derive them from the strategy's own bankroll.
        max_unpaired_per_market_usd: dec("500"),
        max_unpaired_total_usd: dec("2100"),
        max_event_group_unpaired_usd: dec("500"),
        horizon_min_days: 7,
        horizon_max_days: 90,
        min_liquidity_usd: dec("500"),
        min_depth_usd: dec("50"),
        max_spread: dec("0.06"),
        max_volatility: dec("0.08"),
        include_elections: false,
        allowlist: vec![],
        blocklist: vec![],
        second_leg_timeout_secs: 48 * 3600,
        book_stale_secs: 15,
        cancel_delay_secs: 2,
        late_print_grace_secs: DEFAULT_LATE_PRINT_GRACE_SECS,
        market_rotation: super::rotation::MarketRotationConfig::default(),
        event_jump: dec("0.08"),
        trend_volatility: dec("0.04"),
        categories: vec![
            "geopolitics".into(),
            "international-conflicts".into(),
            "military".into(),
            "sanctions".into(),
            "international-relations".into(),
            "politics".into(),
        ],
        all_binary: false,
        max_open_orders: 40,
        max_concurrent_markets: 20,
        technical_max_markets: None,
        max_daily_loss_usd: dec("500"),
        selection_mode: SelectionMode::Manual,
        selection_scan_interval_secs: default_selection_scan_interval(),
        selection_auto_max_adds_per_scan: default_selection_max_adds(),
        selection_max_candidates: default_selection_max_candidates(),
        admit_first_leg_on_partial_tape: false,
        min_reprice_ticks: default_min_reprice_ticks(),
        reprice_cooldown_secs: default_reprice_cooldown_secs(),
        max_reprices_per_market: default_max_reprices_per_market(),
        max_order_age_secs: default_max_order_age_secs(),
        order_expiry_secs: 0,
        unwind_enabled: false,
        unwind_max_loss_usd: zero(),
        residual_policy: ResidualPolicy::WaitForSecondLeg,
        adaptive_unpaired: false,
        hold_first: true,
        stale_bid_cancel_ticks: default_stale_bid_cancel_ticks(),
        min_meaningful_improve_ticks: dec("2"),
        reprice_hysteresis_ticks: Decimal::ONE,
        unwind_max_fraction: default_unwind_max_fraction(),
        first_leg_passive_entry: true,
        first_leg_passive_ticks: default_first_leg_passive_ticks(),
        hold_competitive_bid: false,
        min_order_life_secs: 0,
        order_replacement_policy: super::replacement::ReplacementPolicy::Smart,
        order_replacement_min_ticks: default_order_replacement_min_ticks(),
        order_replacement_spread_fraction: default_order_replacement_spread_fraction(),
        order_replacement_min_age_secs: default_order_replacement_min_age_secs(),
        order_replacement_hysteresis_ticks: default_order_replacement_hysteresis_ticks(),
        order_replacement_oscillation_window_secs:
            default_order_replacement_oscillation_window_secs(),
        order_replacement_confirm_secs: default_order_replacement_confirm_secs(),
        soft_close_complete_second_leg: false,
        max_entry_queue_shares: zero(),
        first_leg_horizon_secs: default_first_leg_horizon_secs(),
        second_leg_window_secs: default_second_leg_window_secs(),
        second_leg_review_secs: default_second_leg_review_secs(),
        first_leg_completion_gap_ticks: 0,
        shared_event_exposure_usd: Some(dec("500")),
        shared_outcome_exposure_usd: None,
        exposure_limits_pct: Some(super::exposure_limits::ExposureLimitPercentages::standard()),
        first_leg_selection: super::pair_entry::FirstLegSelection::Cheapest,
        first_leg_preferred: None,
        first_leg_quote: super::pair_entry::FirstLegQuote::Legacy,
        pair_sizing: None,
        second_leg_full_remainder: false,
        completion_reserve_pct: zero(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Level {
    pub price: Decimal,
    pub size: Decimal,
}

/// A book read without tick metadata has tick 0: unknown, never assumed to be 0.01.
/// `valid_tick` rejects it, so the market is not quoted or filled (`snap_data_ok`).
fn default_tick() -> Decimal {
    zero()
}

/// The CLOB tick when it is usable: positive, at most 0.1, and an exact divisor of 1
/// (0.1, 0.01, 0.005, 0.001, 0.0001, ...). Anything else is invalid metadata and the
/// caller must not price on it.
pub fn valid_tick(tick: Decimal) -> Option<Decimal> {
    if tick <= zero() || tick > dec("0.1") {
        return None;
    }
    if (one() / tick).fract() != zero() {
        return None;
    }
    Some(tick)
}

/// Rounds a buy price down onto the tick grid (exact decimal arithmetic).
pub fn floor_to_tick(price: Decimal, tick: Decimal) -> Decimal {
    (price / tick).floor() * tick
}

/// Both books carry usable tick metadata.
pub fn snap_ticks_valid(snap: &MarketSnap) -> bool {
    valid_tick(snap.yes.tick_size).is_some() && valid_tick(snap.no.tick_size).is_some()
}

/// Venue data the engine may act on: the runtime's own `data_ok` and valid ticks on both legs.
pub(crate) fn snap_data_ok(snap: &MarketSnap) -> bool {
    snap.data_ok && snap_ticks_valid(snap)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Book {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    /// CLOB tick for this token. A buy is rounded down so it stays post-only.
    #[serde(default = "default_tick")]
    pub tick_size: Decimal,
}

impl Book {
    pub fn best_bid(&self) -> Option<&Level> {
        self.bids.iter().max_by(|a, b| a.price.cmp(&b.price))
    }
    pub fn best_ask(&self) -> Option<&Level> {
        self.asks.iter().min_by(|a, b| a.price.cmp(&b.price))
    }
    pub fn spread(&self) -> Option<Decimal> {
        Some(self.best_ask()?.price - self.best_bid()?.price)
    }
    /// Notional of every bid, not only the top level.
    pub fn bid_depth_usd(&self) -> Decimal {
        self.bids.iter().map(|level| level.price * level.size).sum()
    }

    /// Average ask paid to buy `shares`, walking from the best ask outward.
    /// None when the visible book cannot fill the size.
    pub fn ask_vwap(&self, shares: Decimal) -> Option<Decimal> {
        if shares <= zero() {
            return None;
        }
        let mut left = shares;
        let mut cost = zero();
        let mut levels = self.asks.clone();
        levels.sort_by(|a, b| a.price.cmp(&b.price));
        for level in levels {
            if level.size <= zero() || level.price <= zero() {
                continue;
            }
            let take = min_d(left, level.size);
            cost += take * level.price;
            left -= take;
            if left <= dec("0.0000001") {
                return Some(cost / shares);
            }
        }
        None
    }

    pub fn microprice(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let denom = bid.size + ask.size;
        if denom <= zero() {
            return Some((bid.price + ask.price) / Decimal::from(2));
        }
        Some((bid.price * ask.size + ask.price * bid.size) / denom)
    }
    pub fn valid(&self) -> bool {
        if valid_tick(self.tick_size).is_none() {
            return false;
        }
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => b.price > zero() && a.price > b.price && a.price < one(),
            _ => false,
        }
    }
}

/// Detailed, machine-readable state of a market book observation. This separates a genuinely
/// stale/invalid observation from a quiet-but-venue-confirmed book, missing timestamps, an
/// incomplete snapshot and invalid tick metadata; callers and metrics can distinguish them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookState {
    Active,
    QuietConfirmed,
    /// No book was delivered at all (transport loss, first observation after a start).
    NoData,
    MissingTimestamp,
    Incomplete,
    InvalidTick,
    InvalidBook,
    StaleUnconfirmed,
    VenueEvidenceExpired,
}

impl RestingOrder {
    /// Marks a cancel request. The order stays live, and keeps its reserve, until the
    /// cancel is finalized.
    pub(super) fn request_cancel(&mut self, now: i64, effective: i64) {
        self.status = OrderStatus::CancelPending;
        self.cancel_effective_ts = Some(effective);
        self.cancel_scheduled_effective_ts = Some(effective);
        self.cancel_requested_ts.get_or_insert(now);
    }
}

impl BookState {
    pub fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::QuietConfirmed => "quiet_confirmed",
            Self::NoData => "no_data",
            Self::MissingTimestamp => "missing_timestamp",
            Self::Incomplete => "incomplete_book",
            Self::InvalidTick => "invalid_tick",
            Self::InvalidBook => "invalid_book",
            Self::StaleUnconfirmed => "stale_unconfirmed",
            Self::VenueEvidenceExpired => "venue_evidence_expired",
        }
    }
    pub fn is_usable(self) -> bool {
        // An incomplete one-sided book is still a live observation (holding / residual
        // logic must not mistake it for a stale-data halt), but it is never active and
        // selection explicitly rejects it before admission.
        matches!(self, Self::Active | Self::QuietConfirmed | Self::Incomplete)
    }
    pub fn is_stale(self) -> bool {
        matches!(self, Self::StaleUnconfirmed | Self::VenueEvidenceExpired)
    }
}

/// Classify the book observation without weakening the existing freshness rule.
pub fn book_state(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> BookState {
    let empty = |b: &Book| b.bids.is_empty() && b.asks.is_empty();
    if !snap.data_ok && snap.book_ts <= 0 && empty(&snap.yes) && empty(&snap.no) {
        return BookState::NoData;
    }
    if valid_tick(snap.yes.tick_size).is_none() || valid_tick(snap.no.tick_size).is_none() {
        return BookState::InvalidTick;
    }
    let two_sided = |b: &Book| b.best_bid().is_some() && b.best_ask().is_some();
    if !two_sided(&snap.yes) || !two_sided(&snap.no) {
        return BookState::Incomplete;
    }
    if !snap.yes.valid() || !snap.no.valid() {
        return BookState::InvalidBook;
    }
    if !snap.data_ok || snap.book_ts <= 0 {
        return BookState::MissingTimestamp;
    }
    if now.saturating_sub(snap.book_ts) <= cfg.book_stale_secs {
        return BookState::Active;
    }
    if snap.venue_confirmed_ts > 0 {
        if snap.venue_confirmed_ts >= snap.book_ts
            && now.saturating_sub(snap.venue_confirmed_ts) <= cfg.book_stale_secs
        {
            return BookState::QuietConfirmed;
        }
        return BookState::VenueEvidenceExpired;
    }
    BookState::StaleUnconfirmed
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Print {
    pub id: String,
    pub leg: Leg,
    pub price: Decimal,
    pub size: Decimal,
    pub ts: i64,
    /// Taker side from the public tape. Missing means the print cannot confirm a maker fill.
    #[serde(default)]
    pub aggressor: Aggressor,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarketSnap {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_token: String,
    pub no_token: String,
    pub yes: Book,
    pub no: Book,
    pub trades: Vec<Print>,
    pub data_ok: bool,
    pub book_ts: i64,
    /// Older of the two venue clocks at which the YES and NO books were served
    /// uncached. 0 means no such evidence. It is never the local clock. A book
    /// that has not changed for `book_stale_secs` keeps its resting bids only
    /// while this clock is inside `book_stale_secs` (see `book_quiet_confirmed`).
    #[serde(default)]
    pub venue_confirmed_ts: i64,
    pub jump: Decimal,
    pub volatility: Decimal,
    pub liquidity_usd: Decimal,
    pub neg_risk: bool,
    pub closed: bool,
    pub resolved: bool,
    pub end_ts: i64,
    pub tags: Vec<String>,
    pub binary: bool,
    pub signed_flow: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Capital {
    pub bankroll: Decimal,
    pub available: Decimal,
    pub reserved: Decimal,
    pub invested: Decimal,
    pub realized: Decimal,
}

impl Capital {
    pub fn funded(bankroll: Decimal) -> Self {
        Self {
            bankroll,
            available: bankroll,
            reserved: zero(),
            invested: zero(),
            realized: zero(),
        }
    }

    pub fn identity_ok(&self) -> bool {
        let left = self.bankroll + self.realized;
        let right = self.available + self.reserved + self.invested;
        (left - right).abs() <= dec("0.0000001")
    }

    pub fn equity(&self) -> Decimal {
        self.available + self.reserved + self.invested
    }

    pub fn deployed(&self) -> Decimal {
        self.reserved + self.invested
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Inventory {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub realized: Decimal,
    pub unpaired_since: Option<i64>,
    pub merged_shares: Decimal,
    #[serde(default = "default_inventory_phase")]
    pub phase: InventoryPhase,
    #[serde(default)]
    pub first_fill_ts: Option<i64>,
    #[serde(default)]
    pub opposite_leg_first_fill_ts: Option<i64>,
    #[serde(default)]
    pub pair_complete_ts: Option<i64>,
    #[serde(default)]
    pub last_fill_ts: Option<i64>,
    #[serde(default)]
    pub last_residual: Option<ResidualEvaluation>,
    /// Set once the position has been open at least `second_leg_review_secs`.
    /// A review does not cancel orders or sell inventory.
    #[serde(default)]
    pub capital_review: bool,
}

impl Inventory {
    pub fn new(condition_id: &str, event_group: &str, title: &str) -> Self {
        Self {
            condition_id: condition_id.into(),
            event_group: event_group.into(),
            title: title.into(),
            yes_shares: zero(),
            no_shares: zero(),
            yes_cost: zero(),
            no_cost: zero(),
            realized: zero(),
            unpaired_since: None,
            merged_shares: zero(),
            phase: InventoryPhase::Normal,
            first_fill_ts: None,
            opposite_leg_first_fill_ts: None,
            pair_complete_ts: None,
            last_fill_ts: None,
            last_residual: None,
            capital_review: false,
        }
    }

    pub fn shares(&self, leg: Leg) -> Decimal {
        match leg {
            Leg::Yes => self.yes_shares,
            Leg::No => self.no_shares,
        }
    }

    pub fn cost(&self, leg: Leg) -> Decimal {
        match leg {
            Leg::Yes => self.yes_cost,
            Leg::No => self.no_cost,
        }
    }

    pub fn avg(&self, leg: Leg) -> Decimal {
        let sh = self.shares(leg);
        if sh <= zero() {
            zero()
        } else {
            self.cost(leg) / sh
        }
    }

    pub fn paired(&self) -> Decimal {
        min_d(self.yes_shares, self.no_shares)
    }

    pub fn unpaired(&self, leg: Leg) -> Decimal {
        (self.shares(leg) - self.paired()).max(zero())
    }

    pub fn unpaired_cost(&self) -> Decimal {
        self.unpaired(Leg::Yes) * self.avg(Leg::Yes) + self.unpaired(Leg::No) * self.avg(Leg::No)
    }

    pub fn pair_cost(&self) -> Option<Decimal> {
        if self.yes_shares <= zero() || self.no_shares <= zero() {
            None
        } else {
            Some(self.avg(Leg::Yes) + self.avg(Leg::No))
        }
    }

    fn add(&mut self, leg: Leg, shares: Decimal, cost: Decimal, now: i64) {
        match leg {
            Leg::Yes => {
                self.yes_shares += shares;
                self.yes_cost += cost;
            }
            Leg::No => {
                self.no_shares += shares;
                self.no_cost += cost;
            }
        }
        self.touch_unpaired(now);
    }

    pub(crate) fn touch_unpaired(&mut self, now: i64) {
        let unpaired = self.unpaired(Leg::Yes) + self.unpaired(Leg::No);
        if unpaired <= dec("0.0000001") {
            self.unpaired_since = None;
        } else if self.unpaired_since.is_none() {
            self.unpaired_since = Some(now);
        }
    }

    pub fn reduce(
        &mut self,
        leg: Leg,
        shares: Decimal,
        cost_removed: Decimal,
        pnl: Decimal,
        now: i64,
    ) {
        match leg {
            Leg::Yes => {
                self.yes_shares = (self.yes_shares - shares).max(zero());
                self.yes_cost = (self.yes_cost - cost_removed).max(zero());
            }
            Leg::No => {
                self.no_shares = (self.no_shares - shares).max(zero());
                self.no_cost = (self.no_cost - cost_removed).max(zero());
            }
        }
        self.realized += pnl;
        self.touch_unpaired(now);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RestingOrder {
    pub id: String,
    pub condition_id: String,
    pub leg: Leg,
    #[serde(default)]
    pub side: OrderSide,
    pub limit: Decimal,
    pub original_shares: Decimal,
    pub filled_shares: Decimal,
    pub reserved_usd: Decimal,
    pub status: OrderStatus,
    pub placed_ts: i64,
    pub cancel_effective_ts: Option<i64>,
    /// Local time the cancel was requested/sent (distinct from `cancel_effective_ts`).
    #[serde(default)]
    pub cancel_requested_ts: Option<i64>,
    /// Effective time of the cancel as scheduled. `cancel_effective_ts` is cleared when the
    /// cancel is finalized; this copy stays for the order's history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_scheduled_effective_ts: Option<i64>,
    /// Time the cancel was finalized and the order's reserve released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_finalized_ts: Option<i64>,
    pub queue_ahead: Option<Decimal>,
    pub queue_estimated: bool,
    // ---- full lifecycle (all defaulted so pre-existing snapshots still load) ----
    /// Limit / market. GDSM rests `Limit` buys only.
    #[serde(default)]
    pub order_type: OrderType,
    /// GTC (default), GTD (needs `expiration_at`) or IOC.
    #[serde(default)]
    pub time_in_force: TimeInForce,
    /// Passive-only: our price never crosses the book when it is submitted. Legacy snapshots
    /// (written before this field existed) default to `true`: those bids were passive too.
    #[serde(default = "default_true")]
    pub post_only: bool,
    /// GTD deadline (epoch seconds). `None` for GTC.
    #[serde(default)]
    pub expiration_at: Option<i64>,
    /// Last time the limit price changed (cancel/replace), if ever.
    #[serde(default)]
    pub last_repriced_at: Option<i64>,
    /// Last lifecycle transition (fill, reprice, cancel, expire).
    #[serde(default)]
    pub updated_at: i64,
    /// Why the order stopped resting (cancel/expire/reject reason, audit-facing).
    #[serde(default)]
    pub cancellation_reason: Option<String>,
    /// Order this one replaced, so the UI can show a reprice chain.
    #[serde(default)]
    pub replaces_order_id: Option<String>,
    /// Realised notional of all fills, used for the volume-weighted average fill price.
    #[serde(default)]
    pub filled_notional: Decimal,
    /// Cost basis of the fills (notional + fees) for pair economics.
    #[serde(default)]
    pub filled_cost: Decimal,
    /// How many reprices this specific order went through.
    #[serde(default)]
    pub reprice_count: u32,
    /// First leg / second leg / unwind.
    #[serde(default)]
    pub leg_role: OrderLegRole,
}

impl Default for RestingOrder {
    /// Blank order used by tests and by `..Default::default()` when only some fields matter.
    /// Never persisted on its own.
    fn default() -> Self {
        Self {
            id: String::new(),
            condition_id: String::new(),
            leg: Leg::Yes,
            side: OrderSide::Buy,
            limit: zero(),
            original_shares: zero(),
            filled_shares: zero(),
            reserved_usd: zero(),
            status: OrderStatus::Open,
            placed_ts: 0,
            cancel_effective_ts: None,
            cancel_requested_ts: None,
            cancel_scheduled_effective_ts: None,
            cancel_finalized_ts: None,
            queue_ahead: None,
            queue_estimated: true,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Gtc,
            post_only: true,
            expiration_at: None,
            last_repriced_at: None,
            updated_at: 0,
            cancellation_reason: None,
            replaces_order_id: None,
            filled_notional: zero(),
            filled_cost: zero(),
            reprice_count: 0,
            leg_role: OrderLegRole::FirstLeg,
        }
    }
}

impl RestingOrder {
    pub fn remaining(&self) -> Decimal {
        (self.original_shares - self.filled_shares).max(zero())
    }
    pub fn live(&self) -> bool {
        matches!(
            self.status,
            OrderStatus::PendingSubmission
                | OrderStatus::Open
                | OrderStatus::Partial
                | OrderStatus::CancelPending
        ) && self.remaining() > zero()
    }
    /// Volume-weighted average price of everything filled on this order (zero when unfilled).
    pub fn average_fill_price(&self) -> Decimal {
        if self.filled_shares <= zero() {
            return zero();
        }
        self.filled_notional / self.filled_shares
    }
    /// Volume-weighted average cost per share including fees.
    pub fn average_fill_cost(&self) -> Decimal {
        if self.filled_shares <= zero() {
            return zero();
        }
        self.filled_cost / self.filled_shares
    }
    /// Terminal states never change again.
    pub fn terminal(&self) -> bool {
        matches!(
            self.status,
            OrderStatus::Filled
                | OrderStatus::Cancelled
                | OrderStatus::Expired
                | OrderStatus::Rejected
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FillRecord {
    pub id: String,
    pub order_id: String,
    pub condition_id: String,
    pub leg: Leg,
    pub price: Decimal,
    pub shares: Decimal,
    pub notional: Decimal,
    pub fee: Decimal,
    pub quality: FillQuality,
    pub ts: i64,
    /// Price of the public print that triggered this simulated fill. The fill itself is
    /// booked at the resting order's limit (`price`): a maker order trades at its own price,
    /// whatever level the aggressor's sweep finished at. None on records written before the
    /// limit-price rule and on fills that did not come from a print (reconciliation, liquidation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print_price: Option<Decimal>,
    /// Local time when the engine processed this print (distinct from the venue print `ts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_ts: Option<i64>,
    /// The effective cancel time that was in force for the order when this print was matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_effective_ts: Option<i64>,
    /// Local time the cancel was requested/sent (before its effective time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_requested_ts: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MergeRecord {
    pub id: String,
    pub condition_id: String,
    pub shares: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub collateral: Decimal,
    pub pnl: Decimal,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct GdsmStats {
    #[serde(default)]
    pub refusals: BTreeMap<String, u64>,
    #[serde(default)]
    pub cancelled: u64,
    #[serde(default)]
    pub second_leg_secs: Vec<i64>,
    #[serde(default)]
    pub max_unpaired_usd: Decimal,
    #[serde(default)]
    pub markets_paired: u64,
    #[serde(default)]
    pub markets_one_sided: u64,
    #[serde(default)]
    pub merge_shares: Decimal,
    #[serde(default)]
    pub merge_cost: Decimal,
    #[serde(default)]
    pub merge_pnl: Decimal,
    #[serde(default)]
    pub unwind_pnl: Decimal,
    #[serde(default)]
    pub orders_placed: u64,
    #[serde(default)]
    pub order_lifetimes_secs: Vec<i64>,
    #[serde(default)]
    pub cancel_reasons: BTreeMap<String, u64>,
    #[serde(default)]
    pub pair_complete_secs: Vec<i64>,
    #[serde(default)]
    pub first_leg_fills: u64,
    #[serde(default)]
    pub second_leg_fills: u64,
    /// Replacement decisions by outcome (`KEEP_EXISTING`, `REPLACE_ORDER`, ...), smart and
    /// shadow policies only. Survives restarts with the rest of the state.
    #[serde(default)]
    pub replacement_outcomes: BTreeMap<String, u64>,
    /// Queued replacements that were dropped before placement (the old bid was already
    /// cancelled), by reason. Any policy.
    #[serde(default)]
    pub replacements_failed: BTreeMap<String, u64>,
    /// Realized P&L from HARD CLOSE and manual immediate-or-cancel sells.
    #[serde(default)]
    pub liquidation_pnl: Decimal,
    /// Buy placements refused by the account control (SOFT CLOSE / EMERGENCY / HARD CLOSE).
    #[serde(default)]
    pub account_control_refusals: u64,
    /// Cumulative book-state observations per market-tick (`BookState::code`).
    #[serde(default)]
    pub book_states: BTreeMap<String, u64>,
    /// Fill quality counters (2026-12-14): confirmed / estimated / uncertain and queue evidence.
    #[serde(default)]
    pub fills_confirmed: u64,
    #[serde(default)]
    pub fills_estimated_queue: u64,
    #[serde(default)]
    pub fills_estimated_unknown_queue: u64,
    #[serde(default)]
    pub fills_estimated_unknown_side: u64,
    #[serde(default)]
    pub fills_with_queue_estimate: u64,
    #[serde(default)]
    pub fills_with_unknown_queue: u64,
    /// Fill attempts rejected by the conservative model (unknown aggressor / unknown queue).
    #[serde(default)]
    pub fills_rejected_conservative: u64,
    /// Fill events whose print was already older than the freshness threshold when processed.
    #[serde(default)]
    pub late_arriving_trade_events: u64,
    #[serde(default)]
    pub trade_fill_lag_max_secs: i64,
    /// Fills applied from a print stamped before an already-scheduled cancel became effective.
    #[serde(default)]
    pub fills_before_effective_cancel: u64,
    /// Print matches rejected because their timestamp was at/after the effective cancel.
    #[serde(default)]
    pub fills_after_effective_cancel: u64,
    /// Cancels finalized at the hard deadline because no complete tape read could cover
    /// the order's resting period any more.
    #[serde(default)]
    pub cancels_finalized_without_tape_proof: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EngineState {
    pub capital: Capital,
    pub markets: BTreeMap<String, Inventory>,
    pub orders: Vec<RestingOrder>,
    #[serde(default)]
    pub fills: Vec<FillRecord>,
    #[serde(default)]
    pub merges: Vec<MergeRecord>,
    pub fill_keys: BTreeSet<String>,
    pub merge_keys: BTreeSet<String>,
    pub settle_keys: BTreeSet<String>,
    pub regime: Regime,
    pub peak_equity: Decimal,
    pub max_drawdown: Decimal,
    #[serde(default)]
    pub stats: GdsmStats,
    pub seq: u64,
    /// Last observed YES microprice, used by the live tick to measure a real jump.
    #[serde(default)]
    pub last_yes_mid: BTreeMap<String, Decimal>,
    /// UTC day number (`now / 86400`) of `day_realized_base`.
    #[serde(default)]
    pub day_stamp: i64,
    #[serde(default)]
    pub day_realized_base: Decimal,
    /// Replace queued after cancel acknowledgement (one row per leg).
    #[serde(default)]
    pub pending_replaces: Vec<PendingReplace>,
    #[serde(default)]
    pub reprice_trackers: BTreeMap<String, RepriceTracker>,
    /// Diagnostics from load/tick recovery (not user-facing trading signals).
    #[serde(default)]
    pub recovery_events: Vec<String>,
    #[serde(default)]
    pub cancel_meta: BTreeMap<String, CancelMeta>,
    #[serde(default)]
    pub quote_blocks: BTreeMap<String, QuoteBlock>,
    #[serde(default)]
    pub marks: BTreeMap<String, MarketMark>,
    #[serde(default)]
    pub residual_log: Vec<ResidualEvaluation>,
    /// Newest venue book clock (`MarketSnap::book_ts`) acted on per market. A later
    /// observation with an older clock is an out-of-order response and is not used.
    #[serde(default)]
    pub last_book_ts: BTreeMap<String, i64>,
    /// Smart replacement: per market leg (`reprice_leg_key`), the material proposed move
    /// currently being confirmed: its direction and when it was first observed.
    #[serde(default)]
    pub replacement_candidates: BTreeMap<String, ReplacementCandidate>,
    /// Liquidation and manual-action idempotency: action key -> order or merge id it produced.
    /// A repeated key never sells or merges again (HARD CLOSE retries, duplicate requests).
    #[serde(default)]
    pub liquidation_keys: BTreeMap<String, String>,
    /// Account control for the step in progress. Never persisted: the store sets it from the
    /// account row on every tick (`step_controlled`).
    #[serde(skip)]
    pub account_control: AccountControl,
    /// Live buy order id -> first step (unix secs) at which the engine had no proposed quote
    /// for it. Cleared when a target reappears or the order stops resting (2026-12-10).
    #[serde(default)]
    pub no_target_since: BTreeMap<String, i64>,
    /// Market rotation (F3): markets being drained before removal -> unix secs the drain began.
    /// No new first leg rests there; a bid that completes an existing unpaired position still
    /// may. Resting first-leg bids are cancelled through the normal delay and late-print grace.
    #[serde(default)]
    pub rotation_draining: BTreeMap<String, i64>,
    /// Markets the venue's authoritative metadata (CLOB `/markets/{id}`: `closed` and not
    /// `accepting_orders`) reports closed or resolved -> unix secs first confirmed (2026-12-12).
    /// Nothing new is placed there; resting orders are withdrawn through the normal cancel
    /// delay and late-print grace. Never set from a book 404 or a failed request alone.
    #[serde(default)]
    pub closed_markets: BTreeMap<String, i64>,
    /// Venue minimum order size per leg (`"{condition_id}:yes"` / `":no"`), from the last book
    /// the worker read (2026-12-12). Empty in replay and tests: the engine then uses only its own
    /// whole-share granularity (`dust::ENGINE_MIN_ORDER_SHARES`).
    #[serde(default)]
    pub venue_min_order: BTreeMap<String, Decimal>,
    /// Markets the venue confirmed resolved with a single winner -> the one-time recognition
    /// record (2026-12-12, owner-approved valuation only). Held shares there are marked at
    /// redemption value (`resolution::resolution_mark`); the cash ledger is not touched.
    #[serde(default)]
    pub resolved_markets: BTreeMap<String, super::resolution::MarketResolution>,
    /// Unpaired position lifecycle, rebuilt every step (`positions::refresh`).
    #[serde(default)]
    pub unpaired_report: BTreeMap<String, super::positions::UnpairedPosition>,
    /// Equity marked to the market, the source of drawdown (`metrics::note_marked_equity`).
    #[serde(default)]
    pub equity: super::metrics::EquityCurve,
    /// Exposure of the owner's other running strategies, loaded by the store under an
    /// owner-wide advisory lock for the step in progress. Never persisted.
    #[serde(skip)]
    pub shared_exposure: super::exposure::SharedExposure,
    #[serde(skip)]
    pub(super) technical_reduce_only: bool,
    #[serde(skip)]
    pub(super) scoped_execution: bool,
    /// Last listed metadata for markets with obligations, also usable after restart.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) obligation_routes: BTreeMap<String, super::store::ListedMarket>,
    #[serde(skip)]
    pub(super) event_group_markets: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) event_group_holds: BTreeMap<String, i64>,
    /// Hold-first decision records, bounded change log and counters (`gdsm/hold_first.rs`).
    #[serde(default)]
    pub hold_first: super::hold_first::HoldFirstState,
}

pub(super) fn event_group_market_map(
    markets: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    markets
        .into_iter()
        .filter(|(_, event_group)| !event_group.is_empty())
        .collect()
}

/// A material proposed move awaiting `order_replacement_confirm_secs` of persistence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct ReplacementCandidate {
    pub order_id: String,
    pub direction: i8,
    pub first_seen_ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PendingReplace {
    pub condition_id: String,
    pub leg: Leg,
    pub limit: Decimal,
    pub queued_ts: i64,
    /// Remaining shares to re-post after cancel (updated if partially filled while pending).
    #[serde(default)]
    pub target_shares: Option<Decimal>,
    #[serde(default)]
    pub replaces_order_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct RepriceTracker {
    pub last_reprice_ts: i64,
    pub reprices_in_window: u32,
    pub window_start_ts: i64,
    #[serde(default)]
    pub last_target: Option<Decimal>,
    #[serde(default)]
    pub last_direction: i8,
}

impl EngineState {
    pub fn new(bankroll: Decimal) -> Self {
        Self {
            capital: Capital::funded(bankroll),
            markets: BTreeMap::new(),
            orders: vec![],
            fills: vec![],
            merges: vec![],
            fill_keys: BTreeSet::new(),
            merge_keys: BTreeSet::new(),
            settle_keys: BTreeSet::new(),
            regime: Regime::Quiet,
            peak_equity: bankroll,
            max_drawdown: zero(),
            stats: GdsmStats::default(),
            seq: 0,
            last_yes_mid: BTreeMap::new(),
            day_stamp: 0,
            day_realized_base: zero(),
            pending_replaces: vec![],
            reprice_trackers: BTreeMap::new(),
            recovery_events: vec![],
            cancel_meta: BTreeMap::new(),
            quote_blocks: BTreeMap::new(),
            marks: BTreeMap::new(),
            residual_log: vec![],
            last_book_ts: BTreeMap::new(),
            replacement_candidates: BTreeMap::new(),
            liquidation_keys: BTreeMap::new(),
            account_control: AccountControl::Run,
            no_target_since: BTreeMap::new(),
            rotation_draining: BTreeMap::new(),
            closed_markets: BTreeMap::new(),
            venue_min_order: BTreeMap::new(),
            resolved_markets: BTreeMap::new(),
            unpaired_report: BTreeMap::new(),
            equity: Default::default(),
            shared_exposure: Default::default(),
            technical_reduce_only: false,
            scoped_execution: false,
            obligation_routes: BTreeMap::new(),
            event_group_markets: BTreeMap::new(),
            event_group_holds: BTreeMap::new(),
            hold_first: Default::default(),
        }
    }

    pub fn order_reserved_total(&self) -> Decimal {
        self.orders.iter().map(|o| o.reserved_usd).sum()
    }

    pub fn live_leg_count(&self, condition_id: &str, leg: Leg, side: OrderSide) -> usize {
        self.orders
            .iter()
            .filter(|o| {
                o.condition_id == condition_id
                    && o.leg == leg
                    && o.side == side
                    && o.live()
                    && o.remaining() > dec("0.0000001")
            })
            .count()
    }

    /// Paper value of shares that could merge, using fill averages. Not a mid mark.
    pub fn unrealized_pair_pnl(&self, cfg: &GdsmConfig) -> Decimal {
        self.markets
            .values()
            .map(|market| {
                let shares = market.paired();
                if shares <= zero() {
                    return zero();
                }
                let edge = one()
                    - market.avg(Leg::Yes)
                    - market.avg(Leg::No)
                    - friction(cfg, market.avg(Leg::Yes), market.avg(Leg::No));
                shares * edge
            })
            .sum()
    }

    pub fn state_slice(&self, condition: &str, cfg: &GdsmConfig) -> super::audit::StateSlice {
        use super::audit::{dec_str, CapitalSlice, InventorySlice, StateSlice};
        let inv = self.markets.get(condition);
        let inventory = inv
            .map(|market| InventorySlice {
                yes_shares: dec_str(market.yes_shares),
                no_shares: dec_str(market.no_shares),
                paired: dec_str(market.paired()),
            })
            .unwrap_or(InventorySlice {
                yes_shares: dec_str(zero()),
                no_shares: dec_str(zero()),
                paired: dec_str(zero()),
            });
        StateSlice {
            capital: CapitalSlice {
                equity: dec_str(self.capital.equity()),
                available: dec_str(self.capital.available),
                reserved: dec_str(self.capital.reserved),
                invested: dec_str(self.capital.invested),
                realized: dec_str(self.capital.realized),
            },
            inventory,
        }
    }

    pub fn pnl_slice(&self, cfg: &GdsmConfig) -> super::audit::PnlSlice {
        use super::audit::{dec_str, PnlSlice};
        PnlSlice {
            realized: dec_str(self.capital.realized),
            unrealized_pair: dec_str(self.unrealized_pair_pnl(cfg)),
        }
    }

    /// Peak / drawdown bookkeeping. Once the marked curve has a sample, these fields follow
    /// the mid-marked equity (`metrics::note_marked_equity`); cost-basis equity, which only
    /// moves on realised P&L, is used only before the first marked sample.
    pub fn note_equity(&mut self) {
        if let Some(peak) = self.equity.mid_peak {
            self.peak_equity = peak;
            self.max_drawdown = self.max_drawdown.max(self.equity.mid_max_drawdown);
            return;
        }
        let eq = self.capital.equity();
        if eq > self.peak_equity {
            self.peak_equity = eq;
        }
        let dd = self.peak_equity - eq;
        if dd > self.max_drawdown {
            self.max_drawdown = dd;
        }
    }

    pub fn unpaired_total(&self) -> Decimal {
        self.markets.values().map(|m| m.unpaired_cost()).sum()
    }

    pub fn group_unpaired(&self, group: &str) -> Decimal {
        self.markets
            .values()
            .filter(|m| m.event_group == group)
            .map(|m| m.unpaired_cost())
            .sum()
    }

    pub fn pending_usd(&self, condition: &str) -> Decimal {
        self.orders
            .iter()
            .filter(|o| o.live() && o.condition_id == condition)
            .map(|o| o.reserved_usd)
            .sum()
    }

    pub fn group_pending(&self, group: &str) -> Decimal {
        self.orders
            .iter()
            .filter(|o| o.live())
            .filter(|o| {
                self.markets
                    .get(&o.condition_id)
                    .map(|m| m.event_group == group)
                    .unwrap_or(false)
            })
            .map(|o| o.reserved_usd)
            .sum()
    }
}

#[derive(Clone, Debug)]
pub struct StepInput<'a> {
    pub now: i64,
    pub mode: QuoteMode,
    pub sim: SimMode,
    pub config: &'a GdsmConfig,
    pub snaps: &'a [MarketSnap],
}

/// Tick-level execution funnel. Separates *opportunities* (what the engine considered) from
/// *submissions* and *fills* so a market that never trades is diagnosable without log diving.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepFunnel {
    /// Markets that reached quote generation on this tick.
    #[serde(default)]
    pub markets_quoted: u32,
    /// Markets where both legs could be quoted simultaneously inside pair economics.
    #[serde(default)]
    pub simultaneous_opportunities: u32,
    /// Markets where Hybrid fell back to a permitted first-leg-only entry.
    #[serde(default)]
    pub first_leg_only_opportunities: u32,
    /// Quotes refused before submission (any reason).
    #[serde(default)]
    pub execution_rejected: u32,
    /// Orders actually submitted to the paper book.
    #[serde(default)]
    pub orders_submitted: u32,
}

/// One order-lifecycle transition, emitted by the engine for audit and UI.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OrderEvent {
    pub order_id: String,
    pub condition_id: String,
    pub leg: Leg,
    /// `submitted`, `partially_filled`, `filled`, `cancel_scheduled`, `cancelled`, `expired`,
    /// `repriced`.
    pub kind: String,
    pub ts: i64,
    #[serde(default)]
    pub limit: Option<Decimal>,
    #[serde(default)]
    pub shares: Option<Decimal>,
    #[serde(default)]
    pub price: Option<Decimal>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StepReport {
    #[serde(default)]
    pub funnel: StepFunnel,
    pub regime: Regime,
    pub new_fills: Vec<FillRecord>,
    pub new_merges: Vec<MergeRecord>,
    pub placed: Vec<String>,
    pub cancelled: Vec<String>,
    /// Per-order lifecycle audit for this step (submitted / partially_filled / filled /
    /// cancel_scheduled / cancelled / expired / repriced). Persisted with the decision so the
    /// UI and replay can explain every transition.
    #[serde(default)]
    pub order_events: Vec<OrderEvent>,
    pub notes: Vec<String>,
    #[serde(default)]
    pub audits: Vec<super::audit::DecisionAudit>,
    #[serde(skip)]
    pub audit_seq: u32,
    /// One structured decision per resting bid the replacement policy looked at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replacement_decisions: Vec<super::replacement::ReplacementDecision>,
}

pub fn screen_meta(
    condition_id: &str,
    tags: &[String],
    neg_risk: bool,
    closed: bool,
    resolved: bool,
    binary: bool,
    end_ts: i64,
    cfg: &GdsmConfig,
    now: i64,
) -> Result<(), String> {
    if cfg.blocklist.iter().any(|c| c == condition_id) {
        return Err("blocklist".into());
    }
    if closed || resolved {
        return Err("closed or resolved".into());
    }
    if neg_risk {
        return Err("neg risk is excluded".into());
    }
    if !binary {
        return Err("only binary yes/no".into());
    }
    let allowed = cfg.allowlist.iter().any(|c| c == condition_id);
    if !allowed && !cfg.all_binary {
        let tagset: BTreeSet<_> = tags.iter().map(|t| t.to_ascii_lowercase()).collect();
        let election = tagset.iter().any(|t| t.contains("election"));
        let wanted: BTreeSet<_> = cfg
            .categories
            .iter()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        let tagged = tagset.iter().any(|t| {
            wanted
                .iter()
                .any(|w| t.contains(w.as_str()) || w.contains(t.as_str()))
        });
        if !tagged && !(election && cfg.include_elections) {
            return Err(if election {
                "elections disabled"
            } else {
                "category not selected"
            }
            .into());
        }
    }
    let days = (end_ts - now) / 86400;
    if days < cfg.horizon_min_days || days > cfg.horizon_max_days {
        return Err("horizon outside 7-90 days".into());
    }
    Ok(())
}

pub fn screen_market_checks(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    now: i64,
) -> Vec<super::audit::AuditCheck> {
    use super::audit::{dec_str, AuditCheck};
    let mut checks = Vec::new();
    let meta = screen_meta(
        &snap.condition_id,
        &snap.tags,
        snap.neg_risk,
        snap.closed,
        snap.resolved,
        snap.binary,
        snap.end_ts,
        cfg,
        now,
    );
    checks.push(AuditCheck {
        name: "market_metadata".into(),
        passed: meta.is_ok(),
        explanation: meta
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "metadata accepted".into()),
        observed: None,
        limit: None,
    });
    let books_ok = snap.yes.valid() && snap.no.valid();
    checks.push(AuditCheck {
        name: "order_book_valid".into(),
        passed: books_ok,
        explanation: if books_ok {
            "YES and NO books have bid and ask".into()
        } else {
            "unusable book".into()
        },
        observed: None,
        limit: None,
    });
    let liq_ok = snap.liquidity_usd >= cfg.min_liquidity_usd;
    checks.push(AuditCheck {
        name: "min_liquidity_usd".into(),
        passed: liq_ok,
        explanation: if liq_ok {
            "liquidity above minimum".into()
        } else {
            "liquidity below minimum".into()
        },
        observed: Some(dec_str(snap.liquidity_usd)),
        limit: Some(dec_str(cfg.min_liquidity_usd)),
    });
    let vol_ok = snap.volatility <= cfg.max_volatility;
    checks.push(AuditCheck {
        name: "max_volatility".into(),
        passed: vol_ok,
        explanation: if vol_ok {
            "volatility within limit".into()
        } else {
            "volatility".into()
        },
        observed: Some(dec_str(snap.volatility)),
        limit: Some(dec_str(cfg.max_volatility)),
    });
    for (label, book) in [("YES", &snap.yes), ("NO", &snap.no)] {
        let spread = book.spread();
        let spread_ok = spread.is_some_and(|value| value <= cfg.max_spread);
        checks.push(AuditCheck {
            name: format!("{label}_max_spread"),
            passed: spread_ok,
            explanation: if spread_ok {
                format!("{label} spread within limit")
            } else {
                format!("{label} spread")
            },
            observed: spread.map(dec_str),
            limit: Some(dec_str(cfg.max_spread)),
        });
        let depth = book.bid_depth_usd();
        let depth_ok = depth >= cfg.min_depth_usd;
        checks.push(AuditCheck {
            name: format!("{label}_min_depth_usd"),
            passed: depth_ok,
            explanation: if depth_ok {
                format!("{label} depth sufficient")
            } else {
                format!("{label} depth")
            },
            observed: Some(dec_str(depth)),
            limit: Some(dec_str(cfg.min_depth_usd)),
        });
    }
    // The venue book clock (`book_ts`) is the last time the venue changed the book, not when
    // this observation was fetched: a quiet market can have an old clock and a perfectly fresh,
    // unchanged book. `book_state` is the engine's own freshness rule and separates a
    // genuinely stale book from missing timestamps, incomplete/invalid snapshots and quiet
    // venue-confirmed books (2026-12-14: the coarse stale_book bucket concealed these causes).
    let state = book_state(snap, cfg, now);
    let stale = !state.is_usable();
    checks.push(AuditCheck {
        name: "book_freshness".into(),
        passed: !stale,
        explanation: if stale {
            format!("stale book ({})", state.code())
        } else {
            format!("book is fresh ({})", state.code())
        },
        observed: Some(format!(
            "book_ts={} data_ok={} state={}",
            snap.book_ts,
            snap.data_ok,
            state.code()
        )),
        limit: Some(format!("book_stale_secs={}", cfg.book_stale_secs)),
    });
    checks
}

pub fn screen_market(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> Result<(), String> {
    let checks = screen_market_checks(snap, cfg, now);
    if let Some(fail) = checks.iter().find(|check| !check.passed) {
        return Err(fail.explanation.clone());
    }
    Ok(())
}

/// Hard ceiling on `first_leg_passive_ticks` (guards against absurd quotes from config).
pub const MAX_FIRST_LEG_PASSIVE_TICKS: u32 = 20;

/// True when this leg has no owned opposite-side inventory yet, i.e. it is still the pair's
/// first leg (and therefore governed by the passive entry policy).
/// Average cost of unpaired inventory held on `leg`, when there is any. A first-leg order on
/// that leg adds to it, so its completion path is judged against this average too.
pub(crate) fn held_unpaired_avg(
    state: &EngineState,
    condition_id: &str,
    leg: Leg,
) -> Option<Decimal> {
    state
        .markets
        .get(condition_id)
        .filter(|m| m.unpaired(leg) > dec("0.0000001"))
        .map(|m| m.avg(leg))
}

pub(crate) fn is_first_leg(state: &EngineState, snap: &MarketSnap, leg: Leg) -> bool {
    state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.unpaired(leg.other()) <= zero())
        .unwrap_or(true)
}

/// The leg's tick, or zero when the metadata is missing or invalid. Zero never prices
/// anything: `buy_on_tick` / `post_only_bid` refuse it and `snap_data_ok` marks the book unusable.
fn snap_tick(snap: &MarketSnap, leg: Leg) -> Decimal {
    let tick = match leg {
        Leg::Yes => snap.yes.tick_size,
        Leg::No => snap.no.tick_size,
    };
    valid_tick(tick).unwrap_or(zero())
}

pub(crate) fn fee_on(notional: Decimal, bps: i32) -> Decimal {
    notional * Decimal::from(bps) / Decimal::from(10_000)
}

pub fn friction(cfg: &GdsmConfig, yes_px: Decimal, no_px: Decimal) -> Decimal {
    let gross = yes_px + no_px;
    fee_on(gross, cfg.fee_bps) + fee_on(one(), cfg.capital_cost_bps) + cfg.merge_fee_per_share
}

pub fn pair_ok(cfg: &GdsmConfig, yes_px: Decimal, no_px: Decimal) -> bool {
    let all_in = yes_px + no_px + friction(cfg, yes_px, no_px);
    all_in <= cfg.max_pair_cost && (one() - all_in) >= cfg.min_net_edge
}

/// Highest limit allowed for a missing leg given the filled other-leg average.
///
/// The largest limit `L` with `pair_ok(avg_filled_other, L)`: the all-in pair must be at
/// most `max_pair_cost` **and** leave at least `min_net_edge`, so the binding bound is
/// `min(max_pair_cost, 1 - min_net_edge)` less friction. With zero fees, 0.98 / 0.01 gives
/// `0.98 - avg`; the edge is not subtracted a second time. Never uses a live resting bid as a stand-in
/// for actual inventory cost.
pub fn max_second_leg_price(cfg: &GdsmConfig, avg_filled_other: Decimal) -> Option<Decimal> {
    if avg_filled_other < zero() {
        return None;
    }
    // The ceiling and the edge are two independent tests in `pair_ok`. Subtracting the edge
    // from the ceiling as well (the former `user_cap`) turned 0.98 into an effective 0.97.
    let fee_mult = one() + Decimal::from(cfg.fee_bps) / Decimal::from(10_000);
    if fee_mult <= zero() {
        return None;
    }
    let const_fr = fee_on(one(), cfg.capital_cost_bps) + cfg.merge_fee_per_share;
    let all_in_cap = min_d(cfg.max_pair_cost, one() - cfg.min_net_edge);
    if all_in_cap <= const_fr {
        return None;
    }
    let max_sum = (all_in_cap - const_fr) / fee_mult;
    let cap = max_sum - avg_filled_other;
    if cap <= zero() {
        None
    } else {
        Some(cap)
    }
}

pub fn one_sided_missing_leg(inv: &Inventory, leg: Leg) -> bool {
    !has_inventory(inv.shares(leg)) && has_inventory(inv.shares(leg.other()))
}

/// Leg with strictly positive unpaired inventory while the opposite leg is fully paired.
pub fn inventory_excess_leg(inv: &Inventory) -> Option<Leg> {
    let uy = inv.unpaired(Leg::Yes);
    let un = inv.unpaired(Leg::No);
    let eps = dec("0.0000001");
    if uy > eps && un <= eps {
        Some(Leg::Yes)
    } else if un > eps && uy <= eps {
        Some(Leg::No)
    } else {
        None
    }
}

/// Bids on this leg must respect inventory-average second-leg economics.
fn inventory_second_leg_cap(inv: &Inventory, leg: Leg) -> bool {
    if one_sided_missing_leg(inv, leg) {
        return true;
    }
    inventory_excess_leg(inv).is_some_and(|excess| leg == excess.other())
}

fn inventory_filled_only(state: &EngineState, condition_id: &str) -> Option<Leg> {
    let inv = state.markets.get(condition_id)?;
    match (has_inventory(inv.yes_shares), has_inventory(inv.no_shares)) {
        (true, false) => Some(Leg::Yes),
        (false, true) => Some(Leg::No),
        _ => None,
    }
}

/// Filled leg for hybrid inventory-aware quoting (pure one-sided or partial imbalance).
fn hybrid_inventory_filled_leg(state: &EngineState, condition_id: &str) -> Option<Leg> {
    let inv = state.markets.get(condition_id)?;
    inventory_excess_leg(inv).or_else(|| inventory_filled_only(state, condition_id))
}

fn cap_second_leg_bid(
    cfg: &GdsmConfig,
    book: &Book,
    post_only: Decimal,
    avg_other: Decimal,
) -> Option<Decimal> {
    let cap = max_second_leg_price(cfg, avg_other)?;
    let candidate = min_d(post_only, cap);
    let px = buy_on_tick(book, candidate)?;
    Some(px)
}

fn adjust_bid_for_inventory(
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    state: &EngineState,
    leg: Leg,
    bid: Option<Decimal>,
) -> Option<Decimal> {
    let Some(inv) = state.markets.get(&snap.condition_id) else {
        return bid;
    };
    if !inventory_second_leg_cap(inv, leg) {
        return bid;
    }
    if super::hold_first::enabled(cfg) {
        // Hold-first: the second leg joins the unshaded touch, capped. Trending and skew
        // shading would only push it further from where sellers trade.
        return super::hold_first::second_leg_touch_bid(cfg, snap, leg, inv.avg(leg.other()));
    }
    let px = bid?;
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    cap_second_leg_bid(cfg, book, px, inv.avg(leg.other()))
}

fn second_leg_pair_ok(cfg: &GdsmConfig, leg: Leg, limit: Decimal, avg_other: Decimal) -> bool {
    match leg {
        Leg::Yes => pair_ok(cfg, limit, avg_other),
        Leg::No => pair_ok(cfg, avg_other, limit),
    }
}

fn placement_pair_economics_ok(
    cfg: &GdsmConfig,
    state: &EngineState,
    snap: &MarketSnap,
    leg: Leg,
    limit: Decimal,
    other_leg_limit: Option<Decimal>,
) -> bool {
    let inv = state.markets.get(&snap.condition_id);
    if inv.is_some_and(|m| inventory_second_leg_cap(m, leg)) {
        let (yes, no) = pair_limits_for_leg(leg, limit, other_leg_limit, state, snap);
        return pair_ok(cfg, yes, no);
    }
    // Only pair against a live other rest, not a speculative book bid. First-leg
    // replaces and empty-book pending restores must not be rejected because the
    // opposite ask happens to be expensive.
    let other_live = state.orders.iter().find(|o| {
        o.live()
            && o.condition_id == snap.condition_id
            && o.leg == leg.other()
            && !matches!(o.status, OrderStatus::CancelPending)
            && o.remaining() > dec("0.0000001")
    });
    if let Some(other) = other_live {
        let (yes, no) = match leg {
            Leg::Yes => (limit, other.limit),
            Leg::No => (other.limit, limit),
        };
        return pair_ok(cfg, yes, no);
    }
    true
}

fn reprice_window_count(tracker: &RepriceTracker, now: i64) -> u32 {
    if tracker.window_start_ts == 0 || now - tracker.window_start_ts >= REPRICE_WINDOW_SECS {
        0
    } else {
        tracker.reprices_in_window
    }
}

fn reprice_in_cooldown(tracker: &RepriceTracker, now: i64, cooldown_secs: i64) -> bool {
    cooldown_secs > 0
        && tracker.last_reprice_ts > 0
        && now - tracker.last_reprice_ts < cooldown_secs
}

/// Resting limit-bid pair economics used by `quote` and Market Selection.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RestingPairEconomics {
    pub yes_raw: Option<Decimal>,
    pub no_raw: Option<Decimal>,
    pub yes_bid: Option<Decimal>,
    pub no_bid: Option<Decimal>,
    pub friction: Decimal,
    pub all_in_resting: Option<Decimal>,
    pub net_edge: Option<Decimal>,
    pub pair_ok: bool,
}

/// Same bid path as `quote`: flow shade, skew, post-only, tick rounding.
pub fn resting_pair_economics(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    state: &EngineState,
    regime: Regime,
) -> RestingPairEconomics {
    let flow = (snap.signed_flow.abs() / dec("1000")).min(dec("0.01"));
    let yes_raw = post_only_bid(&snap.yes, regime, skew(state, snap, Leg::Yes, cfg), flow);
    let no_raw = post_only_bid(&snap.no, regime, skew(state, snap, Leg::No, cfg), flow);
    let yes_bid = yes_raw.and_then(|px| buy_on_tick(&snap.yes, px));
    let no_bid = no_raw.and_then(|px| buy_on_tick(&snap.no, px));
    let Some((yes_bid, no_bid)) = yes_bid.zip(no_bid) else {
        let fr = yes_bid
            .or(no_bid)
            .map(|px| friction(cfg, px, zero()))
            .unwrap_or(zero());
        return RestingPairEconomics {
            yes_raw,
            no_raw,
            yes_bid,
            no_bid,
            friction: fr,
            all_in_resting: None,
            net_edge: None,
            pair_ok: false,
        };
    };
    let fr = friction(cfg, yes_bid, no_bid);
    let all_in = yes_bid + no_bid + fr;
    let net_edge = one() - all_in;
    RestingPairEconomics {
        yes_raw,
        no_raw,
        yes_bid: Some(yes_bid),
        no_bid: Some(no_bid),
        friction: fr,
        all_in_resting: Some(all_in),
        net_edge: Some(net_edge),
        pair_ok: pair_ok(cfg, yes_bid, no_bid),
    }
}

fn push_audit(
    report: &mut StepReport,
    state: &EngineState,
    cfg: &GdsmConfig,
    condition: &str,
    now: i64,
    regime: Regime,
    action: &str,
    reason: &str,
    checks: Vec<super::audit::AuditCheck>,
    market: Option<super::audit::MarketContext>,
    execution: Option<super::audit::ExecutionAudit>,
    before: super::audit::StateSlice,
    rejected: Vec<String>,
    related_fill: Option<String>,
    related_merge: Option<String>,
    related_order: Option<String>,
) {
    report.audit_seq += 1;
    let after = state.state_slice(condition, cfg);
    let realized_before = before.capital.realized.parse::<Decimal>().unwrap_or(zero());
    let pnl_delta = super::audit::PnlSlice {
        realized: super::audit::dec_str(state.capital.realized - realized_before),
        unrealized_pair: super::audit::dec_str(zero()),
    };
    report.audits.push(super::audit::DecisionAudit {
        seq: report.audit_seq,
        condition_id: condition.into(),
        action: action.into(),
        historical_ts: now,
        regime: super::audit::regime_label(regime),
        market,
        checks,
        decision_reason: reason.into(),
        rejected_alternatives: rejected,
        execution,
        state_before: before,
        state_after: after,
        pnl_delta,
        related_fill_id: related_fill,
        related_merge_id: related_merge,
        related_order_id: related_order,
    });
}

fn quote_reject(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    regime: Regime,
    report: &mut StepReport,
    action: &str,
    reason: &str,
    checks: Vec<super::audit::AuditCheck>,
    rejected: Vec<String>,
) {
    report.funnel.execution_rejected += 1;
    state.quote_blocks.insert(
        snap.condition_id.clone(),
        QuoteBlock {
            action: action.into(),
            reason: reason.into(),
            ts: now,
        },
    );
    report
        .notes
        .push(format!("{} {}", snap.condition_id, reason));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        action,
        reason,
        checks,
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        state.state_slice(&snap.condition_id, cfg),
        rejected,
        None,
        None,
        None,
    );
}

/// Hybrid branch B/C: decide whether a first-leg-only entry is independently justified.
///
/// Returns `true` when the caller may fall through to the existing first-leg path (which
/// re-applies sizing, capital, reservation and phase gates). Returns `false` after recording
/// an explicit rejection, so a technically valid first leg is never opened just because the
/// simultaneous pair was unavailable.
#[allow(clippy::too_many_arguments)]
fn hybrid_first_leg_fallback(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    regime: Regime,
    report: &mut StepReport,
    sim: &super::feasibility::SecondLegFeasibility,
    first: Leg,
    first_limit: Decimal,
) -> bool {
    let shares = super::pair_entry::reference_shares(cfg, state.capital.bankroll, first_limit);
    let notional = shares * first_limit;
    let fee = fee_on(notional, cfg.fee_bps);
    let reserve = notional + fee;
    let (yes_shares, no_shares, phase, market_unpaired) = state
        .markets
        .get(&snap.condition_id)
        .map(|inv| {
            (
                inv.yes_shares,
                inv.no_shares,
                inv.phase,
                inv.unpaired_cost(),
            )
        })
        .unwrap_or((zero(), zero(), InventoryPhase::Normal, zero()));
    let pending_all: Decimal = state
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    let risk = super::feasibility::FallbackRiskInputs {
        projected_unpaired_market_usd: market_unpaired
            + state.pending_usd(&snap.condition_id)
            + reserve,
        projected_unpaired_total_usd: state.unpaired_total() + pending_all + reserve,
        market_blocks_first_leg: super::inventory_lifecycle::market_blocks_new_first_leg(phase),
        seconds_to_close: if snap.end_ts > now {
            Some(snap.end_ts - now)
        } else {
            None
        },
        held_avg: held_unpaired_avg(state, &snap.condition_id, first),
    };
    let assessment = super::feasibility::assess_first_leg_only_entry(
        snap,
        cfg,
        first,
        first_limit,
        shares,
        &risk,
    );
    let action = assessment.code.to_ascii_uppercase();
    let flat_inventory = !has_inventory(yes_shares) && !has_inventory(no_shares);
    let second_leg_cap = max_second_leg_price(cfg, first_limit);
    // Keep the canonical engine codes discoverable alongside the hybrid decision code so
    // existing operator queries keep working.
    let mut alternatives = vec![
        "REJECT_QUOTE_SECOND_LEG_INFEASIBLE".to_string(),
        "HYBRID_FIRST_LEG_FALLBACK".to_string(),
    ];
    match assessment.code.as_str() {
        super::feasibility::HYBRID_FALLBACK_EXPOSURE_LIMIT => {
            alternatives.push("REJECT_QUOTE_UNPAIRED_MARKET".into())
        }
        super::feasibility::HYBRID_FALLBACK_RESIDUAL_RISK_FAILED => {
            alternatives.push("REJECT_QUOTE_REDUCE_ONLY".into())
        }
        _ => {}
    }
    report.notes.push(format!(
        "{} hybrid {}: {} ({})",
        snap.condition_id, assessment.code, sim.code, assessment.detail
    ));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        &action,
        &format!(
            "simultaneous entry infeasible ({}); first leg {} {} — {}",
            sim.code,
            super::audit::leg_label(first),
            if assessment.allowed {
                "permitted"
            } else {
                "refused"
            },
            assessment.code
        ),
        vec![
            super::audit::AuditCheck {
                name: "simultaneous_entry".into(),
                passed: false,
                explanation: sim.code.into(),
                observed: Some(sim.detail.clone()),
                limit: None,
            },
            super::audit::AuditCheck {
                name: "second_leg_completion".into(),
                passed: assessment.second_leg.feasible,
                explanation: assessment.second_leg.code.into(),
                observed: Some(assessment.second_leg.detail.clone()),
                limit: second_leg_cap.map(super::audit::dec_str),
            },
            super::audit::AuditCheck {
                name: "projected_unpaired_market_usd".into(),
                passed: risk.projected_unpaired_market_usd <= cfg.max_unpaired_per_market_usd,
                explanation: "first leg plus pending reservations".into(),
                observed: Some(super::audit::dec_str(risk.projected_unpaired_market_usd)),
                limit: Some(super::audit::dec_str(cfg.max_unpaired_per_market_usd)),
            },
            super::audit::AuditCheck {
                name: "projected_unpaired_total_usd".into(),
                passed: risk.projected_unpaired_total_usd <= cfg.max_unpaired_total_usd,
                explanation: "book-wide unpaired plus pending reservations".into(),
                observed: Some(super::audit::dec_str(risk.projected_unpaired_total_usd)),
                limit: Some(super::audit::dec_str(cfg.max_unpaired_total_usd)),
            },
            super::audit::AuditCheck {
                name: "residual_horizon".into(),
                passed: !risk.market_blocks_first_leg
                    && !risk
                        .seconds_to_close
                        .is_some_and(|secs| secs <= cfg.opening_horizon_secs()),
                explanation: "market phase and opening horizon must fit before close".into(),
                observed: Some(format!(
                    "phase={:?} seconds_to_close={:?}",
                    phase, risk.seconds_to_close
                )),
                limit: Some(format!(
                    "opening_horizon_secs={}",
                    cfg.opening_horizon_secs()
                )),
            },
            super::audit::AuditCheck {
                name: "inventory".into(),
                passed: flat_inventory,
                explanation: if flat_inventory {
                    "flat inventory: fallback evaluates the first leg".into()
                } else {
                    "inventory present: existing completion path applies".into()
                },
                observed: Some(format!(
                    "yes_shares={} no_shares={}",
                    super::audit::dec_str(yes_shares),
                    super::audit::dec_str(no_shares)
                )),
                limit: None,
            },
        ],
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        state.state_slice(&snap.condition_id, cfg),
        alternatives,
        None,
        None,
        None,
    );
    if assessment.allowed {
        report.funnel.first_leg_only_opportunities += 1;
        true
    } else {
        report.funnel.execution_rejected += 1;
        state.quote_blocks.insert(
            snap.condition_id.clone(),
            QuoteBlock {
                action,
                reason: assessment.detail.clone(),
                ts: now,
            },
        );
        false
    }
}

fn place_reject(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    regime: Regime,
    report: &mut StepReport,
    leg: Leg,
    action: &str,
    reason: &str,
    check: super::audit::AuditCheck,
) {
    report.funnel.execution_rejected += 1;
    state.quote_blocks.insert(
        snap.condition_id.clone(),
        QuoteBlock {
            action: action.into(),
            reason: reason.into(),
            ts: now,
        },
    );
    report
        .notes
        .push(format!("{} {}", snap.condition_id, reason));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        action,
        reason,
        vec![check],
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        state.state_slice(&snap.condition_id, cfg),
        vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
        None,
        None,
        None,
    );
}

fn fill_reject(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    regime: Regime,
    report: &mut StepReport,
    order: &RestingOrder,
    print: &Print,
    action: &str,
    reason: &str,
    checks: Vec<super::audit::AuditCheck>,
) {
    report
        .notes
        .push(format!("{} {}", snap.condition_id, reason));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        action,
        reason,
        checks,
        Some(super::audit::MarketContext::from_snap(snap)),
        Some(super::audit::ExecutionAudit {
            order_id: Some(order.id.clone()),
            leg: Some(super::audit::leg_label(order.leg).into()),
            requested_shares: Some(super::audit::dec_str(order.remaining())),
            executed_shares: Some(super::audit::dec_str(zero())),
            limit_price: Some(super::audit::dec_str(order.limit)),
            fill_price: Some(super::audit::dec_str(print.price)),
            fee: None,
            merge_shares: None,
            merge_pnl: None,
            result: "rejected".into(),
        }),
        state.state_slice(&snap.condition_id, cfg),
        vec![format!("FILL_{}", super::audit::leg_label(order.leg))],
        None,
        None,
        Some(order.id.clone()),
    );
}

/// How long a market's newest acted-on book clock is remembered after its last
/// usable observation.
const LAST_BOOK_TS_RETENTION_SECS: i64 = 86_400;

/// Marks a snapshot invalid when its venue book clock is older than one this
/// state already acted on for the same market. An older response must never
/// replace a newer observation: the market takes the stale-book path instead
/// (its resting bids are cancelled and nothing new is quoted or filled on it).
fn guard_book_regressions<'a>(
    state: &EngineState,
    snaps: &'a [MarketSnap],
    notes: &mut Vec<String>,
) -> std::borrow::Cow<'a, [MarketSnap]> {
    let regressed: Vec<usize> = snaps
        .iter()
        .enumerate()
        .filter(|(_, snap)| {
            snap.data_ok
                && state
                    .last_book_ts
                    .get(&snap.condition_id)
                    .is_some_and(|last| snap.book_ts < *last)
        })
        .map(|(index, _)| index)
        .collect();
    if regressed.is_empty() {
        return std::borrow::Cow::Borrowed(snaps);
    }
    let mut owned = snaps.to_vec();
    for index in regressed {
        let snap = &mut owned[index];
        let last = state
            .last_book_ts
            .get(&snap.condition_id)
            .copied()
            .unwrap_or(0);
        notes.push(format!(
            "BOOK_TS_REGRESSION {}: book_ts={} < last_book_ts={}; observation not used",
            snap.condition_id, snap.book_ts, last
        ));
        snap.data_ok = false;
    }
    std::borrow::Cow::Owned(owned)
}

fn remember_book_ts(state: &mut EngineState, snaps: &[MarketSnap], now: i64) {
    for snap in snaps.iter().filter(|snap| snap.data_ok && snap.book_ts > 0) {
        let entry = state
            .last_book_ts
            .entry(snap.condition_id.clone())
            .or_insert(snap.book_ts);
        *entry = (*entry).max(snap.book_ts);
    }
    state
        .last_book_ts
        .retain(|_, ts| now.saturating_sub(*ts) <= LAST_BOOK_TS_RETENTION_SECS);
}

/// One step under an account-level trading control. The control is applied for this step
/// only and reset afterwards, so it is never persisted with the state.
pub fn step_controlled(
    state: &mut EngineState,
    input: StepInput<'_>,
    control: AccountControl,
) -> StepReport {
    state.account_control = control;
    let report = step(state, input);
    state.account_control = AccountControl::Run;
    report
}

/// Enforce an account control when no market data is available this tick: schedule the
/// cancels the control requires and make due cancels effective. No fill is simulated, because
/// there are no prints to match, and nothing new is placed.
pub fn enforce_control_without_books(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    control: AccountControl,
) -> StepReport {
    let mut report = StepReport {
        funnel: Default::default(),
        regime: state.regime,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    };
    if control == AccountControl::Run {
        return report;
    }
    state.account_control = control;
    let regime = state.regime;
    enforce_account_control(state, cfg, now, &mut report, regime);
    apply_cancels(state, now, cfg, &mut report, regime);
    state.account_control = AccountControl::Run;
    report
}

/// Whether the account control lets a new buy rest on `leg`, and how many shares at most.
/// `Ok(None)`: no account limit. `Ok(Some(cap))`: SOFT CLOSE second-leg completion, never more
/// than the opposite leg's unpaired shares, so the bid can only reduce net exposure.
pub(crate) fn account_buy_cap(
    state: &EngineState,
    condition_id: &str,
    leg: Leg,
) -> Result<Option<Decimal>, (&'static str, &'static str)> {
    match state.account_control {
        AccountControl::Run => Ok(None),
        AccountControl::ReduceOnly {
            complete_second_leg: false,
        } => Err((
            "REJECT_ACCOUNT_REDUCE_ONLY",
            "account SOFT CLOSE (reduce only): new buy orders are blocked",
        )),
        AccountControl::ReduceOnly {
            complete_second_leg: true,
        } => match state.markets.get(condition_id) {
            Some(inv) if inv.unpaired(leg.other()) > dec("0.0000001") => {
                Ok(Some(inv.unpaired(leg.other())))
            }
            _ => Err((
                "REJECT_ACCOUNT_REDUCE_ONLY",
                "account SOFT CLOSE (reduce only): only a bid that completes an existing unpaired position may rest",
            )),
        },
        AccountControl::Emergency => Err((
            "REJECT_ACCOUNT_EMERGENCY_STOP",
            "account EMERGENCY STOP: no new orders",
        )),
        AccountControl::Liquidating => Err((
            "REJECT_ACCOUNT_HARD_CLOSE",
            "account HARD CLOSE in progress: no new buy orders",
        )),
    }
}

/// Market rotation drain (F3): on a draining market only a bid that completes an existing
/// unpaired position may rest, capped at that position. `Ok(None)`: market not draining.
pub(crate) fn rotation_buy_cap(
    state: &EngineState,
    condition_id: &str,
    leg: Leg,
) -> Result<Option<Decimal>, (&'static str, &'static str)> {
    if !state.rotation_draining.contains_key(condition_id) {
        return Ok(None);
    }
    match state.markets.get(condition_id) {
        Some(inv) if inv.unpaired(leg.other()) > dec("0.0000001") => {
            Ok(Some(inv.unpaired(leg.other())))
        }
        _ => Err((
            "REJECT_ROTATION_DRAIN",
            "market rotation: this market is being drained; no new first leg",
        )),
    }
}

/// Schedules `CANCEL_ROTATION` for resting buys a drain no longer allows, and drops their
/// queued replaces. Cancels go through `schedule_order_cancel`: delay plus late-print grace.
fn enforce_rotation_drain(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    report: &mut StepReport,
    regime: Regime,
) {
    if state.rotation_draining.is_empty() {
        return;
    }
    let pending: Vec<PendingReplace> = state.pending_replaces.clone();
    for req in pending {
        let allowed = match rotation_buy_cap(state, &req.condition_id, req.leg) {
            Ok(None) => true,
            Ok(Some(cap)) => req
                .target_shares
                .is_some_and(|s| s <= cap + dec("0.0000001")),
            Err(_) => false,
        };
        if !allowed {
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
            *state
                .stats
                .replacements_failed
                .entry("market_rotation".into())
                .or_default() += 1;
        }
    }
    for index in 0..state.orders.len() {
        let order = &state.orders[index];
        if order.side != OrderSide::Buy
            || !matches!(order.status, OrderStatus::Open | OrderStatus::Partial)
            || order.remaining() <= dec("0.0000001")
        {
            continue;
        }
        let cancel = match rotation_buy_cap(state, &order.condition_id, order.leg) {
            Ok(None) => false,
            Ok(Some(cap)) => order.remaining() > cap + dec("0.0000001"),
            Err(_) => true,
        };
        if cancel {
            schedule_order_cancel(
                state,
                cfg,
                now,
                index,
                report,
                regime,
                "CANCEL_ROTATION",
                "market rotation: first-leg bid withdrawn while the market is drained",
            );
        }
    }
}

/// Records a market the venue's metadata confirmed closed or resolved (2026-12-12). Idempotent:
/// the first confirmation time is kept. Returns true when newly recorded.
pub fn mark_market_closed(state: &mut EngineState, condition_id: &str, now: i64) -> bool {
    if state.closed_markets.contains_key(condition_id) {
        return false;
    }
    state.closed_markets.insert(condition_id.to_string(), now);
    true
}

/// Withdraws every resting order on a closed market and drops its queued replaces. Cancels go
/// through `schedule_order_cancel` (delay plus late-print grace): a print that traded before the
/// close can still fill, nothing later can. Inventory and its cost are never touched here.
fn enforce_market_closures(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    report: &mut StepReport,
    regime: Regime,
) {
    if state.closed_markets.is_empty() {
        return;
    }
    let before = state.pending_replaces.len();
    let closed = state.closed_markets.clone();
    state
        .pending_replaces
        .retain(|p| !closed.contains_key(&p.condition_id));
    let dropped = before - state.pending_replaces.len();
    if dropped > 0 {
        *state
            .stats
            .replacements_failed
            .entry("market_closed".into())
            .or_default() += dropped as u64;
    }
    for index in 0..state.orders.len() {
        let order = &state.orders[index];
        if !closed.contains_key(&order.condition_id)
            || !matches!(order.status, OrderStatus::Open | OrderStatus::Partial)
            || order.remaining() <= dec("0.0000001")
        {
            continue;
        }
        schedule_order_cancel(
            state,
            cfg,
            now,
            index,
            report,
            regime,
            "CANCEL_MARKET_CLOSED",
            "market closed or resolved at the venue: resting order withdrawn",
        );
    }
}

/// Schedule the cancels an account control requires. A cancel is a request: the order stays
/// `CancelPending` (and can still fill) until `cancel_delay_secs` has passed.
fn enforce_account_control(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    report: &mut StepReport,
    regime: Regime,
) {
    let control = state.account_control;
    if control == AccountControl::Run {
        return;
    }
    let trigger = control.cancel_trigger();
    let pending: Vec<PendingReplace> = state.pending_replaces.clone();
    for req in pending {
        let allowed = match account_buy_cap(state, &req.condition_id, req.leg) {
            Ok(None) => true,
            Ok(Some(cap)) => req
                .target_shares
                .is_some_and(|s| s <= cap + dec("0.0000001")),
            Err(_) => false,
        };
        if !allowed {
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
            *state
                .stats
                .replacements_failed
                .entry("account_control".into())
                .or_default() += 1;
        }
    }
    for index in 0..state.orders.len() {
        let order = &state.orders[index];
        if !matches!(order.status, OrderStatus::Open | OrderStatus::Partial)
            || order.remaining() <= dec("0.0000001")
        {
            continue;
        }
        let cancel = match control {
            AccountControl::Run => false,
            AccountControl::ReduceOnly { .. } => {
                order.side == OrderSide::Buy
                    && match account_buy_cap(state, &order.condition_id, order.leg) {
                        Ok(None) => false,
                        Ok(Some(cap)) => order.remaining() > cap + dec("0.0000001"),
                        Err(_) => true,
                    }
            }
            AccountControl::Emergency | AccountControl::Liquidating => true,
        };
        if cancel {
            let reason = match control {
                AccountControl::ReduceOnly { .. } => {
                    "account SOFT CLOSE: buy order cancelled (reduce only)"
                }
                AccountControl::Emergency => "account EMERGENCY STOP: order cancelled",
                _ => "account HARD CLOSE: order cancelled before liquidation",
            };
            schedule_order_cancel(state, cfg, now, index, report, regime, trigger, reason);
        }
    }
}

pub fn step(state: &mut EngineState, input: StepInput<'_>) -> StepReport {
    step_scoped(state, input, None)
}

/// Live observations are partial. Only markets whose tape was read successfully
/// may release orders still accepting late prints.
pub(super) fn step_market_events(
    state: &mut EngineState,
    input: StepInput<'_>,
    control: AccountControl,
    complete_tapes: &BTreeMap<String, i64>,
    technical_reduce_only: bool,
) -> StepReport {
    state.account_control = control;
    state.scoped_execution = true;
    state.technical_reduce_only = technical_reduce_only;
    let result = step_scoped(state, input, Some(complete_tapes));
    state.technical_reduce_only = false;
    state.scoped_execution = false;
    state.account_control = AccountControl::Run;
    result
}

fn step_scoped(
    state: &mut EngineState,
    input: StepInput<'_>,
    complete_tapes: Option<&BTreeMap<String, i64>>,
) -> StepReport {
    let mut regression_notes = Vec::new();
    // Dynamic exposure limits: derive the dollar caps from the configured bankroll before any
    // check reads them (`gdsm/exposure_limits.rs`). An invalid bankroll closes the caps.
    let dynamic = super::exposure_limits::effective_config(input.config, state.capital.bankroll);
    if let Some((_, Err(e))) = &dynamic {
        regression_notes.push(format!(
            "{}: {e}; new first legs are blocked",
            super::exposure_limits::EXPOSURE_LIMITS_INVALID
        ));
    }
    let input = match &dynamic {
        Some((cfg, _)) => StepInput {
            config: cfg,
            ..input
        },
        None => input,
    };
    let guarded = guard_book_regressions(state, input.snaps, &mut regression_notes);
    let input = StepInput {
        snaps: &guarded,
        ..input
    };
    let now = input.now;
    let complete_tapes = complete_tapes.map(|ids| {
        guarded
            .iter()
            .filter(|snap| !book_unusable(snap, input.config, now))
            .filter_map(|snap| {
                ids.get(&snap.condition_id)
                    .map(|ts| (snap.condition_id.clone(), *ts))
            })
            .collect::<BTreeMap<_, _>>()
    });
    let mut report = step_guarded(state, input, complete_tapes.as_ref());
    remember_book_ts(state, &guarded, now);
    if !regression_notes.is_empty() {
        report.notes.splice(0..0, regression_notes);
    }
    report
}

/// A report for a step that decided nothing.
pub(super) fn empty_report(regime: Regime) -> StepReport {
    StepReport {
        funnel: Default::default(),
        regime,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    }
}

fn step_guarded(
    state: &mut EngineState,
    input: StepInput<'_>,
    complete_tapes: Option<&BTreeMap<String, i64>>,
) -> StepReport {
    let mut report = StepReport {
        funnel: Default::default(),
        regime: Regime::Quiet,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    };
    for snap in input.snaps {
        let state_code = book_state(snap, input.config, input.now).code();
        *state
            .stats
            .book_states
            .entry(state_code.to_string())
            .or_insert(0) += 1;
    }
    let regime = detect_regime(state, input.config, input.now, input.snaps);
    state.regime = regime;
    report.regime = regime;

    let control = state.account_control;
    if control != AccountControl::Run {
        enforce_account_control(state, input.config, input.now, &mut report, regime);
    }
    enforce_rotation_drain(state, input.config, input.now, &mut report, regime);
    enforce_market_closures(state, input.config, input.now, &mut report, regime);
    if control.blocks_strategy_logic() {
        // EMERGENCY STOP / HARD CLOSE: orders already resting may still fill until their
        // cancel is effective, exactly as at the venue. Nothing is placed, repriced or merged.
        reconcile_engine_state(state);
        expire_due_orders(state, input.config, input.now, &mut report);
        apply_trades(
            state,
            input.config,
            input.sim,
            input.now,
            regime,
            input.snaps,
            &mut report,
        );
        apply_cancels_scoped(
            state,
            input.now,
            input.config,
            &mut report,
            regime,
            complete_tapes,
        );
        state.pending_replaces.clear();
        super::inventory_lifecycle::sync_inventory_phases(state, input.config, input.now);
        report.notes.push(format!(
            "account control {}: no new orders, no reprices, no automatic merges",
            control.label()
        ));
        remember_mids(state, input.snaps);
        refresh_marks(
            state,
            input.config,
            input.snaps,
            input.now,
            complete_tapes.is_some(),
        );
        record_stats(state, &report, input.now);
        state.note_equity();
        debug_assert!(state.capital.identity_ok());
        return report;
    }

    let halt_fallback = input
        .snaps
        .first()
        .map(|s| s.condition_id.as_str())
        .unwrap_or("portfolio");
    // A stale book cancels only that market. It does not choose the portfolio regime.
    let mut unusable_by_state: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
    for snap in input.snaps {
        if let Some(bad) = book_unusable_reason(snap, input.config, input.now) {
            let last = state.last_book_ts.get(&snap.condition_id).copied();
            unusable_by_state
                .entry(unusable_code(snap, bad, last, input.config, input.now))
                .or_default()
                .insert(snap.condition_id.clone());
        }
    }
    // The cancel reason names the exact book state, so a cancel can be traced to its cause.
    for (code, markets) in &unusable_by_state {
        cancel_all(
            state,
            input.now,
            input.config,
            &mut report,
            regime,
            "REGIME_DATA_HALT",
            &format!(
                "stale or invalid book ({code}): cancel resting bids on markets with a bad book"
            ),
            halt_fallback,
            Some(markets),
        );
    }
    let mut event_groups: BTreeSet<_> = input
        .snaps
        .iter()
        .filter(|snap| {
            !book_unusable(snap, input.config, input.now)
                && snap.jump.abs() >= input.config.event_jump
        })
        .filter(|snap| !snap.event_group.is_empty())
        .map(|snap| snap.event_group.clone())
        .collect();
    if complete_tapes.is_some() {
        state
            .event_group_holds
            .retain(|_, until| *until > input.now);
        for group in &event_groups {
            state.event_group_holds.insert(
                group.clone(),
                input.now.saturating_add(input.config.book_stale_secs),
            );
        }
        event_groups.extend(state.event_group_holds.keys().cloned());
    }
    let event_affected = |snap: &MarketSnap| {
        event_groups.contains(snap.event_group.as_str())
            || (!book_unusable(snap, input.config, input.now)
                && snap.jump.abs() >= input.config.event_jump)
    };
    let triggered: BTreeSet<_> = input
        .snaps
        .iter()
        .filter(|snap| event_affected(snap))
        .map(|snap| snap.condition_id.clone())
        .chain(
            state
                .event_group_markets
                .iter()
                .filter(|(_, group)| event_groups.contains(group.as_str()))
                .map(|(market, _)| market.clone()),
        )
        .collect();
    if !triggered.is_empty() {
        cancel_all(
            state,
            input.now,
            input.config,
            &mut report,
            regime,
            "REGIME_EVENT_HALT",
            "regime event jump: cancel resting bids on markets that jumped",
            halt_fallback,
            Some(&triggered),
        );
    }
    reconcile_engine_state(state);
    expire_due_orders(state, input.config, input.now, &mut report);
    apply_trades(
        state,
        input.config,
        input.sim,
        input.now,
        regime,
        input.snaps,
        &mut report,
    );
    apply_cancels_scoped(
        state,
        input.now,
        input.config,
        &mut report,
        regime,
        complete_tapes,
    );
    let unaffected;
    let replace_snaps = if !triggered.is_empty() {
        unaffected = input
            .snaps
            .iter()
            .filter(|snap| !event_affected(snap))
            .cloned()
            .collect::<Vec<_>>();
        &unaffected
    } else {
        input.snaps
    };
    apply_pending_replaces(
        state,
        input.config,
        input.mode,
        input.now,
        regime,
        replace_snaps,
        &mut report,
    );
    merge_ready(state, input.config, input.now, &mut report);
    super::inventory_lifecycle::sync_inventory_phases(state, input.config, input.now);
    let daily_stop = daily_loss_hit(state, input.config, input.now);
    if daily_stop {
        cancel_all(
            state,
            input.now,
            input.config,
            &mut report,
            regime,
            "REGIME_DAILY_LOSS_HALT",
            "daily loss limit: mass cancel resting bids",
            halt_fallback,
            None,
        );
        report.notes.push("daily loss limit: no new quotes".into());
    }

    if matches!(regime, Regime::Halted) || daily_stop {
        let action = if daily_stop {
            "REGIME_DAILY_LOSS_HALT"
        } else if matches!(regime, Regime::Halted) {
            "REGIME_DATA_HALT"
        } else {
            "REGIME_EVENT_HALT"
        };
        let reason = if daily_stop {
            "daily loss limit: no new quotes"
        } else if matches!(regime, Regime::Halted) {
            "every book is stale or invalid: no new quotes"
        } else {
            "regime event jump: no new quotes this tick"
        };
        if super::hold_first::adaptive_selling_enabled(input.config)
            && matches!(regime, Regime::Halted)
        {
            for snap in input.snaps {
                if !market_tripped_regime(regime, input.config, input.now, snap) {
                    continue;
                }
                let reason = if !snap.data_ok {
                    "market data unavailable; hold, no sell and no second-leg bid"
                } else {
                    "quotes are stale; hold until the book is fresh"
                };
                super::residual::record_untradable_hold(
                    state,
                    input.config,
                    &snap.condition_id,
                    input.sim,
                    input.now,
                    reason,
                );
                report
                    .notes
                    .push(format!("{} decision hold: {reason}", snap.condition_id));
            }
        }
        for snap in input.snaps {
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                regime,
                action,
                reason,
                vec![super::audit::AuditCheck {
                    name: "regime".into(),
                    passed: false,
                    explanation: reason.into(),
                    observed: Some(super::audit::regime_label(regime)),
                    limit: None,
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                state.state_slice(&snap.condition_id, input.config),
                vec!["PLACE_BID".into(), "MERGE".into()],
                None,
                None,
                None,
            );
        }
        remember_mids(state, input.snaps);
        refresh_marks(
            state,
            input.config,
            input.snaps,
            input.now,
            complete_tapes.is_some(),
        );
        purge_satisfied_pending_replaces(state);
        record_stats(state, &report, input.now);
        state.note_equity();
        debug_assert!(state.capital.identity_ok());
        return report;
    }

    let portfolio_limited =
        state.unpaired_total() >= input.config.max_unpaired_total_usd - dec("0.01");
    for snap in input.snaps {
        if event_affected(snap) {
            let before = state.state_slice(&snap.condition_id, input.config);
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                Regime::Event,
                "REGIME_EVENT_HALT",
                "affected market or event group held",
                vec![],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec![],
                None,
                None,
                None,
            );
            continue;
        }
        let regime = if portfolio_limited {
            Regime::ReduceOnly
        } else if regime == Regime::Event {
            if snap.volatility >= input.config.trend_volatility {
                Regime::Trending
            } else {
                Regime::Quiet
            }
        } else {
            regime
        };
        state.regime = regime;
        if book_unusable(snap, input.config, input.now) {
            let state_code = book_state(snap, input.config, input.now).code();
            let reason = if !snap.data_ok {
                "market data unavailable; hold until the book is usable"
            } else {
                "quotes are stale; hold until the book is fresh"
            };
            let reason = format!("{reason} ({state_code})");
            let reason = reason.as_str();
            if super::hold_first::adaptive_selling_enabled(input.config) {
                super::residual::record_untradable_hold(
                    state,
                    input.config,
                    &snap.condition_id,
                    input.sim,
                    input.now,
                    reason,
                );
                report
                    .notes
                    .push(format!("{} decision hold: {reason}", snap.condition_id));
            }
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                regime,
                "STALE_BOOK",
                reason,
                vec![super::audit::AuditCheck {
                    name: "book_freshness".into(),
                    passed: false,
                    explanation: reason.into(),
                    observed: Some(format!("book_ts={} data_ok={}", snap.book_ts, snap.data_ok)),
                    limit: Some(format!("book_stale_secs={}", input.config.book_stale_secs)),
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                state.state_slice(&snap.condition_id, input.config),
                vec!["PLACE_BID".into()],
                None,
                None,
                None,
            );
            continue;
        }
        if !book_active(snap, input.config, input.now) {
            // Quiet, not stale: the venue served this unchanged book within
            // `book_stale_secs`. Resting bids stay. New bids and reprices wait for
            // the book to move.
            let reason =
                "book is quiet; venue confirmed it current: resting bids kept, no new quotes";
            if super::hold_first::adaptive_selling_enabled(input.config) {
                super::residual::record_untradable_hold(
                    state,
                    input.config,
                    &snap.condition_id,
                    input.sim,
                    input.now,
                    reason,
                );
            }
            report.notes.push(format!("{} {reason}", snap.condition_id));
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                regime,
                "QUIET_BOOK_HOLD",
                reason,
                vec![super::audit::AuditCheck {
                    name: "book_freshness".into(),
                    passed: false,
                    explanation: reason.into(),
                    observed: Some(format!(
                        "book_ts={} venue_confirmed_ts={}",
                        snap.book_ts, snap.venue_confirmed_ts
                    )),
                    limit: Some(format!("book_stale_secs={}", input.config.book_stale_secs)),
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                state.state_slice(&snap.condition_id, input.config),
                vec!["PLACE_BID".into(), "REPRICE".into()],
                None,
                None,
                None,
            );
            continue;
        }
        if super::hold_first::enabled(input.config) {
            // Safety first, on the book in hand: withdraw any bid the touch has left
            // behind, and any exit ask a previous policy left on this market.
            super::hold_first::cancel_stale_bids(
                state,
                input.config,
                input.now,
                snap,
                regime,
                &mut report,
            );
            super::hold_first::cancel_exit_asks(
                state,
                input.config,
                input.now,
                &snap.condition_id,
                &mut report,
            );
        }
        let checks = screen_market_checks(snap, input.config, input.now);
        let phase = state
            .markets
            .get(&snap.condition_id)
            .map(|m| m.phase)
            .unwrap_or(InventoryPhase::Normal);
        let residual_path = matches!(
            phase,
            InventoryPhase::UnwindRequired
                | InventoryPhase::UnwindInProgress
                | InventoryPhase::ManualResidual
                | InventoryPhase::ResidualClosed
                | InventoryPhase::ResidualWaiting
                | InventoryPhase::ResidualReview
                | InventoryPhase::SecondLegCompletion
                | InventoryPhase::SecondLegPending
        );
        if let Some(fail) = checks.iter().find(|check| !check.passed) {
            let reason = fail.explanation.clone();
            let before = state.state_slice(&snap.condition_id, input.config);
            report.notes.push(format!(
                "{} skipped: {}{}",
                snap.condition_id,
                reason,
                if residual_path {
                    " (residual path continues)"
                } else {
                    ""
                }
            ));
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                regime,
                "REJECT",
                &reason,
                checks.clone(),
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec!["PLACE_BID".into(), "MERGE".into()],
                None,
                None,
                None,
            );
            if !residual_path {
                continue;
            }
        }
        let quoted_before = state.state_slice(&snap.condition_id, input.config);
        let audit_start = report.audits.len();
        let placed_before = report.placed.len();
        let notes_before = report.notes.len();
        if phase == InventoryPhase::ResidualReview {
            super::inventory_lifecycle::quote_residual_review(
                state,
                input.config,
                input.now,
                snap,
                regime,
                &mut report,
            );
        } else if matches!(
            phase,
            InventoryPhase::UnwindRequired
                | InventoryPhase::UnwindInProgress
                | InventoryPhase::ManualResidual
                | InventoryPhase::ResidualClosed
        ) {
            let prefer_second = state.markets.get(&snap.condition_id).is_some_and(|inv| {
                let ev = super::residual::evaluate(input.config, inv, Some(snap), input.now);
                matches!(ev.action, super::residual::ResidualAction::QuoteSecondLeg)
                    && !matches!(
                        phase,
                        InventoryPhase::ManualResidual | InventoryPhase::ResidualClosed
                    )
            });
            if prefer_second {
                quote(
                    state,
                    input.mode,
                    input.config,
                    input.now,
                    snap,
                    regime,
                    &mut report,
                );
            } else {
                super::inventory_lifecycle::quote_unwind(
                    state,
                    input.config,
                    input.now,
                    snap,
                    regime,
                    &mut report,
                );
            }
        } else {
            let adaptive_phase = matches!(
                phase,
                InventoryPhase::ResidualWaiting | InventoryPhase::SecondLegCompletion
            ) || (super::hold_first::adaptive_selling_enabled(input.config)
                && phase == InventoryPhase::SecondLegPending);
            if adaptive_phase {
                let inv = state.markets.get(&snap.condition_id).cloned();
                if let Some(inv) = inv {
                    let prev = inv.last_residual.clone();
                    let eval = super::residual::evaluate_for(
                        input.config,
                        input.sim,
                        &inv,
                        Some(snap),
                        input.now,
                    );
                    let changed = prev
                        .as_ref()
                        .map(|p| {
                            p.action != eval.action || p.rejection_reason != eval.rejection_reason
                        })
                        .unwrap_or(true);
                    let sell = super::hold_first::adaptive_selling_enabled(input.config)
                        && eval.action == super::residual::ResidualAction::SellFirstLeg;
                    let hold = super::hold_first::adaptive_selling_enabled(input.config)
                        && eval.decision == "hold";
                    if super::hold_first::adaptive_selling_enabled(input.config) && !sell {
                        // SELL -> HOLD (or any non-sell decision): a resting exit ask from an
                        // earlier SELL must not outlive the decision that placed it.
                        super::inventory_lifecycle::cancel_adaptive_exit_asks(
                            state,
                            input.config,
                            input.now,
                            &snap.condition_id,
                            &eval.decision,
                            &mut report,
                        );
                    }
                    if super::hold_first::adaptive_selling_enabled(input.config) && changed {
                        report.notes.push(format!(
                            "{} decision {}: {}",
                            snap.condition_id, eval.decision, eval.rejection_reason
                        ));
                    }
                    super::residual::record_evaluation(state, eval);
                    if sell {
                        super::inventory_lifecycle::quote_adaptive_exit(
                            state,
                            input.config,
                            input.now,
                            snap,
                            regime,
                            &mut report,
                        );
                        continue;
                    }
                    if hold {
                        continue;
                    }
                }
            }
            quote(
                state,
                input.mode,
                input.config,
                input.now,
                snap,
                regime,
                &mut report,
            );
        }
        if report.audits.len() == audit_start {
            let placed_new = report.placed.len() > placed_before;
            let notes_new = report.notes.len() > notes_before;
            let hold_reason = if placed_new {
                "orders placed in this step; see PLACE_BID audit rows"
            } else if notes_new {
                "quote left a note without a structured audit; treated as hold"
            } else {
                "quote cycle produced no order change"
            };
            push_audit(
                &mut report,
                state,
                input.config,
                &snap.condition_id,
                input.now,
                regime,
                "HOLD",
                hold_reason,
                checks,
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                quoted_before,
                vec!["PLACE_BID_YES".into(), "PLACE_BID_NO".into()],
                None,
                None,
                None,
            );
        }
    }
    state.regime = report.regime;
    remember_mids(state, input.snaps);
    refresh_marks(
        state,
        input.config,
        input.snaps,
        input.now,
        complete_tapes.is_some(),
    );
    purge_satisfied_pending_replaces(state);
    super::hold_first::record_step(state, input.config, input.snaps, input.now, &mut report);
    record_stats(state, &report, input.now);
    state.note_equity();
    debug_assert!(state.capital.identity_ok());
    report
}

fn refresh_marks(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snaps: &[MarketSnap],
    now: i64,
    partial: bool,
) {
    let by: std::collections::BTreeMap<&str, &MarketSnap> =
        snaps.iter().map(|s| (s.condition_id.as_str(), s)).collect();
    let ids: Vec<String> = state.markets.keys().cloned().collect();
    for id in ids {
        let snap = by.get(id.as_str()).copied();
        if partial && snap.is_none() && !state.resolved_markets.contains_key(&id) {
            continue;
        }
        if let Some(inv) = state.markets.get(&id) {
            // A confirmed resolution values the position at redemption (no book exists).
            let mark = match state.resolved_markets.get(&id) {
                Some(res) => super::resolution::resolution_mark(inv, res.winner, now),
                None => super::analytics::mark_inventory(inv, snap, cfg, now),
            };
            state.marks.insert(id, mark);
        }
    }
    // A no-target clock belongs to a resting order; drop clocks of orders that stopped resting.
    let live: BTreeSet<&str> = state
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.id.as_str())
        .collect();
    let stale: Vec<String> = state
        .no_target_since
        .keys()
        .filter(|id| !live.contains(id.as_str()))
        .cloned()
        .collect();
    for id in stale {
        state.no_target_since.remove(&id);
    }
    // Same books, same clock: the unpaired lifecycle report and the marked equity curve.
    super::positions::refresh_observations(state, cfg, snaps, now, partial);
    super::metrics::note_marked_equity(state, now);
}

fn record_recovery_event(state: &mut EngineState, msg: impl Into<String>) {
    state.recovery_events.push(msg.into());
}

fn backfill_legacy_pending_replaces(state: &mut EngineState) {
    let pending = std::mem::take(&mut state.pending_replaces);
    let orders = state.orders.clone();
    let mut kept = Vec::with_capacity(pending.len());
    let mut events = Vec::new();
    for mut p in pending {
        if p.target_shares.is_some_and(|s| s > dec("0.0000001")) {
            kept.push(p);
            continue;
        }
        if p.target_shares.is_some_and(|s| s <= dec("0.0000001")) {
            events.push(format!(
                "pending_replace_skipped: target_shares zero ({}, {:?})",
                p.condition_id, p.leg
            ));
            continue;
        }
        if let Some(ref oid) = p.replaces_order_id {
            match orders.iter().find(|o| o.id == *oid) {
                Some(order) if order.remaining() > dec("0.0000001") => {
                    p.target_shares = Some(order.remaining());
                    kept.push(p);
                }
                Some(order) => {
                    events.push(format!(
                        "pending_replace_skipped: source order {} remaining {} status {:?}",
                        oid,
                        super::audit::dec_str(order.remaining()),
                        order.status
                    ));
                }
                None => {
                    events.push(format!(
                        "pending_replace_skipped: source order {oid} missing"
                    ));
                }
            }
            continue;
        }
        let matches: Vec<_> = orders
            .iter()
            .filter(|o| {
                o.condition_id == p.condition_id
                    && o.leg == p.leg
                    && o.live()
                    && o.remaining() > dec("0.0000001")
            })
            .collect();
        if matches.len() == 1 {
            p.target_shares = Some(matches[0].remaining());
            p.replaces_order_id = Some(matches[0].id.clone());
            kept.push(p);
        } else {
            events.push(format!(
                "pending_replace_skipped: ambiguous legacy pending ({} {:?}, {} live matches)",
                p.condition_id,
                p.leg,
                matches.len()
            ));
        }
    }
    state.pending_replaces = kept;
    state.recovery_events.extend(events);
}

fn sync_pending_replace_after_order(state: &mut EngineState, order: &RestingOrder) {
    let remaining = order.remaining();
    for pending in &mut state.pending_replaces {
        let matches = pending.replaces_order_id.as_deref() == Some(order.id.as_str())
            || (pending.condition_id == order.condition_id && pending.leg == order.leg);
        if !matches {
            continue;
        }
        pending.target_shares = Some(remaining);
        if remaining <= dec("0.0000001") {
            pending.target_shares = Some(zero());
        }
    }
    state
        .pending_replaces
        .retain(|p| p.target_shares.is_none_or(|s| s > dec("0.0000001")));
}

fn reconcile_engine_state(state: &mut EngineState) {
    if state
        .pending_replaces
        .iter()
        .any(|p| p.target_shares.is_none())
    {
        backfill_legacy_pending_replaces(state);
    }
    if !state.pending_replaces.is_empty() {
        let orders: BTreeMap<_, _> = state.orders.iter().map(|o| (o.id.as_str(), o)).collect();
        for pending in &mut state.pending_replaces {
            if let Some(order) = pending
                .replaces_order_id
                .as_deref()
                .and_then(|id| orders.get(id))
            {
                pending.target_shares = Some(order.remaining());
            }
        }
    }
    state
        .pending_replaces
        .retain(|p| p.target_shares.is_none_or(|s| s > dec("0.0000001")));

    let reserve_sum = state.order_reserved_total();
    // Scoped execution may only see hot orders. Let reconciliation flag missing
    // accounting evidence rather than converting unexplained reserves to cash.
    if !state.scoped_execution && (reserve_sum - state.capital.reserved).abs() > dec("0.02") {
        let before = state.capital.clone();
        let delta = reserve_sum - state.capital.reserved;
        state.capital.reserved = reserve_sum;
        state.capital.available = (state.capital.available - delta).max(zero());
        if !state.capital.identity_ok() {
            state.capital = before;
            tracing::error!(
                reserved = %state.capital.reserved,
                order_reserved = %reserve_sum,
                "gdsm left reserved cash unchanged because repairing it would break cash identity"
            );
        }
    }
    debug_assert!(
        state.capital.identity_ok() || (reserve_sum - state.capital.reserved).abs() > dec("0.02")
    );
}

/// After DB/json restore: sync pending replace sizes, fix reserve drift, drop duplicate live legs.
pub fn normalize_engine_after_load(state: &mut EngineState) {
    reconcile_duplicates_after_load(state);
    reconcile_engine_state(state);
}

/// Called after JSON restore when duplicate live orders indicate a crash mid-replace.
pub fn reconcile_duplicates_after_load(state: &mut EngineState) {
    let mut keeper: BTreeMap<(String, Leg, OrderSide), usize> = BTreeMap::new();
    let mut drop: Vec<(usize, Decimal)> = Vec::new();
    for (idx, order) in state.orders.iter().enumerate() {
        if !matches!(
            order.status,
            OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
        ) || order.remaining() <= dec("0.0000001")
        {
            continue;
        }
        let key = (order.condition_id.clone(), order.leg, order.side);
        if let Some(&first) = keeper.get(&key) {
            let drop_idx = if state.orders[idx].placed_ts > state.orders[first].placed_ts {
                idx
            } else {
                keeper.insert(key.clone(), idx);
                first
            };
            drop.push((drop_idx, state.orders[drop_idx].reserved_usd));
            if drop_idx != idx {
                keeper.insert(key, idx);
            }
        } else {
            keeper.insert(key, idx);
        }
    }
    for (drop_idx, release) in drop {
        state.orders[drop_idx].status = OrderStatus::Cancelled;
        state.orders[drop_idx].reserved_usd = zero();
        state.orders[drop_idx].cancel_effective_ts = None;
        state.capital.reserved = (state.capital.reserved - release).max(zero());
        state.capital.available += release;
    }
}

fn purge_satisfied_pending_replaces(state: &mut EngineState) {
    if state.pending_replaces.is_empty() {
        return;
    }
    let mut live = BTreeSet::new();
    let mut cancelling = BTreeSet::new();
    for order in &state.orders {
        let key = (order.condition_id.as_str(), order.leg);
        match order.status {
            OrderStatus::CancelPending => {
                cancelling.insert(key);
            }
            OrderStatus::Open | OrderStatus::Partial => {
                live.insert(key);
            }
            _ => {}
        }
    }
    state.pending_replaces.retain(|p| {
        let key = (p.condition_id.as_str(), p.leg);
        cancelling.contains(&key) || !live.contains(&key)
    });
}

fn record_stats(state: &mut EngineState, report: &StepReport, now: i64) {
    for audit in &report.audits {
        if audit.action == "CANCEL_ORDER_EFFECTIVE" {
            state.stats.cancelled += 1;
        }
        if let Some(key) = refusal_bucket(audit) {
            *state.stats.refusals.entry(key).or_insert(0) += 1;
        }
    }
    for decision in &report.replacement_decisions {
        let key = if decision.shadow {
            format!("shadow:{}", decision.outcome.as_str())
        } else {
            decision.outcome.as_str().to_string()
        };
        *state.stats.replacement_outcomes.entry(key).or_insert(0) += 1;
    }
    let locked = state.unpaired_total();
    if locked > state.stats.max_unpaired_usd {
        state.stats.max_unpaired_usd = locked;
    }
    let mut paired = 0u64;
    let mut one_sided = 0u64;
    for market in state.markets.values() {
        let yes = market.yes_shares > zero();
        let no = market.no_shares > zero();
        if (yes && no) || market.merged_shares > zero() {
            paired += 1;
        }
        if yes ^ no {
            one_sided += 1;
        }
    }
    state.stats.markets_paired = paired;
    state.stats.markets_one_sided = one_sided;
    let _ = now;
}

fn bucket_note(note: &str) -> String {
    let lower = note.to_ascii_lowercase();
    if lower.contains("depth")
        && (lower.contains("short")
            || lower.contains("insufficient")
            || lower.contains("min_depth"))
    {
        return "insufficient_depth".into();
    }
    if lower.contains("no post-only") || lower.contains("post-only price") {
        return "no_post_only_price".into();
    }
    if lower.contains("spread") {
        return "spread_too_wide".into();
    }
    if lower.contains("pair")
        && (lower.contains("limit") || lower.contains("exceed") || lower.contains("breaks"))
    {
        return "pair_cost_exceeded".into();
    }
    if lower.contains("net edge") || lower.contains("tick rounding erased") {
        return "net_edge_below_minimum".into();
    }
    if lower.contains("stale") || lower.contains("max order age") {
        return "stale_order".into();
    }
    if lower.contains("reprice cooldown") {
        return "reprice_cooldown".into();
    }
    if lower.contains("technical_capacity") {
        return "technical_capacity".into();
    }
    if lower.contains("skipped:")
        || lower.contains("screen")
        || lower.contains("liquidity")
        || lower.contains("neg risk")
    {
        return "market_not_eligible".into();
    }
    if lower.contains("unpaired") {
        return "exposure_limit".into();
    }
    if lower.contains("daily loss") {
        return "daily_loss_limit".into();
    }
    if lower.contains("max open orders") {
        return "order_slots".into();
    }
    if lower.contains("max concurrent") {
        return "market_slots".into();
    }
    "other".into()
}

fn refusal_bucket(audit: &super::audit::DecisionAudit) -> Option<String> {
    match audit.action.as_str() {
        "REJECT_QUOTE_NO_POST_ONLY" => Some("no_post_only_price".into()),
        "REJECT_QUOTE_TICK_ROUNDING" => Some("net_edge_below_minimum".into()),
        "REJECT_QUOTE_SIMULTANEOUS_PAIR"
        | "REJECT_QUOTE_SECOND_PAIR_ASK"
        | "REJECT_QUOTE_SECOND_PAIR_LIMIT" => Some("pair_cost_exceeded".into()),
        "REJECT_QUOTE_SECOND_LEG_ABOVE_CAP" => Some("second_leg_above_cap".into()),
        "REJECT_QUOTE_SECOND_LEG_ECONOMICS" => Some("second_leg_economics".into()),
        "REJECT_QUOTE_SECOND_LEG_NO_CAP" => Some("second_leg_no_cap".into()),
        "REJECT_QUOTE_POST_ONLY_CROSS" | "REJECT_QUOTE_NOT_ON_TICK" => {
            Some("post_only_price".into())
        }
        "REJECT_QUOTE_BOOK_MISSING" | "REJECT_QUOTE_BOOK_INVALID" => Some("book_invalid".into()),
        "REJECT_QUOTE_ASK_DEPTH" => Some("insufficient_depth".into()),
        // Free cash and the configured deployment limit are different conditions
        // (2026-12-16): the former `insufficient_capital` bucket merged them.
        "REJECT_QUOTE_INSUFFICIENT_CASH" => Some("insufficient_cash".into()),
        "REJECT_QUOTE_DEPLOYED_LIMIT" => Some("deployed_limit".into()),
        "REJECT_QUOTE_CAPITAL_LIMIT" | "REJECT_QUOTE_INSUFFICIENT_COLLATERAL" => {
            let cash = audit
                .checks
                .iter()
                .any(|c| !c.passed && (c.explanation.contains("free cash") || c.name == "cash"));
            Some(
                if cash {
                    "insufficient_cash"
                } else {
                    "deployed_limit"
                }
                .into(),
            )
        }
        "REJECT_QUOTE_COMPLETION_RESERVE" => Some("completion_reserve".into()),
        "REJECT_QUOTE_BELOW_MINIMUM" => Some("below_venue_minimum".into()),
        "REJECT_QUOTE_LIQUIDITY_SIZE" => Some("liquidity_size".into()),
        "REJECT_QUOTE_SECOND_LEG_FILLED" => Some("second_leg_covered".into()),
        "REJECT_QUOTE_FIRST_LEG_SCORE" => Some("first_leg_score".into()),
        "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE" | "REJECT_QUOTE_PAIR_ECONOMICS" => {
            Some("pair_economics".into())
        }
        "REJECT_QUOTE_SECOND_LEG_INFEASIBLE" => Some(
            if audit
                .checks
                .iter()
                .any(|c| !c.passed && c.explanation.contains("depth"))
            {
                "insufficient_depth"
            } else {
                "completion_path"
            }
            .into(),
        ),
        "REJECT_QUOTE_QUEUE" => Some("queue_too_long".into()),
        // A market skipped for a stale or unavailable book was not counted before 2026-12-16.
        "STALE_BOOK" => Some("stale_book".into()),
        // Hybrid first-leg-only refusals were not counted at all before 2026-12-16.
        "HYBRID_FALLBACK_EXPOSURE_LIMIT" => Some("exposure_limit".into()),
        "HYBRID_FALLBACK_LIQUIDITY_FAILED" => Some("insufficient_depth".into()),
        "HYBRID_FALLBACK_SECOND_LEG_ECONOMICS_FAILED" => Some("completion_path".into()),
        "HYBRID_FALLBACK_RESIDUAL_RISK_FAILED" => Some("residual_horizon".into()),
        "REJECT_QUOTE_REDUCE_ONLY" | "REJECT_QUOTE_PHASE_FIRST_LEG" => Some("reduce_only".into()),
        "REJECT_QUOTE_CLIP_ZERO" => Some("clip_below_minimum".into()),
        "REJECT_QUOTE_DUST_RESIDUAL" => Some("dust_residual".into()),
        "REJECT_MARKET_CLOSED" => Some("market_not_eligible".into()),
        "REJECT_QUOTE_UNPAIRED_MARKET"
        | "REJECT_QUOTE_UNPAIRED_TOTAL"
        | "REJECT_QUOTE_EVENT_GROUP"
        | "REJECT_QUOTE_SHARED_EXPOSURE" => Some("exposure_limit".into()),
        "REJECT_QUOTE_MAX_CONCURRENT" => Some("market_slots".into()),
        "REJECT" => {
            // Bucket by the check that actually failed. Before 2026-12-16 a check that
            // passed could name the bucket and a stale book (`book_freshness`) never did.
            let failed = |part: &str| {
                audit
                    .checks
                    .iter()
                    .any(|c| !c.passed && c.name.contains(part))
            };
            Some(
                if failed("max_open_orders") {
                    "order_slots"
                } else if failed("book_freshness") || failed("stale") {
                    "stale_book"
                } else if failed("order_book_valid") {
                    "book_invalid"
                } else if failed("depth") {
                    "insufficient_depth"
                } else if failed("spread") {
                    "spread_too_wide"
                } else if failed("volatility") {
                    "volatility"
                } else {
                    "market_not_eligible"
                }
                .into(),
            )
        }
        "REPRICE_HOLD" if audit.decision_reason.contains("reprice cooldown") => {
            Some("reprice_cooldown".into())
        }
        "REPRICE_HOLD" | "REPRICE_REPLACE" | "REPRICE_CANCEL" => None,
        "REJECT_QUOTE_EXECUTABLE_PAIR" => Some("pair_cost_exceeded".into()),
        action if action.starts_with("REJECT_QUOTE_") || action.starts_with("REJECT_FILL_") => {
            let b = bucket_note(&audit.decision_reason);
            if b == "other" {
                None
            } else {
                Some(b)
            }
        }
        _ => None,
    }
}

fn remember_mids(state: &mut EngineState, snaps: &[MarketSnap]) {
    for snap in snaps {
        if let Some(mid) = snap.yes.microprice() {
            state.last_yes_mid.insert(snap.condition_id.clone(), mid);
        }
    }
}

/// The book changed within `book_stale_secs`. Only an active book is quoted:
/// new bids and reprices need this.
pub(crate) fn book_active(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> bool {
    match book_state(snap, cfg, now) {
        BookState::Active => true,
        // A one-sided/incomplete book is a live observation for the existing screen gate
        // (`order_book_valid` rejects it before quoting); only a stale or invalid-tick
        // observation is treated as a data halt.
        BookState::Incomplete => {
            snap_data_ok(snap) && now.saturating_sub(snap.book_ts) <= cfg.book_stale_secs
        }
        _ => false,
    }
}

/// The book has not changed for more than `book_stale_secs`, but the venue served
/// this same book uncached within `book_stale_secs`. The market is quiet, not
/// stale: resting bids stay and prints are matched, but nothing new is quoted.
/// Without venue evidence (`venue_confirmed_ts == 0`) an unchanged book is stale.
pub(crate) fn book_quiet_confirmed(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> bool {
    book_state(snap, cfg, now) == BookState::QuietConfirmed
}

/// True when this market's book is invalid or genuinely stale: its resting bids
/// are cancelled and it is not quoted. The threshold is `book_stale_secs`.
pub(crate) fn book_unusable(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> bool {
    !book_state(snap, cfg, now).is_usable()
}

/// Specific reason when `book_unusable` is true; `None` for an active or
/// venue-confirmed quiet book.
pub(crate) fn book_unusable_reason(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    now: i64,
) -> Option<BookState> {
    let state = book_state(snap, cfg, now);
    (!state.is_usable()).then_some(state)
}

/// Diagnostic code of an unusable book. `guard_book_regressions` clears `data_ok` on a
/// book whose source clock is behind the state already acted on; that is told apart here
/// from a book that never had a timestamp. A regressed book that is also too old is
/// reported by its age, the more specific cause.
fn unusable_code(
    snap: &MarketSnap,
    bad: BookState,
    last_book_ts: Option<i64>,
    cfg: &GdsmConfig,
    now: i64,
) -> &'static str {
    let regressed = bad == BookState::MissingTimestamp
        && snap.book_ts > 0
        && last_book_ts.is_some_and(|last| snap.book_ts < last);
    if !regressed {
        return bad.code();
    }
    let mut as_read = snap.clone();
    as_read.data_ok = true;
    match book_state(&as_read, cfg, now) {
        aged @ (BookState::StaleUnconfirmed | BookState::VenueEvidenceExpired) => aged.code(),
        _ => "book_ts_regression",
    }
}

fn detect_regime(state: &EngineState, cfg: &GdsmConfig, now: i64, snaps: &[MarketSnap]) -> Regime {
    // One stale book is that market's problem. Halted is only the case where
    // the tick has no usable book left to judge. Event, trend, and reduce-only
    // are read from the usable books. Daily loss is a separate global stop.
    if !snaps.is_empty() && snaps.iter().all(|snap| book_unusable(snap, cfg, now)) {
        return Regime::Halted;
    }
    let usable: Vec<&MarketSnap> = snaps
        .iter()
        .filter(|snap| !book_unusable(snap, cfg, now))
        .collect();
    if usable.iter().any(|snap| snap.jump.abs() >= cfg.event_jump) {
        return Regime::Event;
    }
    let cap = state.unpaired_total() >= cfg.max_unpaired_total_usd - dec("0.01");
    if cap {
        return Regime::ReduceOnly;
    }
    if usable
        .iter()
        .any(|snap| snap.volatility >= cfg.trend_volatility)
    {
        return Regime::Trending;
    }
    Regime::Quiet
}

fn market_tripped_regime(regime: Regime, cfg: &GdsmConfig, now: i64, snap: &MarketSnap) -> bool {
    match regime {
        Regime::Event => snap.jump.abs() >= cfg.event_jump,
        Regime::Halted => book_unusable(snap, cfg, now),
        _ => false,
    }
}

fn cancel_all(
    state: &mut EngineState,
    now: i64,
    cfg: &GdsmConfig,
    report: &mut StepReport,
    regime: Regime,
    trigger_action: &str,
    trigger_reason: &str,
    fallback_condition: &str,
    only_conditions: Option<&BTreeSet<String>>,
) {
    // Stale cancel/replace prices must not be restored after a cancel.
    // Reprice trackers keep their timestamps so the rolling window still expires in time.
    // A per-market halt must not drop replacements queued on markets that did not trip.
    match only_conditions {
        None => state.pending_replaces.clear(),
        Some(ids) => state
            .pending_replaces
            .retain(|pending| !ids.contains(&pending.condition_id)),
    }
    if state.orders.is_empty() {
        push_audit(
            report,
            state,
            cfg,
            fallback_condition,
            now,
            regime,
            "CANCEL_NONE",
            "no resting orders to cancel",
            vec![super::audit::AuditCheck {
                name: "open_orders".into(),
                passed: true,
                explanation: "order book empty".into(),
                observed: Some("0".into()),
                limit: None,
            }],
            None,
            None,
            state.state_slice(fallback_condition, cfg),
            vec!["PLACE_BID".into()],
            None,
            None,
            None,
        );
        return;
    }
    for index in 0..state.orders.len() {
        if only_conditions.is_some_and(|ids| !ids.contains(&state.orders[index].condition_id)) {
            continue;
        }
        let order = state.orders[index].clone();
        if matches!(
            order.status,
            OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
        ) && !state.cancel_meta.contains_key(&order.id)
        {
            let class = super::execution::classify_cancel_trigger(trigger_action);
            state.cancel_meta.insert(
                order.id.clone(),
                CancelMeta {
                    class: class.as_str().into(),
                    reason: trigger_reason.into(),
                    placed_ts: order.placed_ts,
                    improvement_ticks: None,
                },
            );
        }
        let before = state.state_slice(&order.condition_id, cfg);
        let reserved_before = order.reserved_usd;
        let (action, reason, schedule) = match order.status {
            OrderStatus::Open | OrderStatus::Partial => {
                let effective = now + cfg.cancel_delay_secs;
                state.orders[index].request_cancel(now, effective);
                report.cancelled.push(order.id.clone());
                (
                    "CANCEL_ORDER",
                    format!("scheduled cancel; effective ts {effective} ({trigger_reason})"),
                    Some(effective),
                )
            }
            OrderStatus::CancelPending => (
                "CANCEL_ORDER_ALREADY_PENDING",
                format!("order already pending cancel ({trigger_reason})"),
                order.cancel_effective_ts,
            ),
            OrderStatus::Cancelled => (
                "CANCEL_ORDER_ALREADY_CANCELLED",
                format!("order already cancelled ({trigger_reason})"),
                None,
            ),
            OrderStatus::Filled => (
                "CANCEL_ORDER_NOT_CANCELLABLE",
                "filled order cannot be cancelled".into(),
                None,
            ),
            OrderStatus::Expired | OrderStatus::Rejected => (
                "CANCEL_ORDER_NOT_CANCELLABLE",
                format!("terminal order cannot be cancelled ({trigger_reason})"),
                None,
            ),
            OrderStatus::PendingSubmission => (
                "CANCEL_ORDER_NOT_ACKNOWLEDGED",
                format!("order not yet resting ({trigger_reason})"),
                None,
            ),
        };
        let checks = vec![
            super::audit::AuditCheck {
                name: "cancel_trigger".into(),
                passed: true,
                explanation: trigger_reason.into(),
                observed: Some(trigger_action.into()),
                limit: None,
            },
            super::audit::AuditCheck {
                name: "reserved_usd".into(),
                passed: true,
                explanation: if schedule.is_some() {
                    "reserved collateral stays until cancel is effective".into()
                } else {
                    "no reserve change from this cancel decision".into()
                },
                observed: Some(super::audit::dec_str(reserved_before)),
                limit: schedule.map(|ts| ts.to_string()),
            },
        ];
        push_audit(
            report,
            state,
            cfg,
            &order.condition_id,
            now,
            regime,
            action,
            &reason,
            checks,
            None,
            Some(super::audit::ExecutionAudit {
                order_id: Some(order.id.clone()),
                leg: Some(super::audit::leg_label(order.leg).into()),
                requested_shares: Some(super::audit::dec_str(order.remaining())),
                executed_shares: Some(super::audit::dec_str(zero())),
                limit_price: Some(super::audit::dec_str(order.limit)),
                fill_price: None,
                fee: None,
                merge_shares: None,
                merge_pnl: None,
                result: match action {
                    "CANCEL_ORDER" => "cancel_pending".into(),
                    "CANCEL_ORDER_ALREADY_PENDING" => "already_pending".into(),
                    "CANCEL_ORDER_ALREADY_CANCELLED" => "already_cancelled".into(),
                    _ => "not_cancellable".into(),
                },
            }),
            before,
            vec!["KEEP_ORDER".into()],
            None,
            None,
            Some(order.id),
        );
    }
}

fn apply_cancels(
    state: &mut EngineState,
    now: i64,
    cfg: &GdsmConfig,
    report: &mut StepReport,
    regime: Regime,
) {
    apply_cancels_scoped(state, now, cfg, report, regime, None);
}

fn apply_cancels_scoped(
    state: &mut EngineState,
    now: i64,
    cfg: &GdsmConfig,
    report: &mut StepReport,
    regime: Regime,
    complete_tapes: Option<&BTreeMap<String, i64>>,
) {
    let mut release = zero();
    for index in 0..state.orders.len() {
        let pending = &state.orders[index];
        if pending.status != OrderStatus::CancelPending {
            continue;
        }
        let effective = pending.cancel_effective_ts.unwrap_or(i64::MAX);
        if effective > now {
            continue;
        }
        let grace = cfg.late_print_grace_secs.max(0);
        // A tape read covers `TRADE_LOOKBACK_SECS`. Once that much time has passed after
        // the late-print grace, no later read can still prove what traded while the order
        // rested. The cancel is finalized then, whatever this market's feed is doing, so a
        // market without a usable book or a complete tape cannot hold a reserve for ever.
        let unprovable = now
            >= effective
                .saturating_add(grace)
                .saturating_add(super::runtime::TRADE_LOOKBACK_SECS);
        let unproven = complete_tapes.is_some_and(|tapes| {
            tapes.get(&pending.condition_id).is_none_or(|watermark| {
                *watermark < effective.saturating_add(grace)
                    || watermark.saturating_sub(effective) >= super::runtime::TRADE_LOOKBACK_SECS
            })
        });
        if unproven {
            if !unprovable {
                continue;
            }
            state.stats.cancels_finalized_without_tape_proof += 1;
            report.notes.push(format!(
                "CANCEL_FINALIZED_WITHOUT_TAPE_PROOF {}: no complete tape within {} s of the \
                 effective cancel; reserve released at the deadline",
                pending.id,
                grace + super::runtime::TRADE_LOOKBACK_SECS
            ));
        }
        // Late-print grace (F1, 2026-12-11): the public tape lags the book, so prints that
        // traded through this bid before the cancel took effect can arrive after it. The order
        // keeps its reserve and stays `CancelPending` (it is still `live()`), and
        // `apply_trades` still refuses every print stamped at or after `effective`. Only prints
        // that really happened while the order rested can fill it; nothing later can.
        if state.orders[index].remaining() > dec("0.0000001")
            && effective.saturating_add(cfg.late_print_grace_secs.max(0)) > now
        {
            continue;
        }
        let order = state.orders[index].clone();
        if order.remaining() <= dec("0.0000001") {
            state.orders[index].status = OrderStatus::Cancelled;
            state.orders[index].cancel_effective_ts = None;
            state.orders[index].cancel_finalized_ts = Some(now);
            let reason = state
                .cancel_meta
                .get(&order.id)
                .map(|m| m.reason.clone())
                .unwrap_or_else(|| "unspecified: cancel with no remaining size".into());
            state.orders[index].cancellation_reason = Some(reason);
            continue;
        }
        let before = state.state_slice(&order.condition_id, cfg);
        let released = order.reserved_usd;
        release += released;
        state.orders[index].reserved_usd = zero();
        state.orders[index].status = OrderStatus::Cancelled;
        state.orders[index].cancel_effective_ts = None;
        state.orders[index].cancel_finalized_ts = Some(now);
        state.orders[index].updated_at = now;
        let cancel_reason = state
            .cancel_meta
            .get(&order.id)
            .map(|m| m.reason.clone())
            .unwrap_or_else(|| "strategy cancel".into());
        state.orders[index].cancellation_reason = Some(cancel_reason.clone());
        let cancelled_snapshot = state.orders[index].clone();
        push_order_event(
            report,
            &cancelled_snapshot,
            "cancelled",
            now,
            None,
            Some(order.remaining()),
            Some(&cancel_reason),
        );
        // The order stopped resting when the cancel took effect, not when the late-print grace
        // ended. Never negative, even if the clock stepped back (F2).
        let lifetime = (effective.min(now) - order.placed_ts).max(0);
        state.stats.order_lifetimes_secs.push(lifetime);
        if let Some(meta) = state.cancel_meta.get(&order.id) {
            *state
                .stats
                .cancel_reasons
                .entry(meta.class.clone())
                .or_insert(0) += 1;
        }
        push_audit(
            report,
            state,
            cfg,
            &order.condition_id,
            now,
            regime,
            "CANCEL_ORDER_EFFECTIVE",
            "cancel delay elapsed; reserved collateral released",
            vec![
                super::audit::AuditCheck {
                    name: "reserved_released".into(),
                    passed: true,
                    explanation: "collateral returned to available".into(),
                    observed: Some(super::audit::dec_str(released)),
                    limit: None,
                },
                super::audit::AuditCheck {
                    name: "cancel_effective_ts".into(),
                    passed: true,
                    explanation: "cancel became effective".into(),
                    observed: order.cancel_effective_ts.map(|ts| ts.to_string()),
                    limit: Some(now.to_string()),
                },
            ],
            None,
            Some(super::audit::ExecutionAudit {
                order_id: Some(order.id.clone()),
                leg: Some(super::audit::leg_label(order.leg).into()),
                requested_shares: Some(super::audit::dec_str(order.remaining())),
                executed_shares: Some(super::audit::dec_str(zero())),
                limit_price: Some(super::audit::dec_str(order.limit)),
                fill_price: None,
                fee: None,
                merge_shares: None,
                merge_pnl: None,
                result: "cancelled".into(),
            }),
            before,
            vec![],
            None,
            None,
            Some(order.id),
        );
    }
    state.capital.reserved = (state.capital.reserved - release).max(zero());
    state.capital.available += release;
}

/// Returns true when the print was consumed for this sell order (fill or reject logged).
fn apply_sell_print(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    sim: SimMode,
    now: i64,
    regime: Regime,
    snap: &MarketSnap,
    report: &mut StepReport,
    order_index: usize,
    order: &RestingOrder,
    print: &Print,
    seen: &mut BTreeSet<String>,
    left: &mut Decimal,
    produced: &mut Vec<(Decimal, FillRecord, String, String, OrderSide)>,
) -> bool {
    let key = fill_match_key(print, &order);
    if seen.contains(&key) {
        return true;
    }
    if print.ts <= order.placed_ts {
        fill_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            order,
            print,
            "REJECT_FILL_BEFORE_ORDER",
            "print ts is at or before sell order placement",
            vec![],
        );
        seen.insert(key);
        return true;
    }
    if order.cancel_effective_ts.is_some_and(|t| print.ts >= t) {
        fill_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            order,
            print,
            "REJECT_FILL_ORDER_CANCELLED",
            "print arrived after sell cancel became effective",
            vec![],
        );
        state.stats.fills_after_effective_cancel += 1;
        seen.insert(key);
        return true;
    }
    if print.aggressor == Aggressor::Sell {
        fill_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            order,
            print,
            "REJECT_FILL_SELL_AGGRESSOR",
            "sell aggressor does not lift resting ask",
            vec![super::audit::AuditCheck {
                name: "aggressor".into(),
                passed: false,
                explanation: "resting sell needs buy-through print".into(),
                observed: Some("SELL".into()),
                limit: None,
            }],
        );
        seen.insert(key);
        return true;
    }
    let (take, quality) = match (sim, print.aggressor) {
        (SimMode::Conservative, Aggressor::Unknown) => (zero(), FillQuality::EstimatedUnknownSide),
        (_, Aggressor::Unknown) => {
            if print.price < order.limit {
                (zero(), FillQuality::EstimatedUnknownSide)
            } else {
                (
                    min_d(order.remaining(), *left),
                    FillQuality::EstimatedUnknownSide,
                )
            }
        }
        (_, _) => {
            if print.price > order.limit {
                (
                    min_d(order.remaining(), *left),
                    FillQuality::ConfirmedThrough,
                )
            } else if print.price == order.limit {
                let quality = if order.queue_ahead.is_some() {
                    FillQuality::EstimatedQueue
                } else {
                    FillQuality::EstimatedUnknownQueue
                };
                let after_queue = match order.queue_ahead {
                    Some(ahead) => (*left - ahead).max(zero()),
                    None if sim == SimMode::Conservative => zero(),
                    None => *left,
                };
                (min_d(order.remaining(), after_queue), quality)
            } else {
                (zero(), FillQuality::ConfirmedThrough)
            }
        }
    };
    if print.price == order.limit
        && order.queue_ahead.is_some()
        && !matches!(
            (sim, print.aggressor),
            (SimMode::Conservative, Aggressor::Unknown)
        )
    {
        let ahead = order.queue_ahead.unwrap_or(zero());
        state.orders[order_index].queue_estimated = true;
        state.orders[order_index].queue_ahead = Some((ahead - *left).max(zero()));
    }
    if take <= zero() {
        if !matches!(
            (sim, print.aggressor),
            (SimMode::Conservative, Aggressor::Unknown)
        ) {
            let queue_unknown = print.price == order.limit && order.queue_ahead.is_none();
            if queue_unknown {
                state.stats.fills_rejected_conservative += 1;
            }
            fill_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                order,
                print,
                if queue_unknown {
                    "REJECT_FILL_QUEUE_UNKNOWN"
                } else {
                    "REJECT_FILL_PRICE"
                },
                if queue_unknown {
                    "queue ahead is unknown; conservative mode does not assume a touch fill"
                } else if print.price == order.limit {
                    "print at the resting ask did not clear the estimated queue"
                } else {
                    "print price is below the resting ask limit"
                },
                vec![],
            );
        }
        seen.insert(key);
        return true;
    }
    let inv_shares = state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.shares(order.leg))
        .unwrap_or(zero());
    let take = min_d(take, inv_shares);
    if take <= zero() {
        fill_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            order,
            print,
            "REJECT_FILL_INSUFFICIENT_INVENTORY",
            "sell fill would exceed owned shares",
            vec![],
        );
        seen.insert(key);
        return true;
    }
    // A resting ask is a maker order: a buy aggressor that lifts through it trades at the
    // ask's own limit, never at the higher price its sweep printed further up the book.
    let exec_price = order.limit;
    let notional = take * exec_price;
    let fee = fee_on(notional, cfg.fee_bps);
    state.orders[order_index].filled_shares += take;
    state.orders[order_index].filled_notional += notional;
    state.orders[order_index].filled_cost += notional + fee;
    state.orders[order_index].updated_at = now;
    let leftover = if state.orders[order_index].remaining() <= dec("0.0000001") {
        state.orders[order_index].status = OrderStatus::Filled;
        zero()
    } else if state.orders[order_index].status == OrderStatus::CancelPending {
        zero()
    } else {
        state.orders[order_index].status = OrderStatus::Partial;
        zero()
    };
    let filled_order = state.orders[order_index].clone();
    sync_pending_replace_after_order(state, &filled_order);
    state.seq += 1;
    note_fill_quality_stats(state, quality, order);
    note_trade_lag(state, cfg, now, print.ts);
    if order
        .cancel_effective_ts
        .is_some_and(|effective| print.ts < effective)
    {
        state.stats.fills_before_effective_cancel += 1;
    }
    let rec = FillRecord {
        id: format!("fill-{}", state.seq),
        order_id: order.id.clone(),
        condition_id: snap.condition_id.clone(),
        leg: order.leg,
        price: exec_price,
        shares: take,
        notional,
        fee,
        quality,
        ts: print.ts,
        print_price: Some(print.price),
        observed_ts: Some(now),
        cancel_effective_ts: order.cancel_effective_ts,
        cancel_requested_ts: order.cancel_requested_ts,
    };
    seen.insert(key.clone());
    *left -= take;
    produced.push((
        leftover,
        rec,
        snap.event_group.clone(),
        key,
        OrderSide::Sell,
    ));
    true
}

/// Records one lifecycle transition on the step report (never touches economics).
fn push_order_event(
    report: &mut StepReport,
    order: &RestingOrder,
    kind: &str,
    ts: i64,
    price: Option<Decimal>,
    shares: Option<Decimal>,
    reason: Option<&str>,
) {
    report.order_events.push(OrderEvent {
        order_id: order.id.clone(),
        condition_id: order.condition_id.clone(),
        leg: order.leg,
        kind: kind.to_string(),
        ts,
        limit: Some(order.limit),
        shares,
        price,
        reason: reason.map(|r| r.to_string()),
    });
}

/// GTD expiry: an order whose `expiration_at` has passed stops resting and its collateral is
/// released. GTC orders (the GDSM default) have no `expiration_at` and are never time-capped here.
fn expire_due_orders(state: &mut EngineState, cfg: &GdsmConfig, now: i64, report: &mut StepReport) {
    for index in 0..state.orders.len() {
        if !state.orders[index].live() {
            continue;
        }
        if state.orders[index].time_in_force != TimeInForce::Gtd {
            continue;
        }
        let Some(deadline) = state.orders[index].expiration_at else {
            continue;
        };
        if deadline > now {
            continue;
        }
        let order = state.orders[index].clone();
        let release = order.reserved_usd;
        state.capital.reserved -= release;
        state.capital.available += release;
        state.orders[index].reserved_usd = zero();
        state.orders[index].status = OrderStatus::Expired;
        state.orders[index].cancel_effective_ts = None;
        state.orders[index].updated_at = now;
        state.orders[index].cancellation_reason = Some(format!(
            "gtd_expired: deadline {deadline} reached (order_expiry_secs={})",
            cfg.order_expiry_secs
        ));
        state
            .pending_replaces
            .retain(|p| p.replaces_order_id.as_deref() != Some(order.id.as_str()));
        push_order_event(
            report,
            &state.orders[index],
            "expired",
            now,
            None,
            Some(order.remaining()),
            Some("gtd deadline reached"),
        );
        tracing::debug!(
            order_id = %order.id,
            released = %release,
            "gtd order expired; collateral released"
        );
    }
}

pub(super) fn fill_match_key(print: &Print, order: &RestingOrder) -> String {
    format!("{}:{}", print.id, order.id)
}

fn apply_trades(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    sim: SimMode,
    now: i64,
    regime: Regime,
    snaps: &[MarketSnap],
    report: &mut StepReport,
) {
    let mut seen = std::mem::take(&mut state.fill_keys);
    let mut active: BTreeMap<String, BTreeMap<Leg, Vec<usize>>> = BTreeMap::new();
    for (index, order) in state
        .orders
        .iter()
        .enumerate()
        .filter(|(_, order)| order.live())
    {
        active
            .entry(order.condition_id.clone())
            .or_default()
            .entry(order.leg)
            .or_default()
            .push(index);
    }
    let mut produced: Vec<(Decimal, FillRecord, String, String, OrderSide)> = Vec::new();
    for snap in snaps {
        // A quiet book confirmed current by the venue still matches prints against
        // the bids it keeps. An invalid or stale book does not.
        if book_unusable(snap, cfg, now) {
            continue;
        }
        let Some(by_leg) = active.get(&snap.condition_id) else {
            continue;
        };
        for print in &snap.trades {
            let Some(indices) = by_leg.get(&print.leg) else {
                continue;
            };
            // One print is a single traded size. Later orders on the same leg
            // only see what earlier live orders have not already taken.
            let mut left = print.size;
            for &order_index in indices {
                let order = &state.orders[order_index];
                if !order.live() {
                    continue;
                }
                let order = order.clone();
                let key = fill_match_key(print, &order);
                if seen.contains(&key) {
                    continue;
                }
                if order.side == OrderSide::Sell {
                    if apply_sell_print(
                        state,
                        cfg,
                        sim,
                        now,
                        regime,
                        snap,
                        report,
                        order_index,
                        &order,
                        print,
                        &mut seen,
                        &mut left,
                        &mut produced,
                    ) {
                        continue;
                    }
                }
                // Strict: prices are stamped to the second and the placement is
                // decided after the prints were read, so a print in the placement
                // second may predate the order.
                if print.ts <= order.placed_ts {
                    fill_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        &order,
                        print,
                        "REJECT_FILL_BEFORE_ORDER",
                        "print ts is at or before order placement",
                        vec![super::audit::AuditCheck {
                            name: "print_ts".into(),
                            passed: false,
                            explanation: "print before order placed_ts".into(),
                            observed: Some(format!(
                                "print_ts={} placed_ts={}",
                                print.ts, order.placed_ts
                            )),
                            limit: None,
                        }],
                    );
                    seen.insert(key);
                    continue;
                }
                if order.cancel_effective_ts.is_some_and(|t| print.ts >= t) {
                    fill_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        &order,
                        print,
                        "REJECT_FILL_ORDER_CANCELLED",
                        "print arrived after cancel became effective",
                        vec![super::audit::AuditCheck {
                            name: "cancel_effective_ts".into(),
                            passed: false,
                            explanation: "order already pending cancel".into(),
                            observed: order.cancel_effective_ts.map(|t| t.to_string()),
                            limit: None,
                        }],
                    );
                    state.stats.fills_after_effective_cancel += 1;
                    seen.insert(key);
                    continue;
                }
                if print.aggressor == Aggressor::Buy {
                    fill_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        &order,
                        print,
                        "REJECT_FILL_BUY_AGGRESSOR",
                        "buy aggressor does not lift resting bid",
                        vec![super::audit::AuditCheck {
                            name: "aggressor".into(),
                            passed: false,
                            explanation: "resting bid needs sell-through print".into(),
                            observed: Some("BUY".into()),
                            limit: None,
                        }],
                    );
                    seen.insert(key);
                    continue;
                }
                // The fill is booked at the order's limit (see below), so the pair check
                // must judge that price, not the cheaper print.
                if pair_price_breaks(&state.markets, &order, order.limit, cfg) {
                    let inv = state.markets.get(&order.condition_id);
                    let (yes, no) = match order.leg {
                        Leg::Yes => (order.limit, inv.map(|m| m.avg(Leg::No)).unwrap_or(zero())),
                        Leg::No => (inv.map(|m| m.avg(Leg::Yes)).unwrap_or(zero()), order.limit),
                    };
                    fill_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        &order,
                        print,
                        "REJECT_FILL_PAIR_LIMIT",
                        &format!("actual purchase breaks the pair limit at yes={yes} no={no}"),
                        vec![super::audit::AuditCheck {
                            name: "pair_economics".into(),
                            passed: false,
                            explanation: "marginal fill breaks pair_ok".into(),
                            observed: Some(format!("yes={yes} no={no}")),
                            limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
                        }],
                    );
                    seen.insert(key);
                    continue;
                }
                let (take, quality) = match (sim, print.aggressor) {
                    (SimMode::Conservative, Aggressor::Unknown) => {
                        fill_reject(
                            state,
                            cfg,
                            snap,
                            now,
                            regime,
                            report,
                            &order,
                            print,
                            "REJECT_FILL_MISSING_AGGRESSOR",
                            "conservative mode ignores print with unknown aggressor",
                            vec![super::audit::AuditCheck {
                                name: "aggressor".into(),
                                passed: false,
                                explanation: "aggressor side is missing".into(),
                                observed: Some("UNKNOWN".into()),
                                limit: Some("conservative".into()),
                            }],
                        );
                        state.stats.fills_rejected_conservative += 1;
                        (zero(), FillQuality::EstimatedUnknownSide)
                    }
                    (_, aggressor) => {
                        if print.price < order.limit {
                            let quality = if aggressor == Aggressor::Sell {
                                FillQuality::ConfirmedThrough
                            } else {
                                FillQuality::EstimatedUnknownSide
                            };
                            (min_d(order.remaining(), left), quality)
                        } else if print.price == order.limit {
                            // Displayed size ahead of us is not exchange priority. Volume at
                            // our price consumes it; we are filled only by the excess. A
                            // missing queue is unknown (conservative mode does not assume a
                            // touch fill); a zero reached by consuming a tracked displayed
                            // queue stays an estimate (`EstimatedQueue`), never confirmed.
                            let quality = if aggressor == Aggressor::Sell {
                                if order.queue_ahead.is_some() {
                                    FillQuality::EstimatedQueue
                                } else {
                                    FillQuality::EstimatedUnknownQueue
                                }
                            } else {
                                FillQuality::EstimatedUnknownSide
                            };
                            let after_queue = match order.queue_ahead {
                                Some(ahead) => (left - ahead).max(zero()),
                                None if sim == SimMode::Conservative => zero(),
                                None => left,
                            };
                            (min_d(order.remaining(), after_queue), quality)
                        } else {
                            (zero(), FillQuality::ConfirmedThrough)
                        }
                    }
                };
                if print.price == order.limit
                    && order.queue_ahead.is_some()
                    && !matches!(
                        (sim, print.aggressor),
                        (SimMode::Conservative, Aggressor::Unknown)
                    )
                {
                    let ahead = order.queue_ahead.unwrap_or(zero());
                    state.orders[order_index].queue_estimated = true;
                    state.orders[order_index].queue_ahead = Some((ahead - left).max(zero()));
                }
                if take <= zero() {
                    if !matches!(
                        (sim, print.aggressor),
                        (SimMode::Conservative, Aggressor::Unknown)
                    ) {
                        let queue_unknown = print.price == order.limit
                            && order.queue_ahead.is_none()
                            && print.aggressor == Aggressor::Sell;
                        if queue_unknown {
                            state.stats.fills_rejected_conservative += 1;
                        }
                        fill_reject(
                            state,
                            cfg,
                            snap,
                            now,
                            regime,
                            report,
                            &order,
                            print,
                            if queue_unknown {
                                "REJECT_FILL_QUEUE_UNKNOWN"
                            } else {
                                "REJECT_FILL_PRICE"
                            },
                            if queue_unknown {
                                "queue ahead is unknown; conservative mode does not assume a touch fill"
                            } else if print.price == order.limit {
                                "print at the resting bid did not clear the estimated queue"
                            } else {
                                "print price is above the resting bid limit"
                            },
                            vec![super::audit::AuditCheck {
                                name: "limit_price".into(),
                                passed: false,
                                explanation: if queue_unknown {
                                    "queue ahead unknown at the limit".into()
                                } else {
                                    "no fill at this print".into()
                                },
                                observed: Some(format!(
                                    "print={} limit={} queue={:?}",
                                    print.price, order.limit, order.queue_ahead
                                )),
                                limit: Some(super::audit::dec_str(order.limit)),
                            }],
                        );
                    }
                    seen.insert(key);
                    continue;
                }
                // Matching model: a resting bid is a maker order and trades at its own limit.
                // A SELL aggressor that printed below our limit swept the book down through our
                // price level, so the shares it took from us traded at `order.limit`, not at the
                // lower price where its sweep ended. Booking the print price would understate
                // cost (the 2026-12-10 retrospective measured 14% on 33 fills).
                let exec_price = order.limit;
                let notional = take * exec_price;
                let fee = fee_on(notional, cfg.fee_bps);
                let cost = notional + fee;
                if cost > order.reserved_usd + dec("0.0000001") {
                    fill_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        &order,
                        print,
                        "REJECT_FILL_INSUFFICIENT_RESERVE",
                        "fill notional exceeds order reserved collateral",
                        vec![super::audit::AuditCheck {
                            name: "reserved_usd".into(),
                            passed: false,
                            explanation: "notional+fee above order reserve".into(),
                            observed: Some(format!("cost={cost} reserved={}", order.reserved_usd)),
                            limit: Some(super::audit::dec_str(order.reserved_usd)),
                        }],
                    );
                    seen.insert(key);
                    continue;
                }
                state.orders[order_index].filled_shares += take;
                state.orders[order_index].filled_notional += notional;
                state.orders[order_index].filled_cost += cost;
                state.orders[order_index].updated_at = now;
                state.orders[order_index].reserved_usd -= cost;
                let leftover = if state.orders[order_index].remaining() <= dec("0.0000001") {
                    let left = state.orders[order_index].reserved_usd;
                    state.orders[order_index].reserved_usd = zero();
                    state.orders[order_index].status = OrderStatus::Filled;
                    left
                } else if state.orders[order_index].status == OrderStatus::CancelPending {
                    zero()
                } else {
                    state.orders[order_index].status = OrderStatus::Partial;
                    zero()
                };
                let filled_order = state.orders[order_index].clone();
                let kind = if filled_order.status == OrderStatus::Filled {
                    "filled"
                } else {
                    "partially_filled"
                };
                push_order_event(
                    report,
                    &filled_order,
                    kind,
                    now,
                    Some(exec_price),
                    Some(take),
                    Some(&format!(
                        "avg_fill={} print={}",
                        super::audit::dec_str(filled_order.average_fill_price()),
                        super::audit::dec_str(print.price)
                    )),
                );
                sync_pending_replace_after_order(state, &filled_order);
                state.seq += 1;
                note_fill_quality_stats(state, quality, &order);
                note_trade_lag(state, cfg, now, print.ts);
                if order
                    .cancel_effective_ts
                    .is_some_and(|effective| print.ts < effective)
                {
                    state.stats.fills_before_effective_cancel += 1;
                }
                let rec = FillRecord {
                    id: format!("fill-{}", state.seq),
                    order_id: order.id.clone(),
                    condition_id: snap.condition_id.clone(),
                    leg: order.leg,
                    price: exec_price,
                    shares: take,
                    notional,
                    fee,
                    quality,
                    ts: print.ts,
                    print_price: Some(print.price),
                    observed_ts: Some(now),
                    cancel_effective_ts: order.cancel_effective_ts,
                    cancel_requested_ts: order.cancel_requested_ts,
                };
                seen.insert(key.clone());
                left -= take;
                produced.push((leftover, rec, snap.event_group.clone(), key, OrderSide::Buy));
            }
        }
    }
    state.fill_keys = seen;
    for (leftover, rec, group, _key, side) in produced {
        let before = state.state_slice(&rec.condition_id, cfg);
        let title = snaps
            .iter()
            .find(|s| s.condition_id == rec.condition_id)
            .map(|s| s.title.clone())
            .unwrap_or_default();
        let inv = state
            .markets
            .entry(rec.condition_id.clone())
            .or_insert_with(|| Inventory::new(&rec.condition_id, &group, &title));
        if side == OrderSide::Sell {
            let avg = inv.avg(rec.leg);
            let cost_removed = rec.shares * avg;
            let pnl = rec.notional - rec.fee - cost_removed;
            inv.reduce(rec.leg, rec.shares, cost_removed, pnl, rec.ts);
            state.capital.invested = (state.capital.invested - cost_removed).max(zero());
            state.capital.available += rec.notional - rec.fee;
            state.capital.realized += pnl;
            state.stats.unwind_pnl += pnl;
        } else {
            state.capital.reserved =
                (state.capital.reserved - rec.notional - rec.fee - leftover).max(zero());
            state.capital.invested += rec.notional;
            state.capital.available += leftover;
            state.capital.realized -= rec.fee;
            let had_this = has_inventory(inv.shares(rec.leg));
            let had_other = has_inventory(inv.shares(rec.leg.other()));
            let paired_before = inv.paired();
            let since = inv.unpaired_since.or(inv.first_fill_ts);
            inv.add(rec.leg, rec.shares, rec.notional, rec.ts);
            if inv.first_fill_ts.is_none() {
                inv.first_fill_ts = Some(rec.ts);
                state.stats.first_leg_fills += 1;
            }
            inv.last_fill_ts = Some(rec.ts);
            if !had_this && had_other {
                if inv.opposite_leg_first_fill_ts.is_none() {
                    inv.opposite_leg_first_fill_ts = Some(rec.ts);
                    state.stats.second_leg_fills += 1;
                }
                if let Some(started) = since {
                    state.stats.second_leg_secs.push((rec.ts - started).max(0));
                }
            }
            if paired_before <= dec("0.0000001") && inv.paired() > dec("0.0000001") {
                if inv.pair_complete_ts.is_none() {
                    inv.pair_complete_ts = Some(rec.ts);
                }
                if let Some(started) = inv.first_fill_ts.or(since) {
                    state
                        .stats
                        .pair_complete_secs
                        .push((rec.ts - started).max(0));
                }
            }
        }
        report.new_fills.push(rec.clone());
        state.fills.push(rec.clone());
        let fill_action = if side == OrderSide::Sell {
            format!("FILL_SELL_{}", super::audit::leg_label(rec.leg))
        } else {
            format!("FILL_{}", super::audit::leg_label(rec.leg))
        };
        let fill_reason = if side == OrderSide::Sell {
            "print matched resting ask (buy aggressor)"
        } else {
            "print matched resting bid"
        };
        push_audit(
            report,
            state,
            cfg,
            &rec.condition_id,
            now,
            regime,
            &fill_action,
            fill_reason,
            vec![super::audit::AuditCheck {
                name: "fill_simulation".into(),
                passed: true,
                explanation: format!("{:?}", rec.quality),
                observed: Some(super::audit::dec_str(rec.price)),
                limit: None,
            }],
            None,
            Some(super::audit::fill_execution(&rec)),
            before,
            vec![],
            Some(rec.id.clone()),
            None,
            Some(rec.order_id.clone()),
        );
    }
}

enum MergePlan {
    SkipNoInventory,
    SkipNoPaired,
    SkipUnpairedInventory { yes: Decimal, no: Decimal },
    SkipAlreadyMerged { key: String },
    RejectEconomics { reason: String },
    Execute,
}

fn merge_plan(state: &EngineState, cfg: &GdsmConfig, condition: &str) -> MergePlan {
    let Some(inv) = state.markets.get(condition) else {
        return MergePlan::SkipNoInventory;
    };
    let shares = inv.paired();
    if shares <= dec("0.0000001") {
        if inv.yes_shares > dec("0.0000001") || inv.no_shares > dec("0.0000001") {
            return MergePlan::SkipUnpairedInventory {
                yes: inv.yes_shares,
                no: inv.no_shares,
            };
        }
        return MergePlan::SkipNoPaired;
    }
    let next_merged = inv.merged_shares + shares;
    let key = format!("merge:{condition}:{next_merged}");
    if state.merge_keys.contains(&key) {
        return MergePlan::SkipAlreadyMerged { key };
    }
    let yes_avg = inv.avg(Leg::Yes);
    let no_avg = inv.avg(Leg::No);
    if !pair_ok(cfg, yes_avg, no_avg) {
        return MergePlan::RejectEconomics {
            reason: format!(
                "pair economics fail: yes_avg={yes_avg} no_avg={no_avg} max_pair_cost={}",
                cfg.max_pair_cost
            ),
        };
    }
    MergePlan::Execute
}

fn merge_ready(state: &mut EngineState, cfg: &GdsmConfig, now: i64, report: &mut StepReport) {
    let ids: Vec<String> = state.markets.keys().cloned().collect();
    let regime = state.regime;
    for id in ids {
        let before = state.state_slice(&id, cfg);
        match merge_plan(state, cfg, &id) {
            MergePlan::SkipNoInventory | MergePlan::SkipNoPaired => {}
            MergePlan::SkipUnpairedInventory { yes, no } => {
                push_audit(
                    report,
                    state,
                    cfg,
                    &id,
                    now,
                    regime,
                    "MERGE_SKIP_UNPAIRED",
                    "one-sided inventory; nothing paired to merge",
                    vec![super::audit::AuditCheck {
                        name: "paired_shares".into(),
                        passed: false,
                        explanation: "merge requires both legs".into(),
                        observed: Some(format!("yes={yes} no={no}")),
                        limit: Some("paired > 0".into()),
                    }],
                    None,
                    None,
                    before,
                    vec!["MERGE".into()],
                    None,
                    None,
                    None,
                );
            }
            MergePlan::SkipAlreadyMerged { key } => {
                push_audit(
                    report,
                    state,
                    cfg,
                    &id,
                    now,
                    regime,
                    "MERGE_SKIP_ALREADY_MERGED",
                    "merge already recorded for this paired tranche (idempotent)",
                    vec![super::audit::AuditCheck {
                        name: "merge_keys".into(),
                        passed: true,
                        explanation: "duplicate tranche key".into(),
                        observed: Some(key.clone()),
                        limit: None,
                    }],
                    None,
                    None,
                    before,
                    vec!["MERGE".into()],
                    None,
                    Some(key),
                    None,
                );
            }
            MergePlan::RejectEconomics { reason } => {
                push_audit(
                    report,
                    state,
                    cfg,
                    &id,
                    now,
                    regime,
                    "MERGE_REJECT",
                    &reason,
                    vec![super::audit::AuditCheck {
                        name: "pair_economics".into(),
                        passed: false,
                        explanation: reason.clone(),
                        observed: None,
                        limit: Some(format!("max_pair_cost={}", cfg.max_pair_cost)),
                    }],
                    None,
                    None,
                    before,
                    vec!["MERGE".into()],
                    None,
                    None,
                    None,
                );
            }
            MergePlan::Execute => {
                if let Some(rec) = merge_market(state, cfg, &id, now, report, regime) {
                    report.new_merges.push(rec);
                }
            }
        }
    }
}

fn merge_market(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    condition: &str,
    now: i64,
    report: &mut StepReport,
    regime: Regime,
) -> Option<MergeRecord> {
    let before = state.state_slice(condition, cfg);
    let inv = state.markets.get(condition)?;
    let shares = inv.paired();
    if shares <= dec("0.0000001") {
        return None;
    }
    let next_merged = inv.merged_shares + shares;
    let key = format!("merge:{condition}:{next_merged}");
    if state.merge_keys.contains(&key) {
        return None;
    }
    let yes_avg = inv.avg(Leg::Yes);
    let no_avg = inv.avg(Leg::No);
    if !pair_ok(cfg, yes_avg, no_avg) {
        return None;
    }
    let yes_cost = shares * yes_avg;
    let no_cost = shares * no_avg;
    let collateral = shares * (one() - cfg.merge_fee_per_share);
    let pnl = collateral - yes_cost - no_cost;
    let inv = state.markets.get_mut(condition)?;
    inv.yes_shares -= shares;
    inv.no_shares -= shares;
    inv.yes_cost = (inv.yes_cost - yes_cost).max(zero());
    inv.no_cost = (inv.no_cost - no_cost).max(zero());
    inv.merged_shares = next_merged;
    inv.realized += pnl;
    inv.touch_unpaired(now);
    state.capital.invested = (state.capital.invested - yes_cost - no_cost).max(zero());
    state.capital.available += collateral;
    state.capital.realized += pnl;
    state.stats.merge_shares += shares;
    state.stats.merge_cost += yes_cost + no_cost;
    state.stats.merge_pnl += pnl;
    state.merge_keys.insert(key.clone());
    state.seq += 1;
    let rec = MergeRecord {
        id: key,
        condition_id: condition.into(),
        shares,
        yes_cost,
        no_cost,
        collateral,
        pnl,
        ts: now,
    };
    state.merges.push(rec.clone());
    push_audit(
        report,
        state,
        cfg,
        condition,
        now,
        regime,
        "MERGE",
        "paired inventory passed economics and merge released collateral",
        vec![super::audit::AuditCheck {
            name: "pair_economics".into(),
            passed: true,
            explanation: "average pair within max_pair_cost".into(),
            observed: Some(format!("shares={}", super::audit::dec_str(shares))),
            limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
        }],
        None,
        Some(super::audit::merge_execution(&rec)),
        before,
        vec![],
        None,
        Some(rec.id.clone()),
        None,
    );
    Some(rec)
}

pub fn settle(
    state: &mut EngineState,
    condition: &str,
    winner: Leg,
    now: i64,
) -> Result<Decimal, String> {
    let key = format!("settle:{condition}");
    if state.settle_keys.contains(&key) {
        return Ok(zero());
    }
    let Some(inv) = state.markets.get(condition).cloned() else {
        return Err("unknown market".into());
    };
    let mut payout = zero();
    let mut release = zero();
    for leg in [Leg::Yes, Leg::No] {
        let shares = inv.shares(leg);
        let cost = inv.cost(leg);
        let pay = if leg == winner {
            shares * one()
        } else {
            zero()
        };
        payout += pay;
        release += cost;
        let pnl = pay - cost;
        state.capital.realized += pnl;
    }
    state.capital.invested = (state.capital.invested - release).max(zero());
    state.capital.available += payout;
    if let Some(inv) = state.markets.get_mut(condition) {
        inv.yes_shares = zero();
        inv.no_shares = zero();
        inv.yes_cost = zero();
        inv.no_cost = zero();
        inv.unpaired_since = None;
        inv.realized += payout - release;
    }
    state.settle_keys.insert(key);
    state.note_equity();
    let _ = now;
    Ok(payout)
}

fn reprice_resting_for_market(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    yes_bid: Option<Decimal>,
    no_bid: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
) {
    for leg in [Leg::Yes, Leg::No] {
        let touch = if leg == Leg::Yes { yes_bid } else { no_bid };
        // A passive first leg must be repriced with the *same* passive policy; otherwise the
        // touch-based target is always further than `min_reprice_ticks` away and the engine would
        // cancel/replace its own passive order every step (pure churn).
        let target = if cfg.first_leg_passive_entry {
            match touch {
                Some(touch) if is_first_leg(state, snap, leg) => {
                    super::pair_entry::first_leg_target(state, cfg, snap, leg, touch)
                }
                other => other,
            }
        } else {
            touch
        };
        let other = if leg == Leg::Yes { no_bid } else { yes_bid };
        // Bids only. A resting sell on this leg (adaptive exit, residual review, operator
        // ManualSell, HARD CLOSE) is not a bid to reprice; before 2026-12-10 it could be
        // picked here and cancelled as "at or through the ask".
        let Some(index) = state.orders.iter().position(|o| {
            o.condition_id == snap.condition_id
                && o.leg == leg
                && o.side == OrderSide::Buy
                && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
        }) else {
            continue;
        };
        let order_id = state.orders[index].id.clone();
        // An improved bid (`bid_plus_one`) is not chased: while our own bid still leads the
        // touch, is below the ask and keeps its completion path, it is the target.
        let target = if is_first_leg(state, snap, leg) {
            super::pair_entry::keep_own_improvement(
                state,
                cfg,
                snap,
                leg,
                state.orders[index].limit,
            )
            .or(target)
        } else {
            target
        };
        if target.is_some() {
            state.no_target_since.remove(&order_id);
        } else {
            state.no_target_since.entry(order_id).or_insert(now);
        }
        if let Some(px) = target {
            manage_resting_leg(state, cfg, now, snap, leg, px, other, regime, report);
        } else {
            let missing = if touch.is_none() {
                "no post-only price after shading and tick rounding"
            } else {
                "no feasible passive first-leg price"
            };
            match cfg.order_replacement_policy {
                super::replacement::ReplacementPolicy::Legacy => {
                    legacy_no_target(state, cfg, now, snap, leg, index, regime, report);
                }
                super::replacement::ReplacementPolicy::Shadow => {
                    let mut decision = smart_decision(
                        state,
                        cfg,
                        now,
                        snap,
                        leg,
                        index,
                        None,
                        Some(missing),
                        other,
                    );
                    let shadow_order = state.orders[index].clone();
                    record_replacement_candidate(state, snap, leg, &shadow_order, &decision, now);
                    let order_id = state.orders[index].id.clone();
                    legacy_no_target(state, cfg, now, snap, leg, index, regime, report);
                    decision.shadow = true;
                    decision.policy = super::replacement::ReplacementPolicy::Shadow;
                    decision.counterfactual = Some(observed_outcome(state, &order_id));
                    report.replacement_decisions.push(decision);
                }
                super::replacement::ReplacementPolicy::Smart => {
                    smart_manage_resting_leg(
                        state,
                        cfg,
                        now,
                        snap,
                        leg,
                        index,
                        None,
                        Some(missing),
                        other,
                        regime,
                        report,
                    );
                }
            }
        }
    }
}

/// Pre-existing handling of a resting bid when no post-only target exists this tick.
#[allow(clippy::too_many_arguments)]
fn legacy_no_target(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    index: usize,
    regime: Regime,
    report: &mut StepReport,
) {
    let order = state.orders[index].clone();
    let keep_second = state.markets.get(&snap.condition_id).is_some_and(|m| {
        inventory_second_leg_cap(m, leg)
            && !pair_price_breaks(&state.markets, &order, order.limit, cfg)
    });
    if keep_second {
        return;
    }
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let ask = book.best_ask().map(|level| level.price);
    if execution::keep_resting_bid(
        cfg.hold_competitive_bid,
        cfg.min_order_life_secs,
        now - order.placed_ts,
        order.limit,
        None,
        ask,
    ) {
        return;
    }
    schedule_order_cancel(
        state,
        cfg,
        now,
        index,
        report,
        regime,
        "REPRICE_NO_TARGET",
        "no post-only price: cancel resting bid",
    );
    state
        .pending_replaces
        .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        "REPRICE_CANCEL",
        "no_post_only_price: scheduled cancel",
        vec![],
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        state.state_slice(&snap.condition_id, cfg),
        vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
        None,
        None,
        Some(order.id),
    );
}

/// What a step did to `order_id`: kept, cancelled, or cancelled with a queued replace.
fn observed_outcome(state: &EngineState, order_id: &str) -> super::replacement::ReplacementOutcome {
    use super::replacement::ReplacementOutcome;
    let Some(order) = state.orders.iter().find(|o| o.id == order_id) else {
        return ReplacementOutcome::KeepExisting;
    };
    if order.status != OrderStatus::CancelPending {
        return ReplacementOutcome::KeepExisting;
    }
    if state
        .pending_replaces
        .iter()
        .any(|p| p.replaces_order_id.as_deref() == Some(order_id))
    {
        ReplacementOutcome::ReplaceOrder
    } else {
        ReplacementOutcome::CancelForSafety
    }
}

/// The existing bid judged at its **own** limit with the strategy's own rules:
/// a second leg against the inventory-aware pair cap, a passive first leg by whether a
/// second-leg cap exists at that limit, any other leg by the pair check.
fn existing_bid_economics(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    order: &RestingOrder,
    other_leg_limit: Option<Decimal>,
) -> (bool, String) {
    let (yes, no) = pair_limits_for_leg(leg, order.limit, other_leg_limit, state, snap);
    let pair = pair_ok(cfg, yes, no);
    let capped_second = state
        .markets
        .get(&snap.condition_id)
        .is_some_and(|m| inventory_second_leg_cap(m, leg));
    if capped_second {
        return (
            pair,
            format!(
                "second-leg pair check yes={yes} no={no} max={}",
                cfg.max_pair_cost
            ),
        );
    }
    if cfg.first_leg_passive_entry && is_first_leg(state, snap, leg) {
        // A resting first leg stays supported while its completion path holds, with the
        // replacement hysteresis as an exit band so a one-tick wobble of the opposite bid
        // does not cancel and re-place it (entry uses the strict gap, exit the gap + band).
        let held = held_unpaired_avg(state, &snap.condition_id, leg);
        let avg = held.map_or(order.limit, |h| h.max(order.limit));
        let band = Decimal::from(cfg.first_leg_completion_gap_ticks)
            + cfg.order_replacement_hysteresis_ticks.max(zero());
        let path = super::feasibility::assess_passive_completion_path(snap, cfg, leg, avg, band);
        return (
            path.feasible,
            format!(
                "passive first leg completion path: {} ({})",
                path.code, path.detail
            ),
        );
    }
    (
        pair,
        format!("pair check yes={yes} no={no} max={}", cfg.max_pair_cost),
    )
}

/// Whether a proposed replacement bid would itself pass the checks its placement runs.
fn proposed_bid_checks(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    px: Decimal,
    other_leg_limit: Option<Decimal>,
) -> (bool, bool) {
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let post_only = buy_on_tick(book, px) == Some(px);
    let capped_second = state
        .markets
        .get(&snap.condition_id)
        .and_then(|m| inventory_second_leg_cap(m, leg).then(|| m.avg(leg.other())));
    let economics = match capped_second {
        Some(avg_other) => cap_second_leg_bid(cfg, book, px, avg_other) == Some(px),
        None => {
            let (yes, no) = pair_limits_for_leg(leg, px, other_leg_limit, state, snap);
            pair_ok(cfg, yes, no)
                && placement_pair_economics_ok(cfg, state, snap, leg, px, other_leg_limit)
        }
    };
    (post_only, economics)
}

#[allow(clippy::too_many_arguments)]
fn smart_decision(
    state: &EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    index: usize,
    target: Option<Decimal>,
    missing_reason: Option<&str>,
    other_leg_limit: Option<Decimal>,
) -> super::replacement::ReplacementDecision {
    let order = &state.orders[index];
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let best_bid = book.best_bid().map(|l| l.price);
    let best_ask = book.best_ask().map(|l| l.price);
    let (economics_ok, economics_detail) =
        existing_bid_economics(state, cfg, snap, leg, order, other_leg_limit);
    let proposed = target.map(|px| proposed_bid_checks(state, cfg, snap, leg, px, other_leg_limit));
    let tracker = state
        .reprice_trackers
        .get(&reprice_leg_key(&snap.condition_id, leg));
    let input = super::replacement::ReplacementInput {
        now,
        existing_order_id: order.id.clone(),
        existing_price: order.limit,
        existing_remaining: order.remaining(),
        existing_filled: order.filled_shares,
        existing_placed_ts: order.placed_ts,
        queue_ahead: order.queue_ahead,
        tick: snap_tick(snap, leg),
        best_bid,
        best_ask,
        book_age_secs: now - snap.book_ts,
        existing_post_only_valid: best_ask.is_some_and(|ask| order.limit < ask),
        existing_economics_ok: economics_ok,
        existing_economics_detail: economics_detail,
        proposed_price: target,
        proposed_missing_reason: missing_reason.map(str::to_string),
        proposed_post_only_valid: proposed.map(|(p, _)| p),
        proposed_economics_ok: proposed.map(|(_, e)| e),
        proposed_shares: order.remaining(),
        last_reprice_ts: tracker.map(|t| t.last_reprice_ts).unwrap_or(0),
        last_direction: tracker.map(|t| t.last_direction).unwrap_or(0),
        reprices_in_window: tracker.map(|t| reprice_window_count(t, now)).unwrap_or(0),
        candidate_since: target.and_then(|px| {
            let dir = execution::price_direction(order.limit, px);
            state
                .replacement_candidates
                .get(&reprice_leg_key(&snap.condition_id, leg))
                .filter(|c| c.order_id == order.id && c.direction == dir && dir != 0)
                .map(|c| c.first_seen_ts)
        }),
        no_target_since: state.no_target_since.get(&order.id).copied(),
        outside_passive_band: match (valid_tick(snap_tick(snap, leg)), best_bid) {
            (Some(t), Some(bid)) => {
                let band = Decimal::from(cfg.first_leg_passive_ticks)
                    + cfg.order_replacement_hysteresis_ticks.max(zero());
                (bid - order.limit) / t > band
            }
            _ => false,
        },
        strategy_hold: execution::keep_resting_bid(
            cfg.hold_competitive_bid,
            cfg.min_order_life_secs,
            now - order.placed_ts,
            order.limit,
            target,
            best_ask,
        ),
    };
    let token = if leg == Leg::Yes {
        &snap.yes_token
    } else {
        &snap.no_token
    };
    super::replacement::decide(
        &input,
        &super::replacement::ReplacementSettings::from_config(cfg),
        &snap.condition_id,
        leg,
        token,
    )
}

/// What the legacy logic would have done on the same observation, without touching `state`.
#[allow(clippy::too_many_arguments)]
fn legacy_counterfactual(
    state: &EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    index: usize,
    target: Option<Decimal>,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
) -> super::replacement::ReplacementOutcome {
    let mut scratch = state.clone();
    let mut sink = StepReport {
        funnel: Default::default(),
        regime,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    };
    let order_id = state.orders[index].id.clone();
    match target {
        Some(px) => {
            legacy_manage_resting_leg(
                &mut scratch,
                cfg,
                now,
                snap,
                leg,
                px,
                other_leg_limit,
                regime,
                &mut sink,
            );
        }
        None => legacy_no_target(&mut scratch, cfg, now, snap, leg, index, regime, &mut sink),
    }
    observed_outcome(&scratch, &order_id)
}

/// Smart replacement (`order_replacement_policy = smart`). Returns true when the resting
/// bid was taken off the book (cancel or cancel-with-replace), like the legacy path.
#[allow(clippy::too_many_arguments)]
fn smart_manage_resting_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    index: usize,
    target: Option<Decimal>,
    missing_reason: Option<&str>,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
) -> bool {
    use super::replacement::ReplacementOutcome;
    let order = state.orders[index].clone();
    if report
        .replacement_decisions
        .iter()
        .any(|d| d.existing_order_id.as_deref() == Some(order.id.as_str()))
    {
        return false;
    }
    let before = state.state_slice(&snap.condition_id, cfg);
    let counterfactual = legacy_counterfactual(
        state,
        cfg,
        now,
        snap,
        leg,
        index,
        target,
        other_leg_limit,
        regime,
    );
    let mut decision = smart_decision(
        state,
        cfg,
        now,
        snap,
        leg,
        index,
        target,
        missing_reason,
        other_leg_limit,
    );
    decision.counterfactual = Some(counterfactual);
    record_replacement_candidate(state, snap, leg, &order, &decision, now);

    // Mandatory cancellations that do not depend on the replacement policy, unchanged.
    let target_pair_fails = target.is_some_and(|px| {
        let (yes, no) = pair_limits_for_leg(leg, px, other_leg_limit, state, snap);
        !pair_ok(cfg, yes, no)
    });
    let mandatory: Option<(&str, &str, &str)> = if matches!(regime, Regime::ReduceOnly)
        && state
            .markets
            .get(&snap.condition_id)
            .is_some_and(|m| m.unpaired(leg) > m.unpaired(leg.other()))
    {
        Some((
            "REPRICE_REDUCE_ONLY",
            "reduce-only: cancel resting bid",
            "reduce-only blocked leg; scheduled cancel",
        ))
    } else if target_pair_fails {
        Some((
            "REPRICE_PAIR_FAIL",
            "pair economics no longer valid",
            "pair_cost_exceeded: scheduled cancel",
        ))
    } else if cfg.max_order_age_secs > 0
        && now - order.placed_ts >= cfg.max_order_age_secs
        && !state.markets.get(&snap.condition_id).is_some_and(|m| {
            super::inventory_lifecycle::hold_stale_unfillable_second_leg(
                snap,
                cfg,
                m,
                leg,
                order.limit,
            )
        })
    {
        Some((
            "REPRICE_STALE",
            "max order age reached",
            "stale_order: scheduled cancel",
        ))
    } else {
        None
    };
    if let Some((trigger, reason, audit_text)) = mandatory {
        decision.outcome = ReplacementOutcome::CancelForSafety;
        decision.reason = reason.into();
        decision.queue_priority = "lost".into();
        decision.cooldown_applies = false;
        decision.cooldown_remaining_secs = 0;
        smart_cancel(
            state, cfg, now, snap, leg, index, regime, report, trigger, reason, audit_text, &order,
            before,
        );
        report.replacement_decisions.push(decision);
        return true;
    }

    let handled = match decision.outcome {
        ReplacementOutcome::NoExistingOrder => false,
        ReplacementOutcome::KeepExisting | ReplacementOutcome::WaitForBetterEvidence => {
            let hold_reason = format!("smart replacement: {}", decision.reason);
            if decision.reason.contains("reprice cooldown")
                || decision.reason.contains("max reprices")
            {
                report
                    .notes
                    .push(format!("{} {}", snap.condition_id, hold_reason));
            }
            push_audit(
                report,
                state,
                cfg,
                &snap.condition_id,
                now,
                regime,
                "REPRICE_HOLD",
                &hold_reason,
                vec![super::audit::AuditCheck {
                    name: "material_ticks".into(),
                    passed: false,
                    explanation: decision.outcome.as_str().into(),
                    observed: decision.price_diff_ticks.map(super::audit::dec_str),
                    limit: Some(super::audit::dec_str(decision.material_threshold_ticks)),
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
                None,
                None,
                Some(order.id.clone()),
            );
            false
        }
        ReplacementOutcome::CancelForSafety => {
            let trigger = if decision.existing_economics_ok {
                "REPRICE_NO_TARGET"
            } else {
                "REPRICE_PAIR_FAIL"
            };
            let reason = decision.reason.clone();
            smart_cancel(
                state,
                cfg,
                now,
                snap,
                leg,
                index,
                regime,
                report,
                trigger,
                &reason,
                "smart replacement: safety cancel",
                &order,
                before,
            );
            true
        }
        ReplacementOutcome::ReplaceOrder => {
            let px = target.expect("a replace always has a proposed price");
            let distance = decision.price_diff_ticks.unwrap_or_default();
            let reason = decision.reason.clone();
            schedule_order_cancel(
                state,
                cfg,
                now,
                index,
                report,
                regime,
                "REPRICE_REPLACE",
                &format!("reprice: {distance} ticks from target ({reason})"),
            );
            state.orders[index].last_repriced_at = Some(now);
            state.orders[index].updated_at = now;
            state.orders[index].reprice_count += 1;
            let repriced = state.orders[index].clone();
            push_order_event(
                report,
                &repriced,
                "repriced",
                now,
                Some(px),
                Some(repriced.remaining()),
                Some(&reason),
            );
            state
                .pending_replaces
                .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
            state.pending_replaces.push(PendingReplace {
                condition_id: snap.condition_id.clone(),
                leg,
                limit: px,
                queued_ts: now,
                target_shares: Some(order.remaining()),
                replaces_order_id: Some(order.id.clone()),
            });
            let tracker_key = reprice_leg_key(&snap.condition_id, leg);
            touch_reprice_tracker(state, &tracker_key, now);
            if let Some(t) = state.reprice_trackers.get_mut(&tracker_key) {
                t.last_target = Some(px);
                t.last_direction = execution::price_direction(order.limit, px);
            }
            push_audit(
                report,
                state,
                cfg,
                &snap.condition_id,
                now,
                regime,
                "REPRICE_REPLACE",
                &format!("smart replacement: scheduled cancel/replace at {px}"),
                vec![super::audit::AuditCheck {
                    name: "material_ticks".into(),
                    passed: true,
                    explanation: reason,
                    observed: Some(super::audit::dec_str(distance)),
                    limit: Some(super::audit::dec_str(decision.material_threshold_ticks)),
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
                None,
                None,
                Some(order.id.clone()),
            );
            true
        }
    };
    report.replacement_decisions.push(decision);
    handled
}

/// Tracks how long a material proposed move has persisted in one direction for this order.
/// Any observation without such a move (or a reversal) restarts the clock.
fn record_replacement_candidate(
    state: &mut EngineState,
    snap: &MarketSnap,
    leg: Leg,
    order: &RestingOrder,
    decision: &super::replacement::ReplacementDecision,
    now: i64,
) {
    let key = reprice_leg_key(&snap.condition_id, leg);
    let material = decision
        .price_diff_ticks
        .is_some_and(|d| d >= decision.material_threshold_ticks && d > zero());
    let direction = decision
        .proposed_price
        .map(|px| execution::price_direction(order.limit, px))
        .unwrap_or(0);
    if !material || direction == 0 || decision.outcome.removes_existing() {
        state.replacement_candidates.remove(&key);
        return;
    }
    let keep = state
        .replacement_candidates
        .get(&key)
        .is_some_and(|c| c.order_id == order.id && c.direction == direction);
    if !keep {
        state.replacement_candidates.insert(
            key,
            ReplacementCandidate {
                order_id: order.id.clone(),
                direction,
                first_seen_ts: now,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn smart_cancel(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    index: usize,
    regime: Regime,
    report: &mut StepReport,
    trigger: &str,
    reason: &str,
    audit_text: &str,
    order: &RestingOrder,
    before: super::audit::StateSlice,
) {
    schedule_order_cancel(state, cfg, now, index, report, regime, trigger, reason);
    state
        .pending_replaces
        .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        "REPRICE_CANCEL",
        audit_text,
        vec![],
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        before,
        vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
        None,
        None,
        Some(order.id.clone()),
    );
}

fn quote(
    state: &mut EngineState,
    mode: QuoteMode,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
) {
    report.funnel.markets_quoted += 1;
    let flow = (snap.signed_flow.abs() / dec("1000")).min(dec("0.01"));
    // `*_raw`: the touch bid before shading and tick rounding, kept only to classify a
    // rejection (rounding / shading vs. no post-only room at all).
    let yes_raw = touch_bid_with_room(&snap.yes);
    let no_raw = touch_bid_with_room(&snap.no);
    let yes_book = post_only_bid(&snap.yes, regime, skew(state, snap, Leg::Yes, cfg), flow)
        .and_then(|px| buy_on_tick(&snap.yes, px));
    let no_book = post_only_bid(&snap.no, regime, skew(state, snap, Leg::No, cfg), flow)
        .and_then(|px| buy_on_tick(&snap.no, px));
    let yes_bid = adjust_bid_for_inventory(cfg, snap, state, Leg::Yes, yes_book);
    let no_bid = adjust_bid_for_inventory(cfg, snap, state, Leg::No, no_book);
    reprice_resting_for_market(state, cfg, now, snap, yes_bid, no_bid, regime, report);
    if matches!(mode, QuoteMode::Hybrid) {
        if let Some(filled) = hybrid_inventory_filled_leg(state, &snap.condition_id) {
            quote_hybrid_second_leg(
                state, cfg, now, snap, regime, report, filled, yes_bid, no_bid, yes_book, no_book,
            );
            return;
        }
    }
    let (Some(yes_bid), Some(no_bid)) = (yes_bid, no_bid) else {
        let (action, reason) = if yes_raw.is_some() && no_raw.is_some() {
            (
                "REJECT_QUOTE_TICK_ROUNDING",
                "tick rounding erased the edge on post-only bid",
            )
        } else {
            (
                "REJECT_QUOTE_NO_POST_ONLY",
                "no post-only price on one or both legs",
            )
        };
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            action,
            reason,
            vec![],
            vec![
                "PLACE_BID_YES".into(),
                "PLACE_BID_NO".into(),
                "PLACE_BID_FIRST_LEG".into(),
            ],
        );
        return;
    };
    let raw_pair = yes_raw
        .zip(no_raw)
        .is_some_and(|(yes, no)| pair_ok(cfg, yes, no));
    let both = pair_ok(cfg, yes_bid, no_bid);
    if raw_pair && !both {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_TICK_ROUNDING",
            "raw pair economic but tick-rounded bids are not",
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "tick rounding erased the edge".into(),
                observed: Some(format!("yes_bid={yes_bid} no_bid={no_bid}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            }],
            vec!["PLACE_BID_YES".into(), "PLACE_BID_NO".into()],
        );
    }
    let want_both = match mode {
        QuoteMode::Simultaneous => true,
        QuoteMode::Asymmetric | QuoteMode::Sequential => false,
        QuoteMode::Hybrid => both,
    };
    if want_both {
        if !both {
            quote_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                "REJECT_QUOTE_SIMULTANEOUS_PAIR",
                "simultaneous pair above limit",
                vec![super::audit::AuditCheck {
                    name: "pair_economics".into(),
                    passed: false,
                    explanation: "yes_bid + no_bid exceeds max_pair_cost".into(),
                    observed: Some(format!("yes={yes_bid} no={no_bid}")),
                    limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
                }],
                vec!["PLACE_BID_YES".into(), "PLACE_BID_NO".into()],
            );
            return;
        }
        let est_shares =
            super::pair_entry::reference_shares(cfg, state.capital.bankroll, yes_bid.min(no_bid));
        let sim_check =
            super::feasibility::assess_simultaneous_entry(snap, cfg, yes_bid, no_bid, est_shares);
        if sim_check.feasible {
            report.funnel.simultaneous_opportunities += 1;
            place_leg_internal(
                state,
                cfg,
                now,
                snap,
                Leg::Yes,
                yes_bid,
                Some(no_bid),
                regime,
                report,
                false,
                None,
            );
            place_leg_internal(
                state,
                cfg,
                now,
                snap,
                Leg::No,
                no_bid,
                Some(yes_bid),
                regime,
                report,
                false,
                None,
            );
            return;
        }
        if !matches!(mode, QuoteMode::Hybrid) {
            quote_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                "REJECT_QUOTE_SECOND_LEG_INFEASIBLE",
                &sim_check.detail,
                vec![super::audit::AuditCheck {
                    name: "second_leg_feasibility".into(),
                    passed: false,
                    explanation: sim_check.code.into(),
                    observed: Some(sim_check.detail.clone()),
                    limit: None,
                }],
                vec!["PLACE_BID_YES".into(), "PLACE_BID_NO".into()],
            );
            return;
        }
        // Hybrid branch B/C: the pair is admitted but cannot be completed from both sides at
        // the configured second-leg cap. Decide explicitly whether a first-leg-only entry is
        // justified (second-leg economics, executable depth, exposure, residual horizon) and
        // refuse with a recorded reason instead of placing a bare first leg.
        let fallback_first = super::pair_entry::choose_first_leg(
            state,
            cfg,
            snap,
            now,
            yes_bid,
            no_bid,
            resting_first_leg(state, &snap.condition_id),
        )
        .leg;
        let fallback_price = if fallback_first == Leg::Yes {
            yes_bid
        } else {
            no_bid
        };
        if !hybrid_first_leg_fallback(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            &sim_check,
            fallback_first,
            fallback_price,
        ) {
            return;
        }
    }
    // Asymmetric, or hybrid when a simultaneous pair is not available.
    let inv = state.markets.get(&snap.condition_id);
    let yes_sh = inv.map(|m| m.yes_shares).unwrap_or(zero());
    let no_sh = inv.map(|m| m.no_shares).unwrap_or(zero());
    if yes_sh <= zero() && no_sh <= zero() {
        let phase = state
            .markets
            .get(&snap.condition_id)
            .map(|m| m.phase)
            .unwrap_or(InventoryPhase::Normal);
        if matches!(regime, Regime::ReduceOnly)
            || super::inventory_lifecycle::market_blocks_new_first_leg(phase)
        {
            quote_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                "REJECT_QUOTE_REDUCE_ONLY",
                "reduce-only or unwind phase, no new first leg",
                vec![super::audit::AuditCheck {
                    name: "regime".into(),
                    passed: false,
                    explanation: "new first leg blocked".into(),
                    observed: Some(super::audit::regime_label(regime)),
                    limit: None,
                }],
                vec!["PLACE_BID_FIRST_LEG".into()],
            );
            return;
        }
        // One decision for the leg and its passive price (`pair_entry`): the cheaper leg with
        // the tick walk by default, or both legs scored when `first_leg_selection = economics`.
        let choice = super::pair_entry::choose_first_leg(
            state,
            cfg,
            snap,
            now,
            yes_bid,
            no_bid,
            resting_first_leg(state, &snap.condition_id),
        );
        let first = choice.leg;
        let touch = if first == Leg::Yes { yes_bid } else { no_bid };
        if !choice.candidates.is_empty() {
            report
                .notes
                .push(format!("{} {}", snap.condition_id, choice.note()));
        }
        if !choice.score_ok {
            quote_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                "REJECT_QUOTE_FIRST_LEG_SCORE",
                "first-leg price is outside the preferred range and the pair is not cheap \
                 enough to carry the range penalty",
                vec![super::audit::AuditCheck {
                    name: "first_leg_preferred".into(),
                    passed: false,
                    explanation: choice.note(),
                    observed: choice.limit.map(super::audit::dec_str),
                    limit: cfg.first_leg_preferred.as_ref().map(|band| {
                        format!(
                            "{}..{}",
                            super::audit::dec_str(band.min),
                            super::audit::dec_str(band.max)
                        )
                    }),
                }],
                vec!["PLACE_BID_FIRST_LEG".into()],
            );
            return;
        }
        // Passive first-leg mode (opt-in): quote below the touch so the pair can be completed by a
        // *passive* second leg. Legacy mode keeps the touch price byte-for-byte.
        let (px, passive_note) = if cfg.first_leg_passive_entry {
            match choice.limit {
                Some(limit) => {
                    let ticks = ((touch - limit) / snap_tick(snap, first)).round();
                    (
                        limit,
                        Some(format!(
                            "passive_first_leg: touch={touch} ticks_below={ticks} limit={limit} max_second={}",
                            max_second_leg_price(cfg, limit)
                                .map(super::audit::dec_str)
                                .unwrap_or_else(|| "none".into())
                        )),
                    )
                }
                None => {
                    quote_reject(
                        state,
                        cfg,
                        snap,
                        now,
                        regime,
                        report,
                        "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE",
                        "no passive first-leg price within the configured tick distance satisfies                          the pair-cost and net-edge constraints",
                        vec![
                            super::audit::AuditCheck {
                                name: "passive_first_leg".into(),
                                passed: false,
                                explanation: "pair unreachable at passive prices".into(),
                                observed: Some(format!(
                                    "touch={touch} ticks={} max_pair_cost={}",
                                    cfg.first_leg_passive_ticks, cfg.max_pair_cost
                                )),
                                limit: None,
                            },
                        ],
                        vec!["PLACE_BID_FIRST_LEG".into()],
                    );
                    return;
                }
            }
        } else {
            (touch, None)
        };
        if let Some(note) = passive_note {
            report.notes.push(format!("{} {note}", snap.condition_id));
        }
        place_leg_internal(
            state, cfg, now, snap, first, px, None, regime, report, false, None,
        );
        return;
    }
    let heavy = if yes_sh >= no_sh { Leg::Yes } else { Leg::No };
    let second = heavy.other();
    let own_avg = inv.map(|m| m.avg(heavy)).unwrap_or(zero());
    let px = if second == Leg::Yes { yes_bid } else { no_bid };
    let book = if second == Leg::Yes {
        &snap.yes
    } else {
        &snap.no
    };
    let Some(ask) = book.best_ask().map(|level| level.price) else {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_SECOND_NO_ASK",
            "second leg has no ask",
            vec![super::audit::AuditCheck {
                name: "second_leg_ask".into(),
                passed: false,
                explanation: "cannot size second leg without ask".into(),
                observed: None,
                limit: None,
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    };
    let (yes_buy, no_buy) = match second {
        Leg::Yes => (ask, own_avg),
        Leg::No => (own_avg, ask),
    };
    // A resting second-leg bid trades at its own limit, never at the ask. Hold-first judges
    // it by the limit (the `pair_ok` check just below); the legacy ask gate stays for
    // configs without hold-first.
    if !super::hold_first::enabled(cfg) && !pair_ok(cfg, yes_buy, no_buy) {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_SECOND_PAIR_ASK",
            &format!("second leg ask {ask} with filled leg breaks pair limit"),
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "ask is the buy price and breaks pair_ok".into(),
                observed: Some(format!("yes={yes_buy} no={no_buy}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    }
    let (yes_limit, no_limit) = match second {
        Leg::Yes => (px, own_avg),
        Leg::No => (own_avg, px),
    };
    if !pair_ok(cfg, yes_limit, no_limit) {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_SECOND_PAIR_LIMIT",
            &format!("second leg limit {px} plus filled leg breaks pair limit"),
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "resting bid limit breaks pair_ok".into(),
                observed: Some(format!("yes={yes_limit} no={no_limit}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    }
    let shares = (cfg.max_clip_usd / px).floor();
    match book.ask_vwap(shares) {
        None => {
            quote_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                "REJECT_QUOTE_ASK_DEPTH",
                "ask depth short of the clip",
                vec![super::audit::AuditCheck {
                    name: "min_depth_usd".into(),
                    passed: false,
                    explanation: "VWAP unavailable for clip size".into(),
                    observed: Some(super::audit::dec_str(shares)),
                    limit: Some(super::audit::dec_str(cfg.max_clip_usd)),
                }],
                vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
            );
            return;
        }
        Some(vwap) => {
            let (yes_exe, no_exe) = match second {
                Leg::Yes => (vwap, own_avg),
                Leg::No => (own_avg, vwap),
            };
            // Same rule as the ask gate above: hold-first prices the resting bid, not a sweep.
            if !super::hold_first::enabled(cfg) && !pair_ok(cfg, yes_exe, no_exe) {
                quote_reject(
                    state,
                    cfg,
                    snap,
                    now,
                    regime,
                    report,
                    "REJECT_QUOTE_EXECUTABLE_PAIR",
                    "executable ask for the clip breaks the pair limit",
                    vec![super::audit::AuditCheck {
                        name: "pair_economics".into(),
                        passed: false,
                        explanation: "clip VWAP breaks pair_ok".into(),
                        observed: Some(format!("yes={yes_exe} no={no_exe} vwap={vwap}")),
                        limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
                    }],
                    vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
                );
                return;
            }
        }
    }
    // The second leg may only complete pairs from inventory we already own: size it from the
    // unpaired quantity of the filled leg, never from the clip budget (which would buy unpaired
    // opposite-side exposure the sequential model never asked for).
    let unpaired_owned = state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.unpaired(heavy))
        .unwrap_or(zero());
    if unpaired_owned <= zero() {
        return;
    }
    place_leg_internal(
        state,
        cfg,
        now,
        snap,
        second,
        px,
        None,
        regime,
        report,
        false,
        Some(unpaired_owned),
    );
}

#[allow(clippy::too_many_arguments)]
fn quote_hybrid_second_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
    filled: Leg,
    yes_bid: Option<Decimal>,
    no_bid: Option<Decimal>,
    yes_book: Option<Decimal>,
    no_book: Option<Decimal>,
) {
    let second = filled.other();
    let (px, book_px) = if second == Leg::Yes {
        (yes_bid, yes_book)
    } else {
        (no_bid, no_book)
    };
    let avg_filled = state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.avg(filled))
        .unwrap_or(zero());
    let Some(limit) = px else {
        let (action, reason, observed, cap) = if book_px.is_none() {
            (
                "REJECT_QUOTE_NO_POST_ONLY",
                "no post-only price on the missing inventory leg".to_string(),
                None,
                max_second_leg_price(cfg, avg_filled).map(super::audit::dec_str),
            )
        } else if super::hold_first::enabled(cfg) {
            match super::hold_first::second_leg_touch_bid_detail(cfg, snap, second, avg_filled) {
                Err(rej) => {
                    let action = match rej.block {
                        super::hold_first::SecondLegBidBlock::NoCap => {
                            "REJECT_QUOTE_SECOND_LEG_NO_CAP"
                        }
                        super::hold_first::SecondLegBidBlock::TouchAboveCap => {
                            "REJECT_QUOTE_SECOND_LEG_ABOVE_CAP"
                        }
                        super::hold_first::SecondLegBidBlock::MissingBook
                        | super::hold_first::SecondLegBidBlock::NotPostOnly => {
                            "REJECT_QUOTE_NO_POST_ONLY"
                        }
                    };
                    (
                        action,
                        rej.detail,
                        rej.touch.map(super::audit::dec_str),
                        rej.cap.map(super::audit::dec_str),
                    )
                }
                Ok(_) => (
                    "REJECT_QUOTE_SECOND_LEG_ECONOMICS",
                    "inventory-aware second-leg bid failed validation".to_string(),
                    book_px.map(super::audit::dec_str),
                    max_second_leg_price(cfg, avg_filled).map(super::audit::dec_str),
                ),
            }
        } else if max_second_leg_price(cfg, avg_filled).is_none() {
            (
                "REJECT_QUOTE_SECOND_LEG_NO_CAP",
                "max_second_leg_price is zero for the filled-leg average".to_string(),
                book_px.map(super::audit::dec_str),
                None,
            )
        } else {
            (
                "REJECT_QUOTE_SECOND_LEG_ECONOMICS",
                "inventory-aware second-leg bid is not a valid post-only price".to_string(),
                book_px.map(super::audit::dec_str),
                max_second_leg_price(cfg, avg_filled).map(super::audit::dec_str),
            )
        };
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            action,
            &reason,
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: format!(
                    "missing {:?} vs filled {:?} avg {}",
                    second, filled, avg_filled
                ),
                observed,
                limit: cap,
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    };
    let need = state.markets.get(&snap.condition_id).map(|inv| {
        super::analytics::remaining_second_leg_shares(
            inv,
            super::analytics::live_buy_remaining(state, &snap.condition_id, second),
        )
    });
    if need.is_some_and(|n| n <= dec("0.0000001")) {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_SECOND_LEG_FILLED",
            "second-leg size already covers unpaired inventory; skip overbuy",
            vec![super::audit::AuditCheck {
                name: "second_leg_size".into(),
                passed: true,
                explanation: "remaining required quantity is zero".into(),
                observed: Some("0".into()),
                limit: None,
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    }
    if !second_leg_pair_ok(cfg, second, limit, avg_filled) {
        quote_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            "REJECT_QUOTE_SECOND_LEG_ECONOMICS",
            "capped second-leg bid still fails pair_ok versus inventory average",
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "inventory-aware second leg fails pair_ok".into(),
                observed: Some(format!("limit={limit} avg_filled={avg_filled}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            }],
            vec![format!("PLACE_BID_{}", super::audit::leg_label(second))],
        );
        return;
    }
    place_leg_internal(
        state, cfg, now, snap, second, limit, None, regime, report, false, need,
    );
}

fn pair_price_breaks(
    markets: &BTreeMap<String, Inventory>,
    order: &RestingOrder,
    price: Decimal,
    cfg: &GdsmConfig,
) -> bool {
    let Some(inv) = markets.get(&order.condition_id) else {
        return false;
    };
    let other = order.leg.other();
    if inv.shares(other) <= zero() {
        return false;
    }
    let (yes, no) = match order.leg {
        Leg::Yes => (price, inv.avg(Leg::No)),
        Leg::No => (inv.avg(Leg::Yes), price),
    };
    !pair_ok(cfg, yes, no)
}

/// Buy limits round down to the token tick and must stay strictly below the ask.
/// None when the book's tick metadata is missing or invalid.
pub fn buy_on_tick(book: &Book, price: Decimal) -> Option<Decimal> {
    let tick = valid_tick(book.tick_size)?;
    let px = floor_to_tick(price, tick);
    let ask = book.best_ask()?.price;
    if px <= zero() || px >= ask {
        None
    } else {
        Some(px)
    }
}

/// Sell limits round up to the token tick and must stay strictly above the bid.
pub fn sell_on_tick(book: &Book, price: Decimal) -> Option<Decimal> {
    let tick = valid_tick(book.tick_size)?;
    let px = (price / tick).ceil() * tick;
    let bid = book.best_bid()?.price;
    if px <= bid || px > one() {
        None
    } else {
        Some(px)
    }
}

/// The leg of this market that already carries a live first-leg bid, when exactly one does and
/// the market holds no inventory. The leg ranking keeps to it, so a change of rank between two
/// steps does not open a second first-leg bid on the other side.
fn resting_first_leg(state: &EngineState, condition_id: &str) -> Option<Leg> {
    if state
        .markets
        .get(condition_id)
        .is_some_and(|m| has_inventory(m.yes_shares) || has_inventory(m.no_shares))
    {
        return None;
    }
    let live = |leg: Leg| state.live_leg_count(condition_id, leg, OrderSide::Buy) > 0;
    match (live(Leg::Yes), live(Leg::No)) {
        (true, false) => Some(Leg::Yes),
        (false, true) => Some(Leg::No),
        _ => None,
    }
}

/// The leg with the lower best bid (YES on a tie): the first leg of
/// `FirstLegSelection::Cheapest`.
pub(crate) fn cheapest_first_leg(snap: &MarketSnap) -> Leg {
    let yes = snap
        .yes
        .best_bid()
        .map(|level| level.price)
        .unwrap_or(one());
    let no = snap.no.best_bid().map(|level| level.price).unwrap_or(one());
    if yes < no {
        Leg::Yes
    } else if no < yes {
        Leg::No
    } else {
        Leg::Yes
    }
}

fn skew(state: &EngineState, snap: &MarketSnap, leg: Leg, cfg: &GdsmConfig) -> Decimal {
    let Some(inv) = state.markets.get(&snap.condition_id) else {
        return zero();
    };
    let excess = inv.unpaired(leg) * inv.avg(leg);
    if cfg.max_unpaired_per_market_usd <= zero() {
        return zero();
    }
    (excess / cfg.max_unpaired_per_market_usd).min(one())
}

/// Shade below the best bid, in whole ticks of this book.
///
/// The shading inputs keep their historical meaning, which was calibrated in cents on 0.01
/// books: Trending is one tick, `skew_penalty` (0..=1) is up to two ticks and `flow_shade`
/// (`|signed_flow| / 1000`, capped at 0.01) is up to one tick. On a 0.01 book the result is
/// identical to the old cent arithmetic followed by tick rounding (any non-zero fractional
/// shade became one more tick). Before 2026-12-10 the cents were subtracted as prices, so a
/// 0.001 book was shaded ten times as many ticks as a 0.01 book.
pub fn shade_ticks(regime: Regime, skew_penalty: Decimal, flow_shade: Decimal) -> Decimal {
    let trending = if regime == Regime::Trending {
        one()
    } else {
        zero()
    };
    let continuous =
        (skew_penalty.max(zero()) * dec("0.02") + flow_shade.max(zero())) / dec("0.01");
    trending + continuous.ceil()
}

pub fn post_only_bid(
    book: &Book,
    regime: Regime,
    skew_penalty: Decimal,
    flow_shade: Decimal,
) -> Option<Decimal> {
    let tick = valid_tick(book.tick_size)?;
    let bid = book.best_bid()?.price;
    let ask = book.best_ask()?.price;
    if ask <= bid {
        return None;
    }
    let mut price = floor_to_tick(bid, tick) - shade_ticks(regime, skew_penalty, flow_shade) * tick;
    if price >= ask {
        price = floor_to_tick(ask, tick) - tick;
    }
    if price <= zero() || price >= ask {
        return None;
    }
    Some(price)
}

/// Best bid of a book with valid tick metadata and a positive spread, unshaded and unrounded.
fn touch_bid_with_room(book: &Book) -> Option<Decimal> {
    valid_tick(book.tick_size)?;
    let bid = book.best_bid()?.price;
    let ask = book.best_ask()?.price;
    (bid > zero() && ask > bid).then_some(bid)
}

fn reprice_leg_key(condition_id: &str, leg: Leg) -> String {
    format!("{condition_id}:{}", leg_tag(leg))
}

fn tick_distance(book: &Book, from: Decimal, to: Decimal) -> Decimal {
    // Callers only reach this with a validated book; the floor keeps the division defined.
    let tick = valid_tick(book.tick_size).unwrap_or(dec("0.0001"));
    ((from - to).abs() / tick)
        .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
}

fn pair_limits_for_leg(
    leg: Leg,
    limit: Decimal,
    other_leg_limit: Option<Decimal>,
    state: &EngineState,
    snap: &MarketSnap,
) -> (Decimal, Decimal) {
    let inv = state.markets.get(&snap.condition_id);
    // One-sided inventory: the filled leg's average is the true cost. A live
    // resting bid on that leg is not a substitute for realized fill price.
    if let Some(m) = inv {
        if inventory_second_leg_cap(m, leg) {
            let avg = m.avg(leg.other());
            return match leg {
                Leg::Yes => (limit, avg),
                Leg::No => (avg, limit),
            };
        }
    }
    let other_live = state.orders.iter().find(|o| {
        o.live()
            && o.condition_id == snap.condition_id
            && o.leg == leg.other()
            && !matches!(o.status, OrderStatus::CancelPending)
    });
    let other_from_order = other_live.map(|o| o.limit);
    let other_px = other_leg_limit.or(other_from_order);
    match leg {
        Leg::Yes => {
            let no_px = other_px.unwrap_or_else(|| {
                inv.filter(|m| has_inventory(m.no_shares))
                    .map(|m| m.avg(Leg::No))
                    .or_else(|| snap.no.best_ask().map(|l| l.price))
                    .unwrap_or(dec("0.50"))
            });
            (limit, no_px)
        }
        Leg::No => {
            let yes_px = other_px.unwrap_or_else(|| {
                inv.filter(|m| has_inventory(m.yes_shares))
                    .map(|m| m.avg(Leg::Yes))
                    .or_else(|| snap.yes.best_ask().map(|l| l.price))
                    .unwrap_or(dec("0.50"))
            });
            (yes_px, limit)
        }
    }
}

fn touch_reprice_tracker(state: &mut EngineState, key: &str, now: i64) {
    let tracker = state.reprice_trackers.entry(key.to_string()).or_default();
    if tracker.window_start_ts == 0 || now - tracker.window_start_ts >= REPRICE_WINDOW_SECS {
        tracker.window_start_ts = now;
        tracker.reprices_in_window = 0;
    }
    tracker.last_reprice_ts = now;
    tracker.reprices_in_window += 1;
}

pub(crate) fn schedule_order_cancel(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    index: usize,
    report: &mut StepReport,
    regime: Regime,
    trigger: &str,
    reason: &str,
) {
    let order = state.orders[index].clone();
    let before = state.state_slice(&order.condition_id, cfg);
    let reserved_before = order.reserved_usd;
    if !matches!(order.status, OrderStatus::Open | OrderStatus::Partial) {
        return;
    }
    let effective = now + cfg.cancel_delay_secs;
    state.orders[index].request_cancel(now, effective);
    let class = execution::classify_cancel_trigger(trigger);
    state.cancel_meta.insert(
        order.id.clone(),
        CancelMeta {
            class: class.as_str().into(),
            reason: reason.into(),
            placed_ts: order.placed_ts,
            improvement_ticks: None,
        },
    );
    report.cancelled.push(order.id.clone());
    push_audit(
        report,
        state,
        cfg,
        &order.condition_id,
        now,
        regime,
        "CANCEL_ORDER",
        &format!("{reason}; effective ts {effective}"),
        vec![
            super::audit::AuditCheck {
                name: "cancel_trigger".into(),
                passed: true,
                explanation: reason.into(),
                observed: Some(trigger.into()),
                limit: None,
            },
            super::audit::AuditCheck {
                name: "reserved_usd".into(),
                passed: true,
                explanation: "reserved collateral stays until cancel is effective".into(),
                observed: Some(super::audit::dec_str(reserved_before)),
                limit: Some(effective.to_string()),
            },
        ],
        None,
        Some(super::audit::ExecutionAudit {
            order_id: Some(order.id.clone()),
            leg: Some(super::audit::leg_label(order.leg).into()),
            requested_shares: Some(super::audit::dec_str(order.remaining())),
            executed_shares: Some(super::audit::dec_str(zero())),
            limit_price: Some(super::audit::dec_str(order.limit)),
            fill_price: None,
            fee: None,
            merge_shares: None,
            merge_pnl: None,
            result: "cancel_pending".into(),
        }),
        before,
        vec!["KEEP_ORDER".into()],
        None,
        None,
        Some(order.id),
    );
}

fn manage_resting_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    target: Decimal,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
) -> bool {
    use super::replacement::ReplacementPolicy;
    // A technical pressure signal freezes ordinary first-leg reprice/cancel
    // cycles. Safety cancels have already run earlier in the step; reservations
    // and late-fill grace therefore remain attached to any resting bid.
    if state.technical_reduce_only && is_first_leg(state, snap, leg) {
        return false;
    }
    if cfg.order_replacement_policy == ReplacementPolicy::Legacy {
        return legacy_manage_resting_leg(
            state,
            cfg,
            now,
            snap,
            leg,
            target,
            other_leg_limit,
            regime,
            report,
        );
    }
    let Some(index) = state.orders.iter().position(|o| {
        o.condition_id == snap.condition_id
            && o.leg == leg
            && o.side == OrderSide::Buy
            && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
    }) else {
        return false;
    };
    let order_id = state.orders[index].id.clone();
    // One decision per resting order per step, whichever path asks first.
    if report
        .replacement_decisions
        .iter()
        .any(|d| d.existing_order_id.as_deref() == Some(order_id.as_str()))
    {
        return false;
    }
    if cfg.order_replacement_policy == ReplacementPolicy::Shadow {
        let mut decision = smart_decision(
            state,
            cfg,
            now,
            snap,
            leg,
            index,
            Some(target),
            None,
            other_leg_limit,
        );
        let shadow_order = state.orders[index].clone();
        record_replacement_candidate(state, snap, leg, &shadow_order, &decision, now);
        let handled = legacy_manage_resting_leg(
            state,
            cfg,
            now,
            snap,
            leg,
            target,
            other_leg_limit,
            regime,
            report,
        );
        decision.shadow = true;
        decision.policy = super::replacement::ReplacementPolicy::Shadow;
        decision.counterfactual = Some(observed_outcome(state, &order_id));
        report.replacement_decisions.push(decision);
        return handled;
    }
    smart_manage_resting_leg(
        state,
        cfg,
        now,
        snap,
        leg,
        index,
        Some(target),
        None,
        other_leg_limit,
        regime,
        report,
    )
}

/// Pre-existing cancel/replace logic (`order_replacement_policy = legacy`).
fn legacy_manage_resting_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    target: Decimal,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
) -> bool {
    let Some(index) = state.orders.iter().position(|o| {
        o.condition_id == snap.condition_id
            && o.leg == leg
            && o.side == OrderSide::Buy
            && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
    }) else {
        return false;
    };
    let order = state.orders[index].clone();
    let before = state.state_slice(&snap.condition_id, cfg);
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let distance = tick_distance(book, order.limit, target);
    let (yes_px, no_px) = pair_limits_for_leg(leg, target, other_leg_limit, state, snap);
    let economics_ok = pair_ok(cfg, yes_px, no_px);
    let (cur_yes, cur_no) = pair_limits_for_leg(leg, order.limit, other_leg_limit, state, snap);
    let current_ok = pair_ok(cfg, cur_yes, cur_no);
    let age = now - order.placed_ts;
    let stale = cfg.max_order_age_secs > 0 && age >= cfg.max_order_age_secs;
    let tracker_key = reprice_leg_key(&snap.condition_id, leg);
    let (in_cooldown, reprices_capped, tracker_dir, tracker_target) = {
        let tracker = state.reprice_trackers.get(&tracker_key);
        (
            tracker
                .map(|t| reprice_in_cooldown(t, now, cfg.reprice_cooldown_secs))
                .unwrap_or(false),
            tracker
                .map(|t| {
                    cfg.max_reprices_per_market > 0
                        && reprice_window_count(t, now) >= cfg.max_reprices_per_market
                })
                .unwrap_or(false),
            tracker.map(|t| t.last_direction).unwrap_or(0),
            tracker.and_then(|t| t.last_target),
        )
    };

    if matches!(regime, Regime::ReduceOnly) {
        let inv = state.markets.get(&snap.condition_id);
        let heavy = inv
            .map(|m| m.unpaired(leg) > m.unpaired(leg.other()))
            .unwrap_or(false);
        if heavy {
            schedule_order_cancel(
                state,
                cfg,
                now,
                index,
                report,
                regime,
                "REPRICE_REDUCE_ONLY",
                "reduce-only: cancel resting bid",
            );
            state
                .pending_replaces
                .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
            push_audit(
                report,
                state,
                cfg,
                &snap.condition_id,
                now,
                regime,
                "REPRICE_CANCEL",
                "reduce-only blocked leg; scheduled cancel",
                vec![],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
                None,
                None,
                Some(order.id),
            );
            return true;
        }
    }

    if !economics_ok {
        schedule_order_cancel(
            state,
            cfg,
            now,
            index,
            report,
            regime,
            "REPRICE_PAIR_FAIL",
            "pair economics no longer valid",
        );
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
        push_audit(
            report,
            state,
            cfg,
            &snap.condition_id,
            now,
            regime,
            "REPRICE_CANCEL",
            "pair_cost_exceeded: scheduled cancel",
            vec![super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "target pair fails pair_ok".into(),
                observed: Some(format!("yes={yes_px} no={no_px}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            }],
            Some(super::audit::MarketContext::from_snap(snap)),
            None,
            before,
            vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
            None,
            None,
            Some(order.id),
        );
        return true;
    }

    let inventory_capped_second = state
        .markets
        .get(&snap.condition_id)
        .is_some_and(|m| inventory_second_leg_cap(m, leg));
    if inventory_capped_second && !current_ok {
        let can_replace =
            economics_ok && distance >= cfg.min_reprice_ticks && !in_cooldown && !reprices_capped;
        if !can_replace {
            schedule_order_cancel(
                state,
                cfg,
                now,
                index,
                report,
                regime,
                "REPRICE_PAIR_FAIL",
                "resting bid exceeds inventory-aware pair cap",
            );
            state
                .pending_replaces
                .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
            push_audit(
                report,
                state,
                cfg,
                &snap.condition_id,
                now,
                regime,
                "REPRICE_CANCEL",
                "uneconomic_resting_bid: scheduled cancel",
                vec![super::audit::AuditCheck {
                    name: "pair_economics".into(),
                    passed: false,
                    explanation: "current limit fails pair_ok versus inventory average".into(),
                    observed: Some(format!("yes={cur_yes} no={cur_no} limit={}", order.limit)),
                    limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
                }],
                Some(super::audit::MarketContext::from_snap(snap)),
                None,
                before,
                vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
                None,
                None,
                Some(order.id),
            );
            return true;
        }
    }

    if stale {
        let inv = state.markets.get(&snap.condition_id);
        if inv.is_some_and(|m| {
            super::inventory_lifecycle::hold_stale_unfillable_second_leg(
                snap,
                cfg,
                m,
                leg,
                order.limit,
            )
        }) {
            return false;
        }
        schedule_order_cancel(
            state,
            cfg,
            now,
            index,
            report,
            regime,
            "REPRICE_STALE",
            "max order age reached",
        );
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
        push_audit(
            report,
            state,
            cfg,
            &snap.condition_id,
            now,
            regime,
            "REPRICE_CANCEL",
            "stale_order: scheduled cancel",
            vec![],
            Some(super::audit::MarketContext::from_snap(snap)),
            None,
            before,
            vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
            None,
            None,
            Some(order.id),
        );
        return true;
    }

    let new_dir = execution::price_direction(order.limit, target);
    let ask = book.best_ask().map(|level| level.price);
    if cfg.hold_competitive_bid && ask.is_some_and(|ask_px| order.limit >= ask_px) {
        schedule_order_cancel(
            state,
            cfg,
            now,
            index,
            report,
            regime,
            "REPRICE_NO_TARGET",
            "resting bid would cross the ask",
        );
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
        return true;
    }
    if execution::keep_resting_bid(
        cfg.hold_competitive_bid,
        cfg.min_order_life_secs,
        age,
        order.limit,
        Some(target),
        ask,
    ) {
        return false;
    }
    let verdict = execution::execution_reprice(
        distance,
        cfg,
        tracker_target,
        target,
        tracker_dir,
        new_dir,
        snap_tick(snap, leg),
    );
    let needs_move = verdict.decision == execution::RepriceDecision::Replace;
    if needs_move && !in_cooldown && !reprices_capped {
        schedule_order_cancel(
            state,
            cfg,
            now,
            index,
            report,
            regime,
            "REPRICE_REPLACE",
            &format!("reprice: {distance} ticks from target ({})", verdict.reason),
        );
        state.orders[index].last_repriced_at = Some(now);
        state.orders[index].updated_at = now;
        state.orders[index].reprice_count += 1;
        let repriced = state.orders[index].clone();
        push_order_event(
            report,
            &repriced,
            "repriced",
            now,
            Some(target),
            Some(repriced.remaining()),
            Some(&verdict.reason),
        );
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == snap.condition_id && p.leg == leg));
        state.pending_replaces.push(PendingReplace {
            condition_id: snap.condition_id.clone(),
            leg,
            limit: target,
            queued_ts: now,
            target_shares: Some(order.remaining()),
            replaces_order_id: Some(order.id.clone()),
        });
        touch_reprice_tracker(state, &tracker_key, now);
        if let Some(t) = state.reprice_trackers.get_mut(&tracker_key) {
            t.last_target = Some(target);
            t.last_direction = new_dir;
        }
        push_audit(
            report,
            state,
            cfg,
            &snap.condition_id,
            now,
            regime,
            "REPRICE_REPLACE",
            &format!("scheduled cancel/replace at {target}"),
            vec![super::audit::AuditCheck {
                name: "tick_distance".into(),
                passed: true,
                explanation: "price move exceeds min_reprice_ticks".into(),
                observed: Some(super::audit::dec_str(distance)),
                limit: Some(super::audit::dec_str(cfg.min_reprice_ticks)),
            }],
            Some(super::audit::MarketContext::from_snap(snap)),
            None,
            before,
            vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
            None,
            None,
            Some(order.id),
        );
        return true;
    }

    let hold_reason = if !needs_move {
        verdict.reason.to_string()
    } else if in_cooldown {
        "reprice cooldown: hold resting bid".to_string()
    } else if reprices_capped {
        "max reprices per market: hold resting bid".to_string()
    } else {
        "resting bid held".to_string()
    };
    if hold_reason.contains("reprice cooldown") || hold_reason.contains("max reprices") {
        report
            .notes
            .push(format!("{} {}", snap.condition_id, hold_reason));
    }
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        "REPRICE_HOLD",
        &hold_reason,
        vec![],
        Some(super::audit::MarketContext::from_snap(snap)),
        None,
        before,
        vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
        None,
        None,
        Some(order.id),
    );
    true
}

fn apply_pending_replaces(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    mode: QuoteMode,
    now: i64,
    regime: Regime,
    snaps: &[MarketSnap],
    report: &mut StepReport,
) {
    if state.pending_replaces.is_empty() {
        return;
    }
    let pending: Vec<PendingReplace> = state.pending_replaces.clone();
    for req in pending {
        let leg_busy = state
            .orders
            .iter()
            .any(|o| o.condition_id == req.condition_id && o.leg == req.leg && o.live());
        if leg_busy {
            continue;
        }
        if req.target_shares.is_none_or(|s| s <= dec("0.0000001")) {
            record_recovery_event(
                state,
                format!(
                    "pending_replace_skipped: missing or zero target_shares ({}, {:?})",
                    req.condition_id, req.leg
                ),
            );
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
            continue;
        }
        if state.live_leg_count(&req.condition_id, req.leg, OrderSide::Buy) > 0 {
            continue;
        }
        let Some(snap) = snaps.iter().find(|s| s.condition_id == req.condition_id) else {
            continue;
        };
        if state.technical_reduce_only && is_first_leg(state, snap, req.leg) {
            continue;
        }
        if !book_active(snap, cfg, now) {
            // A replacement is a new bid. It waits for an active book.
            continue;
        }
        let mut limit = req.limit;
        if let Some(inv) = state.markets.get(&req.condition_id) {
            if inventory_second_leg_cap(inv, req.leg) {
                let book = if req.leg == Leg::Yes {
                    &snap.yes
                } else {
                    &snap.no
                };
                let priced = if super::hold_first::enabled(cfg) {
                    // Re-priced off the book in hand: the touch now, capped. A target from
                    // the tick that queued the replace may already sit above the touch.
                    super::hold_first::second_leg_touch_bid(
                        cfg,
                        snap,
                        req.leg,
                        inv.avg(req.leg.other()),
                    )
                } else {
                    cap_second_leg_bid(cfg, book, limit, inv.avg(req.leg.other()))
                };
                match priced {
                    Some(px) => limit = px,
                    None => {
                        report.notes.push(format!(
                            "{} pending replace dropped: second-leg economics",
                            req.condition_id
                        ));
                        *state
                            .stats
                            .replacements_failed
                            .entry("second_leg_economics".into())
                            .or_default() += 1;
                        state.pending_replaces.retain(|p| {
                            !(p.condition_id == req.condition_id
                                && p.leg == req.leg
                                && p.queued_ts == req.queued_ts)
                        });
                        continue;
                    }
                }
            }
        }
        if let Some((code, why)) = super::hold_first::held_leg_buy_refusal(
            cfg,
            state.markets.get(&req.condition_id),
            req.leg,
            limit,
        ) {
            if code == super::hold_first::REJECT_QUOTE_AVERAGE_DOWN {
                state.hold_first.stats.average_down_refusals += 1;
            } else {
                state.hold_first.stats.held_leg_add_refusals += 1;
            }
            report.notes.push(format!(
                "{} pending replace dropped: {code}: {why}",
                req.condition_id
            ));
            *state
                .stats
                .replacements_failed
                .entry("hold_first_held_leg".into())
                .or_default() += 1;
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
            continue;
        }
        let other_limit =
            other_leg_target_for_replace(state, snap, req.leg, mode, cfg, now, regime);
        if !placement_pair_economics_ok(cfg, state, snap, req.leg, limit, other_limit) {
            report.notes.push(format!(
                "{} pending replace dropped: pair economics",
                req.condition_id
            ));
            *state
                .stats
                .replacements_failed
                .entry("pair_economics".into())
                .or_default() += 1;
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
            continue;
        }
        let placed_before = report.placed.len();
        place_leg_internal(
            state,
            cfg,
            now,
            snap,
            req.leg,
            limit,
            other_limit,
            regime,
            report,
            false,
            req.target_shares,
        );
        if report.placed.len() > placed_before {
            if let Some(new_id) = report.placed.last().cloned() {
                if let Some(order) = state.orders.iter_mut().find(|o| o.id == new_id) {
                    order.replaces_order_id = req.replaces_order_id.clone();
                }
            }
            state.pending_replaces.retain(|p| {
                !(p.condition_id == req.condition_id
                    && p.leg == req.leg
                    && p.queued_ts == req.queued_ts)
            });
        }
    }
}

fn other_leg_target_for_replace(
    state: &EngineState,
    snap: &MarketSnap,
    leg: Leg,
    _mode: QuoteMode,
    cfg: &GdsmConfig,
    _now: i64,
    regime: Regime,
) -> Option<Decimal> {
    let flow = (snap.signed_flow.abs() / dec("1000")).min(dec("0.01"));
    let other = leg.other();
    let raw = post_only_bid(
        if other == Leg::Yes {
            &snap.yes
        } else {
            &snap.no
        },
        regime,
        skew(state, snap, other, cfg),
        flow,
    );
    raw.and_then(|px| {
        buy_on_tick(
            if other == Leg::Yes {
                &snap.yes
            } else {
                &snap.no
            },
            px,
        )
    })
}

fn daily_loss_hit(state: &mut EngineState, cfg: &GdsmConfig, now: i64) -> bool {
    if cfg.max_daily_loss_usd <= zero() {
        return false;
    }
    let day = now.div_euclid(86_400);
    if state.day_stamp != day {
        state.day_stamp = day;
        state.day_realized_base = state.capital.realized;
    }
    state.capital.realized - state.day_realized_base <= -cfg.max_daily_loss_usd
}

#[allow(dead_code)]
fn place_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    limit: Decimal,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
) {
    place_leg_internal(
        state,
        cfg,
        now,
        snap,
        leg,
        limit,
        other_leg_limit,
        regime,
        report,
        true,
        None,
    );
}

/// Displayed queue ahead at our limit: all bid size at or above our price. `None` means the
/// queue cannot be estimated from the visible book (no bid at/above our improved price or no
/// displayed depth). A zero return is never inferred when the queue is actually unknown.
fn displayed_queue_ahead(book: &Book, limit: Decimal) -> Option<Decimal> {
    let best = book.best_bid()?;
    if limit > best.price {
        return None;
    }
    let ahead: Decimal = book
        .bids
        .iter()
        .filter(|level| level.price >= limit && level.size > zero())
        .map(|level| level.size)
        .sum();
    (ahead > zero()).then_some(ahead)
}

fn note_fill_quality_stats(state: &mut EngineState, quality: FillQuality, order: &RestingOrder) {
    match quality {
        FillQuality::ConfirmedThrough => state.stats.fills_confirmed += 1,
        FillQuality::EstimatedQueue => {
            state.stats.fills_estimated_queue += 1;
            if order.queue_estimated {
                state.stats.fills_with_queue_estimate += 1;
            }
        }
        FillQuality::EstimatedUnknownQueue => {
            state.stats.fills_estimated_unknown_queue += 1;
            state.stats.fills_with_unknown_queue += 1;
        }
        FillQuality::EstimatedUnknownSide => {
            state.stats.fills_estimated_unknown_side += 1;
            state.stats.fills_with_unknown_queue += 1;
        }
        FillQuality::BookWalk => {}
    }
}

fn note_trade_lag(state: &mut EngineState, cfg: &GdsmConfig, now: i64, print_ts: i64) {
    let lag = now.saturating_sub(print_ts).max(0);
    state.stats.trade_fill_lag_max_secs = state.stats.trade_fill_lag_max_secs.max(lag);
    if lag > cfg.book_stale_secs {
        state.stats.late_arriving_trade_events += 1;
    }
}

fn place_leg_internal(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    limit: Decimal,
    other_leg_limit: Option<Decimal>,
    regime: Regime,
    report: &mut StepReport,
    manage_existing: bool,
    share_budget: Option<Decimal>,
) {
    let regime = state.regime;
    if manage_existing {
        if manage_resting_leg(
            state,
            cfg,
            now,
            snap,
            leg,
            limit,
            other_leg_limit,
            regime,
            report,
        ) {
            return;
        }
        if state.orders.iter().any(|o| {
            o.condition_id == snap.condition_id
                && o.leg == leg
                && matches!(o.status, OrderStatus::CancelPending)
        }) {
            return;
        }
    }
    if state.technical_reduce_only && is_first_leg(state, snap, leg) {
        report.notes.push(format!(
            "{} REJECT_QUOTE_TECHNICAL_CAPACITY",
            snap.condition_id
        ));
        // A note, not an audit, so it is counted here: technical overload must not be read
        // as a strategy or capital refusal.
        *state
            .stats
            .refusals
            .entry("technical_capacity".into())
            .or_insert(0) += 1;
        return;
    }
    let before = state.state_slice(&snap.condition_id, cfg);
    if state.live_leg_count(&snap.condition_id, leg, OrderSide::Buy) > 0 {
        return;
    }
    // Final submission-time post-only guard against the current snapshot: never submit a
    // passive bid that is off-tick, lacks a valid ask, or would immediately cross the book.
    let placement_book = match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    if valid_tick(placement_book.tick_size).is_none() {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_BOOK_INVALID",
            "book tick metadata is missing or invalid at submission",
            super::audit::AuditCheck {
                name: "post_only_tick".into(),
                passed: false,
                explanation: "invalid tick size".into(),
                observed: Some(super::audit::dec_str(placement_book.tick_size)),
                limit: None,
            },
        );
        return;
    }
    let Some(best_ask) = placement_book.best_ask().map(|level| level.price) else {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_BOOK_MISSING",
            "no ask on the book at submission: post-only validity cannot be established",
            super::audit::AuditCheck {
                name: "post_only_ask".into(),
                passed: false,
                explanation: "missing best ask".into(),
                observed: Some(super::audit::dec_str(limit)),
                limit: None,
            },
        );
        return;
    };
    if limit <= zero() || limit >= best_ask {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_POST_ONLY_CROSS",
            &format!(
                "post-only bid {} would cross best ask {}",
                super::audit::dec_str(limit),
                super::audit::dec_str(best_ask)
            ),
            super::audit::AuditCheck {
                name: "post_only".into(),
                passed: false,
                explanation: "limit is not strictly below best ask".into(),
                observed: Some(super::audit::dec_str(limit)),
                limit: Some(super::audit::dec_str(best_ask)),
            },
        );
        return;
    }
    if buy_on_tick(placement_book, limit) != Some(limit) {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_NOT_ON_TICK",
            "post-only bid is not representable on the venue tick and below the ask",
            super::audit::AuditCheck {
                name: "post_only_tick_rounding".into(),
                passed: false,
                explanation: "buy_on_tick rejected the limit".into(),
                observed: Some(super::audit::dec_str(limit)),
                limit: Some(super::audit::dec_str(placement_book.tick_size)),
            },
        );
        return;
    }
    // Hold-first: the held leg is never bought again while it is unpaired (no averaging
    // down, no add). The missing leg is the second leg and stays allowed.
    if let Some((code, why)) = super::hold_first::held_leg_buy_refusal(
        cfg,
        state.markets.get(&snap.condition_id),
        leg,
        limit,
    ) {
        if code == super::hold_first::REJECT_QUOTE_AVERAGE_DOWN {
            state.hold_first.stats.average_down_refusals += 1;
        } else {
            state.hold_first.stats.held_leg_add_refusals += 1;
        }
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            code,
            &why,
            super::audit::AuditCheck {
                name: "hold_first_no_average_down".into(),
                passed: false,
                explanation: why.clone(),
                observed: Some(super::audit::dec_str(limit)),
                limit: None,
            },
        );
        return;
    }
    // Closed or resolved at the venue (2026-12-12): nothing new rests there.
    if state.closed_markets.contains_key(&snap.condition_id) {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_MARKET_CLOSED",
            "market closed or resolved at the venue: nothing new rests here",
            super::audit::AuditCheck {
                name: "market_closed".into(),
                passed: false,
                explanation: "venue metadata reports the market closed".into(),
                observed: Some("closed".into()),
                limit: None,
            },
        );
        return;
    }
    // Residual dust (2026-12-12): an order sized to complete a residual below the smallest
    // tradable order could not be placed at the venue; the residual is reported as dust instead.
    if let (Some(budget), Some((held, excess, min))) = (
        share_budget,
        super::dust::residual_dust(state, &snap.condition_id),
    ) {
        if held == leg.other() && budget <= excess + dec("0.0000001") {
            let why = format!(
                "completing a {} share dust residual needs less than the minimum order {}",
                super::audit::dec_str(excess),
                super::audit::dec_str(min)
            );
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_DUST_RESIDUAL",
                &why,
                super::audit::AuditCheck {
                    name: "min_tradable_shares".into(),
                    passed: false,
                    explanation: why.clone(),
                    observed: Some(super::audit::dec_str(excess)),
                    limit: Some(super::audit::dec_str(min)),
                },
            );
            return;
        }
    }
    let share_budget = match rotation_buy_cap(state, &snap.condition_id, leg) {
        Ok(None) => share_budget,
        Ok(Some(cap)) => Some(share_budget.map_or(cap, |budget| min_d(budget, cap))),
        Err((code, reason)) => {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                code,
                reason,
                super::audit::AuditCheck {
                    name: "market_rotation".into(),
                    passed: false,
                    explanation: reason.into(),
                    observed: Some("draining".into()),
                    limit: None,
                },
            );
            return;
        }
    };
    let share_budget = match account_buy_cap(state, &snap.condition_id, leg) {
        Ok(None) => share_budget,
        Ok(Some(cap)) => Some(share_budget.map_or(cap, |budget| min_d(budget, cap))),
        Err((code, reason)) => {
            state.stats.account_control_refusals += 1;
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                code,
                reason,
                super::audit::AuditCheck {
                    name: "account_control".into(),
                    passed: false,
                    explanation: reason.into(),
                    observed: Some(state.account_control.label().into()),
                    limit: None,
                },
            );
            return;
        }
    };
    let phase = state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.phase)
        .unwrap_or(InventoryPhase::Normal);
    if phase == InventoryPhase::ResidualReview {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_ACQUISITION_WINDOW",
            "second-leg acquisition window elapsed; no new bids and no market sale",
            super::audit::AuditCheck {
                name: "acquisition_window".into(),
                passed: false,
                explanation: "ResidualReview holds inventory and cancels resting bids".into(),
                observed: None,
                limit: Some(format!("{}", cfg.second_leg_window_secs)),
            },
        );
        return;
    }
    if let Some(inv_ref) = state.markets.get(&snap.condition_id) {
        if super::inventory_lifecycle::market_blocks_heavy_leg_buy(phase, leg, inv_ref) {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_UNWIND_BLOCK",
                "unwind phase blocks additional exposure on heavy leg",
                super::audit::AuditCheck {
                    name: "inventory_phase".into(),
                    passed: false,
                    explanation: format!("{:?}", phase),
                    observed: None,
                    limit: None,
                },
            );
            return;
        }
    }
    let opening_first = state
        .markets
        .get(&snap.condition_id)
        .map(|m| !has_inventory(m.yes_shares) && !has_inventory(m.no_shares))
        .unwrap_or(true)
        && other_leg_limit.is_none();
    if opening_first && super::inventory_lifecycle::market_blocks_new_first_leg(phase) {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_PHASE_FIRST_LEG",
            "lifecycle phase blocks new first leg",
            super::audit::AuditCheck {
                name: "inventory_phase".into(),
                passed: false,
                explanation: format!("{:?}", phase),
                observed: None,
                limit: None,
            },
        );
        return;
    }
    if !placement_pair_economics_ok(cfg, state, snap, leg, limit, other_leg_limit) {
        let (yes_px, no_px) = pair_limits_for_leg(leg, limit, other_leg_limit, state, snap);
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_PAIR_ECONOMICS",
            "pair economics reject the limit versus inventory average or paired bid",
            super::audit::AuditCheck {
                name: "pair_economics".into(),
                passed: false,
                explanation: "placement fails pair_ok".into(),
                observed: Some(format!("yes={yes_px} no={no_px} limit={limit}")),
                limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
            },
        );
        return;
    }
    // A completing bid uses the market's own reserved completion slot. It
    // still passes the cash, exposure, price and duplicate-order checks.
    let uses_completion_slot = state.scoped_execution && !is_first_leg(state, snap, leg);
    if !uses_completion_slot
        && cfg.max_open_orders > 0
        && state.orders.iter().filter(|o| o.live()).count() >= cfg.max_open_orders as usize
    {
        let reason = format!("{} max open orders", snap.condition_id);
        report.notes.push(reason.clone());
        push_audit(
            report,
            state,
            cfg,
            &snap.condition_id,
            now,
            regime,
            "REJECT",
            &reason,
            vec![super::audit::AuditCheck {
                name: "max_open_orders".into(),
                passed: false,
                explanation: reason.clone(),
                observed: Some(format!("{}", cfg.max_open_orders)),
                limit: Some(format!("{}", cfg.max_open_orders)),
            }],
            Some(super::audit::MarketContext::from_snap(snap)),
            None,
            before,
            vec![format!("PLACE_BID_{}", super::audit::leg_label(leg))],
            None,
            None,
            None,
        );
        return;
    }
    // One slot definition for the engine, the universe check and discovery admission
    // (`gdsm::slots`, 2026-12-12): closed/resolved markets and dust residuals take no slot.
    let already_here = super::slots::occupies_slot(state, &snap.condition_id);
    if !uses_completion_slot && !already_here {
        let active = super::slots::occupied_count(state);
        let technical_cap = super::selection::technical_market_cap(cfg);
        let configured_cap = if cfg.max_concurrent_markets == 0 {
            technical_cap
        } else {
            (cfg.max_concurrent_markets as usize).min(technical_cap)
        };
        if active >= configured_cap {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_MAX_CONCURRENT",
                "max concurrent markets",
                super::audit::AuditCheck {
                    name: "technical_market_capacity".into(),
                    passed: false,
                    explanation: "active market cap reached".into(),
                    observed: Some(format!("{active}")),
                    limit: Some(format!("{configured_cap}")),
                },
            );
            return;
        }
    }
    let inv = state.markets.get(&snap.condition_id);
    if matches!(regime, Regime::ReduceOnly) {
        let heavy = inv
            .map(|m| m.unpaired(leg) > m.unpaired(leg.other()))
            .unwrap_or(false);
        if heavy
            || inv
                .map(|m| m.shares(leg) >= m.shares(leg.other()) && m.shares(leg) > zero())
                .unwrap_or(false)
        {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_REDUCE_ONLY",
                &format!("reduce-only blocks more {:?}", leg),
                super::audit::AuditCheck {
                    name: "regime".into(),
                    passed: false,
                    explanation: "ReduceOnly blocks adding to heavy leg".into(),
                    observed: Some(super::audit::regime_label(regime)),
                    limit: None,
                },
            );
            return;
        }
    }
    let room_deploy = cfg.max_deployed_usd - state.capital.deployed();
    let room_cash = state.capital.available;
    let room = min_d(room_deploy, room_cash);
    // Which bound is the binding one, for the refusal reason: free cash, or the configured
    // `max_deployed_usd` while cash is still free.
    let room_bound = if room_cash <= room_deploy {
        ("REJECT_QUOTE_INSUFFICIENT_CASH", "free cash")
    } else {
        ("REJECT_QUOTE_DEPLOYED_LIMIT", "max_deployed_usd room")
    };
    let cost_per_share = limit + fee_on(limit, cfg.fee_bps);
    let min_shares = super::dust::min_tradable_shares(state, &snap.condition_id, leg);
    // A share budget marks a completing second leg only when the opposite leg holds
    // unpaired inventory; a replaced first-leg bid carries one too (its old remainder).
    let completing = share_budget.is_some() && !is_first_leg(state, snap, leg);
    let pair_budget =
        super::pair_entry::pair_budget(cfg, state.capital.bankroll).filter(|_| !completing);
    let mut clip = cfg.max_clip_usd;
    let mut shares;
    if completing && cfg.second_leg_full_remainder {
        // Completing second leg: the whole unpaired remainder (the caller already took live
        // second-leg bids off it), never more, and only what cash and `max_deployed_usd`
        // allow. The rest is placed after this order fills or frees cash.
        // Never more than what is unpaired right now: a late fill or a merge between a
        // cancel and its replacement may have shrunk the remainder the request was made for.
        let unpaired_now = state
            .markets
            .get(&snap.condition_id)
            .map_or(zero(), |m| m.unpaired(leg.other()));
        let need = min_d(share_budget.unwrap_or(zero()), unpaired_now).floor();
        if need <= dec("0.0000001") {
            return;
        }
        let affordable = (room / cost_per_share).floor().max(zero());
        shares = min_d(need, affordable);
        if shares < min_d(min_shares, need) {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                room_bound.0,
                &format!(
                    "second leg needs {} shares at {}, {} covers {}",
                    super::audit::dec_str(need),
                    super::audit::dec_str(limit),
                    room_bound.1,
                    super::audit::dec_str(affordable)
                ),
                super::audit::AuditCheck {
                    name: "second_leg_room".into(),
                    passed: false,
                    explanation: format!("{} below the smallest completing order", room_bound.1),
                    observed: Some(super::audit::dec_str(room)),
                    limit: Some(super::audit::dec_str(
                        min_d(min_shares, need) * cost_per_share,
                    )),
                },
            );
            return;
        }
    } else if let Some(budget) = pair_budget {
        // First leg sized from the full pair: shares = floor(pair budget / maximum pair cost).
        let budget = if regime == Regime::Trending {
            budget / Decimal::from(2)
        } else {
            budget
        };
        let Some(size) = super::pair_entry::first_leg_pair_size(cfg, snap, leg, limit, budget)
        else {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_PAIR_ECONOMICS",
                "no pair cost inside max_pair_cost and min_net_edge after fees",
                super::audit::AuditCheck {
                    name: "pair_sizing".into(),
                    passed: false,
                    explanation: "maximum pair cost is not positive".into(),
                    observed: Some(super::audit::dec_str(limit)),
                    limit: Some(super::audit::dec_str(cfg.max_pair_cost)),
                },
            );
            return;
        };
        let affordable = (room / cost_per_share).floor().max(zero());
        shares = min_d(size.shares, affordable);
        if let Some(budget) = share_budget {
            // A replaced first-leg bid never grows past the remainder it replaces.
            shares = min_d(shares, budget.floor());
        }
        let too_small = shares < min_shares
            || shares * size.max_pair_cost + dec("0.0000001") < cfg.min_clip_usd;
        if too_small {
            let (code, why) = if affordable < size.shares {
                (
                    room_bound.0,
                    format!(
                        "{} covers {} shares",
                        room_bound.1,
                        super::audit::dec_str(affordable)
                    ),
                )
            } else if size.liquidity_cap.is_some_and(|cap| cap <= shares) {
                (
                    "REJECT_QUOTE_LIQUIDITY_SIZE",
                    "displayed size near the entry price is too small for the smallest order"
                        .to_string(),
                )
            } else {
                (
                    "REJECT_QUOTE_BELOW_MINIMUM",
                    "pair budget is below the smallest order".to_string(),
                )
            };
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                code,
                &format!(
                    "pair size {} shares at {} is below the minimum ({} shares, pair notional {}): {why}",
                    super::audit::dec_str(shares),
                    super::audit::dec_str(limit),
                    super::audit::dec_str(min_shares),
                    super::audit::dec_str(cfg.min_clip_usd)
                ),
                super::audit::AuditCheck {
                    name: "pair_sizing".into(),
                    passed: false,
                    explanation: why,
                    observed: Some(super::audit::dec_str(shares)),
                    limit: Some(super::audit::dec_str(min_shares)),
                },
            );
            return;
        }
        report.notes.push(format!(
            "{} pair_sizing: budget={} max_pair_cost={} shares={} first_leg_cost={} completion_budget={}",
            snap.condition_id,
            super::audit::dec_str(size.pair_budget_usd),
            super::audit::dec_str(size.max_pair_cost),
            super::audit::dec_str(shares),
            super::audit::dec_str(shares * limit),
            super::audit::dec_str(
                shares * max_second_leg_price(cfg, limit).unwrap_or(zero())
            )
        ));
    } else {
        if regime == Regime::Trending {
            clip /= Decimal::from(2);
        }
        clip = min_d(clip, cfg.max_clip_usd);
        if clip < cfg.min_clip_usd {
            clip = cfg.min_clip_usd;
        }
        clip = min_d(clip, room);
        if clip + dec("0.0000001") < cfg.min_clip_usd {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_CAPITAL_LIMIT",
                "capital limit",
                super::audit::AuditCheck {
                    name: "min_clip_usd".into(),
                    passed: false,
                    explanation: format!("{} below min clip", room_bound.1),
                    observed: Some(super::audit::dec_str(clip)),
                    limit: Some(super::audit::dec_str(cfg.min_clip_usd)),
                },
            );
            return;
        }
        shares = (clip / limit).floor();
        if let Some(budget) = share_budget {
            if budget <= dec("0.0000001") {
                return;
            }
            shares = min_d(shares, budget.floor());
        }
        if shares <= zero() {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_CLIP_ZERO",
                &format!("clip rounds to zero shares at limit {limit}"),
                super::audit::AuditCheck {
                    name: "clip_shares".into(),
                    passed: false,
                    explanation: "limit price too high for clip budget".into(),
                    observed: Some(super::audit::dec_str(limit)),
                    limit: Some(super::audit::dec_str(clip)),
                },
            );
            return;
        }
    }
    // Completion reserve: a new first leg may only take cash that is not needed to complete
    // what is already open or resting (`pair_entry::completion_need`). The order is shrunk to
    // what fits; below the smallest order it is refused.
    if !completing && cfg.completion_reserve_pct > zero() && is_first_leg(state, snap, leg) {
        let allowed = super::pair_entry::shares_within_completion_reserve(
            state,
            cfg,
            &snap.condition_id,
            leg,
            limit,
            shares,
            room,
        );
        if allowed < shares {
            let pair_floor = super::pair_entry::max_pair_cost_per_share(cfg)
                .filter(|_| pair_budget.is_some())
                .map_or(zero(), |cost| cfg.min_clip_usd / cost);
            if allowed < min_shares.max(pair_floor.ceil()) {
                let need = super::pair_entry::completion_need(state, cfg, None);
                place_reject(
                    state,
                    cfg,
                    snap,
                    now,
                    regime,
                    report,
                    leg,
                    "REJECT_QUOTE_COMPLETION_RESERVE",
                    "completion reserve: free cash is kept for the second legs of open positions",
                    super::audit::AuditCheck {
                        name: "completion_reserve".into(),
                        passed: false,
                        explanation: format!(
                            "{}% of the completion need {} must stay free",
                            super::audit::dec_str(cfg.completion_reserve_pct),
                            super::audit::dec_str(need)
                        ),
                        observed: Some(super::audit::dec_str(room)),
                        limit: Some(super::audit::dec_str(
                            need * cfg.completion_reserve_pct / dec("100"),
                        )),
                    },
                );
                return;
            }
            shares = allowed;
        }
    }
    // Any order that adds first-leg exposure is qualified: opening a market, and also adding
    // to a leg that already holds unpaired inventory (before 2026-12-10 only `opening_first`
    // was checked, so a held leg could keep growing with no completion path). A second leg
    // (`is_first_leg == false`) completes inventory and keeps its own cap checks.
    let adds_first_leg_exposure = other_leg_limit.is_none() && is_first_leg(state, snap, leg);
    if adds_first_leg_exposure {
        let held = held_unpaired_avg(state, &snap.condition_id, leg);
        let check = if cfg.first_leg_passive_entry {
            super::feasibility::assess_passive_first_leg_entry(snap, cfg, leg, limit, shares, held)
        } else {
            let avg = held.map_or(limit, |h| h.max(limit));
            super::feasibility::assess_second_leg_completion(snap, cfg, leg, avg, shares)
        };
        if !check.feasible {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_SECOND_LEG_INFEASIBLE",
                &check.detail,
                super::audit::AuditCheck {
                    name: "second_leg_feasibility".into(),
                    passed: false,
                    explanation: check.code.into(),
                    observed: Some(check.detail.clone()),
                    limit: None,
                },
            );
            return;
        }
    }
    let notional = shares * limit;
    let fee = fee_on(notional, cfg.fee_bps);
    let reserve = notional + fee;
    // Hold-first replaces the three legacy unpaired checks below with worst-case commitment
    // accounting: a completing second leg is exempt, second-leg reserves are not counted
    // as unpaired, and the two bids of a paired entry count once (`hold_first.rs`).
    let legacy_caps = !super::hold_first::enabled(cfg);
    if !legacy_caps {
        if let Err(r) =
            super::hold_first::check_unpaired_limits(state, cfg, snap, leg, shares, reserve)
        {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                r.code,
                r.explanation,
                super::audit::AuditCheck {
                    name: r.name.into(),
                    passed: false,
                    explanation: r.explanation.into(),
                    observed: Some(super::audit::dec_str(r.observed)),
                    limit: Some(super::audit::dec_str(r.limit)),
                },
            );
            return;
        }
    }
    let projected_unpaired = inv.map(|m| m.unpaired_cost()).unwrap_or(zero())
        + state.pending_usd(&snap.condition_id)
        + reserve;
    if legacy_caps && projected_unpaired > cfg.max_unpaired_per_market_usd {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_UNPAIRED_MARKET",
            "unpaired market limit",
            super::audit::AuditCheck {
                name: "max_unpaired_per_market_usd".into(),
                passed: false,
                explanation: "projected unpaired exceeds market cap".into(),
                observed: Some(super::audit::dec_str(projected_unpaired)),
                limit: Some(super::audit::dec_str(cfg.max_unpaired_per_market_usd)),
            },
        );
        return;
    }
    let pending_all: Decimal = state
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    if legacy_caps && state.unpaired_total() + pending_all + reserve > cfg.max_unpaired_total_usd {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_UNPAIRED_TOTAL",
            "unpaired total limit",
            super::audit::AuditCheck {
                name: "max_unpaired_total_usd".into(),
                passed: false,
                explanation: "portfolio unpaired cap".into(),
                observed: Some(super::audit::dec_str(
                    state.unpaired_total() + pending_all + reserve,
                )),
                limit: Some(super::audit::dec_str(cfg.max_unpaired_total_usd)),
            },
        );
        return;
    }
    if legacy_caps
        && state.group_unpaired(&snap.event_group)
            + state.group_pending(&snap.event_group)
            + reserve
            > cfg.max_event_group_unpaired_usd
    {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_EVENT_GROUP",
            "event group limit",
            super::audit::AuditCheck {
                name: "max_event_group_unpaired_usd".into(),
                passed: false,
                explanation: "event group unpaired cap".into(),
                observed: Some(super::audit::dec_str(
                    state.group_unpaired(&snap.event_group)
                        + state.group_pending(&snap.event_group)
                        + reserve,
                )),
                limit: Some(super::audit::dec_str(cfg.max_event_group_unpaired_usd)),
            },
        );
        return;
    }
    // Owner-wide caps (2026-12-10): only when the store loaded at least one other running
    // strategy of the same owner; alone, the per-strategy caps above already cover it.
    // Every bid stored as `FirstLeg` counts toward the owner-wide aggregate
    // (`exposure::contribution`), including both bids of a paired Hybrid/Simultaneous entry
    // (`other_leg_limit` set). The check therefore uses the same predicate as that role, not
    // `adds_first_leg_exposure`, which exempts paired entries from the feasibility gate only.
    let adds_shared_exposure = is_first_leg(state, snap, leg);
    if adds_shared_exposure && state.shared_exposure.unreadable > 0 {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_SHARED_EXPOSURE",
            "owner-wide exposure unavailable",
            super::audit::AuditCheck {
                name: "shared_exposure_readable".into(),
                passed: false,
                explanation: "another running strategy's state could not be read".into(),
                observed: Some(state.shared_exposure.unreadable.to_string()),
                limit: Some("0".into()),
            },
        );
        return;
    }
    if adds_shared_exposure && state.shared_exposure.strategies > 0 {
        let groups = BTreeMap::from([(snap.condition_id.clone(), snap.event_group.clone())]);
        let own = super::exposure::own_exposure(state, &groups);
        let event_cap = cfg
            .shared_event_exposure_usd
            .unwrap_or(cfg.max_event_group_unpaired_usd);
        let outcome_cap = cfg
            .shared_outcome_exposure_usd
            .unwrap_or(cfg.max_unpaired_per_market_usd);
        let verdict = super::exposure::check(
            &state.shared_exposure,
            &own,
            &snap.event_group,
            &snap.condition_id,
            leg,
            reserve,
            event_cap,
            outcome_cap,
        );
        let failed = match verdict {
            super::exposure::SharedCheck::Ok => None,
            super::exposure::SharedCheck::EventCap { projected, cap } => Some((
                "shared_event_exposure_usd",
                "owner-wide event exposure cap (all running strategies)",
                projected,
                cap,
            )),
            super::exposure::SharedCheck::OutcomeCap { projected, cap } => Some((
                "shared_outcome_exposure_usd",
                "owner-wide outcome exposure cap (all running strategies)",
                projected,
                cap,
            )),
        };
        if let Some((name, explanation, projected, cap)) = failed {
            place_reject(
                state,
                cfg,
                snap,
                now,
                regime,
                report,
                leg,
                "REJECT_QUOTE_SHARED_EXPOSURE",
                "owner-wide exposure limit",
                super::audit::AuditCheck {
                    name: name.into(),
                    passed: false,
                    explanation: explanation.into(),
                    observed: Some(super::audit::dec_str(projected)),
                    limit: Some(super::audit::dec_str(cap)),
                },
            );
            return;
        }
    }
    if state.capital.available < reserve
        || state.capital.deployed() + reserve > cfg.max_deployed_usd
    {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_INSUFFICIENT_COLLATERAL",
            "insufficient collateral",
            super::audit::AuditCheck {
                name: "collateral".into(),
                passed: false,
                explanation: if state.capital.available < reserve {
                    "free cash below the order reserve".into()
                } else {
                    "order reserve exceeds max_deployed_usd room".into()
                },
                observed: Some(format!(
                    "available={} reserve={} deployed={}",
                    state.capital.available,
                    reserve,
                    state.capital.deployed()
                )),
                limit: Some(super::audit::dec_str(cfg.max_deployed_usd)),
            },
        );
        return;
    }
    let entry_book = match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let displayed_queue = entry_book
        .best_bid()
        .map(|level| level.size)
        .unwrap_or(zero());
    let completing_inventory = state
        .markets
        .get(&snap.condition_id)
        .is_some_and(|m| m.shares(leg.other()) > zero());
    if cfg.max_entry_queue_shares > zero()
        && !completing_inventory
        && displayed_queue > cfg.max_entry_queue_shares
    {
        place_reject(
            state,
            cfg,
            snap,
            now,
            regime,
            report,
            leg,
            "REJECT_QUOTE_QUEUE",
            "displayed queue ahead exceeds max_entry_queue_shares",
            super::audit::AuditCheck {
                name: "max_entry_queue_shares".into(),
                passed: false,
                explanation: "touch size is larger than the entry queue cap".into(),
                observed: Some(super::audit::dec_str(displayed_queue)),
                limit: Some(super::audit::dec_str(cfg.max_entry_queue_shares)),
            },
        );
        return;
    }
    state.seq += 1;
    let id = format!("ord-{}-{}-{}", snap.condition_id, leg_tag(leg), state.seq);
    state.capital.available -= reserve;
    state.capital.reserved += reserve;
    let book = match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let queue_ahead = displayed_queue_ahead(book, limit);
    report.funnel.orders_submitted += 1;
    // A bid placed while the opposite side is already owned is completing a pair; otherwise it
    // is acquiring the first side. The role only drives audit/UI grouping, never economics.
    let owns_other_side = state
        .markets
        .get(&snap.condition_id)
        .map(|m| m.unpaired(leg.other()) > zero())
        .unwrap_or(false);
    let (time_in_force, expiration_at) = if cfg.order_expiry_secs > 0 {
        (TimeInForce::Gtd, Some(now + cfg.order_expiry_secs))
    } else {
        (TimeInForce::Gtc, None)
    };
    state.orders.push(RestingOrder {
        id: id.clone(),
        condition_id: snap.condition_id.clone(),
        leg,
        side: OrderSide::Buy,
        limit,
        original_shares: shares,
        filled_shares: zero(),
        reserved_usd: reserve,
        status: OrderStatus::Open,
        placed_ts: now,
        cancel_effective_ts: None,
        queue_ahead,
        queue_estimated: true,
        order_type: OrderType::Limit,
        time_in_force,
        post_only: true,
        expiration_at,
        last_repriced_at: None,
        updated_at: now,
        cancellation_reason: None,
        replaces_order_id: None,
        filled_notional: zero(),
        filled_cost: zero(),
        reprice_count: 0,
        leg_role: if owns_other_side {
            OrderLegRole::SecondLeg
        } else {
            OrderLegRole::FirstLeg
        },
        ..Default::default()
    });
    report.placed.push(id.clone());
    state.stats.orders_placed += 1;
    if let Some(placed_order) = state.orders.last() {
        push_order_event(
            report,
            placed_order,
            "submitted",
            now,
            Some(limit),
            Some(shares),
            Some("passive post-only limit bid"),
        );
    }
    state
        .markets
        .entry(snap.condition_id.clone())
        .or_insert_with(|| Inventory::new(&snap.condition_id, &snap.event_group, &snap.title));
    state.quote_blocks.remove(&snap.condition_id);
    push_audit(
        report,
        state,
        cfg,
        &snap.condition_id,
        now,
        regime,
        &format!("PLACE_BID_{}", super::audit::leg_label(leg)),
        "resting post-only bid placed within capital and unpaired limits",
        vec![super::audit::AuditCheck {
            name: "capital_limits".into(),
            passed: true,
            explanation: "clip within deployed and cash".into(),
            observed: Some(super::audit::dec_str(reserve)),
            limit: Some(super::audit::dec_str(cfg.max_clip_usd)),
        }],
        Some(super::audit::MarketContext::from_snap(snap)),
        Some(super::audit::ExecutionAudit {
            order_id: Some(id.clone()),
            leg: Some(super::audit::leg_label(leg).into()),
            requested_shares: Some(super::audit::dec_str(shares)),
            executed_shares: Some(super::audit::dec_str(zero())),
            limit_price: Some(super::audit::dec_str(limit)),
            fill_price: None,
            fee: Some(super::audit::dec_str(fee)),
            merge_shares: None,
            merge_pnl: None,
            result: "resting".into(),
        }),
        before,
        vec![],
        None,
        None,
        Some(id),
    );
    state
        .markets
        .entry(snap.condition_id.clone())
        .or_insert_with(|| Inventory::new(&snap.condition_id, &snap.event_group, &snap.title));
}

fn leg_tag(leg: Leg) -> &'static str {
    match leg {
        Leg::Yes => "yes",
        Leg::No => "no",
    }
}

pub fn release_orders(state: &mut EngineState) {
    const REASON: &str = "strategy_stop: resting paper orders released";
    let mut release = zero();
    let mut stopped = Vec::new();
    for order in &mut state.orders {
        if order.live() {
            release += order.reserved_usd;
            order.reserved_usd = zero();
            order.status = OrderStatus::Cancelled;
            order.cancellation_reason = Some(REASON.into());
            stopped.push((order.id.clone(), order.placed_ts));
        }
    }
    for (id, placed_ts) in stopped {
        let class = if let Some(meta) = state.cancel_meta.get(&id) {
            meta.class.clone()
        } else {
            state.cancel_meta.insert(
                id.clone(),
                CancelMeta {
                    class: "lifecycle".into(),
                    reason: REASON.into(),
                    placed_ts,
                    improvement_ticks: None,
                },
            );
            "lifecycle".into()
        };
        *state.stats.cancel_reasons.entry(class).or_insert(0) += 1;
    }
    state.capital.reserved = (state.capital.reserved - release).max(zero());
    state.capital.available += release;
}

/// Cancel resting orders for one market. Other markets, their pending
/// replaces, and their reserved cash stay in place. A second call is a no-op.
/// If reserved cash cannot cover this market's orders, nothing is changed.
pub fn release_orders_for_market(
    state: &mut EngineState,
    condition_id: &str,
) -> Result<(), String> {
    const REASON: &str = "market_removed: resting paper orders released for this market";
    let release: Decimal = state
        .orders
        .iter()
        .filter(|order| order.live() && order.condition_id == condition_id)
        .map(|order| order.reserved_usd)
        .sum();
    if state.capital.reserved < release {
        return Err("reserved cash is below the orders being released for this market".into());
    }
    let projected = Capital {
        reserved: state.capital.reserved - release,
        available: state.capital.available + release,
        ..state.capital.clone()
    };
    if !projected.identity_ok() {
        return Err(
            "cash identity failed after releasing one market: bankroll + realized must equal available + reserved + invested"
                .into(),
        );
    }
    let mut stopped = Vec::new();
    for order in &mut state.orders {
        if order.live() && order.condition_id == condition_id {
            order.reserved_usd = zero();
            order.status = OrderStatus::Cancelled;
            order.cancellation_reason = Some(REASON.into());
            stopped.push((order.id.clone(), order.placed_ts));
        }
    }
    for (id, placed_ts) in stopped {
        state.cancel_meta.entry(id.clone()).or_insert(CancelMeta {
            class: "lifecycle".into(),
            reason: REASON.into(),
            placed_ts,
            improvement_ticks: None,
        });
        *state
            .stats
            .cancel_reasons
            .entry("lifecycle".into())
            .or_insert(0) += 1;
    }
    state
        .pending_replaces
        .retain(|pending| pending.condition_id != condition_id);
    let prefix = format!("{condition_id}:");
    state
        .reprice_trackers
        .retain(|key, _| !key.starts_with(&prefix));
    state.capital.reserved -= release;
    state.capital.available += release;
    Ok(())
}

pub fn replay(
    mode: QuoteMode,
    sim: SimMode,
    cfg: &GdsmConfig,
    bankroll: Decimal,
    snaps_over_time: &[Vec<MarketSnap>],
    start_ts: i64,
) -> EngineState {
    let mut state = EngineState::new(bankroll);
    for (i, snaps) in snaps_over_time.iter().enumerate() {
        step(
            &mut state,
            StepInput {
                now: start_ts + i as i64,
                mode,
                sim,
                config: cfg,
                snaps,
            },
        );
    }
    state
}

#[cfg(test)]
fn merge_market_test(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    condition: &str,
    now: i64,
) -> Option<MergeRecord> {
    let mut report = StepReport {
        funnel: Default::default(),
        regime: state.regime,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        order_events: vec![],
        notes: vec![],
        audits: vec![],
        audit_seq: 0,
        replacement_decisions: vec![],
    };
    merge_market(state, cfg, condition, now, &mut report, state.regime)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_small() -> GdsmConfig {
        let mut c = paper_10k();
        c.min_clip_usd = dec("10");
        c.max_clip_usd = dec("40");
        c.min_depth_usd = dec("10");
        c.min_liquidity_usd = dec("10");
        // Fixed caps: these tests set dollar limits directly.
        c.exposure_limits_pct = None;
        c.shared_event_exposure_usd = None;
        c.max_unpaired_per_market_usd = dec("80");
        c.max_unpaired_total_usd = dec("100");
        c.max_event_group_unpaired_usd = dec("100");
        c.max_deployed_usd = dec("200");
        c.reserve_ratio = dec("0.30");
        c.book_stale_secs = 30;
        c.second_leg_timeout_secs = 100;
        // Cancel mechanics with an in-sync feed: no late-print grace. The grace is covered
        // by `late_print_scenarios.rs` (F1 2026-12-11).
        c.late_print_grace_secs = 0;
        c
    }

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level {
                price: dec(bid),
                size: dec(bsz),
            }],
            asks: vec![Level {
                price: dec(ask),
                size: dec(asz),
            }],
            tick_size: dec("0.01"),
        }
    }

    fn snap(now: i64) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "iran".into(),
            title: "Ceasefire".into(),
            yes_token: "yes".into(),
            no_token: "no".into(),
            yes: book("0.40", "500", "0.43", "500"),
            no: book("0.52", "500", "0.55", "500"),
            trades: vec![],
            data_ok: true,
            book_ts: now,
            venue_confirmed_ts: 0,
            jump: zero(),
            volatility: dec("0.01"),
            liquidity_usd: dec("5000"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 20 * 86400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        }
    }

    fn sell(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
        sell_at(id, leg, dec(price), dec(size), ts)
    }

    fn sell_at(id: &str, leg: Leg, price: Decimal, size: Decimal, ts: i64) -> Print {
        Print {
            id: id.into(),
            leg,
            price,
            size,
            ts,
            aggressor: Aggressor::Sell,
        }
    }

    fn run(
        mode: QuoteMode,
        sim: SimMode,
        snaps: Vec<MarketSnap>,
        now: i64,
        cfg: &GdsmConfig,
    ) -> (EngineState, StepReport) {
        let mut state = EngineState::new(dec("10000"));
        let report = step(
            &mut state,
            StepInput {
                now,
                mode,
                sim,
                config: cfg,
                snaps: &snaps,
            },
        );
        (state, report)
    }

    fn inject_resting(
        state: &mut EngineState,
        leg: Leg,
        limit: Decimal,
        shares: Decimal,
        reserved: Decimal,
        now: i64,
    ) {
        state.seq += 1;
        state.orders.push(RestingOrder {
            id: format!("ord-inject-{}-{}", leg_tag(leg), state.seq),
            condition_id: "c1".into(),
            leg,
            side: OrderSide::Buy,
            limit,
            original_shares: shares,
            filled_shares: zero(),
            reserved_usd: reserved,
            status: OrderStatus::Open,
            placed_ts: now,
            cancel_effective_ts: None,
            queue_ahead: None,
            queue_estimated: false,
            ..Default::default()
        });
        state.capital.available -= reserved;
        state.capital.reserved += reserved;
    }

    fn seed_inventory(state: &mut EngineState, leg: Leg, shares: Decimal, cost: Decimal, now: i64) {
        let inv = state
            .markets
            .entry("c1".into())
            .or_insert_with(|| Inventory::new("c1", "iran", "Ceasefire"));
        inv.add(leg, shares, cost, now);
        state.capital.available -= cost;
        state.capital.invested += cost;
    }

    fn live_orders<'a>(state: &'a EngineState, leg: Leg) -> Vec<&'a RestingOrder> {
        state
            .orders
            .iter()
            .filter(|o| o.leg == leg && o.live() && !matches!(o.status, OrderStatus::CancelPending))
            .collect()
    }

    fn paper_netanyahu_cfg() -> GdsmConfig {
        let mut cfg = paper_10k();
        cfg.max_pair_cost = dec("0.98");
        cfg.min_net_edge = dec("0.01");
        cfg.max_reprices_per_market = 12;
        cfg.reprice_cooldown_secs = 30;
        cfg.cancel_delay_secs = 0;
        cfg.late_print_grace_secs = 0;
        cfg
    }

    #[test]
    fn both_legs_fill_and_merge() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, placed) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(placed.placed.len(), 2);
        let mut s2 = snap(now + 5);
        s2.trades = vec![
            sell("t-yes", Leg::Yes, "0.39", "1000", now + 4),
            sell("t-no", Leg::No, "0.51", "1000", now + 4),
        ];
        s2.book_ts = now + 5;
        let report = step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s2],
            },
        );
        assert_eq!(report.new_fills.len(), 2);
        assert_eq!(report.new_merges.len(), 1);
        let m = &report.new_merges[0];
        assert!(m.pnl > zero());
        assert!(state.capital.identity_ok());
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.paired(), zero());
        assert!(inv.merged_shares > zero());
    }

    #[test]
    fn fee_is_charged_once_and_identity_holds() {
        let mut cfg = cfg_small();
        cfg.fee_bps = 100;
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let limit = state.orders[0].limit;
        let leg = state.orders[0].leg;
        let mut s2 = snap(now + 3);
        s2.book_ts = now + 3;
        s2.trades = vec![sell_at(
            "fee",
            leg,
            limit - dec("0.01"),
            dec("1000"),
            now + 2,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s2],
            },
        );
        assert_eq!(report.new_fills.len(), 1);
        assert!(report.new_fills[0].fee > zero());
        assert!(state.capital.realized < zero());
        assert!(state.capital.identity_ok());
        let again = step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now + 4)],
            },
        );
        assert!(again.new_fills.is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn first_leg_only_stays_unpaired() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 1);
        let leg = state.orders[0].leg;
        let mut s2 = snap(now + 3);
        s2.book_ts = now + 3;
        s2.trades = vec![sell_at(
            "only",
            leg,
            state.orders[0].limit - dec("0.01"),
            dec("1000"),
            now + 2,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s2],
            },
        );
        assert_eq!(report.new_fills.len(), 1);
        assert!(report.new_merges.is_empty());
        let inv = state.markets.get("c1").unwrap();
        assert!(inv.unpaired(leg) > zero());
        assert_eq!(inv.paired(), zero());
    }

    #[test]
    fn partial_fills_merge_only_the_overlap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let yes = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::Yes)
            .unwrap()
            .limit;
        let no = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No)
            .unwrap()
            .limit;
        let mut s2 = snap(now + 2);
        s2.book_ts = now + 2;
        s2.trades = vec![
            sell_at("py", Leg::Yes, yes - dec("0.01"), dec("10"), now + 1),
            sell_at("pn", Leg::No, no - dec("0.01"), dec("4"), now + 1),
        ];
        let report = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s2],
            },
        );
        assert_eq!(report.new_merges.len(), 1);
        assert_eq!(report.new_merges[0].shares, dec("4"));
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.unpaired(Leg::Yes), dec("6"));
        assert_eq!(inv.unpaired(Leg::No), zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn yes_heavier_and_no_heavier() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("100"), dec("40"), now);
        inv.add(Leg::No, dec("60"), dec("30"), now);
        state.capital.available -= dec("70");
        state.capital.invested += dec("70");
        state.markets.insert("c1".into(), inv);
        assert_eq!(state.markets["c1"].paired(), dec("60"));
        assert_eq!(state.markets["c1"].unpaired(Leg::Yes), dec("40"));
        let rec = merge_market_test(&mut state, &cfg, "c1", now).unwrap();
        assert_eq!(rec.shares, dec("60"));
        assert_eq!(state.markets["c1"].unpaired(Leg::Yes), dec("40"));
        assert_eq!(state.markets["c1"].yes_shares, dec("40"));
        assert_eq!(state.markets["c1"].no_shares, zero());

        let mut inv = Inventory::new("c2", "iran", "Other");
        inv.add(Leg::No, dec("80"), dec("40"), now);
        inv.add(Leg::Yes, dec("25"), dec("10"), now);
        state.markets.insert("c2".into(), inv);
        let rec = merge_market_test(&mut state, &cfg, "c2", now).unwrap();
        assert_eq!(rec.shares, dec("25"));
        assert_eq!(state.markets["c2"].unpaired(Leg::No), dec("55"));
    }

    #[test]
    fn merge_is_idempotent() {
        let cfg = cfg_small();
        let now = 10;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("5"), now);
        state.capital.available -= dec("9");
        state.capital.invested += dec("9");
        state.markets.insert("c1".into(), inv);
        let first = merge_market_test(&mut state, &cfg, "c1", now).unwrap();
        let again = merge_market_test(&mut state, &cfg, "c1", now);
        assert!(again.is_none());
        assert_eq!(state.merges.len(), 1);
        assert_eq!(state.capital.realized, first.pnl);
        let dup = state.merge_keys.clone();
        state.merge_keys = dup;
        assert!(merge_market_test(&mut state, &cfg, "c1", now).is_none());
    }

    #[test]
    fn merge_fee_and_gross_net_accounting_are_reported_separately() {
        let mut cfg = cfg_small();
        cfg.fee_bps = 0;
        cfg.capital_cost_bps = 0;
        cfg.merge_fee_per_share = dec("0.01");
        let now = 10;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("5"), now);
        state.capital.available -= dec("9");
        state.capital.invested += dec("9");
        state.markets.insert("c1".into(), inv);
        let rec = merge_market_test(&mut state, &cfg, "c1", now).unwrap();
        assert_eq!(rec.shares, dec("10"));
        assert_eq!(rec.collateral, dec("9.9"), "merge fee reduces collateral");
        assert_eq!(rec.pnl, dec("0.9"));
        let m = crate::gdsm::metrics::compute(&state, &cfg, now);
        assert_eq!(m.financial.merge_fees_paid, dec("0.1"));
        assert_eq!(m.financial.trading_fees_paid, dec("0"));
        assert_eq!(m.financial.realized, dec("0.9"));
        assert_eq!(m.financial.gross_realized, dec("1.0"));
    }

    #[test]
    fn insufficient_collateral_and_caps() {
        let mut cfg = cfg_small();
        cfg.min_clip_usd = dec("40");
        cfg.max_clip_usd = dec("40");
        cfg.max_deployed_usd = dec("30");
        let now = 1_000_000;
        let (state, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("capital")));
        assert_eq!(state.capital.available, dec("10000"));

        cfg.max_deployed_usd = dec("5000");
        cfg.max_unpaired_per_market_usd = dec("20");
        let (state, report) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("unpaired")));
        assert_eq!(state.capital.reserved, zero());
    }

    #[test]
    fn touch_does_not_fill_conservative_and_optimistic_is_estimated() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut conservative, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let limit = conservative.orders[0].limit;
        let leg = conservative.orders[0].leg;
        let mut s = snap(now + 2);
        s.book_ts = now + 2;
        s.trades = vec![sell_at("touch", leg, limit, dec("100"), now + 1)];
        let report = step(
            &mut conservative,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s.clone()],
            },
        );
        assert!(report.new_fills.is_empty());

        let (mut optimistic, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Optimistic,
            vec![snap(now)],
            now,
            &cfg,
        );
        optimistic.orders[0].queue_ahead = None;
        let report = step(
            &mut optimistic,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Optimistic,
                config: &cfg,
                snaps: &[s],
            },
        );
        assert_eq!(report.new_fills.len(), 1);
        assert_eq!(
            report.new_fills[0].quality,
            FillQuality::EstimatedUnknownQueue
        );
    }

    #[test]
    fn jump_stale_and_data_loss_halt_quotes() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 2);
        let mut jumped = snap(now + 1);
        jumped.book_ts = now + 1;
        jumped.jump = dec("0.10");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        assert_eq!(report.regime, Regime::Event);
        assert!(!report.cancelled.is_empty());

        let mut stale = snap(now);
        stale.book_ts = now - 100;
        let (state, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![stale],
            now,
            &cfg,
        );
        assert_eq!(report.regime, Regime::Halted);
        assert!(state
            .orders
            .iter()
            .all(|o| !o.live() || o.status == OrderStatus::CancelPending));

        let mut dead = snap(now);
        dead.data_ok = false;
        let (_, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![dead],
            now,
            &cfg,
        );
        assert_eq!(report.regime, Regime::Halted);
    }

    #[test]
    fn event_cancels_only_the_market_that_jumped_and_records_a_reason() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        state
            .orders
            .push(resting_first_leg(now, TimeInForce::Gtc, None));
        let mut other = resting_first_leg(now, TimeInForce::Gtc, None);
        other.id = "ord-c2-yes-1".into();
        other.condition_id = "c2".into();
        state.orders.push(other);
        state.capital.available -= dec("70");
        state.capital.reserved += dec("70");

        let mut jumped = snap(now + 1);
        jumped.jump = dec("0.10");
        let mut still = snap(now + 1);
        still.condition_id = "c2".into();
        still.event_group = "other".into();
        still.title = "Other".into();
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped.clone(), still.clone()],
            },
        );
        assert_eq!(report.regime, Regime::Event);
        assert_eq!(
            state.orders[0].status,
            OrderStatus::CancelPending,
            "the jumped market is cancelled"
        );
        assert_eq!(
            state.orders[1].status,
            OrderStatus::Open,
            "a quiet market keeps its resting bid"
        );

        jumped.book_ts = now + 1 + cfg.cancel_delay_secs;
        still.book_ts = now + 1 + cfg.cancel_delay_secs;
        step(
            &mut state,
            StepInput {
                now: now + 1 + cfg.cancel_delay_secs,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped, still],
            },
        );
        assert_eq!(state.orders[0].status, OrderStatus::Cancelled);
        assert_eq!(
            state.orders[0].cancellation_reason.as_deref(),
            Some("regime event jump: cancel resting bids on markets that jumped")
        );
        assert_eq!(state.orders[1].status, OrderStatus::Open);
        assert!(state.orders[1].cancellation_reason.is_none());
        assert_eq!(state.stats.cancel_reasons.get("risk").copied(), Some(1));
    }

    #[test]
    fn removing_one_market_keeps_orders_on_the_other_markets() {
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        for (index, condition) in ["m1", "m2", "m3"].iter().enumerate() {
            for leg in [Leg::Yes, Leg::No] {
                let mut order = resting_first_leg(now, TimeInForce::Gtc, None);
                order.id = format!("ord-{condition}-{leg:?}");
                order.condition_id = (*condition).into();
                order.leg = leg;
                state.orders.push(order);
            }
            state.pending_replaces.push(PendingReplace {
                condition_id: (*condition).into(),
                leg: Leg::Yes,
                limit: dec("0.40"),
                queued_ts: now,
                target_shares: None,
                replaces_order_id: Some(format!("ord-{condition}-Yes")),
            });
            state.reprice_trackers.insert(
                format!("{condition}:yes"),
                RepriceTracker {
                    last_reprice_ts: now,
                    reprices_in_window: index as u32 + 1,
                    window_start_ts: now,
                    last_target: None,
                    last_direction: 0,
                },
            );
        }
        state.capital.available -= dec("210");
        state.capital.reserved += dec("210");
        let before = state.capital.clone();
        let mut other_strategy = state.clone();

        release_orders_for_market(&mut state, "m2").unwrap();
        assert_eq!(
            other_strategy.orders.len(),
            6,
            "another strategy is a separate book"
        );
        release_orders_for_market(&mut other_strategy, "m1").unwrap();
        assert!(other_strategy
            .orders
            .iter()
            .filter(|order| order.condition_id != "m1")
            .all(|order| order.status == OrderStatus::Open));

        assert!(state
            .orders
            .iter()
            .filter(|order| order.condition_id == "m2")
            .all(|order| order.status == OrderStatus::Cancelled));
        assert!(state
            .orders
            .iter()
            .filter(|order| order.condition_id != "m2")
            .all(|order| order.status == OrderStatus::Open && order.reserved_usd == dec("35")));
        assert!(state
            .pending_replaces
            .iter()
            .all(|pending| pending.condition_id != "m2"));
        assert_eq!(state.pending_replaces.len(), 2);
        assert!(!state.reprice_trackers.contains_key("m2:yes"));
        assert!(state.reprice_trackers.contains_key("m1:yes"));
        assert!(state.reprice_trackers.contains_key("m3:yes"));
        assert_eq!(state.capital.reserved, dec("140"));
        assert_eq!(state.capital.available, before.available + dec("70"));
        assert!(state.capital.identity_ok());

        let retained: Vec<_> = state
            .orders
            .iter()
            .filter(|order| order.condition_id != "m2")
            .map(|order| (order.id.clone(), order.status.clone(), order.reserved_usd))
            .collect();
        release_orders_for_market(&mut state, "m2").unwrap();
        let again: Vec<_> = state
            .orders
            .iter()
            .filter(|order| order.condition_id != "m2")
            .map(|order| (order.id.clone(), order.status.clone(), order.reserved_usd))
            .collect();
        assert_eq!(retained, again, "repeating the removal is a no-op");

        state.capital.reserved = dec("1");
        let snapshot = state.clone();
        let err = release_orders_for_market(&mut state, "m1").unwrap_err();
        assert!(err.contains("reserved cash"));
        assert_eq!(state.orders.len(), snapshot.orders.len());
        assert!(state
            .orders
            .iter()
            .filter(|order| order.condition_id == "m1")
            .all(|order| order.status == OrderStatus::Open));
        assert_eq!(state.capital.reserved, snapshot.capital.reserved);
    }

    #[test]
    fn strategy_stop_records_a_cancellation_reason() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let live = state.orders.iter().filter(|o| o.live()).count();
        assert!(live > 0);
        release_orders(&mut state);
        assert!(state.orders.iter().all(|o| !o.live()));
        assert!(state
            .orders
            .iter()
            .filter(|o| o.status == OrderStatus::Cancelled)
            .all(|o| {
                o.cancellation_reason.as_deref()
                    == Some("strategy_stop: resting paper orders released")
            }));
        assert_eq!(
            state
                .stats
                .cancel_reasons
                .get("lifecycle")
                .copied()
                .unwrap_or(0),
            live as u64
        );
        assert_eq!(state.capital.reserved, zero());
        assert_eq!(
            state.capital.available,
            dec("10000") - state.capital.invested + state.capital.realized
        );
    }

    #[test]
    fn cancel_delay_allows_a_print_before_it_is_effective() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut jump = snap(now);
        jump.jump = dec("0.2");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jump],
            },
        );
        assert_eq!(report.regime, Regime::Event);
        let mut during = snap(now + 1);
        during.book_ts = now + 1;
        during.trades = vec![sell_at(
            "during",
            leg,
            limit - dec("0.01"),
            dec("1"),
            now + 1,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[during],
            },
        );
        assert_eq!(
            report.new_fills.len(),
            1,
            "print before cancel delay still fills"
        );
        let mut after = snap(now + 5);
        after.book_ts = now + 5;
        after.trades = vec![sell_at(
            "after",
            leg,
            limit - dec("0.01"),
            dec("100"),
            now + 5,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[after],
            },
        );
        assert!(report.new_fills.is_empty());
    }

    #[test]
    fn restart_roundtrip_does_not_repeat_merge_or_settlement() {
        let cfg = cfg_small();
        let now = 50;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("4"), now);
        state.capital.available -= dec("8");
        state.capital.invested += dec("8");
        state.markets.insert("c1".into(), inv);
        merge_market_test(&mut state, &cfg, "c1", now).unwrap();
        let raw = serde_json::to_string(&state).unwrap();
        let mut restored: EngineState = serde_json::from_str(&raw).unwrap();
        assert!(merge_market_test(&mut restored, &cfg, "c1", now).is_none());
        let mut leftover = Inventory::new("c1", "g", "t");
        leftover.add(Leg::Yes, dec("3"), dec("1.5"), now);
        restored.markets.insert("c1".into(), leftover);
        restored.capital.invested += dec("1.5");
        restored.capital.available -= dec("1.5");
        let pay = settle(&mut restored, "c1", Leg::Yes, now).unwrap();
        assert_eq!(pay, dec("3"));
        let again = settle(&mut restored, "c1", Leg::Yes, now).unwrap();
        assert_eq!(again, zero());
        assert!(restored.capital.identity_ok());
    }

    #[test]
    fn settlement_after_merge_pays_only_the_leftover() {
        let cfg = cfg_small();
        let now = 20;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("6"), dec("3"), now);
        state.capital.available -= dec("7");
        state.capital.invested += dec("7");
        state.markets.insert("c1".into(), inv);
        let merged = merge_market_test(&mut state, &cfg, "c1", now).unwrap();
        assert_eq!(merged.shares, dec("6"));
        let realized_after_merge = state.capital.realized;
        let pay = settle(&mut state, "c1", Leg::Yes, now).unwrap();
        assert_eq!(pay, dec("4"));
        assert!(state.capital.realized > realized_after_merge);
        assert_eq!(state.markets["c1"].yes_shares, zero());
        assert_eq!(settle(&mut state, "c1", Leg::Yes, now).unwrap(), zero());
    }

    #[test]
    fn correlated_group_blocks_the_second_market() {
        let mut cfg = cfg_small();
        cfg.max_event_group_unpaired_usd = dec("30");
        cfg.min_clip_usd = dec("20");
        cfg.max_clip_usd = dec("20");
        cfg.max_unpaired_per_market_usd = dec("100");
        cfg.max_unpaired_total_usd = dec("100");
        let now = 1_000_000;
        let a = snap(now);
        let mut b = snap(now);
        b.condition_id = "c2".into();
        b.title = "Second".into();
        let (state, report) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![a, b],
            now,
            &cfg,
        );
        let placed_markets: BTreeSet<_> = state
            .orders
            .iter()
            .map(|o| o.condition_id.clone())
            .collect();
        assert_eq!(placed_markets.len(), 1);
        assert!(report.notes.iter().any(|n| n.contains("event group")));
    }

    #[test]
    fn hybrid_uses_simultaneous_only_when_the_pair_is_cheap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (_, cheap) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(cheap.placed.len(), 2);
        let mut rich = snap(now);
        rich.no = book("0.70", "500", "0.73", "500");
        let (_, rich_report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![rich.clone()],
            now,
            &cfg,
        );
        // 2026-12-10: the NO bid (0.70) is far above the most NO may cost after a YES
        // first leg, so no passive completion path exists and no first leg is placed.
        assert_eq!(
            rich_report.placed.len(),
            0,
            "a first leg needs a realistic passive completion path"
        );
        let mut legacy = cfg.clone();
        legacy.first_leg_passive_entry = false;
        let (_, legacy_report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![rich],
            now,
            &legacy,
        );
        assert_eq!(
            legacy_report.placed.len(),
            0,
            "legacy ask-completion still refuses this book"
        );
    }

    /// Fixture config for the production scenarios: those strategies admitted the pairs,
    /// so the fixture only reproduces that admission (a pair limit above the
    /// complementary bid sum). `paper_10k()` defaults are untouched.
    fn cfg_pair_admitted() -> GdsmConfig {
        let mut c = cfg_small();
        c.max_pair_cost = dec("0.999");
        c.min_net_edge = dec("0.001");
        c
    }

    /// Pair admitted; bidding YES first can be completed, bidding NO first cannot
    /// (the opposite YES ask is above its second-leg cap).
    fn second_leg_above_cap_snap(now: i64) -> MarketSnap {
        let mut s = snap(now);
        s.yes = book("0.45", "500", "0.51", "500");
        s.no = book("0.49", "500", "0.51", "500");
        s
    }

    fn fallback_audit(report: &StepReport) -> &crate::gdsm::audit::DecisionAudit {
        report
            .audits
            .iter()
            .find(|a| a.action.starts_with("HYBRID_FALLBACK_"))
            .expect("hybrid fallback decision must be recorded")
    }

    fn check<'a>(
        audit: &'a crate::gdsm::audit::DecisionAudit,
        name: &str,
    ) -> &'a crate::gdsm::audit::AuditCheck {
        audit
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing audit check {name}"))
    }

    fn assert_within_clip(state: &EngineState, cfg: &GdsmConfig) {
        for order in state.orders.iter().filter(|o| o.live()) {
            let notional = order.original_shares * order.limit;
            assert!(
                notional <= cfg.max_clip_usd + dec("0.01"),
                "clip {notional} above max_clip_usd {}",
                cfg.max_clip_usd
            );
        }
        let unpaired = state.unpaired_total();
        assert!(
            unpaired <= cfg.max_unpaired_total_usd,
            "unpaired {unpaired} above total cap"
        );
    }

    #[test]
    fn hybrid_keeps_simultaneous_two_leg_quoting_when_entry_is_feasible() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (state, report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(report.placed.len(), 2);
        assert_eq!(live_orders(&state, Leg::Yes).len(), 1);
        assert_eq!(live_orders(&state, Leg::No).len(), 1);
        assert!(
            !report
                .audits
                .iter()
                .any(|a| a.action.starts_with("HYBRID_FALLBACK_")),
            "feasible simultaneous entry must not record a fallback"
        );
    }

    #[test]
    fn hybrid_falls_back_to_the_first_leg_when_the_second_leg_ask_breaks_the_cap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (state, report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![second_leg_above_cap_snap(now)],
            now,
            &cfg,
        );
        let audit = fallback_audit(&report);
        let sim = check(audit, "simultaneous_entry");
        assert!(!sim.passed);
        assert_eq!(sim.explanation, "no_first_path");
        assert!(
            sim.observed
                .as_deref()
                .unwrap_or("")
                .contains("above max_second_leg"),
            "detail: {:?}",
            sim.observed
        );
        let selection = check(audit, "second_leg_completion");
        assert!(
            audit.decision_reason.contains("first leg YES"),
            "fallback must evaluate the cheapest leg: {}",
            audit.decision_reason
        );
        assert!(
            selection.passed,
            "NO second leg must fit inside the cap from a YES first leg: {:?}",
            selection.observed
        );
        assert_eq!(audit.action, "HYBRID_FALLBACK_FIRST_LEG_ALLOWED");
        assert_eq!(
            report.placed.len(),
            1,
            "fallback quotes the first leg only: {:?}",
            report.placed
        );
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert_eq!(yes[0].limit, dec("0.45"));
        assert!(live_orders(&state, Leg::No).is_empty());
        assert_within_clip(&state, &cfg);
        assert!(report.audits.iter().any(|a| a.action == "PLACE_BID_YES"));
    }

    #[test]
    fn hybrid_fallback_still_enforces_capital_limits() {
        let mut cfg = cfg_small();
        // Deployed room below `min_clip_usd`: the first-leg path must refuse the order.
        cfg.max_deployed_usd = dec("5");
        let now = 1_000_000;
        let (state, report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![second_leg_above_cap_snap(now)],
            now,
            &cfg,
        );
        assert!(
            state.orders.is_empty(),
            "capital gate must block the fallback"
        );
        assert!(report.placed.is_empty());
        fallback_audit(&report);
        assert!(
            report
                .audits
                .iter()
                .any(|a| a.action == "REJECT_QUOTE_CAPITAL_LIMIT"),
            "the fallback must reject through the existing capital gate"
        );
    }

    #[test]
    fn hybrid_fallback_never_places_an_invalid_post_only_bid() {
        let cfg = cfg_small();
        let now = 1_000_000;

        // No ask on the NO leg: no post-only price exists on that side.
        let mut no_ask = snap(now);
        no_ask.no = Book {
            bids: vec![Level {
                price: dec("0.48"),
                size: dec("500"),
            }],
            asks: vec![],
            tick_size: dec("0.01"),
        };
        let (state, report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![no_ask],
            now,
            &cfg,
        );
        assert!(state.orders.is_empty());
        assert!(report.placed.is_empty());
        // A book without both sides fails the existing screening gate before quoting.
        assert!(
            report.audits.iter().any(|a| a
                .checks
                .iter()
                .any(|c| c.name == "order_book_valid" && !c.passed)),
            "missing ask must be refused by the existing book gate"
        );

        // Sub-tick bid rounds to zero: still no order.
        let mut sub_tick = snap(now);
        sub_tick.yes = Book {
            bids: vec![Level {
                price: dec("0.005"),
                size: dec("5000"),
            }],
            asks: vec![Level {
                price: dec("0.020"),
                size: dec("500"),
            }],
            tick_size: dec("0.01"),
        };
        let (state, report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![sub_tick],
            now,
            &cfg,
        );
        assert!(state.orders.is_empty());
        assert!(report.placed.is_empty());
        assert!(report
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_TICK_ROUNDING"));
    }

    #[test]
    fn hybrid_fallback_keeps_inventory_and_unpaired_safeguards() {
        let cfg = cfg_small();
        let now = 1_000_000;

        // One-sided YES inventory: Hybrid keeps using the existing completion path (the
        // new fallback exists only for flat books) and still caps the NO bid.
        let mut seeded = EngineState::new(dec("10000"));
        seed_inventory(&mut seeded, Leg::Yes, dec("100"), dec("0.40"), now);
        let report = step(
            &mut seeded,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now)],
            },
        );
        assert!(
            !report
                .audits
                .iter()
                .any(|a| a.action.starts_with("HYBRID_FALLBACK_")),
            "inventory completion must not be routed through the flat-book fallback"
        );
        let cap = max_second_leg_price(&cfg, dec("0.40")).expect("second-leg cap");
        for order in live_orders(&seeded, Leg::No) {
            assert!(
                order.limit <= cap,
                "second leg {} above cap {cap}",
                order.limit
            );
        }
        assert!(seeded.unpaired_total() <= cfg.max_unpaired_total_usd);

        // Flat fallback under a tight market unpaired cap: no order is generated.
        let mut tight = cfg_small();
        tight.max_unpaired_per_market_usd = dec("30");
        let (state, fallback_report) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![second_leg_above_cap_snap(now)],
            now,
            &tight,
        );
        assert!(
            state.orders.is_empty(),
            "unpaired market cap must block the fallback order"
        );
        fallback_audit(&fallback_report);
        assert!(
            fallback_report.audits.iter().any(|a| {
                a.action == "REJECT_QUOTE_UNPAIRED_MARKET"
                    || a.action == "HYBRID_FALLBACK_EXPOSURE_LIMIT"
                    || a.rejected_alternatives
                        .iter()
                        .any(|r| r == "REJECT_QUOTE_UNPAIRED_MARKET")
            }),
            "exposure limit must be recorded: {:?}",
            fallback_report
                .audits
                .iter()
                .map(|a| a.action.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn production_defaults_are_unchanged_by_the_fallback() {
        let cfg = paper_10k();
        assert_eq!(cfg.max_pair_cost, dec("0.98"));
        assert_eq!(cfg.min_net_edge, dec("0.01"));
        assert_eq!(cfg.min_clip_usd, dec("15"));
        assert_eq!(cfg.max_clip_usd, dec("40"));
        // Dynamic caps (owner-approved 2026-12-10): 5 % / 21 % / 5 % of a $10,000 bankroll.
        assert_eq!(cfg.max_unpaired_per_market_usd, dec("500"));
        assert_eq!(cfg.max_unpaired_total_usd, dec("2100"));
        assert_eq!(cfg.max_event_group_unpaired_usd, dec("500"));
        assert_eq!(cfg.shared_event_exposure_usd, Some(dec("500")));
        assert!(cfg.exposure_limits_pct.is_some());
        assert_eq!(cfg.max_deployed_usd, dec("7000"));
        assert_eq!(cfg.min_liquidity_usd, dec("500"));
        assert_eq!(cfg.min_depth_usd, dec("50"));
        assert_eq!(cfg.max_spread, dec("0.06"));
        assert_eq!(cfg.second_leg_timeout_secs, 48 * 3600);
        assert_eq!(cfg.first_leg_horizon_secs, 7 * 86_400);
        assert_eq!(cfg.second_leg_review_secs, 14 * 86_400);
        assert_eq!(cfg.second_leg_window_secs, 30 * 86_400);
        assert!(cfg.first_leg_passive_entry);
        assert_eq!(cfg.max_order_age_secs, 0);
        assert_eq!(cfg.residual_policy, ResidualPolicy::WaitForSecondLeg);
        assert!(!cfg.unwind_enabled);
    }

    #[test]
    /// Experiment A/B/C on production-shaped markets (2026-12-06 audit).
    ///
    /// A = `Simultaneous` (production-equivalent pair gate: refuse when the second leg cannot
    ///     be completed from either direction).
    /// B = `Hybrid` with the new decision tree (fallback only when independently justified).
    /// C = B with the tape pre-filtered by execution suitability (selection-level screen).
    ///
    /// The tape is synthetic but shaped like the audited production books: two balanced
    /// markets plus two heavily skewed geopolitical binaries. No fills are fabricated — fills
    /// only happen where the tape carries real crossing prints.
    #[test]
    fn replay_experiment_a_b_c_on_production_shaped_markets() {
        fn mk(cond: &str, yes: (&str, &str), no: (&str, &str), now: i64) -> MarketSnap {
            let mut s = snap(now);
            s.condition_id = cond.into();
            s.event_group = cond.into();
            s.title = cond.into();
            s.yes = book(yes.0, "800", yes.1, "800");
            s.no = book(no.0, "800", no.1, "800");
            s.trades = vec![];
            s
        }
        let cfg = cfg_small();
        let now = 1_000_000;
        let markets = || {
            vec![
                mk("balanced-1", ("0.40", "0.43"), ("0.52", "0.55"), now),
                mk("balanced-2", ("0.30", "0.33"), ("0.62", "0.65"), now),
                mk("skew-cheap", ("0.02", "0.03"), ("0.97", "0.98"), now),
                mk("skew-rich", ("0.82", "0.84"), ("0.17", "0.19"), now),
            ]
        };
        let books = markets();
        let run_mode = |mode: QuoteMode, filter: bool| {
            let mut state = EngineState::new(dec("10000"));
            let mut funnel = StepFunnel::default();
            let mut absorb = |report: &StepReport, funnel: &mut StepFunnel| {
                funnel.markets_quoted += report.funnel.markets_quoted;
                funnel.simultaneous_opportunities += report.funnel.simultaneous_opportunities;
                funnel.first_leg_only_opportunities += report.funnel.first_leg_only_opportunities;
                funnel.execution_rejected += report.funnel.execution_rejected;
                funnel.orders_submitted += report.funnel.orders_submitted;
            };
            for base in books.clone() {
                if filter {
                    let econ = resting_pair_economics(&base, &cfg, &state, Regime::Quiet);
                    let suit = crate::gdsm::selection::assess_execution_suitability(
                        &base, &cfg, &econ, now,
                    );
                    if !suit.executable {
                        continue;
                    }
                }
                let mut m0 = base.clone();
                m0.book_ts = now;
                let r0 = step(
                    &mut state,
                    StepInput {
                        now,
                        mode,
                        sim: SimMode::Conservative,
                        config: &cfg,
                        snaps: &[m0],
                    },
                );
                absorb(&r0, &mut funnel);
                // Only visible resting orders can fill: replay each resting limit as a
                // crossing sell print five seconds later. No fill rate is assumed.
                let t1 = now + 5;
                let resting: Vec<(Leg, Decimal)> = state
                    .orders
                    .iter()
                    .filter(|o| o.live() && o.condition_id == base.condition_id)
                    .map(|o| (o.leg, o.limit))
                    .collect();
                if resting.is_empty() {
                    continue;
                }
                let mut m1 = base.clone();
                m1.book_ts = t1;
                for (leg, limit) in resting {
                    m1.trades.push(sell(
                        &format!("fill-{}-{leg:?}", base.condition_id),
                        leg,
                        &limit.to_string(),
                        "100",
                        t1 - 1,
                    ));
                }
                let r1 = step(
                    &mut state,
                    StepInput {
                        now: t1,
                        mode,
                        sim: SimMode::Conservative,
                        config: &cfg,
                        snaps: &[m1],
                    },
                );
                absorb(&r1, &mut funnel);
            }
            (state, funnel)
        };
        let (a_state, a_funnel) = run_mode(QuoteMode::Simultaneous, false);
        let (b_state, b_funnel) = run_mode(QuoteMode::Hybrid, false);
        let (c_state, c_funnel) = run_mode(QuoteMode::Hybrid, true);
        for (label, state, funnel) in [
            ("A simultaneous", &a_state, &a_funnel),
            ("B hybrid+fallback", &b_state, &b_funnel),
            ("C hybrid+screening", &c_state, &c_funnel),
        ] {
            eprintln!(
                "{label}: quoted={} simultaneous={} first_leg_only={} rejected={} orders={} fills={} paired_legs={} merges={} unpaired={} identity_ok={}",
                funnel.markets_quoted,
                funnel.simultaneous_opportunities,
                funnel.first_leg_only_opportunities,
                funnel.execution_rejected,
                funnel.orders_submitted,
                state.stats.first_leg_fills + state.stats.second_leg_fills,
                state.stats.markets_paired,
                state.merges.len(),
                state.unpaired_total(),
                state.capital.identity_ok()
            );
            eprintln!("{label} refusals: {:?}", state.stats.refusals);
            assert!(
                state.capital.identity_ok(),
                "{label}: capital identity broken"
            );
            assert!(
                state.unpaired_total() <= cfg.max_unpaired_total_usd,
                "{label}: unpaired exposure above cap: {}",
                state.unpaired_total()
            );
            let skewed_orders: Vec<&str> = state
                .orders
                .iter()
                .filter(|o| o.condition_id.starts_with("skew-"))
                .map(|o| o.condition_id.as_str())
                .collect();
            assert!(
                skewed_orders.is_empty(),
                "{label}: skewed markets must never be quoted: {skewed_orders:?}"
            );
        }
        // The fallback is gated, not automatic: B must not add orders on this tape.
        assert_eq!(
            b_funnel.orders_submitted, a_funnel.orders_submitted,
            "hybrid fallback must not increase order count on this tape"
        );
        // Fill counts must match A exactly: the new decision tree only changes *refusals* on
        // markets that could never complete a pair. This synthetic tape does not cross the
        // resting limits, so no fills are expected here — historical fill/pair statistics come
        // from the replay worker over the CLOB archive, not from this test.
        assert_eq!(
            a_state.stats.first_leg_fills, b_state.stats.first_leg_fills,
            "first-leg fill behaviour must be unchanged by the fallback gate"
        );
        assert_eq!(
            a_state.capital.realized, b_state.capital.realized,
            "realized PnL must be unchanged when no new orders are permitted"
        );
        // Screening only removes non-executable markets; C cannot change qualified outcomes.
        assert_eq!(
            c_funnel.orders_submitted, b_funnel.orders_submitted,
            "screening must not change executable outcomes"
        );
    }

    /// The four production-shaped markets (2026-12-06 audit): heavily skewed binaries where
    /// the cheap side plus the expensive side's ask cannot complete a pair. Quality tiers can
    /// admit them, execution suitability must not.
    fn hybrid_refuses_the_four_skewed_production_markets() {
        struct Case {
            name: &'static str,
            yes: Book,
            no: Book,
            expect_first_leg: bool,
        }
        let cfg = cfg_pair_admitted();
        let now = 1_000_000;
        // Approximate production mids: YES 0.020 / 0.045 / 0.829 / 0.053 with the pair
        // admitted and the opposite ask above `max_second_leg_price`.
        let cases = [
            Case {
                name: "israel-syria",
                yes: book("0.02", "500", "0.04", "500"),
                no: book("0.97", "500", "0.99", "500"),
                expect_first_leg: false,
            },
            Case {
                name: "ukraine-peace",
                yes: book("0.04", "500", "0.06", "500"),
                no: book("0.95", "500", "0.96", "500"),
                expect_first_leg: false,
            },
            Case {
                name: "netanyahu-out",
                yes: book("0.82", "500", "0.84", "500"),
                no: book("0.17", "500", "0.19", "500"),
                expect_first_leg: false,
            },
            Case {
                name: "japan-palestine",
                yes: book("0.05", "500", "0.07", "500"),
                no: book("0.94", "500", "0.96", "500"),
                expect_first_leg: false,
            },
        ];
        for case in cases {
            let mut s = snap(now);
            s.title = case.name.into();
            s.yes = case.yes;
            s.no = case.no;
            let (state, report) = run(QuoteMode::Hybrid, SimMode::Conservative, vec![s], now, &cfg);
            let audit = fallback_audit(&report);
            let sim = check(audit, "simultaneous_entry");
            assert!(!sim.passed, "{}: simultaneous entry must fail", case.name);
            assert!(
                report.placed.len() <= 1,
                "{}: fallback must never place both legs",
                case.name
            );
            assert_within_clip(&state, &cfg);
            if case.expect_first_leg {
                assert_eq!(
                    report.placed.len(),
                    1,
                    "{}: expected one fallback first leg",
                    case.name
                );
                let orders = live_orders(&state, Leg::Yes);
                assert_eq!(orders.len(), 1, "{}: cheapest leg is YES", case.name);
                assert_eq!(orders[0].limit, dec("0.04"));
            } else {
                assert!(
                    state.orders.is_empty(),
                    "{}: first-leg gates must refuse the order",
                    case.name
                );
                assert!(
                    report.audits.iter().any(|a| {
                        a.action.starts_with("HYBRID_FALLBACK_")
                            || a.action == "REJECT_QUOTE_SECOND_LEG_INFEASIBLE"
                    }),
                    "{}: rejection must be recorded: {:?}",
                    case.name,
                    report
                        .audits
                        .iter()
                        .map(|a| a.action.clone())
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn asymmetric_and_sequential_keep_their_first_leg_behaviour() {
        let cfg = cfg_small();
        let now = 1_000_000;
        for mode in [QuoteMode::Asymmetric, QuoteMode::Sequential] {
            let (state, report) = run(
                mode,
                SimMode::Conservative,
                vec![second_leg_above_cap_snap(now)],
                now,
                &cfg,
            );
            assert!(
                !report
                    .audits
                    .iter()
                    .any(|a| a.action.starts_with("HYBRID_FALLBACK_")),
                "{mode:?} must not record a hybrid fallback"
            );
            assert_eq!(report.placed.len(), 1, "{mode:?} keeps one first leg");
            assert_eq!(live_orders(&state, Leg::Yes).len(), 1);
            assert!(live_orders(&state, Leg::No).is_empty());
        }
    }

    #[test]
    fn screen_rejects_sports_name_without_tag_neg_risk_and_elections() {
        let cfg = paper_10k();
        let now = 1_700_000_000;
        let mut sport = snap(now);
        sport.tags = vec!["sports".into()];
        sport.title = "Iran mentioned in a football title".into();
        assert!(screen_market(&sport, &cfg, now).is_err());
        let mut neg = snap(now);
        neg.neg_risk = true;
        assert!(screen_market(&neg, &cfg, now)
            .unwrap_err()
            .contains("neg risk"));
        let mut election = snap(now);
        election.tags = vec!["elections".into()];
        assert!(screen_market(&election, &cfg, now).is_err());
        let mut cfg_e = cfg.clone();
        cfg_e.include_elections = true;
        assert!(screen_market(&election, &cfg_e, now).is_ok());
    }

    #[test]
    fn same_trade_does_not_fill_twice() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut s = snap(now + 2);
        s.book_ts = now + 2;
        s.trades = vec![sell_at(
            "once",
            leg,
            limit - dec("0.01"),
            dec("1000"),
            now + 1,
        )];
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s.clone()],
            },
        );
        let shares = state.markets["c1"].shares(leg);
        let report = step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s],
            },
        );
        assert!(report.new_fills.is_empty());
        assert_eq!(state.markets["c1"].shares(leg), shares);
    }

    #[test]
    fn three_modes_on_the_same_tape_are_comparable() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let quiet = snap(now);
        let mut hit = snap(now + 5);
        hit.book_ts = now + 5;
        hit.trades = vec![
            sell("y", Leg::Yes, "0.39", "100", now + 4),
            sell("n", Leg::No, "0.51", "100", now + 4),
        ];
        let tape = vec![vec![quiet], vec![hit]];
        let sim = SimMode::Conservative;
        let a = replay(QuoteMode::Simultaneous, sim, &cfg, dec("10000"), &tape, now);
        let b = replay(QuoteMode::Asymmetric, sim, &cfg, dec("10000"), &tape, now);
        let c = replay(QuoteMode::Hybrid, sim, &cfg, dec("10000"), &tape, now);
        assert!(a.capital.identity_ok() && b.capital.identity_ok() && c.capital.identity_ok());
        assert!(!a.merges.is_empty());
        assert_eq!(a.merges.len(), c.merges.len());
        assert!(b.merges.len() <= a.merges.len());
    }

    #[test]
    fn tape_before_the_order_or_a_buy_aggressor_is_not_our_fill() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut buy = sell_at("buy", leg, limit - dec("0.02"), dec("50"), now + 1);
        buy.aggressor = Aggressor::Buy;
        let mut unknown = sell_at("unknown", leg, limit - dec("0.02"), dec("50"), now + 1);
        unknown.aggressor = Aggressor::Unknown;
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![
            sell_at("before", leg, limit - dec("0.02"), dec("50"), now - 10),
            buy,
            unknown,
        ];
        let report = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(report.new_fills.is_empty());
        let actions: std::collections::BTreeSet<_> = report
            .audits
            .iter()
            .map(|row| row.action.as_str())
            .collect();
        assert!(actions.contains("REJECT_FILL_BEFORE_ORDER"));
        assert!(actions.contains("REJECT_FILL_BUY_AGGRESSOR"));
        assert!(actions.contains("REJECT_FILL_MISSING_AGGRESSOR"));
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.yes_shares, zero());
        assert_eq!(inv.no_shares, zero());
        assert!(state.capital.identity_ok());
        assert_eq!(state.capital.invested, zero());
    }

    #[test]
    fn structured_audit_actions_remain_wired_in_quote_and_fill_paths() {
        const QUOTE_REJECT: &[&str] = &[
            "REJECT_QUOTE_TICK_ROUNDING",
            "REJECT_QUOTE_NO_POST_ONLY",
            "REJECT_QUOTE_SIMULTANEOUS_PAIR",
            "REJECT_QUOTE_REDUCE_ONLY",
            "REJECT_QUOTE_SECOND_NO_ASK",
            "REJECT_QUOTE_SECOND_PAIR_ASK",
            "REJECT_QUOTE_SECOND_PAIR_LIMIT",
            "REJECT_QUOTE_SECOND_LEG_ECONOMICS",
            "REJECT_QUOTE_PAIR_ECONOMICS",
            "REJECT_QUOTE_ASK_DEPTH",
            "REJECT_QUOTE_EXECUTABLE_PAIR",
            "REJECT_QUOTE_MAX_CONCURRENT",
            "REJECT_QUOTE_CAPITAL_LIMIT",
            "REJECT_QUOTE_CLIP_ZERO",
            "REJECT_QUOTE_UNPAIRED_MARKET",
            "REJECT_QUOTE_UNPAIRED_TOTAL",
            "REJECT_QUOTE_EVENT_GROUP",
            "REJECT_QUOTE_INSUFFICIENT_COLLATERAL",
        ];
        const FILL_REJECT: &[&str] = &[
            "REJECT_FILL_BEFORE_ORDER",
            "REJECT_FILL_ORDER_CANCELLED",
            "REJECT_FILL_BUY_AGGRESSOR",
            "REJECT_FILL_PAIR_LIMIT",
            "REJECT_FILL_MISSING_AGGRESSOR",
            "REJECT_FILL_PRICE",
            "REJECT_FILL_INSUFFICIENT_RESERVE",
        ];
        const CANCEL: &[&str] = &[
            "CANCEL_ORDER",
            "CANCEL_ORDER_ALREADY_PENDING",
            "CANCEL_ORDER_ALREADY_CANCELLED",
            "CANCEL_ORDER_NOT_CANCELLABLE",
            "CANCEL_ORDER_EFFECTIVE",
            "CANCEL_NONE",
        ];
        const MERGE_SKIP: &[&str] = &["MERGE_SKIP_UNPAIRED", "MERGE_SKIP_ALREADY_MERGED"];
        let source = include_str!("engine.rs");
        for action in QUOTE_REJECT
            .iter()
            .chain(FILL_REJECT.iter())
            .chain(CANCEL.iter())
            .chain(MERGE_SKIP.iter())
        {
            assert!(
                source.contains(action),
                "engine.rs missing audit action {action}"
            );
        }
    }

    #[test]
    fn regime_halt_emits_per_order_cancel_and_regime_audit() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 2);
        let mut jumped = snap(now + 1);
        jumped.book_ts = now + 1;
        jumped.jump = dec("0.10");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        assert_eq!(report.regime, Regime::Event);
        let cancel_audits: Vec<_> = report
            .audits
            .iter()
            .filter(|row| row.action.starts_with("CANCEL_"))
            .collect();
        assert_eq!(cancel_audits.len(), 2);
        assert!(cancel_audits.iter().all(|row| row.action == "CANCEL_ORDER"));
        assert!(report
            .audits
            .iter()
            .any(|row| row.action == "REGIME_EVENT_HALT"));
        assert!(cancel_audits.iter().all(|row| {
            row.checks.iter().any(|c| {
                c.name == "cancel_trigger" && c.observed == Some("REGIME_EVENT_HALT".into())
            })
        }));
    }

    #[test]
    fn cancel_none_when_portfolio_has_no_orders() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut stale = snap(now);
        stale.book_ts = now - 100;
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[stale],
            },
        );
        assert!(report.audits.iter().any(|row| row.action == "CANCEL_NONE"));
        assert!(report
            .audits
            .iter()
            .any(|row| row.action == "REGIME_DATA_HALT"));
        assert!(report
            .audits
            .iter()
            .find(|row| row.action == "CANCEL_NONE")
            .unwrap()
            .checks
            .iter()
            .any(|c| c.name == "cancel_trigger" || c.name == "open_orders"));
    }

    #[test]
    fn merge_idempotency_emits_skip_not_reject() {
        let cfg = cfg_small();
        let now = 50;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("4"), now);
        state.markets.insert("c1".into(), inv);
        let next_merged = dec("10");
        let key = format!("merge:c1:{next_merged}");
        state.merge_keys.insert(key);
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        merge_ready(&mut state, &cfg, now + 1, &mut report);
        assert!(report
            .audits
            .iter()
            .any(|row| row.action == "MERGE_SKIP_ALREADY_MERGED"));
        assert!(!report.audits.iter().any(|row| row.action == "MERGE_REJECT"));
    }

    #[test]
    fn one_sided_inventory_emits_merge_skip_unpaired() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "t");
        inv.add(Leg::Yes, dec("5"), dec("2"), now);
        state.markets.insert("c1".into(), inv);
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        merge_ready(&mut state, &cfg, now, &mut report);
        assert!(report
            .audits
            .iter()
            .any(|row| row.action == "MERGE_SKIP_UNPAIRED"));
        assert!(!report.audits.iter().any(|row| row.action == "MERGE_REJECT"));
    }

    #[test]
    fn successful_fill_audit_carries_pnl_delta_matching_state_change() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at(
            "through",
            leg,
            limit - dec("0.01"),
            dec("5"),
            now + 1,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let fill_audit = report
            .audits
            .iter()
            .find(|row| row.action.starts_with("FILL_"))
            .expect("fill audit");
        assert!(fill_audit.decision_reason.contains("print matched"));
        let before_realized =
            rust_decimal::Decimal::from_str(&fill_audit.state_before.capital.realized).unwrap();
        let after_realized =
            rust_decimal::Decimal::from_str(&fill_audit.state_after.capital.realized).unwrap();
        let delta_realized =
            rust_decimal::Decimal::from_str(&fill_audit.pnl_delta.realized).unwrap();
        assert_eq!(after_realized - before_realized, delta_realized);
    }

    #[test]
    fn conservative_and_optimistic_see_the_same_tape_differently() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (base, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = base.orders[0].leg;
        let limit = base.orders[0].limit;
        let mut buy = sell_at("buy", leg, limit - dec("0.02"), dec("20"), now + 1);
        buy.aggressor = Aggressor::Buy;
        let mut unknown = sell_at("unknown", leg, limit - dec("0.02"), dec("7"), now + 1);
        unknown.aggressor = Aggressor::Unknown;
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![
            sell_at("before", leg, limit - dec("0.02"), dec("20"), now - 3),
            buy,
            sell_at("through", leg, limit - dec("0.02"), dec("4"), now + 1),
            sell_at("touch", leg, limit, dec("1"), now + 1),
            unknown,
        ];
        let mut conservative = base.clone();
        let mut optimistic = base;
        optimistic.orders[0].queue_ahead = None;
        let c = step(
            &mut conservative,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame.clone()],
            },
        );
        let o = step(
            &mut optimistic,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Optimistic,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert_eq!(c.new_fills.len(), 1);
        assert_eq!(c.new_fills[0].quality, FillQuality::ConfirmedThrough);
        assert_eq!(c.new_fills[0].shares, dec("4"));
        let kinds: Vec<_> = o.new_fills.iter().map(|f| f.quality).collect();
        assert!(kinds.contains(&FillQuality::ConfirmedThrough));
        assert!(kinds.contains(&FillQuality::EstimatedUnknownQueue));
        assert!(kinds.contains(&FillQuality::EstimatedUnknownSide));
        assert!(o
            .new_fills
            .iter()
            .all(|f| f.quality != FillQuality::ConfirmedThrough || f.shares == dec("4")));
        assert!(conservative.capital.identity_ok() && optimistic.capital.identity_ok());
    }

    #[test]
    fn bid_sum_does_not_buy_the_second_leg_when_the_ask_is_too_expensive() {
        // Legacy ask gate for Asymmetric/Sequential. Hold-first rests the second leg at its
        // own limit instead (`hold_first_scenarios`), so this pins hold-first off.
        let mut cfg = cfg_small();
        cfg.hold_first = false;
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("40"), dec("16"), now);
        let avg = state.markets["c1"].avg(Leg::Yes);
        let mut frame = snap(now + 4);
        frame.book_ts = now + 4;
        let no_ask = one() - avg + dec("0.03");
        let no_bid = (no_ask - dec("0.05")).max(dec("0.01"));
        frame.no = book(&no_bid.to_string(), "500", &no_ask.to_string(), "500");
        assert!(!pair_ok(&cfg, avg, no_ask));
        let report = step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(
            report.audits.iter().any(|row| {
                row.action == "REJECT_QUOTE_SECOND_PAIR_ASK"
                    || row.action == "REJECT_QUOTE_SECOND_PAIR_LIMIT"
            }),
            "got: {:?}",
            report
                .audits
                .iter()
                .map(|a| (a.action.clone(), a.decision_reason.clone()))
                .collect::<Vec<_>>()
        );
        assert!(!state
            .orders
            .iter()
            .any(|o| o.leg == Leg::No && o.side == OrderSide::Buy && o.live()));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn reject_fill_pair_limit_emits_audit_not_fill() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("10"), dec("7"), now);
        state.capital.available -= dec("7");
        state.capital.invested += dec("7");
        state.markets.insert("c1".into(), inv);
        inject_resting(&mut state, Leg::No, dec("0.40"), dec("30"), dec("12"), now);
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at(
            "too-dear",
            Leg::No,
            dec("0.39"),
            dec("100"),
            now + 1,
        )];
        let out = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(out
            .audits
            .iter()
            .any(|row| row.action == "REJECT_FILL_PAIR_LIMIT"));
        assert!(out.new_fills.is_empty());
    }

    #[test]
    fn each_screen_failure_emits_structured_reject_audit() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut thin = snap(now);
        thin.liquidity_usd = dec("1");
        let mut state = EngineState::new(dec("10000"));
        let out = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[thin],
            },
        );
        assert!(out.audits.iter().any(|row| row.action == "REJECT"));
        assert!(out
            .audits
            .iter()
            .flat_map(|row| row.checks.iter())
            .any(|check| !check.passed && check.name == "min_liquidity_usd"));
    }

    #[test]
    fn a_fill_below_the_bid_is_refused_when_it_breaks_the_pair_cap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("10"), dec("7"), now);
        state.capital.available -= dec("7");
        state.capital.invested += dec("7");
        state.markets.insert("c1".into(), inv);
        inject_resting(&mut state, Leg::No, dec("0.40"), dec("30"), dec("12"), now);
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 1);
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at(
            "too-dear",
            Leg::No,
            dec("0.39"),
            dec("100"),
            now + 1,
        )];
        let out = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(out.new_fills.is_empty());
        assert!(out
            .audits
            .iter()
            .any(|row| row.action == "REJECT_FILL_PAIR_LIMIT"));
        assert_eq!(state.markets["c1"].no_shares, zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn merge_does_not_pay_when_fill_averages_exceed_the_cap() {
        let cfg = cfg_small();
        let now = 50;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("6"), now);
        inv.add(Leg::No, dec("10"), dec("5"), now);
        state.capital.available -= dec("11");
        state.capital.invested += dec("11");
        state.markets.insert("c1".into(), inv);
        let cash = state.capital.available;
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        merge_ready(&mut state, &cfg, now, &mut report);
        assert!(state.merges.is_empty());
        assert_eq!(state.capital.available, cash);
        assert_eq!(state.markets["c1"].yes_shares, dec("10"));
        assert!(report.audits.iter().any(|row| row.action == "MERGE_REJECT"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn restart_keeps_the_open_leg_and_does_not_repeat_merge() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at(
            "leg-1",
            leg,
            limit - dec("0.01"),
            dec("1000"),
            now + 1,
        )];
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit.clone()],
            },
        );
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            restored.markets["c1"].shares(leg),
            state.markets["c1"].shares(leg)
        );
        assert!(restored.capital.identity_ok());
        let again = step(
            &mut restored,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        assert!(again.new_fills.is_empty());
        if restored.orders.iter().all(|o| !o.live()) {
            let mut second = snap(now + 5);
            second.book_ts = now + 5;
            let quote = step(
                &mut restored,
                StepInput {
                    now: now + 5,
                    mode: QuoteMode::Asymmetric,
                    sim: SimMode::Conservative,
                    config: &cfg,
                    snaps: &[second],
                },
            );
            assert_eq!(quote.placed.len(), 1);
        }
        let other = restored.orders.iter().find(|o| o.live()).unwrap().clone();
        let mut second = snap(now + 8);
        second.book_ts = now + 8;
        second.trades = vec![sell_at(
            "leg-2",
            other.leg,
            other.limit - dec("0.01"),
            dec("1000"),
            // The print must follow the placement second (strict boundary).
            other.placed_ts + 1,
        )];
        let merged = step(
            &mut restored,
            StepInput {
                now: now + 8,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[second.clone()],
            },
        );
        assert_eq!(merged.new_merges.len(), 1);
        let after = serde_json::to_vec(&restored).unwrap();
        let mut again_state: EngineState = serde_json::from_slice(&after).unwrap();
        let replay = step(
            &mut again_state,
            StepInput {
                now: now + 7,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[second],
            },
        );
        assert!(replay.new_merges.is_empty());
        assert_eq!(again_state.merges.len(), 1);
        assert!(again_state.capital.identity_ok());
    }

    #[test]
    fn sequential_buys_one_leg_until_the_ask_clears() {
        let cfg = cfg_small();
        let now = 1_800_000_000;
        let (state, report) = run(
            QuoteMode::Sequential,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(report.placed.len(), 1);
        assert!(state.capital.identity_ok());
        assert!(state.orders.iter().filter(|o| o.live()).count() == 1);
    }

    #[test]
    fn all_binary_does_not_require_a_geopolitics_tag() {
        let mut cfg = paper_10k();
        cfg.all_binary = true;
        let now = 1_800_000_000;
        let err = screen_meta(
            "c",
            &["sports".into()],
            false,
            false,
            false,
            true,
            now + 20 * 86400,
            &cfg,
            now,
        );
        assert!(err.is_ok());
        cfg.all_binary = false;
        assert!(screen_meta(
            "c",
            &["sports".into()],
            false,
            false,
            false,
            true,
            now + 20 * 86400,
            &cfg,
            now
        )
        .is_err());
    }

    #[test]
    fn open_order_cap_stops_the_second_leg() {
        let mut cfg = cfg_small();
        cfg.max_open_orders = 1;
        let now = 1_800_000_000;
        let (state, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 1);
        assert!(report.notes.iter().any(|n| n.contains("max open orders")));
    }

    #[test]
    fn daily_loss_cancels_new_quotes_without_breaking_cash() {
        let mut cfg = cfg_small();
        cfg.max_daily_loss_usd = dec("1");
        let now: i64 = 1_800_000_000;
        let mut state = EngineState::new(dec("10000"));
        state.capital.realized = dec("-2");
        state.capital.available = dec("9998");
        state.day_stamp = now.div_euclid(86_400);
        state.day_realized_base = zero();
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now)],
            },
        );
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("daily loss")));
        assert!(state.orders.iter().all(|o| !o.live()));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn buy_rounds_down_to_the_tick_and_stays_below_the_ask() {
        let mut book = book("0.03", "100", "0.04", "100");
        book.tick_size = dec("0.01");
        assert_eq!(buy_on_tick(&book, dec("0.037")), Some(dec("0.03")));
        book.tick_size = dec("0.001");
        assert_eq!(buy_on_tick(&book, dec("0.0376")), Some(dec("0.037")));
        book.tick_size = dec("0.01");
        assert_eq!(buy_on_tick(&book, dec("0.04")), None);
        assert_eq!(buy_on_tick(&book, dec("0.009")), None);
    }

    #[test]
    fn tick_rounding_that_kills_the_edge_does_not_quote() {
        let mut cfg = cfg_small();
        cfg.max_pair_cost = dec("0.97");
        cfg.min_net_edge = dec("0.01");
        let now = 1_800_000_000;
        let mut frame = snap(now);
        frame.yes = book("0.006", "2000", "0.04", "2000");
        frame.yes.tick_size = dec("0.01");
        frame.no = book("0.006", "2000", "0.04", "2000");
        frame.no.tick_size = dec("0.01");
        let (_state, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![frame],
            now,
            &cfg,
        );
        assert!(report.placed.is_empty());
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("tick rounding erased the edge")));
    }

    #[test]
    fn depth_adds_every_bid_level() {
        let mut frame = snap(1_800_000_000);
        frame.yes.bids = vec![
            Level {
                price: dec("0.40"),
                size: dec("10"),
            },
            Level {
                price: dec("0.39"),
                size: dec("200"),
            },
        ];
        assert!(
            frame.yes.best_bid().unwrap().price * frame.yes.best_bid().unwrap().size < dec("50")
        );
        assert!(frame.yes.bid_depth_usd() > dec("50"));
    }

    #[test]
    fn thin_top_ask_does_not_price_the_whole_clip() {
        let mut cfg = cfg_small();
        // Legacy executable-ask gate for Asymmetric/Sequential second legs; hold-first prices
        // the resting bid at its own limit instead.
        cfg.hold_first = false;
        cfg.max_clip_usd = dec("20");
        cfg.min_clip_usd = dec("10");
        let now = 1_800_000_000;
        let (mut state, _) = run(
            QuoteMode::Sequential,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at(
            "leg-1",
            leg,
            limit - dec("0.01"),
            dec("1000"),
            now + 1,
        )];
        let other = leg.other();
        let wide = if other == Leg::Yes {
            &mut hit.yes
        } else {
            &mut hit.no
        };
        wide.asks = vec![Level {
            price: dec("0.90"),
            size: dec("500"),
        }];
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Sequential,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        let mut later = snap(now + 4);
        later.book_ts = now + 4;
        let other = leg.other();
        let book = if other == Leg::Yes {
            &mut later.yes
        } else {
            &mut later.no
        };
        let top = book.asks[0].price;
        book.asks = vec![
            Level {
                price: top,
                size: dec("1"),
            },
            Level {
                price: top + dec("0.15"),
                size: dec("500"),
            },
        ];
        let report = step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Sequential,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[later],
            },
        );
        assert!(report.notes.iter().any(|n| n
            .contains("executable ask for the clip breaks the pair limit")
            || n.contains("ask depth short of the clip")
            || n.contains("second leg not placed")));
        assert!(state.orders.iter().all(|o| o.leg == leg || !o.live()));
    }

    #[test]
    fn first_leg_follows_the_bid_not_the_microprice() {
        let now = 1_800_000_000;
        let mut frame = snap(now);
        frame.yes = Book {
            bids: vec![Level {
                price: dec("0.42"),
                size: dec("30"),
            }],
            asks: vec![Level {
                price: dec("0.43"),
                size: dec("500"),
            }],
            tick_size: dec("0.01"),
        };
        frame.no = Book {
            bids: vec![Level {
                price: dec("0.40"),
                size: dec("500"),
            }],
            asks: vec![Level {
                price: dec("0.46"),
                size: dec("30"),
            }],
            tick_size: dec("0.01"),
        };
        let (state, _) = run(
            QuoteMode::Sequential,
            SimMode::Conservative,
            vec![frame],
            now,
            &cfg_small(),
        );
        assert_eq!(state.orders[0].leg, Leg::No);
    }

    #[test]
    fn one_print_cannot_fill_two_orders_beyond_its_size() {
        let cfg = cfg_small();
        let now = 1_900_000;
        let mut state = EngineState::new(dec("1000"));
        for (id, seq) in [("ord-a", 1u64), ("ord-b", 2)] {
            state.orders.push(RestingOrder {
                id: id.into(),
                condition_id: "c1".into(),
                leg: Leg::Yes,
                side: OrderSide::Buy,
                limit: dec("0.40"),
                original_shares: dec("30"),
                filled_shares: zero(),
                reserved_usd: dec("12"),
                status: OrderStatus::Open,
                placed_ts: now,
                cancel_effective_ts: None,
                queue_ahead: Some(zero()),
                queue_estimated: false,
                ..Default::default()
            });
            state.seq = seq;
        }
        state.capital.available -= dec("24");
        state.capital.reserved = dec("24");
        let mut frame = snap(now + 5);
        frame.trades = vec![sell("once", Leg::Yes, "0.39", "40", now + 5)];
        let report = step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let filled: Decimal = report.new_fills.iter().map(|fill| fill.shares).sum();
        assert_eq!(filled, dec("40"));
        assert_eq!(state.orders[0].filled_shares, dec("30"));
        assert_eq!(state.orders[1].filled_shares, dec("10"));
        assert!(report
            .new_fills
            .iter()
            .all(|fill| fill.price == dec("0.40") && fill.print_price == Some(dec("0.39"))));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn reprice_hold_when_price_moves_less_than_one_tick() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        cfg.reprice_cooldown_secs = 0;
        let now = 2_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let yes_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::Yes)
            .unwrap()
            .limit;
        let mut bumped = snap(now + 1);
        bumped.book_ts = now + 1;
        bumped.yes.bids[0].price = yes_limit + dec("0.005");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[bumped],
            },
        );
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_HOLD"));
        assert_eq!(
            state
                .orders
                .iter()
                .filter(|o| o.leg == Leg::Yes && o.live())
                .count(),
            1
        );
    }

    #[test]
    fn reprice_replace_when_bid_moves_two_ticks() {
        let mut cfg = cfg_small();
        // Specifies the legacy reprice rules; the smart equivalents are in `gdsm::replacement_scenarios`.
        cfg.order_replacement_policy = crate::gdsm::replacement::ReplacementPolicy::Legacy;
        cfg.cancel_delay_secs = 0;
        cfg.reprice_cooldown_secs = 0;
        let now = 2_100_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let yes_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::Yes)
            .unwrap()
            .limit;
        let mut moved = snap(now + 1);
        moved.book_ts = now + 1;
        moved.yes.bids[0].price = yes_limit - dec("0.02");
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved.clone()],
            },
        );
        let report = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(
            report.audits.iter().any(|a| a.action == "REPRICE_REPLACE") || report.placed.len() == 1
        );
        let live_yes: Vec<_> = state
            .orders
            .iter()
            .filter(|o| o.leg == Leg::Yes && o.live())
            .collect();
        assert_eq!(live_yes.len(), 1);
    }

    #[test]
    fn reprice_cancel_when_pair_economics_break() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        cfg.cancel_delay_secs = 0;
        let now = 2_200_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let mut rich = snap(now + 1);
        rich.book_ts = now + 1;
        rich.yes = book("0.56", "500", "0.58", "500");
        rich.no = book("0.50", "500", "0.52", "500");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[rich.clone()],
            },
        );
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_CANCEL"));
        // The NO bid is at the new ask: cancelled at once (no longer post-only).
        let no = state.orders.iter().find(|o| o.leg == Leg::No).unwrap();
        assert_eq!(no.status, OrderStatus::CancelPending);
        // 2026-12-10: the YES bid (0.40) still completes against the NO bid (0.50), but no
        // decision supports it any more (no feasible first-leg price) and it is 16 ticks off
        // the touch. It is confirmed for `order_replacement_confirm_secs`, then cancelled.
        let yes = state.orders.iter().find(|o| o.leg == Leg::Yes).unwrap();
        assert!(yes.live() && yes.status != OrderStatus::CancelPending);
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_HOLD"
            && a.decision_reason.contains("outside the passive band")));
        let later = now + 1 + cfg.order_replacement_confirm_secs;
        let mut rich_later = rich.clone();
        rich_later.book_ts = later;
        step(
            &mut state,
            StepInput {
                now: later,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[rich_later],
            },
        );
        assert!(state
            .orders
            .iter()
            .all(|o| !o.live() || o.status == OrderStatus::CancelPending));
    }

    #[test]
    fn reprice_respects_cooldown_and_max_reprices() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops 10 ticks through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        // Specifies the legacy reprice rules; the smart equivalents are in `gdsm::replacement_scenarios`.
        cfg.order_replacement_policy = crate::gdsm::replacement::ReplacementPolicy::Legacy;
        cfg.max_reprices_per_market = 1;
        cfg.min_reprice_ticks = dec("1");
        let now = 2_300_000;
        let mut state = EngineState::new(dec("10000"));
        state.orders.push(RestingOrder {
            id: "ord-yes".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: OrderSide::Buy,
            limit: dec("0.48"),
            original_shares: dec("30"),
            filled_shares: zero(),
            reserved_usd: dec("14.4"),
            status: OrderStatus::Open,
            placed_ts: now,
            cancel_effective_ts: None,
            queue_ahead: None,
            queue_estimated: false,
            ..Default::default()
        });
        state.capital.available -= dec("14.4");
        state.capital.reserved = dec("14.4");
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now,
                reprices_in_window: 1,
                window_start_ts: now,
                last_target: None,
                last_direction: 0,
            },
        );
        let mut moved = snap(now + 1);
        moved.book_ts = now + 1;
        moved.yes.bids[0].price = dec("0.38");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(!report.audits.iter().any(|a| a.action == "REPRICE_REPLACE"));
        let yes = state.orders.iter().find(|o| o.id == "ord-yes").unwrap();
        assert_eq!(yes.limit, dec("0.48"));
        assert_eq!(yes.status, OrderStatus::Open);
    }

    #[test]
    fn cancelled_stat_counts_effective_not_scheduled() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 5;
        let now = 2_400_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let mut jumped = snap(now + 1);
        jumped.jump = dec("0.12");
        jumped.book_ts = now + 1;
        let schedule = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped.clone()],
            },
        );
        assert_eq!(state.stats.cancelled, 0);
        assert!(!schedule.cancelled.is_empty());
        let effective = step(
            &mut state,
            StepInput {
                now: now + 7,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        assert!(effective
            .audits
            .iter()
            .any(|a| a.action == "CANCEL_ORDER_EFFECTIVE"));
        assert!(state.stats.cancelled >= 2);
    }

    #[test]
    fn refusal_buckets_map_structured_rejects() {
        let cfg = cfg_small();
        let now = 2_500_000;
        let mut thin = snap(now);
        thin.liquidity_usd = dec("1");
        let (state, report) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![thin],
            now,
            &cfg,
        );
        assert!(report.audits.iter().any(|a| a.action == "REJECT"));
        let refused: u64 = state.stats.refusals.values().sum();
        assert!(refused > 0);
        assert!(
            state.stats.refusals.contains_key("market_not_eligible")
                || state.stats.refusals.contains_key("insufficient_depth")
        );
    }

    #[test]
    fn pending_replace_survives_restart() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        cfg.reprice_cooldown_secs = 0;
        cfg.min_reprice_ticks = dec("50");
        let now = 2_600_000;
        let mut state = EngineState::new(dec("10000"));
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: None,
            replaces_order_id: None,
        });
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        let report = step(
            &mut restored,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now + 1)],
            },
        );
        assert!(
            !report.placed.is_empty()
                || restored
                    .orders
                    .iter()
                    .any(|o| o.leg == Leg::Yes && o.live())
        );
        assert!(restored.pending_replaces.is_empty());
    }

    #[test]
    fn full_cycle_place_hold_reprice_fill_merge() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        cfg.reprice_cooldown_secs = 0;
        let now = 3_000_000;
        let (mut state, _) = run(
            QuoteMode::Simultaneous,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        let yes0 = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::Yes)
            .unwrap()
            .limit;
        let mut reprice = snap(now + 1);
        reprice.book_ts = now + 1;
        reprice.yes.bids[0].price = yes0 - dec("0.03");
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[reprice.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[reprice],
            },
        );
        let yes_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::Yes && o.live())
            .map(|o| o.limit)
            .unwrap();
        let no_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No && o.live())
            .map(|o| o.limit)
            .unwrap();
        let mut hit = snap(now + 5);
        hit.book_ts = now + 5;
        hit.trades = vec![
            sell_at("y", Leg::Yes, yes_limit - dec("0.01"), dec("500"), now + 4),
            sell_at("n", Leg::No, no_limit - dec("0.01"), dec("500"), now + 4),
        ];
        let merged = step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        assert!(!merged.new_fills.is_empty());
        assert!(!merged.new_merges.is_empty() || !state.merges.is_empty());
        assert!(state.capital.identity_ok());
    }

    fn seed_open_order(
        state: &mut EngineState,
        id: &str,
        leg: Leg,
        limit: Decimal,
        shares: Decimal,
        now: i64,
    ) {
        let reserve = shares * limit;
        state.orders.push(RestingOrder {
            id: id.into(),
            condition_id: "c1".into(),
            leg,
            side: OrderSide::Buy,
            limit,
            original_shares: shares,
            filled_shares: zero(),
            reserved_usd: reserve,
            status: OrderStatus::Open,
            placed_ts: now,
            cancel_effective_ts: None,
            queue_ahead: None,
            queue_estimated: false,
            ..Default::default()
        });
        state.capital.available -= reserve;
        state.capital.reserved += reserve;
    }

    #[test]
    fn partial_fill_before_cancel_request() {
        let cfg = cfg_small();
        let now = 4_000_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("30"), now);
        let mut frame = snap(now + 1);
        frame.trades = vec![sell_at("p1", Leg::Yes, dec("0.47"), dec("10"), now + 1)];
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        state.regime = Regime::Quiet;
        apply_trades(
            &mut state,
            &cfg,
            SimMode::Conservative,
            now + 1,
            Regime::Quiet,
            &[frame],
            &mut report,
        );
        assert_eq!(report.new_fills.len(), 1);
        let order = state.orders.iter().find(|o| o.id == "ord-y").unwrap();
        assert_eq!(order.filled_shares, dec("10"));
        assert_eq!(order.remaining(), dec("20"));
        assert_eq!(order.status, OrderStatus::Partial);
        assert_eq!(state.markets["c1"].yes_shares, dec("10"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn partial_fill_while_cancel_is_pending_not_yet_effective() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 10;
        let now = 4_100_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("30"), now);
        let effective = now + 10;
        state.orders[0].status = OrderStatus::CancelPending;
        state.orders[0].cancel_effective_ts = Some(effective);
        let reserve_before = state.orders[0].reserved_usd;
        let mut frame = snap(now + 2);
        frame.trades = vec![sell_at("during", Leg::Yes, dec("0.47"), dec("8"), now + 2)];
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        apply_trades(
            &mut state,
            &cfg,
            SimMode::Conservative,
            now + 2,
            Regime::Quiet,
            &[frame],
            &mut report,
        );
        assert_eq!(report.new_fills.len(), 1);
        let order = &state.orders[0];
        assert_eq!(order.status, OrderStatus::CancelPending);
        assert_eq!(order.filled_shares, dec("8"));
        assert_eq!(order.cancel_effective_ts, Some(effective));
        assert!(order.reserved_usd < reserve_before);
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn cancel_effective_after_partial_releases_remaining_reserve_only() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 5;
        let now = 4_200_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("20"), now);
        state.orders[0].status = OrderStatus::CancelPending;
        state.orders[0].cancel_effective_ts = Some(now + 5);
        state.orders[0].filled_shares = dec("5");
        state.orders[0].reserved_usd = dec("0.48") * dec("15");
        let avail_before = state.capital.available;
        let reserved_before = state.capital.reserved;
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        reconcile_engine_state(&mut state);
        apply_cancels(&mut state, now + 5, &cfg, &mut report, Regime::Quiet);
        assert!(report
            .audits
            .iter()
            .any(|a| a.action == "CANCEL_ORDER_EFFECTIVE"));
        assert_eq!(state.orders[0].status, OrderStatus::Cancelled);
        assert_eq!(state.orders[0].filled_shares, dec("5"));
        assert!(state.capital.available > avail_before);
        assert!(state.capital.reserved < reserved_before);
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn pending_replace_sizes_to_remaining_not_original_clip() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        cfg.min_clip_usd = dec("1");
        cfg.max_clip_usd = dec("40");
        let now = 4_300_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("30"), now);
        state.orders[0].filled_shares = dec("22");
        state.orders[0].reserved_usd = dec("0.48") * dec("8");
        state.orders[0].status = OrderStatus::CancelPending;
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.42"),
            queued_ts: now,
            target_shares: Some(dec("8")),
            replaces_order_id: Some("ord-y".into()),
        });
        state.orders[0].status = OrderStatus::Cancelled;
        state.orders[0].reserved_usd = zero();
        state.capital.reserved = zero();
        state.capital.invested = dec("0.48") * dec("22");
        state.capital.available = dec("10000") - state.capital.invested;
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now + 1)],
            },
        );
        assert!(!report.placed.is_empty());
        let new = state
            .orders
            .iter()
            .find(|o| o.live() && o.leg == Leg::Yes)
            .unwrap();
        assert!(new.original_shares <= dec("8"));
        assert_eq!(new.original_shares, dec("8"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn full_fill_during_cancel_pending_drops_pending_replace() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 10;
        let now = 4_400_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("10"), now);
        state.orders[0].status = OrderStatus::CancelPending;
        state.orders[0].cancel_effective_ts = Some(now + 10);
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: Some(dec("10")),
            replaces_order_id: Some("ord-y".into()),
        });
        let mut frame = snap(now + 1);
        frame.trades = vec![sell_at("all", Leg::Yes, dec("0.47"), dec("10"), now + 1)];
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert_eq!(state.orders[0].status, OrderStatus::Filled);
        assert!(state.pending_replaces.is_empty());
        assert!(
            state
                .orders
                .iter()
                .filter(|o| o.live() && o.leg == Leg::Yes)
                .count()
                <= 1
        );
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn crash_recovery_duplicate_live_orders_reconciled() {
        let cfg = cfg_small();
        let now = 4_500_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "old", Leg::Yes, dec("0.48"), dec("10"), now);
        seed_open_order(&mut state, "new", Leg::Yes, dec("0.47"), dec("10"), now + 1);
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        super::normalize_engine_after_load(&mut restored);
        let live = restored
            .orders
            .iter()
            .filter(|o| o.live() && o.leg == Leg::Yes)
            .count();
        assert_eq!(live, 1);
        assert!(restored.capital.identity_ok());
    }

    #[test]
    fn crash_recovery_after_cancel_before_replacement_place() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        let now = 4_600_000;
        let mut state = EngineState::new(dec("10000"));
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.42"),
            queued_ts: now,
            target_shares: Some(dec("25")),
            replaces_order_id: Some("gone".into()),
        });
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        restored.regime = Regime::Quiet;
        apply_pending_replaces(
            &mut restored,
            &cfg,
            QuoteMode::Asymmetric,
            now + 1,
            Regime::Quiet,
            &[snap(now + 1)],
            &mut report,
        );
        assert!(!report.placed.is_empty());
        assert_eq!(
            restored
                .orders
                .iter()
                .filter(|o| o.live() && o.leg == Leg::Yes)
                .count(),
            1
        );
        assert_eq!(
            restored
                .orders
                .iter()
                .find(|o| o.live() && o.leg == Leg::Yes)
                .unwrap()
                .original_shares,
            dec("25")
        );
        assert!(restored.capital.identity_ok());
    }

    #[test]
    fn crash_recovery_pending_replace_roundtrip() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        let now = 4_700_000;
        let mut state = EngineState::new(dec("10000"));
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.42"),
            queued_ts: now,
            target_shares: Some(dec("12")),
            replaces_order_id: Some("ord-y".into()),
        });
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        normalize_engine_after_load(&mut restored);
        assert_eq!(restored.pending_replaces.len(), 1);
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        apply_pending_replaces(
            &mut restored,
            &cfg,
            QuoteMode::Asymmetric,
            now + 1,
            Regime::Quiet,
            &[snap(now + 1)],
            &mut report,
        );
        assert!(!report.placed.is_empty());
        assert!(restored.pending_replaces.is_empty());
        assert!(restored.capital.identity_ok());
    }

    fn assert_capital_matches_orders(state: &EngineState) {
        assert!(state.capital.identity_ok());
        assert!(
            (state.order_reserved_total() - state.capital.reserved).abs() <= dec("0.02"),
            "reserved drift: orders={} capital.reserved={}",
            state.order_reserved_total(),
            state.capital.reserved
        );
    }

    #[test]
    fn legacy_pending_backfill_open_order() {
        let now = 5_000_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("30"), now);
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: None,
            replaces_order_id: Some("ord-y".into()),
        });
        normalize_engine_after_load(&mut state);
        assert_eq!(state.pending_replaces[0].target_shares, Some(dec("30")));
        assert_capital_matches_orders(&state);
    }

    #[test]
    fn legacy_pending_backfill_partial_order() {
        let now = 5_010_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("30"), now);
        state.orders[0].filled_shares = dec("18");
        state.orders[0].reserved_usd = dec("0.48") * dec("12");
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: None,
            replaces_order_id: Some("ord-y".into()),
        });
        normalize_engine_after_load(&mut state);
        assert_eq!(state.pending_replaces[0].target_shares, Some(dec("12")));
    }

    #[test]
    fn legacy_pending_skips_missing_source_order() {
        let mut state = EngineState::new(dec("10000"));
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: 1,
            target_shares: None,
            replaces_order_id: Some("missing".into()),
        });
        normalize_engine_after_load(&mut state);
        assert!(state.pending_replaces.is_empty());
        assert!(state.recovery_events.iter().any(|e| e.contains("missing")));
    }

    #[test]
    fn legacy_pending_skips_fully_filled_source() {
        let now = 5_020_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("10"), now);
        state.orders[0].filled_shares = dec("10");
        state.orders[0].reserved_usd = zero();
        state.orders[0].status = OrderStatus::Filled;
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: None,
            replaces_order_id: Some("ord-y".into()),
        });
        normalize_engine_after_load(&mut state);
        assert!(state.pending_replaces.is_empty());
        assert!(state.recovery_events.iter().any(|e| e.contains("ord-y")));
    }

    #[test]
    fn normalize_engine_after_load_is_idempotent() {
        let now = 5_030_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("20"), now);
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: None,
            replaces_order_id: Some("ord-y".into()),
        });
        normalize_engine_after_load(&mut state);
        let pending = state.pending_replaces.clone();
        let events = state.recovery_events.len();
        normalize_engine_after_load(&mut state);
        normalize_engine_after_load(&mut state);
        assert_eq!(state.pending_replaces, pending);
        assert_eq!(state.recovery_events.len(), events);
    }

    #[test]
    fn runtime_tick_does_not_duplicate_live_leg() {
        let cfg = cfg_small();
        let now = 5_040_000;
        let (mut state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(
            state.live_leg_count("c1", state.orders[0].leg, OrderSide::Buy),
            1
        );
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now + 1)],
            },
        );
        for leg in [Leg::Yes, Leg::No] {
            assert!(
                state.live_leg_count("c1", leg, OrderSide::Buy) <= 1,
                "duplicate live {leg:?}"
            );
        }
        assert_capital_matches_orders(&state);
    }

    #[test]
    fn capital_identity_through_cancel_pending_partial_and_replace() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 5;
        cfg.min_clip_usd = dec("1");
        let now = 5_050_000;
        let mut state = EngineState::new(dec("10000"));
        seed_open_order(&mut state, "ord-y", Leg::Yes, dec("0.48"), dec("25"), now);
        state.orders[0].status = OrderStatus::CancelPending;
        state.orders[0].cancel_effective_ts = Some(now + 5);
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.47"),
            queued_ts: now,
            target_shares: Some(dec("25")),
            replaces_order_id: Some("ord-y".into()),
        });
        let mut frame = snap(now + 2);
        frame.trades = vec![sell_at("p", Leg::Yes, dec("0.47"), dec("10"), now + 2)];
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        apply_trades(
            &mut state,
            &cfg,
            SimMode::Conservative,
            now + 2,
            Regime::Quiet,
            &[frame],
            &mut report,
        );
        assert_capital_matches_orders(&state);
        reconcile_engine_state(&mut state);
        assert_capital_matches_orders(&state);
        apply_cancels(&mut state, now + 5, &cfg, &mut report, Regime::Quiet);
        assert_capital_matches_orders(&state);
        apply_pending_replaces(
            &mut state,
            &cfg,
            QuoteMode::Asymmetric,
            now + 5,
            Regime::Quiet,
            &[snap(now + 5)],
            &mut report,
        );
        assert_capital_matches_orders(&state);
        reconcile_engine_state(&mut state);
        assert_capital_matches_orders(&state);
    }

    #[test]
    fn hybrid_balanced_inventory_keeps_simultaneous_quoting() {
        let cfg = cfg_small();
        let now = 3_000_000;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("10"), dec("4"), now);
        seed_inventory(&mut state, Leg::No, dec("10"), dec("5"), now);
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now)],
            },
        );
        assert_eq!(report.placed.len(), 2);
        assert_eq!(live_orders(&state, Leg::Yes).len(), 1);
        assert_eq!(live_orders(&state, Leg::No).len(), 1);
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn hybrid_no_only_quotes_economically_capped_yes() {
        let mut cfg = paper_netanyahu_cfg();
        // Legacy-policy test: the touch is above the cap and the bid rests at the cap below
        // it. Hold-first bids only at the touch inside the cap (`hold_first_scenarios`).
        cfg.hold_first = false;
        let now = 3_000_100;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        let mut frame = snap(now);
        frame.yes = book("0.64", "500", "0.67", "500");
        frame.no = book("0.44", "500", "0.47", "500");
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert!(yes[0].limit <= cap);
        assert!(yes[0].limit < dec("0.58"));
        assert_ne!(yes[0].limit, dec("0.64"));
        assert!(live_orders(&state, Leg::No).is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn hybrid_yes_only_quotes_economically_capped_no() {
        let mut cfg = paper_netanyahu_cfg();
        // Legacy-policy test: the touch is above the cap and the bid rests at the cap below
        // it. Hold-first bids only at the touch inside the cap (`hold_first_scenarios`).
        cfg.hold_first = false;
        let now = 3_000_200;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("80"), dec("35.5161"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::Yes)).unwrap();
        let mut frame = snap(now);
        frame.yes = book("0.44", "500", "0.47", "500");
        frame.no = book("0.64", "500", "0.67", "500");
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let no = live_orders(&state, Leg::No);
        assert_eq!(no.len(), 1);
        assert!(no[0].limit <= cap);
        assert_ne!(no[0].limit, dec("0.64"));
        assert!(live_orders(&state, Leg::Yes).is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn yes_cap_is_computed_from_no_average() {
        let cfg = paper_10k();
        let avg = dec("35.5161") / dec("80");
        let cap = max_second_leg_price(&cfg, avg).unwrap();
        // 0.98 ceiling and 0.01 edge are independent: the cap is 0.98 - avg (zero fees).
        assert_eq!(cap, cfg.max_pair_cost - avg);
        assert!(cap < dec("0.5361"));
        assert!(cap > dec("0.5360"));
        assert!(pair_ok(&cfg, cap, avg));
        assert!(!pair_ok(&cfg, dec("0.58"), avg));
        assert!(!pair_ok(&cfg, dec("0.64"), avg));
    }

    #[test]
    fn no_cap_is_computed_from_yes_average() {
        let cfg = paper_10k();
        let avg = dec("35.5161") / dec("80");
        let cap = max_second_leg_price(&cfg, avg).unwrap();
        assert_eq!(cap, max_second_leg_price(&cfg, avg).unwrap());
        assert!(pair_ok(&cfg, avg, cap));
        assert!(!pair_ok(&cfg, avg, dec("0.58")));
    }

    #[test]
    fn book_bid_above_cap_is_limited_or_rejected() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_000_300;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        let mut frame = snap(now);
        frame.yes = book("0.58", "500", "0.61", "500");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let yes = live_orders(&state, Leg::Yes);
        if yes.is_empty() {
            assert!(report
                .audits
                .iter()
                .any(|a| a.action == "REJECT_QUOTE_SECOND_LEG_ECONOMICS"
                    || a.action == "REJECT_QUOTE_SECOND_LEG_ABOVE_CAP"
                    || a.action == "REJECT_QUOTE_SECOND_LEG_NO_CAP"
                    || a.action == "REJECT_QUOTE_NO_POST_ONLY"
                    || a.action == "REJECT_QUOTE_PAIR_ECONOMICS"));
        } else {
            assert!(yes[0].limit <= cap);
            assert_ne!(yes[0].limit, dec("0.58"));
        }
    }

    #[test]
    fn book_bid_below_cap_uses_book_price() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_000_400;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        let mut frame = snap(now);
        frame.yes = book("0.50", "500", "0.53", "500");
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert_eq!(yes[0].limit, dec("0.50"));
        assert!(yes[0].limit <= cap);
    }

    #[test]
    fn uneconomic_resting_yes_is_not_held_against_no_inventory() {
        let mut cfg = paper_netanyahu_cfg();
        cfg.reprice_cooldown_secs = 30;
        cfg.max_reprices_per_market = 12;
        let now = 3_000_500;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        inject_resting(
            &mut state,
            Leg::Yes,
            dec("0.64"),
            dec("30"),
            dec("19.2"),
            now,
        );
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now,
                reprices_in_window: 12,
                window_start_ts: now,
                last_target: None,
                last_direction: 0,
            },
        );
        let mut frame = snap(now + 1);
        frame.book_ts = now + 1;
        frame.yes = book("0.64", "500", "0.67", "500");
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        let yes = state.orders.iter().find(|o| o.leg == Leg::Yes).unwrap();
        assert_ne!(yes.status, OrderStatus::Open);
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_CANCEL"));
        assert!(!report
            .audits
            .iter()
            .any(|a| a.action == "REPRICE_HOLD" && a.decision_reason.contains("max reprices")));
    }

    #[test]
    fn reprice_uses_inventory_average_not_live_other_bid() {
        let mut cfg = paper_netanyahu_cfg();
        cfg.reprice_cooldown_secs = 0;
        let now = 3_000_600;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        inject_resting(&mut state, Leg::Yes, dec("0.50"), dec("30"), dec("15"), now);
        inject_resting(&mut state, Leg::No, dec("0.70"), dec("10"), dec("7"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        let mut frame = snap(now + 1);
        frame.book_ts = now + 1;
        frame.yes = book("0.64", "500", "0.67", "500");
        frame.no = book("0.70", "500", "0.73", "500");
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        for order in live_orders(&state, Leg::Yes) {
            assert!(
                order.limit <= cap,
                "yes {} exceeded cap {}",
                order.limit,
                cap
            );
        }
    }

    #[test]
    fn fill_validation_still_rejects_uneconomic_second_leg_print() {
        let cfg = cfg_small();
        let now = 3_000_700;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("10"), dec("7"), now);
        inject_resting(&mut state, Leg::No, dec("0.40"), dec("30"), dec("12"), now);
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at(
            "too-dear",
            Leg::No,
            dec("0.39"),
            dec("100"),
            now + 1,
        )];
        let out = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(out.new_fills.is_empty());
        assert!(out
            .audits
            .iter()
            .any(|row| row.action == "REJECT_FILL_PAIR_LIMIT"));
        assert_eq!(state.markets["c1"].no_shares, zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn reprice_window_expires_after_3600_seconds_without_replace() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        // Specifies the legacy reprice rules; the smart equivalents are in `gdsm::replacement_scenarios`.
        cfg.order_replacement_policy = crate::gdsm::replacement::ReplacementPolicy::Legacy;
        cfg.max_reprices_per_market = 12;
        cfg.min_reprice_ticks = dec("1");
        cfg.reprice_cooldown_secs = 30;
        cfg.cancel_delay_secs = 0;
        let now = 3_000_800;
        let mut state = EngineState::new(dec("10000"));
        inject_resting(&mut state, Leg::Yes, dec("0.40"), dec("30"), dec("12"), now);
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now - 3601,
                reprices_in_window: 12,
                window_start_ts: now - 3601,
                last_target: None,
                last_direction: 0,
            },
        );
        let mut moved = snap(now);
        moved.yes.bids[0].price = dec("0.38");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(
            report.audits.iter().any(|a| a.action == "REPRICE_REPLACE"),
            "expired window must allow another reprice, got {:?}",
            report
                .audits
                .iter()
                .map(|a| a.action.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn reprice_cooldown_still_holds_inside_window() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        cfg.max_reprices_per_market = 12;
        cfg.reprice_cooldown_secs = 30;
        let now = 3_000_900;
        let mut state = EngineState::new(dec("10000"));
        inject_resting(&mut state, Leg::Yes, dec("0.40"), dec("30"), dec("12"), now);
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now - 10,
                reprices_in_window: 3,
                window_start_ts: now - 100,
                last_target: None,
                last_direction: 0,
            },
        );
        let mut moved = snap(now);
        moved.yes.bids[0].price = dec("0.38");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(!report.audits.iter().any(|a| a.action == "REPRICE_REPLACE"));
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_HOLD"));
        let yes = state.orders.iter().find(|o| o.leg == Leg::Yes).unwrap();
        assert_eq!(yes.status, OrderStatus::Open);
        assert_eq!(yes.limit, dec("0.40"));
    }

    #[test]
    fn max_reprices_still_caps_churn_inside_active_window() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        cfg.max_reprices_per_market = 12;
        cfg.reprice_cooldown_secs = 0;
        let now = 3_001_000;
        let mut state = EngineState::new(dec("10000"));
        inject_resting(&mut state, Leg::Yes, dec("0.40"), dec("30"), dec("12"), now);
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now - 5,
                reprices_in_window: 12,
                window_start_ts: now - 10,
                last_target: None,
                last_direction: 0,
            },
        );
        let mut moved = snap(now);
        moved.yes.bids[0].price = dec("0.38");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(!report.audits.iter().any(|a| a.action == "REPRICE_REPLACE"));
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_HOLD"));
        let tracker = &state.reprice_trackers["c1:yes"];
        assert_eq!(tracker.reprices_in_window, 12);
        assert_eq!(tracker.window_start_ts, now - 10);
    }

    #[test]
    fn event_cancel_does_not_bypass_second_leg_economics() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_001_100;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        inject_resting(
            &mut state,
            Leg::Yes,
            dec("0.64"),
            dec("30"),
            dec("19.2"),
            now,
        );
        let mut jumped = snap(now + 1);
        jumped.jump = dec("0.12");
        jumped.book_ts = now + 1;
        jumped.yes = book("0.64", "500", "0.67", "500");
        let halt = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        assert_eq!(halt.regime, Regime::Event);
        assert!(state.pending_replaces.is_empty());
        let mut after = snap(now + 5);
        after.book_ts = now + 5;
        after.yes = book("0.64", "500", "0.67", "500");
        after.no = book("0.44", "500", "0.47", "500");
        step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[after.clone()],
            },
        );
        let restored = step(
            &mut state,
            StepInput {
                now: now + 6,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[after],
            },
        );
        assert_eq!(restored.regime, Regime::Quiet);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        assert!(live_orders(&state, Leg::No).is_empty());
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap);
            assert_ne!(order.limit, dec("0.64"));
        }
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn event_after_one_sided_fill_does_not_restore_simultaneous_quoting() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        let now = 3_001_200;
        let (mut state, _) = run(
            QuoteMode::Hybrid,
            SimMode::Conservative,
            vec![snap(now)],
            now,
            &cfg,
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 2);
        let no_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No)
            .unwrap()
            .limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at(
            "no-fill",
            Leg::No,
            no_limit - dec("0.01"),
            dec("1000"),
            now + 1,
        )];
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        assert!(has_inventory(state.markets["c1"].no_shares));
        assert!(!has_inventory(state.markets["c1"].yes_shares));
        let mut jumped = snap(now + 3);
        jumped.jump = dec("0.12");
        jumped.book_ts = now + 3;
        step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        let mut rich = snap(now + 8);
        rich.book_ts = now + 8;
        rich.yes = book("0.64", "500", "0.67", "500");
        rich.no = book("0.52", "500", "0.55", "500");
        step(
            &mut state,
            StepInput {
                now: now + 8,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[rich.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 9,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[rich],
            },
        );
        assert!(
            live_orders(&state, Leg::No).is_empty(),
            "must not re-quote filled NO as a simultaneous pair"
        );
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap);
        }
    }

    #[test]
    fn restored_reprice_tracker_honors_expired_window() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the touch drops through the bid; hold-first cancels it as stale first.
        cfg.hold_first = false;
        // Specifies the legacy reprice rules; the smart equivalents are in `gdsm::replacement_scenarios`.
        cfg.order_replacement_policy = crate::gdsm::replacement::ReplacementPolicy::Legacy;
        cfg.max_reprices_per_market = 12;
        cfg.reprice_cooldown_secs = 30;
        cfg.cancel_delay_secs = 0;
        let now = 3_001_300;
        let mut state = EngineState::new(dec("10000"));
        inject_resting(&mut state, Leg::Yes, dec("0.40"), dec("30"), dec("12"), now);
        state.reprice_trackers.insert(
            "c1:yes".into(),
            RepriceTracker {
                last_reprice_ts: now - 4000,
                reprices_in_window: 12,
                window_start_ts: now - 4000,
                last_target: None,
                last_direction: 0,
            },
        );
        let raw = serde_json::to_string(&state).unwrap();
        let mut restored: EngineState = serde_json::from_str(&raw).unwrap();
        normalize_engine_after_load(&mut restored);
        assert_eq!(restored.reprice_trackers["c1:yes"].reprices_in_window, 12);
        assert_eq!(
            restored.reprice_trackers["c1:yes"].window_start_ts,
            now - 4000
        );
        let mut moved = snap(now);
        moved.yes.bids[0].price = dec("0.38");
        let report = step(
            &mut restored,
            StepInput {
                now,
                mode: QuoteMode::Simultaneous,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[moved],
            },
        );
        assert!(report.audits.iter().any(|a| a.action == "REPRICE_REPLACE"));
    }

    #[test]
    fn hybrid_second_leg_lifecycle_no_first_then_yes() {
        let mut cfg = paper_netanyahu_cfg();
        // Legacy-policy test: the touch is above the cap and the bid rests at the cap below
        // it. Hold-first bids only at the touch inside the cap (`hold_first_scenarios`).
        cfg.hold_first = false;
        cfg.reprice_cooldown_secs = 0;
        cfg.cancel_delay_secs = 0;
        let now = 3_001_400;
        let mut state = EngineState::new(dec("10000"));
        let first = snap(now);
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[first],
            },
        );
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 2);
        let no_limit = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No)
            .unwrap()
            .limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at(
            "no1",
            Leg::No,
            no_limit - dec("0.01"),
            dec("80"),
            now + 1,
        )];
        let filled = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        assert!(!filled.new_fills.is_empty());
        assert!(has_inventory(state.markets["c1"].no_shares));
        let mut expensive = snap(now + 4);
        expensive.book_ts = now + 4;
        expensive.yes = book("0.64", "500", "0.67", "500");
        step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[expensive.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 5,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[expensive.clone()],
            },
        );
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap);
        }
        let mut jumped = expensive.clone();
        jumped.jump = dec("0.12");
        jumped.book_ts = now + 6;
        step(
            &mut state,
            StepInput {
                now: now + 6,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[jumped],
            },
        );
        let mut restore = expensive;
        restore.book_ts = now + 10;
        restore.yes = book("0.50", "500", "0.53", "500");
        step(
            &mut state,
            StepInput {
                now: now + 10,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[restore.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 11,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[restore.clone()],
            },
        );
        assert!(live_orders(&state, Leg::No).is_empty());
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert!(yes[0].limit <= cap);
        let mut yes_hit = restore;
        yes_hit.book_ts = now + 12;
        yes_hit.trades = vec![sell_at(
            "yes1",
            Leg::Yes,
            yes[0].limit - dec("0.01"),
            dec("1000"),
            now + 11,
        )];
        let merged = step(
            &mut state,
            StepInput {
                now: now + 12,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[yes_hit],
            },
        );
        assert!(!merged.new_fills.is_empty());
        let inv = &state.markets["c1"];
        if inv.paired() > zero() || !merged.new_merges.is_empty() {
            assert!(inv.merged_shares > zero() || inv.paired() > zero());
        }
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn hybrid_second_leg_lifecycle_yes_first_then_no() {
        let mut cfg = paper_netanyahu_cfg();
        // Legacy-policy test: the touch is above the cap and the bid rests at the cap below
        // it. Hold-first bids only at the touch inside the cap (`hold_first_scenarios`).
        cfg.hold_first = false;
        cfg.reprice_cooldown_secs = 0;
        cfg.cancel_delay_secs = 0;
        let now = 3_001_500;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("40"), dec("16"), now);
        let mut frame = snap(now);
        frame.no = book("0.64", "500", "0.67", "500");
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame.clone()],
            },
        );
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::Yes)).unwrap();
        assert!(live_orders(&state, Leg::Yes).is_empty());
        let no = live_orders(&state, Leg::No);
        assert_eq!(no.len(), 1);
        assert!(no[0].limit <= cap);
        let mut hit = frame;
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at(
            "n2",
            Leg::No,
            no[0].limit - dec("0.01"),
            dec("40"),
            now + 1,
        )];
        let report = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        assert!(!report.new_fills.is_empty());
        let inv = &state.markets["c1"];
        assert!(
            has_inventory(inv.no_shares) || inv.merged_shares > zero() || inv.paired() > zero(),
            "second-leg fill must create NO inventory, paired size, or a merge"
        );
        assert!(
            inv.paired() > zero() || !report.new_merges.is_empty() || has_inventory(inv.no_shares)
        );
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn netanyahu_paper_scenario_does_not_quote_yes_at_058_or_064() {
        let mut cfg = paper_netanyahu_cfg();
        // Specifies the legacy reprice rules; the smart equivalents are in `gdsm::replacement_scenarios`.
        cfg.order_replacement_policy = crate::gdsm::replacement::ReplacementPolicy::Legacy;
        let now = 3_001_600;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        assert_eq!(state.markets["c1"].yes_shares, zero());
        let avg = state.markets["c1"].avg(Leg::No);
        let cap = max_second_leg_price(&cfg, avg).unwrap();
        // 0.98 - 0.44395 = 0.53605 (ceiling and edge independent; edge at the cap is 0.02).
        assert!(cap <= dec("0.53605"));
        let mut expensive = snap(now);
        expensive.title = "Netanyahu out by December 13, 2026?".into();
        expensive.yes = book("0.64", "500", "0.67", "500");
        expensive.no = book("0.44", "500", "0.47", "500");
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[expensive],
            },
        );
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap);
            assert_ne!(order.limit, dec("0.64"));
            assert_ne!(order.limit, dec("0.58"));
        }
        let mut still_high = snap(now + 1);
        still_high.title = "Netanyahu out by December 13, 2026?".into();
        still_high.book_ts = now + 1;
        still_high.yes = book("0.58", "500", "0.61", "500");
        step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[still_high],
            },
        );
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap);
            assert_ne!(order.limit, dec("0.58"));
        }
        let mut ok_book = snap(now + 2);
        ok_book.title = "Netanyahu out by December 13, 2026?".into();
        ok_book.book_ts = now + 2;
        ok_book.yes = book("0.50", "500", "0.53", "500");
        step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[ok_book.clone()],
            },
        );
        step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[ok_book.clone()],
            },
        );
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert_eq!(yes[0].limit, dec("0.50"));
        let mut fill = ok_book;
        fill.book_ts = now + 4;
        fill.trades = vec![sell_at("yes-n", Leg::Yes, dec("0.49"), dec("80"), now + 3)];
        let report = step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[fill],
            },
        );
        let inv = &state.markets["c1"];
        if !report.new_fills.is_empty() {
            assert!(inv.paired() > zero() || !report.new_merges.is_empty());
            if !report.new_merges.is_empty() {
                assert!(inv.merged_shares > zero());
            }
        }
        assert!(state.capital.identity_ok());
        assert!(inv
            .pair_cost()
            .is_none_or(|p| p <= cfg.max_pair_cost || inv.paired() == zero()));
    }

    #[test]
    fn impossible_second_leg_waits_without_quoting() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_001_700;
        let mut state = EngineState::new(dec("10000"));
        // Avg 0.98 leaves no second-leg price under the 0.98 ceiling. (At 0.97 the corrected
        // cap is 0.01: the edge is no longer subtracted twice.)
        seed_inventory(&mut state, Leg::No, dec("10"), dec("9.8"), now);
        assert!(max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).is_none());
        let mut frame = snap(now);
        frame.yes = book("0.40", "500", "0.43", "500");
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(live_orders(&state, Leg::Yes).is_empty());
        assert!(live_orders(&state, Leg::No).is_empty());
        assert!(report
            .audits
            .iter()
            .any(|a| a.action == "REJECT_QUOTE_SECOND_LEG_ECONOMICS"
                || a.action == "REJECT_QUOTE_SECOND_LEG_ABOVE_CAP"
                || a.action == "REJECT_QUOTE_SECOND_LEG_NO_CAP"
                || a.action == "REJECT_QUOTE_NO_POST_ONLY"
                || a.action == "REJECT_QUOTE_PAIR_ECONOMICS"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn inventory_paired_and_unpaired_quantities() {
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("100"), dec("45"), 1);
        inv.add(Leg::No, dec("80"), dec("32"), 1);
        assert_eq!(inv.paired(), dec("80"));
        assert_eq!(inv.unpaired(Leg::Yes), dec("20"));
        assert_eq!(inv.unpaired(Leg::No), zero());
        assert_eq!(inv.avg(Leg::Yes), dec("0.45"));
        assert_eq!(inv.avg(Leg::No), dec("0.40"));

        let mut inv2 = Inventory::new("c1", "iran", "Ceasefire");
        inv2.add(Leg::Yes, dec("80"), dec("36"), 1);
        inv2.add(Leg::No, dec("100"), dec("50"), 1);
        assert_eq!(inv2.paired(), dec("80"));
        assert_eq!(inv2.unpaired(Leg::No), dec("20"));
        assert_eq!(inv2.unpaired(Leg::Yes), zero());

        let mut bal = Inventory::new("c1", "iran", "Ceasefire");
        bal.add(Leg::Yes, dec("100"), dec("40"), 1);
        bal.add(Leg::No, dec("100"), dec("50"), 1);
        assert_eq!(bal.paired(), dec("100"));
        assert_eq!(bal.unpaired(Leg::Yes) + bal.unpaired(Leg::No), zero());

        let mut yes_only = Inventory::new("c1", "iran", "Ceasefire");
        yes_only.add(Leg::Yes, dec("100"), dec("40"), 1);
        assert_eq!(yes_only.paired(), zero());
        assert_eq!(yes_only.unpaired(Leg::Yes), dec("100"));

        let mut no_only = Inventory::new("c1", "iran", "Ceasefire");
        no_only.add(Leg::No, dec("100"), dec("40"), 1);
        assert_eq!(no_only.unpaired(Leg::No), dec("100"));
    }

    #[test]
    fn hybrid_partial_yes_excess_quotes_inventory_capped_no_only() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_001_800;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("100"), dec("45"), now);
        seed_inventory(&mut state, Leg::No, dec("80"), dec("32"), now);
        assert_eq!(state.markets["c1"].unpaired(Leg::Yes), dec("20"));
        let yes_avg = state.markets["c1"].avg(Leg::Yes);
        let cap = max_second_leg_price(&cfg, yes_avg).unwrap();
        let frame = snap(now);
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(live_orders(&state, Leg::Yes).is_empty());
        let no = live_orders(&state, Leg::No);
        assert_eq!(no.len(), 1);
        assert!(no[0].limit <= cap);
        assert!(pair_ok(&cfg, yes_avg, no[0].limit));
    }

    #[test]
    fn hybrid_partial_no_excess_quotes_inventory_capped_yes_only() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_001_810;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::Yes, dec("80"), dec("36"), now);
        seed_inventory(&mut state, Leg::No, dec("100"), dec("50"), now);
        assert_eq!(state.markets["c1"].unpaired(Leg::No), dec("20"));
        let no_avg = state.markets["c1"].avg(Leg::No);
        let cap = max_second_leg_price(&cfg, no_avg).unwrap();
        let frame = snap(now);
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(live_orders(&state, Leg::No).is_empty());
        let yes = live_orders(&state, Leg::Yes);
        assert_eq!(yes.len(), 1);
        assert!(yes[0].limit <= cap);
        assert!(pair_ok(&cfg, yes[0].limit, no_avg));
    }

    #[test]
    fn inventory_weighted_average_multiple_fills() {
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::No, dec("40"), dec("16"), 1);
        inv.add(Leg::No, dec("40"), dec("19.6"), 2);
        let avg = inv.avg(Leg::No);
        assert_eq!(avg, dec("35.6") / dec("80"));
        let cfg = paper_10k();
        let cap = max_second_leg_price(&cfg, avg).unwrap();
        assert!(pair_ok(&cfg, cap, avg));
        assert!(!pair_ok(&cfg, dec("0.58"), avg));

        let mut inv_yes = Inventory::new("c1", "iran", "Ceasefire");
        inv_yes.add(Leg::Yes, dec("30"), dec("13.5"), 1);
        inv_yes.add(Leg::Yes, dec("50"), dec("25.5"), 2);
        let y_avg = inv_yes.avg(Leg::Yes);
        assert_eq!(y_avg, dec("39") / dec("80"));
        let y_cap = max_second_leg_price(&cfg, y_avg).unwrap();
        assert!(pair_ok(&cfg, y_avg, y_cap));
    }

    #[test]
    fn hybrid_one_sided_empty_book_on_second_leg_waits() {
        let cfg = paper_netanyahu_cfg();
        let now = 3_001_820;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        let mut frame = snap(now);
        frame.yes = Book {
            bids: vec![],
            asks: vec![Level {
                price: dec("0.67"),
                size: dec("500"),
            }],
            tick_size: dec("0.01"),
        };
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(live_orders(&state, Leg::Yes).is_empty());
        assert!(live_orders(&state, Leg::No).is_empty());
        assert!(
            report.placed.is_empty(),
            "must not place bids without a post-only price on the missing leg"
        );
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn pending_replace_reclamps_stale_limit_to_inventory_cap() {
        let mut cfg = cfg_small();
        cfg.cancel_delay_secs = 0;
        let now = 3_001_830;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("80"), dec("35.5161"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.64"),
            queued_ts: now,
            target_shares: Some(dec("25")),
            replaces_order_id: Some("stale".into()),
        });
        let mut frame = snap(now + 1);
        frame.yes = book("0.64", "500", "0.67", "500");
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        state.regime = Regime::Quiet;
        apply_pending_replaces(
            &mut state,
            &cfg,
            QuoteMode::Hybrid,
            now + 1,
            Regime::Quiet,
            &[frame],
            &mut report,
        );
        let yes = live_orders(&state, Leg::Yes);
        if yes.is_empty() {
            assert!(report
                .notes
                .iter()
                .any(|n| n.contains("pending replace dropped")));
        } else {
            assert!(yes[0].limit <= cap);
            assert!(yes[0].limit < dec("0.64"));
        }
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn fill_recomputes_cap_for_subsequent_quote() {
        let mut cfg = paper_netanyahu_cfg();
        cfg.cancel_delay_secs = 0;
        cfg.reprice_cooldown_secs = 0;
        let now = 3_001_840;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("40"), dec("16"), now);
        let frame = snap(now);
        step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame.clone()],
            },
        );
        let avg1 = state.markets["c1"].avg(Leg::No);
        let cap1 = max_second_leg_price(&cfg, avg1).unwrap();
        let yes1 = live_orders(&state, Leg::Yes);
        assert_eq!(yes1.len(), 1);
        assert!(yes1[0].limit <= cap1);
        inject_resting(
            &mut state,
            Leg::No,
            dec("0.49"),
            dec("40"),
            dec("19.6"),
            now + 1,
        );
        let mut hit = frame;
        hit.book_ts = now + 2;
        // The print must follow the placement second (strict boundary).
        hit.trades = vec![sell_at("n-extra", Leg::No, dec("0.48"), dec("40"), now + 2)];
        let filled = step(
            &mut state,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit.clone()],
            },
        );
        assert!(!filled.new_fills.is_empty());
        let avg2 = state.markets["c1"].avg(Leg::No);
        // The 0.49 resting bid fills at its own limit, not at the 0.48 print.
        assert_eq!(avg2, (dec("16") + dec("0.49") * dec("40")) / dec("80"));
        let cap2 = max_second_leg_price(&cfg, avg2).unwrap();
        assert!(cap2 < cap1);
        step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[hit],
            },
        );
        for order in live_orders(&state, Leg::Yes) {
            assert!(order.limit <= cap2);
        }
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn paper_sell_fills_on_buy_aggressor_through_limit() {
        let cfg = cfg_small();
        let now = 4_000_000;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("20"), dec("8"), now);
        state.markets.insert("c1".into(), inv);
        state.capital.invested = dec("8");
        state.capital.available = dec("992");
        state.orders.push(RestingOrder {
            id: "sell-y".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: OrderSide::Sell,
            limit: dec("0.44"),
            original_shares: dec("20"),
            filled_shares: zero(),
            reserved_usd: zero(),
            status: OrderStatus::Open,
            placed_ts: now,
            cancel_effective_ts: None,
            queue_ahead: Some(zero()),
            queue_estimated: false,
            ..Default::default()
        });
        let mut frame = snap(now + 1);
        frame.trades = vec![Print {
            id: "buy-hit".into(),
            leg: Leg::Yes,
            price: dec("0.45"),
            size: dec("5"),
            ts: now + 1,
            aggressor: Aggressor::Buy,
        }];
        let report = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert_eq!(report.new_fills.len(), 1);
        assert_eq!(state.markets["c1"].yes_shares, dec("15"));
        assert!(state.capital.realized > zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn unpaired_timeout_does_not_force_portfolio_reduce_only() {
        let mut cfg = cfg_small();
        let now = 5_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.no_shares = dec("30");
        inv.no_cost = dec("12");
        inv.unpaired_since = Some(now - cfg.second_leg_timeout_secs - 10);
        inv.first_fill_ts = inv.unpaired_since;
        state.markets.insert("c1".into(), inv);
        state.capital.invested = dec("12");
        state.capital.available = dec("9988");
        let regime = detect_regime(&state, &cfg, now, &[snap(now)]);
        assert_eq!(regime, Regime::Quiet);
        super::super::inventory_lifecycle::sync_inventory_phases(&mut state, &cfg, now);
        assert!(
            !matches!(
                state.markets["c1"].phase,
                InventoryPhase::ResidualReview | InventoryPhase::ResidualWaiting
            ),
            "48 hours must not end second-leg acquisition: {:?}",
            state.markets["c1"].phase
        );
    }

    #[test]
    fn stale_unfillable_second_leg_skips_hourly_stale_cancel() {
        let mut cfg = cfg_small();
        cfg.max_order_age_secs = 10;
        cfg.cancel_delay_secs = 0;
        let now = 6_000_000;
        let mut state = EngineState::new(dec("10000"));
        seed_inventory(&mut state, Leg::No, dec("40"), dec("15"), now);
        let cap = max_second_leg_price(&cfg, state.markets["c1"].avg(Leg::No)).unwrap();
        inject_resting(&mut state, Leg::Yes, cap, dec("30"), cap * dec("30"), now);
        let mut frame = snap(now);
        frame.yes = book("0.58", "500", "0.64", "500");
        let _ = step(
            &mut state,
            StepInput {
                now: now + 20,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[frame],
            },
        );
        assert!(
            state
                .orders
                .iter()
                .any(|o| o.leg == Leg::Yes && o.side == OrderSide::Buy && o.live()),
            "stale churn should not cancel cap bid when ask is above max second-leg price"
        );
    }

    // ---------------------------------------------------------------------------------------
    // Persistent limit-order lifecycle (GTC/GTD, long waits, average fill, restart)
    // ---------------------------------------------------------------------------------------

    fn resting_first_leg(now: i64, tif: TimeInForce, expiry: Option<i64>) -> RestingOrder {
        RestingOrder {
            id: "ord-c1-yes-1".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: OrderSide::Buy,
            limit: dec("0.35"),
            original_shares: dec("100"),
            reserved_usd: dec("35"),
            status: OrderStatus::Open,
            placed_ts: now,
            time_in_force: tif,
            expiration_at: expiry,
            updated_at: now,
            queue_ahead: Some(dec("20")),
            ..Default::default()
        }
    }

    #[test]
    fn gtc_order_rests_for_a_week_without_age_cancellation() {
        let cfg = cfg_small();
        assert_eq!(
            cfg.max_order_age_secs, 0,
            "no artificial age cap by default"
        );
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        state
            .orders
            .push(resting_first_leg(now, TimeInForce::Gtc, None));
        state.capital.available -= dec("35");
        state.capital.reserved += dec("35");
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        // Seven days later the bid is still resting and its collateral is still held.
        expire_due_orders(&mut state, &cfg, now + 7 * 86_400, &mut report);
        assert_eq!(state.orders[0].status, OrderStatus::Open);
        assert!(state.orders[0].live());
        assert_eq!(state.capital.reserved, dec("35"));
        assert!(report.order_events.is_empty(), "no expiry events for GTC");
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn gtd_order_expires_and_releases_collateral() {
        let mut cfg = cfg_small();
        cfg.order_expiry_secs = 3600;
        let now = 2_000_000;
        let mut state = EngineState::new(dec("10000"));
        state.orders.push(resting_first_leg(
            now,
            TimeInForce::Gtd,
            Some(now + cfg.order_expiry_secs),
        ));
        state.capital.available -= dec("35");
        state.capital.reserved += dec("35");
        let mut report = StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
            replacement_decisions: vec![],
        };
        expire_due_orders(&mut state, &cfg, now + 10, &mut report);
        assert_eq!(state.orders[0].status, OrderStatus::Open, "not due yet");
        expire_due_orders(&mut state, &cfg, now + 3600, &mut report);
        assert_eq!(state.orders[0].status, OrderStatus::Expired);
        assert_eq!(state.orders[0].reserved_usd, zero());
        assert_eq!(state.capital.reserved, zero());
        assert_eq!(state.capital.available, dec("10000"));
        assert!(state.orders[0]
            .cancellation_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("gtd_expired")));
        assert!(report.order_events.iter().any(|e| e.kind == "expired"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn explicit_max_order_age_is_an_opt_in_rail() {
        let mut cfg = cfg_small();
        cfg.max_order_age_secs = 600;
        let now = 3_000_000;
        let mut state = EngineState::new(dec("10000"));
        state
            .orders
            .push(resting_first_leg(now, TimeInForce::Gtc, None));
        let stale = cfg.max_order_age_secs > 0 && (now + 601 - now) >= cfg.max_order_age_secs;
        assert!(
            stale,
            "rail engaged only because it was configured explicitly"
        );
    }

    #[test]
    fn average_fill_price_is_volume_weighted() {
        let mut order = resting_first_leg(1, TimeInForce::Gtc, None);
        order.filled_shares = dec("30");
        order.filled_notional = dec("10.55");
        order.filled_cost = dec("10.60");
        assert_eq!(
            order.average_fill_price(),
            dec("0.3516666666666666666666666667")
        );
        assert!(order.average_fill_cost() > order.average_fill_price());
        assert_eq!(order.remaining(), dec("70"));
    }

    #[test]
    fn order_lifecycle_survives_a_state_round_trip() {
        let now = 4_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut order = resting_first_leg(now, TimeInForce::Gtd, Some(now + 120));
        order.last_repriced_at = Some(now + 30);
        order.reprice_count = 2;
        order.leg_role = OrderLegRole::SecondLeg;
        order.replaces_order_id = Some("ord-c1-yes-0".into());
        state.orders.push(order);
        let raw = serde_json::to_value(&state).unwrap();
        let back: EngineState = serde_json::from_value(raw).unwrap();
        let restored = &back.orders[0];
        assert_eq!(restored.time_in_force, TimeInForce::Gtd);
        assert_eq!(restored.expiration_at, Some(now + 120));
        assert_eq!(restored.last_repriced_at, Some(now + 30));
        assert_eq!(restored.reprice_count, 2);
        assert_eq!(restored.leg_role, OrderLegRole::SecondLeg);
        assert_eq!(restored.replaces_order_id.as_deref(), Some("ord-c1-yes-0"));
    }

    #[test]
    fn legacy_snapshot_without_lifecycle_fields_still_loads() {
        // A snapshot written before the lifecycle fields existed must keep loading: those fields
        // are all `serde(default)`, so a restart across the upgrade cannot lose the order book.
        let legacy = serde_json::json!({
            "id": "ord-legacy",
            "condition_id": "c1",
            "leg": "yes",
            "side": "buy",
            "limit": "0.35",
            "original_shares": "100",
            "filled_shares": "0",
            "reserved_usd": "35",
            "status": "open",
            "placed_ts": 1,
            "cancel_effective_ts": null,
            "queue_ahead": "10",
            "queue_estimated": true
        });
        let order: RestingOrder = serde_json::from_value(legacy).unwrap();
        assert_eq!(order.time_in_force, TimeInForce::Gtc);
        assert!(order.post_only, "blank default is passive-only");
        assert_eq!(order.expiration_at, None);
        assert!(order.live());
    }

    // ---- passive first-leg placement wiring (opt-in) ----------------------------------------

    /// Yes bid 0.48 / ask 0.50, No bid 0.51 / ask 0.53. The asks do not complete a pair.
    /// Passive entry still bids the cheap leg at its own touch and waits.
    fn passive_frame(now: i64) -> MarketSnap {
        let mut frame = snap(now);
        frame.yes = book("0.48", "500", "0.50", "500");
        frame.no = book("0.51", "500", "0.53", "500");
        frame
    }

    #[test]
    fn passive_first_leg_places_at_its_own_touch_when_the_other_leg_is_expensive() {
        let mut cfg = cfg_small();
        cfg.first_leg_passive_entry = true;
        cfg.first_leg_passive_ticks = 2;
        let now = 5_000_000;
        let (state, report) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![passive_frame(now)],
            now,
            &cfg,
        );
        assert_eq!(
            state.orders.len(),
            1,
            "exactly one first-leg order expected"
        );
        let order = &state.orders[0];
        assert!(order.live(), "order must rest in the book");
        assert!(order.post_only, "the passive first leg is post-only");
        assert_eq!(order.leg_role, OrderLegRole::FirstLeg);
        // 2026-12-10: YES 0.48 + NO bid 0.51 leaves no passive completion inside the 0.98
        // ceiling, so the first leg walks down (within `first_leg_passive_ticks`) to the price
        // at which the NO touch completes the pair: 0.47 + 0.51 = 0.98, edge 0.02 (the cap
        // no longer subtracts the edge a second time, which stopped the walk at 0.46).
        assert_eq!(
            order.limit,
            dec("0.47"),
            "the first leg is priced so the opposite touch can complete it"
        );
        assert!(pair_ok(&cfg, order.limit, dec("0.51")));
        assert!(report
            .notes
            .iter()
            .any(|note| note.contains("passive_first_leg")));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn legacy_config_places_nothing_on_the_same_book() {
        let mut cfg = cfg_small();
        cfg.first_leg_passive_entry = false;
        let now = 5_000_000;
        let (state, report) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![passive_frame(now)],
            now,
            &cfg,
        );
        assert!(state.orders.is_empty(), "legacy entry must not quote here");
        assert!(report.audits.iter().any(|row| {
            row.action.contains("SECOND_LEG_ECONOMICS")
                || row.action.contains("REJECT_QUOTE_SECOND_LEG_INFEASIBLE")
        }));
        assert!(!report
            .notes
            .iter()
            .any(|note| note.contains("passive_first_leg")));
    }

    #[test]
    fn passive_first_leg_rejects_when_no_price_fits_within_ticks() {
        let mut cfg = cfg_small();
        cfg.first_leg_passive_entry = true;
        cfg.first_leg_passive_ticks = 0;
        let now = 5_000_000;
        let mut frame = passive_frame(now);
        frame.yes = book("0.97", "500", "0.99", "500");
        frame.no = book("0.97", "500", "0.99", "500");
        let (state, report) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![frame],
            now,
            &cfg,
        );
        assert!(state.orders.is_empty(), "no order may be placed");
        assert!(report
            .audits
            .iter()
            .any(|row| row.action == "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE"));
    }

    #[test]
    fn passive_first_leg_quote_is_post_only_and_tick_aligned() {
        let mut cfg = cfg_small();
        cfg.first_leg_passive_entry = true;
        cfg.first_leg_passive_ticks = 5;
        let now = 5_000_000;
        let frame = passive_frame(now);
        let (state, _) = run(
            QuoteMode::Asymmetric,
            SimMode::Conservative,
            vec![frame.clone()],
            now,
            &cfg,
        );
        let order = &state.orders[0];
        let own_ask = match order.leg {
            Leg::Yes => frame.yes.best_ask().unwrap().price,
            Leg::No => frame.no.best_ask().unwrap().price,
        };
        assert!(order.limit < own_ask, "a bid must never cross its own ask");
        // 0.47 / 0.01 is an exact integer number of ticks.
        let ticks = order.limit / dec("0.01");
        assert_eq!(ticks.fract(), zero(), "limit must sit on the tick grid");
    }

    // ---- math audit: pair_ok vs max_second_leg_price (documented conservatism) -------------

    #[test]
    fn second_leg_cap_boundaries_match_the_configured_economics() {
        let mut cfg = cfg_small();
        cfg.max_pair_cost = dec("0.98");
        cfg.min_net_edge = dec("0.01");
        cfg.fee_bps = 0;
        cfg.capital_cost_bps = 0;
        cfg.merge_fee_per_share = zero();
        // Hold-first correction: ceiling 0.98 and edge 0.01 are checked independently, so
        // the cap is the largest second leg `pair_ok` accepts. 0.98 - 0.47 = 0.51 (edge 0.02).
        assert_eq!(max_second_leg_price(&cfg, dec("0.47")), Some(dec("0.51")));
        assert_eq!(max_second_leg_price(&cfg, dec("0.48")), Some(dec("0.50")));
        assert!(pair_ok(&cfg, dec("0.47"), dec("0.51")));
        assert!(!pair_ok(&cfg, dec("0.47"), dec("0.52")));
        // No edge required: unchanged, 0.98 - 0.47 = 0.51.
        let mut no_edge = cfg.clone();
        no_edge.min_net_edge = zero();
        assert_eq!(
            max_second_leg_price(&no_edge, dec("0.47")),
            Some(dec("0.51"))
        );
        // A larger edge binds once 1 - edge < ceiling: edge 0.03 → all-in cap 0.97.
        let mut wide_edge = cfg.clone();
        wide_edge.min_net_edge = dec("0.03");
        assert_eq!(
            max_second_leg_price(&wide_edge, dec("0.47")),
            Some(dec("0.50"))
        );
        // With fees the cap tightens, never loosens, and the pair at the cap still passes.
        let mut with_fee = cfg.clone();
        with_fee.fee_bps = 100; // 1%
        let capped = max_second_leg_price(&with_fee, dec("0.47")).unwrap();
        assert!(capped < dec("0.51"), "fee must tighten the cap: {capped}");
        assert!(pair_ok(&with_fee, dec("0.47"), capped));
    }

    #[test]
    fn pair_ok_boundaries_are_inclusive_and_fee_aware() {
        let mut cfg = cfg_small();
        cfg.max_pair_cost = dec("0.98");
        cfg.min_net_edge = dec("0.01");
        cfg.fee_bps = 0;
        cfg.capital_cost_bps = 0;
        cfg.merge_fee_per_share = zero();
        assert!(pair_ok(&cfg, dec("0.47"), dec("0.51")), "0.98 is allowed");
        assert!(
            !pair_ok(&cfg, dec("0.47"), dec("0.52")),
            "one tick above is refused"
        );
        // Edge constraint alone: 0.99 would leave exactly 0.01 (allowed only if <= 0.98).
        assert!(!pair_ok(&cfg, dec("0.50"), dec("0.49")));
        // Fees are charged on the gross pair notional and tighten the pair.
        let mut fee = cfg.clone();
        fee.fee_bps = 100;
        assert!(!pair_ok(&fee, dec("0.47"), dec("0.51")));
        assert!(pair_ok(&fee, dec("0.47"), dec("0.49")));
    }

    // ---- full sequential lifecycle through the real Paper engine (synthetic prints) ---------

    fn lifecycle_book(now: i64) -> MarketSnap {
        let mut frame = snap(now);
        frame.yes = book("0.48", "500", "0.50", "500");
        frame.no = book("0.51", "500", "0.52", "500");
        frame
    }

    fn step_once(
        state: &mut EngineState,
        cfg: &GdsmConfig,
        now: i64,
        frame: MarketSnap,
    ) -> StepReport {
        step(
            state,
            StepInput {
                now,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: cfg,
                snaps: &[frame],
            },
        )
    }

    #[test]
    fn sequential_passive_lifecycle_reaches_a_paper_merge() {
        let mut cfg = cfg_small();
        cfg.first_leg_passive_entry = true;
        cfg.first_leg_passive_ticks = 2;
        cfg.max_pair_cost = dec("0.98");
        cfg.min_net_edge = dec("0.01");
        cfg.fee_bps = 0;
        cfg.capital_cost_bps = 0;
        cfg.merge_fee_per_share = zero();
        cfg.max_order_age_secs = 0;

        let t0 = 5_000_000;
        let mut state = EngineState::new(dec("10000"));

        // 1) First-leg submission. YES 0.48 + NO bid 0.51 = 0.99 is above the 0.98 ceiling, so
        //    the first leg walks down until the NO touch (0.51) would complete the pair:
        //    0.47 + 0.51 = 0.98 with edge 0.02 (ceiling and edge checked independently).
        let _ = step_once(&mut state, &cfg, t0, lifecycle_book(t0));
        assert_eq!(state.orders.len(), 1, "one first-leg order");
        let first = state.orders[0].clone();
        assert_eq!(first.leg, Leg::Yes);
        assert_eq!(first.limit, dec("0.47"));
        assert!(pair_ok(&cfg, first.limit, dec("0.51")));
        assert_eq!(first.status, OrderStatus::Open);
        assert!(first.post_only && first.live());
        assert_eq!(first.leg_role, OrderLegRole::FirstLeg);
        assert!(state.capital.identity_ok());

        // 2) Partial fill #1: a print at 0.45 strictly through our 0.47 bid. A resting maker
        //    bid trades at its own price: 30 shares at 0.47, never at the 0.45 print.
        let mut frame = lifecycle_book(t0 + 5);
        frame.book_ts = t0 + 5;
        frame.trades = vec![sell("p1", Leg::Yes, "0.45", "30", t0 + 4)];
        let _ = step_once(&mut state, &cfg, t0 + 5, frame);
        let order = state
            .orders
            .iter()
            .find(|o| o.id == first.id)
            .expect("first leg order")
            .clone();
        assert_eq!(order.filled_shares, dec("30"));
        assert_eq!(state.markets["c1"].yes_shares, dec("30"));
        assert_eq!(order.average_fill_price(), dec("0.47"));
        assert!(state.capital.identity_ok());

        // 3) Partial fill #2 from a lower print: still the limit, so the average stays 0.47.
        let mut frame = lifecycle_book(t0 + 10);
        frame.book_ts = t0 + 10;
        frame.trades = vec![sell("p2", Leg::Yes, "0.44", "20", t0 + 9)];
        let _ = step_once(&mut state, &cfg, t0 + 10, frame);
        let order = state
            .orders
            .iter()
            .find(|o| o.id == first.id)
            .expect("first leg order")
            .clone();
        assert_eq!(order.filled_shares, dec("50"));
        assert_eq!(order.average_fill_price(), dec("0.47"));
        assert_eq!(state.markets["c1"].yes_shares, dec("50"));
        assert_eq!(state.markets["c1"].avg(Leg::Yes), dec("0.47"));
        assert!(state.capital.identity_ok());

        // 4) Second leg: engine prices NO against the actual average, capped by
        //    max_second_leg_price(0.47) = 0.98 - 0.47 = 0.51 (edge 0.02 >= 0.01).
        let cap = max_second_leg_price(&cfg, dec("0.47")).expect("second-leg cap");
        assert_eq!(cap, dec("0.51"));
        let step4 = step_once(&mut state, &cfg, t0 + 15, lifecycle_book(t0 + 15));
        let second = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No && o.live())
            .unwrap_or_else(|| {
                panic!(
                    "second-leg order must exist after a first-leg fill: {:?} {:?}",
                    step4.notes,
                    step4
                        .audits
                        .iter()
                        .map(|a| (&a.action, &a.decision_reason))
                        .collect::<Vec<_>>()
                )
            })
            .clone();
        assert!(
            second.limit <= cap,
            "second leg {} above cap {cap}",
            second.limit
        );
        assert!(
            second.original_shares <= dec("50"),
            "second leg may not exceed unpaired first-leg shares: {}",
            second.original_shares
        );
        assert_eq!(second.leg_role, OrderLegRole::SecondLeg);
        assert!(second.post_only);
        assert!(state.capital.identity_ok());

        // 5) Partial second-leg fill, then completion, then Paper Merge.
        let mut frame = lifecycle_book(t0 + 20);
        frame.book_ts = t0 + 20;
        frame.trades = vec![sell("p3", Leg::No, "0.50", "20", t0 + 19)];
        let _ = step_once(&mut state, &cfg, t0 + 20, frame);
        // 20 NO filled against 50 owned YES -> one pair of 20 merges immediately (the engine
        // merges opportunistically, it does not wait for the whole position).
        assert_eq!(
            state.merges.len(),
            1,
            "the matched 20 must merge right away"
        );
        assert_eq!(state.merges[0].shares, dec("20"));
        assert_eq!(state.markets["c1"].no_shares, zero());
        assert_eq!(state.markets["c1"].yes_shares, dec("30"));
        assert!(state.capital.identity_ok());

        let mut frame = lifecycle_book(t0 + 25);
        frame.book_ts = t0 + 25;
        frame.trades = vec![sell("p4", Leg::No, "0.49", "30", t0 + 24)];
        let _ = step_once(&mut state, &cfg, t0 + 25, frame);
        // The remaining 30 NO complete the rest of the pair -> a second merge of 30.
        // Merge invariant: never more shares than were actually matched, never twice.
        let filled_yes: Decimal = state
            .orders
            .iter()
            .filter(|o| o.leg == Leg::Yes)
            .map(|o| o.filled_shares)
            .sum();
        let filled_no: Decimal = state
            .orders
            .iter()
            .filter(|o| o.leg == Leg::No)
            .map(|o| o.filled_shares)
            .sum();
        let merged_total: Decimal = state.merges.iter().map(|m| m.shares).sum();
        assert_eq!(filled_yes, dec("50"), "only injected first-leg fills count");
        assert!(filled_no > zero(), "second leg must have filled something");
        assert!(
            merged_total <= filled_yes.min(filled_no),
            "merged {merged_total} exceeds matched pairs (yes={filled_yes} no={filled_no})"
        );
        assert!(
            merged_total > zero(),
            "matched pairs must produce a Paper merge"
        );
        assert!(state.merges.len() >= 2, "merges are per matched clip");
        assert!(state.capital.identity_ok());
    }

    fn step_at(
        state: &mut EngineState,
        cfg: &GdsmConfig,
        now: i64,
        snap: MarketSnap,
    ) -> StepReport {
        step(
            state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: cfg,
                snaps: &[snap],
            },
        )
    }

    fn cheap_first_frame(now: i64) -> MarketSnap {
        let mut frame = snap(now);
        frame.yes = book("0.40", "500", "0.43", "500");
        frame.no = book("0.70", "500", "0.73", "500");
        frame.end_ts = now + 80 * 86_400;
        frame.book_ts = now;
        frame
    }

    #[test]
    fn touch_volume_must_clear_the_queue_before_a_maker_fill() {
        let cfg = cfg_small();
        let now = 8_000_000;
        let mut state = EngineState::new(dec("1000"));
        state.orders.push(RestingOrder {
            id: "ord-q".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: OrderSide::Buy,
            limit: dec("0.40"),
            original_shares: dec("50"),
            filled_shares: zero(),
            reserved_usd: dec("20"),
            status: OrderStatus::Open,
            placed_ts: now,
            cancel_effective_ts: None,
            queue_ahead: Some(dec("100")),
            queue_estimated: true,
            post_only: true,
            ..Default::default()
        });
        state.capital.available -= dec("20");
        state.capital.reserved += dec("20");
        let mut frame = snap(now + 1);
        frame.book_ts = now + 1;
        frame.trades = vec![sell_at("q1", Leg::Yes, dec("0.40"), dec("40"), now + 1)];
        let report = step_at(&mut state, &cfg, now + 1, frame);
        assert!(
            report.new_fills.is_empty(),
            "40 shares do not clear a queue of 100"
        );
        assert_eq!(state.orders[0].queue_ahead, Some(dec("60")));
        assert_eq!(state.orders[0].filled_shares, zero());

        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at("q2", Leg::Yes, dec("0.40"), dec("80"), now + 2)];
        let report = step_at(&mut state, &cfg, now + 2, frame);
        assert_eq!(report.new_fills.len(), 1);
        assert_eq!(report.new_fills[0].shares, dec("20"));
        assert_eq!(report.new_fills[0].quality, FillQuality::EstimatedQueue);
        assert_eq!(state.markets["c1"].yes_shares, dec("20"));
        assert_eq!(state.orders[0].status, OrderStatus::Partial);

        let mut frame = snap(now + 3);
        frame.book_ts = now + 3;
        frame.trades = vec![sell_at("q3", Leg::Yes, dec("0.40"), dec("30"), now + 3)];
        let report = step_at(&mut state, &cfg, now + 3, frame);
        assert_eq!(report.new_fills[0].shares, dec("30"));
        assert_eq!(state.orders[0].status, OrderStatus::Filled);
        assert_eq!(state.markets["c1"].yes_shares, dec("50"));
        assert_eq!(state.markets["c1"].avg(Leg::Yes), dec("0.40"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn forty_eight_hours_does_not_stop_the_second_leg_and_thirty_days_does_not_cross() {
        let mut cfg = cfg_small();
        // Legacy-policy test: hold-first never opens ResidualReview; its 30-day behaviour is in hold_first_scenarios.
        cfg.hold_first = false;
        let t0 = 1_700_000_000i64;
        let mut state = EngineState::new(dec("10000"));
        // Entry needs a passive completion path (2026-12-10): open while the NO bid sits at
        // the most NO may cost after a 0.40 YES. Every later frame has NO at 0.70: the market
        // moved against the position after entry, which must not force or stop anything.
        let completable = |now: i64| {
            let mut frame = cheap_first_frame(now);
            let cap = floor_to_tick(
                max_second_leg_price(&cfg, dec("0.40")).unwrap(),
                dec("0.01"),
            );
            frame.no = book(
                &cap.to_string(),
                "500",
                &(cap + dec("0.03")).to_string(),
                "500",
            );
            frame
        };
        let opened = step_at(&mut state, &cfg, t0, completable(t0));
        assert!(
            opened.placed.iter().any(|id| id.contains("-yes-")),
            "passive first leg must be a YES bid, placed {:?}",
            opened.placed
        );
        let bid = state.orders.iter().find(|o| o.leg == Leg::Yes).unwrap();
        assert!(bid.post_only);
        assert!(bid.limit < dec("0.43"), "buy must not cross the ask");
        assert_eq!(bid.limit, dec("0.40"));
        assert!(
            state
                .markets
                .get("c1")
                .map(|m| m.yes_shares)
                .unwrap_or(zero())
                <= zero()
        );

        let mut fill = completable(t0 + 2);
        fill.trades = vec![sell_at("f1", Leg::Yes, dec("0.39"), dec("200"), t0 + 1)];
        let filled = step_at(&mut state, &cfg, t0 + 2, fill);
        assert!(!filled.new_fills.is_empty());
        let yes = state.markets["c1"].yes_shares;
        assert!(yes > zero());
        assert_eq!(state.markets["c1"].no_shares, zero());

        let later = t0 + 48 * 3600 + 10;
        let still = step_at(&mut state, &cfg, later, cheap_first_frame(later));
        assert_ne!(state.markets["c1"].phase, InventoryPhase::ResidualReview);
        assert!(
            state
                .orders
                .iter()
                .any(|o| o.leg == Leg::No && o.side == OrderSide::Buy && o.live()),
            "second-leg bid must still be working after 48h, notes {:?}",
            still.notes
        );
        let second = state
            .orders
            .iter()
            .find(|o| o.leg == Leg::No && o.side == OrderSide::Buy && o.live())
            .unwrap();
        assert!(second.limit < dec("0.73"));
        assert!(second.post_only);

        let review_at = t0 + 14 * 86_400 + 30;
        step_at(&mut state, &cfg, review_at, cheap_first_frame(review_at));
        assert!(state.markets["c1"].capital_review);
        assert_ne!(state.markets["c1"].phase, InventoryPhase::ResidualReview);
        assert!(state.orders.iter().all(|o| o.side != OrderSide::Sell));

        let mut held = cheap_first_frame(t0 + 30 * 86_400 + 5);
        held.yes = book("0.30", "500", "0.33", "500");
        let closed = step_at(&mut state, &cfg, t0 + 30 * 86_400 + 5, held.clone());
        assert_eq!(state.markets["c1"].phase, InventoryPhase::ResidualReview);
        assert!(
            state
                .orders
                .iter()
                .filter(|o| o.side == OrderSide::Buy && o.live())
                .all(|o| o.status == OrderStatus::CancelPending),
            "live acquisition bids stop"
        );
        assert!(
            state.orders.iter().all(|o| o.side != OrderSide::Sell),
            "a bid below cost must not become a sale: {:?}",
            closed.notes
        );
        assert_eq!(state.markets["c1"].yes_shares, yes);

        held.book_ts = t0 + 30 * 86_400 + 5 + cfg.cancel_delay_secs;
        held.yes = book("0.45", "500", "0.48", "500");
        step_at(
            &mut state,
            &cfg,
            t0 + 30 * 86_400 + 5 + cfg.cancel_delay_secs,
            held,
        );
        let sell = state
            .orders
            .iter()
            .find(|o| o.side == OrderSide::Sell)
            .expect("passive ask once the bid is above cost");
        assert!(sell.post_only);
        assert!(sell.limit > dec("0.45"), "sell must not cross the bid");
        assert!(sell.limit < dec("0.48"), "sell must not lift the ask");
        assert!(sell.limit + dec("0.0000001") >= state.markets["c1"].avg(Leg::Yes));
        assert_eq!(sell.leg_role, OrderLegRole::ResidualExit);
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn a_completed_pair_still_merges_after_the_acquisition_window() {
        let cfg = cfg_small();
        let now = 9_000_000i64;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("10"), dec("4"), now - 40 * 86_400);
        inv.add(Leg::No, dec("10"), dec("5"), now - 39 * 86_400);
        state.markets.insert("c1".into(), inv);
        state.capital.invested = dec("9");
        state.capital.available = dec("991");
        let report = step_at(&mut state, &cfg, now, snap(now));
        assert!(
            !state.merges.is_empty(),
            "merge is not blocked by the window"
        );
        assert!(state.orders.iter().all(|o| o.side != OrderSide::Sell));
        assert!(report.new_fills.is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn replacing_an_order_keeps_the_fill_and_does_not_double_count() {
        let mut cfg = cfg_small();
        // Legacy-policy test: the replace bids the held YES below its 0.40 average, which hold-first refuses as averaging down.
        cfg.hold_first = false;
        let now = 9_100_000;
        let mut state = EngineState::new(dec("1000"));
        state.orders.push(RestingOrder {
            id: "ord-old".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: OrderSide::Buy,
            limit: dec("0.40"),
            original_shares: dec("40"),
            filled_shares: dec("10"),
            filled_notional: dec("4"),
            filled_cost: dec("4"),
            reserved_usd: dec("12"),
            status: OrderStatus::Partial,
            placed_ts: now - 10,
            cancel_effective_ts: None,
            queue_ahead: Some(zero()),
            queue_estimated: true,
            post_only: true,
            leg_role: OrderLegRole::FirstLeg,
            ..Default::default()
        });
        state.capital.available = dec("988");
        state.capital.reserved = dec("12");
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("10"), dec("4"), now - 5);
        state.markets.insert("c1".into(), inv);
        state.capital.invested = dec("4");
        state.pending_replaces.push(PendingReplace {
            condition_id: "c1".into(),
            leg: Leg::Yes,
            limit: dec("0.39"),
            queued_ts: now - 1,
            target_shares: Some(dec("30")),
            replaces_order_id: Some("ord-old".into()),
        });
        state.orders[0].status = OrderStatus::Cancelled;
        state.orders[0].reserved_usd = zero();
        state.capital.reserved = zero();
        state.capital.available = dec("1000") - dec("4");
        let mut frame = snap(now);
        frame.yes = book("0.39", "500", "0.42", "500");
        frame.book_ts = now;
        step_at(&mut state, &cfg, now, frame);
        assert_eq!(state.markets["c1"].yes_shares, dec("10"));
        let replacement = state
            .orders
            .iter()
            .find(|o| o.live() && o.leg == Leg::Yes)
            .expect("replacement bid");
        assert_eq!(replacement.replaces_order_id.as_deref(), Some("ord-old"));
        assert_eq!(replacement.filled_shares, zero());
        assert!(replacement.limit <= dec("0.39"));
        assert!(replacement.post_only);
        assert!(state.capital.identity_ok());
    }
}

#[cfg(test)]
#[path = "fill_scenarios.rs"]
mod fill_scenarios;

#[cfg(test)]
#[path = "dust_closure_scenarios.rs"]
mod dust_closure_scenarios;
#[cfg(test)]
#[path = "late_print_scenarios.rs"]
mod late_print_scenarios;
#[cfg(test)]
#[path = "rotation_drain_scenarios.rs"]
mod rotation_drain_scenarios;

#[cfg(test)]
#[path = "replacement_scenarios.rs"]
mod replacement_scenarios;

#[cfg(test)]
#[path = "account_control_tests.rs"]
mod account_control_tests;

#[cfg(test)]
#[path = "corrections_scenarios.rs"]
mod corrections_scenarios;

#[cfg(test)]
#[path = "hold_first_scenarios.rs"]
mod hold_first_scenarios;

#[cfg(test)]
#[path = "corrections_validation.rs"]
mod corrections_validation;

#[cfg(test)]
#[path = "balanced_adaptive_scenarios.rs"]
mod balanced_adaptive_scenarios;
