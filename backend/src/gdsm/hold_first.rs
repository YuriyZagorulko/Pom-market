//! Hold-First Residual Management (HFRM).
//!
//! An unpaired leg is **held**. It is never sold because its price fell, never sold on a
//! timer, never averaged down. The engine keeps seeking the missing leg with a post-only
//! bid at the current touch, only while that touch is inside `max_second_leg_price`, and
//! cancels a resting bid the touch has moved away from: one left above a falling touch, or
//! one left behind a touch that rose above the cap. Either would fill only on the adverse
//! move the research measured.
//!
//! Research basis: `te0n2-research/position-management/` (owner's research folder, outside
//! the repo). Design and thresholds: `docs/GDSM-HOLD-FIRST-RESIDUAL-MANAGEMENT.md`.
//!
//! Enabled by `GdsmConfig::hold_first` (`paper_10k` sets it; stored configs without the
//! field stay off). Paper only: nothing here sends an exchange order.
//!
//! **Tail release (extension point, disabled).** The research left one optional exit, a
//! post-only ask on a held leg that has become near-certain to lose late in its life. It is
//! not implemented. A future implementation belongs in [`tail_release_decision`], must be
//! behind its own config flag (default off), must never cross the spread, and must be
//! recorded as its own decision label.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    dec, inventory_excess_leg, max_second_leg_price, zero, EngineState, GdsmConfig, Inventory,
    InventoryPhase, Leg, MarketSnap, OrderLegRole, OrderSide, OrderStatus, RestingOrder,
    StepReport,
};

pub const DEFAULT_STALE_BID_CANCEL_TICKS: u32 = 2;
pub const MAX_STALE_BID_CANCEL_TICKS: u32 = 50;

/// A new buy on the leg already held unpaired, below that leg's average cost.
pub const REJECT_QUOTE_AVERAGE_DOWN: &str = "REJECT_QUOTE_AVERAGE_DOWN";
/// A new buy on the leg already held unpaired, at or above its average cost.
pub const REJECT_QUOTE_HELD_LEG_ADD: &str = "REJECT_QUOTE_HELD_LEG_ADD";
/// Cancel triggers for a resting buy left above the touch.
pub const CANCEL_STALE_SECOND_LEG: &str = "CANCEL_STALE_SECOND_LEG";
pub const CANCEL_STALE_FIRST_LEG: &str = "CANCEL_STALE_FIRST_LEG";
/// A resting bid on the held leg is withdrawn because the position is being sold.
pub const CANCEL_HELD_LEG_BID: &str = "CANCEL_HELD_LEG_BID";
/// Cancel trigger for an exit ask left over from a non-hold-first policy.
pub const CANCEL_HOLD_FIRST_EXIT_ASK: &str = "CANCEL_HOLD_FIRST_EXIT_ASK";

/// Bounded history of decision changes kept in `engine_state`.
const LOG_CAP: usize = 500;
/// Bounded sample of completion durations kept for the median.
const SAMPLE_CAP: usize = 1000;

/// Decision labels. One per market per step; a record is written only when it changes.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HoldFirstDecision {
    /// Unpaired leg held; no second-leg bid can rest inside the cap right now.
    #[default]
    Hold,
    /// A second-leg bid is resting inside the cap; nothing changed this step.
    SeekSecondLeg,
    /// A new second-leg bid was placed this step.
    PlaceSecondLeg,
    /// The resting second-leg bid is being replaced (cancel first, then place).
    RepriceSecondLeg,
    /// A resting second-leg bid was left above the touch and was cancelled.
    CancelStaleSecondLeg,
    /// The unpaired leg was fully matched this step.
    PairCompleted,
    /// Matched shares wait for a merge.
    MergeEligible,
    /// A buy that the strategy wanted was refused by a configured exposure limit.
    RiskLimitBlocked,
    /// The unpaired excess is below the smallest order that could complete it (`dust.rs`).
    /// Terminal for the episode: nothing is quoted for it; shares and cost stay in inventory.
    ResidualDust,
}

impl HoldFirstDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "HOLD",
            Self::SeekSecondLeg => "SEEK_SECOND_LEG",
            Self::PlaceSecondLeg => "PLACE_SECOND_LEG",
            Self::RepriceSecondLeg => "REPRICE_SECOND_LEG",
            Self::CancelStaleSecondLeg => "CANCEL_STALE_SECOND_LEG",
            Self::PairCompleted => "PAIR_COMPLETED",
            Self::MergeEligible => "MERGE_ELIGIBLE",
            Self::RiskLimitBlocked => "RISK_LIMIT_BLOCKED",
            Self::ResidualDust => "RESIDUAL_DUST",
        }
    }
}

/// One structured position decision.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct HoldFirstRecord {
    /// Position id: `{condition_id}:{held leg}:{first fill ts}`.
    pub position_id: String,
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub held_leg: Option<Leg>,
    pub missing_leg: Option<Leg>,
    pub held_shares: Decimal,
    /// Average entry price of the held leg.
    pub entry_price: Option<Decimal>,
    pub held_best_bid: Option<Decimal>,
    pub missing_best_bid: Option<Decimal>,
    pub missing_best_ask: Option<Decimal>,
    /// `max_second_leg_price(entry_price)`.
    pub second_leg_cap: Option<Decimal>,
    /// Pair cost if the missing leg filled at its touch bid / ask now.
    pub pair_cost_at_bid: Option<Decimal>,
    pub pair_cost_at_ask: Option<Decimal>,
    /// Unpaired cost of this market.
    pub exposure_usd: Decimal,
    /// Worst-case commitment (`market_commitment`) of this market, its event and the book.
    pub market_commitment_usd: Decimal,
    pub event_commitment_usd: Decimal,
    pub total_commitment_usd: Decimal,
    /// Executable-bid mark less cost basis; None when no mark is available.
    pub unrealized_pnl: Option<Decimal>,
    pub age_secs: Option<i64>,
    pub phase: InventoryPhase,
    pub decision: HoldFirstDecision,
    pub reason: String,
    /// The limits in force, e.g. `market<=2000 event<=3000 total<=3000`.
    pub risk_limits: String,
    /// What happened to orders this step (`placed ord-…@0.41`, `cancel ord-…`, `none`).
    pub order_action: String,
    pub second_leg_order_id: Option<String>,
    pub second_leg_limit: Option<Decimal>,
    pub ts: i64,
}

