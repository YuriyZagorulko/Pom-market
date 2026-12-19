//! The exit engine of GDSM Adaptive Maker Inventory Trading (2026-12-18): SELL, MERGE or
//! HOLD for a held position.
//!
//! Settings: `GdsmConfig::hybrid_exit`; a config stored without the block reads as the
//! defaults. The position rules of `hold_first.rs` stay in force: the held leg is never
//! bought again below its cost (no averaging down), the second leg rests only at the touch
//! inside its cap, and a bid the touch left behind is withdrawn. The MERGE ceiling
//! (`max_pair_cost`) binds only a bid that completes a pair; it is not an entry rule.
//!
//! Every step, for each market with an unpaired leg, two ways of closing **the same
//! shares** are priced as resting maker orders at the touch:
//!
//! - SELL: a post-only ask on the held leg, joined to the best ask. Net per share is the
//!   ask less the fee.
//! - MERGE: the second-leg bid at the opposite touch, then a merge. Net per share is
//!   `1 − merge fee − bid − fee`. It needs cash for the second leg.
//!
//! Both are maker prices at the touch, so neither is treated as certain while the other is
//! only possible. The higher net wins; a tie goes to SELL, which needs no cash. When
//! neither is profitable the position is held; an optional take-profit ask rests at the
//! profit floor.
//!
//! # Shares are claimed once
//!
//! `live asks on the held leg + live bids on the missing leg <= unpaired shares`, counting
//! orders whose cancel is still pending (a late print can fill them). An ask is sized from
//! the shares no live bid claims; a second-leg bid is sized from the shares no live ask
//! claims ([`second_leg_share_cap`], applied where every bid is placed). A sale of the
//! first leg and a fill of the second leg therefore cannot both happen for the same share,
//! and no opposite position can appear.
//!
//! # Loss exits are research only
//!
//! `loss_exit` allows a position that is under water to be closed at a loss, by a maker
//! ask below cost or by a second leg whose pair costs more than `$1`. It is not a
//! stop-loss: it needs a risk reason (the market is close to its end, or the unpaired
//! exposure is near its limit), never the age of the position or the size of the loss
//! alone. The loss per share and the total loss are bounded. A stored strategy accepts it
//! only when the process runs with `GDSM_RESEARCH_LOSS_EXITS=true`
//! ([`research_loss_exits_permitted`]); no profile of the main PAPER bot sets it.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    dec, fee_on, inventory_excess_leg, max_second_leg_price, min_d, one, sell_on_tick, zero, Book,
    EngineState, GdsmConfig, Leg, MarketSnap, OrderLegRole, OrderSide, OrderStatus, RestingOrder,
    StepReport,
};

pub const CANCEL_HYBRID_EXIT_ASK: &str = "CANCEL_HYBRID_EXIT_ASK";
pub const CANCEL_HYBRID_SECOND_LEG: &str = "CANCEL_HYBRID_SECOND_LEG";
pub const REJECT_QUOTE_SHARES_CLAIMED: &str = "REJECT_QUOTE_SHARES_CLAIMED_BY_EXIT_ASK";
pub const REJECT_QUOTE_REENTRY_COOLDOWN: &str = "REJECT_QUOTE_REENTRY_COOLDOWN";
pub const REJECT_QUOTE_REENTRY_ABOVE_EXIT: &str = "REJECT_QUOTE_REENTRY_ABOVE_EXIT";

/// Environment switch that lets a stored strategy carry `loss_exit`.
pub const RESEARCH_LOSS_EXITS_ENV: &str = "GDSM_RESEARCH_LOSS_EXITS";

/// An ask is moved down to the touch only when it is at least this many ticks behind it.
const ASK_REPRICE_TICKS: i64 = 2;

fn eps() -> Decimal {
    dec("0.0000001")
}

fn default_min_profit_per_share() -> Decimal {
    dec("0.02")
}

fn default_min_profit_roi() -> Decimal {
    dec("0.02")
}

fn default_sell_fraction() -> Decimal {
    one()
}

fn default_true() -> bool {
    true
}

/// Settings of the hybrid exit. Absent (`None` on the config) the engine behaves exactly
/// as before.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HybridExitConfig {
    /// Smallest profit per share, after the fee, a profitable ask may take. USD, 0..=0.5.
    #[serde(default = "default_min_profit_per_share")]
    pub min_profit_per_share: Decimal,
    /// Smallest profit as a fraction of the average cost (0.02 = 2 %). 0..=1. The larger
    /// of the two minimums applies.
    #[serde(default = "default_min_profit_roi")]
    pub min_profit_roi: Decimal,
    /// Share of the unpaired quantity one ask offers (0 < f <= 1). Below 1 the rest stays
    /// free for the second leg or for the next ask.
    #[serde(default = "default_sell_fraction")]
    pub sell_fraction: Decimal,
    /// While neither exit is profitable at the touch, rest an ask at the profit floor.
    #[serde(default = "default_true")]
    pub rest_take_profit: bool,
    /// MERGE is chosen over SELL only when its net per share is higher by more than this.
    #[serde(default)]
    pub merge_preference_edge: Decimal,
    /// After an exit sale, no new first leg on the sold outcome for this long. 0 = off.
    #[serde(default)]
    pub reentry_cooldown_secs: i64,
    /// After an exit sale, a new first leg on the sold outcome inside this window must be
    /// priced below the sale. 0 = off.
    #[serde(default)]
    pub reentry_below_exit_secs: i64,
    /// Research switch. `false` never sells an unpaired leg: MERGE or HOLD only, the exit
    /// of the former merge-first strategy. On in every profile.
    #[serde(default = "default_true")]
    pub allow_sell: bool,
    /// Research only. See the module documentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_exit: Option<LossExitConfig>,
}

