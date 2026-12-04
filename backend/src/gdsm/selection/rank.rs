//! Pre-CLOB shortlist. Ranks Gamma listings with metadata already on the scan
//! payload, then keeps the CLOB batch inside `max_candidates`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use super::super::engine::GdsmConfig;
use super::super::runtime::GammaRankMeta;
use super::super::store::ListedMarket;

/// Coverage window for the rotating slice. Matches the default selection scan
/// interval so successive automatic scans advance, while a retry inside the
/// same window repeats the same batch.
pub(crate) const CANDIDATE_COVERAGE_WINDOW_SECS: i64 = 900;

/// Share of the batch that walks the non-head listings. The rest is a stable
/// quality head. CLOB request count stays `max_candidates`.
const EXPLORE_NUM: usize = 2;
const EXPLORE_DEN: usize = 5;

#[derive(Clone)]
struct Cand {
    market: ListedMarket,
    accepting: bool,
    quality: i64,
}

/// Markets that receive book and tape fetches this scan.
///
/// Already-admitted markets are held back while undiscovered listings still
/// fill the batch. Spare slots (fresh pool smaller than the cap) re-check
/// admitted markets. Paper ticks re-evaluate the full universe separately.
pub(crate) fn select_analysis_batch(
    listed: &[ListedMarket],
    rank: &[GammaRankMeta],
    universe: &[ListedMarket],
    cfg: &GdsmConfig,
    max_candidates: usize,
    now: i64,
) -> Vec<ListedMarket> {
    if max_candidates == 0 || listed.is_empty() {
        return Vec::new();
    }

    let admitted: BTreeSet<&str> = universe.iter().map(|m| m.condition_id.as_str()).collect();
    let mut by_id: BTreeMap<String, Cand> = BTreeMap::new();
    for (i, market) in listed.iter().enumerate() {
        let meta = rank.get(i).cloned().unwrap_or_default();
        let cand = Cand {
            accepting: meta.accepting_orders,
            quality: quality_score(&meta, market.end_ts, cfg, now),
            market: market.clone(),
        };
        let replace = match by_id.get(&market.condition_id) {
            Some(prev) => cmp_cand(prev, &cand) == Ordering::Greater,
            None => true,
        };
        if replace {
            by_id.insert(market.condition_id.clone(), cand);
        }
    }

    let mut fresh = Vec::new();
    let mut admitted_pool = Vec::new();
    for cand in by_id.into_values() {
        if admitted.contains(cand.market.condition_id.as_str()) {
            admitted_pool.push(cand);
        } else {
            fresh.push(cand);
        }
    }
    fresh.sort_by(cmp_cand);
    admitted_pool.sort_by(cmp_cand);

    let epoch = coverage_epoch(now);
    let mut chosen = if fresh.len() <= max_candidates {
        let remain = max_candidates - fresh.len();
        let mut chosen = fresh;
        chosen.extend(take_rotated(&admitted_pool, remain, epoch));
        chosen
    } else {
        let (head_n, explore_n) = split_budget(max_candidates);
        let head_n = head_n.min(fresh.len());
        let mut chosen: Vec<Cand> = fresh[..head_n].to_vec();
        let tail = &fresh[head_n..];
        let explore_n = explore_n.min(max_candidates.saturating_sub(chosen.len()));
        chosen.extend(take_rotated(tail, explore_n, epoch));
        let remain = max_candidates.saturating_sub(chosen.len());
        if remain > 0 {
            chosen.extend(take_rotated(&admitted_pool, remain, epoch));
        }
        chosen
    };

    if chosen.len() > max_candidates {
        chosen.truncate(max_candidates);
    }
    chosen.into_iter().map(|c| c.market).collect()
}

fn coverage_epoch(now: i64) -> u64 {
    if now <= 0 || CANDIDATE_COVERAGE_WINDOW_SECS <= 0 {
        return 0;
    }
    (now / CANDIDATE_COVERAGE_WINDOW_SECS) as u64
}

fn split_budget(budget: usize) -> (usize, usize) {
    if budget <= 1 {
        return (budget, 0);
    }
    let explore = (budget * EXPLORE_NUM / EXPLORE_DEN).max(1).min(budget - 1);
    (budget - explore, explore)
}

fn take_rotated(pool: &[Cand], count: usize, epoch: u64) -> Vec<Cand> {
    if pool.is_empty() || count == 0 {
        return Vec::new();
    }
    let count = count.min(pool.len());
    let start = (epoch as usize).wrapping_mul(count) % pool.len();
    (0..count)
        .map(|i| pool[(start + i) % pool.len()].clone())
        .collect()
}

fn cmp_cand(a: &Cand, b: &Cand) -> Ordering {
    b.accepting
        .cmp(&a.accepting)
        .then_with(|| b.quality.cmp(&a.quality))
        .then_with(|| a.market.condition_id.cmp(&b.market.condition_id))
}

