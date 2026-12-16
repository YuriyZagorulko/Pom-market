//! GDSM Market Selection Engine — evaluation orchestration and scan API support.

pub mod codes;
pub mod fixtures;

mod closure_sweep;
mod evaluate;
mod execution;
pub(crate) mod flow;
mod idle_release;
mod incremental;
mod lifecycle;
mod metadata;
mod rank;
pub mod retention;
mod revalidate;
mod rotation_cycle;
mod score;
mod status;
mod tick;
mod universe;

pub use status::{
    estimate_next_scan_at, selection_surface_label, selection_surface_status,
    SelectionSurfaceStatus,
};

pub use evaluate::{evaluate_candidate, CandidateEvaluation, EvaluateInput};
pub use execution::{assess_execution_suitability, ExecutionSuitability};
pub(crate) use incremental::{
    admission_action, claim_admission, AdmissionAction, AdmissionState, PreEntry,
};
pub use lifecycle::{auto_add_eligible, plan_lifecycle, LifecyclePlan};
pub use metadata::merge_listing_metadata;
pub use revalidate::{revalidate_auto_add, revalidate_snap, ApplyRevalidation};
pub use score::{
    assign_tier, cap_tier_for_tape, classify_tape, tier_from_score, TapeQuality, Tier,
};
pub use tick::{tick_selection, SELECTION_SCAN_STALE_SECS};
pub(crate) use universe::technical_market_cap;
pub use universe::{check_universe_add, check_universe_add_listed, check_universe_remove_safe};

use chrono::Utc;
use serde::Serialize;
use std::collections::BTreeMap;

use super::engine::{EngineState, GdsmConfig};
use super::runtime::{collect_discovery_snaps, scan_gamma_detail, CollectedSnaps, GammaScan};
use super::store::{ListedMarket, Persisted};
use crate::polymarket::http::PublicClient;
use rank::select_analysis_batch;

#[derive(Clone, Debug)]
pub struct SelectionContext {
    pub config: GdsmConfig,
    pub engine: EngineState,
    pub universe: Vec<ListedMarket>,
}

#[derive(Clone, Debug)]
pub struct SelectionScanLimits {
    pub max_candidates: usize,
}

impl Default for SelectionScanLimits {
    fn default() -> Self {
        Self {
            max_candidates: DEFAULT_MAX_CANDIDATES,
        }
    }
}

pub const DEFAULT_MAX_CANDIDATES: usize = 25;
/// Upper bound for one CLOB batch. 120 is 4.8× the historical 25 and still a
/// shortlist of a ~766 listing feed, not a full-catalog fetch.
pub const MAX_CANDIDATES_CAP: usize = 120;