impl Default for HybridExitConfig {
    fn default() -> Self {
        Self {
            min_profit_per_share: default_min_profit_per_share(),
            min_profit_roi: default_min_profit_roi(),
            sell_fraction: default_sell_fraction(),
            rest_take_profit: true,
            merge_preference_edge: zero(),
            reentry_cooldown_secs: 0,
            reentry_below_exit_secs: 0,
            allow_sell: true,
            loss_exit: None,
        }
    }
}

/// Research-only loss reduction. At least one risk reason must be configured.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LossExitConfig {
    /// A maker ask below the average cost is allowed.
    #[serde(default)]
    pub allow_sell: bool,
    /// A second leg whose pair costs more than `$1` is allowed.
    #[serde(default)]
    pub allow_merge: bool,
    /// Largest loss per share as a fraction of the average cost (0 < x <= 0.5). A bound on
    /// the loss, never a reason to exit.
    pub max_loss_pct: Decimal,
    /// Largest total loss, in USD, all loss exits of the strategy may realize.
    pub loss_budget_usd: Decimal,
    /// Risk reason: the market ends within this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_resolution_secs: Option<i64>,
    /// Risk reason: total unpaired cost is at least this percent (0 < p <= 100) of
    /// `max_unpaired_total_usd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_pressure_pct: Option<Decimal>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitAction {
    Sell,
    Merge,
    Hold,
}

impl ExitAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sell => "sell",
            Self::Merge => "merge",
            Self::Hold => "hold",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitMode {
    Profit,
    LossReduction,
}

/// One way of closing the position, priced as a maker order at the touch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExitAlternative {
    /// Limit of the maker order: the ask (SELL) or the second-leg bid (MERGE).
    pub price: Decimal,
    /// What one closed share returns after fees.
    pub net_per_share: Decimal,
    /// `net_per_share` less the average cost of the held leg.
    pub pnl_per_share: Decimal,
    /// Cash the order needs per share (0 for SELL).
    pub capital_per_share: Decimal,
    pub eligible: bool,
    /// Why it is not eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
}

/// The decision of one step, kept on the market for inspection. Its numbers are recomputed
/// every step; only a change of `action` or `mode` is a durable change.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExitDecision {
    pub ts: i64,
    pub leg: Leg,
    /// Unpaired shares both alternatives were priced for.
    pub shares: Decimal,
    pub avg_cost: Decimal,
    pub action: ExitAction,
    pub mode: ExitMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sell: Option<ExitAlternative>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<ExitAlternative>,
    pub reason: String,
    /// The risk reason of a loss reduction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_reason: Option<String>,
    /// Seconds until the market ends, when the end is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secs_to_end: Option<i64>,
}

/// The last exit sale of a market: what a re-entry is measured against.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExitMark {
    pub ts: i64,
    pub leg: Leg,
    pub price: Decimal,
}

/// Permission for one market's second leg to complete a pair above the normal ceiling.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LossGrant {
    /// All-in pair cost the second leg and the merge may reach.
    pub max_pair_cost: Decimal,
    /// Most shares the second leg may buy under the grant (the loss budget).
    pub max_shares: Decimal,
    pub granted_ts: i64,
    pub reason: String,
}

/// Hybrid state of one market, stored on its `Inventory`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HybridMarket {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ExitDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<ExitMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss_grant: Option<LossGrant>,
}

impl HybridMarket {
    /// Equal in everything a restart must not lose: the action and mode of the decision,
    /// the last exit and the grant. The numbers of an unchanged decision are recomputed.
    pub fn durable_eq(&self, other: &Self) -> bool {
        let key = |d: &Option<ExitDecision>| d.as_ref().map(|d| (d.action, d.mode, d.leg));
        key(&self.decision) == key(&other.decision)
            && self.last_exit == other.last_exit
            && self.loss_grant == other.loss_grant
    }
}

/// Result per mechanism. Counted when a fill or a merge is booked.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HybridStats {
    #[serde(default)]
    pub profit_sell_fills: u64,
    #[serde(default)]
    pub profit_sell_shares: Decimal,
    #[serde(default)]
    pub profit_sell_pnl: Decimal,
    #[serde(default)]
    pub loss_sell_fills: u64,
    #[serde(default)]
    pub loss_sell_shares: Decimal,
    #[serde(default)]
    pub loss_sell_pnl: Decimal,
    #[serde(default)]
    pub loss_merges: u64,
    #[serde(default)]
    pub loss_merge_shares: Decimal,
    #[serde(default)]
    pub loss_merge_pnl: Decimal,
    #[serde(default)]
    pub asks_placed: u64,
    #[serde(default)]
    pub asks_cancelled: u64,
    #[serde(default)]
    pub second_legs_cancelled: u64,
    #[serde(default)]
    pub decisions_sell: u64,
    #[serde(default)]
    pub decisions_merge: u64,
    #[serde(default)]
    pub decisions_hold: u64,
    #[serde(default)]
    pub decisions_loss: u64,
    #[serde(default)]
    pub reentry_refusals: u64,
    #[serde(default)]
    pub share_claim_refusals: u64,
}

/// Strategy-wide hybrid state.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HybridState {
    /// Loss realized by loss exits so far, as a positive number. Durable: it is what the
    /// loss budget is measured against.
    #[serde(default)]
    pub loss_spent_usd: Decimal,
    #[serde(default)]
    pub stats: HybridStats,
}

/// The exit settings in force: the stored block, or the defaults for a config saved
/// before the block existed.
pub fn settings(cfg: &GdsmConfig) -> &HybridExitConfig {
    &cfg.hybrid_exit
}

pub fn is_exit_role(role: OrderLegRole) -> bool {
    matches!(
        role,
        OrderLegRole::HybridExit | OrderLegRole::HybridLossExit
    )
}

/// Whether this process may store a strategy with `loss_exit`.
pub fn research_loss_exits_permitted() -> bool {
    std::env::var(RESEARCH_LOSS_EXITS_ENV)
        .map(|v| matches!(v.trim(), "true" | "1" | "TRUE" | "True"))
        .unwrap_or(false)
}

