//! Pure candidate evaluation pipeline.

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::super::audit::dec_str;
use super::super::engine::{
    screen_market_checks, screen_meta, EngineState, GdsmConfig, MarketSnap,
};
use super::super::store::ListedMarket;
use super::codes::{self, meta_code_from_err};
use super::score::{
    self, cap_tier_for_tape, classify_tape, compute_score_factors, economics_for_selection,
    tier_from_score, ScoreFactor, Tier,
};
use super::universe::{
    check_universe_add, check_universe_remove_safe, UniverseAddVerdict, UniverseRemoveVerdict,
};

#[derive(Clone, Debug, Serialize)]
pub struct CandidateEvaluation {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_token: String,
    pub no_token: String,
    pub evaluated_at: DateTime<Utc>,
    pub in_universe: bool,
    pub hard_reject: bool,
    pub mandatory_data_missing: bool,
    pub score: Option<u32>,
    pub tier: Tier,
    pub net_edge: Option<String>,
    pub pair_cost: Option<String>,
    pub pair_headroom: Option<String>,
    pub pair_ok: bool,
    pub yes_bid: Option<String>,
    pub no_bid: Option<String>,
    pub liquidity_usd: Option<String>,
    pub yes_depth_usd: Option<String>,
    pub no_depth_usd: Option<String>,
    pub yes_spread: Option<String>,
    pub no_spread: Option<String>,
    pub horizon_days: Option<i64>,
    pub execution_quality_points: u32,
    pub passed_checks: Vec<String>,
    pub rejected_checks: Vec<String>,
    pub reason_codes: Vec<String>,
    pub summary: String,
    pub factors: Vec<ScoreFactor>,
    pub universe_add: UniverseAddVerdict,
    pub universe_remove: UniverseRemoveVerdict,
    /// `absent` | `partial` | `dual_confirmed`
    pub tape_quality: String,
    pub readiness: String,
    pub readiness_structural: bool,
    pub readiness_summary: String,
    /// Execution suitability (independent of quality tier): can a GDSM pair be executed?
    pub execution_qualified: bool,
    /// Both legs executable simultaneously inside pair economics.
    pub dual_sided_executable: bool,
    /// A first-leg-only entry passes the Hybrid fallback gate.
    pub first_leg_only_executable: bool,
    pub execution_codes: Vec<String>,
    pub execution_detail: String,
    /// The entry decision taken on this snapshot (`maker_quote::opportunity`): expected
    /// result of a purchase over SELL, MERGE and holding. Its points are part of `score`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opportunity: Option<crate::gdsm::maker_quote::Opportunity>,
}

impl CandidateEvaluation {
    /// The score candidates are ordered by. The opportunity of repeated profitable cycles
    /// is a component of `score` itself, so ordering and admission read the same number.
    pub fn rank_score(&self) -> u32 {
        self.score.unwrap_or(0)
    }
}

pub struct EvaluateInput<'a> {
    pub market: &'a ListedMarket,
    pub snap: Option<&'a MarketSnap>,
    pub snap_miss: Option<&'a str>,
    pub cfg: &'a GdsmConfig,
    pub state: &'a EngineState,
    pub universe: &'a [ListedMarket],
    pub now: i64,
}

