//! Unpaired position lifecycle report (2026-12-10).
//!
//! One row per market whose inventory is not fully paired, refreshed at the end of every step
//! from the step's own books and the marks `refresh_marks` just wrote. It is persisted in
//! `EngineState::unpaired_report` (engine JSON, no migration) so the API and later
//! retrospectives can read age, completion economics and risk without the books.
//!
//! It is a report: it never trades. The trading rules that act on the same numbers are the
//! first-leg qualification (`feasibility::assess_passive_completion_path`) and the residual /
//! adaptive policy (`residual.rs`). Nothing here sells on age or on a loss percentage.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    floor_to_tick, max_second_leg_price, pair_ok, valid_tick, EngineState, GdsmConfig, Leg,
    MarketSnap,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionStatus {
    /// The missing leg's ask already completes the pair inside `max_pair_cost` / `min_net_edge`.
    CompletableNow,
    /// A passive completion bid could rest at the opposite touch (gap within
    /// `first_leg_completion_gap_ticks`): waiting for a seller is economically sound.
    PassiveCompletionAvailable,
    /// The opposite outcome has to fall before any completion is economic.
    WaitingForMissingSide,
    /// No usable book this step; economics not evaluated.
    BookUnavailable,
    /// The excess is below the smallest order that could complete it (`dust.rs`): it cannot be
    /// paired. Shares and cost stay in inventory and in this row (2026-12-12).
    ResidualDust,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnpairedPosition {
    pub condition_id: String,
    pub title: String,
    pub event_group: String,
    pub held_leg: Leg,
    pub missing_leg: Leg,
    pub unpaired_shares: Decimal,
    pub avg_cost: Decimal,
    pub unpaired_cost: Decimal,
    pub first_fill_ts: Option<i64>,
    /// Seconds since the first fill of the held leg (time since first-leg execution).
    pub age_secs: Option<i64>,
    /// Highest price the missing leg may be bought at (`max_second_leg_price`, on the tick).
    pub missing_target_price: Option<Decimal>,
    pub missing_best_bid: Option<Decimal>,
    pub missing_best_ask: Option<Decimal>,
    /// `avg_cost + missing best ask`: completing now by lifting the offer.
    pub completion_cost_now: Option<Decimal>,
    /// `avg_cost + min(missing best bid, target)`: completing with a resting bid at the touch.
    pub completion_cost_passive: Option<Decimal>,
    /// Ticks the missing leg's best bid sits above the target (0 when at or below).
    pub completion_gap_ticks: Option<Decimal>,
    /// Gap when this position was first reported; carried across steps.
    pub first_gap_ticks: Option<Decimal>,
    /// The gap widened since the first report: the market moved against the position.
    pub adverse_move: bool,
    pub mark_mid: Option<Decimal>,
    pub mark_executable_bid: Option<Decimal>,
    pub unrealized_mid: Option<Decimal>,
    pub unrealized_executable_bid: Option<Decimal>,
    pub realized: Decimal,
    pub status: CompletionStatus,
    pub seconds_to_resolution: Option<i64>,
    /// Less market life left than the passive first-leg horizon (`first_leg_horizon_secs`).
    pub approaching_resolution: bool,
    pub updated_ts: i64,
    /// The excess is non-tradable residual dust (`dust.rs`). Accounting fields above are exact.
    #[serde(default)]
    pub dust: bool,
    /// Smallest order that could buy the missing leg (venue minimum or one whole share).
    #[serde(default)]
    pub min_tradable_shares: Option<Decimal>,
}

/// Rebuilds `state.unpaired_report` from this step's books and marks.
pub fn refresh(state: &mut EngineState, cfg: &GdsmConfig, snaps: &[MarketSnap], now: i64) {
    refresh_observations(state, cfg, snaps, now, false);
}

pub(super) fn refresh_observations(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snaps: &[MarketSnap],
    now: i64,
    partial: bool,
) {
    let by: BTreeMap<&str, &MarketSnap> =
        snaps.iter().map(|s| (s.condition_id.as_str(), s)).collect();
    let mut previous = std::mem::take(&mut state.unpaired_report);
    let mut next = BTreeMap::new();
    for (cid, inv) in &state.markets {
        if partial && !by.contains_key(cid.as_str()) {
            if let Some(saved) = previous.remove(cid) {
                next.insert(cid.clone(), saved);
            }
            continue;
        }
        let held_leg = if inv.unpaired(Leg::Yes) > dec_eps() {
            Leg::Yes
        } else if inv.unpaired(Leg::No) > dec_eps() {
            Leg::No
        } else {
            continue;
        };
        let missing_leg = held_leg.other();
        let shares = inv.unpaired(held_leg);
        let avg = inv.avg(held_leg);
        let snap = by.get(cid.as_str()).copied();
        let usable = snap.is_some_and(|s| {
            super::engine::book_active(s, cfg, now)
                || super::engine::book_quiet_confirmed(s, cfg, now)
        });
        let book = snap.map(|s| match missing_leg {
            Leg::Yes => &s.yes,
            Leg::No => &s.no,
        });
        let tick = book.and_then(|b| valid_tick(b.tick_size));
        let target = match (max_second_leg_price(cfg, avg), tick) {
            (Some(cap), Some(t)) => Some(floor_to_tick(cap, t)),
            _ => None,
        };
        let best_bid = book.and_then(|b| b.best_bid().map(|l| l.price));
        let best_ask = book.and_then(|b| b.best_ask().map(|l| l.price));
        let gap = match (best_bid, target, tick) {
            (Some(bid), Some(cap), Some(t)) => Some(((bid - cap) / t).ceil().max(Decimal::ZERO)),
            _ => None,
        };
        let pair = |other: Decimal| match held_leg {
            Leg::Yes => (avg, other),
            Leg::No => (other, avg),
        };
        let min_tradable = super::dust::min_tradable_shares(state, cid, missing_leg);
        let dust = super::dust::is_dust(shares, min_tradable);
        let status = if dust {
            CompletionStatus::ResidualDust
        } else if !usable {
            CompletionStatus::BookUnavailable
        } else if best_ask.is_some_and(|ask| {
            let (y, n) = pair(ask);
            pair_ok(cfg, y, n)
        }) {
            CompletionStatus::CompletableNow
        } else if gap.is_some_and(|g| g <= Decimal::from(cfg.first_leg_completion_gap_ticks)) {
            CompletionStatus::PassiveCompletionAvailable
        } else {
            CompletionStatus::WaitingForMissingSide
        };
        let mark = state.marks.get(cid);
        // Marks value the whole market (both legs); the unpaired report values the held leg's
        // excess only when the market is purely one-sided, otherwise it reports no mark.
        let one_sided = inv.paired() <= dec_eps();
        let mark_mid = mark
            .filter(|m| one_sided && !m.unavailable)
            .and_then(|m| m.mid_value);
        let mark_bid = mark
            .filter(|m| one_sided && !m.unavailable)
            .and_then(|m| m.executable_bid_value);
        let first_gap = previous.get(cid).and_then(|p| p.first_gap_ticks).or(gap);
        let end_ts = snap.map(|s| s.end_ts).filter(|e| *e > 0);
        let to_resolution = end_ts.map(|e| e - now);
        next.insert(
            cid.clone(),
            UnpairedPosition {
                condition_id: cid.clone(),
                title: inv.title.clone(),
                event_group: inv.event_group.clone(),
                held_leg,
                missing_leg,
                unpaired_shares: shares,
                avg_cost: avg,
                unpaired_cost: shares * avg,
                first_fill_ts: inv.first_fill_ts,
                age_secs: inv.first_fill_ts.map(|t| (now - t).max(0)),
                missing_target_price: target,
                missing_best_bid: best_bid,
                missing_best_ask: best_ask,
                completion_cost_now: best_ask.map(|a| avg + a),
                completion_cost_passive: match (best_bid, target) {
                    (Some(b), Some(c)) => Some(avg + b.min(c)),
                    _ => None,
                },
                completion_gap_ticks: gap,
                first_gap_ticks: first_gap,
                adverse_move: matches!((gap, first_gap), (Some(g), Some(f)) if g > f),
                mark_mid,
                mark_executable_bid: mark_bid,
                unrealized_mid: mark_mid.map(|v| v - shares * avg),
                unrealized_executable_bid: mark_bid.map(|v| v - shares * avg),
                realized: inv.realized,
                status,
                seconds_to_resolution: to_resolution,
                approaching_resolution: to_resolution
                    .is_some_and(|secs| secs <= cfg.first_leg_horizon_secs),
                updated_ts: now,
                dust,
                min_tradable_shares: Some(min_tradable),
            },
        );
    }
    state.unpaired_report = next;
}

fn dec_eps() -> Decimal {
    Decimal::new(1, 7)
}
