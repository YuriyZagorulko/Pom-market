//! Market rotation (F3, 2026-12-11): a trade-flow gate for admission and a slow, guarded
//! rotation of markets whose bids cannot realistically fill.
//!
//! Pure logic only: the selection loop (`selection/tick.rs`) fetches tapes and books, the store
//! persists [`RotationState`] in `selection_lifecycle.rotation` and the drain set in
//! `engine_state.rotation_draining`. Research and thresholds:
//! `reports/validation/F3-MARKET-ROTATION-PROPOSAL-2026-12-11.md`.
//!
//! Main metric: estimated days for a bid of `reference_shares` resting at the current best bid
//! to fill = (displayed size at the best bid + reference shares) / (daily SELL volume on that
//! leg at or below the best bid over the window). Past prints only (no look-ahead); the queue
//! ahead is the whole displayed size (conservative); complementary (mint) fills are not counted.
//!
//! Rotation never touches a market with a position: it drains (no new first leg; the resting
//! first-leg bid is cancelled through the normal delay and late-print grace) and removes the
//! market only once it has no shares, no hold-first record, no live order and no queued
//! replace. A position that appears during a drain aborts it, and the market is managed as
//! before.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::EngineState;

const DAY: i64 = 86_400;
/// Newest history entries kept in `selection_lifecycle.rotation.history`.
pub const HISTORY_CAP: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MarketRotationConfig {
    /// Off for stored configs that predate F3; the flow gate and rotation run only when on.
    pub enabled: bool,
    pub flow_window_days: u32,
    /// Admission: prints in the window.
    pub min_trades_window: u32,
    /// Admission: distinct days (of the window) with at least one print.
    pub min_active_days: u32,
    /// Admission: best leg's estimated days to fill at most this.
    pub max_admit_est_days: u32,
    /// Exclusion: both legs' estimated days to fill above this.
    pub exclude_est_days: u32,
    /// Exclusion: bad daily evaluations in a row.
    pub min_bad_evaluations: u32,
    /// Exclusion: time between the first and the latest bad evaluation of the streak.
    pub min_bad_span_secs: i64,
    pub evaluation_interval_secs: i64,
    /// Exclusion: time in the universe.
    pub min_tenure_secs: i64,
    /// Exclusion: the replacement candidate's best-leg days times this must not exceed the
    /// market's best-leg days.
    pub min_improvement_factor: u32,
    /// Drains started per rolling 24 h.
    pub max_rotations_per_day: u32,
    pub reference_shares: u32,
    /// A rotated-out market is not re-admitted for this long.
    pub readmit_cooldown_secs: i64,
    /// Universe markets evaluated per scan (the rest wait for the next scan).
    pub max_evaluations_per_scan: u32,
    /// Rotation candidates whose tape is fetched per scan.
    pub max_candidates_per_scan: u32,
}

impl Default for MarketRotationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            flow_window_days: 7,
            min_trades_window: 20,
            min_active_days: 4,
            max_admit_est_days: 7,
            exclude_est_days: 30,
            min_bad_evaluations: 2,
            min_bad_span_secs: DAY,
            evaluation_interval_secs: DAY,
            min_tenure_secs: 72 * 3600,
            min_improvement_factor: 3,
            max_rotations_per_day: 2,
            reference_shares: 100,
            readmit_cooldown_secs: 7 * DAY,
            max_evaluations_per_scan: 10,
            max_candidates_per_scan: 8,
        }
    }
}

impl MarketRotationConfig {
    /// The research defaults, switched on.
    pub fn recommended() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let bad = |what: &str| Err(format!("market_rotation.{what} out of range"));
        if !(1..=30).contains(&self.flow_window_days) {
            return bad("flow_window_days");
        }
        if self.min_active_days > self.flow_window_days {
            return bad("min_active_days");
        }
        if self.max_admit_est_days == 0 || self.exclude_est_days <= self.max_admit_est_days {
            return Err(
                "market_rotation: exclude_est_days must be above max_admit_est_days (hysteresis)"
                    .into(),
            );
        }
        if self.min_bad_evaluations < 2 || self.min_bad_span_secs < DAY {
            return Err(
                "market_rotation: exclusion needs at least two evaluations at least 24 h apart"
                    .into(),
            );
        }
        if self.evaluation_interval_secs < 3600 {
            return bad("evaluation_interval_secs");
        }
        if self.min_tenure_secs < 0 || self.readmit_cooldown_secs < 0 {
            return bad("min_tenure_secs");
        }
        if self.min_improvement_factor < 1 {
            return bad("min_improvement_factor");
        }
        if self.max_rotations_per_day > 10 {
            return bad("max_rotations_per_day");
        }
        if self.reference_shares == 0 {
            return bad("reference_shares");
        }
        if self.max_evaluations_per_scan == 0 || self.max_candidates_per_scan == 0 {
            return bad("max_evaluations_per_scan");
        }
        Ok(())
    }
}