pub fn evaluate_candidate(input: EvaluateInput<'_>) -> CandidateEvaluation {
    let in_universe = input
        .universe
        .iter()
        .any(|m| m.condition_id == input.market.condition_id);
    let evaluated_at = Utc::now();
    let mut reason_codes = Vec::new();
    let mut hard_reject = false;
    let mut mandatory_data_missing = false;
    let mut passed_checks = Vec::new();
    let mut rejected_checks = Vec::new();

    if input.market.condition_id.trim().is_empty() {
        hard_reject = true;
        reason_codes.push(codes::MARKET_MISSING_CONDITION.into());
        rejected_checks.push("missing condition_id".into());
    }
    if input.market.yes_token.is_empty() || input.market.no_token.is_empty() {
        hard_reject = true;
        reason_codes.push(codes::MARKET_MISSING_TOKENS.into());
        rejected_checks.push("missing token ids".into());
    }

    let meta = screen_meta(
        &input.market.condition_id,
        &input.market.tags,
        input.market.neg_risk,
        input.market.closed,
        false,
        true,
        input.market.end_ts,
        input.cfg,
        input.now,
    );
    if let Err(err) = meta {
        hard_reject = true;
        reason_codes.push(meta_code_from_err(&err).into());
        rejected_checks.push(err);
    } else {
        passed_checks.push("market_metadata".into());
    }

    let horizon_days = input
        .market
        .end_ts
        .checked_sub(input.now)
        .map(|s| s / 86_400);

    let empty_verdict = UniverseAddVerdict {
        can_add: false,
        reason_codes: vec![],
        explanations: vec![],
    };
    let remove_verdict = check_universe_remove_safe(&input.market.condition_id, input.state);

    if hard_reject {
        return base_eval(
            input.market,
            in_universe,
            evaluated_at,
            horizon_days,
            hard_reject,
            mandatory_data_missing,
            None,
            Tier::Rejected,
            reason_codes,
            passed_checks,
            rejected_checks,
            empty_verdict,
            remove_verdict,
            vec![],
            "Hard rejected during metadata validation".into(),
        );
    }

    if let Some(err) = input.snap_miss {
        hard_reject = true;
        mandatory_data_missing = true;
        reason_codes.push(codes::SNAP_UNAVAILABLE.into());
        rejected_checks.push(err.to_string());
        return base_eval(
            input.market,
            in_universe,
            evaluated_at,
            horizon_days,
            hard_reject,
            mandatory_data_missing,
            None,
            Tier::Rejected,
            reason_codes,
            passed_checks,
            rejected_checks,
            empty_verdict,
            remove_verdict,
            vec![],
            format!("CLOB snapshot unavailable: {err}"),
        );
    }

    let Some(snap) = input.snap else {
        hard_reject = true;
        mandatory_data_missing = true;
        reason_codes.push(codes::SNAP_UNAVAILABLE.into());
        return base_eval(
            input.market,
            in_universe,
            evaluated_at,
            horizon_days,
            hard_reject,
            mandatory_data_missing,
            None,
            Tier::Rejected,
            reason_codes,
            passed_checks,
            rejected_checks,
            empty_verdict,
            remove_verdict,
            vec![],
            "Missing market snapshot".into(),
        );
    };

    let checks = screen_market_checks(snap, input.cfg, input.now);
    for check in &checks {
        if check.passed {
            passed_checks.push(check.name.clone());
        } else {
            rejected_checks.push(format!("{}: {}", check.name, check.explanation));
        }
    }
    if checks.iter().any(|c| !c.passed) {
        hard_reject = true;
        reason_codes.push(codes::SCREEN_FAILED.into());
        let econ = economics_for_selection(snap, input.cfg, input.state);
        let ready =
            crate::gdsm::readiness::assess_execution_readiness(snap, input.cfg, &econ, true, false);
        let mut ev = base_eval(
            input.market,
            in_universe,
            evaluated_at,
            horizon_days,
            hard_reject,
            mandatory_data_missing,
            None,
            Tier::Rejected,
            reason_codes,
            passed_checks,
            rejected_checks,
            empty_verdict,
            remove_verdict,
            vec![],
            ready.summary.clone(),
        );
        ev.readiness = ready.status.as_str().into();
        ev.readiness_structural = false;
        ev.readiness_summary = ready.summary;
        ev.pair_ok = econ.pair_ok;
        ev.yes_bid = econ.yes_bid.map(dec_str);
        ev.no_bid = econ.no_bid.map(dec_str);
        return ev;
    }

    let universe_add =
        check_universe_add(input.market, snap, input.cfg, input.state, input.universe);

    let econ = economics_for_selection(snap, input.cfg, input.state);
    if econ.yes_bid.is_none() || econ.no_bid.is_none() {
        hard_reject = true;
        reason_codes.push(codes::ECON_NO_POST_ONLY.into());
        let ready = crate::gdsm::readiness::assess_execution_readiness(
            snap, input.cfg, &econ, false, false,
        );
        let mut ev = base_eval(
            input.market,
            in_universe,
            evaluated_at,
            horizon_days,
            hard_reject,
            mandatory_data_missing,
            None,
            Tier::Rejected,
            reason_codes,
            passed_checks,
            rejected_checks,
            universe_add,
            remove_verdict,
            vec![],
            ready.summary.clone(),
        );
        ev.readiness = ready.status.as_str().into();
        ev.readiness_structural = false;
        ev.readiness_summary = ready.summary;
        ev.pair_ok = econ.pair_ok;
        ev.yes_bid = econ.yes_bid.map(dec_str);
        ev.no_bid = econ.no_bid.map(dec_str);
        return ev;
    }

    let tape_quality_enum = classify_tape(snap, &econ);
    let tape_quality = match tape_quality_enum {
        score::TapeQuality::Absent => "absent",
        score::TapeQuality::Partial => "partial",
        score::TapeQuality::DualConfirmed => "dual_confirmed",
    }
    .to_string();
    let tape_penalty = matches!(tape_quality_enum, score::TapeQuality::Absent);
    let score_input = score::ScoreInput {
        snap,
        cfg: input.cfg,
        state: input.state,
        now: input.now,
        tape_penalty,
    };
    // Market opportunity: the entry decision the engine would take on this snapshot and
    // the capital efficiency it expects. It is the largest factor of the score, and a
    // market the entry engine would not bid in is not admitted.
    let opportunity =
        crate::gdsm::maker_quote::opportunity(input.state, input.cfg, snap, input.now);
    let (factors, score, mut extra_codes) =
        compute_score_factors(&score_input, &econ, &opportunity, &checks);
    reason_codes.append(&mut extra_codes);
    if !opportunity.entry {
        reason_codes.push(codes::OPPORTUNITY_NEGATIVE.into());
        // Why the entry engine would not bid: `no_flow`, `no_exit`, `negative_ev`, ...
        reason_codes.push(format!("opportunity_reason_{}", opportunity.code));
    }

    let exec_pts = factors
        .iter()
        .find(|f| f.name == "execution_quality")
        .map(|f| f.points)
        .unwrap_or(0);

    let raw_tier = tier_from_score(score, snap, input.cfg);
    let (tier, cap_code) = cap_tier_for_tape(raw_tier, tape_quality_enum);
    if let Some(code) = cap_code {
        if !reason_codes.iter().any(|c| c == code) {
            reason_codes.push(code.into());
        }
        reason_codes.push(codes::TIER_CAPPED_DATA.into());
    }
    let mut final_score = Some(score);
    if tier == Tier::Rejected && score < score::default_thresholds().moderate {
        reason_codes.push(codes::SCORE_LOW.into());
    }
    if hard_reject {
        final_score = None;
    }

    let pair_headroom = econ
        .all_in_resting
        .map(|all_in| dec_str(input.cfg.max_pair_cost - all_in));
    let ready =
        crate::gdsm::readiness::assess_execution_readiness(snap, input.cfg, &econ, false, false);
    // Quality and execution are separate questions: the tier above is data/liquidity quality,
    // this assessment is whether the pair can actually be executed at these books.
    let suitability =
        super::execution::assess_execution_suitability(snap, input.cfg, &opportunity, input.now);
    for code in &suitability.codes {
        if !reason_codes.iter().any(|c| c == code) {
            reason_codes.push(code.clone());
        }
    }
    let summary = match tier {
        Tier::Excellent => "Excellent expected capital efficiency and liquidity".to_string(),
        Tier::Good => "Good expected capital efficiency".to_string(),
        Tier::Moderate => "Moderate score; review execution and capital before add".to_string(),
        Tier::Rejected => "Rejected: score or tier thresholds".to_string(),
    };
    let summary = if suitability.executable {
        summary
    } else {
        format!("{summary}; execution not qualified: {}", suitability.detail)
    };

    CandidateEvaluation {
        condition_id: input.market.condition_id.clone(),
        event_group: input.market.event_group.clone(),
        title: input.market.title.clone(),
        yes_token: input.market.yes_token.clone(),
        no_token: input.market.no_token.clone(),
        evaluated_at,
        in_universe,
        hard_reject,
        mandatory_data_missing,
        score: final_score,
        tier,
        net_edge: econ.net_edge.map(dec_str),
        pair_cost: econ.all_in_resting.map(dec_str),
        pair_headroom,
        pair_ok: econ.pair_ok,
        yes_bid: econ.yes_bid.map(dec_str),
        no_bid: econ.no_bid.map(dec_str),
        liquidity_usd: Some(dec_str(snap.liquidity_usd)),
        yes_depth_usd: Some(dec_str(snap.yes.bid_depth_usd())),
        no_depth_usd: Some(dec_str(snap.no.bid_depth_usd())),
        yes_spread: snap.yes.spread().map(dec_str),
        no_spread: snap.no.spread().map(dec_str),
        horizon_days,
        execution_quality_points: exec_pts,
        passed_checks,
        rejected_checks,
        reason_codes,
        summary: summary.to_string(),
        factors,
        universe_add,
        universe_remove: remove_verdict,
        tape_quality,
        readiness: ready.status.as_str().into(),
        readiness_structural: ready.structural,
        readiness_summary: ready.summary,
        execution_qualified: suitability.executable,
        dual_sided_executable: suitability.dual_sided,
        first_leg_only_executable: suitability.first_leg_only,
        execution_codes: suitability.codes,
        execution_detail: suitability.detail,
        opportunity: Some(opportunity),
    }
}

