//! Smart order replacement: keep a valid resting bid unless a materially better one
//! is justified, and cancel at once when the existing bid is no longer safe.
//!
//! This module is pure. The engine gathers the facts for one resting bid (its own
//! post-only and economic validity at its *own* limit, the proposed quote and whether
//! it would itself be valid, the book's tick and spread, order age, and the leg's
//! reprice history) and `decide` returns a structured `ReplacementDecision`.
//!
//! What this policy does **not** decide: stale, unverified or disconnected books, the
//! event-jump halt, the daily-loss halt, reduce-only, strategy stop and `max_order_age_secs`
//! are mandatory cancellations applied by the engine before (or around) this decision,
//! unchanged. Quiet books are never quoted, so they never reach it either. The quote
//! calculation, entry criteria, pair economics and the queue model are unchanged.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{GdsmConfig, Leg};

/// Which replacement logic is authoritative.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementPolicy {
    /// Pre-existing cancel/replace behaviour (stored configs without the field).
    #[default]
    Legacy,
    /// Legacy stays authoritative; the smart decision is computed and recorded only.
    Shadow,
    /// The smart decision is authoritative; the legacy decision is recorded as a counterfactual.
    Smart,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReplacementOutcome {
    KeepExisting,
    ReplaceOrder,
    CancelForSafety,
    WaitForBetterEvidence,
    NoExistingOrder,
}

impl ReplacementOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeepExisting => "KEEP_EXISTING",
            Self::ReplaceOrder => "REPLACE_ORDER",
            Self::CancelForSafety => "CANCEL_FOR_SAFETY",
            Self::WaitForBetterEvidence => "WAIT_FOR_BETTER_EVIDENCE",
            Self::NoExistingOrder => "NO_EXISTING_ORDER",
        }
    }

    /// True when the outcome takes the existing order off the book.
    pub fn removes_existing(self) -> bool {
        matches!(self, Self::ReplaceOrder | Self::CancelForSafety)
    }
}

/// Validated replacement settings. Invalid stored values are clamped, never trusted.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ReplacementSettings {
    pub min_ticks: Decimal,
    pub spread_fraction: Decimal,
    pub min_age_secs: i64,
    pub hysteresis_ticks: Decimal,
    pub oscillation_window_secs: i64,
    pub confirm_secs: i64,
    pub reprice_cooldown_secs: i64,
    pub max_reprices_per_hour: u32,
}

pub const DEFAULT_MIN_TICKS: i64 = 2;
pub const DEFAULT_SPREAD_FRACTION: &str = "0.5";
pub const DEFAULT_MIN_AGE_SECS: i64 = 120;
pub const DEFAULT_HYSTERESIS_TICKS: i64 = 2;
pub const DEFAULT_OSCILLATION_WINDOW_SECS: i64 = 900;
pub const DEFAULT_CONFIRM_SECS: i64 = 45;
pub const MAX_CONFIRM_SECS: i64 = 600;
/// Upper bounds accepted by validation (a longer cooldown would leave a bid untouched
/// by ordinary repricing for too long; safety cancels are never subject to it anyway).
pub const MAX_MIN_AGE_SECS: i64 = 3_600;
pub const MAX_MIN_TICKS: i64 = 50;

impl ReplacementSettings {
    pub fn from_config(cfg: &GdsmConfig) -> Self {
        let one = Decimal::ONE;
        let clamp_ticks = |v: Decimal, default: i64| {
            if v <= Decimal::ZERO {
                Decimal::from(default)
            } else {
                v.min(Decimal::from(MAX_MIN_TICKS))
            }
        };
        let fraction = if cfg.order_replacement_spread_fraction < Decimal::ZERO {
            Decimal::ZERO
        } else {
            cfg.order_replacement_spread_fraction.min(one)
        };
        Self {
            min_ticks: clamp_ticks(cfg.order_replacement_min_ticks, DEFAULT_MIN_TICKS).max(one),
            spread_fraction: fraction,
            min_age_secs: cfg
                .order_replacement_min_age_secs
                .clamp(0, MAX_MIN_AGE_SECS),
            hysteresis_ticks: if cfg.order_replacement_hysteresis_ticks < Decimal::ZERO {
                Decimal::ZERO
            } else {
                cfg.order_replacement_hysteresis_ticks
                    .min(Decimal::from(MAX_MIN_TICKS))
            },
            oscillation_window_secs: cfg.order_replacement_oscillation_window_secs.max(0),
            confirm_secs: cfg
                .order_replacement_confirm_secs
                .clamp(0, MAX_CONFIRM_SECS),
            reprice_cooldown_secs: cfg.reprice_cooldown_secs.max(0),
            max_reprices_per_hour: cfg.max_reprices_per_market,
        }
    }

