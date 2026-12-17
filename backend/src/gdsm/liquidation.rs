//! Liquidation valuation and paper execution for GDSM positions.
//!
//! One set of functions values a position against the displayed bid side of the
//! book and executes a paper immediate-or-cancel sell against the same levels.
//! The Liquidation Preview, HARD CLOSE and the manual residual actions all use
//! them, so an estimate and an execution on the same book agree exactly.
//!
//! Nothing here sends an order to a venue. A "sell" is a paper book walk: it fills
//! only displayed bid size at or above the limit, and whatever is left is cancelled
//! (IOC), never assumed filled.

use rust_decimal::prelude::RoundingStrategy;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    dec, fee_on, Book, EngineState, FillQuality, FillRecord, GdsmConfig, Inventory, Leg,
    MergeRecord, OrderLegRole, OrderSide, OrderStatus, OrderType, RestingOrder, TimeInForce,
};

const EPS: &str = "0.0000001";

fn eps() -> Decimal {
    dec(EPS)
}

/// Execution limits for HARD CLOSE and manual sells.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LiquidationPolicy {
    /// Aggressive limit: best bid minus this many basis points, rounded down to the tick.
    /// Bid levels below the limit are never sold into.
    pub max_slippage_bps: u32,
    /// Venue minimum order size in shares, used when the book does not report one.
    /// A remainder smaller than this cannot be submitted and is reported as dust.
    pub min_order_shares: Decimal,
    /// Sell attempts per position before HARD CLOSE marks it failed.
    pub max_attempts: u32,
    /// Minimum seconds between two attempts on the same position.
    pub retry_interval_secs: i64,
    /// A book fetched longer ago than this is not executed against, and an estimate
    /// built on it is flagged unreliable.
    pub max_book_age_secs: i64,
}

impl Default for LiquidationPolicy {
    fn default() -> Self {
        Self {
            max_slippage_bps: 500,
            min_order_shares: dec("5"),
            max_attempts: 8,
            retry_interval_secs: 15,
            max_book_age_secs: 30,
        }
    }
}

impl LiquidationPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_slippage_bps == 0 || self.max_slippage_bps > 5_000 {
            return Err("max_slippage_bps must be between 1 and 5000".into());
        }
        if self.min_order_shares < Decimal::ZERO {
            return Err("min_order_shares must not be negative".into());
        }
        if self.max_attempts == 0 || self.max_attempts > 100 {
            return Err("max_attempts must be between 1 and 100".into());
        }
        if self.retry_interval_secs < 0 || self.max_book_age_secs <= 0 {
            return Err("retry_interval_secs >= 0 and max_book_age_secs > 0 are required".into());
        }
        Ok(())
    }
}

/// A book read for valuation, with when it was read.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BookQuote {
    pub book: Book,
    /// Venue minimum order size (shares), 0 when unknown.
    #[serde(default)]
    pub min_order_size: Decimal,
    /// Local time the book was read (epoch seconds).
    pub fetched_at: i64,
    /// Venue clock of the last book change, when the venue reported one.
    #[serde(default)]
    pub venue_ts: Option<i64>,
}

impl BookQuote {
    pub fn fetch_age_secs(&self, now: i64) -> i64 {
        (now - self.fetched_at).max(0)
    }

    pub fn stale(&self, now: i64, policy: &LiquidationPolicy) -> bool {
        self.fetch_age_secs(now) > policy.max_book_age_secs
    }

