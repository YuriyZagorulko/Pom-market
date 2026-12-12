//! Resolved-market valuation (2026-12-12, owner-approved: valuation only, no settlement).
//!
//! When the venue's authoritative metadata (`market_closure::classify_clob_market`: `closed`,
//! not `accepting_orders`, exactly one token flagged `winner`) says a market has resolved, the
//! shares still held there are worth their redemption value: 1 per winning share, 0 per losing
//! share. Before this, such a market had no book (404), so its mark was unavailable and the
//! cost-basis equity kept carrying losing shares at cost.
//!
//! What this changes, and what it does not:
//! * The position's **mark** becomes its redemption value (`resolution_mark`), so marked
//!   equity, unrealized P&L and the drawdown curve value it correctly. Marks are reporting
//!   inputs only; no trading decision reads them.
//! * The **cash ledger** (`Capital`: available, reserved, invested, realized) is untouched. No
//!   cash moves, nothing is redeemed, no position, fill or order is deleted, and the loss is
//!   not booked as trading (realized) P&L. Original acquisition cost stays in `Inventory`.
//! * The valuation difference (`redemption_value - cost`) is reported once, as
//!   `resolution_valuation_pnl`, inside unrealized P&L and next to the cost-basis equity
//!   (`valued_equity = equity at cost + resolution_valuation_pnl`). It is computed from the
//!   current state on every read, so running it again can never count it twice.
//! * The first recognition is recorded once per market (`MarketResolution::recognised`) as the
//!   audit record; a later call for the same market is a no-op, whatever winner it carries.
//!
//! A market without a confirmed single winner (a book 404, a failed or partial metadata answer,
//! a closed market not yet resolved, a non-binary outcome) keeps its existing valuation.

use serde::{Deserialize, Serialize};

use rust_decimal::Decimal;

use super::analytics::MarketMark;
use super::engine::{dec, EngineState, Inventory, Leg};

/// What one winning share redeems for at the venue (USDC).
pub const REDEMPTION_PER_WINNING_SHARE: Decimal = Decimal::ONE;

const EPS: &str = "0.0000001";

/// A position valued at its redemption value.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct ResolutionValuation {
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub cost: Decimal,
    pub redemption_value: Decimal,
    /// `redemption_value - cost`: a valuation result, not cash and not realized P&L.
    pub valuation_pnl: Decimal,
}

/// A market the venue confirmed resolved, kept in `EngineState::resolved_markets`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarketResolution {
    pub winner: Leg,
    /// Unix seconds the resolution was first recognised.
    pub recognised_at: i64,
    pub source: String,
    /// The position and its valuation at first recognition (the one-time audit record).
    pub recognised: ResolutionValuation,
}

/// Values `inv` at redemption, for a market won by `winner`.
pub fn valuation(inv: &Inventory, winner: Leg) -> ResolutionValuation {
    let winning = match winner {
        Leg::Yes => inv.yes_shares,
        Leg::No => inv.no_shares,
    };
    let cost = inv.yes_cost + inv.no_cost;
    let redemption_value = winning * REDEMPTION_PER_WINNING_SHARE;
    ResolutionValuation {
        yes_shares: inv.yes_shares,
        no_shares: inv.no_shares,
        yes_cost: inv.yes_cost,
        no_cost: inv.no_cost,
        cost,
        redemption_value,
        valuation_pnl: redemption_value - cost,
    }
}

/// Records a confirmed resolution. Idempotent: the first record for a market stands and any
/// later call returns `false` without changing anything. The caller must have confirmed the
/// winner from authoritative metadata; nothing here infers one.
pub fn record_resolution(
    state: &mut EngineState,
    condition_id: &str,
    winner: Leg,
    source: &str,
    now: i64,
) -> bool {
    if state.resolved_markets.contains_key(condition_id) {
        return false;
    }
    let recognised = state
        .markets
        .get(condition_id)
        .map(|inv| valuation(inv, winner))
        .unwrap_or_default();
    state.resolved_markets.insert(
        condition_id.to_string(),
        MarketResolution {
            winner,
            recognised_at: now,
            source: source.to_string(),
            recognised,
        },
    );
    true
}

/// The mark of a resolved market's position: its redemption value, on every valuation basis.
pub fn resolution_mark(inv: &Inventory, winner: Leg, now: i64) -> MarketMark {
    let value = valuation(inv, winner).redemption_value;
    MarketMark {
        mid_value: Some(value),
        executable_bid_value: Some(value),
        unwind_proceeds_after_fees: Some(value),
        unavailable: false,
        ts: now,
    }
}

/// Resolved positions still held, valued now.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct ResolutionSummary {
    pub positions: u64,
    pub cost: Decimal,
    pub redemption_value: Decimal,
    pub valuation_pnl: Decimal,
}

pub fn summary(state: &EngineState) -> ResolutionSummary {
    let eps = dec(EPS);
    let mut out = ResolutionSummary::default();
    for (cid, res) in &state.resolved_markets {
        let Some(inv) = state.markets.get(cid) else {
            continue;
        };
        if inv.yes_shares <= eps && inv.no_shares <= eps {
            continue;
        }
        let v = valuation(inv, res.winner);
        out.positions += 1;
        out.cost += v.cost;
        out.redemption_value += v.redemption_value;
        out.valuation_pnl += v.valuation_pnl;
    }
    out
}

/// Cost-basis equity corrected by the resolution valuation of resolved positions.
pub fn valued_equity(state: &EngineState) -> Decimal {
    state.capital.equity() + summary(state).valuation_pnl
}

#[cfg(test)]
#[path = "resolution_tests.rs"]
mod tests;
