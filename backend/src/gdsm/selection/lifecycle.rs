//! Automatic universe planning after a selection scan (pure + store apply).

use serde::Serialize;
use uuid::Uuid;

use super::super::engine::EngineState;
use super::super::store::ListedMarket;
use super::codes;
use super::evaluate::CandidateEvaluation;
use super::score::Tier;
use super::universe::check_universe_remove_safe;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PlannedAdd {
    pub condition_id: String,
    pub tier: Tier,
    pub score: Option<u32>,
    pub skip_reason: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PlannedRemove {
    pub condition_id: String,
    pub reason: &'static str,
    pub execute: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct LifecyclePlan {
    pub adds: Vec<PlannedAdd>,
    pub removes: Vec<PlannedRemove>,
}

/// Stricter than UI `universe_add`: tier, tape, pair economics, caps.
pub fn auto_add_eligible(ev: &CandidateEvaluation) -> Option<&'static str> {
    auto_add_eligible_for(ev, false)
}

/// `admit_partial_tape_first_leg` lets a passive first leg in when the tape is partial,
/// the score meets Good, and that leg's own book is executable. It does not admit a
/// simultaneous pair and does not waive absent tape or failed executable liquidity.
pub fn auto_add_eligible_for(
    ev: &CandidateEvaluation,
    admit_partial_tape_first_leg: bool,
) -> Option<&'static str> {
    if ev.hard_reject {
        return Some("hard_reject");
    }
    if ev.in_universe {
        return Some("duplicate");
    }
    if admit_partial_tape_first_leg && partial_tape_first_leg_admissible(ev) {
        return None;
    }
    if !matches!(ev.tier, Tier::Excellent | Tier::Good) {
        return Some("tier_not_auto");
    }
    if !ev.pair_ok {
        return Some("pair_not_ok");
    }
    if !ev.execution_qualified {
        return Some("execution_not_qualified");
    }
    if ev.tape_quality != "dual_confirmed" {
        return Some("tape_not_dual_confirmed");
    }
    if ev.reason_codes.iter().any(|c| {
        c == codes::DATA_TAPE_MISSING
            || c == codes::DATA_TAPE_PARTIAL
            || c == codes::TIER_CAPPED_DATA
    }) {
        return Some("tape_quality_codes");
    }
    if !ev.universe_add.can_add {
        return Some("universe_cap");
    }
    None
}

fn partial_tape_first_leg_admissible(ev: &CandidateEvaluation) -> bool {
    if ev.hard_reject || ev.in_universe || ev.mandatory_data_missing {
        return false;
    }
    if ev.tape_quality != "partial" {
        return false;
    }
    if !ev.execution_qualified || !ev.first_leg_only_executable {
        return false;
    }
    if ev.reason_codes.iter().any(|c| c == codes::DATA_TAPE_MISSING) {
        return false;
    }
    if ev.score.unwrap_or(0) < super::score::default_thresholds().good {
        return false;
    }
    ev.universe_add.can_add
}

pub fn plan_lifecycle(
    candidates: &[CandidateEvaluation],
    universe: &[ListedMarket],
    engine: &EngineState,
    max_adds: u32,
) -> LifecyclePlan {
    plan_lifecycle_with(candidates, universe, engine, max_adds, false)
}