/// Refuses a config with `loss_exit` unless the research switch is on. Called where a
/// strategy is created, patched or started; the pure engine and replays do not call it.
pub fn check_research_gate(cfg: &GdsmConfig) -> Result<(), String> {
    let has_loss = cfg.hybrid_exit.loss_exit.is_some();
    if has_loss && !research_loss_exits_permitted() {
        return Err(format!(
            "hybrid_exit.loss_exit is a research setting: it is accepted only when the \
             process runs with {RESEARCH_LOSS_EXITS_ENV}=true"
        ));
    }
    Ok(())
}

/// Rejects settings the hybrid exit cannot honour. Part of `validate_settings`.
pub fn validate(cfg: &GdsmConfig) -> Result<(), String> {
    let h = &cfg.hybrid_exit;
    if h.min_profit_per_share < zero() || h.min_profit_per_share > dec("0.5") {
        return Err("hybrid_exit.min_profit_per_share must be between 0 and 0.5".into());
    }
    if h.min_profit_roi < zero() || h.min_profit_roi > one() {
        return Err("hybrid_exit.min_profit_roi must be between 0 and 1".into());
    }
    if h.sell_fraction <= zero() || h.sell_fraction > one() {
        return Err("hybrid_exit.sell_fraction must be above 0 and at most 1".into());
    }
    if h.merge_preference_edge < zero() || h.merge_preference_edge > dec("0.5") {
        return Err("hybrid_exit.merge_preference_edge must be between 0 and 0.5".into());
    }
    if h.reentry_cooldown_secs < 0 || h.reentry_below_exit_secs < 0 {
        return Err("hybrid_exit re-entry windows must not be negative".into());
    }
    if let Some(l) = h.loss_exit.as_ref() {
        if !l.allow_sell && !l.allow_merge {
            return Err("hybrid_exit.loss_exit must allow a sell or a merge".into());
        }
        if l.max_loss_pct <= zero() || l.max_loss_pct > dec("0.5") {
            return Err(
                "hybrid_exit.loss_exit.max_loss_pct must be above 0 and at most 0.5".into(),
            );
        }
        if l.loss_budget_usd <= zero() {
            return Err("hybrid_exit.loss_exit.loss_budget_usd must be positive".into());
        }
        if l.near_resolution_secs.is_none() && l.exposure_pressure_pct.is_none() {
            return Err(
                "hybrid_exit.loss_exit needs a risk reason: near_resolution_secs or \
                 exposure_pressure_pct. A loss is never closed for its size or age alone"
                    .into(),
            );
        }
        if l.near_resolution_secs.is_some_and(|s| s <= 0) {
            return Err("hybrid_exit.loss_exit.near_resolution_secs must be positive".into());
        }
        if l.exposure_pressure_pct
            .is_some_and(|p| p <= zero() || p > dec("100"))
        {
            return Err(
                "hybrid_exit.loss_exit.exposure_pressure_pct must be above 0 and at most 100"
                    .into(),
            );
        }
    }
    Ok(())
}

fn book(snap: &MarketSnap, leg: Leg) -> &Book {
    match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    }
}

/// Remaining size of every live ask on one leg, pending cancels included.
pub fn sell_claims(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    super::inventory_lifecycle::shares_committed_to_sells(state, condition_id, leg)
}

/// Remaining size of every live bid on one leg, pending cancels included.
pub fn buy_claims(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    state
        .orders
        .iter()
        .filter(|o| {
            o.condition_id == condition_id && o.leg == leg && o.side == OrderSide::Buy && o.live()
        })
        .map(|o| o.remaining())
        .fold(zero(), |a, b| a + b)
}

/// Most shares a new bid on `leg` may buy as a second leg, or `None` when `leg` is not
/// completing held inventory or nothing limits it here.
///
/// The unpaired shares of the other leg, less what live asks on that leg already claim,
/// and no more than a loss grant allows. Applied to every bid whatever policy asked for
/// it, so a sale and a completion never claim the same share.
pub fn second_leg_share_cap(state: &EngineState, condition_id: &str, leg: Leg) -> Option<Decimal> {
    let inv = state.markets.get(condition_id)?;
    let held = leg.other();
    let unpaired = inv.unpaired(held);
    if unpaired <= eps() {
        return None;
    }
    let claimed = sell_claims(state, condition_id, held);
    let grant_cap = inv
        .hybrid
        .as_ref()
        .and_then(|h| h.loss_grant.as_ref())
        .map(|g| g.max_shares);
    if claimed <= eps() && grant_cap.is_none() {
        return None;
    }
    let mut cap = (unpaired - claimed).max(zero());
    if let Some(grant) = grant_cap {
        cap = min_d(cap, grant);
    }
    Some(cap)
}

/// The config a market's second leg and merge run under: the stored one, or a copy whose
/// pair ceiling is the market's loss grant.
pub fn effective_config(
    state: &EngineState,
    cfg: &GdsmConfig,
    condition_id: &str,
) -> Option<GdsmConfig> {
    cfg.hybrid_exit.loss_exit.as_ref()?;
    let grant = state
        .markets
        .get(condition_id)?
        .hybrid
        .as_ref()?
        .loss_grant
        .as_ref()?;
    Some(granted_config(cfg, grant.max_pair_cost))
}

fn granted_config(cfg: &GdsmConfig, max_pair_cost: Decimal) -> GdsmConfig {
    let mut eff = cfg.clone();
    eff.max_pair_cost = max_pair_cost;
    eff.min_net_edge = one() - max_pair_cost;
    eff
}