impl HoldFirstRecord {
    /// Fields that decide whether a new record is written.
    fn key(&self) -> (HoldFirstDecision, &str, &str, Option<Decimal>) {
        (
            self.decision,
            self.reason.as_str(),
            self.position_id.as_str(),
            self.second_leg_limit,
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct HoldFirstStats {
    pub stale_second_leg_cancels: u64,
    pub stale_first_leg_cancels: u64,
    pub exit_asks_cancelled: u64,
    pub second_leg_placements: u64,
    pub second_leg_fill_events: u64,
    pub second_leg_shares_filled: Decimal,
    pub average_down_refusals: u64,
    pub held_leg_add_refusals: u64,
    pub risk_limit_blocks: u64,
    pub unpaired_episodes: u64,
    pub completed_episodes: u64,
    /// Episodes that ended with a non-tradable dust residual (`dust.rs`, 2026-12-12). Each is
    /// also counted in `completed_episodes`.
    #[serde(default)]
    pub dust_residual_episodes: u64,
    /// Seconds from first fill to completion, last `SAMPLE_CAP` episodes.
    pub completion_secs: Vec<i64>,
    pub decision_counts: BTreeMap<String, u64>,
}

/// Persisted in `EngineState.hold_first` (serde default: older states load empty).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct HoldFirstState {
    /// Latest record per market.
    #[serde(default)]
    pub records: BTreeMap<String, HoldFirstRecord>,
    /// Decision changes, newest last, bounded.
    #[serde(default)]
    pub log: Vec<HoldFirstRecord>,
    #[serde(default)]
    pub stats: HoldFirstStats,
}

/// Rejects settings the held-leg rules cannot honour. Called on create and on patch.
pub fn validate(cfg: &GdsmConfig) -> Result<(), String> {
    if cfg.stale_bid_cancel_ticks < Decimal::ONE
        || cfg.stale_bid_cancel_ticks > Decimal::from(MAX_STALE_BID_CANCEL_TICKS)
    {
        return Err(format!(
            "stale_bid_cancel_ticks must be between 1 and {MAX_STALE_BID_CANCEL_TICKS}"
        ));
    }
    Ok(())
}

fn stale_ticks(cfg: &GdsmConfig) -> Decimal {
    let max = Decimal::from(MAX_STALE_BID_CANCEL_TICKS);
    cfg.stale_bid_cancel_ticks.max(Decimal::ONE).min(max)
}

fn book(snap: &MarketSnap, leg: Leg) -> &super::engine::Book {
    match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    }
}

/// Averaging down / adding to the held leg. A buy on the leg that is already held unpaired
/// can only grow the unpaired position, so hold-first refuses it. A buy on the **other**
/// leg is the second leg and is permitted (it reduces the residual). Returns the refusal
/// code and explanation, or None when the buy is allowed.
pub fn held_leg_buy_refusal(
    cfg: &GdsmConfig,
    inv: Option<&Inventory>,
    leg: Leg,
    limit: Decimal,
) -> Option<(&'static str, String)> {
    let inv = inv?;
    if inventory_excess_leg(inv) != Some(leg) {
        return None;
    }
    // The unfilled remainder of the market's first purchase, at its original price and
    // inside its original share count, is not an add (`maker_quote::entry_completion`).
    if super::maker_quote::entry_completion_allowed(cfg, inv, leg, limit) {
        return None;
    }
    let avg = inv.avg(leg);
    if limit < avg {
        Some((
            REJECT_QUOTE_AVERAGE_DOWN,
            format!(
                "hold-first: no averaging down; {:?} is held unpaired at avg {} and the bid is {}",
                leg,
                super::audit::dec_str(avg),
                super::audit::dec_str(limit)
            ),
        ))
    } else {
        Some((
            REJECT_QUOTE_HELD_LEG_ADD,
            format!(
                "hold-first: no add to the held leg; {:?} is held unpaired at avg {}; only the missing leg may be bought",
                leg,
                super::audit::dec_str(avg)
            ),
        ))
    }
}

/// Precise reason a hold-first second-leg bid cannot be placed. Keeping the economic
/// reason separate from a post-only book rule prevents “above second-leg cap” (an intentional
/// HOLD) from being reported as an invalid post-only price.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecondLegBidBlock {
    MissingBook,
    NoCap,
    TouchAboveCap,
    NotPostOnly,
}

