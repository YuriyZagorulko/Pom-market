//! Per-market inventory phases. No phase depends on how long a position has been held.

use rust_decimal::Decimal;

use super::engine::{
    dec, has_inventory, inventory_excess_leg, one_sided_missing_leg, EngineState, GdsmConfig,
    Inventory, InventoryPhase, Leg, MarketSnap, OrderSide,
};

fn zero() -> Decimal {
    Decimal::ZERO
}

pub fn sync_inventory_phases(state: &mut EngineState, cfg: &GdsmConfig, now: i64) {
    let ids: Vec<String> = state.markets.keys().cloned().collect();
    for cid in ids {
        let Some(inv) = state.markets.get(&cid) else {
            continue;
        };
        let started = inv.first_fill_ts.or(inv.unpaired_since);
        let age = started.map(|t| (now - t).max(0));
        let review =
            age.is_some_and(|a| a >= cfg.second_leg_review_secs && a < cfg.second_leg_window_secs);
        let next = derive_phase(inv, cfg, now, state);
        if let Some(inv) = state.markets.get_mut(&cid) {
            inv.phase = next;
            if review {
                inv.capital_review = true;
            }
        }
    }
}

fn derive_phase(
    inv: &Inventory,
    cfg: &GdsmConfig,
    now: i64,
    state: &EngineState,
) -> InventoryPhase {
    let yes = inv.yes_shares;
    let no = inv.no_shares;
    let live_buy = state
        .orders
        .iter()
        .any(|o| o.condition_id == inv.condition_id && o.side == OrderSide::Buy && o.live());
    let selling = state
        .orders
        .iter()
        .any(|o| o.condition_id == inv.condition_id && o.side == OrderSide::Sell && o.live());
    if !has_inventory(yes) && !has_inventory(no) {
        if inv.phase == InventoryPhase::ResidualClosed {
            return InventoryPhase::ResidualClosed;
        }
        if inv.phase == InventoryPhase::Merged {
            return InventoryPhase::Merged;
        }
        if live_buy {
            return InventoryPhase::FirstLegPending;
        }
        return InventoryPhase::Flat;
    }
    let paired = inv.paired();
    let unpaired_cost = inv.unpaired_cost();
    if paired > dec("0.0000001") && unpaired_cost <= dec("0.01") {
        return InventoryPhase::PairedMergeEligible;
    }
    if unpaired_cost <= dec("0.0000001") {
        return InventoryPhase::Normal;
    }
    if inv.phase == InventoryPhase::ResidualClosed {
        return InventoryPhase::ResidualClosed;
    }
    // No timeout and no unwind phase: a position that an earlier strategy version parked in
    // ManualResidual / Unwind* / ResidualReview goes back to seeking its second leg, and
    // the exit engine decides what is sold, merged or held.
    let _ = (cfg, now, selling);
    let missing = one_sided_missing_leg(inv, Leg::Yes) || one_sided_missing_leg(inv, Leg::No);
    let second_live = inventory_excess_leg(inv).is_some_and(|heavy| {
        state.orders.iter().any(|o| {
            o.condition_id == inv.condition_id
                && o.leg == heavy.other()
                && o.side == OrderSide::Buy
                && o.live()
        })
    });
    if missing && second_live {
        InventoryPhase::SecondLegPending
    } else {
        InventoryPhase::SecondLegCompletion
    }
}

pub fn market_blocks_new_first_leg(phase: InventoryPhase) -> bool {
    phase.blocks_new_first_leg()
}

pub fn market_blocks_heavy_leg_buy(phase: InventoryPhase, leg: Leg, inv: &Inventory) -> bool {
    // An operator-closed residual takes no more of its heavy leg.
    if phase == InventoryPhase::ResidualClosed {
        if let Some(excess) = inventory_excess_leg(inv) {
            return leg == excess;
        }
    }
    false
}

/// Shares an open sell already claims on one leg: the remaining size of every live ask.
/// A cancelled ask claims nothing, so the shares are free again once its cancel is effective.
pub fn shares_committed_to_sells(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    state
        .orders
        .iter()
        .filter(|o| {
            o.condition_id == condition_id && o.leg == leg && o.side == OrderSide::Sell && o.live()
        })
        .map(|o| o.remaining())
        .fold(zero(), |a, b| a + b)
}

/// Second-leg resting bid is below cap while ask is materially above cap — skip stale churn.
pub fn hold_stale_unfillable_second_leg(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    inv: &Inventory,
    leg: Leg,
    order_limit: Decimal,
) -> bool {
    if !one_sided_missing_leg(inv, leg) {
        return false;
    }
    let avg_other = inv.avg(leg.other());
    let Some(max_cap) = super::engine::max_second_leg_price(cfg, avg_other) else {
        return true;
    };
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let Some(ask) = book.best_ask().map(|l| l.price) else {
        return false;
    };
    if ask <= max_cap {
        return false;
    }
    order_limit <= max_cap + book.tick_size
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{paper_10k, EngineState, Inventory};

    fn one_sided(phase: InventoryPhase) -> EngineState {
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("40");
        inv.unpaired_since = Some(1_000);
        inv.first_fill_ts = Some(1_000);
        inv.phase = phase;
        state.markets.insert("c1".into(), inv);
        state
    }

    /// Time held never changes what the strategy does with a position: there is no
    /// timeout, review or unwind phase, however long the leg has been unpaired.
    #[test]
    fn an_unpaired_position_never_times_out_of_second_leg_completion() {
        let cfg = paper_10k();
        let mut state = one_sided(InventoryPhase::SecondLegCompletion);
        for age in [60, 48 * 3600 + 1, 400 * 86_400] {
            sync_inventory_phases(&mut state, &cfg, 1_000 + age);
            assert_eq!(
                state.markets["c1"].phase,
                InventoryPhase::SecondLegCompletion,
                "age {age}"
            );
        }
    }

    /// A state stored by an earlier version in a removed phase is brought back.
    #[test]
    fn removed_phases_of_a_stored_state_return_to_second_leg_completion() {
        let cfg = paper_10k();
        for phase in [
            InventoryPhase::ManualResidual,
            InventoryPhase::UnwindRequired,
            InventoryPhase::UnwindInProgress,
            InventoryPhase::ResidualWaiting,
            InventoryPhase::ResidualReview,
        ] {
            let mut state = one_sided(phase);
            sync_inventory_phases(&mut state, &cfg, 2_000);
            assert_eq!(
                state.markets["c1"].phase,
                InventoryPhase::SecondLegCompletion,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn an_operator_closed_residual_stays_closed_and_blocks_its_heavy_leg() {
        let cfg = paper_10k();
        let mut state = one_sided(InventoryPhase::ResidualClosed);
        sync_inventory_phases(&mut state, &cfg, 2_000);
        let inv = &state.markets["c1"];
        assert_eq!(inv.phase, InventoryPhase::ResidualClosed);
        assert!(market_blocks_heavy_leg_buy(inv.phase, Leg::No, inv));
        assert!(!market_blocks_heavy_leg_buy(inv.phase, Leg::Yes, inv));
    }

    #[test]
    fn the_capital_review_flag_is_raised_without_changing_the_phase() {
        let cfg = paper_10k();
        let mut state = one_sided(InventoryPhase::SecondLegCompletion);
        sync_inventory_phases(&mut state, &cfg, 1_000 + cfg.second_leg_review_secs + 1);
        let inv = &state.markets["c1"];
        assert!(inv.capital_review);
        assert_eq!(inv.phase, InventoryPhase::SecondLegCompletion);
    }
}