fn quality_score(meta: &GammaRankMeta, end_ts: i64, cfg: &GdsmConfig, now: i64) -> i64 {
    let liq = usd_cents(meta.liquidity_usd);
    let vol = usd_cents(meta.volume_24h_usd);
    let spread = spread_component(meta.spread, cfg.max_spread);
    let horizon = horizon_component(end_ts, cfg, now);
    liq.saturating_mul(2)
        .saturating_add(vol)
        .saturating_add(spread)
        .saturating_add(horizon)
}

fn usd_cents(amount: Decimal) -> i64 {
    if amount <= Decimal::ZERO {
        return 0;
    }
    let capped = amount.min(Decimal::from(5_000_000));
    let cents = (capped * Decimal::from(100)).floor();
    cents.to_i64().unwrap_or(500_000_000).clamp(0, 500_000_000)
}

fn spread_component(spread: Option<Decimal>, max_spread: Decimal) -> i64 {
    const NEUTRAL: i64 = 5_000;
    const SCALE: i64 = 10_000;
    let Some(spread) = spread else {
        return NEUTRAL;
    };
    if spread < Decimal::ZERO {
        return NEUTRAL;
    }
    let cap = if max_spread > Decimal::ZERO {
        max_spread
    } else {
        Decimal::new(6, 2)
    };
    let ratio = (spread / cap).max(Decimal::ZERO).min(Decimal::ONE);
    let score = (Decimal::ONE - ratio) * Decimal::from(SCALE);
    score.floor().to_i64().unwrap_or(0).clamp(0, SCALE)
}