impl SecondLegBidBlock {
    pub fn code(self) -> &'static str {
        match self {
            Self::MissingBook => "second_leg_book_unavailable",
            Self::NoCap => "second_leg_no_cap",
            Self::TouchAboveCap => "second_leg_above_cap",
            Self::NotPostOnly => "second_leg_not_post_only",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SecondLegBidRejection {
    pub block: SecondLegBidBlock,
    pub detail: String,
    pub touch: Option<Decimal>,
    pub cap: Option<Decimal>,
}

/// Reason-preserving variant of [`second_leg_touch_bid`].
pub fn second_leg_touch_bid_detail(
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    avg_other: Decimal,
) -> Result<Decimal, SecondLegBidRejection> {
    let b = book(snap, leg);
    let Some(touch) = super::engine::post_only_bid(b, super::engine::Regime::Quiet, zero(), zero())
    else {
        return Err(SecondLegBidRejection {
            block: SecondLegBidBlock::MissingBook,
            detail: "missing or invalid book/touch on the inventory-aware second leg".into(),
            touch: None,
            cap: None,
        });
    };
    let Some(cap) = max_second_leg_price(cfg, avg_other) else {
        return Err(SecondLegBidRejection {
            block: SecondLegBidBlock::NoCap,
            detail: format!(
                "max_second_leg_price is zero at filled-leg average {}",
                super::audit::dec_str(avg_other)
            ),
            touch: Some(touch),
            cap: None,
        });
    };
    if touch > cap {
        return Err(SecondLegBidRejection {
            block: SecondLegBidBlock::TouchAboveCap,
            detail: format!(
                "hold-first HOLD: missing-leg touch {} is above the second-leg cap {} (avg filled {})",
                super::audit::dec_str(touch),
                super::audit::dec_str(cap),
                super::audit::dec_str(avg_other)
            ),
            touch: Some(touch),
            cap: Some(cap),
        });
    }
    super::engine::buy_on_tick(b, touch).ok_or_else(|| SecondLegBidRejection {
        block: SecondLegBidBlock::NotPostOnly,
        detail: format!(
            "touch {} cannot be represented as a valid post-only bid on tick {}",
            super::audit::dec_str(touch),
            super::audit::dec_str(b.tick_size)
        ),
        touch: Some(touch),
        cap: Some(cap),
    })
}

/// Second-leg price under hold-first: the unshaded touch bid on the book's own tick,
/// strictly below the ask, and only when that touch is at or below
/// `max_second_leg_price`. When the touch is above the cap there is no bid (HOLD): a bid
/// resting at the cap below the market is filled only when the missing leg falls through
/// it, which is the adverse fill the research measured. Never improves the touch.
pub fn second_leg_touch_bid(
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    avg_other: Decimal,
) -> Option<Decimal> {
    second_leg_touch_bid_detail(cfg, snap, leg, avg_other).ok()
}

// ---- exposure -------------------------------------------------------------------------

/// Live buy orders of every market, in the strategy's order. Built once for a sum over
/// many markets, so the sum is one pass over the orders and not one per market (it is
/// asked for on every sized order; with 200 markets the per-market scan was quadratic).
fn live_buys_by_market(state: &EngineState) -> BTreeMap<&str, Vec<&RestingOrder>> {
    let mut by: BTreeMap<&str, Vec<&RestingOrder>> = BTreeMap::new();
    for o in state
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy)
    {
        by.entry(o.condition_id.as_str()).or_default().push(o);
    }
    by
}

/// Reserve of live buys on `leg` that would *add* unpaired inventory: first-leg orders, plus
/// any part of a second-leg order larger than the deficit it completes. `orders` are the
/// market's live buys in the strategy's order.
fn adding_reserve(inv: Option<&Inventory>, orders: &[&RestingOrder], leg: Leg) -> Decimal {
    let deficit = inv.map(|m| m.unpaired(leg.other())).unwrap_or(zero());
    let mut second_shares = zero();
    let mut total = zero();
    for o in orders.iter().filter(|o| o.leg == leg) {
        if o.leg_role == OrderLegRole::SecondLeg {
            let rem = o.remaining();
            let completing = (deficit - second_shares).max(zero()).min(rem);
            second_shares += completing;
            let excess = rem - completing;
            if rem > zero() && excess > zero() {
                total += o.reserved_usd * excess / rem;
            }
        } else {
            total += o.reserved_usd;
        }
    }
    total
}

fn commitment_of(
    inv: Option<&Inventory>,
    orders: &[&RestingOrder],
    extra: Option<(Leg, Decimal)>,
) -> Decimal {
    let leg_total = |leg: Leg| {
        let held = inv.map(|m| m.unpaired(leg) * m.avg(leg)).unwrap_or(zero());
        let add = adding_reserve(inv, orders, leg);
        let ext = match extra {
            Some((l, r)) if l == leg => r,
            _ => zero(),
        };
        held + add + ext
    };
    leg_total(Leg::Yes).max(leg_total(Leg::No))
}

/// Worst-case unpaired dollars a market can reach from what it holds and what rests:
/// `max over legs (unpaired cost on the leg + adding reserve on the leg)`.
///
/// No double counting: a second-leg bid reduces the residual, so its reserve is not added;
/// the two bids of a paired entry cannot both end unpaired, so the larger leg counts, not
/// the sum. Optional `extra` adds a prospective reserve on one leg.
pub fn market_commitment(
    state: &EngineState,
    condition_id: &str,
    extra: Option<(Leg, Decimal)>,
) -> Decimal {
    let orders: Vec<&RestingOrder> = state
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy && o.condition_id == condition_id)
        .collect();
    commitment_of(state.markets.get(condition_id), &orders, extra)
}

fn group_of(state: &EngineState, condition_id: &str, fallback: &str) -> String {
    state
        .markets
        .get(condition_id)
        .map(|m| m.event_group.clone())
        .unwrap_or_else(|| fallback.to_string())
}

pub fn event_commitment(
    state: &EngineState,
    group: &str,
    extra: Option<(&str, Leg, Decimal)>,
) -> Decimal {
    let mut ids: Vec<&str> = state
        .markets
        .values()
        .filter(|m| m.event_group == group)
        .map(|m| m.condition_id.as_str())
        .collect();
    if let Some((cid, _, _)) = extra {
        if !ids.contains(&cid) {
            ids.push(cid);
        }
    }
    sum_commitments(state, &ids, extra)
}

fn sum_commitments(
    state: &EngineState,
    ids: &[&str],
    extra: Option<(&str, Leg, Decimal)>,
) -> Decimal {
    let by = live_buys_by_market(state);
    ids.iter()
        .map(|cid| {
            let e = extra.and_then(|(c, l, r)| (c == *cid).then_some((l, r)));
            let orders = by.get(cid).map(Vec::as_slice).unwrap_or(&[]);
            commitment_of(state.markets.get(*cid), orders, e)
        })
        .sum()
}

