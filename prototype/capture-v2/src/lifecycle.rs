//! Two-leg inventory accounting for a simulated passive strategy.
//!
//! This is not the GDSM engine. Fills passed in here are simulated and stay
//! labeled that way. Unpaired inventory is not erased by a completed pair.

use rust_decimal::Decimal;

use crate::execution::{Evidence, SimFill};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inventory {
    pub bankroll: Decimal,
    pub reserved: Decimal,
    pub invested: Decimal,
    pub yes: Decimal,
    pub no: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub merged_shares: Decimal,
    pub realized: Decimal,
    pub fees: Decimal,
    pub simulated_fills: u64,
}

impl Inventory {
    pub fn new(bankroll: Decimal) -> Self {
        Self {
            bankroll,
            reserved: Decimal::ZERO,
            invested: Decimal::ZERO,
            yes: Decimal::ZERO,
            no: Decimal::ZERO,
            yes_cost: Decimal::ZERO,
            no_cost: Decimal::ZERO,
            merged_shares: Decimal::ZERO,
            realized: Decimal::ZERO,
            fees: Decimal::ZERO,
            simulated_fills: 0,
        }
    }

    pub fn unpaired(&self) -> Decimal {
        (self.yes - self.no).abs()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leg {
    Yes,
    No,
}

pub fn reserve(inventory: &mut Inventory, usd: Decimal) -> Result<(), String> {
    if usd < Decimal::ZERO {
        return Err("reserve must be non-negative".into());
    }
    if inventory.bankroll < usd {
        return Err("insufficient bankroll".into());
    }
    inventory.bankroll -= usd;
    inventory.reserved += usd;
    Ok(())
}

pub fn release(inventory: &mut Inventory, usd: Decimal) {
    let usd = usd.min(inventory.reserved);
    inventory.reserved -= usd;
    inventory.bankroll += usd;
}

/// Apply a simulator fill. Rejects a fill that is not marked simulated.
pub fn apply_fill(inventory: &mut Inventory, leg: Leg, fill: &SimFill) -> Result<(), String> {
    if !fill.simulated {
        return Err("refusing to book a fill that is not marked simulated".into());
    }
    if fill.evidence == Evidence::ConfirmedSourceEvidence {
        return Err("hypothetical fill cannot be confirmed source evidence".into());
    }
    let cost = fill.shares * fill.price;
    if inventory.reserved < cost {
        return Err("reserved capital does not cover the fill".into());
    }
    inventory.reserved -= cost;
    inventory.invested += cost;
    inventory.fees += Decimal::ZERO;
    inventory.simulated_fills += 1;
    match leg {
        Leg::Yes => {
            inventory.yes += fill.shares;
            inventory.yes_cost += cost;
        }
        Leg::No => {
            inventory.no += fill.shares;
            inventory.no_cost += cost;
        }
    }
    Ok(())
}

pub fn pair_cost(inventory: &Inventory) -> Option<Decimal> {
    let paired = inventory.yes.min(inventory.no);
    if paired == Decimal::ZERO {
        return None;
    }
    let yes_avg = inventory.yes_cost / inventory.yes;
    let no_avg = inventory.no_cost / inventory.no;
    Some(yes_avg + no_avg)
}

/// Merge `min(yes, no)` when the average pair cost is within `max_pair_cost`.
/// Collateral returned is 1 per merged share. Unpaired shares stay.
pub fn merge(inventory: &mut Inventory, max_pair_cost: Decimal) -> Result<Decimal, String> {
    let paired = inventory.yes.min(inventory.no);
    if paired == Decimal::ZERO {
        return Err("nothing to merge".into());
    }
    let cost = pair_cost(inventory).ok_or("missing pair cost")?;
    if cost > max_pair_cost {
        return Err(format!("pair cost {cost} is above {max_pair_cost}"));
    }
    let yes_avg = inventory.yes_cost / inventory.yes;
    let no_avg = inventory.no_cost / inventory.no;
    let removed_cost = (yes_avg + no_avg) * paired;
    inventory.yes -= paired;
    inventory.no -= paired;
    inventory.yes_cost -= yes_avg * paired;
    inventory.no_cost -= no_avg * paired;
    inventory.invested -= removed_cost;
    inventory.merged_shares += paired;
    let pnl = paired - removed_cost;
    inventory.realized += pnl;
    inventory.bankroll += paired;
    Ok(pnl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{Evidence, SimFill};
    use rust_decimal::Decimal;

    fn dec(text: &str) -> Decimal {
        Decimal::from_str_exact(text).unwrap()
    }

    fn fill(shares: &str, price: &str) -> SimFill {
        SimFill {
            shares: dec(shares),
            price: dec(price),
            at_us: 1,
            evidence: Evidence::StrongExecutionEvidence,
            simulated: true,
        }
    }

    #[test]
    fn a_completed_pair_leaves_the_unpaired_leg_in_place() {
        let mut inventory = Inventory::new(dec("100"));
        reserve(&mut inventory, dec("40")).unwrap();
        apply_fill(&mut inventory, Leg::Yes, &fill("10", "0.40")).unwrap();
        apply_fill(&mut inventory, Leg::No, &fill("4", "0.50")).unwrap();
        assert_eq!(inventory.unpaired(), dec("6"));
        let pnl = merge(&mut inventory, dec("0.98")).unwrap();
        assert_eq!(pnl, dec("0.40"));
        assert_eq!(inventory.yes, dec("6"));
        assert_eq!(inventory.no, Decimal::ZERO);
        assert_eq!(inventory.merged_shares, dec("4"));
        assert_eq!(inventory.unpaired(), dec("6"));
        assert!(inventory.yes_cost > Decimal::ZERO);
    }

    #[test]
    fn an_unmarked_fill_is_rejected() {
        let mut inventory = Inventory::new(dec("10"));
        reserve(&mut inventory, dec("5")).unwrap();
        let mut row = fill("1", "0.40");
        row.simulated = false;
        assert!(apply_fill(&mut inventory, Leg::Yes, &row).is_err());
        assert_eq!(inventory.yes, Decimal::ZERO);
    }
}
