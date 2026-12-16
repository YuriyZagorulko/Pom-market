//! Owner-wide (cross-strategy) first-leg exposure (2026-12-10).
//!
//! Every GDSM strategy keeps its own capital and its own per-strategy limits. Those limits
//! cannot see that several strategies of the same owner hold the same event: the 2026-12-10
//! retrospective found 70.6% of invested capital in two *Netanyahu out by ...* NO positions,
//! spread over four strategies that each looked diversified on their own.
//!
//! Exposure here is **first-leg exposure**: the cost of unpaired inventory plus the collateral
//! reserved by live first-leg buy orders. Paired shares are hedged (they merge for $1), and a
//! second-leg bid reduces the unpaired position it completes, so neither counts.
//!
//! The store aggregates the other running strategies of the owner (`store::apply_snaps`, under a
//! per-owner advisory lock) into a [`SharedExposure`] that the engine reads from
//! `EngineState::shared_exposure` (never persisted). The engine adds its own exposure and the
//! new order before comparing with the caps, so strategy identities and ledgers stay separate.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{EngineState, Inventory, Leg, OrderLegRole, OrderSide, RestingOrder};

/// Aggregated first-leg exposure in USD, keyed by event group and by outcome.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SharedExposure {
    /// Event group -> exposure.
    pub by_event: BTreeMap<String, Decimal>,
    /// `outcome_key(condition, leg)` -> exposure.
    pub by_outcome: BTreeMap<String, Decimal>,
    /// How many strategies contributed (other strategies only when loaded by the store).
    pub strategies: u32,
    /// Sibling strategies whose state could not be read. Non-zero blocks new first legs:
    /// unknown exposure is never treated as zero.
    #[serde(default)]
    pub unreadable: u32,
}

pub fn outcome_key(condition_id: &str, leg: Leg) -> String {
    let tag = match leg {
        Leg::Yes => "yes",
        Leg::No => "no",
    };
    format!("{condition_id}:{tag}")
}

impl SharedExposure {
    pub fn event(&self, group: &str) -> Decimal {
        self.by_event.get(group).copied().unwrap_or(Decimal::ZERO)
    }

    pub fn outcome(&self, condition_id: &str, leg: Leg) -> Decimal {
        self.by_outcome
            .get(&outcome_key(condition_id, leg))
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    fn add(&mut self, group: &str, condition_id: &str, leg: Leg, usd: Decimal) {
        if usd <= Decimal::ZERO {
            return;
        }
        *self.by_event.entry(group.to_string()).or_default() += usd;
        *self
            .by_outcome
            .entry(outcome_key(condition_id, leg))
            .or_default() += usd;
    }

    pub fn merge(&mut self, other: &SharedExposure) {
        for (k, v) in &other.by_event {
            *self.by_event.entry(k.clone()).or_default() += *v;
        }
        for (k, v) in &other.by_outcome {
            *self.by_outcome.entry(k.clone()).or_default() += *v;
        }
        self.strategies += other.strategies;
        self.unreadable += other.unreadable;
    }
}

/// First-leg exposure of one strategy, from its inventory and live orders.
///
/// `group_of` maps a condition id to its event group for orders on markets that hold no
/// inventory yet (the universe knows it; `Inventory` carries it once a market has a fill).
pub fn contribution<'a>(
    markets: impl IntoIterator<Item = &'a Inventory>,
    orders: impl IntoIterator<Item = &'a RestingOrder>,
    group_of: impl Fn(&str) -> Option<String>,
) -> SharedExposure {
    let mut out = SharedExposure {
        strategies: 1,
        ..SharedExposure::default()
    };
    let mut groups: BTreeMap<String, String> = BTreeMap::new();
    for inv in markets {
        groups.insert(inv.condition_id.clone(), inv.event_group.clone());
        for leg in [Leg::Yes, Leg::No] {
            out.add(
                &inv.event_group,
                &inv.condition_id,
                leg,
                inv.unpaired(leg) * inv.avg(leg),
            );
        }
    }
    for order in orders {
        if !order.live() || order.side != OrderSide::Buy || order.leg_role != OrderLegRole::FirstLeg
        {
            continue;
        }
        let group = groups
            .get(&order.condition_id)
            .cloned()
            .or_else(|| group_of(&order.condition_id))
            .unwrap_or_else(|| order.condition_id.clone());
        out.add(&group, &order.condition_id, order.leg, order.reserved_usd);
    }
    out
}

/// The engine's own exposure, using the step's snapshots for groups of markets without inventory.
pub fn own_exposure(
    state: &EngineState,
    extra_groups: &BTreeMap<String, String>,
) -> SharedExposure {
    contribution(state.markets.values(), state.orders.iter(), |cid| {
        extra_groups.get(cid).cloned()
    })
}

/// Result of the owner-wide check for one new first-leg order.
#[derive(Clone, Debug, PartialEq)]
pub enum SharedCheck {
    Ok,
    EventCap { projected: Decimal, cap: Decimal },
    OutcomeCap { projected: Decimal, cap: Decimal },
}