pub fn total_commitment(state: &EngineState, extra: Option<(&str, Leg, Decimal)>) -> Decimal {
    let mut ids: Vec<&str> = state.markets.keys().map(|k| k.as_str()).collect();
    if let Some((cid, _, _)) = extra {
        if !ids.contains(&cid) {
            ids.push(cid);
        }
    }
    sum_commitments(state, &ids, extra)
}

/// A refused exposure check: code, label, observed, limit.
#[derive(Clone, Debug, PartialEq)]
pub struct ExposureRefusal {
    pub code: &'static str,
    pub name: &'static str,
    pub explanation: &'static str,
    pub observed: Decimal,
    pub limit: Decimal,
}

/// True when this buy completes (part of) the missing leg and no more.
pub fn is_completing_buy(
    state: &EngineState,
    condition_id: &str,
    leg: Leg,
    shares: Decimal,
) -> bool {
    let Some(inv) = state.markets.get(condition_id) else {
        return false;
    };
    let deficit = inv.unpaired(leg.other());
    if deficit <= dec("0.0000001") {
        return false;
    }
    let resting: Decimal = state
        .orders
        .iter()
        .filter(|o| {
            o.live()
                && o.side == OrderSide::Buy
                && o.condition_id == condition_id
                && o.leg == leg
                && o.status != OrderStatus::CancelPending
        })
        .map(|o| o.remaining())
        .sum();
    resting + shares <= deficit + dec("0.0000001")
}

/// Hold-first unpaired limits for a new buy. A completing second leg is exempt: it can
/// only reduce unpaired exposure, and blocking it would trap the residual. Every other buy
/// is checked against the worst-case commitment of its market, event and book.
pub fn check_unpaired_limits(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    shares: Decimal,
    reserve: Decimal,
) -> Result<(), ExposureRefusal> {
    if is_completing_buy(state, &snap.condition_id, leg, shares) {
        return Ok(());
    }
    let cid = snap.condition_id.as_str();
    let market = market_commitment(state, cid, Some((leg, reserve)));
    if market > cfg.max_unpaired_per_market_usd {
        return Err(ExposureRefusal {
            code: "REJECT_QUOTE_UNPAIRED_MARKET",
            name: "max_unpaired_per_market_usd",
            explanation:
                "unpaired market limit: worst-case commitment of this market exceeds its cap",
            observed: market,
            limit: cfg.max_unpaired_per_market_usd,
        });
    }
    let total = total_commitment(state, Some((cid, leg, reserve)));
    if total > cfg.max_unpaired_total_usd {
        return Err(ExposureRefusal {
            code: "REJECT_QUOTE_UNPAIRED_TOTAL",
            name: "max_unpaired_total_usd",
            explanation: "unpaired total limit: worst-case commitment of the book exceeds its cap",
            observed: total,
            limit: cfg.max_unpaired_total_usd,
        });
    }
    let group = group_of(state, cid, &snap.event_group);
    let event = event_commitment(state, &group, Some((cid, leg, reserve)));
    if event > cfg.max_event_group_unpaired_usd {
        return Err(ExposureRefusal {
            code: "REJECT_QUOTE_EVENT_GROUP",
            name: "max_event_group_unpaired_usd",
            explanation:
                "event group limit: worst-case unpaired commitment of this event exceeds its cap",
            observed: event,
            limit: cfg.max_event_group_unpaired_usd,
        });
    }
    Ok(())
}

/// Dollars of new first-leg reserve (notional and fee) this market can still take before
/// one of the unpaired limits (market, event group, strategy total) refuses it. Adaptive
/// sizing shrinks an order to this room instead of letting the limit refuse it.
pub fn unpaired_room(state: &EngineState, cfg: &GdsmConfig, snap: &MarketSnap) -> Decimal {
    let cid = snap.condition_id.as_str();
    let market = cfg.max_unpaired_per_market_usd - market_commitment(state, cid, None);
    let total = cfg.max_unpaired_total_usd - total_commitment(state, None);
    let group = group_of(state, cid, &snap.event_group);
    let event = cfg.max_event_group_unpaired_usd - event_commitment(state, &group, None);
    market.min(total).min(event).max(Decimal::ZERO)
}

// ---- order management -----------------------------------------------------------------