/// Refusal of a new first leg after an exit sale, when a re-entry rule is configured.
pub fn reentry_refusal(
    cfg: &GdsmConfig,
    state: &EngineState,
    condition_id: &str,
    leg: Leg,
    limit: Decimal,
    now: i64,
) -> Option<(&'static str, String)> {
    let h = &cfg.hybrid_exit;
    if h.reentry_cooldown_secs <= 0 && h.reentry_below_exit_secs <= 0 {
        return None;
    }
    let inv = state.markets.get(condition_id)?;
    if inv.shares(leg) > eps() || inv.shares(leg.other()) > eps() {
        return None;
    }
    let exit = inv.hybrid.as_ref()?.last_exit.as_ref()?;
    if exit.leg != leg {
        return None;
    }
    let since = (now - exit.ts).max(0);
    if since < h.reentry_cooldown_secs {
        return Some((
            REJECT_QUOTE_REENTRY_COOLDOWN,
            format!(
                "re-entry cooldown: {:?} was sold {since} s ago, {} s must pass",
                leg, h.reentry_cooldown_secs
            ),
        ));
    }
    if since < h.reentry_below_exit_secs && limit >= exit.price {
        return Some((
            REJECT_QUOTE_REENTRY_ABOVE_EXIT,
            format!(
                "re-entry must be below the exit: {:?} was sold at {} and the bid is {}",
                leg,
                super::audit::dec_str(exit.price),
                super::audit::dec_str(limit)
            ),
        ));
    }
    None
}

/// The lowest ask, on the tick, whose net after the fee is at least `target_net`.
fn ask_for_net(book: &Book, cfg: &GdsmConfig, target_net: Decimal) -> Option<Decimal> {
    let keep = one() - Decimal::from(cfg.fee_bps) / Decimal::from(10_000);
    if keep <= zero() {
        return None;
    }
    let tick = super::engine::valid_tick(book.tick_size)?;
    let px = ((target_net / keep) / tick).ceil() * tick;
    (px > zero() && px < one()).then_some(px)
}

fn sell_net(cfg: &GdsmConfig, price: Decimal) -> Decimal {
    price - fee_on(price, cfg.fee_bps)
}

fn merge_net(cfg: &GdsmConfig, bid: Decimal) -> Decimal {
    one() - cfg.merge_fee_per_share - bid - fee_on(bid, cfg.fee_bps)
}

fn risk_reason(
    state: &EngineState,
    cfg: &GdsmConfig,
    loss: &LossExitConfig,
    snap: &MarketSnap,
    now: i64,
) -> Option<String> {
    if let Some(window) = loss.near_resolution_secs {
        if snap.end_ts > 0 && snap.end_ts - now <= window {
            return Some(format!(
                "market ends in {} s (window {window} s)",
                (snap.end_ts - now).max(0)
            ));
        }
    }
    if let Some(pct) = loss.exposure_pressure_pct {
        let limit = cfg.max_unpaired_total_usd * pct / dec("100");
        let total = state.unpaired_total();
        if limit > zero() && total >= limit {
            return Some(format!(
                "unpaired exposure {} is at or above {} ({}% of the limit)",
                super::audit::dec_str(total.round_dp(2)),
                super::audit::dec_str(limit.round_dp(2)),
                super::audit::dec_str(pct)
            ));
        }
    }
    None
}

struct Plan {
    decision: ExitDecision,
    /// The ask to rest: limit, share target, role.
    ask: Option<(Decimal, Decimal, OrderLegRole)>,
    grant: Option<LossGrant>,
    /// The adaptive pricing decision behind `ask`, for the interface.
    maker: Option<super::maker_quote::QuoteDiag>,
}

fn share_target(unpaired: Decimal, fraction: Decimal, min_shares: Decimal) -> Decimal {
    let mut target = (unpaired * fraction).floor().max(min_shares);
    // Never leave a remainder too small to trade.
    if unpaired - target < min_shares {
        target = unpaired;
    }
    min_d(target, unpaired)
}