/// Would `reserve` more first-leg exposure on (`group`, `condition_id`, `leg`) break an
/// owner-wide cap? `external` is the other strategies, `own` this strategy before the order.
pub fn check(
    external: &SharedExposure,
    own: &SharedExposure,
    group: &str,
    condition_id: &str,
    leg: Leg,
    reserve: Decimal,
    event_cap: Decimal,
    outcome_cap: Decimal,
) -> SharedCheck {
    let outcome = external.outcome(condition_id, leg) + own.outcome(condition_id, leg) + reserve;
    if outcome_cap > Decimal::ZERO && outcome > outcome_cap {
        return SharedCheck::OutcomeCap {
            projected: outcome,
            cap: outcome_cap,
        };
    }
    let event = external.event(group) + own.event(group) + reserve;
    if event_cap > Decimal::ZERO && event > event_cap {
        return SharedCheck::EventCap {
            projected: event,
            cap: event_cap,
        };
    }
    SharedCheck::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{dec, OrderStatus};

    fn inv(
        cid: &str,
        group: &str,
        yes: &str,
        yes_cost: &str,
        no: &str,
        no_cost: &str,
    ) -> Inventory {
        let mut i = Inventory::new(cid, group, "t");
        i.yes_shares = dec(yes);
        i.yes_cost = dec(yes_cost);
        i.no_shares = dec(no);
        i.no_cost = dec(no_cost);
        i
    }

    fn order(
        cid: &str,
        leg: Leg,
        role: OrderLegRole,
        status: OrderStatus,
        reserved: &str,
    ) -> RestingOrder {
        RestingOrder {
            id: format!("o-{cid}-{leg:?}-{role:?}"),
            condition_id: cid.into(),
            leg,
            side: OrderSide::Buy,
            leg_role: role,
            status,
            limit: dec("0.10"),
            original_shares: dec("100"),
            reserved_usd: dec(reserved),
            ..Default::default()
        }
    }

    #[test]
    fn unpaired_cost_and_first_leg_reservations_count_paired_and_second_legs_do_not() {
        // 100 NO @ 0.07 unpaired, 50 paired YES/NO, a second-leg YES bid and a first-leg NO bid.
        let markets = vec![
            inv("c1", "netanyahu", "0", "0", "100", "7"),
            inv("c2", "other", "50", "20", "50", "28"),
        ];
        let orders = vec![
            order(
                "c1",
                Leg::Yes,
                OrderLegRole::SecondLeg,
                OrderStatus::Open,
                "40",
            ),
            order(
                "c3",
                Leg::No,
                OrderLegRole::FirstLeg,
                OrderStatus::Open,
                "10",
            ),
            order(
                "c3",
                Leg::No,
                OrderLegRole::FirstLeg,
                OrderStatus::Cancelled,
                "99",
            ),
        ];
        let out = contribution(markets.iter(), orders.iter(), |cid| {
            (cid == "c3").then(|| "netanyahu".to_string())
        });
        assert_eq!(out.outcome("c1", Leg::No), dec("7"));
        assert_eq!(out.outcome("c1", Leg::Yes), dec("0"));
        assert_eq!(out.outcome("c2", Leg::Yes), dec("0"));
        assert_eq!(out.outcome("c3", Leg::No), dec("10"));
        assert_eq!(out.event("netanyahu"), dec("17"));
        assert_eq!(out.event("other"), dec("0"));
    }

    #[test]
    fn the_same_event_held_by_other_strategies_is_not_diversification() {
        // Three other strategies each hold $1,000 of the same outcome; each one alone is far
        // under a $2,000 per-strategy cap, together they are not.
        let mut external = SharedExposure::default();
        for _ in 0..3 {
            let mut one = SharedExposure {
                strategies: 1,
                ..Default::default()
            };
            one.add("netanyahu", "c1", Leg::No, dec("1000"));
            external.merge(&one);
        }
        assert_eq!(external.strategies, 3);
        let own = SharedExposure::default();
        let blocked = check(
            &external,
            &own,
            "netanyahu",
            "c1",
            Leg::No,
            dec("40"),
            dec("3000"),
            dec("2000"),
        );
        assert_eq!(
            blocked,
            SharedCheck::OutcomeCap {
                projected: dec("3040"),
                cap: dec("2000")
            }
        );
        // The opposite outcome hedges, it is a different outcome key; the event cap still binds.
        let event = check(
            &external,
            &own,
            "netanyahu",
            "c1",
            Leg::Yes,
            dec("40"),
            dec("3000"),
            dec("2000"),
        );
        assert_eq!(
            event,
            SharedCheck::EventCap {
                projected: dec("3040"),
                cap: dec("3000")
            }
        );
        // An unrelated event is unaffected.
        assert_eq!(
            check(
                &external,
                &own,
                "other",
                "c9",
                Leg::No,
                dec("40"),
                dec("3000"),
                dec("2000")
            ),
            SharedCheck::Ok
        );
    }

    #[test]
    fn zero_cap_disables_that_dimension() {
        let mut external = SharedExposure::default();
        external.add("g", "c1", Leg::No, dec("5000"));
        let own = SharedExposure::default();
        assert_eq!(
            check(
                &external,
                &own,
                "g",
                "c1",
                Leg::No,
                dec("40"),
                dec("0"),
                dec("0")
            ),
            SharedCheck::Ok
        );
    }
}