/// Cancel every resting buy on this market whose limit sits at least
/// `stale_bid_cancel_ticks` book ticks above the venue best bid. The touch moved down
/// through the bid; left there it would be filled only by sellers who know more.
///
/// Runs on an active book only, before quoting. Not delayed by Smart min-age or confirm
/// (it is a safety cancel). Idempotent: an order already `CancelPending` is skipped. A print
/// inside `cancel_delay_secs` can still fill the order, and that fill is honoured. Returns
/// the cancelled order ids.
pub fn cancel_stale_bids(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: super::engine::Regime,
    report: &mut StepReport,
) -> Vec<String> {
    let threshold = stale_ticks(cfg);
    let mut cancelled = Vec::new();
    for index in 0..state.orders.len() {
        let o = &state.orders[index];
        if o.condition_id != snap.condition_id
            || o.side != OrderSide::Buy
            || !matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
        {
            continue;
        }
        let b = book(snap, o.leg);
        let Some(tick) = super::engine::valid_tick(b.tick_size) else {
            continue;
        };
        let Some(best) = b.best_bid().map(|l| l.price) else {
            continue;
        };
        let above = (o.limit - best) / tick;
        let second = o.leg_role == OrderLegRole::SecondLeg;
        // A second leg left behind a touch that rose above the cap: it can only fill when the
        // missing leg falls back through it, the adverse completion. Withdrawn, not chased.
        let behind_above_cap = second
            && -above >= threshold
            && state
                .markets
                .get(&o.condition_id)
                .and_then(|m| max_second_leg_price(cfg, m.avg(o.leg.other())))
                .is_some_and(|cap| best > cap);
        if above < threshold && !behind_above_cap {
            continue;
        }
        let trigger = if second {
            CANCEL_STALE_SECOND_LEG
        } else {
            CANCEL_STALE_FIRST_LEG
        };
        let reason = if behind_above_cap {
            format!(
                "{trigger}: the touch {} rose above the second-leg cap; limit {} is {} ticks behind it",
                super::audit::dec_str(best),
                super::audit::dec_str(o.limit),
                super::audit::dec_str((-above).floor())
            )
        } else {
            format!(
                "{trigger}: limit {} is {} ticks above the best bid {} (threshold {})",
                super::audit::dec_str(o.limit),
                super::audit::dec_str(above.floor()),
                super::audit::dec_str(best),
                super::audit::dec_str(threshold)
            )
        };
        let id = o.id.clone();
        let leg = o.leg;
        super::engine::schedule_order_cancel(
            state, cfg, now, index, report, regime, trigger, &reason,
        );
        state.orders[index].cancellation_reason = Some(reason.clone());
        state.orders[index].updated_at = now;
        // A queued replacement priced off the old book must not follow the cancel.
        state.pending_replaces.retain(|p| {
            !(p.condition_id == snap.condition_id
                && p.leg == leg
                && p.replaces_order_id.as_deref() == Some(id.as_str()))
        });
        if second {
            state.hold_first.stats.stale_second_leg_cancels += 1;
        } else {
            state.hold_first.stats.stale_first_leg_cancels += 1;
        }
        report.notes.push(format!("{} {reason}", snap.condition_id));
        cancelled.push(id);
    }
    cancelled
}

/// Withdraw exit asks a non-hold-first policy left on this market (`Unwind` from adaptive
/// or controlled unwind, `ResidualExit` from residual review). Operator `ManualSell` and
/// HARD CLOSE `Liquidation` orders are never touched. Idempotent.
pub fn cancel_exit_asks(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    condition_id: &str,
    report: &mut StepReport,
) -> Vec<String> {
    let reason = format!("{CANCEL_HOLD_FIRST_EXIT_ASK}: hold-first never sells an unpaired leg");
    let mut out = Vec::new();
    for index in 0..state.orders.len() {
        let o = &state.orders[index];
        if o.condition_id != condition_id
            || o.side != OrderSide::Sell
            || !matches!(
                o.leg_role,
                OrderLegRole::Unwind | OrderLegRole::ResidualExit
            )
            || !o.live()
            || o.status == OrderStatus::CancelPending
        {
            continue;
        }
        let id = o.id.clone();
        let placed_ts = o.placed_ts;
        state.orders[index].request_cancel(now, now + cfg.cancel_delay_secs);
        state.orders[index].cancellation_reason = Some(reason.clone());
        state.orders[index].updated_at = now;
        state.cancel_meta.insert(
            id.clone(),
            super::analytics::CancelMeta {
                class: "lifecycle".into(),
                reason: reason.clone(),
                placed_ts,
                improvement_ticks: None,
            },
        );
        report.cancelled.push(id.clone());
        state.hold_first.stats.exit_asks_cancelled += 1;
        out.push(id);
    }
    if !out.is_empty() {
        report
            .notes
            .push(format!("{condition_id} {reason}: {}", out.join(", ")));
    }
    out
}

/// Tail-release extension point. Always `None`: tail release is disabled. See the module
/// docs for the rules an implementation must follow.
pub fn tail_release_decision(
    _cfg: &GdsmConfig,
    _inv: &Inventory,
    _snap: &MarketSnap,
    _now: i64,
) -> Option<()> {
    None
}

// ---- decision records -----------------------------------------------------------------

fn risk_limits(cfg: &GdsmConfig) -> String {
    format!(
        "market<={} event<={} owner_event<={} total<={}{}",
        super::audit::dec_str(cfg.max_unpaired_per_market_usd),
        super::audit::dec_str(cfg.max_event_group_unpaired_usd),
        super::audit::dec_str(
            cfg.shared_event_exposure_usd
                .unwrap_or(cfg.max_event_group_unpaired_usd)
        ),
        super::audit::dec_str(cfg.max_unpaired_total_usd),
        match &cfg.exposure_limits_pct {
            Some(p) => format!(
                " (dynamic {}%/{}%/{}%/{}% of bankroll)",
                p.max_unpaired_per_market_pct.normalize(),
                p.max_event_group_unpaired_pct.normalize(),
                p.shared_event_exposure_pct.normalize(),
                p.max_unpaired_total_pct.normalize()
            ),
            None => String::new(),
        }
    )
}

const EXPOSURE_CODES: [&str; 4] = [
    "REJECT_QUOTE_UNPAIRED_MARKET",
    "REJECT_QUOTE_UNPAIRED_TOTAL",
    "REJECT_QUOTE_EVENT_GROUP",
    "REJECT_QUOTE_SHARED_EXPOSURE",
];

fn risk_block_in_step(report: &StepReport, condition_id: &str) -> Option<String> {
    report
        .audits
        .iter()
        .filter(|a| a.condition_id == condition_id)
        .find_map(|a| {
            EXPOSURE_CODES
                .iter()
                .find(|c| a.action == **c || a.decision_reason.contains(**c))
                .map(|c| format!("{c}: {}", a.decision_reason))
        })
}

