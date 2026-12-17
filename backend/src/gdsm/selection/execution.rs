//! Execution suitability: can a *quality-qualified* market actually complete a GDSM pair?
//!
//! Market quality (tier, score, tape) answers "is this market good data and liquid enough to
//! look at". Execution suitability answers "can both legs be acquired inside pair economics" —
//! a different question, and the one that decides whether a first leg may be opened.
//!
//! This module reuses the production gates (`assess_simultaneous_entry`,
//! `assess_first_leg_only_entry`) instead of inventing parallel thresholds, so selection and
//! the engine cannot disagree about what is executable.

use serde::Serialize;

use crate::gdsm::engine::{GdsmConfig, Leg, MarketSnap, RestingPairEconomics};
use crate::gdsm::feasibility::{
    assess_first_leg_only_entry, assess_simultaneous_entry, FallbackRiskInputs,
    HYBRID_FALLBACK_EXPOSURE_LIMIT, HYBRID_FALLBACK_LIQUIDITY_FAILED,
    HYBRID_FALLBACK_RESIDUAL_RISK_FAILED,
};

use super::codes;

#[derive(Clone, Debug, Serialize)]
pub struct ExecutionSuitability {
    /// A pair (or a safe first leg) can be executed right now.
    pub executable: bool,
    /// Both legs can be quoted simultaneously inside pair economics.
    pub dual_sided: bool,
    /// A first-leg-only entry passes the Hybrid fallback gate.
    pub first_leg_only: bool,
    /// Leg the fallback would open (when `first_leg_only`).
    pub first_leg: Option<String>,
    /// Clip the assessment was priced against.
    pub clip_shares: String,
    /// Machine-readable reasons (empty when fully executable).
    pub codes: Vec<String>,
    pub detail: String,
}

impl ExecutionSuitability {
    fn blocked(detail: impl Into<String>, code: &'static str) -> Self {
        Self {
            executable: false,
            dual_sided: false,
            first_leg_only: false,
            first_leg: None,
            clip_shares: "0".into(),
            codes: vec![code.into()],
            detail: detail.into(),
        }
    }
}

/// Separate market quality from execution suitability.
///
/// `econ` is the resting-bid pair economics the tier already uses, so quality and execution
/// are evaluated on the same book snapshot.
pub fn assess_execution_suitability(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    econ: &RestingPairEconomics,
    now: i64,
) -> ExecutionSuitability {
    let (Some(yes), Some(no)) = (econ.yes_bid, econ.no_bid) else {
        return ExecutionSuitability::blocked(
            "no valid post-only bid on one or both legs",
            codes::EXEC_NO_POST_ONLY_BID,
        );
    };
    if !econ.pair_ok && !cfg.first_leg_passive_entry {
        return ExecutionSuitability::blocked(
            "resting post-only bids break pair economics",
            codes::EXEC_NO_SIMULTANEOUS_PAIR,
        );
    }
    let clip = (cfg.max_clip_usd / yes.min(no)).floor();
    let sim = assess_simultaneous_entry(snap, cfg, yes, no, clip);
    let (first, first_limit) = if yes <= no {
        (Leg::Yes, yes)
    } else {
        (Leg::No, no)
    };
    let risk = FallbackRiskInputs {
        seconds_to_close: if snap.end_ts > now {
            Some(snap.end_ts - now)
        } else {
            None
        },
        ..FallbackRiskInputs::default()
    };
    let mut only = assess_first_leg_only_entry(snap, cfg, first, first_limit, clip, &risk);
    let mut first = first;
    // With `first_leg_selection = economics` the engine opens either leg, and takes the one
    // that can be opened. Judging only the cheaper leg would refuse a market the engine can
    // trade. `cheapest` keeps the single-leg check.
    if !only.allowed && !cfg.first_leg_selection.is_cheapest() {
        let (other, other_limit) = match first {
            Leg::Yes => (Leg::No, no),
            Leg::No => (Leg::Yes, yes),
        };
        let alt = assess_first_leg_only_entry(snap, cfg, other, other_limit, clip, &risk);
        if alt.allowed {
            only = alt;
            first = other;
        }
    }
    let mut codes_out = Vec::new();
    if !sim.feasible {
        codes_out.push(codes::EXEC_NO_SIMULTANEOUS_PAIR.into());
    }
    if !only.allowed {
        codes_out.push(fallback_code(&only.code).into());
    }
    let executable = sim.feasible || only.allowed;
    let detail = if executable {
        format!(
            "clip={clip} simultaneous={} first_leg_only={} ({})",
            sim.feasible, only.allowed, only.detail
        )
    } else {
        format!(
            "clip={clip} simultaneous=({}) first_leg_only=({}): {}",
            sim.code, only.code, only.detail
        )
    };
    ExecutionSuitability {
        executable,
        dual_sided: sim.feasible,
        first_leg_only: only.allowed,
        first_leg: if only.allowed {
            Some(match first {
                Leg::Yes => "yes".into(),
                Leg::No => "no".into(),
            })
        } else {
            None
        },
        clip_shares: format!("{clip}"),
        codes: codes_out,
        detail,
    }
}

