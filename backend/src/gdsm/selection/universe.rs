//! Read-only universe eligibility checks (no mutations).

use super::super::engine::{EngineState, GdsmConfig, MarketSnap};
use super::super::store::ListedMarket;
use super::codes;
use rust_decimal::Decimal;

#[derive(Clone, Debug, serde::Serialize)]
pub struct UniverseAddVerdict {
    pub can_add: bool,
    pub reason_codes: Vec<String>,
    pub explanations: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct UniverseRemoveVerdict {
    pub safe_to_remove: bool,
    pub reason_codes: Vec<String>,
    pub explanations: Vec<String>,
}

pub fn technical_market_cap(cfg: &GdsmConfig) -> usize {
    let hard_cap = crate::gdsm::DEFAULT_TECHNICAL_MAX_MARKETS;
    cfg.technical_max_markets
        .map_or(hard_cap, |value| (value as usize).min(hard_cap))
}

pub fn check_universe_add(
    market: &ListedMarket,
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    state: &EngineState,
    universe: &[ListedMarket],
) -> UniverseAddVerdict {
    check_universe_add_inner(market, &snap.event_group, cfg, state, universe)
}

/// Apply-time recheck without CLOB snap (uses listed `event_group` only).
pub fn check_universe_add_listed(
    market: &ListedMarket,
    cfg: &GdsmConfig,
    state: &EngineState,
    universe: &[ListedMarket],
) -> UniverseAddVerdict {
    check_universe_add_inner(market, &market.event_group, cfg, state, universe)
}

fn check_universe_add_inner(
    market: &ListedMarket,
    event_group: &str,
    cfg: &GdsmConfig,
    state: &EngineState,
    universe: &[ListedMarket],
) -> UniverseAddVerdict {
    let mut reason_codes = Vec::new();
    let mut explanations = Vec::new();
    // Same dollar caps the step will enforce: derived from the configured bankroll.
    let dynamic = crate::gdsm::exposure_limits::effective_config(cfg, state.capital.bankroll);
    let cfg = match &dynamic {
        Some((resolved, _)) => resolved,
        None => cfg,
    };

    if universe
        .iter()
        .any(|m| m.condition_id == market.condition_id)
    {
        reason_codes.push(codes::UNIVERSE_DUPLICATE.into());
        explanations.push("Market already in universe".into());
        return UniverseAddVerdict {
            can_add: false,
            reason_codes,
            explanations,
        };
    }

    // Same slot definition as the engine (`gdsm::slots`).
    let already_here = crate::gdsm::slots::occupies_slot(state, &market.condition_id);

    if !already_here && universe.len() >= technical_market_cap(cfg) {
        reason_codes.push(codes::UNIVERSE_MAX_CONCURRENT.into());
        explanations.push(format!(
            "Technical market cap {} reached",
            technical_market_cap(cfg)
        ));
    }

    if cfg.max_concurrent_markets > 0 && !already_here {
        let active = crate::gdsm::slots::occupied_count(state);
        if active >= cfg.max_concurrent_markets as usize {
            reason_codes.push(codes::UNIVERSE_MAX_CONCURRENT.into());
            explanations.push(format!(
                "Active markets {active} at cap {}",
                cfg.max_concurrent_markets
            ));
        }
    }

    let clip = cfg.max_clip_usd;
    let room_deploy = cfg.max_deployed_usd - state.capital.deployed();
    let room_cash = state.capital.available;
    let deploy_room = room_deploy.min(room_cash);
    if deploy_room + Decimal::new(1, 7) < cfg.min_clip_usd {
        reason_codes.push(codes::UNIVERSE_DEPLOY_CAPITAL.into());
        explanations.push("Deployable cash below min_clip_usd".into());
    }
    if cfg.min_clip_usd > deploy_room {
        reason_codes.push(codes::UNIVERSE_MIN_CLIP.into());
        explanations.push("Not enough room for minimum clip".into());
    }

    let pending_all: Decimal = state
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    if state.unpaired_total() + pending_all + clip > cfg.max_unpaired_total_usd {
        reason_codes.push(codes::UNIVERSE_UNPAIRED_TOTAL.into());
        explanations.push("Adding would exceed max_unpaired_total_usd".into());
    }

    let group_exposure = state.group_unpaired(event_group) + state.group_pending(event_group);
    if group_exposure + clip > cfg.max_event_group_unpaired_usd {
        reason_codes.push(codes::UNIVERSE_EVENT_GROUP.into());
        explanations.push("Event group unpaired cap".into());
    }

    UniverseAddVerdict {
        can_add: reason_codes.is_empty(),
        reason_codes,
        explanations,
    }
}

pub fn check_universe_remove_safe(
    condition_id: &str,
    state: &EngineState,
) -> UniverseRemoveVerdict {
    let mut reason_codes = Vec::new();
    let mut explanations = Vec::new();

    if state
        .orders
        .iter()
        .any(|o| o.live() && o.condition_id == condition_id)
    {
        reason_codes.push(codes::REMOVE_OPEN_ORDERS.into());
        explanations.push("Live resting orders on this market".into());
    }
    if let Some(inv) = state.markets.get(condition_id) {
        let yes = inv.yes_shares;
        let no = inv.no_shares;
        if yes > Decimal::ZERO || no > Decimal::ZERO {
            reason_codes.push(codes::REMOVE_UNPAIRED_INVENTORY.into());
            explanations.push("Inventory or an unresolved merge obligation is present".into());
        }
    }
    if state
        .pending_replaces
        .iter()
        .any(|replace| replace.condition_id == condition_id)
    {
        reason_codes.push(codes::REMOVE_OPEN_ORDERS.into());
        explanations.push("Pending replacement on this market".into());
    }
    if state
        .orders
        .iter()
        .any(|order| order.condition_id == condition_id && order.reserved_usd > Decimal::ZERO)
    {
        reason_codes.push(codes::REMOVE_OPEN_ORDERS.into());
        explanations.push("Unreleased order reservation on this market".into());
    }

    UniverseRemoveVerdict {
        safe_to_remove: reason_codes.is_empty(),
        reason_codes,
        explanations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::{paper_10k, EngineState, ListedMarket};
    use rust_decimal::Decimal;

    fn market(cid: &str) -> ListedMarket {
        ListedMarket {
            condition_id: cid.into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            end_ts: 9_999_999,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        }
    }

    #[test]
    fn older_configuration_cannot_raise_the_technical_hard_cap() {
        let mut cfg = crate::gdsm::paper_10k();
        cfg.technical_max_markets = Some(1_000);
        assert_eq!(technical_market_cap(&cfg), 200);
        cfg.technical_max_markets = Some(30);
        assert_eq!(technical_market_cap(&cfg), 30);
    }

    #[test]
    fn rejects_duplicate_universe_member() {
        let cfg = paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let universe = vec![market("c1")];
        let snap = crate::gdsm::selection::fixtures::rich_snap(1000);
        let v = check_universe_add(&market("c1"), &snap, &cfg, &state, &universe);
        assert!(!v.can_add);
        assert!(v
            .reason_codes
            .iter()
            .any(|c| c == codes::UNIVERSE_DUPLICATE));
    }

    #[test]
    fn max_concurrent_blocks_new_market() {
        let mut cfg = paper_10k();
        cfg.max_concurrent_markets = 1;
        let mut state = EngineState::new(Decimal::from(10_000));
        state.markets.insert(
            "other".into(),
            crate::gdsm::engine::Inventory::new("other", "eg", "other"),
        );
        state.markets.get_mut("other").unwrap().yes_shares = Decimal::ONE;
        let universe = vec![];
        let snap = crate::gdsm::selection::fixtures::rich_snap(1000);
        let v = check_universe_add(&market("new"), &snap, &cfg, &state, &universe);
        assert!(!v.can_add);
        assert!(v
            .reason_codes
            .iter()
            .any(|c| c == codes::UNIVERSE_MAX_CONCURRENT));
    }

    #[test]
    fn technical_cap_applies_when_configured_market_cap_is_zero() {
        let mut cfg = paper_10k();
        cfg.max_concurrent_markets = 0;
        cfg.technical_max_markets = Some(1);
        let mut state = EngineState::new(Decimal::from(10_000));
        state.markets.insert(
            "other".into(),
            crate::gdsm::engine::Inventory::new("other", "eg", "other"),
        );
        state.markets.get_mut("other").unwrap().yes_shares = Decimal::ONE;
        let snap = crate::gdsm::selection::fixtures::rich_snap(1000);
        let universe = vec![market("other")];
        let verdict = check_universe_add(&market("new"), &snap, &cfg, &state, &universe);
        assert!(!verdict.can_add);
        assert!(verdict
            .reason_codes
            .iter()
            .any(|code| code == codes::UNIVERSE_MAX_CONCURRENT));
    }

    #[test]
    fn remove_rejects_inventory_pending_replace_and_unreleased_reservation() {
        let mut state = EngineState::new(Decimal::from(10_000));
        let inventory = crate::gdsm::engine::Inventory::new("c1", "eg", "c1");
        state.markets.insert("c1".into(), inventory);
        state.markets.get_mut("c1").unwrap().yes_shares = Decimal::ONE;
        state
            .pending_replaces
            .push(crate::gdsm::engine::PendingReplace {
                condition_id: "c1".into(),
                leg: crate::gdsm::Leg::Yes,
                limit: Decimal::ONE,
                queued_ts: 1,
                target_shares: Some(Decimal::ONE),
                replaces_order_id: Some("o1".into()),
            });
        let verdict = check_universe_remove_safe("c1", &state);
        assert!(!verdict.safe_to_remove);
    }

    #[test]
    fn remove_unsafe_with_live_order() {
        let mut state = EngineState::new(Decimal::from(10_000));
        state.orders.push(crate::gdsm::engine::RestingOrder {
            id: "o1".into(),
            condition_id: "c1".into(),
            leg: crate::gdsm::Leg::Yes,
            side: crate::gdsm::OrderSide::Buy,
            limit: Decimal::ONE,
            original_shares: Decimal::ONE,
            filled_shares: Decimal::ZERO,
            reserved_usd: Decimal::ONE,
            status: crate::gdsm::OrderStatus::Open,
            placed_ts: 0,
            cancel_effective_ts: None,
            queue_ahead: None,
            queue_estimated: false,
            ..Default::default()
        });
        let v = check_universe_remove_safe("c1", &state);
        assert!(!v.safe_to_remove);
        assert!(v
            .reason_codes
            .iter()
            .any(|c| c == codes::REMOVE_OPEN_ORDERS));
    }
}
