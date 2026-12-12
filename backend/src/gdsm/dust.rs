//! Residual dust policy (2026-12-12).
//!
//! A one-sided residual is *dust* when completing it would need fewer shares of the missing leg
//! than any order can carry:
//!
//! * the engine sizes every order in whole shares (`(clip / limit).floor()`, `budget.floor()`),
//!   so a residual under one share can never be completed by this engine; and
//! * the venue refuses orders under its `min_order_size` (CLOB book field, 5 shares on the
//!   markets traded so far), when the worker has read it (`EngineState::venue_min_order`).
//!
//! Dust is a classification, never an accounting change: the shares, their cost and the capital
//! they hold stay exactly where they are (`Inventory`, `Capital::invested`). Dust is never paired,
//! merged or settled by this module, so it cannot create pairs or merge proceeds. It only stops
//! the engine from chasing a completion it cannot place, and lets the hold-first episode count as
//! completed instead of staying open forever. Dust still counts as a position for universe
//! removal and rotation (`rotation::has_position`): nothing here frees a market that holds shares.
//! It does not take a market slot (`gdsm::slots::occupies_slot`, 2026-12-12).

use rust_decimal::Decimal;

use super::engine::{EngineState, Leg};

/// Every GDSM order is a whole number of shares.
pub const ENGINE_MIN_ORDER_SHARES: Decimal = Decimal::ONE;

fn eps() -> Decimal {
    Decimal::new(1, 7)
}

/// Key of `EngineState::venue_min_order`.
pub fn leg_key(condition_id: &str, leg: Leg) -> String {
    match leg {
        Leg::Yes => format!("{condition_id}:yes"),
        Leg::No => format!("{condition_id}:no"),
    }
}

/// Smallest order, in shares, that can buy `leg` of this market: the venue minimum when the
/// worker has read one, never less than the engine's whole-share granularity.
pub fn min_tradable_shares(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    let venue = state
        .venue_min_order
        .get(&leg_key(condition_id, leg))
        .copied()
        .filter(|v| *v > Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    venue.max(ENGINE_MIN_ORDER_SHARES)
}

/// A positive quantity below the smallest tradable order.
pub fn is_dust(shares: Decimal, min_tradable: Decimal) -> bool {
    shares > eps() && shares + eps() < min_tradable
}

/// The market's one-sided excess when it is dust: `(held leg, excess shares, minimum order of
/// the missing leg)`. `None` when the market is flat, balanced, or the excess is tradable.
pub fn residual_dust(state: &EngineState, condition_id: &str) -> Option<(Leg, Decimal, Decimal)> {
    let inv = state.markets.get(condition_id)?;
    let held = if inv.unpaired(Leg::Yes) > eps() {
        Leg::Yes
    } else if inv.unpaired(Leg::No) > eps() {
        Leg::No
    } else {
        return None;
    };
    let excess = inv.unpaired(held);
    let min = min_tradable_shares(state, condition_id, held.other());
    is_dust(excess, min).then_some((held, excess, min))
}

/// True when buying `leg` on this market would only complete a dust residual of the other leg.
pub fn completes_only_dust(state: &EngineState, condition_id: &str, leg: Leg) -> bool {
    residual_dust(state, condition_id).is_some_and(|(held, _, _)| held == leg.other())
}

#[cfg(test)]
#[path = "dust_tests.rs"]
mod tests;