/// Build this step's decision for every market with inventory or a hold-first event,
/// write a record only when it changed, and update counters. Runs at the end of `step`,
/// after fills, merges, cancels, quotes and marks.
pub fn record_step(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    snaps: &[MarketSnap],
    now: i64,
    report: &mut StepReport,
) {
    let by: BTreeMap<&str, &MarketSnap> =
        snaps.iter().map(|s| (s.condition_id.as_str(), s)).collect();

    // Second-leg fills this step.
    for f in &report.new_fills {
        let role = state
            .orders
            .iter()
            .find(|o| o.id == f.order_id)
            .map(|o| o.leg_role);
        if role == Some(OrderLegRole::SecondLeg) {
            state.hold_first.stats.second_leg_fill_events += 1;
            state.hold_first.stats.second_leg_shares_filled += f.shares;
        }
    }

    let ids: Vec<String> = state
        .markets
        .keys()
        .cloned()
        .chain(state.hold_first.records.keys().cloned())
        .chain(snaps.iter().map(|s| s.condition_id.clone()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let total = total_commitment(state, None);
    for cid in ids {
        // A market refused before its first order has no inventory row yet; it can still
        // carry a RISK_LIMIT_BLOCKED record.
        let inv = match (state.markets.get(&cid), by.get(cid.as_str())) {
            (Some(m), _) => m.clone(),
            (None, Some(s)) => Inventory::new(&s.condition_id, &s.event_group, &s.title),
            (None, None) => {
                state.hold_first.records.remove(&cid);
                continue;
            }
        };
        let prev = state.hold_first.records.get(&cid).cloned();
        let heavy = inventory_excess_leg(&inv);
        let snap = by.get(cid.as_str()).copied();
        // An event step carries only the markets that changed. A position whose market is
        // not in this step keeps its last decision; it is evaluated when its market is.
        if state.scoped_execution && snap.is_none() && prev.is_some() {
            continue;
        }
        let placed: Vec<&super::engine::RestingOrder> = report
            .placed
            .iter()
            .filter_map(|id| state.orders.iter().find(|o| &o.id == id))
            .filter(|o| o.condition_id == cid && o.side == OrderSide::Buy)
            .collect();
        let stale_cancel = report.cancelled.iter().any(|id| {
            state
                .cancel_meta
                .get(id)
                .is_some_and(|m| m.reason.starts_with(CANCEL_STALE_SECOND_LEG))
                && state
                    .orders
                    .iter()
                    .any(|o| &o.id == id && o.condition_id == cid)
        });
        let live_second = state.orders.iter().find(|o| {
            o.condition_id == cid
                && o.side == OrderSide::Buy
                && o.leg_role == OrderLegRole::SecondLeg
                && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
        });
        let risk_block = risk_block_in_step(report, &cid);
        let was_unpaired = prev.as_ref().is_some_and(|p| p.held_leg.is_some());
        let dust = super::dust::residual_dust(state, &cid);
        let paired = inv.paired();

        let mut action = "none".to_string();
        let (decision, reason) = if heavy.is_none() {
            if was_unpaired && inv.unpaired_cost() <= dec("0.0000001") {
                (
                    HoldFirstDecision::PairCompleted,
                    "missing leg filled; unpaired inventory is matched".to_string(),
                )
            } else if paired > dec("0.0000001") && inv.phase == InventoryPhase::PairedMergeEligible
            {
                (
                    HoldFirstDecision::MergeEligible,
                    "matched shares wait for merge economics".to_string(),
                )
            } else if let Some(r) = risk_block.clone() {
                (HoldFirstDecision::RiskLimitBlocked, r)
            } else {
                // Flat or balanced with nothing to report: no record.
                state.hold_first.records.remove(&cid);
                continue;
            }
        } else if let Some((held, excess, min)) = dust.filter(|_| live_second.is_none()) {
            (
                HoldFirstDecision::ResidualDust,
                format!(
                    "residual dust: {} {} shares left, below the minimum order {} for the missing leg; \
                     held at cost, not completable",
                    super::audit::dec_str(excess),
                    super::audit::leg_label(held),
                    super::audit::dec_str(min)
                ),
            )
        } else if stale_cancel {
            action = "cancel stale second-leg bid".into();
            (
                HoldFirstDecision::CancelStaleSecondLeg,
                "the touch moved below the resting second-leg bid; cancelled before re-quoting"
                    .to_string(),
            )
        } else if let Some(o) = placed
            .iter()
            .find(|o| o.leg_role == OrderLegRole::SecondLeg)
        {
            action = format!("placed {}@{}", o.id, super::audit::dec_str(o.limit));
            if o.replaces_order_id.is_some() {
                (
                    HoldFirstDecision::RepriceSecondLeg,
                    "second-leg bid replaced at the new touch inside the cap".to_string(),
                )
            } else {
                (
                    HoldFirstDecision::PlaceSecondLeg,
                    "second-leg bid placed at the touch inside the cap".to_string(),
                )
            }
        } else if state.orders.iter().any(|o| {
            o.condition_id == cid
                && o.leg_role == OrderLegRole::SecondLeg
                && o.status == OrderStatus::CancelPending
                && state
                    .pending_replaces
                    .iter()
                    .any(|p| p.replaces_order_id.as_deref() == Some(o.id.as_str()))
        }) {
            action = "cancel pending; replacement queued".into();
            (
                HoldFirstDecision::RepriceSecondLeg,
                "second-leg bid is being replaced; cancel first, then place".to_string(),
            )
        } else if let Some(r) = risk_block.clone() {
            (HoldFirstDecision::RiskLimitBlocked, r)
        } else if live_second.is_some() {
            (
                HoldFirstDecision::SeekSecondLeg,
                "second-leg bid rests inside the cap".to_string(),
            )
        } else {
            let reason = heavy
                .map(|h| hold_reason(cfg, &inv, h, snap))
                .unwrap_or_default();
            (HoldFirstDecision::Hold, reason)
        };

        let rec = build_record(
            state,
            cfg,
            &inv,
            heavy,
            snap,
            now,
            decision,
            reason,
            action,
            total,
            live_second.map(|o| (o.id.clone(), o.limit)),
        );
        let changed = prev.as_ref().map(|p| p.key() != rec.key()).unwrap_or(true);
        let dust_now = decision == HoldFirstDecision::ResidualDust
            && prev.as_ref().map(|p| p.decision) != Some(HoldFirstDecision::ResidualDust);
        if dust_now {
            state.hold_first.stats.dust_residual_episodes += 1;
        }
        if decision == HoldFirstDecision::PairCompleted || dust_now {
            state.hold_first.stats.completed_episodes += 1;
            // Age at the last unpaired record plus the time since that record.
            if let Some(p) = prev.as_ref() {
                if let Some(age) = p.age_secs {
                    push_sample(
                        &mut state.hold_first.stats.completion_secs,
                        age + (now - p.ts).max(0),
                    );
                }
            }
        }
        if heavy.is_some() && !was_unpaired {
            state.hold_first.stats.unpaired_episodes += 1;
        }
        if matches!(
            decision,
            HoldFirstDecision::PlaceSecondLeg | HoldFirstDecision::RepriceSecondLeg
        ) && !rec.order_action.starts_with("cancel")
        {
            state.hold_first.stats.second_leg_placements += 1;
        }
        if changed {
            if decision == HoldFirstDecision::RiskLimitBlocked {
                state.hold_first.stats.risk_limit_blocks += 1;
            }
            *state
                .hold_first
                .stats
                .decision_counts
                .entry(decision.as_str().into())
                .or_default() += 1;
            tracing::info!(
                target: "gdsm::hold_first",
                position_id = %rec.position_id,
                condition_id = %rec.condition_id,
                decision = decision.as_str(),
                reason = %rec.reason,
                order_action = %rec.order_action,
                "gdsm hold-first decision"
            );
            report.notes.push(format!(
                "{} hold-first {}: {}",
                cid,
                decision.as_str(),
                rec.reason
            ));
            state.hold_first.log.push(rec.clone());
            let excess = state.hold_first.log.len().saturating_sub(LOG_CAP);
            if excess > 0 {
                state.hold_first.log.drain(..excess);
            }
        }
        state.hold_first.records.insert(cid, rec);
    }
}

fn push_sample(v: &mut Vec<i64>, x: i64) {
    v.push(x);
    let excess = v.len().saturating_sub(SAMPLE_CAP);
    if excess > 0 {
        v.drain(..excess);
    }
}

fn hold_reason(cfg: &GdsmConfig, inv: &Inventory, heavy: Leg, snap: Option<&MarketSnap>) -> String {
    let missing = heavy.other();
    let avg = inv.avg(heavy);
    let Some(cap) = max_second_leg_price(cfg, avg) else {
        return format!(
            "hold: entry {} leaves no second-leg price inside max_pair_cost {} / min_net_edge {}",
            super::audit::dec_str(avg),
            super::audit::dec_str(cfg.max_pair_cost),
            super::audit::dec_str(cfg.min_net_edge)
        );
    };
    let Some(snap) = snap else {
        return "hold: no book for this market this step".into();
    };
    let b = book(snap, missing);
    match (b.best_bid().map(|l| l.price), b.best_ask().map(|l| l.price)) {
        (Some(bid), _) if bid > cap => format!(
            "hold: missing-leg touch {} is above the cap {}; wait for it to come down",
            super::audit::dec_str(bid),
            super::audit::dec_str(cap)
        ),
        (None, _) => "hold: missing leg has no bid to join".into(),
        (Some(_), None) => "hold: missing leg has no ask; post-only price undefined".into(),
        _ => "hold: no second-leg bid this step (book not quotable, limit or capital check); see audits".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_record(
    state: &EngineState,
    cfg: &GdsmConfig,
    inv: &Inventory,
    heavy: Option<Leg>,
    snap: Option<&MarketSnap>,
    now: i64,
    decision: HoldFirstDecision,
    reason: String,
    order_action: String,
    total: Decimal,
    second: Option<(String, Decimal)>,
) -> HoldFirstRecord {
    let start = inv.first_fill_ts.or(inv.unpaired_since);
    let position_id = format!(
        "{}:{}:{}",
        inv.condition_id,
        heavy
            .map(|l| format!("{l:?}").to_ascii_lowercase())
            .unwrap_or_else(|| "paired".into()),
        start.unwrap_or(0)
    );
    let entry = heavy.map(|l| inv.avg(l));
    let missing = heavy.map(|l| l.other());
    let (held_bid, miss_bid, miss_ask) = match (snap, heavy) {
        (Some(s), Some(h)) => (
            book(s, h).best_bid().map(|l| l.price),
            book(s, h.other()).best_bid().map(|l| l.price),
            book(s, h.other()).best_ask().map(|l| l.price),
        ),
        _ => (None, None, None),
    };
    let fr = |a: Decimal, b: Decimal| a + b + super::engine::friction(cfg, a, b);
    let unrealized = state.marks.get(&inv.condition_id).and_then(|m| {
        m.executable_bid_value
            .filter(|_| !m.unavailable)
            .map(|v| v - (inv.yes_cost + inv.no_cost))
    });
    HoldFirstRecord {
        position_id,
        condition_id: inv.condition_id.clone(),
        event_group: inv.event_group.clone(),
        title: inv.title.clone(),
        held_leg: heavy,
        missing_leg: missing,
        held_shares: heavy.map(|l| inv.unpaired(l)).unwrap_or(zero()),
        entry_price: entry,
        held_best_bid: held_bid,
        missing_best_bid: miss_bid,
        missing_best_ask: miss_ask,
        second_leg_cap: entry.and_then(|a| max_second_leg_price(cfg, a)),
        pair_cost_at_bid: entry.zip(miss_bid).map(|(a, b)| fr(a, b)),
        pair_cost_at_ask: entry.zip(miss_ask).map(|(a, b)| fr(a, b)),
        exposure_usd: inv.unpaired_cost(),
        market_commitment_usd: market_commitment(state, &inv.condition_id, None),
        event_commitment_usd: event_commitment(state, &inv.event_group, None),
        total_commitment_usd: total,
        unrealized_pnl: unrealized,
        age_secs: start.map(|t| (now - t).max(0)),
        phase: inv.phase,
        decision,
        reason,
        risk_limits: risk_limits(cfg),
        order_action,
        second_leg_order_id: second.as_ref().map(|s| s.0.clone()),
        second_leg_limit: second.map(|s| s.1),
        ts: now,
    }
}

// ---- metrics --------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct HoldFirstMetrics {
    pub unpaired_positions: u64,
    pub unpaired_capital_usd: Decimal,
    pub avg_unpaired_age_secs: Option<i64>,
    pub median_unpaired_age_secs: Option<i64>,
    pub unpaired_episodes: u64,
    pub completed_episodes: u64,
    /// Episodes closed as non-tradable dust (also in `completed_episodes`).
    #[serde(default)]
    pub dust_residual_episodes: u64,
    /// Markets whose current excess is dust; its cost is still in `unpaired_capital_usd`.
    #[serde(default)]
    pub dust_residual_positions: u64,
    /// completed / started episodes; None before the first episode.
    pub completion_rate: Option<Decimal>,
    pub median_completion_secs: Option<i64>,
    /// Merged pair cost per share, bucketed: `<0.90`, `0.90-0.95`, `0.95-0.97`, `0.97-0.98`, `>0.98`.
    pub pair_cost_buckets: BTreeMap<String, u64>,
    pub avg_pair_cost: Option<Decimal>,
    pub capital_by_market: BTreeMap<String, Decimal>,
    pub capital_by_event: BTreeMap<String, Decimal>,
    pub total_commitment_usd: Decimal,
    pub stale_second_leg_cancels: u64,
    pub stale_first_leg_cancels: u64,
    pub exit_asks_cancelled: u64,
    pub second_leg_placements: u64,
    pub second_leg_fill_events: u64,
    /// second-leg fill events / second-leg placements.
    pub fills_per_placement: Option<Decimal>,
    pub average_down_refusals: u64,
    pub held_leg_add_refusals: u64,
    pub risk_limit_blocks: u64,
    pub decision_counts: BTreeMap<String, u64>,
}

fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2
    })
}

