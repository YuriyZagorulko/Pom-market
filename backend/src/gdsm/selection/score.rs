//! Selection Score factors, tiers, and thresholds.

use rust_decimal::Decimal;

use super::super::audit::{dec_str, AuditCheck};
use super::super::engine::{
    resting_pair_economics, Aggressor, EngineState, GdsmConfig, Leg, MarketSnap, Regime,
    RestingPairEconomics,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Excellent,
    Good,
    Moderate,
    Rejected,
}

#[derive(Clone, Copy, Debug)]
pub struct ScoreWeights {
    pub net_edge: u32,
    pub pair_headroom: u32,
    pub liquidity_depth: u32,
    pub execution_quality: u32,
    pub horizon: u32,
    pub market_quality: u32,
}

pub const DEFAULT_WEIGHTS: ScoreWeights = ScoreWeights {
    net_edge: 30,
    pair_headroom: 15,
    liquidity_depth: 20,
    execution_quality: 20,
    horizon: 10,
    market_quality: 5,
};

#[derive(Clone, Copy, Debug)]
pub struct TierThresholds {
    pub excellent: u32,
    pub good: u32,
    pub moderate: u32,
    /// Minimum multiplier above configured mins for Excellent liquidity/depth (e.g. 1.25 = 25% headroom).
    pub excellent_liquidity_multiplier: Decimal,
}

