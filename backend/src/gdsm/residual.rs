//! Records of the residual decisions of earlier strategy versions, and two helpers on
//! unpaired inventory.
//!
//! The residual policies themselves (manual review, controlled unwind, the adaptive
//! sell / buy / hold scorer, residual review) were removed with the merge-first strategy
//! on 2026-12-18. What is held is now decided by the exit engine (`hybrid_exit.rs`). The
//! types stay because stored states and history rows contain them.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{dec, Book, Inventory, Leg};

fn zero() -> Decimal {
    Decimal::ZERO
}

fn min_d(a: Decimal, b: Decimal) -> Decimal {
    if a < b {
        a
    } else {
        b
    }
}

/// The residual policy a stored evaluation was made under (history only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResidualPolicy {
    WaitForSecondLeg,
    ControlledUnwind,
    #[default]
    ManualReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidualAction {
    ContinueWaiting,
    QuoteSecondLeg,
    /// Sell some or all of the unpaired first leg into the bid, including a justified loss.
    SellFirstLeg,
    PartialUnwind,
    FullUnwind,
    RequireManualReview,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ResidualEvaluation {
    pub condition_id: String,
    pub event_group: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_avg: Decimal,
    pub no_avg: Decimal,
    pub executable_bid_yes: Option<Decimal>,
    pub executable_ask_yes: Option<Decimal>,
    pub executable_bid_no: Option<Decimal>,
    pub executable_ask_no: Option<Decimal>,
    pub missing_leg: Option<String>,
    pub missing_leg_ask: Option<Decimal>,
    pub max_second_leg_price: Option<Decimal>,
    pub estimated_pair_cost: Option<Decimal>,
    pub expected_merge_proceeds: Option<Decimal>,
    pub expected_pair_profit: Option<Decimal>,
    pub unwind_shares: Decimal,
    pub estimated_unwind_proceeds: Option<Decimal>,
    pub estimated_unwind_pnl: Option<Decimal>,
    pub remaining_capital_at_risk: Decimal,
    pub secs_since_first_fill: Option<i64>,
    pub secs_since_last_fill: Option<i64>,
    pub residual_age_secs: Option<i64>,
    pub policy: ResidualPolicy,
    pub action: ResidualAction,
    pub rejection_reason: String,
    pub ts: i64,
    /// `hold` | `sell` | `buy_second_leg`. Present on every evaluation, including holds.
    #[serde(default)]
    pub decision: String,
    /// Why the other two actions were not taken.
    #[serde(default)]
    pub rejected: Vec<String>,
    /// Fill-sim mode used as the management profile when `adaptive_unpaired` is on.
    #[serde(default)]
    pub sim_mode: String,
    #[serde(default)]
    pub sell_roi: Option<String>,
    /// Hint for the next review. The paper tick still re-reads the book every cycle.
    #[serde(default)]
    pub next_review_secs: i64,
}

impl ResidualPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitForSecondLeg => "wait_for_second_leg",
            Self::ControlledUnwind => "controlled_unwind",
            Self::ManualReview => "manual_review",
        }
    }
}

/// A stored evaluation as an earlier release wrote it, for tests of history handling.
#[cfg(test)]
pub fn stored_evaluation(inv: &Inventory, ts: i64) -> ResidualEvaluation {
    ResidualEvaluation {
        condition_id: inv.condition_id.clone(),
        event_group: inv.event_group.clone(),
        yes_shares: inv.yes_shares,
        no_shares: inv.no_shares,
        yes_avg: inv.avg(Leg::Yes),
        no_avg: inv.avg(Leg::No),
        executable_bid_yes: None,
        executable_ask_yes: None,
        executable_bid_no: None,
        executable_ask_no: None,
        missing_leg: None,
        missing_leg_ask: None,
        max_second_leg_price: None,
        estimated_pair_cost: None,
        expected_merge_proceeds: None,
        expected_pair_profit: None,
        unwind_shares: zero(),
        estimated_unwind_proceeds: None,
        estimated_unwind_pnl: None,
        remaining_capital_at_risk: inv.yes_cost + inv.no_cost,
        secs_since_first_fill: None,
        secs_since_last_fill: None,
        residual_age_secs: None,
        policy: ResidualPolicy::WaitForSecondLeg,
        action: ResidualAction::ContinueWaiting,
        rejection_reason: "stored by an earlier release".into(),
        ts,
        decision: "hold".into(),
        rejected: vec![],
        sim_mode: String::new(),
        sell_roi: None,
        next_review_secs: 0,
    }
}

pub fn heavy_leg(inv: &Inventory) -> Option<Leg> {
    let eps = dec("0.0000001");
    let uy = inv.unpaired(Leg::Yes);
    let un = inv.unpaired(Leg::No);
    if uy > eps && un <= eps {
        Some(Leg::Yes)
    } else if un > eps && uy <= eps {
        Some(Leg::No)
    } else if uy > un && uy > eps {
        Some(Leg::Yes)
    } else if un > uy && un > eps {
        Some(Leg::No)
    } else {
        None
    }
}

/// Executable bid-side VWAP for `shares`. None if the visible book cannot fill.
pub fn bid_side_vwap(book: &Book, shares: Decimal) -> Option<Decimal> {
    if shares <= zero() {
        return None;
    }
    let mut left = shares;
    let mut proceeds = zero();
    let mut levels = book.bids.clone();
    levels.sort_by(|a, b| b.price.cmp(&a.price));
    for level in levels {
        if level.size <= zero() || level.price <= zero() {
            continue;
        }
        let take = min_d(left, level.size);
        proceeds += take * level.price;
        left -= take;
        if left <= dec("0.0000001") {
            return Some(proceeds / shares);
        }
    }
    None
}