pub fn plan_lifecycle_with(
    candidates: &[CandidateEvaluation],
    universe: &[ListedMarket],
    engine: &EngineState,
    max_adds: u32,
    admit_partial_tape_first_leg: bool,
) -> LifecyclePlan {
    let mut ranked: Vec<&CandidateEvaluation> = candidates.iter().collect();
    ranked.sort_by(|a, b| {
        b.score
            .unwrap_or(0)
            .cmp(&a.score.unwrap_or(0))
            .then_with(|| a.condition_id.cmp(&b.condition_id))
    });

    let mut adds = Vec::new();
    let mut adds_left = max_adds;
    for ev in ranked {
        if let Some(skip) = auto_add_eligible_for(ev, admit_partial_tape_first_leg) {
            adds.push(PlannedAdd {
                condition_id: ev.condition_id.clone(),
                tier: ev.tier,
                score: ev.score,
                skip_reason: Some(skip),
            });
            continue;
        }
        if adds_left > 0 {
            adds_left -= 1;
            adds.push(PlannedAdd {
                condition_id: ev.condition_id.clone(),
                tier: ev.tier,
                score: ev.score,
                skip_reason: None,
            });
        } else {
            adds.push(PlannedAdd {
                condition_id: ev.condition_id.clone(),
                tier: ev.tier,
                score: ev.score,
                skip_reason: Some("max_adds_per_scan"),
            });
        }
    }

    let mut removes = Vec::new();
    for market in universe {
        if !market.closed {
            continue;
        }
        // A closed market leaves only when nothing at all is left on it (2026-12-12): no
        // position (dust included), no live order (a cancel in its grace is live), no replace.
        let safe = check_universe_remove_safe(&market.condition_id, engine);
        if safe.safe_to_remove
            && super::super::rotation::removal_blocker(engine, &market.condition_id).is_none()
        {
            removes.push(PlannedRemove {
                condition_id: market.condition_id.clone(),
                reason: "market_closed_safe",
                execute: true,
            });
        } else {
            removes.push(PlannedRemove {
                condition_id: market.condition_id.clone(),
                reason: "closed_but_not_safe",
                execute: false,
            });
        }
    }

    LifecyclePlan { adds, removes }
}