pub fn default_thresholds() -> TierThresholds {
    TierThresholds {
        excellent: 80,
        good: 65,
        moderate: 45,
        excellent_liquidity_multiplier: Decimal::new(125, 2),
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ScoreFactor {
    pub name: &'static str,
    pub weight: u32,
    pub points: u32,
    pub max_points: u32,
    pub observed: Option<String>,
    pub limit: Option<String>,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct ScoreInput<'a> {
    pub snap: &'a MarketSnap,
    pub cfg: &'a GdsmConfig,
    pub state: &'a EngineState,
    pub now: i64,
    pub tape_penalty: bool,
}

fn zero() -> Decimal {
    Decimal::ZERO
}

fn one() -> Decimal {
    Decimal::ONE
}

fn clamp_unit(ratio: Decimal) -> Decimal {
    ratio.max(zero()).min(one())
}

fn points_from_ratio(ratio: Decimal, weight: u32) -> u32 {
    let unit = clamp_unit(ratio);
    let pts = unit * Decimal::from(weight);
    pts.floor().to_string().parse().unwrap_or(0)
}

pub fn compute_score_factors(
    input: &ScoreInput<'_>,
    econ: &RestingPairEconomics,
    passed_screen: &[AuditCheck],
) -> (Vec<ScoreFactor>, u32, Vec<String>) {
    let w = DEFAULT_WEIGHTS;
    let mut factors = Vec::new();
    let mut reason_codes = Vec::new();
    let mut total = 0u32;

    let net_edge = econ.net_edge.unwrap_or(zero());
    let edge_ratio = if input.cfg.min_net_edge > zero() {
        net_edge / input.cfg.min_net_edge
    } else {
        zero()
    };
    let edge_pts = points_from_ratio(edge_ratio, w.net_edge);
    factors.push(ScoreFactor {
        name: "net_edge",
        weight: w.net_edge,
        points: edge_pts,
        max_points: w.net_edge,
        observed: econ.net_edge.map(dec_str),
        limit: Some(dec_str(input.cfg.min_net_edge)),
        note: "Estimated net edge vs min_net_edge at resting bids".into(),
    });
    total += edge_pts;

    let headroom_pts = if let Some(all_in) = econ.all_in_resting {
        if input.cfg.max_pair_cost > zero() {
            let headroom = (input.cfg.max_pair_cost - all_in) / input.cfg.max_pair_cost;
            points_from_ratio(headroom, w.pair_headroom)
        } else {
            0
        }
    } else {
        0
    };
    factors.push(ScoreFactor {
        name: "pair_headroom",
        weight: w.pair_headroom,
        points: headroom_pts,
        max_points: w.pair_headroom,
        observed: econ.all_in_resting.map(dec_str),
        limit: Some(dec_str(input.cfg.max_pair_cost)),
        note: "Headroom under max_pair_cost (all-in resting)".into(),
    });
    total += headroom_pts;

    let liq_ratio = if input.cfg.min_liquidity_usd > zero() {
        input.snap.liquidity_usd / input.cfg.min_liquidity_usd
    } else {
        one()
    };
    let yes_depth = input.snap.yes.bid_depth_usd();
    let no_depth = input.snap.no.bid_depth_usd();
    let depth_yes = if input.cfg.min_depth_usd > zero() {
        yes_depth / input.cfg.min_depth_usd
    } else {
        one()
    };
    let depth_no = if input.cfg.min_depth_usd > zero() {
        no_depth / input.cfg.min_depth_usd
    } else {
        one()
    };
    let liq_unit = clamp_unit(liq_ratio.min(depth_yes).min(depth_no));
    let liq_pts = points_from_ratio(liq_unit, w.liquidity_depth);
    factors.push(ScoreFactor {
        name: "liquidity_depth",
        weight: w.liquidity_depth,
        points: liq_pts,
        max_points: w.liquidity_depth,
        observed: Some(format!(
            "liq={} yes_depth={} no_depth={}",
            dec_str(input.snap.liquidity_usd),
            dec_str(yes_depth),
            dec_str(no_depth)
        )),
        limit: Some(format!(
            "min_liq={} min_depth={}",
            dec_str(input.cfg.min_liquidity_usd),
            dec_str(input.cfg.min_depth_usd)
        )),
        note: "Minimum of liquidity and bid depth margins".into(),
    });
    total += liq_pts;

    let (exec_pts, exec_note) =
        execution_points(input.snap, econ, w.execution_quality, input.tape_penalty);
    if input.tape_penalty {
        reason_codes.push(super::codes::DATA_TAPE_MISSING.into());
    }
    factors.push(ScoreFactor {
        name: "execution_quality",
        weight: w.execution_quality,
        points: exec_pts,
        max_points: w.execution_quality,
        observed: Some(format!("tape_prints={}", input.snap.trades.len())),
        limit: None,
        note: exec_note,
    });
    total += exec_pts;

    let days = (input.snap.end_ts - input.now) / 86_400;
    let horizon_pts = horizon_points(
        days,
        input.cfg.horizon_min_days,
        input.cfg.horizon_max_days,
        w.horizon,
    );
    factors.push(ScoreFactor {
        name: "horizon",
        weight: w.horizon,
        points: horizon_pts,
        max_points: w.horizon,
        observed: Some(format!("days_to_end={days}")),
        limit: Some(format!(
            "min={} max={}",
            input.cfg.horizon_min_days, input.cfg.horizon_max_days
        )),
        note: "Favor mid-range resolution horizon".into(),
    });
    total += horizon_pts;

    let mq_pts = market_quality_points(input.snap, input.cfg, w.market_quality);
    factors.push(ScoreFactor {
        name: "market_quality",
        weight: w.market_quality,
        points: mq_pts,
        max_points: w.market_quality,
        observed: Some(input.snap.tags.join(",")),
        limit: None,
        note: "Tag/category fit for GDSM".into(),
    });
    total += mq_pts;

    let _ = passed_screen;
    (factors, total.min(100), reason_codes)
}

fn execution_points(
    snap: &MarketSnap,
    econ: &RestingPairEconomics,
    weight: u32,
    tape_penalty: bool,
) -> (u32, String) {
    let (Some(yes_bid), Some(no_bid)) = (econ.yes_bid, econ.no_bid) else {
        return (0, "No resting bids for execution estimate".into());
    };
    if snap.trades.is_empty() || tape_penalty {
        let pts = weight / 2;
        return (
            pts,
            "Tape missing or empty; conservative execution score capped at 50%".into(),
        );
    }
    let yes_confirmed = snap
        .trades
        .iter()
        .any(|p| p.leg == Leg::Yes && p.aggressor == Aggressor::Sell && p.price <= yes_bid);
    let no_confirmed = snap
        .trades
        .iter()
        .any(|p| p.leg == Leg::No && p.aggressor == Aggressor::Sell && p.price <= no_bid);
    let unit = match (yes_confirmed, no_confirmed) {
        (true, true) => one(),
        (true, false) | (false, true) => Decimal::new(55, 2),
        (false, false) => Decimal::new(25, 2),
    };
    (
        points_from_ratio(unit, weight),
        "Sell-aggressor prints through resting bid (conservative proxy)".into(),
    )
}

fn horizon_points(days: i64, min_d: i64, max_d: i64, weight: u32) -> u32 {
    if days < min_d || days > max_d {
        return 0;
    }
    let span = max_d - min_d;
    if span <= 0 {
        return weight;
    }
    let mid = min_d + span / 2;
    let dist = (days - mid).abs();
    let unit = one() - Decimal::from(dist) / Decimal::from(span.max(1));
    points_from_ratio(unit, weight)
}

fn market_quality_points(snap: &MarketSnap, cfg: &GdsmConfig, weight: u32) -> u32 {
    if cfg.all_binary {
        return weight;
    }
    let tagset: std::collections::BTreeSet<_> =
        snap.tags.iter().map(|t| t.to_ascii_lowercase()).collect();
    let wanted: std::collections::BTreeSet<_> = cfg
        .categories
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let tagged = tagset.iter().any(|t| {
        wanted
            .iter()
            .any(|w| t.contains(w.as_str()) || w.contains(t.as_str()))
    });
    if tagged {
        weight
    } else {
        weight / 3
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapeQuality {
    /// No public prints in snapshot.
    Absent,
    /// Prints exist but conservative dual-leg confirmation is missing.
    Partial,
    /// Sell-through prints on both legs at or through resting bids.
    DualConfirmed,
}

pub fn classify_tape(snap: &MarketSnap, econ: &RestingPairEconomics) -> TapeQuality {
    if snap.trades.is_empty() {
        return TapeQuality::Absent;
    }
    let (Some(yes_bid), Some(no_bid)) = (econ.yes_bid, econ.no_bid) else {
        return TapeQuality::Partial;
    };
    let yes_hit = snap
        .trades
        .iter()
        .any(|p| p.leg == Leg::Yes && p.aggressor == Aggressor::Sell && p.price <= yes_bid);
    let no_hit = snap
        .trades
        .iter()
        .any(|p| p.leg == Leg::No && p.aggressor == Aggressor::Sell && p.price <= no_bid);
    if yes_hit && no_hit {
        TapeQuality::DualConfirmed
    } else {
        TapeQuality::Partial
    }
}

/// After numeric tiering, cap upward tiers when tape quality is insufficient for Good/Excellent.
pub fn cap_tier_for_tape(tier: Tier, tape: TapeQuality) -> (Tier, Option<&'static str>) {
    match (tier, tape) {
        (Tier::Rejected, _) => (Tier::Rejected, None),
        (Tier::Excellent | Tier::Good, TapeQuality::Absent) => {
            (Tier::Moderate, Some(super::codes::DATA_TAPE_MISSING))
        }
        (Tier::Excellent | Tier::Good, TapeQuality::Partial) => {
            (Tier::Moderate, Some(super::codes::DATA_TAPE_PARTIAL))
        }
        _ => (tier, None),
    }
}

pub fn tier_from_score(score: u32, pair_ok: bool, snap: &MarketSnap, cfg: &GdsmConfig) -> Tier {
    let t = default_thresholds();
    if score >= t.excellent && pair_ok && excellent_liquidity_ok(snap, cfg) {
        Tier::Excellent
    } else if score >= t.good && pair_ok {
        Tier::Good
    } else if score >= t.moderate {
        Tier::Moderate
    } else {
        Tier::Rejected
    }
}

pub fn assign_tier(
    score: Option<u32>,
    hard_reject: bool,
    pair_ok: bool,
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    mandatory_data_missing: bool,
    tape: TapeQuality,
) -> Tier {
    if hard_reject || mandatory_data_missing || score.is_none() {
        return Tier::Rejected;
    }
    let raw = tier_from_score(score.unwrap_or(0), pair_ok, snap, cfg);
    cap_tier_for_tape(raw, tape).0
}

fn excellent_liquidity_ok(snap: &MarketSnap, cfg: &GdsmConfig) -> bool {
    let m = default_thresholds().excellent_liquidity_multiplier;
    snap.liquidity_usd >= cfg.min_liquidity_usd * m
        && snap.yes.bid_depth_usd() >= cfg.min_depth_usd * m
        && snap.no.bid_depth_usd() >= cfg.min_depth_usd * m
}

pub fn economics_for_selection(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    state: &EngineState,
) -> RestingPairEconomics {
    resting_pair_economics(snap, cfg, state, Regime::Quiet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::{paper_10k, Book, EngineState, Level, MarketSnap};

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let d = |s: &str| Decimal::from_str(s).unwrap();
        Book {
            bids: vec![Level {
                price: d(bid),
                size: d(bsz),
            }],
            asks: vec![Level {
                price: d(ask),
                size: d(asz),
            }],
            tick_size: d("0.01"),
        }
    }

    fn base_snap(now: i64, yes_b: &str, no_b: &str) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "Test market".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: rust_decimal::Decimal::from(5000),
            yes: book(yes_b, "500", "0.99", "500"),
            no: book(no_b, "500", "0.99", "500"),
            trades: vec![],
            data_ok: true,
            book_ts: now,
            venue_confirmed_ts: 0,
            jump: Decimal::ZERO,
            volatility: rust_decimal::Decimal::new(1, 2),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: Decimal::ZERO,
        }
    }

    #[test]
    fn tier_boundaries_at_45_65_80() {
        let snap = base_snap(1_000, "0.40", "0.52");
        let cfg = paper_10k();
        let tape = TapeQuality::DualConfirmed;
        assert_eq!(
            assign_tier(Some(44), false, true, &snap, &cfg, false, tape),
            Tier::Rejected
        );
        assert_eq!(
            assign_tier(Some(45), false, true, &snap, &cfg, false, tape),
            Tier::Moderate
        );
        assert_eq!(
            assign_tier(Some(64), false, true, &snap, &cfg, false, tape),
            Tier::Moderate
        );
        assert_eq!(
            assign_tier(Some(65), false, true, &snap, &cfg, false, tape),
            Tier::Good
        );
        assert_eq!(
            assign_tier(Some(79), false, true, &snap, &cfg, false, tape),
            Tier::Good
        );
        assert_eq!(
            assign_tier(Some(80), false, true, &snap, &cfg, false, tape),
            Tier::Excellent
        );
        assert_eq!(
            assign_tier(Some(81), false, true, &snap, &cfg, false, tape),
            Tier::Excellent
        );
    }

    #[test]
    fn hard_reject_overrides_high_score() {
        let snap = base_snap(1_000, "0.40", "0.52");
        assert_eq!(
            assign_tier(
                Some(99),
                true,
                true,
                &snap,
                &paper_10k(),
                false,
                TapeQuality::DualConfirmed
            ),
            Tier::Rejected
        );
    }

    #[test]
    fn good_requires_pair_ok() {
        let snap = base_snap(1_000, "0.40", "0.52");
        assert_eq!(
            assign_tier(
                Some(90),
                false,
                false,
                &snap,
                &paper_10k(),
                false,
                TapeQuality::DualConfirmed
            ),
            Tier::Moderate
        );
    }

    #[test]
    fn rich_fixture_reaches_good_band() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = crate::gdsm::selection::fixtures::rich_snap(now);
        let state = EngineState::new(Decimal::from(10_000));
        let econ = economics_for_selection(&snap, &cfg, &state);
        assert!(econ.pair_ok);
        let input = ScoreInput {
            snap: &snap,
            cfg: &cfg,
            state: &state,
            now,
            tape_penalty: false,
        };
        let (_, total, _) = compute_score_factors(&input, &econ, &[]);
        assert!(total >= 65);
    }
}