#[derive(Clone, Debug, Serialize)]
pub struct SelectionScanReport {
    pub scanned_at: chrono::DateTime<Utc>,
    pub strategy_note: String,
    pub limits: ScanLimitsReport,
    pub gamma: GammaScanReport,
    pub clob: ClobScanReport,
    pub stats: ScanStats,
    pub candidates: Vec<CandidateEvaluation>,
    /// Listed metadata aligned with `candidates` (for worker auto-add).
    pub evaluated_markets: Vec<ListedMarket>,
    /// Full Gamma listing snapshot (for universe metadata refresh).
    pub catalog_listings: Vec<ListedMarket>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanLimitsReport {
    pub max_candidates: usize,
    pub evaluated: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct GammaScanReport {
    pub seen: u64,
    pub listed: usize,
    pub rejected: BTreeMap<String, u64>,
    pub error: Option<String>,
    /// False when any catalog page failed or a pagination gap stayed open.
    pub complete: bool,
    pub health: super::runtime::GammaScanHealth,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClobScanReport {
    pub requested: usize,
    pub snaps_ok: usize,
    pub misses: Vec<ClobMissReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClobMissReport {
    pub condition_id: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanStats {
    pub discovered: u64,
    pub analyzed: usize,
    pub excellent: usize,
    pub good: usize,
    pub moderate: usize,
    pub rejected: usize,
    pub average_score: Option<f64>,
    pub average_net_edge: Option<String>,
}

pub fn normalize_scan_limits(max_candidates: Option<usize>) -> SelectionScanLimits {
    let requested = max_candidates.unwrap_or(DEFAULT_MAX_CANDIDATES);
    SelectionScanLimits {
        max_candidates: requested.clamp(1, MAX_CANDIDATES_CAP),
    }
}

/// Orchestrates Gamma discovery + CLOB snapshots + pure evaluation. Read-only for trading state.
pub async fn run_strategy_selection_scan(
    gamma_host: &str,
    data_api: &str,
    client: &PublicClient,
    ctx: &SelectionContext,
    limits: SelectionScanLimits,
) -> SelectionScanReport {
    let now = Utc::now().timestamp();
    let scanned_at = Utc::now();

    let (gamma, gamma_error) = match scan_gamma_detail(gamma_host, &ctx.config).await {
        Ok(scan) => (scan, None),
        Err(err) => (GammaScan::default(), Some(err)),
    };

    let listed_count = gamma.listed.len();
    let catalog_listings = gamma.listed.clone();
    let truncated = listed_count > limits.max_candidates;
    let batch = select_analysis_batch(
        &gamma.listed,
        &gamma.rank_meta,
        &ctx.universe,
        &ctx.config,
        limits.max_candidates,
        now,
    );

    let collected = if gamma_error.is_none() && !batch.is_empty() {
        collect_discovery_snaps(client, data_api, &batch, now, &ctx.engine.last_yes_mid).await
    } else {
        CollectedSnaps {
            snaps: vec![],
            misses: vec![],
            timings: vec![],
            collected_at: now,
            collected_at_ms: now.saturating_mul(1000),
            observations: vec![],
            stats: Default::default(),
        }
    };

    let snap_by_id: BTreeMap<String, _> = collected
        .snaps
        .iter()
        .map(|s| (s.condition_id.clone(), s))
        .collect();
    let miss_by_id: BTreeMap<String, String> = collected
        .misses
        .iter()
        .map(|m| (m.condition_id.clone(), m.error.clone()))
        .collect();

    let mut candidates = Vec::with_capacity(batch.len());
    let mut evaluated_markets = Vec::with_capacity(batch.len());
    let mut stats = ScanStats {
        discovered: gamma.seen,
        analyzed: 0,
        excellent: 0,
        good: 0,
        moderate: 0,
        rejected: 0,
        average_score: None,
        average_net_edge: None,
    };
    let mut score_sum = 0u64;
    let mut score_count = 0u64;
    let mut edge_sum = rust_decimal::Decimal::ZERO;
    let mut edge_count = 0u64;

    for market in &batch {
        let snap = snap_by_id.get(&market.condition_id);
        let miss = miss_by_id.get(&market.condition_id).map(String::as_str);
        let ev = evaluate_candidate(EvaluateInput {
            market,
            snap: snap.copied(),
            snap_miss: if snap.is_none() { miss } else { None },
            cfg: &ctx.config,
            state: &ctx.engine,
            universe: &ctx.universe,
            now,
        });
        stats.analyzed += 1;
        match ev.tier {
            Tier::Excellent => stats.excellent += 1,
            Tier::Good => stats.good += 1,
            Tier::Moderate => stats.moderate += 1,
            Tier::Rejected => stats.rejected += 1,
        }
        if let Some(s) = ev.score {
            score_sum += s as u64;
            score_count += 1;
        }
        if let Some(ref edge) = ev.net_edge {
            if let Ok(d) = edge.parse::<rust_decimal::Decimal>() {
                edge_sum += d;
                edge_count += 1;
            }
        }
        evaluated_markets.push(market.clone());
        candidates.push(ev);
    }

    if score_count > 0 {
        stats.average_score = Some(score_sum as f64 / score_count as f64);
    }
    if edge_count > 0 {
        stats.average_net_edge = Some(super::audit::dec_str(
            edge_sum / rust_decimal::Decimal::from(edge_count),
        ));
    }

    candidates.sort_by(|a, b| {
        b.score
            .unwrap_or(0)
            .cmp(&a.score.unwrap_or(0))
            .then_with(|| a.condition_id.cmp(&b.condition_id))
    });

    SelectionScanReport {
        scanned_at,
        strategy_note: "Selection scan is read-only. Score estimates opportunity at scan time, not executed PnL."
            .into(),
        limits: ScanLimitsReport {
            max_candidates: limits.max_candidates,
            evaluated: batch.len(),
            truncated,
        },
        gamma: GammaScanReport {
            seen: gamma.seen,
            listed: listed_count,
            rejected: gamma.rejected,
            complete: gamma_error.is_none() && gamma.health.complete,
            health: gamma.health,
            error: gamma_error,
        },
        clob: ClobScanReport {
            requested: batch.len(),
            snaps_ok: collected.snaps.len(),
            misses: collected
                .misses
                .iter()
                .map(|m| ClobMissReport {
                    condition_id: m.condition_id.clone(),
                    error: m.error.clone(),
                })
                .collect(),
        },
        stats,
        candidates,
        evaluated_markets,
        catalog_listings,
    }
}

pub fn selection_context_from_persisted(
    config: GdsmConfig,
    persisted: Persisted,
) -> SelectionContext {
    SelectionContext {
        config,
        engine: persisted.engine,
        universe: persisted.universe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::{friction, pair_ok, paper_10k, resting_pair_economics, EngineState, Regime};
    use fixtures::rich_snap;
    use rust_decimal::Decimal;

    #[test]
    fn economics_parity_with_engine_helpers() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = rich_snap(now);
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
        let (yb, nb) = (econ.yes_bid.unwrap(), econ.no_bid.unwrap());
        assert_eq!(econ.friction, friction(&cfg, yb, nb));
        assert_eq!(econ.pair_ok, pair_ok(&cfg, yb, nb));
        let all_in = yb + nb + econ.friction;
        assert_eq!(econ.all_in_resting, Some(all_in));
        assert_eq!(econ.net_edge, Some(Decimal::ONE - all_in));
    }

    #[test]
    fn scan_limits_cap() {
        assert_eq!(normalize_scan_limits(Some(80)).max_candidates, 80);
        assert_eq!(
            normalize_scan_limits(Some(500)).max_candidates,
            MAX_CANDIDATES_CAP
        );
        assert_eq!(
            normalize_scan_limits(None).max_candidates,
            DEFAULT_MAX_CANDIDATES
        );
    }

    #[test]
    #[ignore = "hits network; run manually"]
    fn empty_batch_report_when_gamma_fails() {
        // structural test only — no HTTP
        let ctx = SelectionContext {
            config: paper_10k(),
            engine: EngineState::new(rust_decimal::Decimal::from(10_000)),
            universe: vec![],
        };
        let limits = SelectionScanLimits { max_candidates: 5 };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = PublicClient::new(
            "https://data-api.polymarket.com".into(),
            "https://clob.polymarket.com".into(),
            "https://gamma-api.polymarket.com".into(),
        );
        let report = rt.block_on(run_strategy_selection_scan(
            "http://127.0.0.1:9", // invalid gamma — fast fail
            "http://127.0.0.1:9",
            &client,
            &ctx,
            limits,
        ));
        assert!(report.gamma.error.is_some() || report.candidates.is_empty());
    }
}