/// One public print: leg (`yes`), taker side, price, size, venue timestamp (s).
#[derive(Clone, Debug, PartialEq)]
pub struct TapePrint {
    pub ts: i64,
    pub yes: bool,
    pub sell: bool,
    pub price: Decimal,
    pub size: Decimal,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LegFlow {
    pub best_bid: Option<Decimal>,
    pub bid_size: Decimal,
    /// SELL volume (shares) on this leg at or below the current best bid in the window.
    pub sell_volume_at_or_below_bid: Decimal,
    /// `None`: no such flow at all (never fills on this evidence).
    pub est_days_to_fill: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FlowMetrics {
    pub computed_at: i64,
    pub window_days: u32,
    pub trades: u32,
    pub active_days: u32,
    pub yes: LegFlow,
    pub no: LegFlow,
    /// False when the tape pagination cap was hit: counts are lower bounds.
    pub tape_complete: bool,
}

impl FlowMetrics {
    /// The better leg's estimate. `None`: neither leg has flow.
    pub fn best_est_days(&self) -> Option<f64> {
        match (self.yes.est_days_to_fill, self.no.est_days_to_fill) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Both legs slower than `days` (a leg without flow counts as slower).
    pub fn both_legs_above(&self, days: f64) -> bool {
        [self.yes.est_days_to_fill, self.no.est_days_to_fill]
            .iter()
            .all(|d| d.is_none_or(|v| v > days))
    }
}

fn leg_flow(
    prints: &[TapePrint],
    yes: bool,
    bid: Option<(Decimal, Decimal)>,
    window_days: u32,
    reference_shares: u32,
) -> LegFlow {
    let Some((price, size)) = bid else {
        return LegFlow::default();
    };
    let volume: Decimal = prints
        .iter()
        .filter(|p| p.yes == yes && p.sell && p.price <= price)
        .map(|p| p.size)
        .sum();
    let per_day = volume.to_f64().unwrap_or(0.0) / f64::from(window_days.max(1));
    let need = size.to_f64().unwrap_or(0.0) + f64::from(reference_shares);
    LegFlow {
        best_bid: Some(price),
        bid_size: size,
        sell_volume_at_or_below_bid: volume,
        est_days_to_fill: (per_day > 0.0).then(|| need / per_day),
    }
}

/// Flow metrics from the window's prints and the current best bids (price, size) per leg.
/// Prints outside `[now - window, now]` are ignored.
pub fn compute_flow(
    prints: &[TapePrint],
    yes_bid: Option<(Decimal, Decimal)>,
    no_bid: Option<(Decimal, Decimal)>,
    now: i64,
    cfg: &MarketRotationConfig,
    tape_complete: bool,
) -> FlowMetrics {
    let since = now - i64::from(cfg.flow_window_days) * DAY;
    let window: Vec<TapePrint> = prints
        .iter()
        .filter(|p| p.ts >= since && p.ts <= now)
        .cloned()
        .collect();
    let days: BTreeSet<i64> = window.iter().map(|p| (now - p.ts) / DAY).collect();
    FlowMetrics {
        computed_at: now,
        window_days: cfg.flow_window_days,
        trades: window.len().min(u32::MAX as usize) as u32,
        active_days: days.len() as u32,
        yes: leg_flow(
            &window,
            true,
            yes_bid,
            cfg.flow_window_days,
            cfg.reference_shares,
        ),
        no: leg_flow(
            &window,
            false,
            no_bid,
            cfg.flow_window_days,
            cfg.reference_shares,
        ),
        tape_complete,
    }
}

/// Flow gate for admission. `Err` carries the reason code.
pub fn admission_check(m: &FlowMetrics, cfg: &MarketRotationConfig) -> Result<(), &'static str> {
    if m.trades < cfg.min_trades_window {
        return Err("flow_trades_below_min");
    }
    if m.active_days < cfg.min_active_days {
        return Err("flow_active_days_below_min");
    }
    match m.best_est_days() {
        Some(d) if d <= f64::from(cfg.max_admit_est_days) => Ok(()),
        _ => Err("flow_est_days_above_max"),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct MarketEvaluation {
    pub first_seen_at: i64,
    pub last_eval_at: i64,
    pub metrics: FlowMetrics,
    /// Consecutive evaluations with both legs above `exclude_est_days`.
    pub bad_streak: u32,
    pub first_bad_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DrainRecord {
    pub started_at: i64,
    pub reason: String,
    pub old_metrics: FlowMetrics,
    pub candidate: String,
    pub candidate_metrics: FlowMetrics,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RotationEvent {
    pub at: i64,
    pub condition_id: String,
    /// `drain_started`, `rotation_executed`, `drain_aborted`, `refused`.
    pub action: String,
    pub reason: String,
    #[serde(default)]
    pub old_metrics: Option<FlowMetrics>,
    #[serde(default)]
    pub candidate: Option<String>,
    #[serde(default)]
    pub candidate_metrics: Option<FlowMetrics>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RotationState {
    pub admitted_at: BTreeMap<String, i64>,
    pub evaluations: BTreeMap<String, MarketEvaluation>,
    pub draining: BTreeMap<String, DrainRecord>,
    pub cooldown_until: BTreeMap<String, i64>,
    /// Last refusal per market (reason, at): a refusal is logged again only when its reason
    /// changes or a day has passed, so a stuck market does not flood the history.
    pub last_refusal: BTreeMap<String, (String, i64)>,
    pub history: Vec<RotationEvent>,
}

impl RotationState {
    pub fn note_admitted(&mut self, condition_id: &str, now: i64) {
        self.admitted_at
            .entry(condition_id.to_string())
            .or_insert(now);
    }

    pub fn in_cooldown(&self, condition_id: &str, now: i64) -> bool {
        self.cooldown_until
            .get(condition_id)
            .is_some_and(|until| *until > now)
    }

    pub fn due_for_evaluation(
        &self,
        condition_id: &str,
        now: i64,
        cfg: &MarketRotationConfig,
    ) -> bool {
        self.evaluations
            .get(condition_id)
            .is_none_or(|e| now - e.last_eval_at >= cfg.evaluation_interval_secs)
    }

    /// Records a daily evaluation and updates the bad streak.
    pub fn record_evaluation(
        &mut self,
        condition_id: &str,
        metrics: FlowMetrics,
        now: i64,
        cfg: &MarketRotationConfig,
    ) {
        let bad = metrics.both_legs_above(f64::from(cfg.exclude_est_days));
        let entry = self
            .evaluations
            .entry(condition_id.to_string())
            .or_insert_with(|| MarketEvaluation {
                first_seen_at: now,
                ..Default::default()
            });
        entry.last_eval_at = now;
        entry.metrics = metrics;
        if bad {
            if entry.bad_streak == 0 {
                entry.first_bad_at = Some(now);
            }
            entry.bad_streak = entry.bad_streak.saturating_add(1);
        } else {
            entry.bad_streak = 0;
            entry.first_bad_at = None;
        }
    }

    pub fn push_event(&mut self, event: RotationEvent) {
        self.history.push(event);
        if self.history.len() > HISTORY_CAP {
            let drop = self.history.len() - HISTORY_CAP;
            self.history.drain(..drop);
        }
    }

    pub fn drains_started_since(&self, since: i64) -> u32 {
        self.history
            .iter()
            .filter(|e| e.action == "drain_started" && e.at > since)
            .count() as u32
    }

    /// Whether a refusal should be logged now (new reason or a day since the last one).
    pub fn should_log_refusal(&self, condition_id: &str, reason: &str, now: i64) -> bool {
        self.last_refusal
            .get(condition_id)
            .is_none_or(|(r, at)| r != reason || now - at >= DAY)
    }

    /// Forgets per-market bookkeeping of markets no longer in the universe (history stays).
    pub fn prune(&mut self, universe: &BTreeSet<String>, now: i64) {
        self.admitted_at.retain(|id, _| universe.contains(id));
        self.evaluations.retain(|id, _| universe.contains(id));
        self.last_refusal.retain(|id, _| universe.contains(id));
        self.cooldown_until.retain(|_, until| *until > now);
    }
}

/// Shares, a hold-first record, or an unpaired lifecycle entry on the market.
pub fn has_position(engine: &EngineState, condition_id: &str) -> bool {
    let shares = engine
        .markets
        .get(condition_id)
        .is_some_and(|m| m.yes_shares > Decimal::ZERO || m.no_shares > Decimal::ZERO);
    shares
        || engine.hold_first.records.contains_key(condition_id)
        || engine.unpaired_report.contains_key(condition_id)
}

/// A market that has never filled or merged anything and has no position, but still occupies
/// a slot only because first-leg buy orders are resting there. These are the safe slot-release
/// candidates (after `min_tenure_secs` and only for a qualified replacement).
pub fn is_unfilled_positionless_with_orders(engine: &EngineState, condition_id: &str) -> bool {
    if has_position(engine, condition_id) {
        return false;
    }
    if engine
        .fills
        .iter()
        .any(|f| f.condition_id == condition_id)
        || engine
            .merges
            .iter()
            .any(|m| m.condition_id == condition_id)
        || engine
            .markets
            .get(condition_id)
            .is_some_and(|m| m.merged_shares > Decimal::ZERO)
    {
        return false;
    }
    engine.orders.iter().any(|o| {
        o.live()
            && o.condition_id == condition_id
            && o.side == super::engine::OrderSide::Buy
            && o.remaining() > Decimal::ZERO
    })
}

/// Every condition for removing a market: no position, no live order (including an order in
/// its cancel delay or late-print grace), no queued replace.
pub fn removal_blocker(engine: &EngineState, condition_id: &str) -> Option<&'static str> {
    if has_position(engine, condition_id) {
        return Some("position_open");
    }
    if engine
        .orders
        .iter()
        .any(|o| o.live() && o.condition_id == condition_id)
    {
        return Some("order_live");
    }
    if engine
        .pending_replaces
        .iter()
        .any(|p| p.condition_id == condition_id)
    {
        return Some("pending_replace");
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub struct DrainDecision {
    pub market: String,
    pub candidate: String,
    pub reason: String,
    pub old_metrics: FlowMetrics,
    pub candidate_metrics: FlowMetrics,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RotationPlan {
    /// Drained markets now clear: remove them.
    pub completes: Vec<String>,
    /// Drains to stop: (market, reason). The market stays and is managed as before.
    pub aborts: Vec<(String, &'static str)>,
    pub drains: Vec<DrainDecision>,
    /// Markets whose flow qualifies them for exclusion but a guard refused: (market, reason).
    pub refusals: Vec<(String, &'static str)>,
}

/// Plans one rotation cycle. `candidates`: markets outside the universe that passed every
/// existing admission filter but the market cap, with their flow metrics.
pub fn plan_rotation(
    cfg: &MarketRotationConfig,
    state: &RotationState,
    universe: &[String],
    engine: &EngineState,
    candidates: &[(String, FlowMetrics)],
    now: i64,
) -> RotationPlan {
    let mut plan = RotationPlan::default();
    if !cfg.enabled {
        return plan;
    }
    let in_universe: BTreeSet<&str> = universe.iter().map(String::as_str).collect();

    for id in state.draining.keys() {
        if !in_universe.contains(id.as_str()) {
            plan.aborts.push((id.clone(), "not_in_universe"));
        } else if has_position(engine, id) {
            plan.aborts
                .push((id.clone(), "position_opened_during_drain"));
        } else if removal_blocker(engine, id).is_none() {
            plan.completes.push(id.clone());
        }
    }

    let exclude = f64::from(cfg.exclude_est_days);
    let mut eligible: Vec<(&String, &MarketEvaluation)> = universe
        .iter()
        .filter(|id| !state.draining.contains_key(*id))
        .filter_map(|id| state.evaluations.get(id).map(|e| (id, e)))
        .filter(|(_, e)| {
            e.bad_streak >= cfg.min_bad_evaluations
                && e.first_bad_at
                    .is_some_and(|first| e.last_eval_at - first >= cfg.min_bad_span_secs)
                && e.metrics.both_legs_above(exclude)
        })
        .collect();
    // Worst first: no flow at all, then the slowest best leg.
    eligible.sort_by(|a, b| {
        let da = a.1.metrics.best_est_days().unwrap_or(f64::INFINITY);
        let db = b.1.metrics.best_est_days().unwrap_or(f64::INFINITY);
        db.partial_cmp(&da)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });

    let mut budget = cfg
        .max_rotations_per_day
        .saturating_sub(state.drains_started_since(now - DAY));
    let mut used: BTreeSet<&str> = BTreeSet::new();
    for (id, eval) in eligible {
        let tenure_from = state
            .admitted_at
            .get(id)
            .copied()
            .unwrap_or(eval.first_seen_at);
        if now - tenure_from < cfg.min_tenure_secs {
            plan.refusals.push((id.clone(), "tenure_below_min"));
            continue;
        }
        if has_position(engine, id) {
            plan.refusals.push((id.clone(), "position_open"));
            continue;
        }
        if engine
            .orders
            .iter()
            .any(|o| o.live() && o.condition_id == *id && o.side == super::engine::OrderSide::Sell)
        {
            plan.refusals.push((id.clone(), "sell_order_live"));
            continue;
        }
        if budget == 0 {
            plan.refusals.push((id.clone(), "daily_rotation_limit"));
            continue;
        }
        let market_days = eval.metrics.best_est_days().unwrap_or(f64::INFINITY);
        let factor = f64::from(cfg.min_improvement_factor);
        let unfilled_orders = is_unfilled_positionless_with_orders(engine, id);
        let best = candidates
            .iter()
            .filter(|(cid, m)| {
                !in_universe.contains(cid.as_str())
                    && !used.contains(cid.as_str())
                    && !state.in_cooldown(cid, now)
                    && admission_check(m, cfg).is_ok()
                    && (unfilled_orders
                        || m.best_est_days()
                            .is_some_and(|d| d * factor <= market_days))
            })
            .min_by(|a, b| {
                let da = a.1.best_est_days().unwrap_or(f64::INFINITY);
                let db = b.1.best_est_days().unwrap_or(f64::INFINITY);
                da.partial_cmp(&db)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
        let Some((cid, cm)) = best else {
            plan.refusals.push((id.clone(), "no_better_candidate"));
            continue;
        };
        used.insert(cid.as_str());
        budget -= 1;
        plan.drains.push(DrainDecision {
            market: id.clone(),
            candidate: cid.clone(),
            reason: format!(
                "both legs above {} days to fill on {} evaluations since {}; candidate {:.1} days",
                cfg.exclude_est_days,
                eval.bad_streak,
                eval.first_bad_at.unwrap_or(0),
                cm.best_est_days().unwrap_or(f64::INFINITY)
            ),
            old_metrics: eval.metrics.clone(),
            candidate_metrics: cm.clone(),
        });
    }

    // Safe slot-release rotation for a positionless, fill-less market whose slot is held only
    // by resting first-leg buy orders. It still waits for the full minimum tenure (72 h by
    // default), never touches a market with shares/hold-first/unpaired records or any fill or
    // merge, and drains only for a candidate that passes every existing qualification gate.
    let mut drained: BTreeSet<String> = plan.drains.iter().map(|d| d.market.clone()).collect();
    let unfilled: Vec<&String> = universe
        .iter()
        .filter(|id| !state.draining.contains_key(*id))
        .filter(|id| !state.evaluations.contains_key(*id))
        .filter(|id| !drained.contains(*id))
        .filter(|id| is_unfilled_positionless_with_orders(engine, id))
        .collect();
    for id in unfilled {
        let tenure_from = state.admitted_at.get(id).copied().unwrap_or(now);
        if now.saturating_sub(tenure_from) < cfg.min_tenure_secs {
            plan.refusals.push((id.clone(), "tenure_below_min"));
            continue;
        }
        if budget == 0 {
            plan.refusals.push((id.clone(), "daily_rotation_limit"));
            continue;
        }
        let best = candidates
            .iter()
            .filter(|(cid, m)| {
                !in_universe.contains(cid.as_str())
                    && !used.contains(cid.as_str())
                    && !state.in_cooldown(cid, now)
                    && admission_check(m, cfg).is_ok()
            })
            .min_by(|a, b| {
                let da = a.1.best_est_days().unwrap_or(f64::INFINITY);
                let db = b.1.best_est_days().unwrap_or(f64::INFINITY);
                da.partial_cmp(&db)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
        let Some((cid, cm)) = best else {
            plan.refusals.push((id.clone(), "no_better_candidate"));
            continue;
        };
        used.insert(cid.as_str());
        budget -= 1;
        drained.insert(id.clone());
        plan.drains.push(DrainDecision {
            market: id.clone(),
            candidate: cid.clone(),
            reason: format!(
                "positionless market has no fills or merges after {} s tenure; draining resting first-leg buys for a qualified replacement",
                now.saturating_sub(tenure_from)
            ),
            old_metrics: FlowMetrics::default(),
            candidate_metrics: cm.clone(),
        });
    }
    plan
}

/// Drain sets to repair after a crash between the two writes: (set in engine, clear in engine).
pub fn reconcile_drains(
    state: &RotationState,
    engine_draining: &BTreeMap<String, i64>,
) -> (Vec<String>, Vec<String>) {
    let to_set = state
        .draining
        .keys()
        .filter(|id| !engine_draining.contains_key(*id))
        .cloned()
        .collect();
    let to_clear = engine_draining
        .keys()
        .filter(|id| !state.draining.contains_key(*id))
        .cloned()
        .collect();
    (to_set, to_clear)
}

#[cfg(test)]
#[path = "rotation_tests.rs"]
mod tests;
