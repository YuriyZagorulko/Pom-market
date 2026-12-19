//! Market slot occupancy (2026-12-12): one definition of "this market takes one of the
//! `max_concurrent_markets` slots", shared by the engine (`place_leg`), the universe check
//! (`selection::check_universe_add`) and discovery admission (`selection::incremental`).
//!
//! Before this module the engine counted markets with shares or a live order, while discovery
//! counted every universe entry. A resolved market, a dust residual below the minimum order, and
//! a market that never quoted all filled a discovery slot forever (16 engine-active markets, 20
//! universe entries, 550 qualifying candidates refused on 2026-12-11/12).
//!
//! A market **occupies a slot** when it still needs trading attention:
//!
//! * it is not confirmed closed or resolved (`EngineState::closed_markets`,
//!   `resolved_markets`): nothing can be traded there any more; and
//! * it has a live order (open, partial, or a cancel still in its delay or late-print grace),
//!   or a queued replace, or
//! * it holds shares that the engine can still act on: a matched pair (merge pending) or a
//!   one-sided excess that is not dust (`dust::residual_dust`).
//!
//! Nothing here changes accounting. Shares, costs, fills, merges, resolution valuation and the
//! journal stay exactly where they are; a market that no longer occupies a slot simply stops
//! counting against the cap. A dust or resolved market keeps its universe entry (it holds a
//! position, so `rotation::removal_blocker` keeps it), its marks and its history.
//!
//! Discovery adds a bounded **reservation**: a universe market with no position, no order and
//! no replace that was admitted (or last active) less than [`IDLE_SLOT_RELEASE_SECS`] ago keeps
//! its slot, so a just-admitted market is not counted free before the paper tick has had time to
//! place its first leg. Once a market has been idle that long it is released from the universe
//! (`selection::idle_release`, automatic selection only) and cannot be re-admitted for
//! [`IDLE_READMIT_COOLDOWN_SECS`]. The engine never needs the reservation: it only ever places
//! orders on universe markets, and it refuses a new market once [`occupied_count`] reaches the
//! cap, so the cap holds for both counts.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde::Serialize;

use super::engine::EngineState;

/// A universe market with no position, order or replace for this long is released.
pub const IDLE_SLOT_RELEASE_SECS: i64 = 2 * 3600;
/// A released idle market is not re-admitted before this much time has passed.
pub const IDLE_READMIT_COOLDOWN_SECS: i64 = 24 * 3600;

fn eps() -> Decimal {
    Decimal::new(1, 7)
}

fn closed_or_resolved(state: &EngineState, condition_id: &str) -> bool {
    state.closed_markets.contains_key(condition_id)
        || state.resolved_markets.contains_key(condition_id)
}

fn has_live_order(state: &EngineState, condition_id: &str) -> bool {
    // A waiting position may keep its take-profit ask resting without taking a slot.
    let waiting = super::maker_quote::is_waiting(state, condition_id);
    state.orders.iter().any(|o| {
        o.live()
            && o.condition_id == condition_id
            && !(waiting && o.side == super::engine::OrderSide::Sell)
    })
}

fn has_pending_replace(state: &EngineState, condition_id: &str) -> bool {
    state
        .pending_replaces
        .iter()
        .any(|p| p.condition_id == condition_id)
}

/// Shares the engine can still act on: a matched pair waiting for its merge, or a one-sided
/// excess large enough to be completed. Dust and a flat market are not.
pub fn position_needs_trading(state: &EngineState, condition_id: &str) -> bool {
    let Some(inv) = state.markets.get(condition_id) else {
        return false;
    };
    if inv.yes_shares <= eps() && inv.no_shares <= eps() {
        return false;
    }
    if inv.paired() > eps() {
        return true;
    }
    // A waiting position is watched and counted in every exposure limit, but it needs no
    // trading until an exit becomes profitable (`maker_quote::update_waiting`).
    if super::maker_quote::is_waiting(state, condition_id) {
        return false;
    }
    super::dust::residual_dust(state, condition_id).is_none()
}

/// Whether this market takes one of the `max_concurrent_markets` slots.
pub fn occupies_slot(state: &EngineState, condition_id: &str) -> bool {
    if closed_or_resolved(state, condition_id) {
        return false;
    }
    has_live_order(state, condition_id)
        || has_pending_replace(state, condition_id)
        || position_needs_trading(state, condition_id)
}

