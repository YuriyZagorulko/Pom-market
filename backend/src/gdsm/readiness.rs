//! Execution-readiness diagnostics distinct from discovery / strategy eligibility.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    buy_on_tick, pair_ok, post_only_bid, GdsmConfig, MarketSnap, Regime, RestingPairEconomics,
};
use super::feasibility::assess_simultaneous_entry;
use super::selection::codes;
use super::selection::{classify_tape, TapeQuality};

fn zero() -> Decimal {
    Decimal::ZERO
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatus {
    DiscoveryEligible,
    StrategyEligible,
    ExecutionReady,
    TemporarilyUnavailable,
    Rejected,
}

impl ReadinessStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DiscoveryEligible => "discovery_eligible",
            Self::StrategyEligible => "strategy_eligible",
            Self::ExecutionReady => "execution_ready",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::Rejected => "rejected",
        }
    }

    pub fn is_structural(self) -> bool {
        matches!(self, Self::Rejected)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExecutionReadiness {
    pub status: ReadinessStatus,
    pub structural: bool,
    pub yes_post_only: Option<Decimal>,
    pub no_post_only: Option<Decimal>,
    pub pair_ok: bool,
    pub both_legs_quoteable: bool,
    pub depth_ok: bool,
    pub tape_quality: String,
    pub reason_codes: Vec<String>,
    pub summary: String,
}

pub fn assess_execution_readiness(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    econ: &RestingPairEconomics,
    screen_failed: bool,
    meta_rejected: bool,
) -> ExecutionReadiness {
    let mut codes_out = Vec::new();
    if meta_rejected {
        return ExecutionReadiness {
            status: ReadinessStatus::Rejected,
            structural: true,
            yes_post_only: econ.yes_bid,
            no_post_only: econ.no_bid,
            pair_ok: econ.pair_ok,
            both_legs_quoteable: false,
            depth_ok: false,
            tape_quality: "absent".into(),
            reason_codes: vec![codes::META_INVALID.into()],
            summary: "Structurally rejected at metadata".into(),
        };
    }
    let flow = (snap.signed_flow.abs() / Decimal::from(1000)).min(Decimal::new(1, 2));
    let yes_po = post_only_bid(&snap.yes, Regime::Quiet, zero(), flow)
        .and_then(|px| buy_on_tick(&snap.yes, px));
    let no_po = post_only_bid(&snap.no, Regime::Quiet, zero(), flow)
        .and_then(|px| buy_on_tick(&snap.no, px));
    let both = yes_po.is_some() && no_po.is_some();
    let depth_ok = snap.yes.bid_depth_usd() >= cfg.min_depth_usd
        && snap.no.bid_depth_usd() >= cfg.min_depth_usd;
    let tape = classify_tape(snap, econ);
    let tape_s = match tape {
        TapeQuality::Absent => "absent",
        TapeQuality::Partial => "partial",
        TapeQuality::DualConfirmed => "dual_confirmed",
    }
    .to_string();

    if screen_failed {
        codes_out.push(codes::SCREEN_FAILED.into());
        return ExecutionReadiness {
            status: ReadinessStatus::TemporarilyUnavailable,
            structural: false,
            yes_post_only: yes_po,
            no_post_only: no_po,
            pair_ok: econ.pair_ok,
            both_legs_quoteable: both,
            depth_ok,
            tape_quality: tape_s,
            reason_codes: codes_out,
            summary: "Book quality failed screen (spread/depth/staleness); temporary".into(),
        };
    }
    if !both {
        codes_out.push(codes::ECON_NO_POST_ONLY.into());
        return ExecutionReadiness {
            status: ReadinessStatus::TemporarilyUnavailable,
            structural: false,
            yes_post_only: yes_po,
            no_post_only: no_po,
            pair_ok: false,
            both_legs_quoteable: false,
            depth_ok,
            tape_quality: tape_s,
            reason_codes: codes_out,
            summary: "Post-only price unavailable on one or both legs".into(),
        };
    }
    let yes = yes_po.unwrap();
    let no = no_po.unwrap();
    if !pair_ok(cfg, yes, no) {
        codes_out.push(codes::ECON_PAIR_FAIL.into());
        return ExecutionReadiness {
            status: ReadinessStatus::TemporarilyUnavailable,
            structural: false,
            yes_post_only: yes_po,
            no_post_only: no_po,
            pair_ok: false,
            both_legs_quoteable: true,
            depth_ok,
            tape_quality: tape_s,
            reason_codes: codes_out,
            summary: "Pair economics fail at current post-only bids".into(),
        };
    }
    let clip = (cfg.max_clip_usd / yes.min(no)).floor();
    let sim = assess_simultaneous_entry(snap, cfg, yes, no, clip);
    if !sim.feasible {
        codes_out.push(sim.code.to_string());
        let temporary = !matches!(
            sim.code,
            "pair_not_ok" | "no_second_leg_cap" | "missing_avg"
        );
        return ExecutionReadiness {
            status: if temporary {
                ReadinessStatus::TemporarilyUnavailable
            } else {
                ReadinessStatus::Rejected
            },
            structural: !temporary,
            yes_post_only: yes_po,
            no_post_only: no_po,
            pair_ok: true,
            both_legs_quoteable: true,
            depth_ok,
            tape_quality: tape_s,
            reason_codes: codes_out,
            summary: sim.detail,
        };
    }
    if !depth_ok {
        return ExecutionReadiness {
            status: ReadinessStatus::TemporarilyUnavailable,
            structural: false,
            yes_post_only: yes_po,
            no_post_only: no_po,
            pair_ok: true,
            both_legs_quoteable: true,
            depth_ok: false,
            tape_quality: tape_s,
            reason_codes: vec!["insufficient_depth".into()],
            summary: "Visible depth below min_depth_usd".into(),
        };
    }
    ExecutionReadiness {
        status: ReadinessStatus::ExecutionReady,
        structural: false,
        yes_post_only: yes_po,
        no_post_only: no_po,
        pair_ok: true,
        both_legs_quoteable: true,
        depth_ok: true,
        tape_quality: tape_s,
        reason_codes: vec![],
        summary: "Both legs have executable post-only bids and pair economics pass".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{dec, paper_10k, resting_pair_economics, EngineState, Regime};
    use crate::gdsm::selection::fixtures::{rejected_thin_snap, rich_snap};

    #[test]
    fn ready_market_is_execution_ready() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = rich_snap(now);
        let state = EngineState::new(dec("10000"));
        let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
        let r = assess_execution_readiness(&snap, &cfg, &econ, false, false);
        assert_eq!(r.status, ReadinessStatus::ExecutionReady);
        assert!(r.both_legs_quoteable);
        assert!(r.pair_ok);
    }

    #[test]
    fn thin_book_is_temporary_or_screen() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = rejected_thin_snap(now);
        let state = EngineState::new(dec("10000"));
        let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
        let r = assess_execution_readiness(&snap, &cfg, &econ, true, false);
        assert_eq!(r.status, ReadinessStatus::TemporarilyUnavailable);
        assert!(!r.structural);
    }

    #[test]
    fn meta_reject_is_structural() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = rich_snap(now);
        let state = EngineState::new(dec("10000"));
        let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
        let r = assess_execution_readiness(&snap, &cfg, &econ, false, true);
        assert_eq!(r.status, ReadinessStatus::Rejected);
        assert!(r.structural);
    }
}