    /// Ticks a replacement must move to be material on this book: at least
    /// `min_ticks`, and at least `spread_fraction` of the current spread. On a wide
    /// book a one-tick (or ten-tick, on a 0.001 book) shading move is noise relative to
    /// the spread; on a one- or two-tick book the tick floor governs.
    pub fn material_ticks(&self, spread_ticks: Option<Decimal>) -> Decimal {
        let by_spread = spread_ticks
            .map(|s| (s * self.spread_fraction).ceil())
            .unwrap_or(Decimal::ZERO);
        self.min_ticks.max(by_spread)
    }
}

/// Rejects replacement settings that cannot be meaningful.
pub fn validate(cfg: &GdsmConfig) -> Result<(), String> {
    if cfg.order_replacement_min_ticks < Decimal::ONE
        || cfg.order_replacement_min_ticks > Decimal::from(MAX_MIN_TICKS)
    {
        return Err(format!(
            "order_replacement_min_ticks must be between 1 and {MAX_MIN_TICKS}"
        ));
    }
    if cfg.order_replacement_spread_fraction < Decimal::ZERO
        || cfg.order_replacement_spread_fraction > Decimal::ONE
    {
        return Err("order_replacement_spread_fraction must be between 0 and 1".into());
    }
    if !(0..=MAX_MIN_AGE_SECS).contains(&cfg.order_replacement_min_age_secs) {
        return Err(format!(
            "order_replacement_min_age_secs must be between 0 and {MAX_MIN_AGE_SECS}"
        ));
    }
    if cfg.order_replacement_hysteresis_ticks < Decimal::ZERO
        || cfg.order_replacement_hysteresis_ticks > Decimal::from(MAX_MIN_TICKS)
    {
        return Err(format!(
            "order_replacement_hysteresis_ticks must be between 0 and {MAX_MIN_TICKS}"
        ));
    }
    if !(0..=MAX_CONFIRM_SECS).contains(&cfg.order_replacement_confirm_secs) {
        return Err(format!(
            "order_replacement_confirm_secs must be between 0 and {MAX_CONFIRM_SECS}"
        ));
    }
    if cfg.order_replacement_oscillation_window_secs < 0 {
        return Err("order_replacement_oscillation_window_secs must not be negative".into());
    }
    Ok(())
}

/// Logs the replacement policy and the effective (validated, clamped) settings for a
/// strategy the first time they are applied in this process and whenever they change.
/// Contains configuration numbers only.
pub fn log_applied_settings(strategy: uuid::Uuid, cfg: &GdsmConfig) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<uuid::Uuid, String>>> = OnceLock::new();
    let settings = ReplacementSettings::from_config(cfg);
    let key = format!("{:?}|{settings:?}", cfg.order_replacement_policy);
    let seen = SEEN.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut seen) = seen.lock() else { return };
    if seen.get(&strategy) == Some(&key) {
        return;
    }
    seen.insert(strategy, key);
    tracing::info!(
        strategy = %strategy,
        policy = ?cfg.order_replacement_policy,
        min_ticks = %settings.min_ticks,
        spread_fraction = %settings.spread_fraction,
        min_age_secs = settings.min_age_secs,
        hysteresis_ticks = %settings.hysteresis_ticks,
        oscillation_window_secs = settings.oscillation_window_secs,
        confirm_secs = settings.confirm_secs,
        reprice_cooldown_secs = settings.reprice_cooldown_secs,
        max_reprices_per_hour = settings.max_reprices_per_hour,
        valid = validate(cfg).is_ok(),
        "gdsm replacement settings applied"
    );
}