pub fn decision_idempotency_key(
    strategy_id: Uuid,
    run_id: Uuid,
    action: &str,
    condition: &str,
) -> String {
    format!("gdsm-sel:{strategy_id}:{run_id}:{action}:{condition}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::selection::evaluate::{evaluate_candidate, EvaluateInput};
    use crate::gdsm::selection::fixtures::{
        moderate_snap, pair_fail_snap, rejected_thin_snap, rich_snap, rich_snap_no_tape,
        rich_snap_partial_tape,
    };
    use crate::gdsm::selection::score::{cap_tier_for_tape, TapeQuality, Tier};
    use crate::gdsm::{pair_ok, paper_10k, EngineState, ListedMarket};
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn listed(snap: &crate::gdsm::MarketSnap) -> ListedMarket {
        ListedMarket {
            condition_id: snap.condition_id.clone(),
            event_group: snap.event_group.clone(),
            title: snap.title.clone(),
            yes_token: snap.yes_token.clone(),
            no_token: snap.no_token.clone(),
            end_ts: snap.end_ts,
            tags: snap.tags.clone(),
            neg_risk: snap.neg_risk,
            closed: snap.closed,
        }
    }

    fn eval(snap: &crate::gdsm::MarketSnap, now: i64) -> CandidateEvaluation {
        let cfg = paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        evaluate_candidate(EvaluateInput {
            market: &listed(snap),
            snap: Some(snap),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &[],
            now,
        })
    }

    #[test]
    fn excellent_eligible_good_plan() {
        let now = 1_700_000_000i64;
        let ex = eval(&rich_snap(now), now);
        assert_eq!(ex.tape_quality, "dual_confirmed");
        assert!(auto_add_eligible(&ex).is_none());

        let plan = plan_lifecycle(
            &[ex],
            &[],
            &EngineState::new(rust_decimal::Decimal::from(10_000)),
            3,
        );
        assert!(plan.adds.iter().any(|a| a.skip_reason.is_none()));
    }

    #[test]
    fn moderate_and_rejected_not_auto_added() {
        let now = 1_700_000_000i64;
        let md = eval(&moderate_snap(now), now);
        assert_eq!(auto_add_eligible(&md), Some("tier_not_auto"));
        let rj = eval(&rejected_thin_snap(now), now);
        assert!(auto_add_eligible(&rj).is_some());
    }

    #[test]
    fn quality_tier_without_execution_is_not_auto_added() {
        let now = 1_700_000_000i64;
        let mut closing = crate::gdsm::selection::fixtures::skewed_execution_infeasible_snap(now);
        // Exactly 7 days passes the metadata horizon and fails the opening horizon (`<=`).
        closing.end_ts = now + 7 * 86_400;
        let ev = eval(&closing, now);
        // Resting bids can look cheap and the tier can be good. A market that closes inside
        // the 7-day opening horizon is still not an entry.
        assert!(ev.pair_ok, "skewed books pass pair_ok at resting bids");
        assert!(
            matches!(ev.tier, Tier::Excellent | Tier::Good | Tier::Moderate),
            "quality tier: {:?}",
            ev.tier
        );
        assert!(!ev.execution_qualified, "{}", ev.execution_detail);
        assert!(
            ev.execution_codes.iter().any(|c| c.starts_with("exec_")),
            "{:?}",
            ev.execution_codes
        );
        assert_eq!(
            auto_add_eligible(&ev),
            Some("execution_not_qualified"),
            "a market that cannot complete a pair must not be auto-added"
        );
    }

    #[test]
    fn empty_tape_not_auto_added() {
        let now = 1_700_000_000i64;
        let ev = eval(&rich_snap_no_tape(now), now);
        assert_eq!(ev.tape_quality, "absent");
        assert!(auto_add_eligible(&ev).is_some());
        assert!(matches!(
            auto_add_eligible(&ev),
            Some("tape_not_dual_confirmed") | Some("tier_not_auto")
        ));
    }

    #[test]
    fn good_tier_still_requires_dual_confirmed_tape() {
        let now = 1_700_000_000i64;
        let mut ev = eval(&rich_snap(now), now);
        use crate::gdsm::selection::score::Tier;
        ev.tier = Tier::Good;
        assert_eq!(ev.tape_quality, "dual_confirmed");
        assert!(auto_add_eligible(&ev).is_none());
        ev.tape_quality = "partial".into();
        assert_eq!(auto_add_eligible(&ev), Some("tape_not_dual_confirmed"));
    }

    #[test]
    fn admission_still_requires_good_or_excellent_dual_tape_and_pair_economics() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        assert_eq!(cfg.max_pair_cost, Decimal::from_str("0.98").unwrap());
        assert_eq!(cfg.min_net_edge, Decimal::from_str("0.01").unwrap());
        assert!(pair_ok(
            &cfg,
            Decimal::from_str("0.40").unwrap(),
            Decimal::from_str("0.52").unwrap()
        ));
        assert!(!pair_ok(
            &cfg,
            Decimal::from_str("0.50").unwrap(),
            Decimal::from_str("0.50").unwrap()
        ));

        let excellent = eval(&rich_snap(now), now);
        assert!(matches!(excellent.tier, Tier::Excellent | Tier::Good));
        assert_eq!(excellent.tape_quality, "dual_confirmed");
        assert!(excellent.pair_ok);
        assert!(auto_add_eligible(&excellent).is_none());

        let partial = eval(&rich_snap_partial_tape(now), now);
        assert_ne!(partial.tape_quality, "dual_confirmed");
        assert!(auto_add_eligible(&partial).is_some());
        assert_eq!(
            cap_tier_for_tape(Tier::Excellent, TapeQuality::Partial).0,
            Tier::Moderate
        );
        assert_eq!(
            cap_tier_for_tape(Tier::Good, TapeQuality::Absent).0,
            Tier::Moderate
        );
        assert_eq!(
            cap_tier_for_tape(Tier::Excellent, TapeQuality::DualConfirmed).0,
            Tier::Excellent
        );

        let pair = eval(&pair_fail_snap(now), now);
        assert!(!pair.pair_ok);
        assert!(auto_add_eligible(&pair).is_some());

        let state = EngineState::new(Decimal::from(10_000));
        let market = listed(&rich_snap(now));
        let verdict = crate::gdsm::check_universe_add(
            &market,
            &rich_snap(now),
            &cfg,
            &state,
            std::slice::from_ref(&market),
        );
        assert!(!verdict.can_add);
        assert!(verdict
            .reason_codes
            .iter()
            .any(|c| c == super::codes::UNIVERSE_DUPLICATE));
    }

    #[test]
    fn partial_tape_first_leg_stays_out_unless_the_strategy_opts_in() {
        let now = 1_700_000_000i64;
        let ev = eval(&rich_snap_partial_tape(now), now);
        assert_eq!(ev.tape_quality, "partial");
        assert!(ev.score.unwrap_or(0) >= 65, "score {:?}", ev.score);
        assert!(ev.execution_qualified, "{}", ev.execution_detail);
        assert!(ev.first_leg_only_executable);
        assert!(ev.universe_add.can_add, "{:?}", ev.universe_add.reason_codes);
        assert_eq!(auto_add_eligible(&ev), Some("tier_not_auto"));
        assert!(auto_add_eligible_for(&ev, true).is_none());

        let mut cheap = ev.clone();
        cheap.score = Some(64);
        assert_eq!(
            auto_add_eligible_for(&cheap, true),
            Some("tier_not_auto")
        );

        let mut absent = eval(&rich_snap_no_tape(now), now);
        absent.score = Some(80);
        absent.execution_qualified = true;
        absent.first_leg_only_executable = true;
        assert_eq!(absent.tape_quality, "absent");
        assert!(auto_add_eligible_for(&absent, true).is_some());

        let mut illiquid = ev.clone();
        illiquid.execution_qualified = false;
        illiquid.first_leg_only_executable = false;
        assert_eq!(
            auto_add_eligible_for(&illiquid, true),
            Some("tier_not_auto")
        );
    }

    #[test]
    fn partial_tape_opt_in_admits_two_independent_markets_in_one_scan() {
        let now = 1_700_000_000i64;
        let mut a = eval(&rich_snap_partial_tape(now), now);
        let mut b = a.clone();
        b.condition_id = "cond-partial-tape-b".into();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let blocked = plan_lifecycle(&[a.clone(), b.clone()], &[], &state, 8);
        assert!(blocked.adds.iter().all(|add| add.skip_reason.is_some()));
        let plan = plan_lifecycle_with(&[a, b], &[], &state, 8, true);
        let admitted: Vec<_> = plan
            .adds
            .iter()
            .filter(|add| add.skip_reason.is_none())
            .map(|add| add.condition_id.as_str())
            .collect();
        assert_eq!(admitted.len(), 2, "{admitted:?}");
    }

    #[test]
    fn remove_only_when_closed_and_safe() {
        let mut m = listed(&rich_snap(1_700_000_000));
        m.closed = false;
        let plan = plan_lifecycle(
            &[],
            &[m],
            &EngineState::new(rust_decimal::Decimal::from(10_000)),
            1,
        );
        assert!(plan.removes.is_empty());
    }

    #[test]
    fn one_scan_removes_only_the_closed_market_and_keeps_other_orders() {
        use crate::gdsm::{
            release_orders_for_market, Leg, OrderSide, OrderStatus, RestingOrder, TimeInForce,
        };
        use rust_decimal::Decimal;

        let mut closed = listed(&rich_snap(1_700_000_000));
        closed.condition_id = "closed-market".into();
        closed.closed = true;
        let mut state = EngineState::new(Decimal::from(10_000));
        for condition in ["kept-a", "kept-b", "kept-c"] {
            for leg in [Leg::Yes, Leg::No] {
                state.orders.push(RestingOrder {
                    id: format!("{condition}-{leg:?}"),
                    condition_id: condition.into(),
                    leg,
                    side: OrderSide::Buy,
                    limit: Decimal::from_str("0.35").unwrap(),
                    original_shares: Decimal::from(100),
                    reserved_usd: Decimal::from(35),
                    status: OrderStatus::Open,
                    placed_ts: 1_700_000_000,
                    time_in_force: TimeInForce::Gtc,
                    ..Default::default()
                });
            }
        }
        state.capital.available -= Decimal::from(210);
        state.capital.reserved += Decimal::from(210);
        let plan = plan_lifecycle_with(&[], &[closed], &state, 0, true);
        let executing: Vec<_> = plan
            .removes
            .iter()
            .filter(|remove| remove.execute)
            .map(|remove| remove.condition_id.clone())
            .collect();
        assert_eq!(executing, vec!["closed-market".to_string()]);
        for condition in executing {
            release_orders_for_market(&mut state, &condition).unwrap();
        }
        assert_eq!(
            state
                .orders
                .iter()
                .filter(|order| order.live())
                .count(),
            6
        );
        assert!(state.capital.identity_ok());
    }
}