#[allow(clippy::too_many_lines)]
fn plan(
    state: &EngineState,
    cfg: &GdsmConfig,
    h: &HybridExitConfig,
    snap: &MarketSnap,
    now: i64,
    held: Leg,
) -> Option<Plan> {
    let inv = state.markets.get(&snap.condition_id)?;
    let unpaired = inv.unpaired(held);
    let avg = inv.avg(held);
    let held_book = book(snap, held);
    let min_shares = super::dust::min_tradable_shares(state, &snap.condition_id, held);
    let previous = inv.hybrid.as_ref().and_then(|m| m.decision.as_ref());
    let tick = super::engine::valid_tick(held_book.tick_size)?;
    let best_ask = held_book.best_ask().map(|l| l.price);
    let secs_to_end = (snap.end_ts > 0).then(|| snap.end_ts - now);

    // SELL, profitable: the best ask joined, when it clears the profit floor.
    let margin = h.min_profit_per_share.max(avg * h.min_profit_roi);
    let floor = ask_for_net(held_book, cfg, avg + margin);
    let sell_alt = |price: Decimal, eligible: bool, block: Option<String>| ExitAlternative {
        price,
        net_per_share: sell_net(cfg, price),
        pnl_per_share: sell_net(cfg, price) - avg,
        capital_per_share: zero(),
        eligible,
        block,
    };
    let profit_sell = match (best_ask, floor) {
        _ if !h.allow_sell => sell_alt(
            best_ask.unwrap_or(one()),
            false,
            Some("selling is switched off (research)".into()),
        ),
        (Some(ask), Some(floor)) if ask >= floor => sell_on_tick(held_book, ask)
            .map(|px| sell_alt(px, true, None))
            .unwrap_or_else(|| sell_alt(ask, false, Some("ask is not above the best bid".into()))),
        (Some(ask), Some(floor)) => sell_alt(
            ask,
            false,
            Some(format!(
                "best ask {} is below the profit floor {}",
                super::audit::dec_str(ask),
                super::audit::dec_str(floor)
            )),
        ),
        (None, Some(floor)) => sell_alt(floor, false, Some("no ask on the held leg".into())),
        (_, None) => sell_alt(
            best_ask.unwrap_or(one()),
            false,
            Some("no price below $1 clears the profit floor".into()),
        ),
    };

    // MERGE, profitable: the second leg at the opposite touch inside its normal cap.
    let merge_alt = |cfg_m: &GdsmConfig| match super::hold_first::second_leg_touch_bid_detail(
        cfg_m,
        snap,
        held.other(),
        avg,
    ) {
        Ok(bid) => ExitAlternative {
            price: bid,
            net_per_share: merge_net(cfg, bid),
            pnl_per_share: merge_net(cfg, bid) - avg,
            capital_per_share: bid + fee_on(bid, cfg.fee_bps),
            eligible: true,
            block: None,
        },
        Err(rej) => {
            let bid = rej.touch.unwrap_or(zero());
            ExitAlternative {
                price: bid,
                net_per_share: merge_net(cfg, bid),
                pnl_per_share: merge_net(cfg, bid) - avg,
                capital_per_share: bid + fee_on(bid, cfg.fee_bps),
                eligible: false,
                block: Some(rej.detail),
            }
        }
    };
    // A neg-risk market is never merged here (`GdsmConfig::neg_risk_trading`): its sets
    // go through the neg-risk adapter, whose accounting the engine does not model.
    let no_merge_alt = || ExitAlternative {
        price: zero(),
        net_per_share: zero(),
        pnl_per_share: zero(),
        capital_per_share: zero(),
        eligible: false,
        block: Some("neg-risk market: MERGE is not used".into()),
    };
    let merge_alt = |cfg_m: &GdsmConfig| {
        if snap.neg_risk {
            no_merge_alt()
        } else {
            merge_alt(cfg_m)
        }
    };
    let profit_merge = merge_alt(cfg);

    // The route that already has an order resting is kept while the other is not better by
    // more than a tick: switching costs a cancel, and two routes of nearly equal value
    // must not cancel each other's orders every step. With both routes resting (a partial
    // sale), the previous decision stands; with nothing resting the choice is free.
    let resting = |side: OrderSide, leg: Leg| {
        state.orders.iter().any(|o| {
            o.condition_id == snap.condition_id
                && o.side == side
                && o.leg == leg
                && o.live()
                && o.status != OrderStatus::CancelPending
                && (side == OrderSide::Buy || is_exit_role(o.leg_role))
        })
    };
    let incumbent = match (
        resting(OrderSide::Buy, held.other()),
        resting(OrderSide::Sell, held),
    ) {
        (true, false) => Some(ExitAction::Merge),
        (false, true) => Some(ExitAction::Sell),
        (true, true) => previous
            .map(|p| p.action)
            .filter(|a| *a != ExitAction::Hold),
        (false, false) => None,
    };
    let choose = |sell: &ExitAlternative, merge: &ExitAlternative| -> Option<ExitAction> {
        match (sell.eligible, merge.eligible) {
            (true, true) => {
                let lead = merge.net_per_share - sell.net_per_share;
                let edge = h.merge_preference_edge;
                let to_merge = match incumbent {
                    Some(ExitAction::Merge) => lead >= edge - tick,
                    Some(ExitAction::Sell) => lead > edge + tick,
                    _ => lead > edge,
                };
                Some(if to_merge {
                    ExitAction::Merge
                } else {
                    ExitAction::Sell
                })
            }
            (true, false) => Some(ExitAction::Sell),
            (false, true) => Some(ExitAction::Merge),
            (false, false) => None,
        }
    };

    let record = |action: ExitAction,
                  mode: ExitMode,
                  sell: ExitAlternative,
                  merge: ExitAlternative,
                  reason: String,
                  risk: Option<String>| ExitDecision {
        ts: now,
        leg: held,
        shares: unpaired,
        avg_cost: avg,
        action,
        mode,
        sell: Some(sell),
        merge: Some(merge),
        reason,
        risk_reason: risk,
        secs_to_end,
    };

    if let Some(action) = choose(&profit_sell, &profit_merge) {
        let target = share_target(unpaired, h.sell_fraction, min_shares);
        // SELL or MERGE is decided on the touch prices. The quoting engine then
        // prices the ask: never below the profit floor, never into the bid.
        let mut maker = None;
        let mut profit_sell = profit_sell;
        if let (ExitAction::Sell, Some(floor)) = (action, floor) {
            let diag = super::maker_quote::decide_sell(
                state,
                cfg,
                snap,
                held,
                profit_sell.price,
                floor,
                target,
            );
            let px = super::maker_quote::sell_price_of(cfg, &diag, profit_sell.price);
            if px != profit_sell.price && px >= floor {
                if let Some(px) = sell_on_tick(held_book, px) {
                    profit_sell = sell_alt(px, true, None);
                }
            }
            maker = Some(diag);
        }
        let (ask, reason) = match action {
            ExitAction::Sell => (
                Some((profit_sell.price, target, OrderLegRole::HybridExit)),
                format!(
                    "maker ask {} nets {} per share against {} through the second leg",
                    super::audit::dec_str(profit_sell.price),
                    super::audit::dec_str(profit_sell.net_per_share.round_dp(4)),
                    if profit_merge.eligible {
                        super::audit::dec_str(profit_merge.net_per_share.round_dp(4))
                    } else {
                        "no eligible bid".into()
                    }
                ),
            ),
            _ => (
                None,
                format!(
                    "second leg at {} then merge nets {} per share against {} from an ask",
                    super::audit::dec_str(profit_merge.price),
                    super::audit::dec_str(profit_merge.net_per_share.round_dp(4)),
                    if profit_sell.eligible {
                        super::audit::dec_str(profit_sell.net_per_share.round_dp(4))
                    } else {
                        "no eligible price".into()
                    }
                ),
            ),
        };
        return Some(Plan {
            decision: record(
                action,
                ExitMode::Profit,
                profit_sell,
                profit_merge,
                reason,
                None,
            ),
            ask,
            grant: None,
            maker,
        });
    }

    // Neither exit is profitable at the touch. A loss reduction needs a risk reason.
    if let Some(loss) = h.loss_exit.as_ref() {
        let budget_left = (loss.loss_budget_usd - state.hybrid.loss_spent_usd).max(zero());
        if let Some(risk) = risk_reason(state, cfg, loss, snap, now) {
            let max_loss = avg * loss.max_loss_pct;
            let loss_sell = match best_ask {
                Some(ask) if loss.allow_sell && sell_net(cfg, ask) >= avg - max_loss => {
                    sell_on_tick(held_book, ask)
                        .map(|px| sell_alt(px, true, None))
                        .unwrap_or_else(|| {
                            sell_alt(ask, false, Some("ask is not above the best bid".into()))
                        })
                }
                Some(ask) => sell_alt(
                    ask,
                    false,
                    Some(if loss.allow_sell {
                        format!(
                            "loss at the best ask is above {}% of cost",
                            super::audit::dec_str(loss.max_loss_pct * dec("100"))
                        )
                    } else {
                        "loss sell is not allowed".into()
                    }),
                ),
                None => sell_alt(zero(), false, Some("no ask on the held leg".into())),
            };
            let granted_pair = one() + max_loss;
            let loss_merge = if loss.allow_merge {
                merge_alt(&granted_config(cfg, granted_pair))
            } else {
                let mut alt = profit_merge.clone();
                alt.block = Some("loss merge is not allowed".into());
                alt
            };
            if let Some(action) = choose(&loss_sell, &loss_merge) {
                let chosen = if action == ExitAction::Sell {
                    &loss_sell
                } else {
                    &loss_merge
                };
                let loss_per_share = (-chosen.pnl_per_share).max(dec("0.0001"));
                let affordable = (budget_left / loss_per_share).floor();
                let target = min_d(
                    share_target(unpaired, h.sell_fraction, min_shares),
                    affordable,
                );
                if target >= min_shares && target > zero() {
                    let reason = format!(
                        "loss reduction by {}: {} per share, risk reason: {risk}",
                        action.as_str(),
                        super::audit::dec_str(chosen.pnl_per_share.round_dp(4))
                    );
                    let (ask, grant) = if action == ExitAction::Sell {
                        (
                            Some((loss_sell.price, target, OrderLegRole::HybridLossExit)),
                            None,
                        )
                    } else {
                        (
                            None,
                            Some(LossGrant {
                                max_pair_cost: granted_pair,
                                max_shares: target,
                                granted_ts: now,
                                reason: risk.clone(),
                            }),
                        )
                    };
                    return Some(Plan {
                        decision: record(
                            action,
                            ExitMode::LossReduction,
                            loss_sell,
                            loss_merge,
                            reason,
                            Some(risk),
                        ),
                        ask,
                        grant,
                        maker: None,
                    });
                }
                return Some(Plan {
                    decision: record(
                        ExitAction::Hold,
                        ExitMode::Profit,
                        loss_sell,
                        loss_merge,
                        format!(
                            "loss budget left {} does not cover the smallest order",
                            super::audit::dec_str(budget_left.round_dp(2))
                        ),
                        Some(risk),
                    ),
                    ask: None,
                    grant: None,
                    maker: None,
                });
            }
        }
    }

    // HOLD. The take-profit ask rests at the profit floor, above the market, or higher when
    // the buy flow of the leg makes a higher price pay more per day (`decide_sell` with the
    // floor as the standard price; nothing below the floor is allowed).
    //
    // It is also the early order of the MERGE route: an ask on the held leg at `1 − b` is
    // matched by the same takers as a second-leg bid at `b` (a seller of the other leg
    // through a MERGE match, a buyer of the held leg directly), locks the same result and
    // ties up no cash. A second-leg bid below a touch above its cap is therefore not placed:
    // it would only duplicate this ask and reserve cash for it (2026-12-19).
    let mut maker = None;
    let ask = match floor {
        Some(floor) if h.rest_take_profit && h.allow_sell => {
            sell_on_tick(held_book, floor).map(|px| {
                let target = share_target(unpaired, h.sell_fraction, min_shares);
                let mut diag =
                    super::maker_quote::decide_sell(state, cfg, snap, held, px, floor, target);
                let chosen = super::maker_quote::sell_price_of(cfg, &diag, px);
                let price = if chosen > px {
                    sell_on_tick(held_book, chosen).unwrap_or(px)
                } else {
                    px
                };
                if price != px {
                    diag.code = "take_profit_adaptive".into();
                }
                diag.reason = diag
                    .reason
                    .replace("at the best ask", "at the profit floor");
                maker = Some(diag);
                (price, target, OrderLegRole::HybridExit)
            })
        }
        _ => None,
    };
    let reason = format!(
        "no profitable maker exit at the touch: sell — {}; merge — {}",
        profit_sell.block.clone().unwrap_or_default(),
        profit_merge.block.clone().unwrap_or_default()
    );
    Some(Plan {
        decision: record(
            ExitAction::Hold,
            ExitMode::Profit,
            profit_sell,
            profit_merge,
            reason,
            None,
        ),
        ask,
        grant: None,
        maker,
    })
}