/// Facts about one resting bid and its proposed replacement.
#[derive(Clone, Debug)]
pub struct ReplacementInput {
    pub now: i64,
    pub existing_order_id: String,
    pub existing_price: Decimal,
    pub existing_remaining: Decimal,
    pub existing_filled: Decimal,
    pub existing_placed_ts: i64,
    pub queue_ahead: Option<Decimal>,
    pub tick: Decimal,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub book_age_secs: i64,
    /// Existing limit strictly below the ask (it would still rest as post-only).
    pub existing_post_only_valid: bool,
    /// Existing limit still passes the strategy's own economics at its own price.
    pub existing_economics_ok: bool,
    pub existing_economics_detail: String,
    /// The quote the strategy would place now, if any.
    pub proposed_price: Option<Decimal>,
    /// Why there is no proposed quote, when there is none.
    pub proposed_missing_reason: Option<String>,
    pub proposed_post_only_valid: Option<bool>,
    pub proposed_economics_ok: Option<bool>,
    pub proposed_shares: Decimal,
    /// Reprice history for this market leg.
    pub last_reprice_ts: i64,
    pub last_direction: i8,
    pub reprices_in_window: u32,
    /// The strategy's own hold rule (`hold_competitive_bid` / `min_order_life_secs`,
    /// `execution::keep_resting_bid`) asks to keep this still-post-only bid. Smart never
    /// replaces more eagerly than the strategy's configured hold; it never protects a cross.
    pub strategy_hold: bool,
    /// When the same-direction material move for this order was first observed (None:
    /// this is the first observation of it).
    pub candidate_since: Option<i64>,
    /// When this order was first seen without any proposed quote, in the current unbroken
    /// run of such observations (None: it has a proposal now, or this is the first time).
    pub no_target_since: Option<i64>,
    /// The existing bid sits further below the touch than the strategy would ever quote it:
    /// more than `first_leg_passive_ticks + order_replacement_hysteresis_ticks` ticks below
    /// the best bid. Only first-leg bids use this; second-leg bids rest at their cap by design.
    pub outside_passive_band: bool,
}

/// The structured, logged outcome for one resting bid.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReplacementDecision {
    pub policy: ReplacementPolicy,
    /// True when the decision was recorded but not applied.
    pub shadow: bool,
    pub condition_id: String,
    pub leg: Leg,
    pub token_id: String,
    pub existing_order_id: Option<String>,
    pub existing_price: Option<Decimal>,
    pub proposed_price: Option<Decimal>,
    pub price_diff_ticks: Option<Decimal>,
    pub tick_size: Decimal,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub spread_ticks: Option<Decimal>,
    pub existing_age_secs: i64,
    pub book_age_secs: i64,
    pub existing_post_only_valid: bool,
    pub proposed_post_only_valid: Option<bool>,
    pub existing_economics_ok: bool,
    pub proposed_economics_ok: Option<bool>,
    pub existing_remaining: Decimal,
    pub existing_filled: Decimal,
    pub proposed_shares: Decimal,
    pub queue_ahead: Option<Decimal>,
    pub material_threshold_ticks: Decimal,
    pub cooldown_applies: bool,
    pub cooldown_remaining_secs: i64,
    pub oscillating: bool,
    pub outcome: ReplacementOutcome,
    pub reason: String,
    /// `preserved` when the existing order keeps its place, `lost` when it is removed.
    pub queue_priority: String,
    /// What the other policy decided on the same observation (shadow comparison).
    #[serde(default)]
    pub counterfactual: Option<ReplacementOutcome>,
}

fn direction(from: Decimal, to: Decimal) -> i8 {
    if to > from {
        1
    } else if to < from {
        -1
    } else {
        0
    }
}