#[allow(clippy::too_many_arguments)]
fn base_eval(
    market: &ListedMarket,
    in_universe: bool,
    evaluated_at: DateTime<Utc>,
    horizon_days: Option<i64>,
    hard_reject: bool,
    mandatory_data_missing: bool,
    score: Option<u32>,
    tier: Tier,
    reason_codes: Vec<String>,
    passed_checks: Vec<String>,
    rejected_checks: Vec<String>,
    universe_add: UniverseAddVerdict,
    universe_remove: UniverseRemoveVerdict,
    factors: Vec<ScoreFactor>,
    summary: String,
) -> CandidateEvaluation {
    CandidateEvaluation {
        condition_id: market.condition_id.clone(),
        event_group: market.event_group.clone(),
        title: market.title.clone(),
        yes_token: market.yes_token.clone(),
        no_token: market.no_token.clone(),
        evaluated_at,
        in_universe,
        hard_reject,
        mandatory_data_missing,
        score,
        tier,
        net_edge: None,
        pair_cost: None,
        pair_headroom: None,
        pair_ok: false,
        yes_bid: None,
        no_bid: None,
        liquidity_usd: None,
        yes_depth_usd: None,
        no_depth_usd: None,
        yes_spread: None,
        no_spread: None,
        horizon_days,
        execution_quality_points: 0,
        passed_checks,
        rejected_checks,
        reason_codes,
        summary: summary.clone(),
        factors,
        universe_add,
        universe_remove,
        tape_quality: "absent".into(),
        readiness: if mandatory_data_missing {
            "temporarily_unavailable".into()
        } else if hard_reject {
            "rejected".into()
        } else {
            "discovery_eligible".into()
        },
        readiness_structural: hard_reject && !mandatory_data_missing,
        readiness_summary: summary,
        execution_qualified: false,
        dual_sided_executable: false,
        first_leg_only_executable: false,
        execution_codes: Vec::new(),
        execution_detail: String::new(),
        opportunity: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::selection::fixtures::{moderate_snap, rejected_thin_snap, rich_snap};
    use crate::gdsm::{paper_10k, EngineState, ListedMarket};

    fn listed_from_snap(snap: &MarketSnap) -> ListedMarket {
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

    #[test]
    fn excellent_good_moderate_rejected_examples() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let universe: Vec<ListedMarket> = vec![];

        let ex = evaluate_candidate(EvaluateInput {
            market: &listed_from_snap(&rich_snap(now)),
            snap: Some(&rich_snap(now)),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &universe,
            now,
        });
        assert!(matches!(ex.tier, Tier::Excellent | Tier::Good));

        let md = evaluate_candidate(EvaluateInput {
            market: &listed_from_snap(&moderate_snap(now)),
            snap: Some(&moderate_snap(now)),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &universe,
            now,
        });
        assert!(matches!(
            md.tier,
            Tier::Moderate | Tier::Rejected | Tier::Good
        ));

        let rj = evaluate_candidate(EvaluateInput {
            market: &listed_from_snap(&rejected_thin_snap(now)),
            snap: Some(&rejected_thin_snap(now)),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &universe,
            now,
        });
        assert_eq!(rj.tier, Tier::Rejected);
        assert!(rj.hard_reject);
        assert_eq!(rj.readiness, "temporarily_unavailable");
        assert!(!rj.readiness_structural);
    }

    #[test]
    fn excellent_is_execution_ready() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let snap = rich_snap(now);
        let ev = evaluate_candidate(EvaluateInput {
            market: &listed_from_snap(&snap),
            snap: Some(&snap),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &[],
            now,
        });
        assert!(matches!(ev.tier, Tier::Excellent | Tier::Good));
        assert_eq!(ev.readiness, "execution_ready");
        assert!(!ev.readiness_structural);
    }

    #[test]
    fn snap_miss_hard_rejects() {
        let now = 1_700_000_000;
        let cfg = paper_10k();
        let snap = rich_snap(now);
        let market = listed_from_snap(&snap);
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let ev = evaluate_candidate(EvaluateInput {
            market: &market,
            snap: None,
            snap_miss: Some("HTTP 503"),
            cfg: &cfg,
            state: &state,
            universe: &[],
            now,
        });
        assert!(ev.mandatory_data_missing);
        assert!(ev.reason_codes.iter().any(|c| c == codes::SNAP_UNAVAILABLE));
        assert_eq!(ev.readiness, "temporarily_unavailable");
        assert!(!ev.readiness_structural);
    }
}