fn cancel_order(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    index: usize,
    reason: &str,
    report: &mut StepReport,
) {
    let id = state.orders[index].id.clone();
    let placed_ts = state.orders[index].placed_ts;
    let leg = state.orders[index].leg;
    let condition_id = state.orders[index].condition_id.clone();
    let side = state.orders[index].side;
    state.orders[index].request_cancel(now, now + cfg.cancel_delay_secs);
    state.orders[index].cancellation_reason = Some(reason.to_string());
    state.orders[index].updated_at = now;
    state.cancel_meta.insert(
        id.clone(),
        super::analytics::CancelMeta {
            class: "lifecycle".into(),
            reason: reason.to_string(),
            placed_ts,
            improvement_ticks: None,
        },
    );
    if side == OrderSide::Buy {
        // A queued replacement of the cancelled bid must not follow it.
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == condition_id && p.leg == leg));
    }
    report.cancelled.push(id);
}

/// Withdraw every hybrid ask of a market that is not already being cancelled.
fn cancel_exit_asks(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    condition_id: &str,
    why: &str,
    report: &mut StepReport,
) -> usize {
    let reason = format!("{CANCEL_HYBRID_EXIT_ASK}: {why}");
    let mut n = 0;
    for index in 0..state.orders.len() {
        let o = &state.orders[index];
        if o.condition_id != condition_id
            || o.side != OrderSide::Sell
            || !is_exit_role(o.leg_role)
            || !o.live()
            || o.status == OrderStatus::CancelPending
        {
            continue;
        }
        cancel_order(state, cfg, now, index, &reason, report);
        n += 1;
    }
    if n > 0 {
        state.hybrid.stats.asks_cancelled += n as u64;
        report.notes.push(format!("{condition_id} {reason}"));
    }
    n
}