/// Every market that occupies a slot (inventory, live orders and queued replaces are all looked
/// at, so a market missing from one of them is still counted).
pub fn occupied_markets(state: &EngineState) -> BTreeSet<String> {
    let ids = state
        .markets
        .keys()
        .filter(|id| position_needs_trading(state, id))
        .chain(
            state
                .orders
                .iter()
                .filter(|o| {
                    o.live()
                        && !(o.side == super::engine::OrderSide::Sell
                            && super::maker_quote::is_waiting(state, &o.condition_id))
                })
                .map(|o| &o.condition_id),
        )
        .chain(state.pending_replaces.iter().map(|p| &p.condition_id));
    ids.filter(|id| !closed_or_resolved(state, id))
        .cloned()
        .collect()
}

pub fn occupied_count(state: &EngineState) -> usize {
    occupied_markets(state).len()
}

/// Latest time anything happened on the market: an order placed, updated or cancelled, a fill
/// or a merge.
pub fn last_activity(state: &EngineState, condition_id: &str) -> Option<i64> {
    let orders = state
        .orders
        .iter()
        .filter(|o| o.condition_id == condition_id)
        .flat_map(|o| [Some(o.placed_ts), Some(o.updated_at), o.cancel_effective_ts])
        .flatten();
    let fills = state
        .fills
        .iter()
        .filter(|f| f.condition_id == condition_id)
        .map(|f| f.ts);
    let merges = state
        .merges
        .iter()
        .filter(|m| m.condition_id == condition_id)
        .map(|m| m.ts);
    orders.chain(fills).chain(merges).max()
}

/// A market that holds nothing at all: no slot, no shares (dust included), no hold-first or
/// unpaired record, no live order, no replace, not draining and not closed. Only such a market
/// can be reserved or released; everything else is either occupying or a kept position.
pub fn is_empty_entry(state: &EngineState, condition_id: &str) -> bool {
    !closed_or_resolved(state, condition_id)
        && !state.rotation_draining.contains_key(condition_id)
        && !occupies_slot(state, condition_id)
        && super::rotation::removal_blocker(state, condition_id).is_none()
}

/// Start of the current idle period: the later of admission and last activity.
pub fn idle_since(
    state: &EngineState,
    condition_id: &str,
    admitted_at: Option<i64>,
) -> Option<i64> {
    match (admitted_at, last_activity(state, condition_id)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Whether an empty universe entry has been idle long enough to release. An entry with no known
/// admission time and no activity is never released (it is reserved until the selection loop
/// has recorded when it first saw it).
pub fn idle_release_due(
    state: &EngineState,
    condition_id: &str,
    admitted_at: Option<i64>,
    now: i64,
) -> bool {
    is_empty_entry(state, condition_id)
        && idle_since(state, condition_id, admitted_at)
            .is_some_and(|since| now.saturating_sub(since) >= IDLE_SLOT_RELEASE_SECS)
}

/// Slot accounting of one strategy, as discovery sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SlotUsage {
    /// Markets occupying a slot (`occupies_slot`), universe or not.
    pub occupied: Vec<String>,
    /// Empty universe entries inside their idle grace: they keep their slot.
    pub reserved: Vec<String>,
    /// Empty universe entries past their idle grace: due for release, no slot.
    pub idle_due: Vec<String>,
    /// Universe entries that hold a position needing no trading (dust, resolved or closed):
    /// kept for accounting, no slot.
    pub kept_without_slot: Vec<String>,
}

impl SlotUsage {
    /// Slots discovery treats as taken.
    pub fn used(&self) -> usize {
        self.occupied.len() + self.reserved.len()
    }

    pub fn free(&self, cap: u32) -> Option<usize> {
        (cap > 0).then(|| (cap as usize).saturating_sub(self.used()))
    }
}

pub fn slot_usage<'a>(
    state: &EngineState,
    universe: impl IntoIterator<Item = &'a str>,
    admitted_at: &BTreeMap<String, i64>,
    now: i64,
) -> SlotUsage {
    let occupied = occupied_markets(state);
    let mut usage = SlotUsage {
        occupied: occupied.iter().cloned().collect(),
        ..Default::default()
    };
    let mut seen = BTreeSet::new();
    for id in universe {
        if occupied.contains(id) || !seen.insert(id) {
            continue;
        }
        if is_empty_entry(state, id) {
            if idle_release_due(state, id, admitted_at.get(id).copied(), now) {
                usage.idle_due.push(id.to_string());
            } else {
                usage.reserved.push(id.to_string());
            }
        } else {
            usage.kept_without_slot.push(id.to_string());
        }
    }
    usage
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;