fn fallback_code(code: &str) -> &'static str {
    match code {
        HYBRID_FALLBACK_LIQUIDITY_FAILED => codes::EXEC_LIQUIDITY_FAILED,
        HYBRID_FALLBACK_EXPOSURE_LIMIT => codes::EXEC_EXPOSURE_LIMIT,
        HYBRID_FALLBACK_RESIDUAL_RISK_FAILED => codes::EXEC_RESIDUAL_HORIZON,
        _ => codes::EXEC_SECOND_LEG_CAP_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{
        dec, paper_10k, resting_pair_economics, Book, EngineState, Level, MarketSnap, Regime,
    };

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level {
                price: dec(bid),
                size: dec(bsz),
            }],
            asks: vec![Level {
                price: dec(ask),
                size: dec(asz),
            }],
            tick_size: dec("0.01"),
        }
    }

    fn snap(now: i64, yes: Book, no: Book) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes,
            no,
            trades: vec![],
            data_ok: true,
            book_ts: now,
            venue_confirmed_ts: 0,
            jump: dec("0"),
            volatility: dec("0.01"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: dec("0"),
        }
    }

    #[test]
    fn balanced_market_is_dual_sided_executable() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let state = EngineState::new(dec("10000"));
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let econ = resting_pair_economics(&s, &cfg, &state, Regime::Quiet);
        let out = assess_execution_suitability(&s, &cfg, &econ, now);
        assert!(out.executable, "{}", out.detail);
        assert!(out.dual_sided, "{}", out.detail);
        assert!(out.codes.is_empty(), "{:?}", out.codes);
    }

    #[test]
    fn skewed_market_with_good_metadata_is_not_executable() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let state = EngineState::new(dec("10000"));
        // Cheap 0.02 side, expensive 0.97/0.98 side: metadata and spread pass, pair cannot.
        let s = snap(
            now,
            book("0.02", "5000", "0.03", "5000"),
            book("0.97", "5000", "0.98", "5000"),
        );
        let econ = resting_pair_economics(&s, &cfg, &state, Regime::Quiet);
        let out = assess_execution_suitability(&s, &cfg, &econ, now);
        assert!(!out.dual_sided, "{}", out.detail);
        // 2026-12-10: no first leg without a realistic passive completion path. The NO bid
        // (0.97) is above the most NO may cost after a 0.02 YES, so the market is not
        // executable even as a first-leg-only entry.
        assert!(!out.first_leg_only, "{}", out.detail);
        assert!(!out.executable, "{}", out.detail);
        let mut legacy = cfg.clone();
        legacy.first_leg_passive_entry = false;
        let blocked = assess_execution_suitability(&s, &legacy, &econ, now);
        assert!(!blocked.executable, "{}", blocked.detail);
    }

    #[test]
    fn market_closing_inside_the_residual_horizon_is_not_executable() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let state = EngineState::new(dec("10000"));
        // YES-first completion fits (NO ask 0.55 <= cap 0.57) but NO-first does not
        // (YES ask 0.47 > cap 0.45), so only the first-leg-only path remains — and a market
        // that closes inside the residual horizon must not take it.
        let mut s = snap(
            now,
            book("0.40", "800", "0.47", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        s.end_ts = now + cfg.second_leg_timeout_secs / 2;
        let econ = resting_pair_economics(&s, &cfg, &state, Regime::Quiet);
        let out = assess_execution_suitability(&s, &cfg, &econ, now);
        assert!(!out.executable, "{}", out.detail);
        assert!(!out.first_leg_only, "{}", out.detail);
        assert!(
            out.codes.iter().any(|c| c == codes::EXEC_RESIDUAL_HORIZON),
            "{:?}",
            out.codes
        );
    }
    /// PAPER run 2026-12-16: admission judged only the cheaper leg, while Balanced Adaptive
    /// opens whichever leg can be opened.
    #[test]
    fn economics_selection_admits_a_market_whose_other_leg_can_open() {
        let now = 1_700_000_000i64;
        let state = EngineState::new(dec("10000"));
        // Cheaper YES has $45 at its touch (below min_depth_usd 50); NO has $335.
        let s = snap(
            now,
            book("0.30", "150", "0.33", "800"),
            book("0.67", "500", "0.70", "800"),
        );
        let legacy = paper_10k();
        let econ = resting_pair_economics(&s, &legacy, &state, Regime::Quiet);
        let out = assess_execution_suitability(&s, &legacy, &econ, now);
        assert!(
            !out.executable,
            "cheapest-first is unchanged: {}",
            out.detail
        );
        assert!(out.codes.iter().any(|c| c == codes::EXEC_LIQUIDITY_FAILED));

        let balanced = crate::gdsm::profiles::profile_config(
            crate::gdsm::profiles::Profile::BalancedAdaptive,
            dec("10000"),
        );
        let econ = resting_pair_economics(&s, &balanced, &state, Regime::Quiet);
        let out = assess_execution_suitability(&s, &balanced, &econ, now);
        assert!(out.executable && out.first_leg_only, "{}", out.detail);
        assert_eq!(out.first_leg.as_deref(), Some("no"));

        // Neither leg can open: still refused.
        let thin = snap(
            now,
            book("0.30", "150", "0.33", "800"),
            book("0.67", "60", "0.70", "800"),
        );
        let econ = resting_pair_economics(&thin, &balanced, &state, Regime::Quiet);
        let out = assess_execution_suitability(&thin, &balanced, &econ, now);
        assert!(!out.executable, "{}", out.detail);
    }
}