/// What the step did for one market.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub action: ExitAction,
    pub mode: ExitMode,
    pub reason: String,
    /// Every unpaired share is claimed by an ask: the quote cycle has nothing to place.
    pub skip_quote: bool,
    pub placed: Option<String>,
}

/// Decide and act for one market on an active book. Returns `None` when the hybrid exit
/// is off or the market holds no unpaired leg.
pub fn manage(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    report: &mut StepReport,
) -> Option<Outcome> {
    let h = &cfg.hybrid_exit;
    let cid = snap.condition_id.as_str();
    let held = state.markets.get(cid).and_then(inventory_excess_leg);
    let closed = state.closed_markets.contains_key(cid) || state.resolved_markets.contains_key(cid);
    if matches!(
        state.account_control,
        super::engine::AccountControl::Emergency | super::engine::AccountControl::Liquidating
    ) {
        // The stop or liquidation procedure owns every order.
        return None;
    }
    let Some(held) = held.filter(|_| !closed) else {
        // Nothing unpaired, or the market is closed: no hybrid ask may rest and no
        // decision is kept. A grant stays while a bid placed under it can still fill, so
        // that fill can be merged.
        cancel_exit_asks(state, cfg, now, cid, "no unpaired position to exit", report);
        let bids_live = state
            .orders
            .iter()
            .any(|o| o.condition_id == cid && o.side == OrderSide::Buy && o.live());
        if let Some(m) = state.markets.get_mut(cid).and_then(|i| i.hybrid.as_mut()) {
            m.decision = None;
            if !bids_live {
                m.loss_grant = None;
            }
        }
        return None;
    };
    let mut plan = plan(state, cfg, h, snap, now, held)?;
    if let Some(diag) = plan.maker.take() {
        super::maker_quote::record(state, cid, diag, now);
    }
    let other = held.other();
    let unpaired = state.markets.get(cid)?.unpaired(held);
    let min_shares = super::dust::min_tradable_shares(state, cid, held);
    let tick = super::engine::valid_tick(book(snap, held).tick_size)?;

    // 1. Asks: keep the ones that still fit the plan, withdraw the rest.
    let mut kept = zero();
    for index in 0..state.orders.len() {
        let o = &state.orders[index];
        if o.condition_id != cid
            || o.side != OrderSide::Sell
            || !is_exit_role(o.leg_role)
            || !o.live()
            || o.status == OrderStatus::CancelPending
        {
            continue;
        }
        let fits = plan.ask.as_ref().is_some_and(|(limit, _, role)| {
            // Never moved up: an ask below the target is the better price for the buyer
            // and already clears its floor. Moved down only when well behind the touch.
            o.leg == held
                && o.leg_role == *role
                && o.limit <= *limit + tick * Decimal::from(ASK_REPRICE_TICKS - 1)
        });
        if fits {
            kept += o.remaining();
            continue;
        }
        let why = match plan.decision.action {
            ExitAction::Merge => "the decision is MERGE: the shares go to the second leg",
            ExitAction::Hold => "the decision is HOLD and the ask no longer fits its floor",
            ExitAction::Sell => "the ask no longer fits the target price",
        };
        let reason = format!("{CANCEL_HYBRID_EXIT_ASK}: {why}");
        cancel_order(state, cfg, now, index, &reason, report);
        state.hybrid.stats.asks_cancelled += 1;
        report.notes.push(format!("{cid} {reason}"));
    }

    // 2. Second-leg bids. A bid placed under a grant that has ended is withdrawn. Other
    // bids keep their shares unless a new ask needs them: one ask rests at a time, so a
    // partly filled ask is not topped up and a resting second leg is not churned.
    let normal_cap = max_second_leg_price(cfg, state.markets.get(cid)?.avg(held)).unwrap_or(zero());
    let want_new = match plan.ask.as_ref() {
        Some((_, target, _)) if kept <= eps() => *target,
        _ => zero(),
    };
    let asks_live = sell_claims(state, cid, held);
    let want_new = min_d(want_new, (unpaired - asks_live).max(zero()));
    let mut short = if plan.decision.action == ExitAction::Hold || want_new < min_shares {
        zero()
    } else {
        (want_new - (unpaired - asks_live - buy_claims(state, cid, other))).max(zero())
    };
    for index in 0..state.orders.len() {
        let o = &state.orders[index];
        if o.condition_id != cid
            || o.side != OrderSide::Buy
            || o.leg != other
            || !o.live()
            || o.status == OrderStatus::CancelPending
        {
            continue;
        }
        let grant_ended = o.limit > normal_cap && plan.grant.is_none();
        if !grant_ended && short <= eps() {
            continue;
        }
        let why = if grant_ended {
            "the loss grant it was placed under has ended"
        } else {
            "its shares go to the exit ask"
        };
        short = (short - o.remaining()).max(zero());
        let reason = format!("{CANCEL_HYBRID_SECOND_LEG}: {why}");
        cancel_order(state, cfg, now, index, &reason, report);
        state.hybrid.stats.second_legs_cancelled += 1;
        report.notes.push(format!("{cid} {reason}"));
    }

    // 3. The ask, from shares nothing else claims. A withdrawn bid still claims its
    // shares until its cancel can no longer be overtaken by a print.
    let mut placed = None;
    if let Some((limit, _, role)) = plan.ask.clone().filter(|_| want_new >= min_shares) {
        let claimed = sell_claims(state, cid, held) + buy_claims(state, cid, other);
        let free = (unpaired - claimed).max(zero());
        let want = min_d(want_new, free);
        // Whole shares, except when the rest of the position is itself a fraction.
        let shares = if want >= unpaired - eps() {
            want
        } else {
            want.floor()
        };
        if shares >= min_shares && shares > eps() {
            let held_book = book(snap, held);
            let ahead: Decimal = held_book
                .asks
                .iter()
                .filter(|l| l.price <= limit && l.size > zero())
                .map(|l| l.size)
                .sum();
            state.seq += 1;
            let id = format!("sell-{}", state.seq);
            state.orders.push(RestingOrder {
                id: id.clone(),
                condition_id: cid.to_string(),
                leg: held,
                side: OrderSide::Sell,
                limit,
                original_shares: shares,
                filled_shares: zero(),
                reserved_usd: zero(),
                status: OrderStatus::Open,
                placed_ts: now,
                cancel_effective_ts: None,
                // Displayed size at or below our price trades first. With nothing
                // displayed there the queue is unknown, as for a bid that improves.
                queue_ahead: (ahead > zero()).then_some(ahead),
                queue_estimated: true,
                leg_role: role,
                updated_at: now,
                post_only: true,
                ..Default::default()
            });
            report.placed.push(id.clone());
            state.hybrid.stats.asks_placed += 1;
            super::maker_quote::note_order_placed(state, cfg, now, snap, &id);
            placed = Some(id);
        }
    }

    // 4. Record. A changed action or mode is a durable change and gets a note.
    let changed = state
        .markets
        .get(cid)?
        .hybrid
        .as_ref()
        .and_then(|m| m.decision.as_ref())
        .is_none_or(|d| d.action != plan.decision.action || d.mode != plan.decision.mode);
    // A grant outlives its decision while a bid placed under it can still fill.
    let granted_bid_live = state.orders.iter().any(|o| {
        o.condition_id == cid
            && o.side == OrderSide::Buy
            && o.leg == other
            && o.live()
            && o.limit > normal_cap
    });
    let all_claimed = sell_claims(state, cid, held) >= unpaired - eps();
    let inv = state.markets.get_mut(cid)?;
    let market = inv.hybrid.get_or_insert_with(HybridMarket::default);
    match plan.grant.clone() {
        Some(mut grant) => {
            // The time and reason of a standing grant do not change with every step.
            if let Some(standing) = market.loss_grant.as_ref() {
                grant.granted_ts = standing.granted_ts;
                grant.reason = standing.reason.clone();
            }
            market.loss_grant = Some(grant);
        }
        None if !granted_bid_live => market.loss_grant = None,
        None => {}
    }
    let outcome = Outcome {
        action: plan.decision.action,
        mode: plan.decision.mode,
        reason: plan.decision.reason.clone(),
        skip_quote: all_claimed,
        placed,
    };
    market.decision = Some(plan.decision);
    if changed {
        let stats = &mut state.hybrid.stats;
        match outcome.action {
            ExitAction::Sell => stats.decisions_sell += 1,
            ExitAction::Merge => stats.decisions_merge += 1,
            ExitAction::Hold => stats.decisions_hold += 1,
        }
        if outcome.mode == ExitMode::LossReduction {
            stats.decisions_loss += 1;
        }
        report.notes.push(format!(
            "{cid} hybrid exit {}{}: {}",
            outcome.action.as_str(),
            if outcome.mode == ExitMode::LossReduction {
                " (loss reduction)"
            } else {
                ""
            },
            outcome.reason
        ));
    }
    Some(outcome)
}