fn horizon_component(end_ts: i64, cfg: &GdsmConfig, now: i64) -> i64 {
    if end_ts <= now {
        return 0;
    }
    let days = (end_ts - now) / 86_400;
    let min_d = cfg.horizon_min_days;
    let max_d = cfg.horizon_max_days;
    if days < min_d || days > max_d || max_d <= min_d {
        return 0;
    }
    let span = max_d - min_d;
    let mid = min_d + span / 2;
    let dist = (days - mid).abs();
    (1_000 - (dist * 1_000) / span.max(1)).clamp(0, 1_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::paper_10k;
    use std::collections::BTreeSet;

    fn market(id: &str, now: i64) -> ListedMarket {
        ListedMarket {
            condition_id: id.into(),
            event_group: "eg".into(),
            title: id.into(),
            yes_token: format!("{id}-y"),
            no_token: format!("{id}-n"),
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        }
    }

    fn meta(liq: i64) -> GammaRankMeta {
        GammaRankMeta {
            liquidity_usd: Decimal::from(liq),
            volume_24h_usd: Decimal::from(100),
            spread: None,
            accepting_orders: true,
        }
    }

    fn pool(
        n: usize,
        now: i64,
        liq: impl Fn(usize) -> i64,
    ) -> (Vec<ListedMarket>, Vec<GammaRankMeta>) {
        let listed = (0..n).map(|i| market(&format!("m{i:04}"), now)).collect();
        let rank = (0..n).map(|i| meta(liq(i))).collect();
        (listed, rank)
    }

    fn ids(batch: &[ListedMarket]) -> Vec<String> {
        batch.iter().map(|m| m.condition_id.clone()).collect()
    }

    fn lex_take(listed: &[ListedMarket], n: usize) -> Vec<String> {
        let mut out: Vec<String> = listed.iter().map(|m| m.condition_id.clone()).collect();
        out.sort();
        out.truncate(n);
        out
    }

    #[test]
    fn high_quality_high_condition_id_is_not_excluded() {
        let now = 1_700_000_000i64;
        let (listed, rank) = pool(40, now, |i| if i == 39 { 250_000 } else { 10 });
        let cfg = paper_10k();
        let lex = lex_take(&listed, 25);
        assert!(!lex.iter().any(|id| id == "m0039"));

        for step in 0..4 {
            let batch = select_analysis_batch(
                &listed,
                &rank,
                &[],
                &cfg,
                25,
                now + step * CANDIDATE_COVERAGE_WINDOW_SECS,
            );
            let selected = ids(&batch);
            assert_eq!(selected.len(), 25);
            assert!(selected.iter().any(|id| id == "m0039"));
            assert_ne!(selected, lex);
        }
    }

    #[test]
    fn selection_is_not_lexicographic_prefix() {
        let now = 1_700_000_000i64;
        let (listed, rank) = pool(40, now, |i| if i == 39 { 250_000 } else { 10 });
        let cfg = paper_10k();
        let selected = ids(&select_analysis_batch(&listed, &rank, &[], &cfg, 25, now));
        let lex = lex_take(&listed, 25);
        assert_eq!(lex.len(), 25);
        assert_eq!(lex.first().map(String::as_str), Some("m0000"));
        assert_eq!(lex.last().map(String::as_str), Some("m0024"));
        assert_ne!(selected, lex);
        assert!(selected.iter().any(|id| id.as_str() > "m0024"));
    }

    #[test]
    fn admitted_markets_do_not_consume_the_new_admission_budget() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut listed = Vec::new();
        let mut rank = Vec::new();
        let mut universe = Vec::new();
        for i in 0..25 {
            let row = market(&format!("a{i:04}"), now);
            universe.push(row.clone());
            listed.push(row);
            rank.push(meta(9_000_000));
        }
        for i in 0..30 {
            listed.push(market(&format!("f{i:04}"), now));
            rank.push(meta(1_000));
        }

        let lex = lex_take(&listed, 25);
        let admitted: BTreeSet<_> = universe.iter().map(|m| m.condition_id.clone()).collect();
        assert!(lex.iter().all(|id| admitted.contains(id)));

        let batch = select_analysis_batch(&listed, &rank, &universe, &cfg, 25, now);
        assert_eq!(batch.len(), 25);
        assert!(batch.iter().all(|m| !admitted.contains(&m.condition_id)));
        assert!(batch.iter().all(|m| m.condition_id.starts_with('f')));
    }

    #[test]
    fn spare_slots_still_recheck_admitted_markets() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut listed = Vec::new();
        let mut rank = Vec::new();
        let mut universe = Vec::new();
        for i in 0..10 {
            let row = market(&format!("a{i:04}"), now);
            universe.push(row.clone());
            listed.push(row);
            rank.push(meta(50_000));
        }
        for i in 0..4 {
            listed.push(market(&format!("f{i:04}"), now));
            rank.push(meta(100));
        }
        let batch = select_analysis_batch(&listed, &rank, &universe, &cfg, 25, now);
        let fresh = batch
            .iter()
            .filter(|m| m.condition_id.starts_with('f'))
            .count();
        let admitted = batch
            .iter()
            .filter(|m| m.condition_id.starts_with('a'))
            .count();
        assert_eq!(fresh, 4);
        assert_eq!(admitted, 10);
        assert!(batch.len() < 25);
    }

    #[test]
    fn repeated_scans_cover_higher_ids_instead_of_one_frozen_prefix() {
        let now = 1_700_000_000i64;
        let (listed, rank) = pool(60, now, |_| 1_000);
        let cfg = paper_10k();
        let lex: BTreeSet<String> = lex_take(&listed, 25).into_iter().collect();
        let mut union = BTreeSet::new();
        let mut varied = false;
        let mut previous: Option<Vec<String>> = None;
        for step in 0..60 {
            let t = now + step * CANDIDATE_COVERAGE_WINDOW_SECS;
            let selected = ids(&select_analysis_batch(&listed, &rank, &[], &cfg, 25, t));
            let again = ids(&select_analysis_batch(&listed, &rank, &[], &cfg, 25, t));
            assert_eq!(selected, again);
            assert_eq!(selected.len(), 25);
            if previous.as_ref().is_some_and(|prev| prev != &selected) {
                varied = true;
            }
            previous = Some(selected.clone());
            union.extend(selected);
        }
        assert!(varied);
        assert!(union.contains("m0059"));
        assert!(union.iter().any(|id| !lex.contains(id)));
    }

    #[test]
    fn analysis_batch_stays_within_the_candidate_cap() {
        let now = 1_700_000_000i64;
        let (listed, rank) = pool(80, now, |i| i as i64 + 1);
        let cfg = paper_10k();
        for cap in [1usize, 25, 50] {
            let batch = select_analysis_batch(&listed, &rank, &[], &cfg, cap, now);
            assert_eq!(batch.len(), cap);
        }
        assert!(select_analysis_batch(&listed, &rank, &[], &cfg, 0, now).is_empty());
    }

    #[test]
    fn reorder_when_rank_metadata_changes_between_epochs() {
        let now = 1_700_000_000i64;
        let (listed_a, rank_a) = pool(40, now, |i| if i == 5 { 50_000 } else { 1_000 });
        let cfg = paper_10k();
        let batch_a = ids(&select_analysis_batch(
            &listed_a,
            &rank_a,
            &[],
            &cfg,
            25,
            now,
        ));
        let mut rank_b = rank_a.clone();
        rank_b[5] = GammaRankMeta {
            liquidity_usd: Decimal::from(5_000_000),
            ..rank_b[5].clone()
        };
        let batch_b = ids(&select_analysis_batch(
            &listed_a,
            &rank_b,
            &[],
            &cfg,
            25,
            now + CANDIDATE_COVERAGE_WINDOW_SECS,
        ));
        assert_ne!(batch_a, batch_b);
        assert!(batch_b.iter().any(|id| id == "m0005"));
    }

    #[test]
    fn closed_book_does_not_outrank_a_live_high_id() {
        let now = 1_700_000_000i64;
        let (mut listed, mut rank) = pool(30, now, |_| 500_000);
        for meta in &mut rank {
            meta.accepting_orders = false;
        }
        listed.push(market("m9999", now));
        rank.push(GammaRankMeta {
            liquidity_usd: Decimal::from(1_000),
            volume_24h_usd: Decimal::from(100),
            spread: None,
            accepting_orders: true,
        });
        let cfg = paper_10k();
        let selected = ids(&select_analysis_batch(&listed, &rank, &[], &cfg, 25, now));
        assert!(selected.iter().any(|id| id == "m9999"));
        let lex = lex_take(&listed, 25);
        assert!(!lex.iter().any(|id| id == "m9999"));
        assert_ne!(selected, lex);
    }
}