    fn min_size(&self, policy: &LiquidationPolicy) -> Decimal {
        if self.min_order_size > Decimal::ZERO {
            self.min_order_size
        } else {
            policy.min_order_shares
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SellStatus {
    /// Nothing to sell.
    Nothing,
    /// The whole quantity fits in displayed bids at or above the limit.
    Full,
    /// Only part fits; the rest would stay open.
    Partial,
    /// No bids at all.
    NoBids,
    /// Bids exist but every level is below the limit.
    BelowLimit,
    /// The quantity is below the venue minimum order size (dust).
    BelowMinimum,
    /// No book could be read.
    BookUnavailable,
    /// The book is older than `max_book_age_secs`. Numbers are shown but unreliable.
    BookStale,
}

impl SellStatus {
    pub fn executable(self) -> bool {
        matches!(self, Self::Full | Self::Partial)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LevelFill {
    pub price: Decimal,
    pub shares: Decimal,
}

/// Depth-aware estimate of selling `requested` shares into the bid side.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SellEstimate {
    pub status: SellStatus,
    pub requested: Decimal,
    pub fillable: Decimal,
    pub unfilled: Decimal,
    pub best_bid: Option<Decimal>,
    pub limit_price: Option<Decimal>,
    pub vwap: Option<Decimal>,
    pub gross: Decimal,
    pub fee: Decimal,
    pub net: Decimal,
    /// `best_bid * fillable - gross`: value given up by walking down the book.
    pub slippage_usd: Decimal,
    pub slippage_bps: Option<Decimal>,
    pub levels: Vec<LevelFill>,
    /// False when the book is missing or stale: do not treat the numbers as executable.
    pub reliable: bool,
    pub reason: Option<String>,
}

impl SellEstimate {
    fn empty(status: SellStatus, requested: Decimal, reason: Option<String>) -> Self {
        Self {
            status,
            requested,
            fillable: Decimal::ZERO,
            unfilled: requested,
            best_bid: None,
            limit_price: None,
            vwap: None,
            gross: Decimal::ZERO,
            fee: Decimal::ZERO,
            net: Decimal::ZERO,
            slippage_usd: Decimal::ZERO,
            slippage_bps: None,
            levels: vec![],
            reliable: !matches!(status, SellStatus::BookUnavailable | SellStatus::BookStale),
            reason,
        }
    }
}

/// Venue share precision: two decimals, rounded toward zero so we never sell more than owned.
pub fn order_shares(shares: Decimal) -> Decimal {
    shares
        .max(Decimal::ZERO)
        .round_dp_with_strategy(2, RoundingStrategy::ToZero)
}

/// Aggressive sell limit: `best_bid * (1 - bps/10_000)`, rounded down to the tick and never
/// below one tick.
/// `None` when the book has no valid tick: the limit is never priced on an assumed 0.01 tick.
pub fn aggressive_limit(
    best_bid: Decimal,
    max_slippage_bps: u32,
    tick: Decimal,
) -> Option<Decimal> {
    let tick = super::engine::valid_tick(tick)?;
    let raw = best_bid * (Decimal::ONE - Decimal::from(max_slippage_bps) / Decimal::from(10_000));
    let ticks = (raw / tick).floor();
    Some((ticks * tick).max(tick))
}

/// Estimate selling `requested` shares, skipping the first `skip` shares of bid depth
/// (already consumed by an earlier sell of the same leg in the same scenario).
pub fn estimate_sell_after(
    quote: Option<&BookQuote>,
    skip: Decimal,
    requested: Decimal,
    min_price: Option<Decimal>,
    policy: &LiquidationPolicy,
    fee_bps: i32,
    now: i64,
) -> SellEstimate {
    let requested = order_shares(requested);
    if requested <= eps() {
        return SellEstimate::empty(SellStatus::Nothing, Decimal::ZERO, None);
    }
    let Some(quote) = quote else {
        return SellEstimate::empty(
            SellStatus::BookUnavailable,
            requested,
            Some("order book unavailable: no price is estimated".into()),
        );
    };
    let stale = quote.stale(now, policy);
    let mut bids: Vec<_> = quote
        .book
        .bids
        .iter()
        .filter(|l| l.price > Decimal::ZERO && l.size > Decimal::ZERO)
        .cloned()
        .collect();
    bids.sort_by_key(|l| std::cmp::Reverse(l.price));
    let Some(best) = bids.first().map(|l| l.price) else {
        let mut est = SellEstimate::empty(
            SellStatus::NoBids,
            requested,
            Some("no bids: nothing can be sold now".into()),
        );
        est.reliable = !stale;
        return est;
    };
    if requested + eps() < quote.min_size(policy) {
        let mut est = SellEstimate::empty(
            SellStatus::BelowMinimum,
            requested,
            Some(format!(
                "{requested} shares is below the minimum order size of {}",
                quote.min_size(policy)
            )),
        );
        est.best_bid = Some(best);
        est.reliable = !stale;
        return est;
    }
    let Some(policy_limit) = aggressive_limit(best, policy.max_slippage_bps, quote.book.tick_size)
    else {
        let mut est = SellEstimate::empty(
            SellStatus::BookUnavailable,
            requested,
            Some("book has no valid tick size: the sell limit cannot be priced".into()),
        );
        est.best_bid = Some(best);
        est.reliable = false;
        return est;
    };
    let limit = min_price.map_or(policy_limit, |p| p.max(policy_limit));
    let mut skip_left = skip.max(Decimal::ZERO);
    let mut left = requested;
    let mut gross = Decimal::ZERO;
    let mut fee = Decimal::ZERO;
    let mut levels = Vec::new();
    for level in &bids {
        if level.price < limit {
            break;
        }
        let mut size = level.size;
        if skip_left > Decimal::ZERO {
            let used = size.min(skip_left);
            size -= used;
            skip_left -= used;
        }
        if size <= eps() || left <= eps() {
            continue;
        }
        let take = left.min(size);
        let notional = take * level.price;
        gross += notional;
        fee += fee_on(notional, fee_bps);
        left -= take;
        levels.push(LevelFill {
            price: level.price,
            shares: take,
        });
    }
    let fillable = requested - left;
    if fillable <= eps() {
        return SellEstimate {
            best_bid: Some(best),
            limit_price: Some(limit),
            reliable: !stale,
            ..SellEstimate::empty(
                SellStatus::BelowLimit,
                requested,
                Some(format!("no displayed bid at or above the limit {limit}")),
            )
        };
    }
    let ideal = best * fillable;
    let slippage_usd = (ideal - gross).max(Decimal::ZERO);
    let status = if stale {
        SellStatus::BookStale
    } else if left <= eps() {
        SellStatus::Full
    } else {
        SellStatus::Partial
    };
    SellEstimate {
        status,
        requested,
        fillable,
        unfilled: left,
        best_bid: Some(best),
        limit_price: Some(limit),
        vwap: Some(gross / fillable),
        gross,
        fee,
        net: gross - fee,
        slippage_usd,
        slippage_bps: (ideal > Decimal::ZERO)
            .then(|| (slippage_usd / ideal * Decimal::from(10_000)).round_dp(2)),
        levels,
        reliable: !stale,
        reason: if stale {
            Some(format!(
                "book read {}s ago (limit {}s): estimate is unreliable",
                quote.fetch_age_secs(now),
                policy.max_book_age_secs
            ))
        } else if left > eps() {
            Some(format!(
                "only {fillable} of {requested} shares fit in displayed bids at or above {limit}"
            ))
        } else {
            None
        },
    }
}

pub fn estimate_sell(
    quote: Option<&BookQuote>,
    requested: Decimal,
    min_price: Option<Decimal>,
    policy: &LiquidationPolicy,
    fee_bps: i32,
    now: i64,
) -> SellEstimate {
    estimate_sell_after(
        quote,
        Decimal::ZERO,
        requested,
        min_price,
        policy,
        fee_bps,
        now,
    )
}

/// One way to dispose of a market position.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ScenarioEstimate {
    /// `merge_then_sell` or `sell_all`.
    pub name: String,
    pub merge_shares: Decimal,
    pub merge_collateral: Decimal,
    pub merge_fee: Decimal,
    pub sell_yes: SellEstimate,
    pub sell_no: SellEstimate,
    /// Cash this scenario would return: merge collateral plus net sale proceeds.
    pub proceeds: Decimal,
    pub fees: Decimal,
    pub slippage_usd: Decimal,
    /// Cost basis of everything this scenario disposes of (merged + sold shares).
    pub cost_disposed: Decimal,
    pub realized_pnl: Decimal,
    /// Shares that would still be held because the book cannot absorb them.
    pub remaining_yes: Decimal,
    pub remaining_no: Decimal,
    pub fully_executable: bool,
    pub reliable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SideMarket {
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub bid_depth_shares: Decimal,
    pub bid_depth_usd: Decimal,
    pub tick: Option<Decimal>,
    pub fetched_at: Option<i64>,
    pub venue_ts: Option<i64>,
    pub available: bool,
    pub stale: bool,
}

impl SideMarket {
    fn from_quote(quote: Option<&BookQuote>, now: i64, policy: &LiquidationPolicy) -> Self {
        match quote {
            None => Self {
                best_bid: None,
                best_ask: None,
                bid_depth_shares: Decimal::ZERO,
                bid_depth_usd: Decimal::ZERO,
                tick: None,
                fetched_at: None,
                venue_ts: None,
                available: false,
                stale: true,
            },
            Some(q) => Self {
                best_bid: q.book.best_bid().map(|l| l.price),
                best_ask: q.book.best_ask().map(|l| l.price),
                bid_depth_shares: q.book.bids.iter().map(|l| l.size).sum(),
                bid_depth_usd: q.book.bid_depth_usd(),
                tick: Some(q.book.tick_size),
                fetched_at: Some(q.fetched_at),
                venue_ts: q.venue_ts,
                available: true,
                stale: q.stale(now, policy),
            },
        }
    }

    /// Mid when both sides exist, else the best bid. `None` when nothing is quoted.
    pub fn mark(&self) -> Option<Decimal> {
        match (self.best_bid, self.best_ask) {
            (Some(b), Some(a)) if a > b => Some((a + b) / Decimal::from(2)),
            (Some(b), _) => Some(b),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Liquidatable {
    Full,
    Partial,
    None,
    /// Nothing is held.
    Flat,
}

/// Valuation of one market position: marks, both disposal scenarios and the better one.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarketValuation {
    pub condition_id: String,
    pub title: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_avg: Decimal,
    pub no_avg: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub cost_basis: Decimal,
    pub paired: Decimal,
    pub unpaired_yes: Decimal,
    pub unpaired_no: Decimal,
    /// Combined average cost of one YES + one NO share, when both are held.
    pub pair_cost: Option<Decimal>,
    pub yes: SideMarket,
    pub no: SideMarket,
    /// Mark-to-market (mid, else best bid). `None` when a held leg has no quote.
    pub mark_value: Option<Decimal>,
    /// Unrealized P&L against the mark. `None` when the mark is unavailable.
    pub unrealized_pnl: Option<Decimal>,
    pub merge_then_sell: ScenarioEstimate,
    /// Only when both legs are held: sell every share instead of merging the pairs.
    pub sell_all: Option<ScenarioEstimate>,
    /// `merge_then_sell` or `sell_all`: the scenario HARD CLOSE would execute.
    pub recommended: String,
    pub recommendation_reason: String,
    pub liquidatable: Liquidatable,
    pub reasons: Vec<String>,
    pub data_reliable: bool,
}

impl MarketValuation {
    pub fn recommended_scenario(&self) -> &ScenarioEstimate {
        if self.recommended == "sell_all" {
            self.sell_all.as_ref().unwrap_or(&self.merge_then_sell)
        } else {
            &self.merge_then_sell
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scenario(
    name: &str,
    inv: &Inventory,
    merge_shares: Decimal,
    yes: Option<&BookQuote>,
    no: Option<&BookQuote>,
    cfg: &GdsmConfig,
    policy: &LiquidationPolicy,
    now: i64,
) -> ScenarioEstimate {
    let sell_yes_shares = (inv.yes_shares - merge_shares).max(Decimal::ZERO);
    let sell_no_shares = (inv.no_shares - merge_shares).max(Decimal::ZERO);
    let sell_yes = estimate_sell(yes, sell_yes_shares, None, policy, cfg.fee_bps, now);
    let sell_no = estimate_sell(no, sell_no_shares, None, policy, cfg.fee_bps, now);
    let merge_fee = merge_shares * cfg.merge_fee_per_share;
    let merge_collateral = merge_shares - merge_fee;
    let counted = |e: &SellEstimate| e.status.executable() || e.status == SellStatus::BookStale;
    let yes_sold = if counted(&sell_yes) {
        sell_yes.fillable
    } else {
        Decimal::ZERO
    };
    let no_sold = if counted(&sell_no) {
        sell_no.fillable
    } else {
        Decimal::ZERO
    };
    let net = |e: &SellEstimate| if counted(e) { e.net } else { Decimal::ZERO };
    let proceeds = merge_collateral + net(&sell_yes) + net(&sell_no);
    let fees = merge_fee
        + if counted(&sell_yes) {
            sell_yes.fee
        } else {
            Decimal::ZERO
        }
        + if counted(&sell_no) {
            sell_no.fee
        } else {
            Decimal::ZERO
        };
    let slippage = if counted(&sell_yes) {
        sell_yes.slippage_usd
    } else {
        Decimal::ZERO
    } + if counted(&sell_no) {
        sell_no.slippage_usd
    } else {
        Decimal::ZERO
    };
    let cost_disposed =
        (merge_shares + yes_sold) * inv.avg(Leg::Yes) + (merge_shares + no_sold) * inv.avg(Leg::No);
    let remaining_yes = (inv.yes_shares - merge_shares - yes_sold).max(Decimal::ZERO);
    let remaining_no = (inv.no_shares - merge_shares - no_sold).max(Decimal::ZERO);
    let reliable = sell_yes.reliable && sell_no.reliable;
    ScenarioEstimate {
        name: name.into(),
        merge_shares,
        merge_collateral,
        merge_fee,
        proceeds,
        fees,
        slippage_usd: slippage,
        cost_disposed,
        realized_pnl: proceeds - cost_disposed,
        remaining_yes,
        remaining_no,
        fully_executable: remaining_yes <= eps() && remaining_no <= eps() && reliable,
        reliable,
        sell_yes,
        sell_no,
    }
}

/// Value one market position against the current books. Pure: the same inputs always give
/// the same numbers, and HARD CLOSE executes the recommended scenario with the same walk.
pub fn value_market(
    inv: &Inventory,
    yes: Option<&BookQuote>,
    no: Option<&BookQuote>,
    cfg: &GdsmConfig,
    policy: &LiquidationPolicy,
    now: i64,
) -> MarketValuation {
    let yes_side = SideMarket::from_quote(yes, now, policy);
    let no_side = SideMarket::from_quote(no, now, policy);
    let paired = inv.paired();
    let merge_then_sell = scenario("merge_then_sell", inv, paired, yes, no, cfg, policy, now);
    let sell_all = (paired > eps())
        .then(|| scenario("sell_all", inv, Decimal::ZERO, yes, no, cfg, policy, now));
    let (recommended, recommendation_reason) = match &sell_all {
        None => (
            "merge_then_sell".to_string(),
            if paired > eps() {
                "merge paired shares, sell the remainder".to_string()
            } else {
                "nothing paired: sell the held leg".to_string()
            },
        ),
        Some(sell) => {
            if sell.fully_executable && sell.proceeds > merge_then_sell.proceeds + dec("0.01") {
                (
                    "sell_all".to_string(),
                    format!(
                        "selling both legs returns {} vs {} from merging",
                        sell.proceeds.round_dp(4),
                        merge_then_sell.proceeds.round_dp(4)
                    ),
                )
            } else {
                (
                    "merge_then_sell".to_string(),
                    if sell.fully_executable {
                        format!(
                            "merging returns {} vs {} from selling both legs",
                            merge_then_sell.proceeds.round_dp(4),
                            sell.proceeds.round_dp(4)
                        )
                    } else {
                        "merge is certain; selling both legs cannot be fully executed at the limit"
                            .to_string()
                    },
                )
            }
        }
    };
    let held_mark = |shares: Decimal, side: &SideMarket| -> Option<Decimal> {
        if shares <= eps() {
            Some(Decimal::ZERO)
        } else {
            side.mark().map(|m| m * shares)
        }
    };
    let mark_value = match (
        held_mark(inv.yes_shares, &yes_side),
        held_mark(inv.no_shares, &no_side),
    ) {
        (Some(a), Some(b)) => Some(a + b),
        _ => None,
    };
    let cost_basis = inv.yes_cost + inv.no_cost;
    let mut valuation = MarketValuation {
        condition_id: inv.condition_id.clone(),
        title: inv.title.clone(),
        yes_shares: inv.yes_shares,
        no_shares: inv.no_shares,
        yes_avg: inv.avg(Leg::Yes),
        no_avg: inv.avg(Leg::No),
        yes_cost: inv.yes_cost,
        no_cost: inv.no_cost,
        cost_basis,
        paired,
        unpaired_yes: inv.unpaired(Leg::Yes),
        unpaired_no: inv.unpaired(Leg::No),
        pair_cost: inv.pair_cost(),
        yes: yes_side,
        no: no_side,
        mark_value,
        unrealized_pnl: mark_value.map(|m| m - cost_basis),
        merge_then_sell,
        sell_all,
        recommended,
        recommendation_reason,
        liquidatable: Liquidatable::Flat,
        reasons: vec![],
        data_reliable: true,
    };
    let chosen = valuation.recommended_scenario().clone();
    let held = inv.yes_shares > eps() || inv.no_shares > eps();
    let mut reasons = Vec::new();
    for (leg, est) in [("YES", &chosen.sell_yes), ("NO", &chosen.sell_no)] {
        if est.status != SellStatus::Nothing && est.status != SellStatus::Full {
            if let Some(reason) = &est.reason {
                reasons.push(format!("{leg}: {reason}"));
            }
        }
    }
    valuation.data_reliable = chosen.reliable;
    valuation.liquidatable = if !held {
        Liquidatable::Flat
    } else if chosen.fully_executable {
        Liquidatable::Full
    } else if chosen.merge_shares > eps()
        || chosen.sell_yes.fillable > eps()
        || chosen.sell_no.fillable > eps()
    {
        Liquidatable::Partial
    } else {
        Liquidatable::None
    };
    valuation.reasons = reasons;
    valuation
}

// ---------------------------------------------------------------------------
// Paper execution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SellRequest {
    pub condition_id: String,
    pub leg: Leg,
    pub shares: Decimal,
    /// Operator price floor. HARD CLOSE passes `None` and uses the policy limit.
    pub min_price: Option<Decimal>,
    /// Idempotency key. A key that already executed returns the original result.
    pub key: String,
    pub role: OrderLegRole,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SellExecution {
    pub order_id: String,
    pub condition_id: String,
    pub leg: Leg,
    pub requested: Decimal,
    pub filled: Decimal,
    pub unfilled: Decimal,
    pub limit_price: Decimal,
    pub vwap: Option<Decimal>,
    pub gross: Decimal,
    pub fee: Decimal,
    pub cost_removed: Decimal,
    pub realized_pnl: Decimal,
    pub levels: Vec<LevelFill>,
    /// `filled`, `partial` (IOC remainder cancelled), `unfilled`, or `already_executed`.
    pub status: String,
    pub reason: Option<String>,
    pub remaining_position: Decimal,
}

/// Shares of `leg` that are owned and not already offered by a live resting sell.
pub fn sellable_shares(state: &EngineState, condition_id: &str, leg: Leg) -> Decimal {
    let owned = state
        .markets
        .get(condition_id)
        .map(|m| m.shares(leg))
        .unwrap_or(Decimal::ZERO);
    let offered: Decimal = state
        .orders
        .iter()
        .filter(|o| {
            o.condition_id == condition_id && o.leg == leg && o.side == OrderSide::Sell && o.live()
        })
        .map(|o| o.remaining())
        .sum();
    (owned - offered).max(Decimal::ZERO)
}

fn replay_sell(state: &EngineState, order_id: &str, key: &str) -> Option<SellExecution> {
    let order = state.orders.iter().find(|o| o.id == order_id)?;
    let fee = (order.filled_cost - order.filled_notional).max(Decimal::ZERO);
    let levels = state
        .fills
        .iter()
        .filter(|f| f.order_id == order.id)
        .map(|f| LevelFill {
            price: f.price,
            shares: f.shares,
        })
        .collect();
    Some(SellExecution {
        order_id: order.id.clone(),
        condition_id: order.condition_id.clone(),
        leg: order.leg,
        requested: order.original_shares,
        filled: order.filled_shares,
        unfilled: order.remaining(),
        limit_price: order.limit,
        vwap: (order.filled_shares > Decimal::ZERO).then(|| order.average_fill_price()),
        gross: order.filled_notional,
        fee,
        cost_removed: Decimal::ZERO,
        realized_pnl: Decimal::ZERO,
        levels,
        status: "already_executed".into(),
        reason: Some(format!("action key {key} already executed")),
        remaining_position: state
            .markets
            .get(&order.condition_id)
            .map(|m| m.shares(order.leg))
            .unwrap_or(Decimal::ZERO),
    })
}

/// Paper IOC sell against the displayed bids. Fills only what the book shows at or above the
/// limit; the remainder is cancelled. Updates inventory, capital and the order/fill history.
pub fn execute_sell(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    req: &SellRequest,
    quote: &BookQuote,
    policy: &LiquidationPolicy,
    now: i64,
) -> Result<SellExecution, String> {
    if let Some(order_id) = state.liquidation_keys.get(&req.key).cloned() {
        return replay_sell(state, &order_id, &req.key)
            .ok_or_else(|| format!("action key {} recorded without its order", req.key));
    }
    let shares = order_shares(req.shares);
    if shares <= eps() {
        return Err("sell quantity must be positive".into());
    }
    let available = sellable_shares(state, &req.condition_id, req.leg);
    if shares > available + eps() {
        return Err(format!(
            "sell quantity {shares} exceeds the {available} {} shares available",
            leg_name(req.leg)
        ));
    }
    if quote.stale(now, policy) {
        return Err(format!(
            "order book is {}s old (limit {}s): refresh before selling",
            quote.fetch_age_secs(now),
            policy.max_book_age_secs
        ));
    }
    let est = estimate_sell(Some(quote), shares, req.min_price, policy, cfg.fee_bps, now);
    if est.status == SellStatus::BelowMinimum {
        return Err(est
            .reason
            .unwrap_or_else(|| "below minimum order size".into()));
    }
    let inv = state
        .markets
        .get(&req.condition_id)
        .ok_or_else(|| "no position in this market".to_string())?;
    let avg = inv.avg(req.leg);
    let cost_removed = est.fillable * avg;
    let realized = est.net - cost_removed;
    let limit = est.limit_price.or(req.min_price).unwrap_or(Decimal::ZERO);

    state.seq += 1;
    let order_id = format!(
        "liq-{}-{}-{}",
        req.condition_id,
        leg_name(req.leg).to_lowercase(),
        state.seq
    );
    let (status, cancellation_reason, outcome) = if est.fillable <= eps() {
        (
            OrderStatus::Cancelled,
            Some(format!(
                "ioc: nothing filled ({})",
                est.reason
                    .clone()
                    .unwrap_or_else(|| "no executable bid".into())
            )),
            "unfilled",
        )
    } else if est.unfilled > eps() {
        (
            OrderStatus::Cancelled,
            Some(format!(
                "ioc: {} of {} filled, remainder cancelled (displayed depth exhausted at limit {limit})",
                est.fillable, shares
            )),
            "partial",
        )
    } else {
        (OrderStatus::Filled, None, "filled")
    };
    state.orders.push(RestingOrder {
        id: order_id.clone(),
        condition_id: req.condition_id.clone(),
        leg: req.leg,
        side: OrderSide::Sell,
        limit,
        original_shares: shares,
        filled_shares: est.fillable,
        reserved_usd: Decimal::ZERO,
        status,
        placed_ts: now,
        cancel_effective_ts: None,
        cancel_requested_ts: None,
        cancel_scheduled_effective_ts: None,
        cancel_finalized_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Ioc,
        post_only: false,
        expiration_at: None,
        last_repriced_at: None,
        updated_at: now,
        cancellation_reason,
        replaces_order_id: None,
        filled_notional: est.gross,
        filled_cost: est.gross + est.fee,
        reprice_count: 0,
        leg_role: req.role,
    });
    for level in &est.levels {
        state.seq += 1;
        let notional = level.price * level.shares;
        state.fills.push(FillRecord {
            id: format!("fill-{}", state.seq),
            order_id: order_id.clone(),
            condition_id: req.condition_id.clone(),
            leg: req.leg,
            price: level.price,
            shares: level.shares,
            notional,
            fee: fee_on(notional, cfg.fee_bps),
            quality: FillQuality::BookWalk,
            ts: now,
            print_price: None,
            observed_ts: Some(now),
            cancel_effective_ts: None,
            cancel_requested_ts: None,
        });
    }
    if est.fillable > eps() {
        let inv = state
            .markets
            .get_mut(&req.condition_id)
            .ok_or_else(|| "no position in this market".to_string())?;
        inv.reduce(req.leg, est.fillable, cost_removed, realized, now);
        state.capital.invested = (state.capital.invested - cost_removed).max(Decimal::ZERO);
        state.capital.available += est.net;
        state.capital.realized += realized;
        state.stats.liquidation_pnl += realized;
    }
    state
        .liquidation_keys
        .insert(req.key.clone(), order_id.clone());
    super::inventory_lifecycle::sync_inventory_phases(state, cfg, now);
    state.note_equity();
    let remaining_position = state
        .markets
        .get(&req.condition_id)
        .map(|m| m.shares(req.leg))
        .unwrap_or(Decimal::ZERO);
    Ok(SellExecution {
        order_id,
        condition_id: req.condition_id.clone(),
        leg: req.leg,
        requested: shares,
        filled: est.fillable,
        unfilled: est.unfilled,
        limit_price: limit,
        vwap: est.vwap,
        gross: est.gross,
        fee: est.fee,
        cost_removed,
        realized_pnl: realized,
        levels: est.levels.clone(),
        status: outcome.into(),
        reason: est.reason.clone(),
        remaining_position,
    })
}

/// Merge `shares` (default: every paired share) into collateral at `1 - merge_fee_per_share`.
/// Unlike the strategy's automatic merge, this does not require the pair to have been
/// profitable: merging is a conversion, and the operator or HARD CLOSE chose it because it
/// returns more than selling both legs.
pub fn execute_merge(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    condition_id: &str,
    shares: Option<Decimal>,
    key: &str,
    now: i64,
) -> Result<MergeRecord, String> {
    if let Some(merge_id) = state.liquidation_keys.get(key).cloned() {
        return state
            .merges
            .iter()
            .find(|m| m.id == merge_id)
            .cloned()
            .ok_or_else(|| format!("action key {key} recorded without its merge"));
    }
    let inv = state
        .markets
        .get(condition_id)
        .ok_or_else(|| "no position in this market".to_string())?;
    let paired = inv.paired();
    let shares = shares.map_or(paired, |s| s.min(paired));
    if shares <= eps() {
        return Err("no paired YES/NO shares to merge".into());
    }
    let yes_avg = inv.avg(Leg::Yes);
    let no_avg = inv.avg(Leg::No);
    let next_merged = inv.merged_shares + shares;
    let merge_id = format!("merge:{condition_id}:{next_merged}");
    if state.merge_keys.contains(&merge_id) {
        return Err(format!("merge tranche {merge_id} already recorded"));
    }
    let yes_cost = shares * yes_avg;
    let no_cost = shares * no_avg;
    let collateral = shares * (Decimal::ONE - cfg.merge_fee_per_share);
    let pnl = collateral - yes_cost - no_cost;
    let inv = state
        .markets
        .get_mut(condition_id)
        .ok_or_else(|| "no position in this market".to_string())?;
    inv.yes_shares -= shares;
    inv.no_shares -= shares;
    inv.yes_cost = (inv.yes_cost - yes_cost).max(Decimal::ZERO);
    inv.no_cost = (inv.no_cost - no_cost).max(Decimal::ZERO);
    inv.merged_shares = next_merged;
    inv.realized += pnl;
    inv.touch_unpaired(now);
    state.capital.invested = (state.capital.invested - yes_cost - no_cost).max(Decimal::ZERO);
    state.capital.available += collateral;
    state.capital.realized += pnl;
    state.stats.merge_shares += shares;
    state.stats.merge_cost += yes_cost + no_cost;
    state.stats.merge_pnl += pnl;
    state.merge_keys.insert(merge_id.clone());
    state.seq += 1;
    let rec = MergeRecord {
        id: merge_id.clone(),
        condition_id: condition_id.into(),
        shares,
        yes_cost,
        no_cost,
        collateral,
        pnl,
        ts: now,
    };
    state.merges.push(rec.clone());
    state.liquidation_keys.insert(key.into(), merge_id);
    super::inventory_lifecycle::sync_inventory_phases(state, cfg, now);
    state.note_equity();
    Ok(rec)
}

/// Schedule a cancel for every live order of one market (or every market when `None`).
/// Returns how many cancels were newly requested. Cancels become effective only after
/// `cancel_delay_secs`, through the normal engine path.
pub fn request_cancels(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    condition_id: Option<&str>,
    reason: &str,
    now: i64,
) -> usize {
    let mut requested = 0;
    let effective = now + cfg.cancel_delay_secs.max(0);
    for order in state.orders.iter_mut() {
        if condition_id.is_some_and(|c| c != order.condition_id) {
            continue;
        }
        if !matches!(order.status, OrderStatus::Open | OrderStatus::Partial)
            || order.remaining() <= eps()
        {
            continue;
        }
        order.request_cancel(now, effective);
        order.updated_at = now;
        state
            .cancel_meta
            .entry(order.id.clone())
            .or_insert(super::analytics::CancelMeta {
                class: "risk".into(),
                reason: reason.into(),
                placed_ts: order.placed_ts,
                improvement_ticks: None,
            });
        requested += 1;
    }
    if condition_id.is_some() {
        let cid = condition_id.unwrap_or_default().to_string();
        state.pending_replaces.retain(|p| p.condition_id != cid);
    } else {
        state.pending_replaces.clear();
    }
    requested
}

/// Make cancels whose delay has passed effective and release their reserved cash.
/// Returns the number of orders that became cancelled.
pub fn settle_due_cancels(state: &mut EngineState, now: i64) -> usize {
    let mut release = Decimal::ZERO;
    let mut done = 0;
    let mut lifetimes = Vec::new();
    for order in state.orders.iter_mut() {
        if order.status != OrderStatus::CancelPending
            || order.cancel_effective_ts.unwrap_or(i64::MAX) > now
        {
            continue;
        }
        release += order.reserved_usd;
        order.reserved_usd = Decimal::ZERO;
        order.status = OrderStatus::Cancelled;
        order.cancel_effective_ts = None;
        order.cancel_finalized_ts = Some(now);
        order.updated_at = now;
        let reason = state
            .cancel_meta
            .get(&order.id)
            .map(|m| m.reason.clone())
            .unwrap_or_else(|| "cancel".into());
        order.cancellation_reason = Some(reason);
        lifetimes.push((now - order.placed_ts).max(0));
        done += 1;
    }
    state.stats.order_lifetimes_secs.extend(lifetimes);
    state.capital.reserved = (state.capital.reserved - release).max(Decimal::ZERO);
    state.capital.available += release;
    done
}

/// Orders still live (open, partially filled, or waiting for a cancel to take effect).
pub fn live_orders(state: &EngineState, condition_id: Option<&str>) -> usize {
    state
        .orders
        .iter()
        .filter(|o| o.live() && condition_id.is_none_or(|c| c == o.condition_id))
        .count()
}

pub fn leg_name(leg: Leg) -> &'static str {
    match leg {
        Leg::Yes => "YES",
        Leg::No => "NO",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{paper_10k, Level};

    fn book(bids: &[(&str, &str)], asks: &[(&str, &str)]) -> Book {
        Book {
            bids: bids
                .iter()
                .map(|(p, s)| Level {
                    price: dec(p),
                    size: dec(s),
                })
                .collect(),
            asks: asks
                .iter()
                .map(|(p, s)| Level {
                    price: dec(p),
                    size: dec(s),
                })
                .collect(),
            tick_size: dec("0.01"),
        }
    }

    fn quote(bids: &[(&str, &str)], asks: &[(&str, &str)], fetched_at: i64) -> BookQuote {
        BookQuote {
            book: book(bids, asks),
            min_order_size: dec("5"),
            fetched_at,
            venue_ts: Some(fetched_at - 3),
        }
    }

    fn inventory(yes: &str, yes_cost: &str, no: &str, no_cost: &str) -> Inventory {
        let mut inv = Inventory::new("0xm", "grp", "Market M");
        inv.yes_shares = dec(yes);
        inv.yes_cost = dec(yes_cost);
        inv.no_shares = dec(no);
        inv.no_cost = dec(no_cost);
        inv
    }

    fn state_with(inv: Inventory) -> EngineState {
        let mut state = EngineState::new(dec("1000"));
        let cost = inv.yes_cost + inv.no_cost;
        state.capital.available -= cost;
        state.capital.invested += cost;
        state.markets.insert(inv.condition_id.clone(), inv);
        assert!(state.capital.identity_ok());
        state
    }

    fn policy() -> LiquidationPolicy {
        LiquidationPolicy::default()
    }

    #[test]
    fn walks_multiple_bid_levels_in_price_order() {
        let q = quote(
            &[("0.40", "30"), ("0.42", "50"), ("0.41", "40")],
            &[("0.45", "10")],
            100,
        );
        let est = estimate_sell(Some(&q), dec("100"), None, &policy(), 0, 100);
        assert_eq!(est.status, SellStatus::Full);
        assert_eq!(est.levels.len(), 3);
        assert_eq!(
            est.levels[0],
            LevelFill {
                price: dec("0.42"),
                shares: dec("50")
            }
        );
        assert_eq!(
            est.levels[1],
            LevelFill {
                price: dec("0.41"),
                shares: dec("40")
            }
        );
        assert_eq!(
            est.levels[2],
            LevelFill {
                price: dec("0.40"),
                shares: dec("10")
            }
        );
        assert_eq!(est.gross, dec("41.40"));
        assert_eq!(est.vwap, Some(dec("0.414")));
        // 100 * 0.42 - 41.40
        assert_eq!(est.slippage_usd, dec("0.60"));
    }

    #[test]
    fn partial_depth_leaves_the_remainder_unfilled() {
        let q = quote(&[("0.50", "20"), ("0.49", "10")], &[("0.52", "10")], 100);
        let est = estimate_sell(Some(&q), dec("100"), None, &policy(), 0, 100);
        assert_eq!(est.status, SellStatus::Partial);
        assert_eq!(est.fillable, dec("30"));
        assert_eq!(est.unfilled, dec("70"));
        assert!(est.reason.unwrap().contains("only 30 of 100"));
    }

    #[test]
    fn levels_below_the_aggressive_limit_are_not_sold() {
        // 5% under 0.50 is 0.475 -> 0.47 on a 0.01 tick: the 0.30 level is excluded.
        let q = quote(&[("0.50", "10"), ("0.30", "1000")], &[], 100);
        let est = estimate_sell(Some(&q), dec("50"), None, &policy(), 0, 100);
        assert_eq!(est.limit_price, Some(dec("0.47")));
        assert_eq!(est.fillable, dec("10"));
        assert_eq!(est.status, SellStatus::Partial);
    }

    #[test]
    fn operator_price_floor_tightens_the_limit() {
        let q = quote(&[("0.50", "10"), ("0.48", "10")], &[], 100);
        let est = estimate_sell(Some(&q), dec("20"), Some(dec("0.49")), &policy(), 0, 100);
        assert_eq!(est.limit_price, Some(dec("0.49")));
        assert_eq!(est.fillable, dec("10"));
    }

    #[test]
    fn fees_are_charged_per_level_on_notional() {
        let q = quote(&[("0.50", "100")], &[], 100);
        let est = estimate_sell(Some(&q), dec("100"), None, &policy(), 200, 100);
        assert_eq!(est.gross, dec("50"));
        assert_eq!(est.fee, dec("1"));
        assert_eq!(est.net, dec("49"));
    }

    #[test]
    fn zero_bids_is_not_liquidatable_and_invents_no_price() {
        let q = quote(&[], &[("0.20", "50")], 100);
        let est = estimate_sell(Some(&q), dec("100"), None, &policy(), 0, 100);
        assert_eq!(est.status, SellStatus::NoBids);
        assert_eq!(est.vwap, None);
        assert_eq!(est.net, Decimal::ZERO);
    }

    #[test]
    fn dust_below_the_minimum_order_size_is_flagged() {
        let q = quote(&[("0.50", "100")], &[], 100);
        let est = estimate_sell(Some(&q), dec("3.5"), None, &policy(), 0, 100);
        assert_eq!(est.status, SellStatus::BelowMinimum);
        assert_eq!(est.fillable, Decimal::ZERO);
    }

    #[test]
    fn stale_and_missing_books_are_flagged_unreliable() {
        let q = quote(&[("0.50", "100")], &[], 100);
        let stale = estimate_sell(Some(&q), dec("10"), None, &policy(), 0, 200);
        assert_eq!(stale.status, SellStatus::BookStale);
        assert!(!stale.reliable);
        let missing = estimate_sell(None, dec("10"), None, &policy(), 0, 200);
        assert_eq!(missing.status, SellStatus::BookUnavailable);
        assert!(!missing.reliable);
        assert_eq!(missing.vwap, None);
    }

    #[test]
    fn a_pair_prefers_merge_when_selling_both_returns_less() {
        let inv = inventory("100", "45", "100", "50");
        let yes = quote(&[("0.40", "500")], &[("0.43", "50")], 100);
        let no = quote(&[("0.55", "500")], &[("0.58", "50")], 100);
        let v = value_market(&inv, Some(&yes), Some(&no), &paper_10k(), &policy(), 100);
        assert_eq!(v.recommended, "merge_then_sell");
        assert_eq!(v.merge_then_sell.proceeds, dec("100"));
        let sell = v.sell_all.as_ref().unwrap();
        assert_eq!(sell.proceeds, dec("95"));
        assert_eq!(v.liquidatable, Liquidatable::Full);
        assert_eq!(v.merge_then_sell.realized_pnl, dec("5"));
    }

    #[test]
    fn a_pair_prefers_selling_when_bids_sum_above_merge_collateral() {
        let mut cfg = paper_10k();
        cfg.merge_fee_per_share = dec("0.05");
        let inv = inventory("10", "4", "10", "4");
        let yes = quote(&[("0.50", "100")], &[("0.52", "50")], 100);
        let no = quote(&[("0.49", "100")], &[("0.51", "50")], 100);
        let v = value_market(&inv, Some(&yes), Some(&no), &cfg, &policy(), 100);
        // merge: 10 * 0.95 = 9.5; sell: 5 + 4.9 = 9.9
        assert_eq!(v.recommended, "sell_all");
        assert_eq!(v.recommended_scenario().proceeds, dec("9.9"));
    }

    #[test]
    fn unpaired_remainder_is_sold_after_the_merge() {
        let inv = inventory("150", "60", "100", "50");
        let yes = quote(&[("0.40", "30")], &[("0.43", "50")], 100);
        let no = quote(&[("0.55", "500")], &[("0.58", "50")], 100);
        let v = value_market(&inv, Some(&yes), Some(&no), &paper_10k(), &policy(), 100);
        let s = &v.merge_then_sell;
        assert_eq!(s.merge_shares, dec("100"));
        assert_eq!(s.sell_yes.requested, dec("50"));
        assert_eq!(s.sell_yes.fillable, dec("30"));
        assert_eq!(s.remaining_yes, dec("20"));
        assert_eq!(v.liquidatable, Liquidatable::Partial);
        assert!(v.reasons.iter().any(|r| r.starts_with("YES:")));
    }

    #[test]
    fn marks_and_unrealized_pnl_use_the_mid() {
        let inv = inventory("100", "40", "0", "0");
        let yes = quote(&[("0.30", "500")], &[("0.34", "50")], 100);
        let v = value_market(&inv, Some(&yes), None, &paper_10k(), &policy(), 100);
        assert_eq!(v.mark_value, Some(dec("32")));
        assert_eq!(v.unrealized_pnl, Some(dec("-8")));
        assert_eq!(v.merge_then_sell.sell_yes.net, dec("30"));
        assert_eq!(v.merge_then_sell.realized_pnl, dec("-10"));
    }

    #[test]
    fn a_held_leg_without_a_book_has_no_mark() {
        let inv = inventory("100", "40", "0", "0");
        let v = value_market(&inv, None, None, &paper_10k(), &policy(), 100);
        assert_eq!(v.mark_value, None);
        assert_eq!(v.unrealized_pnl, None);
        assert_eq!(v.liquidatable, Liquidatable::None);
        assert!(!v.data_reliable);
    }

    #[test]
    fn execution_matches_the_estimate_and_keeps_the_cash_identity() {
        let inv = inventory("100", "40", "0", "0");
        let mut state = state_with(inv.clone());
        let q = quote(&[("0.42", "60"), ("0.41", "100")], &[("0.45", "10")], 100);
        let est = value_market(&inv, Some(&q), None, &paper_10k(), &policy(), 100);
        let req = SellRequest {
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            shares: dec("100"),
            min_price: None,
            key: "k1".into(),
            role: OrderLegRole::Liquidation,
        };
        let exec = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 100).unwrap();
        assert_eq!(exec.status, "filled");
        assert_eq!(exec.gross, est.merge_then_sell.sell_yes.gross);
        assert_eq!(exec.realized_pnl, est.merge_then_sell.realized_pnl);
        assert_eq!(exec.remaining_position, Decimal::ZERO);
        assert!(state.capital.identity_ok());
        assert_eq!(state.capital.invested, Decimal::ZERO);
        let order = state.orders.iter().find(|o| o.id == exec.order_id).unwrap();
        assert_eq!(order.side, OrderSide::Sell);
        assert_eq!(order.time_in_force, TimeInForce::Ioc);
        assert_eq!(state.fills.len(), 2);
    }

    #[test]
    fn a_repeated_key_never_sells_twice() {
        let mut state = state_with(inventory("100", "40", "0", "0"));
        let q = quote(&[("0.42", "1000")], &[], 100);
        let req = SellRequest {
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            shares: dec("40"),
            min_price: None,
            key: "dup".into(),
            role: OrderLegRole::ManualSell,
        };
        let first = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 100).unwrap();
        let second = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 100).unwrap();
        assert_eq!(second.status, "already_executed");
        assert_eq!(second.order_id, first.order_id);
        assert_eq!(state.markets["0xm"].yes_shares, dec("60"));
        assert_eq!(state.orders.len(), 1);
    }

    #[test]
    fn partial_execution_cancels_the_ioc_remainder() {
        let mut state = state_with(inventory("100", "40", "0", "0"));
        let q = quote(&[("0.42", "30")], &[], 100);
        let req = SellRequest {
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            shares: dec("100"),
            min_price: None,
            key: "p".into(),
            role: OrderLegRole::Liquidation,
        };
        let exec = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 100).unwrap();
        assert_eq!(exec.status, "partial");
        assert_eq!(exec.filled, dec("30"));
        assert_eq!(exec.remaining_position, dec("70"));
        let order = &state.orders[0];
        assert_eq!(order.status, OrderStatus::Cancelled);
        assert!(order
            .cancellation_reason
            .as_ref()
            .unwrap()
            .contains("remainder cancelled"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn selling_more_than_owned_is_refused() {
        let mut state = state_with(inventory("10", "4", "0", "0"));
        let q = quote(&[("0.42", "1000")], &[], 100);
        let req = SellRequest {
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            shares: dec("11"),
            min_price: None,
            key: "x".into(),
            role: OrderLegRole::ManualSell,
        };
        let err = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 100).unwrap_err();
        assert!(err.contains("exceeds"));
        assert!(state.orders.is_empty());
    }

    #[test]
    fn a_stale_book_is_never_executed_against() {
        let mut state = state_with(inventory("10", "4", "0", "0"));
        let q = quote(&[("0.42", "1000")], &[], 100);
        let req = SellRequest {
            condition_id: "0xm".into(),
            leg: Leg::Yes,
            shares: dec("10"),
            min_price: None,
            key: "s".into(),
            role: OrderLegRole::Liquidation,
        };
        let err = execute_sell(&mut state, &paper_10k(), &req, &q, &policy(), 500).unwrap_err();
        assert!(err.contains("refresh"));
        assert_eq!(state.markets["0xm"].yes_shares, dec("10"));
    }

    #[test]
    fn forced_merge_converts_pairs_even_at_a_loss_and_is_idempotent() {
        let mut state = state_with(inventory("100", "55", "80", "48"));
        let rec = execute_merge(&mut state, &paper_10k(), "0xm", None, "m1", 100).unwrap();
        assert_eq!(rec.shares, dec("80"));
        // yes avg 0.55, no avg 0.60: pair cost 1.15 -> loss 0.15/share
        assert_eq!(rec.pnl, dec("-12"));
        assert_eq!(state.markets["0xm"].yes_shares, dec("20"));
        assert_eq!(state.markets["0xm"].no_shares, Decimal::ZERO);
        let again = execute_merge(&mut state, &paper_10k(), "0xm", None, "m1", 100).unwrap();
        assert_eq!(again, rec);
        assert_eq!(state.merges.len(), 1);
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn cancels_are_requests_until_the_delay_passes() {
        let mut state = EngineState::new(dec("1000"));
        state.capital.available -= dec("10");
        state.capital.reserved += dec("10");
        state.orders.push(RestingOrder {
            id: "o1".into(),
            condition_id: "0xm".into(),
            original_shares: dec("20"),
            reserved_usd: dec("10"),
            limit: dec("0.5"),
            ..Default::default()
        });
        let cfg = paper_10k();
        assert_eq!(request_cancels(&mut state, &cfg, None, "test", 100), 1);
        assert_eq!(state.orders[0].status, OrderStatus::CancelPending);
        assert_eq!(live_orders(&state, None), 1);
        assert_eq!(settle_due_cancels(&mut state, 100), 0);
        assert_eq!(
            settle_due_cancels(&mut state, 100 + cfg.cancel_delay_secs),
            1
        );
        assert_eq!(live_orders(&state, None), 0);
        assert_eq!(state.capital.reserved, Decimal::ZERO);
        assert!(state.capital.identity_ok());
    }
}