/// Book a filled exit ask: result per mechanism, the loss budget and the re-entry mark.
pub fn note_sell_fill(
    state: &mut EngineState,
    condition_id: &str,
    order_id: &str,
    leg: Leg,
    shares: Decimal,
    price: Decimal,
    pnl: Decimal,
    ts: i64,
) {
    let Some(role) = state
        .orders
        .iter()
        .find(|o| o.id == order_id)
        .map(|o| o.leg_role)
    else {
        return;
    };
    if !is_exit_role(role) {
        return;
    }
    let stats = &mut state.hybrid.stats;
    if role == OrderLegRole::HybridLossExit {
        stats.loss_sell_fills += 1;
        stats.loss_sell_shares += shares;
        stats.loss_sell_pnl += pnl;
        if pnl < zero() {
            state.hybrid.loss_spent_usd -= pnl;
        }
    } else {
        stats.profit_sell_fills += 1;
        stats.profit_sell_shares += shares;
        stats.profit_sell_pnl += pnl;
    }
    if let Some(inv) = state.markets.get_mut(condition_id) {
        inv.hybrid
            .get_or_insert_with(HybridMarket::default)
            .last_exit = Some(ExitMark { ts, leg, price });
    }
}

/// Book a merge that ran under a loss grant.
pub fn note_granted_merge(state: &mut EngineState, shares: Decimal, pnl: Decimal) {
    let stats = &mut state.hybrid.stats;
    stats.loss_merges += 1;
    stats.loss_merge_shares += shares;
    stats.loss_merge_pnl += pnl;
    if pnl < zero() {
        state.hybrid.loss_spent_usd -= pnl;
    }
}