pub fn decide(
    input: &ReplacementInput,
    settings: &ReplacementSettings,
    condition_id: &str,
    leg: Leg,
    token_id: &str,
) -> ReplacementDecision {
    // Tick metadata is never assumed. Without a valid tick the book cannot be measured in
    // ticks, so the bid is treated like a book without a valid bid/ask (cancel for safety).
    let tick_valid = super::engine::valid_tick(input.tick);
    let tick = tick_valid.unwrap_or(Decimal::ONE);
    let spread_ticks = match (input.best_bid, input.best_ask) {
        (Some(bid), Some(ask)) if ask > bid => Some(((ask - bid) / tick).round_dp(0)),
        _ => None,
    };
    let diff = input
        .proposed_price
        .map(|p| ((p - input.existing_price).abs() / tick).round_dp(0));
    let material = settings.material_ticks(spread_ticks);
    let age = (input.now - input.existing_placed_ts).max(0);
    let cooldown_remaining = (settings.min_age_secs - age).max(0);
    let new_direction = input
        .proposed_price
        .map(|p| direction(input.existing_price, p))
        .unwrap_or(0);
    let recently_repriced = input.last_reprice_ts > 0
        && settings.oscillation_window_secs > 0
        && input.now - input.last_reprice_ts < settings.oscillation_window_secs;
    let oscillating = recently_repriced
        && input.last_direction != 0
        && new_direction != 0
        && new_direction != input.last_direction;
    let proposed_valid = input.proposed_price.is_some()
        && input.proposed_post_only_valid == Some(true)
        && input.proposed_economics_ok == Some(true);
    let book_valid = spread_ticks.is_some() && tick_valid.is_some();
    let leg_cooldown = input.last_reprice_ts > 0
        && settings.reprice_cooldown_secs > 0
        && input.now - input.last_reprice_ts < settings.reprice_cooldown_secs;
    let reprice_capped = settings.max_reprices_per_hour > 0
        && input.reprices_in_window >= settings.max_reprices_per_hour;

    let (outcome, reason, cooldown_applies) = if !book_valid {
        (
            ReplacementOutcome::CancelForSafety,
            if tick_valid.is_none() {
                "book has no valid tick metadata: cancel resting bid".to_string()
            } else {
                "book has no valid bid/ask: cancel resting bid".to_string()
            },
            false,
        )
    } else if !input.existing_post_only_valid {
        (
            ReplacementOutcome::CancelForSafety,
            "existing bid is at or through the ask: no longer post-only".to_string(),
            false,
        )
    } else if !input.existing_economics_ok {
        // A corrective replace still respects the leg's reprice cooldown and hourly cap;
        // when either blocks it the uneconomic bid is cancelled, never held.
        if proposed_valid
            && diff.is_some_and(|d| d > Decimal::ZERO)
            && !leg_cooldown
            && !reprice_capped
        {
            (
                ReplacementOutcome::ReplaceOrder,
                format!(
                    "existing bid fails economics ({}); valid proposed bid replaces it",
                    input.existing_economics_detail
                ),
                false,
            )
        } else {
            let blocked = if proposed_valid && (leg_cooldown || reprice_capped) {
                " (replacement blocked by reprice cooldown/cap)"
            } else {
                ""
            };
            (
                ReplacementOutcome::CancelForSafety,
                format!(
                    "existing bid fails economics: {}{blocked}",
                    input.existing_economics_detail
                ),
                false,
            )
        }
    } else if input.proposed_price.is_none() && input.outside_passive_band {
        // The strategy has no quote for this leg and the bid is further from the touch than it
        // would ever be placed: nothing supports it any more. Confirm for `confirm_secs` (a
        // target that vanishes for one tick does not cancel), then cancel. Bids inside the
        // passive band keep the pre-existing no-churn behaviour below.
        let missing = input
            .proposed_missing_reason
            .as_deref()
            .unwrap_or("not computed");
        let waited = input.now - input.no_target_since.unwrap_or(input.now);
        if waited >= settings.confirm_secs {
            (
                ReplacementOutcome::CancelForSafety,
                format!(
                    "no proposed quote for {waited}s ({missing}) and the bid is outside the passive band: cancel"
                ),
                false,
            )
        } else {
            (
                ReplacementOutcome::WaitForBetterEvidence,
                format!(
                    "no proposed quote ({missing}) and the bid is outside the passive band: confirming for {}s before cancel",
                    settings.confirm_secs
                ),
                false,
            )
        }
    } else if input.proposed_price.is_none() {
        (
            ReplacementOutcome::KeepExisting,
            format!(
                "no proposed quote ({}); existing bid is post-only and economically acceptable",
                input
                    .proposed_missing_reason
                    .as_deref()
                    .unwrap_or("not computed")
            ),
            false,
        )
    } else if !proposed_valid {
        let why = if input.proposed_post_only_valid != Some(true) {
            "proposed bid is not post-only valid"
        } else {
            "proposed bid fails economics"
        };
        (
            ReplacementOutcome::KeepExisting,
            format!("{why}; existing bid kept instead of cancel-and-fail"),
            false,
        )
    } else if input.strategy_hold && diff != Some(Decimal::ZERO) {
        (
            ReplacementOutcome::KeepExisting,
            "strategy hold rule (hold_competitive_bid / min_order_life_secs) keeps the post-only bid"
                .to_string(),
            false,
        )
    } else if diff == Some(Decimal::ZERO) {
        (
            ReplacementOutcome::KeepExisting,
            "proposed price equals the existing price".to_string(),
            false,
        )
    } else if diff.is_some_and(|d| d < material) {
        (
            ReplacementOutcome::KeepExisting,
            format!(
                "move of {} ticks is below the material threshold of {material} ticks",
                diff.unwrap_or_default()
            ),
            false,
        )
    } else if age < settings.min_age_secs {
        (
            ReplacementOutcome::WaitForBetterEvidence,
            format!(
                "replacement cooldown: order is {age}s old, minimum {}s",
                settings.min_age_secs
            ),
            true,
        )
    } else if oscillating && diff.is_some_and(|d| d < material + settings.hysteresis_ticks) {
        (
            ReplacementOutcome::WaitForBetterEvidence,
            format!(
                "oscillating quote: reversing the last reprice needs {} ticks",
                material + settings.hysteresis_ticks
            ),
            false,
        )
    } else if leg_cooldown {
        (
            ReplacementOutcome::WaitForBetterEvidence,
            "reprice cooldown on this market leg".to_string(),
            true,
        )
    } else if reprice_capped {
        (
            ReplacementOutcome::WaitForBetterEvidence,
            "max reprices per market reached in the rolling hour".to_string(),
            false,
        )
    } else if settings.confirm_secs > 0
        && input.now - input.candidate_since.unwrap_or(input.now) < settings.confirm_secs
    {
        (
            ReplacementOutcome::WaitForBetterEvidence,
            format!(
                "material move of {} ticks not yet persistent: needs {}s in the same direction",
                diff.unwrap_or_default(),
                settings.confirm_secs
            ),
            false,
        )
    } else {
        (
            ReplacementOutcome::ReplaceOrder,
            format!(
                "material move of {} ticks (threshold {material}) to a valid post-only bid",
                diff.unwrap_or_default()
            ),
            false,
        )
    };
    ReplacementDecision {
        policy: ReplacementPolicy::Smart,
        shadow: false,
        condition_id: condition_id.to_string(),
        leg,
        token_id: token_id.to_string(),
        existing_order_id: Some(input.existing_order_id.clone()),
        existing_price: Some(input.existing_price),
        proposed_price: input.proposed_price,
        price_diff_ticks: diff,
        tick_size: tick,
        best_bid: input.best_bid,
        best_ask: input.best_ask,
        spread_ticks,
        existing_age_secs: age,
        book_age_secs: input.book_age_secs,
        existing_post_only_valid: input.existing_post_only_valid,
        proposed_post_only_valid: input.proposed_post_only_valid,
        existing_economics_ok: input.existing_economics_ok,
        proposed_economics_ok: input.proposed_economics_ok,
        existing_remaining: input.existing_remaining,
        existing_filled: input.existing_filled,
        proposed_shares: input.proposed_shares,
        queue_ahead: input.queue_ahead,
        material_threshold_ticks: material,
        cooldown_applies,
        cooldown_remaining_secs: if cooldown_applies {
            cooldown_remaining
        } else {
            0
        },
        oscillating,
        queue_priority: if outcome.removes_existing() {
            "lost".into()
        } else {
            "preserved".into()
        },
        outcome,
        reason,
        counterfactual: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::paper_10k;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn settings() -> ReplacementSettings {
        ReplacementSettings::from_config(&paper_10k())
    }

    /// A valid 0.40 bid on a 0.40/0.43 book (0.01 tick), 300 s old.
    fn base(proposed: Option<&str>) -> ReplacementInput {
        ReplacementInput {
            now: 10_000,
            existing_order_id: "o1".into(),
            existing_price: d("0.40"),
            existing_remaining: d("50"),
            existing_filled: Decimal::ZERO,
            existing_placed_ts: 9_700,
            queue_ahead: Some(d("100")),
            tick: d("0.01"),
            best_bid: Some(d("0.40")),
            best_ask: Some(d("0.43")),
            book_age_secs: 2,
            existing_post_only_valid: true,
            existing_economics_ok: true,
            existing_economics_detail: "ok".into(),
            proposed_price: proposed.map(d),
            proposed_missing_reason: proposed.is_none().then(|| "no post-only price".into()),
            proposed_post_only_valid: proposed.map(|_| true),
            proposed_economics_ok: proposed.map(|_| true),
            proposed_shares: d("50"),
            last_reprice_ts: 0,
            last_direction: 0,
            reprices_in_window: 0,
            strategy_hold: false,
            candidate_since: Some(0),
            no_target_since: None,
            outside_passive_band: false,
        }
    }

    #[test]
    fn no_target_inside_the_passive_band_keeps_the_bid() {
        let mut i = base(None);
        i.no_target_since = Some(1_000);
        let out = run(&i);
        assert_eq!(out.outcome, ReplacementOutcome::KeepExisting);
    }

    #[test]
    fn no_target_outside_the_band_waits_then_cancels() {
        let mut i = base(None);
        i.outside_passive_band = true;
        // First observation without a target: confirm before acting.
        i.no_target_since = Some(i.now);
        assert_eq!(run(&i).outcome, ReplacementOutcome::WaitForBetterEvidence);
        // Still missing after the confirmation window: cancel, never held indefinitely.
        i.no_target_since = Some(i.now - settings().confirm_secs);
        let out = run(&i);
        assert_eq!(out.outcome, ReplacementOutcome::CancelForSafety);
        assert!(
            out.reason.contains("outside the passive band"),
            "{}",
            out.reason
        );
    }

    #[test]
    fn a_target_that_reappears_resets_nothing_and_never_cancels_inside_the_band() {
        // A proposal exists again: the no-target rule does not apply even outside the band.
        let mut i = base(Some("0.40"));
        i.outside_passive_band = true;
        i.no_target_since = Some(1);
        assert_eq!(run(&i).outcome, ReplacementOutcome::KeepExisting);
    }

    #[test]
    fn missing_or_invalid_tick_metadata_cancels_for_safety_instead_of_assuming_a_cent() {
        for tick in ["0", "-0.01", "0.003", "0.5"] {
            let mut i = base(Some("0.40"));
            i.tick = d(tick);
            let out = run(&i);
            assert_eq!(
                out.outcome,
                ReplacementOutcome::CancelForSafety,
                "tick {tick}"
            );
            assert!(out.reason.contains("tick metadata"), "{}", out.reason);
        }
    }

    fn run(input: &ReplacementInput) -> ReplacementDecision {
        decide(input, &settings(), "c1", Leg::Yes, "yes-token")
    }

    #[test]
    fn a_one_observation_move_waits_for_persistence() {
        let mut i = base(Some("0.37"));
        i.candidate_since = None;
        let first = run(&i);
        assert_eq!(first.outcome, ReplacementOutcome::WaitForBetterEvidence);
        assert!(first.reason.contains("not yet persistent"));
        i.candidate_since = Some(i.now - 30);
        assert_eq!(run(&i).outcome, ReplacementOutcome::WaitForBetterEvidence);
        i.candidate_since = Some(i.now - 45);
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn strategy_hold_keeps_a_lower_target_but_never_a_cross() {
        let mut i = base(Some("0.37"));
        i.strategy_hold = true;
        let d1 = run(&i);
        assert_eq!(d1.outcome, ReplacementOutcome::KeepExisting);
        assert!(d1.reason.contains("strategy hold"));
        i.best_ask = Some(d("0.40"));
        i.existing_post_only_valid = false;
        assert_eq!(run(&i).outcome, ReplacementOutcome::CancelForSafety);
    }

    #[test]
    fn defaults_are_the_documented_ones() {
        let s = settings();
        assert_eq!(s.min_ticks, Decimal::from(2));
        assert_eq!(s.spread_fraction, d("0.5"));
        assert_eq!(s.min_age_secs, 120);
        assert_eq!(s.hysteresis_ticks, Decimal::from(2));
        assert_eq!(s.oscillation_window_secs, 900);
        assert!(validate(&paper_10k()).is_ok());
    }

    #[test]
    fn identical_price_keeps_and_preserves_the_queue() {
        let r = run(&base(Some("0.40")));
        assert_eq!(r.outcome, ReplacementOutcome::KeepExisting);
        assert_eq!(r.queue_priority, "preserved");
        assert_eq!(r.price_diff_ticks, Some(Decimal::ZERO));
    }

    #[test]
    fn one_tick_move_keeps() {
        let r = run(&base(Some("0.41")));
        assert_eq!(r.outcome, ReplacementOutcome::KeepExisting);
        assert_eq!(r.material_threshold_ticks, Decimal::from(2));
    }

    #[test]
    fn material_move_replaces_when_everything_passes() {
        let r = run(&base(Some("0.42")));
        assert_eq!(r.outcome, ReplacementOutcome::ReplaceOrder);
        assert_eq!(r.queue_priority, "lost");
    }

    #[test]
    fn cooldown_waits_then_allows() {
        let mut i = base(Some("0.42"));
        i.existing_placed_ts = i.now - 30;
        let r = run(&i);
        assert_eq!(r.outcome, ReplacementOutcome::WaitForBetterEvidence);
        assert!(r.cooldown_applies);
        assert_eq!(r.cooldown_remaining_secs, 90);
        i.existing_placed_ts = i.now - 120;
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn oscillation_needs_extra_ticks() {
        let mut i = base(Some("0.38"));
        i.last_reprice_ts = i.now - 200;
        i.last_direction = 1;
        let r = run(&i);
        assert!(r.oscillating);
        assert_eq!(r.outcome, ReplacementOutcome::WaitForBetterEvidence);
        i.proposed_price = Some(d("0.36"));
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
        // Outside the window it is not an oscillation.
        i.proposed_price = Some(d("0.38"));
        i.last_reprice_ts = i.now - 1_000;
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn no_proposed_quote_keeps_a_valid_bid() {
        let r = run(&base(None));
        assert_eq!(r.outcome, ReplacementOutcome::KeepExisting);
        assert!(r.reason.contains("no post-only price"));
    }

    #[test]
    fn crossing_the_ask_cancels_even_inside_the_cooldown() {
        let mut i = base(None);
        i.existing_placed_ts = i.now - 5;
        i.existing_post_only_valid = false;
        let r = run(&i);
        assert_eq!(r.outcome, ReplacementOutcome::CancelForSafety);
        assert!(!r.cooldown_applies);
    }

    #[test]
    fn a_book_without_a_valid_spread_cancels() {
        let mut i = base(Some("0.40"));
        i.best_ask = None;
        assert_eq!(run(&i).outcome, ReplacementOutcome::CancelForSafety);
        let mut i = base(Some("0.40"));
        i.best_ask = Some(d("0.40"));
        assert_eq!(run(&i).outcome, ReplacementOutcome::CancelForSafety);
    }

    #[test]
    fn failed_economics_cancels_or_replaces_with_a_valid_bid() {
        let mut i = base(None);
        i.existing_economics_ok = false;
        assert_eq!(run(&i).outcome, ReplacementOutcome::CancelForSafety);
        i.proposed_price = Some(d("0.39"));
        i.proposed_post_only_valid = Some(true);
        i.proposed_economics_ok = Some(true);
        i.existing_placed_ts = i.now - 1;
        // Mandatory: no cooldown, no materiality threshold.
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn an_invalid_proposed_bid_never_triggers_cancel_and_fail() {
        let mut i = base(Some("0.45"));
        i.proposed_post_only_valid = Some(false);
        assert_eq!(run(&i).outcome, ReplacementOutcome::KeepExisting);
        let mut i = base(Some("0.45"));
        i.proposed_economics_ok = Some(false);
        assert_eq!(run(&i).outcome, ReplacementOutcome::KeepExisting);
    }

    #[test]
    fn wide_spread_raises_the_threshold_on_fine_ticks() {
        // 0.001-tick book, 25-tick spread: shading moves of 10 ticks are noise.
        let mut i = base(Some("0.079"));
        i.tick = d("0.001");
        i.existing_price = d("0.089");
        i.best_bid = Some(d("0.089"));
        i.best_ask = Some(d("0.114"));
        let r = run(&i);
        assert_eq!(r.material_threshold_ticks, Decimal::from(13));
        assert_eq!(r.outcome, ReplacementOutcome::KeepExisting);
        i.proposed_price = Some(d("0.103"));
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn narrow_low_priced_book_uses_the_tick_floor() {
        // 0.01-tick book at 0.04/0.06: two ticks is material.
        let mut i = base(Some("0.03"));
        i.existing_price = d("0.04");
        i.best_bid = Some(d("0.04"));
        i.best_ask = Some(d("0.06"));
        assert_eq!(run(&i).outcome, ReplacementOutcome::KeepExisting);
        i.proposed_price = Some(d("0.02"));
        assert_eq!(run(&i).material_threshold_ticks, Decimal::from(2));
        assert_eq!(run(&i).outcome, ReplacementOutcome::ReplaceOrder);
    }

    #[test]
    fn reprice_cap_and_leg_cooldown_wait() {
        let mut i = base(Some("0.42"));
        i.reprices_in_window = 12;
        assert_eq!(run(&i).outcome, ReplacementOutcome::WaitForBetterEvidence);
        let mut i = base(Some("0.42"));
        i.last_reprice_ts = i.now - 10;
        i.last_direction = 1;
        assert_eq!(run(&i).outcome, ReplacementOutcome::WaitForBetterEvidence);
    }

    #[test]
    fn invalid_values_are_rejected_and_clamped() {
        let mut cfg = paper_10k();
        cfg.order_replacement_min_ticks = Decimal::ZERO;
        assert!(validate(&cfg).is_err());
        assert_eq!(
            ReplacementSettings::from_config(&cfg).min_ticks,
            Decimal::from(2)
        );
        let mut cfg = paper_10k();
        cfg.order_replacement_spread_fraction = d("1.5");
        assert!(validate(&cfg).is_err());
        assert_eq!(
            ReplacementSettings::from_config(&cfg).spread_fraction,
            Decimal::ONE
        );
        let mut cfg = paper_10k();
        cfg.order_replacement_min_age_secs = 86_400;
        assert!(validate(&cfg).is_err());
        assert_eq!(
            ReplacementSettings::from_config(&cfg).min_age_secs,
            MAX_MIN_AGE_SECS
        );
        let mut cfg = paper_10k();
        cfg.order_replacement_hysteresis_ticks = d("-1");
        assert!(validate(&cfg).is_err());
    }
}