pub fn compute_metrics(state: &EngineState, now: i64) -> HoldFirstMetrics {
    let st = &state.hold_first.stats;
    let mut ages = Vec::new();
    let mut capital = zero();
    let mut by_market = BTreeMap::new();
    let mut by_event: BTreeMap<String, Decimal> = BTreeMap::new();
    for inv in state.markets.values() {
        let c = inv.unpaired_cost();
        if c <= dec("0.0000001") {
            continue;
        }
        capital += c;
        by_market.insert(inv.condition_id.clone(), c);
        *by_event.entry(inv.event_group.clone()).or_default() += c;
        if let Some(t) = inv.first_fill_ts.or(inv.unpaired_since) {
            ages.push((now - t).max(0));
        }
    }
    let mut buckets: BTreeMap<String, u64> = BTreeMap::new();
    let mut cost_sum = zero();
    let mut cost_n = 0u64;
    for m in &state.merges {
        if m.shares <= zero() {
            continue;
        }
        let pc = (m.yes_cost + m.no_cost) / m.shares;
        cost_sum += pc;
        cost_n += 1;
        let b = if pc < dec("0.90") {
            "<0.90"
        } else if pc < dec("0.95") {
            "0.90-0.95"
        } else if pc < dec("0.97") {
            "0.95-0.97"
        } else if pc <= dec("0.98") {
            "0.97-0.98"
        } else {
            ">0.98"
        };
        *buckets.entry(b.into()).or_default() += 1;
    }
    let avg_age = (!ages.is_empty()).then(|| ages.iter().sum::<i64>() / ages.len() as i64);
    HoldFirstMetrics {
        unpaired_positions: ages.len() as u64,
        unpaired_capital_usd: capital,
        avg_unpaired_age_secs: avg_age,
        median_unpaired_age_secs: median(ages),
        unpaired_episodes: st.unpaired_episodes,
        completed_episodes: st.completed_episodes,
        dust_residual_episodes: st.dust_residual_episodes,
        dust_residual_positions: state
            .markets
            .keys()
            .filter(|cid| super::dust::residual_dust(state, cid).is_some())
            .count() as u64,
        completion_rate: (st.unpaired_episodes > 0)
            .then(|| Decimal::from(st.completed_episodes) / Decimal::from(st.unpaired_episodes)),
        median_completion_secs: median(st.completion_secs.clone()),
        pair_cost_buckets: buckets,
        avg_pair_cost: (cost_n > 0).then(|| cost_sum / Decimal::from(cost_n)),
        capital_by_market: by_market,
        capital_by_event: by_event,
        total_commitment_usd: total_commitment(state, None),
        stale_second_leg_cancels: st.stale_second_leg_cancels,
        stale_first_leg_cancels: st.stale_first_leg_cancels,
        exit_asks_cancelled: st.exit_asks_cancelled,
        second_leg_placements: st.second_leg_placements,
        second_leg_fill_events: st.second_leg_fill_events,
        fills_per_placement: (st.second_leg_placements > 0).then(|| {
            Decimal::from(st.second_leg_fill_events) / Decimal::from(st.second_leg_placements)
        }),
        average_down_refusals: st.average_down_refusals,
        held_leg_add_refusals: st.held_leg_add_refusals,
        risk_limit_blocks: st.risk_limit_blocks,
        decision_counts: st.decision_counts.clone(),
    }
}
