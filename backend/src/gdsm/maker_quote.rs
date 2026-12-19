//! The entry and quoting engine of GDSM Adaptive Maker Inventory Trading (2026-12-18):
//! whether a resting BUY or SELL is placed at all, at which price and how large, from what
//! the market has been doing.
//!
//! A purchase is one decision over three scenarios of the same shares ([`EntryScenarios`]):
//! BUY then SELL, BUY then the other leg then MERGE, and holding. A pair that can be
//! merged is one way out; it is not a condition of the purchase. A purchase with no
//! observed way out is a directional bet and is refused (`min_exit_probability`).
//!
//! Settings: `GdsmConfig::maker_quoting`. A config stored without the block reads as the
//! defaults, every component on. With every switch off (`MakerQuotingConfig::mechanics`,
//! the base of the mechanics tests) a purchase joins the best bid without a valuation.
//!
//! The pieces, each transparent and none of them a trained model:
//!
//! * **Flow** ([`LegFlow`]): exponentially decayed counts and volumes of the public prints
//!   of each leg, by aggressor side. They give a trade rate and a mean trade size.
//! * **Fill probability** ([`estimate_fill`]): a bid is filled by sell-aggressor prints
//!   after the displayed size ahead of it has traded; the number of prints in a horizon is
//!   Poisson. Volume that leaves the book without a print is never counted as a fill.
//!   With few prints the estimate is marked uncertain and the best bid is used.
//! * **Adverse selection** ([`toxicity`]): a score in `[0, 1]` from the recent price move
//!   against the order, the aggressor imbalance, a run of one-sided prints, a wider
//!   spread, thinner depth, short-term against long-term volatility and the markouts of
//!   the strategy's own fills. It can shrink a new bid, step it back, pause new entries
//!   on the market and withdraw an unfilled first-leg bid. It never sells inventory.
//! * **Expected value** ([`decide_buy`], [`decide_sell`]): for every allowed price the
//!   expected net result per dollar and day of the whole cycle (entry fill, exit by SELL
//!   or MERGE, the value of a position that is not exited, adverse selection, fees, the
//!   cost of capital). Another price replaces the best bid only when it is
//!   better by a configured margin; a resting order is kept unless a new price is better
//!   by a larger margin, because a cancel gives up its place in the queue.
//! * **Inventory skew** ([`utilisation`]): the fuller the exposure limits, the further
//!   back and the smaller a new purchase, and the more an exit is worth.
//! * **Waiting inventory** ([`update_waiting`]): an unpaired position with no profitable
//!   exit and nothing pending stops taking a market slot. It stays watched and inside
//!   every financial limit.
//!
//! Everything kept here is an observation of the market or a counter. It is bounded per
//! market, saved with the market's observation row and never forces a transaction.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    dec, fee_on, floor_to_tick, max_second_leg_price, one, pair_ok, valid_tick, zero, Aggressor,
    Book, EngineState, GdsmConfig, Inventory, Leg, MarketSnap, OrderSide, OrderStatus, Regime,
    StepReport,
};

pub const REJECT_QUOTE_ADVERSE_SELECTION: &str = "REJECT_QUOTE_ADVERSE_SELECTION";
pub const REJECT_QUOTE_EXPECTED_VALUE: &str = "REJECT_QUOTE_EXPECTED_VALUE";
pub const REJECT_QUOTE_ADAPTIVE_SIZE: &str = "REJECT_QUOTE_ADAPTIVE_SIZE";
pub const CANCEL_ADVERSE_SELECTION: &str = "CANCEL_ADVERSE_SELECTION";

/// Most markouts of one market waiting for their horizons.
const MAX_PENDING_MARKOUTS: usize = 16;
/// Most fill predictions of one market waiting for their outcome.
const MAX_PREDICTIONS: usize = 8;
/// A stored decision is refreshed at least this often while its price is unchanged.
const DIAG_REFRESH_SECS: i64 = 60;
const FAST_VAR_SECS: f64 = 300.0;
const SLOW_VAR_SECS: f64 = 6.0 * 3600.0;
const BOOK_AVG_SECS: f64 = 1800.0;
const MOVE_WINDOW_SECS: i64 = 300;

// ---- configuration ---------------------------------------------------------------------

/// Entry and quoting settings. Every component has its own switch, so each can be
/// measured alone; with all of them off a purchase joins the best bid and the block only
/// collects execution metrics.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MakerQuotingConfig {
    /// Choose the bid and the exit ask among several prices by expected value.
    pub adaptive_price: bool,
    /// Step a new first leg back, shrink it and value an exit more as unpaired limits fill.
    pub inventory_skew: bool,
    /// Act on the adverse-selection score: smaller and more conservative bids, a pause of
    /// new entries, withdrawal of an unfilled first-leg bid.
    pub adverse_selection: bool,
    /// Use the expected efficiency of a market when discovery ranks and admits it.
    pub opportunity_scoring: bool,
    /// Re-post the unfilled remainder of the first purchase of a market at its original
    /// price, inside its original share count, while the market has not moved against it.
    pub complete_initial_entry: bool,
    /// Unpaired positions that may wait without a market slot. 0 keeps every position in
    /// a slot.
    pub waiting_max_markets: u32,
    /// How long a position has had no profitable exit and no order before it waits.
    pub waiting_after_secs: i64,
    /// Most ticks a bid may improve on the best bid (it stays below the ask).
    pub max_improve_ticks: u32,
    /// Most ticks below the best bid that are considered.
    pub max_passive_ticks: u32,
    /// Most ticks an exit ask may go below the best ask (it stays above the bid and the
    /// profit floor).
    pub sell_improve_ticks: u32,
    /// Horizons the fill probability is reported for, seconds.
    pub fill_horizons_secs: Vec<i64>,
    /// Horizon an entry is judged over.
    pub decision_horizon_secs: i64,
    /// Horizon an exit is judged over.
    pub cycle_horizon_secs: i64,
    /// Half-life of the trade-flow counters.
    pub flow_half_life_secs: i64,
    /// Fewer decayed prints than this on the leg: the estimate is uncertain and the
    /// best bid is used.
    pub min_flow_samples: Decimal,
    /// Another price replaces the best bid only when its efficiency is better by
    /// this many percent.
    pub min_advantage_pct: Decimal,
    /// A resting order is replaced only when the new price is better by this many percent.
    pub min_reprice_advantage_pct: Decimal,
    /// A resting order younger than this is not replaced for a better expected value.
    pub reprice_min_age_secs: i64,
    /// Cost of a dollar tied up for a day, basis points.
    pub opportunity_cost_bps_per_day: Decimal,
    /// Standard deviations of price over the exit horizon charged to an unexited position.
    pub risk_aversion: Decimal,
    /// Place no new first leg whose expected value is not positive.
    pub refuse_negative_ev: bool,
    /// Horizons of the signed markout after a fill, seconds.
    pub markout_horizons_secs: Vec<i64>,
    pub toxicity_reduce_at: Decimal,
    pub toxicity_pause_at: Decimal,
    pub toxicity_cancel_at: Decimal,
    pub toxicity_pause_secs: i64,
    /// Largest share of a new first leg that adverse selection may take away.
    pub max_size_reduction: Decimal,
    /// Ticks a new first leg steps back when an unpaired limit is full.
    pub skew_max_ticks: u32,
    /// Share of a new first leg that a full unpaired limit takes away.
    pub skew_size_reduction: Decimal,
    /// How long after its first fill the first purchase of a market may be completed.
    pub entry_completion_secs: i64,
    /// Weight, in prints, of the strategy-wide average trade flow in the estimate of a
    /// market that has few prints of its own. 0 uses the market's own prints only.
    pub flow_prior_prints: Decimal,
    /// Research switch: a first purchase is allowed only at a price from which the second
    /// leg at the opposite best bid closes a profitable pair (the rule of the former
    /// merge-first strategy). Off in every profile.
    pub require_merge_path: bool,
    /// A first purchase needs at least this probability of leaving the position by a
    /// profitable SELL or MERGE inside the cycle horizon: a bid with no observed way out
    /// is a directional purchase and is refused.
    pub min_exit_probability: Decimal,
}

impl MakerQuotingConfig {
    /// Every valuation switched off: the bid joins the best bid and is never refused for
    /// its expected value. The mechanics of orders, fills and accounting are tested on
    /// this; no strategy is created with it.
    pub fn mechanics() -> Self {
        Self {
            adaptive_price: false,
            inventory_skew: false,
            adverse_selection: false,
            opportunity_scoring: false,
            complete_initial_entry: false,
            waiting_max_markets: 0,
            refuse_negative_ev: false,
            ..Self::default()
        }
    }
}

impl Default for MakerQuotingConfig {
    fn default() -> Self {
        Self {
            adaptive_price: true,
            inventory_skew: true,
            adverse_selection: true,
            opportunity_scoring: true,
            complete_initial_entry: true,
            waiting_max_markets: 0,
            waiting_after_secs: 1800,
            max_improve_ticks: 1,
            max_passive_ticks: 2,
            sell_improve_ticks: 1,
            fill_horizons_secs: vec![60, 300, 900, 3600],
            decision_horizon_secs: 900,
            cycle_horizon_secs: 86_400,
            flow_half_life_secs: 3600,
            min_flow_samples: dec("5"),
            min_advantage_pct: dec("25"),
            min_reprice_advantage_pct: dec("50"),
            reprice_min_age_secs: 120,
            opportunity_cost_bps_per_day: dec("5"),
            risk_aversion: one(),
            refuse_negative_ev: true,
            markout_horizons_secs: vec![1, 5, 30, 60, 300, 900, 3600],
            toxicity_reduce_at: dec("0.35"),
            toxicity_pause_at: dec("0.6"),
            toxicity_cancel_at: dec("0.8"),
            toxicity_pause_secs: 900,
            max_size_reduction: dec("0.5"),
            skew_max_ticks: 2,
            skew_size_reduction: dec("0.5"),
            entry_completion_secs: 3600,
            flow_prior_prints: dec("2"),
            require_merge_path: false,
            min_exit_probability: dec("0.05"),
        }
    }
}

/// The quoting settings of a strategy; the defaults for one stored without the block.
pub fn settings(cfg: &GdsmConfig) -> &MakerQuotingConfig {
    &cfg.maker_quoting
}

fn unit(name: &str, value: Decimal) -> Result<(), String> {
    if value < zero() || value > one() {
        return Err(format!("maker_quoting.{name} must be between 0 and 1"));
    }
    Ok(())
}

pub fn validate(cfg: &GdsmConfig) -> Result<(), String> {
    let m = settings(cfg);
    if m.max_improve_ticks > 3 || m.sell_improve_ticks > 3 {
        return Err("maker_quoting: at most 3 ticks of improvement".into());
    }
    if m.max_passive_ticks > 10 || m.skew_max_ticks > 10 {
        return Err("maker_quoting: at most 10 passive or skew ticks".into());
    }
    let horizons = |name: &str, v: &[i64]| -> Result<(), String> {
        if v.is_empty() || v.len() > 8 || v.iter().any(|h| *h <= 0 || *h > 7 * 86_400) {
            return Err(format!(
                "maker_quoting.{name} needs 1 to 8 horizons between 1 second and 7 days"
            ));
        }
        if v.windows(2).any(|w| w[0] >= w[1]) {
            return Err(format!("maker_quoting.{name} must be increasing"));
        }
        Ok(())
    };
    horizons("fill_horizons_secs", &m.fill_horizons_secs)?;
    horizons("markout_horizons_secs", &m.markout_horizons_secs)?;
    for (name, v) in [
        ("decision_horizon_secs", m.decision_horizon_secs),
        ("cycle_horizon_secs", m.cycle_horizon_secs),
        ("flow_half_life_secs", m.flow_half_life_secs),
    ] {
        if !(60..=30 * 86_400).contains(&v) {
            return Err(format!(
                "maker_quoting.{name} must be between 60 seconds and 30 days"
            ));
        }
    }
    if m.reprice_min_age_secs < 0
        || m.toxicity_pause_secs < 0
        || m.entry_completion_secs < 0
        || m.waiting_after_secs < 0
    {
        return Err("maker_quoting: durations must not be negative".into());
    }
    if m.min_flow_samples < one() {
        return Err("maker_quoting.min_flow_samples must be at least 1".into());
    }
    if m.min_advantage_pct < zero() || m.min_reprice_advantage_pct < m.min_advantage_pct {
        return Err(
            "maker_quoting needs 0 <= min_advantage_pct <= min_reprice_advantage_pct".into(),
        );
    }
    if m.opportunity_cost_bps_per_day < zero() || m.risk_aversion < zero() {
        return Err("maker_quoting: cost of capital and risk aversion must not be negative".into());
    }
    unit("toxicity_reduce_at", m.toxicity_reduce_at)?;
    unit("toxicity_pause_at", m.toxicity_pause_at)?;
    unit("toxicity_cancel_at", m.toxicity_cancel_at)?;
    unit("max_size_reduction", m.max_size_reduction)?;
    unit("skew_size_reduction", m.skew_size_reduction)?;
    if m.toxicity_reduce_at > m.toxicity_pause_at || m.toxicity_pause_at > m.toxicity_cancel_at {
        return Err("maker_quoting needs toxicity_reduce_at <= pause_at <= cancel_at".into());
    }
    if m.max_size_reduction >= one() || m.skew_size_reduction >= one() {
        return Err("maker_quoting: a size reduction must stay below 1".into());
    }
    unit("min_exit_probability", m.min_exit_probability)?;
    if m.flow_prior_prints < zero() || m.flow_prior_prints > dec("100") {
        return Err("maker_quoting.flow_prior_prints must be between 0 and 100".into());
    }
    if m.waiting_max_markets > 500 {
        return Err("maker_quoting.waiting_max_markets must be at most 500".into());
    }
    Ok(())
}

// ---- state -----------------------------------------------------------------------------

fn r6(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    (x * 1e6).round() / 1e6
}

fn f(d: Decimal) -> f64 {
    d.to_f64().unwrap_or(0.0)
}

fn d4(x: f64) -> Decimal {
    Decimal::from_f64(r6(x)).unwrap_or_default().round_dp(6)
}

fn is_zero_f(x: &f64) -> bool {
    *x == 0.0
}

fn is_zero_i(x: &i64) -> bool {
    *x == 0
}

fn is_zero_u(x: &u32) -> bool {
    *x == 0
}

/// Decayed print counters of one leg. Values are as of `ts`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LegFlow {
    /// Sell-aggressor prints: the flow that fills a resting bid.
    pub sell_n: f64,
    pub sell_vol: f64,
    /// Buy-aggressor prints: the flow that fills a resting ask.
    pub buy_n: f64,
    pub buy_vol: f64,
    /// Volumes over a twelve times shorter half-life, for the imbalance.
    pub sell_fast: f64,
    pub buy_fast: f64,
    /// Time the counters are decayed to.
    pub ts: i64,
    /// Start of the observation (the oldest print seen first, or the first step).
    pub since: i64,
    /// Newest print time counted, and how many prints of that second were counted.
    pub mark_ts: i64,
    pub mark_n: u32,
    /// Consecutive prints of one side: positive sells, negative buys.
    pub run: i32,
}

impl LegFlow {
    /// Whether the leg has been watched long enough for its own rate to stand alone.
    fn known(&self) -> bool {
        self.since != 0 && self.ts - self.since >= PRIOR_MIN_OBSERVED_SECS
    }

    fn decay_to(&mut self, now: i64, half_life: f64) {
        if self.ts == 0 {
            self.ts = now;
            if self.since == 0 {
                self.since = now;
            }
            return;
        }
        let dt = (now - self.ts).max(0) as f64;
        if dt <= 0.0 {
            return;
        }
        let slow = 0.5f64.powf(dt / half_life);
        let fast = 0.5f64.powf(dt / (half_life / 12.0));
        self.sell_n = r6(self.sell_n * slow);
        self.sell_vol = r6(self.sell_vol * slow);
        self.buy_n = r6(self.buy_n * slow);
        self.buy_vol = r6(self.buy_vol * slow);
        self.sell_fast = r6(self.sell_fast * fast);
        self.buy_fast = r6(self.buy_fast * fast);
        self.ts = now;
    }

    /// `(prints per second, mean print size, decayed print count)` of one aggressor side.
    pub fn rate(&self, side: Aggressor, half_life: f64) -> (f64, f64, f64) {
        let (n, vol) = match side {
            Aggressor::Sell => (self.sell_n, self.sell_vol),
            _ => (self.buy_n, self.buy_vol),
        };
        if n <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        let tau = half_life / std::f64::consts::LN_2;
        let seen = (self.ts - self.since).max(0) as f64;
        // A decayed counter that has run for `seen` seconds holds the prints of
        // `tau * (1 - exp(-seen / tau))` seconds.
        let window = (tau * (1.0 - (-seen / tau).exp())).max(60.0);
        (n / window, vol / n, n)
    }
}

/// Signed markout of fills: against the fill price and against the mid at the fill.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MarkoutAgg {
    pub n: u32,
    /// Sum of `side × (mid at the horizon − fill price)`, dollars per share.
    pub sum: f64,
    /// Sum of `side × (mid at the horizon − mid at the fill)`: the move after the fill.
    pub sum_mid: f64,
    /// Samples whose move after the fill was against the order.
    pub adverse: u32,
    /// Horizons that passed without a fresh book inside their tolerance.
    pub missed: u32,
}

impl MarkoutAgg {
    pub fn mean(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / self.n as f64)
    }
    pub fn mean_mid(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum_mid / self.n as f64)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PendingMarkout {
    pub ts: i64,
    pub buy: bool,
    pub leg: Leg,
    pub price: f64,
    pub mid0: f64,
    /// Index of the next horizon to sample.
    pub next: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FillPrediction {
    pub order_id: String,
    /// Predicted probability of any fill inside the decision horizon.
    pub p: f64,
    pub due: i64,
}

/// One price the decision looked at.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Candidate {
    pub label: String,
    pub price: Decimal,
    /// Displayed size that trades before the order.
    pub queue: f64,
    /// Probability of any fill at each configured horizon.
    pub p_fill: Vec<f64>,
    /// The same at the decision horizon with the trade rate one standard error lower.
    pub p_fill_low: f64,
    /// Expected filled share of the order inside the decision horizon (lower rate).
    pub fill_fraction: f64,
    /// Expected net result per share of a filled order, dollars.
    pub ev_per_share: f64,
    /// Expected net result per dollar and day, percent.
    pub efficiency_pct_day: f64,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    /// Scenarios behind the expected value of a bid (absent for an ask).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenarios: Option<EntryScenarios>,
}

/// What a filled bid is expected to become. Probabilities use the lower trade rate.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EntryScenarios {
    /// BUY then SELL: a maker ask at or above the profit floor fills inside the cycle.
    pub p_sell: f64,
    pub sell_price: f64,
    pub sell_net: f64,
    /// BUY, then the other leg, then MERGE.
    pub p_merge: f64,
    pub merge_bid: f64,
    pub merge_net: f64,
    /// Cash the second leg needs per share.
    pub merge_capital: f64,
    /// Probability that at least one exit happens.
    pub p_exit: f64,
    /// Neither exit: the value of the share held, after the adverse move and the charge
    /// for price risk (to the market's end when it ends inside the cycle).
    pub hold_value: f64,
    pub price_risk: f64,
    pub adverse_cost: f64,
    /// Expected days from the order to the end of the cycle.
    pub cycle_days: f64,
    pub carry: f64,
}

/// Strategy-wide average trade flow of one market leg (`observe`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FlowPrior {
    /// Sell-aggressor prints per second and their mean size.
    pub sell_rate: f64,
    pub sell_mean: f64,
    pub buy_rate: f64,
    pub buy_mean: f64,
    /// Legs averaged.
    pub legs: u32,
    pub ts: i64,
}

impl FlowPrior {
    /// Nothing to store. The refresh time counts: a state read back equals the one saved.
    fn is_empty(&self) -> bool {
        self.legs == 0 && self.ts == 0
    }
    /// `(rate, mean size, effective prints)` of `flow` shrunk towards the average by
    /// `weight` prints, while the leg is still unknown.
    ///
    /// A leg watched for [`PRIOR_MIN_OBSERVED_SECS`] has a rate of its own, zero included:
    /// the average stands in for what has not been observed, never for an observed
    /// silence. Without this a leg that never traded borrowed the flow of the busy ones and
    /// made an exit through it look certain over the cycle (2026-12-19).
    fn blend(&self, flow: &LegFlow, side: Aggressor, half: f64, weight: f64) -> (f64, f64, f64) {
        let (rate, mean, n) = flow.rate(side, half);
        if flow.known() {
            return (rate, mean, n);
        }
        let (prior_rate, prior_mean) = match side {
            Aggressor::Sell => (self.sell_rate, self.sell_mean),
            _ => (self.buy_rate, self.buy_mean),
        };
        if weight <= 0.0 || prior_rate <= 0.0 || prior_mean <= 0.0 {
            return (rate, mean, n);
        }
        let total = n + weight;
        (
            (n * rate + weight * prior_rate) / total,
            (n * mean + weight * prior_mean) / total,
            total,
        )
    }
}

/// The last quoting decision of one side of a market.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuoteDiag {
    pub ts: i64,
    pub side: OrderSide,
    pub leg: Leg,
    pub standard: Option<Decimal>,
    pub chosen: Option<Decimal>,
    /// Short machine-readable outcome: `standard`, `adaptive`, `keep_resting`,
    /// `uncertain_standard`, `negative_ev`, `no_price`.
    pub code: String,
    pub reason: String,
    pub size_multiplier: f64,
    pub toxicity: f64,
    pub toxicity_parts: Vec<(String, f64)>,
    pub utilisation: f64,
    /// Decayed prints behind the fill estimate.
    pub samples: f64,
    pub uncertain: bool,
    pub candidates: Vec<Candidate>,
}

/// What the engine has observed of one market. Bounded; an observation, not a ledger.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MakerMarket {
    pub yes: LegFlow,
    pub no: LegFlow,
    /// YES mid and its time; the NO mid is taken from the NO book.
    #[serde(skip_serializing_if = "is_zero_f")]
    pub mid_yes: f64,
    #[serde(skip_serializing_if = "is_zero_f")]
    pub mid_no: f64,
    #[serde(skip_serializing_if = "is_zero_i")]
    pub mid_ts: i64,
    /// YES mid about five minutes ago, for the recent move.
    #[serde(skip_serializing_if = "is_zero_f")]
    pub ref_mid: f64,
    #[serde(skip_serializing_if = "is_zero_i")]
    pub ref_ts: i64,
    /// Variance rate of the YES mid, ticks² per second, short and long.
    #[serde(skip_serializing_if = "is_zero_f")]
    pub var_fast: f64,
    #[serde(skip_serializing_if = "is_zero_f")]
    pub var_slow: f64,
    /// Averages of the YES spread (ticks) and of the top bid size of each leg (shares).
    #[serde(skip_serializing_if = "is_zero_f")]
    pub spread_avg: f64,
    #[serde(skip_serializing_if = "is_zero_f")]
    pub depth_yes: f64,
    #[serde(skip_serializing_if = "is_zero_f")]
    pub depth_no: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingMarkout>,
    /// Markout of this market's fills at the horizon nearest to one minute.
    pub buy_markout: MarkoutAgg,
    pub sell_markout: MarkoutAgg,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_until: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub predictions: Vec<FillPrediction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy: Option<QuoteDiag>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell: Option<QuoteDiag>,
}

impl MakerMarket {
    pub fn flow(&self, leg: Leg) -> &LegFlow {
        match leg {
            Leg::Yes => &self.yes,
            Leg::No => &self.no,
        }
    }
    fn flow_mut(&mut self, leg: Leg) -> &mut LegFlow {
        match leg {
            Leg::Yes => &mut self.yes,
            Leg::No => &mut self.no,
        }
    }
    fn mid(&self, leg: Leg) -> f64 {
        match leg {
            Leg::Yes => self.mid_yes,
            Leg::No => self.mid_no,
        }
    }
}

/// Predicted against realised fills, by predicted probability.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CalibrationBucket {
    pub n: u32,
    pub predicted: f64,
    pub filled: u32,
}

/// Aggregates of the whole strategy. Counters only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MakerStats {
    /// Markout by horizon (the order of `markout_horizons_secs`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub buy_markout: Vec<MarkoutAgg>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sell_markout: Vec<MarkoutAgg>,
    /// Five buckets of predicted fill probability: 0–20 %, …, 80–100 %.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub calibration: Vec<CalibrationBucket>,
    #[serde(skip_serializing_if = "FlowPrior::is_empty")]
    pub prior: FlowPrior,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_standard: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_adaptive: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_improved: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_passive: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_uncertain: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_refused_ev: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub buy_refused_adverse: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub sell_standard: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub sell_adaptive: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub adverse_pauses: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub adverse_cancels: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub size_reductions: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub entry_completions: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub waiting_moves: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub waiting_returns: u32,
    /// Fills by where the print traded: at the limit after the queue, or through it.
    #[serde(skip_serializing_if = "is_zero_u")]
    pub fills_at_limit: u32,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub fills_through: u32,
    /// Seconds from placement to the first fill of an order, and how many orders.
    #[serde(skip_serializing_if = "is_zero_f")]
    pub first_fill_wait_secs: f64,
    #[serde(skip_serializing_if = "is_zero_u")]
    pub first_fill_orders: u32,
    /// Dollars bought and sold on filled orders: the turnover of the strategy.
    #[serde(skip_serializing_if = "is_zero_f")]
    pub buy_notional: f64,
    #[serde(skip_serializing_if = "is_zero_f")]
    pub sell_notional: f64,
}

/// Where the first purchase of a market was agreed: its leg, share count and price.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EntryPlan {
    pub leg: Leg,
    pub shares: Decimal,
    pub limit: Decimal,
    pub ts: i64,
}

/// Waiting state of an unpaired position (`update_waiting`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Waiting {
    /// Since when the position has had no profitable exit and no bid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_since: Option<i64>,
    /// Since when it waits without a market slot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

// ---- helpers ---------------------------------------------------------------------------

fn book(snap: &MarketSnap, leg: Leg) -> &Book {
    match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    }
}

fn mid_of(b: &Book) -> Option<f64> {
    Some((f(b.best_bid()?.price) + f(b.best_ask()?.price)) / 2.0)
}

fn top_bid_size(b: &Book) -> f64 {
    let mut levels: Vec<_> = b.bids.iter().filter(|l| l.size > zero()).collect();
    levels.sort_by(|a, c| c.price.cmp(&a.price));
    levels.iter().take(3).map(|l| f(l.size)).sum()
}

fn bid_queue(b: &Book, price: Decimal) -> f64 {
    b.bids
        .iter()
        .filter(|l| l.price >= price && l.size > zero())
        .map(|l| f(l.size))
        .sum()
}

fn ask_queue(b: &Book, price: Decimal) -> f64 {
    b.asks
        .iter()
        .filter(|l| l.price <= price && l.size > zero())
        .map(|l| f(l.size))
        .sum()
}

fn sell_net(cfg: &GdsmConfig, price: Decimal) -> Decimal {
    price - fee_on(price, cfg.fee_bps)
}

fn merge_net(cfg: &GdsmConfig, bid: Decimal) -> Decimal {
    one() - cfg.merge_fee_per_share - bid - fee_on(bid, cfg.fee_bps)
}

// ---- fill probability ------------------------------------------------------------------

/// Fill estimate of one resting order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FillEstimate {
    /// Probability of any fill at each reported horizon (central trade rate).
    pub p: Vec<f64>,
    /// Probability of any fill inside the decision horizon, central and lower rate.
    pub p_decision: f64,
    pub p_decision_low: f64,
    /// Expected filled share of the order inside the decision horizon (lower rate).
    pub fraction_low: f64,
    /// Expected seconds until the first fill, capped at the decision horizon (lower rate).
    pub wait_secs: f64,
    pub rate: f64,
    pub mean_size: f64,
    pub samples: f64,
}

/// `(probability of any fill, expected filled share)` of an order of `size` behind
/// `queue`, when `mu` prints of `mean` shares are expected.
///
/// A print trades the queue first and the order after it; the count of prints is Poisson.
/// Volume that leaves the book without a print is not flow, so a cancel ahead of the
/// order never counts as a fill.
pub fn poisson_fill(mu: f64, mean: f64, queue: f64, size: f64) -> (f64, f64) {
    if mu <= 0.0 || mean <= 0.0 || size <= 0.0 {
        return (0.0, 0.0);
    }
    if mu > 200.0 {
        let through = mu * mean - queue;
        return if through > 0.0 {
            (1.0, (through / size).min(1.0))
        } else {
            (0.0, 0.0)
        };
    }
    let top = (mu + 10.0 * mu.sqrt() + 20.0).ceil() as usize;
    let mut pk = (-mu).exp();
    let mut any = 0.0;
    let mut frac = 0.0;
    for k in 0..=top {
        if k > 0 {
            pk *= mu / k as f64;
        }
        let through = k as f64 * mean - queue;
        if through > 0.0 {
            any += pk;
            frac += pk * (through / size).min(1.0);
        }
    }
    (any.min(1.0), frac.min(1.0))
}

/// Fill estimate from one side's flow. `rate`, `mean`, `samples` come from
/// [`LegFlow::rate`]. The lower rate is the central one less one standard error
/// (`rate / sqrt(samples)`).
pub fn estimate_fill(
    rate: f64,
    mean: f64,
    samples: f64,
    queue: f64,
    size: f64,
    horizons: &[i64],
    decision_secs: i64,
) -> FillEstimate {
    let low = if samples > 0.0 {
        rate * (1.0 - 1.0 / samples.sqrt()).max(0.0)
    } else {
        0.0
    };
    let mean = if mean > 0.0 { mean } else { size.max(1.0) };
    let p = horizons
        .iter()
        .map(|h| r6(poisson_fill(rate * *h as f64, mean, queue, size).0))
        .collect();
    let h = decision_secs as f64;
    let (p_decision, _) = poisson_fill(rate * h, mean, queue, size);
    let (p_low, fraction_low) = poisson_fill(low * h, mean, queue, size);
    let prints_needed = (queue / mean).floor() + 1.0;
    let wait_secs = if low > 0.0 {
        (prints_needed / low).min(h)
    } else {
        h
    };
    FillEstimate {
        p,
        p_decision: r6(p_decision),
        p_decision_low: r6(p_low),
        fraction_low: r6(fraction_low),
        wait_secs,
        rate,
        mean_size: mean,
        samples,
    }
}

// ---- observation -----------------------------------------------------------------------

fn half_life(cfg: &MakerQuotingConfig) -> f64 {
    cfg.flow_half_life_secs.max(60) as f64
}

fn observe_prints(m: &mut MakerMarket, snap: &MarketSnap, now: i64, half: f64) {
    for leg in [Leg::Yes, Leg::No] {
        let flow = m.flow_mut(leg);
        let mut prints: Vec<_> = snap
            .trades
            .iter()
            .filter(|p| p.leg == leg && p.size > zero() && p.ts > 0 && p.ts <= now)
            .collect();
        if flow.since == 0 {
            flow.since = prints.iter().map(|p| p.ts).min().unwrap_or(now).min(now);
        }
        flow.decay_to(now, half);
        if prints.is_empty() {
            continue;
        }
        prints.sort_by_key(|p| p.ts);
        let mut at_mark = 0u32;
        let mut newest = flow.mark_ts;
        let mut newest_n = flow.mark_n;
        for p in prints {
            if p.ts < flow.mark_ts {
                continue;
            }
            if p.ts == flow.mark_ts {
                at_mark += 1;
                if at_mark <= flow.mark_n {
                    continue;
                }
            }
            if p.ts > newest {
                newest = p.ts;
                newest_n = 0;
            }
            newest_n += 1;
            let age = (now - p.ts).max(0) as f64;
            let slow = 0.5f64.powf(age / half);
            let fast = 0.5f64.powf(age / (half / 12.0));
            let size = f(p.size);
            match p.aggressor {
                Aggressor::Sell => {
                    flow.sell_n = r6(flow.sell_n + slow);
                    flow.sell_vol = r6(flow.sell_vol + size * slow);
                    flow.sell_fast = r6(flow.sell_fast + size * fast);
                    flow.run = if flow.run >= 0 { flow.run + 1 } else { 1 };
                }
                Aggressor::Buy => {
                    flow.buy_n = r6(flow.buy_n + slow);
                    flow.buy_vol = r6(flow.buy_vol + size * slow);
                    flow.buy_fast = r6(flow.buy_fast + size * fast);
                    flow.run = if flow.run <= 0 { flow.run - 1 } else { -1 };
                }
                Aggressor::Unknown => {}
            }
        }
        flow.mark_ts = newest;
        flow.mark_n = newest_n;
    }
}

fn observe_book(m: &mut MakerMarket, snap: &MarketSnap, now: i64) {
    let (Some(mid_yes), Some(mid_no)) = (mid_of(&snap.yes), mid_of(&snap.no)) else {
        return;
    };
    let tick = valid_tick(snap.yes.tick_size).map(f).unwrap_or(0.01);
    if m.mid_ts > 0 {
        let dt = (now - m.mid_ts).max(1) as f64;
        let move_ticks = (mid_yes - m.mid_yes) / tick;
        let x = move_ticks * move_ticks / dt;
        let a_fast = 1.0 - (-dt / FAST_VAR_SECS).exp();
        let a_slow = 1.0 - (-dt / SLOW_VAR_SECS).exp();
        m.var_fast = r6(m.var_fast + a_fast * (x - m.var_fast));
        m.var_slow = r6(m.var_slow + a_slow * (x - m.var_slow));
        let a_book = 1.0 - (-dt / BOOK_AVG_SECS).exp();
        if let Some(spread) = snap.yes.spread() {
            let ticks = f(spread) / tick;
            m.spread_avg = r6(m.spread_avg + a_book * (ticks - m.spread_avg));
        }
        m.depth_yes = r6(m.depth_yes + a_book * (top_bid_size(&snap.yes) - m.depth_yes));
        m.depth_no = r6(m.depth_no + a_book * (top_bid_size(&snap.no) - m.depth_no));
    } else {
        m.spread_avg = r6(snap.yes.spread().map(|s| f(s) / tick).unwrap_or(0.0));
        m.depth_yes = r6(top_bid_size(&snap.yes));
        m.depth_no = r6(top_bid_size(&snap.no));
        m.ref_mid = r6(mid_yes);
        m.ref_ts = now;
    }
    if m.mid_ts > 0 && now - m.ref_ts >= MOVE_WINDOW_SECS {
        // The reference is the mid of the previous observation once the window has
        // passed: the recent move is measured over the last minute, or over the last
        // step when steps are further apart.
        m.ref_mid = m.mid_yes;
        m.ref_ts = m.mid_ts;
    }
    m.mid_yes = r6(mid_yes);
    m.mid_no = r6(mid_no);
    m.mid_ts = now;
}

fn markout_index(horizons: &[i64]) -> usize {
    horizons
        .iter()
        .enumerate()
        .min_by_key(|(_, h)| (**h - 60).abs())
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn observe_markouts(
    m: &mut MakerMarket,
    stats: &mut MakerStats,
    horizons: &[i64],
    now: i64,
    fresh: bool,
) {
    if stats.buy_markout.len() != horizons.len() {
        stats.buy_markout = vec![MarkoutAgg::default(); horizons.len()];
        stats.sell_markout = vec![MarkoutAgg::default(); horizons.len()];
    }
    let market_index = markout_index(horizons);
    let mids = (m.mid_yes, m.mid_no);
    let mut buy_market = m.buy_markout.clone();
    let mut sell_market = m.sell_markout.clone();
    for p in m.pending.iter_mut() {
        while (p.next as usize) < horizons.len() {
            let h = horizons[p.next as usize];
            let due = p.ts + h;
            if now < due {
                break;
            }
            let index = p.next as usize;
            p.next += 1;
            // A sample is taken only from a fresh book close to its horizon.
            let tolerance = (h / 2).max(2);
            let agg = if p.buy {
                &mut stats.buy_markout[index]
            } else {
                &mut stats.sell_markout[index]
            };
            if !fresh || now - due > tolerance {
                agg.missed += 1;
                continue;
            }
            let mid = if p.leg == Leg::Yes { mids.0 } else { mids.1 };
            let sign = if p.buy { 1.0 } else { -1.0 };
            let against_price = sign * (mid - p.price);
            let against_mid = sign * (mid - p.mid0);
            agg.n += 1;
            agg.sum = r6(agg.sum + against_price);
            agg.sum_mid = r6(agg.sum_mid + against_mid);
            if against_mid < 0.0 {
                agg.adverse += 1;
            }
            if index == market_index {
                let own = if p.buy {
                    &mut buy_market
                } else {
                    &mut sell_market
                };
                own.n += 1;
                own.sum = r6(own.sum + against_price);
                own.sum_mid = r6(own.sum_mid + against_mid);
                if against_mid < 0.0 {
                    own.adverse += 1;
                }
            }
        }
    }
    m.buy_markout = buy_market;
    m.sell_markout = sell_market;
    m.pending.retain(|p| (p.next as usize) < horizons.len());
}

fn observe_predictions(state: &mut EngineState, condition_id: &str, now: i64) {
    let Some(m) = state.maker_markets.get_mut(condition_id) else {
        return;
    };
    if m.predictions.iter().all(|p| p.due > now) {
        return;
    }
    let due: Vec<FillPrediction> = m
        .predictions
        .iter()
        .filter(|p| p.due <= now)
        .cloned()
        .collect();
    m.predictions.retain(|p| p.due > now);
    if state.maker_stats.calibration.len() != 5 {
        state.maker_stats.calibration = vec![CalibrationBucket::default(); 5];
    }
    for p in due {
        // An order that has left the hot state cannot be scored any more.
        let Some(order) = state.orders.iter().find(|o| o.id == p.order_id) else {
            continue;
        };
        let bucket = ((p.p * 5.0).floor() as usize).min(4);
        let b = &mut state.maker_stats.calibration[bucket];
        b.n += 1;
        b.predicted = r6(b.predicted + p.p);
        if order.filled_shares > zero() {
            b.filled += 1;
        }
    }
}

/// Above this many observed markets, the ones without a recent book are dropped.
const MAX_OBSERVED_MARKETS: usize = 256;
const OBSERVATION_KEEP_SECS: i64 = 86_400;

/// Take in the prints and the book of every market of this step. Prints are counted
/// whatever the state of the book; the book statistics and the markouts only from a
/// usable, fresh book.
pub fn observe(state: &mut EngineState, cfg: &GdsmConfig, now: i64, snaps: &[MarketSnap]) {
    let mq = settings(cfg);
    let half = half_life(mq);
    for snap in snaps {
        if snap.closed || snap.resolved {
            state.maker_markets.remove(&snap.condition_id);
            continue;
        }
        let fresh = super::engine::book_active(snap, cfg, now);
        let mut m = state
            .maker_markets
            .remove(&snap.condition_id)
            .unwrap_or_default();
        observe_prints(&mut m, snap, now, half);
        if fresh {
            observe_book(&mut m, snap, now);
        }
        if !m.pending.is_empty() {
            observe_markouts(
                &mut m,
                &mut state.maker_stats,
                &mq.markout_horizons_secs,
                now,
                fresh,
            );
        }
        if m.pause_until.is_some_and(|until| until <= now) {
            m.pause_until = None;
        }
        state.maker_markets.insert(snap.condition_id.clone(), m);
        observe_predictions(state, &snap.condition_id, now);
    }
    refresh_prior(state, mq, now);
    // Bounded: a market that has left the universe sends no more books. Its observations
    // go a day after the last one, unless a position is still held there.
    if state.maker_markets.len() > MAX_OBSERVED_MARKETS {
        let EngineState {
            maker_markets,
            markets,
            ..
        } = state;
        maker_markets
            .retain(|cid, m| now - m.mid_ts < OBSERVATION_KEEP_SECS || markets.contains_key(cid));
    }
}

/// Seconds between two computations of the strategy-wide flow average.
const PRIOR_REFRESH_SECS: i64 = 60;
/// A market seen longer ago than this does not count in the average.
const PRIOR_MARKET_AGE_SECS: i64 = 3600;
/// Seconds a leg is watched before its own flow replaces the strategy-wide average.
const PRIOR_MIN_OBSERVED_SECS: i64 = 600;

/// The strategy-wide average trade flow of a leg, over the markets observed in the last
/// hour. Quiet legs count with their zero rate: the average is what an unknown market is
/// expected to trade, not what the busy ones do.
fn refresh_prior(state: &mut EngineState, mq: &MakerQuotingConfig, now: i64) {
    if now - state.maker_stats.prior.ts < PRIOR_REFRESH_SECS && state.maker_stats.prior.ts != 0 {
        return;
    }
    let half = half_life(mq);
    let (mut legs, mut sell_rate, mut buy_rate) = (0u32, 0.0, 0.0);
    let (mut sell_vol, mut sell_n, mut buy_vol, mut buy_n) = (0.0, 0.0, 0.0, 0.0);
    for m in state.maker_markets.values() {
        if now - m.mid_ts > PRIOR_MARKET_AGE_SECS {
            continue;
        }
        for flow in [&m.yes, &m.no] {
            // A leg observed for less than ten minutes says little about its rate.
            if !flow.known() {
                continue;
            }
            legs += 1;
            let (rate, mean, n) = flow.rate(Aggressor::Sell, half);
            sell_rate += rate;
            sell_vol += mean * n;
            sell_n += n;
            let (rate, mean, n) = flow.rate(Aggressor::Buy, half);
            buy_rate += rate;
            buy_vol += mean * n;
            buy_n += n;
        }
    }
    let mean = |vol: f64, n: f64| if n > 0.0 { r6(vol / n) } else { 0.0 };
    state.maker_stats.prior = FlowPrior {
        sell_rate: if legs > 0 {
            sell_rate / legs as f64
        } else {
            0.0
        },
        sell_mean: mean(sell_vol, sell_n),
        buy_rate: if legs > 0 {
            buy_rate / legs as f64
        } else {
            0.0
        },
        buy_mean: mean(buy_vol, buy_n),
        legs,
        ts: now,
    };
}

/// A fill was booked: start its markouts and count how it traded.
pub fn note_fill(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    rec: &super::engine::FillRecord,
    side: OrderSide,
) {
    let mq = settings(cfg);
    let through = rec.print_price.is_some_and(|print| match side {
        OrderSide::Buy => print < rec.price,
        OrderSide::Sell => print > rec.price,
    });
    if through {
        state.maker_stats.fills_through += 1;
    } else {
        state.maker_stats.fills_at_limit += 1;
    }
    let notional = f(rec.price * rec.shares);
    match side {
        OrderSide::Buy => {
            state.maker_stats.buy_notional = r6(state.maker_stats.buy_notional + notional)
        }
        OrderSide::Sell => {
            state.maker_stats.sell_notional = r6(state.maker_stats.sell_notional + notional)
        }
    }
    if let Some(order) = state.orders.iter().find(|o| o.id == rec.order_id) {
        if order.filled_shares <= rec.shares + dec("0.0000001") {
            state.maker_stats.first_fill_wait_secs =
                r6(state.maker_stats.first_fill_wait_secs
                    + (rec.ts - order.placed_ts).max(0) as f64);
            state.maker_stats.first_fill_orders += 1;
        }
    }
    let Some(m) = state.maker_markets.get_mut(&rec.condition_id) else {
        return;
    };
    let mid0 = m.mid(rec.leg);
    if mid0 <= 0.0 || mq.markout_horizons_secs.is_empty() {
        return;
    }
    if m.pending.len() >= MAX_PENDING_MARKOUTS {
        m.pending.remove(0);
    }
    m.pending.push(PendingMarkout {
        ts: rec.ts,
        buy: side == OrderSide::Buy,
        leg: rec.leg,
        price: r6(f(rec.price)),
        mid0,
        next: 0,
    });
}

// ---- adverse selection -----------------------------------------------------------------

/// Adverse-selection score of a new bid on `leg`, with its parts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Toxicity {
    pub score: f64,
    pub parts: Vec<(String, f64)>,
}

fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

/// Score in `[0, 1]`: how likely a bid on `leg` filled now is filled by a move against
/// it. A weighted sum of seven parts, each in `[0, 1]`; the weights add up to 1.
pub fn toxicity(m: &MakerMarket, snap: &MarketSnap, leg: Leg) -> Toxicity {
    let own = book(snap, leg);
    let tick = valid_tick(snap.yes.tick_size).map(f).unwrap_or(0.01);
    let flow = m.flow(leg);
    // A bid on YES is hurt by a falling YES mid; a bid on NO by a rising one.
    let moved = (m.mid_yes - m.ref_mid) / tick;
    let against = if leg == Leg::Yes { -moved } else { moved };
    let price_move = if m.ref_ts > 0 {
        clamp01(against / 3.0)
    } else {
        0.0
    };
    let fast_total = flow.sell_fast + flow.buy_fast;
    let imbalance = if fast_total > 0.0 && flow.sell_n + flow.buy_n >= 3.0 {
        clamp01((flow.sell_fast - flow.buy_fast) / fast_total)
    } else {
        0.0
    };
    let run = clamp01(flow.run.max(0) as f64 / 5.0);
    let spread_now = own.spread().map(|s| f(s) / tick).unwrap_or(0.0);
    let spread = if m.spread_avg > 0.0 {
        clamp01((spread_now - m.spread_avg) / m.spread_avg.max(1.0))
    } else {
        0.0
    };
    let depth_avg = if leg == Leg::Yes {
        m.depth_yes
    } else {
        m.depth_no
    };
    let depth = if depth_avg > 0.0 {
        clamp01(1.0 - top_bid_size(own) / depth_avg)
    } else {
        0.0
    };
    let volatility = if m.var_slow > 0.0 {
        clamp01(((m.var_fast / m.var_slow).sqrt() - 1.0) / 2.0)
    } else {
        0.0
    };
    let markout = match m.buy_markout.mean_mid() {
        Some(mean) if m.buy_markout.n >= 3 => clamp01(-mean / (2.0 * tick)),
        _ => 0.0,
    };
    let parts = vec![
        ("price_move".to_string(), r6(price_move)),
        ("flow_imbalance".to_string(), r6(imbalance)),
        ("one_sided_run".to_string(), r6(run)),
        ("spread_widening".to_string(), r6(spread)),
        ("depth_loss".to_string(), r6(depth)),
        ("volatility_rise".to_string(), r6(volatility)),
        ("own_markout".to_string(), r6(markout)),
    ];
    let score = 0.25 * price_move
        + 0.20 * imbalance
        + 0.10 * run
        + 0.10 * spread
        + 0.10 * depth
        + 0.10 * volatility
        + 0.15 * markout;
    Toxicity {
        score: r6(clamp01(score)),
        parts,
    }
}

fn market_toxicity(state: &EngineState, snap: &MarketSnap, leg: Leg) -> Toxicity {
    state
        .maker_markets
        .get(&snap.condition_id)
        .map(|m| toxicity(m, snap, leg))
        .unwrap_or_default()
}

/// Why no new first leg may be opened on this market now, if adverse selection says so.
pub fn entry_block(
    state: &EngineState,
    cfg: &GdsmConfig,
    now: i64,
    condition_id: &str,
) -> Option<String> {
    let mq = settings(cfg);
    if !mq.adverse_selection {
        return None;
    }
    let until = state
        .maker_markets
        .get(condition_id)?
        .pause_until
        .filter(|until| *until > now)?;
    Some(format!(
        "adverse selection: new entries on this market are paused for {} more seconds \
         (score reached {})",
        until - now,
        super::audit::dec_str(mq.toxicity_pause_at)
    ))
}

/// Pause new entries and withdraw an unfilled first-leg bid when the score says the
/// market is trading against resting bids. Inventory is never sold here.
pub fn guard(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
) {
    let mq = settings(cfg);
    if !mq.adverse_selection {
        return;
    }
    let cid = snap.condition_id.as_str();
    let score = [Leg::Yes, Leg::No]
        .into_iter()
        .map(|leg| (leg, market_toxicity(state, snap, leg).score))
        .collect::<Vec<_>>();
    let worst = score.iter().map(|(_, s)| *s).fold(0.0, f64::max);
    if worst >= f(mq.toxicity_pause_at) {
        if let Some(m) = state.maker_markets.get_mut(cid) {
            let fresh = m.pause_until.is_none();
            m.pause_until = Some(now + mq.toxicity_pause_secs);
            if fresh {
                state.maker_stats.adverse_pauses += 1;
                report.notes.push(format!(
                    "{cid} adverse selection score {worst:.2}: new entries paused for {} s",
                    mq.toxicity_pause_secs
                ));
            }
        }
    }
    for (leg, s) in score {
        if s < f(mq.toxicity_cancel_at) {
            continue;
        }
        for index in 0..state.orders.len() {
            let o = &state.orders[index];
            if o.condition_id != cid
                || o.leg != leg
                || o.side != OrderSide::Buy
                || !matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
                || !super::engine::is_first_leg(state, snap, leg)
            {
                continue;
            }
            let reason = format!(
                "{CANCEL_ADVERSE_SELECTION}: score {s:.2} is at or above {}",
                super::audit::dec_str(mq.toxicity_cancel_at)
            );
            super::engine::schedule_order_cancel(
                state,
                cfg,
                now,
                index,
                report,
                regime,
                CANCEL_ADVERSE_SELECTION,
                &reason,
            );
            state.maker_stats.adverse_cancels += 1;
        }
    }
}

// ---- inventory skew --------------------------------------------------------------------

/// How full the unpaired limits are, `[0, 1]`: the largest of the strategy total, the
/// market's event group and (for a held position) the market itself.
pub fn utilisation(state: &EngineState, cfg: &GdsmConfig, snap: &MarketSnap) -> f64 {
    let mut total = zero();
    let mut group = zero();
    let mut market = zero();
    for inv in state.markets.values() {
        let cost = inv.unpaired_cost();
        total += cost;
        if inv.event_group == snap.event_group {
            group += cost;
        }
        if inv.condition_id == snap.condition_id {
            market += cost;
        }
    }
    let share = |used: Decimal, limit: Decimal| {
        if limit > zero() {
            f(used / limit)
        } else {
            0.0
        }
    };
    clamp01(
        share(total, cfg.max_unpaired_total_usd)
            .max(share(group, cfg.max_event_group_unpaired_usd))
            .max(share(market, cfg.max_unpaired_per_market_usd)),
    )
}

/// Multiplier of a new first leg's share count, `(0, 1]`.
pub fn size_multiplier(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
) -> Decimal {
    let mq = settings(cfg);
    let mut mult = 1.0;
    if mq.inventory_skew {
        mult *= 1.0 - f(mq.skew_size_reduction) * utilisation(state, cfg, snap);
    }
    if mq.adverse_selection {
        let score = market_toxicity(state, snap, leg).score;
        let from = f(mq.toxicity_reduce_at);
        if score >= from && from < 1.0 {
            mult *= 1.0 - f(mq.max_size_reduction) * clamp01((score - from) / (1.0 - from));
        }
    }
    d4(mult).round_dp(4).max(dec("0.05")).min(one())
}

// ---- expected value --------------------------------------------------------------------

/// Dollars per share a fill is expected to lose to the move that caused it.
fn adverse_cost(m: &MakerMarket, tox: f64, spread: f64) -> f64 {
    match m.buy_markout.mean_mid() {
        Some(mean) if m.buy_markout.n >= 5 => (-mean).max(0.0),
        _ => tox * spread / 2.0,
    }
}

/// Standard deviation of the price over `secs`, dollars.
fn price_sigma(m: &MakerMarket, tick: f64, secs: f64) -> f64 {
    (m.var_slow.max(0.0) * secs).sqrt() * tick
}

struct BuyInputs<'a> {
    cfg: &'a GdsmConfig,
    mq: &'a MakerQuotingConfig,
    snap: &'a MarketSnap,
    m: &'a MakerMarket,
    prior: &'a FlowPrior,
    leg: Leg,
    shares: f64,
    tox: f64,
}

/// The highest second-leg bid that still closes a profitable pair with a first leg bought
/// at `price`, on the tick and not above the opposite best bid. MERGE economics only: it
/// says what the merge route is worth, never whether the first leg may be bought.
fn merge_bid(cfg: &GdsmConfig, snap: &MarketSnap, leg: Leg, price: Decimal) -> Option<Decimal> {
    let other = book(snap, leg.other());
    let cap = max_second_leg_price(cfg, price)?;
    let tick = valid_tick(other.tick_size)?;
    let bid = other.best_bid()?.price;
    let second = floor_to_tick(cap, tick).min(bid);
    (second > zero()).then_some(second)
}

/// Whether the second leg at the opposite best bid closes a profitable pair with a first
/// leg at `price` (the entry rule of the former merge-first strategy; research switch).
fn merge_path_at_touch(cfg: &GdsmConfig, snap: &MarketSnap, leg: Leg, price: Decimal) -> bool {
    let other = book(snap, leg.other());
    match (max_second_leg_price(cfg, price), other.best_bid()) {
        (Some(cap), Some(bid)) => bid.price <= cap,
        _ => false,
    }
}

/// The scenarios of one share of `leg` bought at `price`, over `horizon` seconds:
/// BUY → SELL (a maker ask at or above the profit floor), BUY → second leg → MERGE, and
/// neither (the share is held). Each exit has its own fill probability from the flow
/// that would fill it; a route that is not available has probability zero and blocks
/// nothing.
fn entry_scenarios(inp: &BuyInputs<'_>, price: Decimal, horizon: i64) -> EntryScenarios {
    let (cfg, mq, snap, m, leg) = (inp.cfg, inp.mq, inp.snap, inp.m, inp.leg);
    let half = half_life(mq);
    let weight = f(mq.flow_prior_prints);
    let own = book(snap, leg);
    let other = book(snap, leg.other());
    let tick = valid_tick(own.tick_size).map(f).unwrap_or(0.01);
    let mut sc = EntryScenarios::default();
    let mut sell_secs = horizon as f64;
    let mut merge_secs = horizon as f64;

    // BUY → SELL.
    let h = super::hybrid_exit::settings(cfg);
    let keep = one() - Decimal::from(cfg.fee_bps) / Decimal::from(10_000);
    let margin = h.min_profit_per_share.max(price * h.min_profit_roi);
    if let (Some(tick_d), Some(ask)) = (valid_tick(own.tick_size), own.best_ask().map(|l| l.price))
    {
        if keep > zero() {
            let floor = (((price + margin) / keep) / tick_d).ceil() * tick_d;
            let exit = ask.max(floor);
            if exit < one() {
                let (rate, mean, n) = inp.prior.blend(m.flow(leg), Aggressor::Buy, half, weight);
                let est = estimate_fill(
                    rate,
                    mean,
                    n,
                    ask_queue(own, exit),
                    inp.shares,
                    &[],
                    horizon,
                );
                sc.p_sell = est.p_decision_low;
                sc.sell_price = f(exit);
                sc.sell_net = f(sell_net(cfg, exit));
                sell_secs = est.wait_secs;
            }
        }
    }
    // BUY → second leg → MERGE. Needs cash for the second leg.
    if let Some(second) = merge_bid(cfg, snap, leg, price) {
        let (rate, mean, n) = inp
            .prior
            .blend(m.flow(leg.other()), Aggressor::Sell, half, weight);
        let est = estimate_fill(
            rate,
            mean,
            n,
            bid_queue(other, second),
            inp.shares,
            &[],
            horizon,
        );
        sc.p_merge = est.p_decision_low;
        sc.merge_bid = f(second);
        sc.merge_capital = f(second + fee_on(second, cfg.fee_bps));
        merge_secs = est.wait_secs;
        // The second leg ties up its own cash until the merge.
        let merge_carry = f(mq.opportunity_cost_bps_per_day) / 10_000.0
            * sc.merge_capital
            * (merge_secs / 86_400.0);
        sc.merge_net = f(merge_net(cfg, second)) - merge_carry;
    }
    let weight_sum = sc.p_sell + sc.p_merge;
    sc.p_exit = 1.0 - (1.0 - sc.p_sell) * (1.0 - sc.p_merge);
    let exit_secs = if weight_sum > 0.0 {
        (sc.p_sell * sell_secs + sc.p_merge * merge_secs) / weight_sum
    } else {
        horizon as f64
    };

    // Neither exit: the share is held. When the market ends inside the cycle the share is
    // carried to resolution and pays 1 or 0, so the price risk is that of the outcome.
    let spread = own.spread().map(f).unwrap_or(tick);
    sc.adverse_cost = adverse_cost(m, inp.tox, spread);
    let mid = m.mid(leg);
    let now = m.mid_ts;
    let ends_inside = snap.end_ts > now && snap.end_ts - now <= mq.cycle_horizon_secs;
    sc.price_risk = if ends_inside {
        (mid * (1.0 - mid)).max(0.0).sqrt()
    } else {
        price_sigma(m, tick, horizon as f64)
    };
    sc.hold_value = mid - sc.adverse_cost - f(mq.risk_aversion) * sc.price_risk;
    sc.cycle_days =
        ((sc.p_exit * exit_secs + (1.0 - sc.p_exit) * horizon as f64) / 86_400.0).max(1.0 / 1440.0);
    sc
}

fn buy_candidate(
    inp: &BuyInputs<'_>,
    label: &str,
    price: Decimal,
    queue_override: Option<f64>,
) -> Candidate {
    let mq = inp.mq;
    let own = book(inp.snap, inp.leg);
    let (rate, mean, n) = inp.prior.blend(
        inp.m.flow(inp.leg),
        Aggressor::Sell,
        half_life(mq),
        f(mq.flow_prior_prints),
    );
    let queue = queue_override.unwrap_or_else(|| bid_queue(own, price));
    let est = estimate_fill(
        rate,
        mean,
        n,
        queue,
        inp.shares,
        &mq.fill_horizons_secs,
        mq.decision_horizon_secs,
    );
    let now = inp.m.mid_ts;
    let to_end = if inp.snap.end_ts > now {
        inp.snap.end_ts - now
    } else {
        mq.cycle_horizon_secs
    };
    let horizon = mq.cycle_horizon_secs.min(to_end).max(60);
    let mut sc = entry_scenarios(inp, price, horizon);
    let p = f(price);
    sc.cycle_days += est.wait_secs / 86_400.0;
    sc.carry = f(mq.opportunity_cost_bps_per_day) / 10_000.0 * p * sc.cycle_days;
    // The exit that happens first is taken; with both possible the expected proceeds are
    // weighted by their probabilities.
    let weight = sc.p_sell + sc.p_merge;
    let exit_net = if weight > 0.0 {
        (sc.p_sell * sc.sell_net + sc.p_merge * sc.merge_net) / weight
    } else {
        0.0
    };
    let ev_share = sc.p_exit * (exit_net - sc.adverse_cost - p)
        + (1.0 - sc.p_exit) * (sc.hold_value - p)
        - sc.carry;
    let efficiency = if p > 0.0 {
        est.fraction_low * ev_share / p / sc.cycle_days * 100.0
    } else {
        0.0
    };
    for value in [
        &mut sc.p_sell,
        &mut sc.sell_net,
        &mut sc.p_merge,
        &mut sc.merge_net,
        &mut sc.merge_capital,
        &mut sc.p_exit,
        &mut sc.hold_value,
        &mut sc.price_risk,
        &mut sc.adverse_cost,
        &mut sc.cycle_days,
        &mut sc.carry,
    ] {
        *value = r6(*value);
    }
    Candidate {
        label: label.to_string(),
        price,
        queue: r6(queue),
        p_fill: est.p,
        p_fill_low: est.p_decision_low,
        fill_fraction: est.fraction_low,
        ev_per_share: r6(ev_share),
        efficiency_pct_day: r6(efficiency),
        eligible: true,
        block: None,
        scenarios: Some(sc),
    }
}

fn resting_buy<'a>(
    state: &'a EngineState,
    condition_id: &str,
    leg: Leg,
) -> Option<&'a super::engine::RestingOrder> {
    state.orders.iter().find(|o| {
        o.condition_id == condition_id
            && o.leg == leg
            && o.side == OrderSide::Buy
            && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
    })
}

fn better(candidate: f64, reference: f64, pct: Decimal) -> bool {
    candidate - reference > f(pct) / 100.0 * reference.abs() + 1e-9
}

fn empty_diag(
    side: OrderSide,
    leg: Leg,
    standard: Option<Decimal>,
    code: &str,
    why: &str,
) -> QuoteDiag {
    QuoteDiag {
        ts: 0,
        side,
        leg,
        standard,
        chosen: standard,
        code: code.to_string(),
        reason: why.to_string(),
        size_multiplier: 1.0,
        toxicity: 0.0,
        toxicity_parts: vec![],
        utilisation: 0.0,
        samples: 0.0,
        uncertain: true,
        candidates: vec![],
    }
}

/// Shares a first purchase is valued for before the order is sized exactly: one order
/// (`max_clip_usd`) at `price`.
fn entry_reference_shares(_state: &EngineState, cfg: &GdsmConfig, price: Decimal) -> f64 {
    if price <= zero() {
        return 1.0;
    }
    f((cfg.max_clip_usd / price).floor()).max(1.0)
}

/// Decide the price of a first purchase on `leg`, or that none should rest.
///
/// The reference price joins the best bid (stepped back by inventory skew and adverse
/// selection). Every allowed price is valued over its scenarios ([`entry_scenarios`]):
/// sold by a maker ask, completed by the second leg and merged, or held. No scenario is
/// required: a bid whose merge route is closed is still bought when the sale or the value
/// of the share held pays for it, and a bid with no positive expected value is refused
/// whatever routes exist.
///
/// * Without `adaptive_price`, or with too few prints of the market's own, the reference
///   price is the only one considered.
/// * Another price replaces it only when its efficiency is better by `min_advantage_pct`;
///   a resting bid at or below the reference is replaced only by one better by
///   `min_reprice_advantage_pct`, and not while it is younger than `reprice_min_age_secs`.
/// * A bid is never raised above the best bid without the market's own prints, under an
///   elevated adverse-selection score, or when the strategy's own bid already leads.
/// * With `refuse_negative_ev`, a price whose expected value is not positive, or that the
///   observed flow cannot fill, is not quoted and a resting bid is withdrawn.
///
/// `observed` is the market's flow; `None` uses what the engine has stored. `full` values
/// every price for the interface even when the choice does not need it.
pub fn decide_buy(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    shade: i64,
    observed: Option<&MakerMarket>,
    full: bool,
) -> QuoteDiag {
    let mq = settings(cfg);
    let own = book(snap, leg);
    let (Some(tick), Some(bid), Some(ask)) = (
        valid_tick(own.tick_size),
        own.best_bid().map(|l| l.price),
        own.best_ask().map(|l| l.price),
    ) else {
        let mut diag = empty_diag(
            OrderSide::Buy,
            leg,
            None,
            "no_price",
            "the book has no two-sided touch",
        );
        diag.chosen = None;
        return diag;
    };
    let unobserved = MakerMarket::default();
    let m = observed
        .or_else(|| state.maker_markets.get(&snap.condition_id))
        .unwrap_or(&unobserved);
    let now = m.mid_ts;
    let tox = if mq.adverse_selection {
        toxicity(m, snap, leg)
    } else {
        Toxicity::default()
    };
    let util = if mq.inventory_skew {
        utilisation(state, cfg, snap)
    } else {
        0.0
    };
    let elevated = mq.adverse_selection && tox.score >= f(mq.toxicity_reduce_at);
    let back =
        (util * mq.skew_max_ticks as f64).round() as i64 + i64::from(elevated) + shade.max(0);
    let standard = bid;
    let reference_price = standard - Decimal::from(back) * tick;
    let incumbent = resting_buy(state, &snap.condition_id, leg);
    let inp = BuyInputs {
        cfg,
        mq,
        snap,
        m,
        prior: &state.maker_stats.prior,
        leg,
        shares: entry_reference_shares(state, cfg, standard),
        tox: tox.score,
    };
    let samples = m.flow(leg).rate(Aggressor::Sell, half_life(mq)).2;
    let uncertain = samples < f(mq.min_flow_samples);
    let adaptive = mq.adaptive_price && !uncertain;

    let mut prices: Vec<(String, Decimal)> = vec![("best_bid".into(), bid)];
    if mq.adaptive_price {
        for k in 1..=mq.max_improve_ticks {
            prices.push((format!("best_bid+{k}"), bid + Decimal::from(k) * tick));
        }
    }
    let down = if mq.adaptive_price {
        mq.max_passive_ticks as i64
    } else {
        0
    }
    .max(back);
    for k in 1..=down {
        prices.push((format!("best_bid-{k}"), bid - Decimal::from(k) * tick));
    }
    // The paper book is the public one and does not contain the strategy's own order: a
    // resting bid above the public best bid already leads the touch and is never raised
    // again.
    let own_leads = incumbent.is_some_and(|o| o.limit > bid);
    // Only the prices the choice can take are valued, unless the interface asks for all.
    let valued = |price: Decimal| {
        full || adaptive || price == reference_price || incumbent.is_some_and(|o| o.limit == price)
    };
    let estimate = |label: &str, price: Decimal, queue: Option<f64>| {
        if valued(price) {
            buy_candidate(&inp, label, price, queue)
        } else {
            Candidate {
                label: label.to_string(),
                price,
                eligible: true,
                ..Candidate::default()
            }
        }
    };
    let new_order_block = |price: Decimal| -> Option<String> {
        if price <= zero() || price >= ask {
            Some("not a post-only price".into())
        } else if price > reference_price && back > 0 {
            Some(format!(
                "inventory skew, adverse selection and the market regime ask for {back} \
                 tick(s) below the best bid"
            ))
        } else if price > bid && elevated {
            Some("no improvement under an elevated adverse-selection score".into())
        } else if price > bid && uncertain {
            Some("no improvement without prints of this market".into())
        } else if price > bid && own_leads && incumbent.is_some_and(|o| price > o.limit) {
            Some("the resting bid already leads the touch: it is not raised again".into())
        } else if mq.require_merge_path && !merge_path_at_touch(cfg, snap, leg, price) {
            Some("research rule: no profitable pair at the opposite best bid".into())
        } else {
            None
        }
    };
    let mut candidates: Vec<Candidate> = vec![];
    for (label, price) in prices {
        if candidates.iter().any(|c| c.price == price) {
            continue;
        }
        let mut c = estimate(&label, price, None);
        if let Some(block) = new_order_block(price) {
            c.eligible = false;
            c.block = Some(block);
        }
        candidates.push(c);
    }
    // The resting bid, with the queue it has left. At or below the reference price it is
    // only held to being post-only; above it (the market fell away, or the skew grew) it
    // is judged like a new order.
    if let Some(o) = incumbent {
        let queue = o.queue_ahead.map(f);
        let fresh = estimate("resting", o.limit, queue);
        let block = if o.limit <= reference_price {
            (o.limit <= zero() || o.limit >= ask).then(|| "not a post-only price".to_string())
        } else {
            new_order_block(o.limit)
        };
        match candidates.iter_mut().find(|c| c.price == o.limit) {
            Some(c) => {
                *c = fresh;
                c.eligible = block.is_none();
                c.block = block;
            }
            None => {
                let mut c = fresh;
                c.eligible = block.is_none();
                c.block =
                    block.map(|_| "the resting bid is outside the allowed prices".to_string());
                candidates.push(c);
            }
        }
    }

    let find = |price: Decimal| candidates.iter().find(|c| c.price == price && c.eligible);
    let reference = find(reference_price).or_else(|| {
        candidates
            .iter()
            .filter(|c| c.eligible && c.price <= reference_price)
            .max_by(|a, b| a.price.cmp(&b.price))
    });
    let resting = incumbent.and_then(|o| find(o.limit));
    let young = incumbent.is_some_and(|o| now - o.placed_ts < mq.reprice_min_age_secs);
    let min_exit = f(mq.min_exit_probability);
    let has_exit = |c: &Candidate| c.scenarios.as_ref().is_some_and(|s| s.p_exit >= min_exit);
    let worth = |c: &Candidate| c.ev_per_share > 0.0 && c.fill_fraction > 0.0 && has_exit(c);

    let (chosen, code, reason): (Option<Decimal>, &str, String) = match reference {
        None => (None, "no_price", "no allowed price for this leg".into()),
        Some(reference) => {
            let pick = if adaptive {
                let best = candidates
                    .iter()
                    .filter(|c| c.eligible)
                    .max_by(|a, b| a.efficiency_pct_day.total_cmp(&b.efficiency_pct_day))
                    .unwrap_or(reference);
                let pick = if best.price != reference.price
                    && better(
                        best.efficiency_pct_day,
                        reference.efficiency_pct_day,
                        mq.min_advantage_pct,
                    ) {
                    best
                } else {
                    reference
                };
                match resting {
                    Some(r)
                        if r.price != pick.price
                            && (young
                                || !better(
                                    pick.efficiency_pct_day,
                                    r.efficiency_pct_day,
                                    mq.min_reprice_advantage_pct,
                                )) =>
                    {
                        r
                    }
                    _ => pick,
                }
            } else {
                reference
            };
            if mq.refuse_negative_ev && !worth(pick) {
                let no_exit = pick.ev_per_share > 0.0 && !has_exit(pick);
                (
                    None,
                    if no_exit {
                        "no_exit"
                    } else if pick.fill_fraction <= 0.0 && pick.ev_per_share > 0.0 {
                        "no_flow"
                    } else {
                        "negative_ev"
                    },
                    if no_exit {
                        format!(
                            "no observed way out of a purchase at {}: the chance of a \
                             profitable SELL or MERGE is below {}",
                            super::audit::dec_str(pick.price),
                            super::audit::dec_str(mq.min_exit_probability)
                        )
                    } else if pick.fill_fraction <= 0.0 && pick.ev_per_share > 0.0 {
                        format!(
                            "no observed flow would fill a bid at {} inside {} s",
                            super::audit::dec_str(pick.price),
                            mq.decision_horizon_secs
                        )
                    } else {
                        format!(
                            "expected value {:.4} per share at {} is not positive",
                            pick.ev_per_share,
                            super::audit::dec_str(pick.price)
                        )
                    },
                )
            } else if resting.is_some_and(|r| r.price == pick.price)
                && pick.price != reference.price
            {
                (
                    Some(pick.price),
                    "keep_resting",
                    format!(
                        "the resting bid at {} is kept: no price is better by {}%{}",
                        super::audit::dec_str(pick.price),
                        super::audit::dec_str(mq.min_reprice_advantage_pct),
                        if young {
                            " or the bid is too young to move"
                        } else {
                            ""
                        }
                    ),
                )
            } else if pick.price == reference.price {
                (
                    Some(pick.price),
                    if uncertain {
                        "uncertain_standard"
                    } else {
                        "standard"
                    },
                    if !mq.adaptive_price {
                        "adaptive pricing is off: the best bid, after skew and risk".into()
                    } else if uncertain {
                        format!(
                            "{samples:.1} prints of this market (fewer than {}): the best bid, \
                             valued with the strategy-wide flow",
                            super::audit::dec_str(mq.min_flow_samples)
                        )
                    } else {
                        format!(
                            "best bid {}: no other price is better by {}%",
                            super::audit::dec_str(pick.price),
                            super::audit::dec_str(mq.min_advantage_pct)
                        )
                    },
                )
            } else {
                (
                    Some(pick.price),
                    "adaptive",
                    format!(
                        "{} at {} is expected to earn {:.3}%/day on capital against {:.3}%/day \
                         at the best bid",
                        pick.label,
                        super::audit::dec_str(pick.price),
                        pick.efficiency_pct_day,
                        reference.efficiency_pct_day
                    ),
                )
            }
        }
    };
    QuoteDiag {
        ts: now,
        side: OrderSide::Buy,
        leg,
        standard: Some(standard),
        chosen,
        code: code.to_string(),
        reason,
        size_multiplier: f(size_multiplier(state, cfg, snap, leg)),
        toxicity: tox.score,
        toxicity_parts: tox.parts,
        utilisation: r6(util),
        samples: r6(samples),
        uncertain,
        candidates,
    }
}

/// The target price of a first purchase on `leg`, or `None` when no bid should rest.
pub fn buy_price(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    shade: i64,
) -> Option<Decimal> {
    decide_buy(state, cfg, snap, leg, shade, None, false).chosen
}

/// The first purchase of a flat market: which legs, at what prices, and why.
#[derive(Clone, Debug)]
pub struct EntryDecision {
    /// The single leg and price to bid, or `None` when the market is not entered now.
    pub choice: Option<(Leg, Decimal)>,
    /// Both legs at their chosen prices when the two bids together close a profitable
    /// pair: the pair entry, one scenario among the others.
    pub pair: Option<(Decimal, Decimal)>,
    pub yes: QuoteDiag,
    pub no: QuoteDiag,
    prefer_no: bool,
}

impl EntryDecision {
    /// The decision of the leg that was chosen (with no entry, of the leg that came closer).
    pub fn diag(&self) -> &QuoteDiag {
        if self.prefer_no {
            &self.no
        } else {
            &self.yes
        }
    }
    /// The price a first-purchase bid on `leg` should rest at, or `None` when it should not.
    pub fn target(&self, leg: Leg) -> Option<Decimal> {
        if let Some((yes, no)) = self.pair {
            return Some(if leg == Leg::Yes { yes } else { no });
        }
        self.choice.filter(|(l, _)| *l == leg).map(|(_, px)| px)
    }
}

/// Value a first purchase on both legs. With both legs worth a bid and the two bids
/// closing a profitable pair, both are quoted; otherwise the better leg. A leg whose bid
/// already rests stays the leg while its own decision still has a price: moving to the
/// other leg gives up the place in the queue.
pub fn decide_entry(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    shade: i64,
    observed: Option<&MakerMarket>,
    full: bool,
) -> EntryDecision {
    let score = |d: &QuoteDiag| {
        d.chosen
            .and_then(|px| d.candidates.iter().find(|c| c.price == px))
            .map(|c| (c.efficiency_pct_day, c.ev_per_share))
    };
    let resting = |leg: Leg| resting_buy(state, &snap.condition_id, leg).is_some();
    let yes = decide_buy(state, cfg, snap, Leg::Yes, shade, observed, full);
    let no = decide_buy(state, cfg, snap, Leg::No, shade, observed, full);
    let pair = match (yes.chosen, no.chosen) {
        (Some(y), Some(n)) if pair_ok(cfg, y, n) => Some((y, n)),
        _ => None,
    };
    let prefer_no = match (resting(Leg::Yes), resting(Leg::No)) {
        (true, false) if yes.chosen.is_some() => false,
        (false, true) if no.chosen.is_some() => true,
        _ => match (score(&yes), score(&no)) {
            (Some(a), Some(b)) => {
                // Efficiency first; equal (for example without flow) the higher expected
                // value, then the cheaper leg.
                b.0 > a.0 + 1e-9
                    || ((b.0 - a.0).abs() <= 1e-9
                        && (b.1 > a.1 + 1e-9
                            || ((b.1 - a.1).abs() <= 1e-9 && no.chosen < yes.chosen)))
            }
            (None, Some(_)) => true,
            (Some(_), None) => false,
            // No entry: report the leg that came closer.
            (None, None) => {
                let ev = |d: &QuoteDiag| {
                    d.candidates
                        .iter()
                        .filter(|c| c.eligible)
                        .map(|c| c.ev_per_share)
                        .fold(f64::NEG_INFINITY, f64::max)
                };
                ev(&no) > ev(&yes)
            }
        },
    };
    let chosen = if prefer_no { &no } else { &yes };
    EntryDecision {
        choice: chosen.chosen.map(|px| (chosen.leg, px)),
        pair,
        yes,
        no,
        prefer_no,
    }
}

fn sell_candidate(
    cfg: &GdsmConfig,
    mq: &MakerQuotingConfig,
    snap: &MarketSnap,
    m: &MakerMarket,
    leg: Leg,
    label: &str,
    price: Decimal,
    shares: f64,
    hold_value: f64,
    queue_override: Option<f64>,
) -> Candidate {
    let own = book(snap, leg);
    let (rate, mean, n) = m.flow(leg).rate(Aggressor::Buy, half_life(mq));
    let queue = queue_override.unwrap_or_else(|| ask_queue(own, price));
    let est = estimate_fill(
        rate,
        mean,
        n,
        queue,
        shares,
        &mq.fill_horizons_secs,
        mq.decision_horizon_secs,
    );
    // What selling now is worth over holding on, per share and per day of the wait.
    let gain = f(sell_net(cfg, price)) - hold_value;
    let days = (est.wait_secs / 86_400.0).max(1.0 / 1440.0);
    let p = f(price).max(0.01);
    Candidate {
        label: label.to_string(),
        price,
        queue: r6(queue),
        p_fill: est.p,
        p_fill_low: est.p_decision_low,
        fill_fraction: est.fraction_low,
        ev_per_share: r6(gain),
        efficiency_pct_day: r6(est.fraction_low * gain / p / days * 100.0),
        eligible: true,
        block: None,
        scenarios: None,
    }
}

/// Decide the price of a profitable exit ask on the held `leg`. `standard` is the best
/// ask the hybrid exit would join; `floor` is its profit floor. Never below the floor,
/// never at or below the best bid.
pub fn decide_sell(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    standard: Decimal,
    floor: Decimal,
    shares: Decimal,
) -> QuoteDiag {
    let mq = settings(cfg);
    let own = book(snap, leg);
    let (Some(tick), Some(bid), Some(m)) = (
        valid_tick(own.tick_size),
        own.best_bid().map(|l| l.price),
        state.maker_markets.get(&snap.condition_id),
    ) else {
        return empty_diag(
            OrderSide::Sell,
            leg,
            Some(standard),
            "uncertain_standard",
            "the market has not been observed yet: the best bid",
        );
    };
    let now = m.mid_ts;
    let util = if mq.inventory_skew {
        utilisation(state, cfg, snap)
    } else {
        0.0
    };
    let tick_f = f(tick);
    let horizon = mq.cycle_horizon_secs as f64;
    // Holding on is worth the mid less the price risk; a fuller limit makes it worth less.
    let hold_value = m.mid(leg)
        - f(mq.risk_aversion) * price_sigma(m, tick_f, horizon)
        - util * mq.skew_max_ticks as f64 * tick_f;
    let incumbent = state.orders.iter().find(|o| {
        o.condition_id == snap.condition_id
            && o.leg == leg
            && o.side == OrderSide::Sell
            && o.leg_role == super::engine::OrderLegRole::HybridExit
            && matches!(o.status, OrderStatus::Open | OrderStatus::Partial)
    });
    let size = f(shares).max(1.0);
    let mut prices: Vec<(String, Decimal)> = vec![("standard".into(), standard)];
    if mq.adaptive_price {
        for k in 1..=mq.sell_improve_ticks {
            prices.push((format!("best_ask-{k}"), standard - Decimal::from(k) * tick));
        }
        for k in 1..=mq.max_passive_ticks {
            prices.push((format!("best_ask+{k}"), standard + Decimal::from(k) * tick));
        }
    }
    let mut candidates: Vec<Candidate> = vec![];
    for (label, price) in prices {
        let mut c = sell_candidate(cfg, mq, snap, m, leg, &label, price, size, hold_value, None);
        let block = if price <= bid || price >= one() {
            Some("not a post-only price".to_string())
        } else if price < floor {
            Some(format!(
                "below the profit floor {}",
                super::audit::dec_str(floor)
            ))
        } else {
            None
        };
        c.eligible = block.is_none();
        c.block = block;
        candidates.push(c);
    }
    if let Some(o) = incumbent {
        let fresh = sell_candidate(
            cfg,
            mq,
            snap,
            m,
            leg,
            "resting",
            o.limit,
            size,
            hold_value,
            o.queue_ahead.map(f),
        );
        let ok = o.limit > bid && o.limit >= floor && o.limit < one();
        match candidates.iter_mut().find(|c| c.price == o.limit) {
            Some(c) => {
                let (eligible, block) = (c.eligible, c.block.clone());
                *c = fresh;
                c.eligible = eligible;
                c.block = block;
            }
            None => {
                let mut c = fresh;
                c.eligible = ok;
                if !ok {
                    c.block = Some("the resting ask is outside the allowed prices".into());
                }
                candidates.push(c);
            }
        }
    }
    let samples = m.flow(leg).rate(Aggressor::Buy, half_life(mq)).2;
    let uncertain = samples < f(mq.min_flow_samples);
    let find = |price: Decimal| candidates.iter().find(|c| c.price == price && c.eligible);
    let reference = find(standard);
    let resting = incumbent.and_then(|o| find(o.limit));
    let young = incumbent.is_some_and(|o| now - o.placed_ts < mq.reprice_min_age_secs);
    let (chosen, code, reason): (Option<Decimal>, &str, String) = match reference {
        None => (
            Some(standard),
            "standard",
            "the standard ask is the only allowed price".into(),
        ),
        Some(reference) if uncertain || !mq.adaptive_price => match resting {
            Some(r) => (
                Some(r.price),
                "keep_resting",
                "the resting ask is kept: no confident fill estimate to move it on".into(),
            ),
            None => (
                Some(reference.price),
                if uncertain {
                    "uncertain_standard"
                } else {
                    "standard"
                },
                format!("{samples:.1} decayed buy prints on this leg: the ask joins the best ask"),
            ),
        },
        Some(reference) => {
            let best = candidates
                .iter()
                .filter(|c| c.eligible)
                .max_by(|a, b| a.efficiency_pct_day.total_cmp(&b.efficiency_pct_day))
                .unwrap_or(reference);
            let pick = if best.price != reference.price
                && better(
                    best.efficiency_pct_day,
                    reference.efficiency_pct_day,
                    mq.min_advantage_pct,
                ) {
                best
            } else {
                reference
            };
            let pick = match resting {
                Some(r)
                    if r.price != pick.price
                        && (young
                            || !better(
                                pick.efficiency_pct_day,
                                r.efficiency_pct_day,
                                mq.min_reprice_advantage_pct,
                            )) =>
                {
                    r
                }
                _ => pick,
            };
            let code = if resting.is_some_and(|r| r.price == pick.price) {
                "keep_resting"
            } else if pick.price == reference.price {
                "standard"
            } else {
                "adaptive"
            };
            (
                Some(pick.price),
                code,
                format!(
                    "{} at {}: efficiency {:.3}%/day against {:.3}%/day at the best ask {}",
                    pick.label,
                    super::audit::dec_str(pick.price),
                    pick.efficiency_pct_day,
                    reference.efficiency_pct_day,
                    super::audit::dec_str(reference.price)
                ),
            )
        }
    };
    QuoteDiag {
        ts: now,
        side: OrderSide::Sell,
        leg,
        standard: Some(standard),
        chosen,
        code: code.to_string(),
        reason,
        size_multiplier: 1.0,
        toxicity: 0.0,
        toxicity_parts: vec![],
        utilisation: r6(util),
        samples: r6(samples),
        uncertain,
        candidates,
    }
}

/// The exit ask price of a decision: the adaptive one when that component is on, else
/// `standard`.
pub fn sell_price_of(cfg: &GdsmConfig, diag: &QuoteDiag, standard: Decimal) -> Decimal {
    let mq = settings(cfg);
    if mq.adaptive_price || mq.inventory_skew {
        diag.chosen.unwrap_or(standard)
    } else {
        standard
    }
}

/// Whether the stored bid decision of a market is due for a refresh: none yet, a
/// different price, or older than the refresh period.
pub fn buy_diag_due(
    state: &EngineState,
    condition_id: &str,
    chosen: Option<Decimal>,
    now: i64,
) -> bool {
    state
        .maker_markets
        .get(condition_id)
        .and_then(|m| m.buy.as_ref())
        .is_none_or(|d| d.chosen != chosen || now - d.ts >= DIAG_REFRESH_SECS)
}

/// Keep the decision for the interface. Stored when its price or outcome changes, and
/// otherwise at most once a minute, so a quiet market does not rewrite its row.
pub fn record(state: &mut EngineState, condition_id: &str, mut diag: QuoteDiag, now: i64) {
    diag.ts = now;
    let code = diag.code.clone();
    let side = diag.side;
    let improved = diag
        .candidates
        .iter()
        .find(|c| Some(c.price) == diag.chosen)
        .map(|c| c.label.clone())
        .unwrap_or_default();
    let Some(m) = state.maker_markets.get_mut(condition_id) else {
        return;
    };
    let slot = match side {
        OrderSide::Buy => &mut m.buy,
        OrderSide::Sell => &mut m.sell,
    };
    let changed = slot
        .as_ref()
        .is_none_or(|old| old.chosen != diag.chosen || old.code != diag.code);
    if !changed
        && slot
            .as_ref()
            .is_some_and(|old| now - old.ts < DIAG_REFRESH_SECS)
    {
        return;
    }
    *slot = Some(diag);
    if !changed {
        return;
    }
    let stats = &mut state.maker_stats;
    match (side, code.as_str()) {
        (OrderSide::Buy, "adaptive") => {
            stats.buy_adaptive += 1;
            if improved.starts_with("best_bid+") {
                stats.buy_improved += 1;
            } else if improved.starts_with("best_bid-") {
                stats.buy_passive += 1;
            }
        }
        (OrderSide::Buy, "standard") => stats.buy_standard += 1,
        (OrderSide::Buy, "uncertain_standard") => stats.buy_uncertain += 1,
        (OrderSide::Buy, "negative_ev") => stats.buy_refused_ev += 1,
        (OrderSide::Sell, "adaptive") => stats.sell_adaptive += 1,
        (OrderSide::Sell, "standard" | "uncertain_standard") => stats.sell_standard += 1,
        _ => {}
    }
}

/// A first-leg bid was placed: remember what the estimator predicted for it.
pub fn note_order_placed(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    order_id: &str,
) {
    let mq = settings(cfg);
    let Some(order) = state.orders.iter().find(|o| o.id == order_id) else {
        return;
    };
    if order.side != OrderSide::Buy {
        return;
    }
    let (leg, queue, size) = (
        order.leg,
        order.queue_ahead.map(f).unwrap_or(0.0),
        f(order.original_shares),
    );
    let Some(m) = state.maker_markets.get_mut(&snap.condition_id) else {
        return;
    };
    let (rate, mean, n) = m.flow(leg).rate(Aggressor::Sell, half_life(mq));
    if n < 1.0 {
        return;
    }
    let est = estimate_fill(rate, mean, n, queue, size, &[], mq.decision_horizon_secs);
    if m.predictions.len() >= MAX_PREDICTIONS {
        m.predictions.remove(0);
    }
    m.predictions.push(FillPrediction {
        order_id: order_id.to_string(),
        p: est.p_decision,
        due: now + mq.decision_horizon_secs,
    });
}

// ---- completing the first purchase -----------------------------------------------------

/// Whether a bid on the held `leg` is the completion of the market's first purchase:
/// the same leg, exactly the original price, and shares still missing from the original
/// count. Buying lower would be averaging down and buying higher would exceed the
/// agreed budget; both stay refused by hold-first.
pub fn entry_completion_allowed(
    cfg: &GdsmConfig,
    inv: &Inventory,
    leg: Leg,
    limit: Decimal,
) -> bool {
    let on = settings(cfg).complete_initial_entry;
    let Some(plan) = inv.entry.as_ref().filter(|_| on) else {
        return false;
    };
    plan.leg == leg
        && limit == plan.limit
        && inv.shares(leg) > zero()
        && inv.shares(leg) < plan.shares
        && inv.shares(leg.other()) <= zero()
}

/// Whether the exit engine is selling this market's position: its decision is SELL or an
/// ask rests.
pub fn position_is_being_sold(state: &EngineState, condition_id: &str) -> bool {
    state
        .markets
        .get(condition_id)
        .and_then(|inv| inv.hybrid.as_ref())
        .and_then(|h| h.decision.as_ref())
        .is_some_and(|d| d.action == super::hybrid_exit::ExitAction::Sell)
        || state
            .orders
            .iter()
            .any(|o| o.condition_id == condition_id && o.side == OrderSide::Sell && o.live())
}

/// The price the first purchase of a market may still be bought at, if any: its
/// original price, inside the completion window, while the market still trades there (the
/// best bid is not more than a tick below it), while nothing of the position is being
/// sold and with no adverse-selection pause. `None` means a bid on the held leg would be
/// an add to the position.
pub fn entry_plan_price(
    state: &EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
) -> Option<(Leg, Decimal)> {
    let mq = settings(cfg);
    if !mq.complete_initial_entry {
        return None;
    }
    let inv = state.markets.get(&snap.condition_id)?;
    let plan = inv.entry.as_ref()?;
    if now - plan.ts > mq.entry_completion_secs
        || !entry_completion_allowed(cfg, inv, plan.leg, plan.limit)
        || entry_block(state, cfg, now, &snap.condition_id).is_some()
    {
        return None;
    }
    // A position that is being sold is not added to. A second leg may rest beside the
    // completion: it buys the missing leg of what is already held.
    if position_is_being_sold(state, &snap.condition_id) {
        return None;
    }
    let own = book(snap, plan.leg);
    let tick = valid_tick(own.tick_size)?;
    let bid = own.best_bid()?.price;
    let ask = own.best_ask()?.price;
    if plan.limit >= ask || bid < plan.limit - tick {
        return None;
    }
    if mq.adverse_selection
        && market_toxicity(state, snap, plan.leg).score >= f(mq.toxicity_reduce_at)
    {
        return None;
    }
    Some((plan.leg, plan.limit))
}

/// Shares and price of the completion to place now, if any: the remainder of the first
/// order at [`entry_plan_price`], with no bid on that leg already resting. The engine's
/// own checks (exposure limits, cash) still apply to the bid.
pub fn entry_completion(
    state: &EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
) -> Option<(Leg, Decimal, Decimal)> {
    let (leg, limit) = entry_plan_price(state, cfg, now, snap)?;
    let buying = state.orders.iter().any(|o| {
        o.condition_id == snap.condition_id && o.leg == leg && o.side == OrderSide::Buy && o.live()
    });
    if buying {
        return None;
    }
    let inv = state.markets.get(&snap.condition_id)?;
    let plan = inv.entry.as_ref()?;
    let missing = (plan.shares - inv.shares(leg)).floor();
    let min = super::dust::min_tradable_shares(state, &snap.condition_id, leg);
    (missing >= min && missing > zero()).then_some((leg, limit, missing))
}

// ---- waiting inventory -----------------------------------------------------------------

/// Whether this market's position waits without a market slot.
pub fn is_waiting(state: &EngineState, condition_id: &str) -> bool {
    state
        .markets
        .get(condition_id)
        .and_then(|inv| inv.waiting.as_ref())
        .is_some_and(|w| w.since.is_some())
}

pub fn waiting_count(state: &EngineState) -> usize {
    state
        .markets
        .values()
        .filter(|inv| inv.waiting.as_ref().is_some_and(|w| w.since.is_some()))
        .count()
}

/// Move positions between "active" and "waiting".
///
/// A position waits when it is one-sided and not dust, the hybrid exit has decided HOLD
/// (no profitable SELL or MERGE at the touch), no bid of the market is live, nothing is
/// queued, and this has lasted `waiting_after_secs`. It returns to a slot the moment any
/// of that changes. A take-profit ask may rest while it waits. The position stays in
/// every exposure limit; `waiting_max_markets` bounds how many may wait.
pub fn update_waiting(state: &mut EngineState, cfg: &GdsmConfig, now: i64, snaps: &[MarketSnap]) {
    let mq = settings(cfg);
    let cap = mq.waiting_max_markets as usize;
    for snap in snaps {
        let cid = snap.condition_id.as_str();
        let Some(inv) = state.markets.get(cid) else {
            continue;
        };
        if cap == 0 {
            if inv.waiting.is_some() {
                state.markets.get_mut(cid).expect("present").waiting = None;
            }
            continue;
        }
        let one_sided = super::engine::inventory_excess_leg(inv).is_some()
            && inv.paired() <= dec("0.0000001")
            && super::dust::residual_dust(state, cid).is_none();
        let hold = inv
            .hybrid
            .as_ref()
            .and_then(|h| h.decision.as_ref())
            .is_some_and(|d| d.action == super::hybrid_exit::ExitAction::Hold);
        let busy = state.orders.iter().any(|o| {
            o.condition_id == cid
                && o.live()
                && (o.side == OrderSide::Buy || o.status == OrderStatus::CancelPending)
        }) || state.pending_replaces.iter().any(|p| p.condition_id == cid)
            || state.closed_markets.contains_key(cid)
            || state.resolved_markets.contains_key(cid);
        let idle = one_sided && hold && !busy;
        let current = inv.waiting.clone().unwrap_or_default();
        let mut next = current.clone();
        if !idle {
            next = Waiting::default();
        } else {
            let since = *next.hold_since.get_or_insert(now);
            if next.since.is_none()
                && now - since >= mq.waiting_after_secs
                && waiting_count(state) < cap
            {
                next.since = Some(now);
            }
        }
        if next == current && inv.waiting.is_some() == (next != Waiting::default()) {
            continue;
        }
        if current.since.is_none() && next.since.is_some() {
            state.maker_stats.waiting_moves += 1;
        }
        if current.since.is_some() && next.since.is_none() {
            state.maker_stats.waiting_returns += 1;
        }
        let inv = state.markets.get_mut(cid).expect("present");
        inv.waiting = (next != Waiting::default()).then_some(next);
    }
}

// ---- market opportunity ----------------------------------------------------------------

/// Points of the selection score the market opportunity carries.
pub const OPPORTUNITY_POINTS: u32 = 45;
/// Expected efficiency, percent of capital per day, that earns every point.
const OPPORTUNITY_FULL_PCT_DAY: f64 = 0.5;

/// What a first purchase in a market is expected to earn, for discovery.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Opportunity {
    /// Whether the entry engine would bid here now.
    pub entry: bool,
    /// Both legs would be bid as a pair.
    pub pair: bool,
    /// Outcome code of the entry decision (`standard`, `adaptive`, `negative_ev`,
    /// `no_flow`, `no_exit`, `no_price`, ...).
    pub code: String,
    /// Expected net result per dollar and day of the chosen leg, percent, after the room
    /// left in the event group.
    pub efficiency_pct_day: f64,
    pub leg: Option<Leg>,
    pub price: Option<Decimal>,
    pub fill_probability: f64,
    pub exit_probability: f64,
    pub ev_per_share: f64,
    /// Decayed prints of the market's own that the estimate rests on.
    pub samples: f64,
    pub uncertain: bool,
    /// 0..=`OPPORTUNITY_POINTS` of the selection score.
    pub points: u32,
    pub note: String,
}

/// Value a market for discovery from one snapshot: the entry decision the engine would
/// take on it, and the expected capital efficiency of that entry. A wide spread alone
/// earns nothing (without flow nothing fills), and a pair that can be completed earns
/// nothing by itself: only the expected result of the cycle counts.
///
/// With `opportunity_scoring` off the market gets a neutral half of the points and is
/// never refused here.
pub fn opportunity(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
) -> Opportunity {
    let mq = settings(cfg);
    if !mq.opportunity_scoring {
        return Opportunity {
            entry: true,
            code: "not_scored".into(),
            uncertain: true,
            points: OPPORTUNITY_POINTS / 2,
            note: "market opportunity scoring is off".into(),
            ..Opportunity::default()
        };
    }
    let mut m = MakerMarket::default();
    observe_prints(&mut m, snap, now, half_life(mq));
    observe_book(&mut m, snap, now);
    // One snapshot carries no volatility history: use the snapshot's own measure.
    let tick = valid_tick(snap.yes.tick_size).map(f).unwrap_or(0.01);
    let per_step = f(snap.volatility) / tick;
    m.var_slow = r6(per_step * per_step / 3600.0);
    m.var_fast = m.var_slow;
    let decision = decide_entry(state, cfg, snap, 0, Some(&m), false);
    let diag = decision.diag();
    let picked = diag
        .chosen
        .and_then(|px| diag.candidates.iter().find(|c| c.price == px))
        .or_else(|| {
            diag.candidates
                .iter()
                .filter(|c| c.eligible)
                .max_by(|a, b| a.efficiency_pct_day.total_cmp(&b.efficiency_pct_day))
        });
    let entry = decision.choice.is_some();
    // Room left in the event group: a concentrated group ranks lower.
    let room = 1.0 - utilisation(state, cfg, snap);
    let efficiency = picked.map_or(0.0, |c| c.efficiency_pct_day) * room;
    let points = if entry {
        (clamp01(efficiency / OPPORTUNITY_FULL_PCT_DAY) * OPPORTUNITY_POINTS as f64).round() as u32
    } else {
        0
    };
    let note = match picked {
        Some(c) if entry => format!(
            "{:?} at {}: fill {:.0}% in {} s, exit {:.0}%, expected {:.4} per share, \
             {:.3}%/day on capital{}",
            diag.leg,
            super::audit::dec_str(c.price),
            c.p_fill_low * 100.0,
            mq.decision_horizon_secs,
            c.scenarios.as_ref().map_or(0.0, |s| s.p_exit) * 100.0,
            c.ev_per_share,
            efficiency,
            if diag.uncertain {
                " (few prints of its own: valued with the strategy-wide flow)"
            } else {
                ""
            }
        ),
        _ => format!("no entry: {}", diag.reason),
    };
    Opportunity {
        entry,
        pair: decision.pair.is_some(),
        code: diag.code.clone(),
        efficiency_pct_day: r6(efficiency),
        leg: Some(diag.leg),
        price: diag.chosen,
        fill_probability: picked.map_or(0.0, |c| c.p_fill_low),
        exit_probability: picked
            .and_then(|c| c.scenarios.as_ref())
            .map_or(0.0, |s| s.p_exit),
        ev_per_share: picked.map_or(0.0, |c| c.ev_per_share),
        samples: diag.samples,
        uncertain: diag.uncertain,
        points,
        note,
    }
}

/// Read-only summary for the API and the interface: the settings, market slots, the last
/// pricing decision of every traded market with its alternatives, the exit decision, the
/// execution-quality aggregates and the result by mechanism. Built from the state as it
/// is; nothing is written.
/// Realized and marked result, equity and turnover, from what the state already holds.
/// The unrealized part is absent while any held market has no mark.
fn performance(state: &EngineState) -> serde_json::Value {
    let held: Vec<&String> = state
        .markets
        .iter()
        .filter(|(_, inv)| inv.yes_shares > zero() || inv.no_shares > zero())
        .map(|(cid, _)| cid)
        .collect();
    let marked: Option<Decimal> = held
        .iter()
        .map(|cid| state.marks.get(*cid).and_then(|m| m.mid_value))
        .sum();
    let unrealized = marked.map(|value| value - state.capital.invested);
    let realized = state.capital.realized;
    let net = unrealized.map(|u| realized + u);
    let st = &state.maker_stats;
    let turnover = st.buy_notional + st.sell_notional;
    let bankroll = f(state.capital.bankroll);
    serde_json::json!({
        "realized_pnl": realized,
        "unrealized_pnl_mid": unrealized,
        "net_pnl_mid": net,
        "mtm_equity": net.map(|n| state.capital.bankroll + n),
        "bought_usd": st.buy_notional,
        "sold_usd": st.sell_notional,
        "turnover_usd": r6(turnover),
        // Turnover as a multiple of the bankroll, and the result per dollar traded.
        "capital_turnover": (bankroll > 0.0).then(|| r6(turnover / bankroll)),
        "net_pnl_bps_of_turnover": net
            .filter(|_| turnover > 0.0)
            .map(|n| r6(f(n) / turnover * 10_000.0)),
        "deployed_usd": state.capital.deployed(),
    })
}

pub fn summary(state: &EngineState, cfg: &GdsmConfig, now: i64) -> serde_json::Value {
    use serde_json::json;
    let mq = settings(cfg);
    let half = half_life(mq);
    let slots = super::slots::occupied_markets(state);
    let per_hour = |flow: &LegFlow, side: Aggressor| r6(flow.rate(side, half).0 * 3600.0);
    let mut markets = vec![];
    for (cid, m) in &state.maker_markets {
        let inv = state.markets.get(cid);
        let live = state
            .orders
            .iter()
            .any(|o| &o.condition_id == cid && o.live());
        if inv.is_none() && !live && m.buy.is_none() && m.sell.is_none() {
            continue;
        }
        let exit = inv
            .and_then(|i| i.hybrid.as_ref())
            .and_then(|h| h.decision.as_ref())
            .map(|d| {
                json!({
                    "action": d.action.as_str(),
                    "reason": d.reason,
                    "leg": d.leg,
                    "shares": d.shares,
                    "avg_cost": d.avg_cost,
                    "ts": d.ts,
                })
            });
        markets.push(json!({
            "condition_id": cid,
            "title": inv.map(|i| i.title.clone()).unwrap_or_default(),
            "in_slot": slots.contains(cid),
            "waiting": is_waiting(state, cid),
            "waiting_since": inv.and_then(|i| i.waiting.as_ref()).and_then(|w| w.since),
            "entry_plan": inv.and_then(|i| i.entry.as_ref()),
            "paused_until": m.pause_until.filter(|until| *until > now),
            "buy": m.buy,
            "sell": m.sell,
            "exit": exit,
            "flow_per_hour": {
                "yes_sells": per_hour(&m.yes, Aggressor::Sell),
                "yes_buys": per_hour(&m.yes, Aggressor::Buy),
                "no_sells": per_hour(&m.no, Aggressor::Sell),
                "no_buys": per_hour(&m.no, Aggressor::Buy),
            },
            "buy_markout": {"n": m.buy_markout.n, "per_share": m.buy_markout.mean(),
                            "after_fill_move": m.buy_markout.mean_mid()},
            "observed_at": m.mid_ts,
        }));
    }
    let st = &state.maker_stats;
    let horizons = mq.markout_horizons_secs.clone();
    let markout = |aggs: &[MarkoutAgg]| -> Vec<serde_json::Value> {
        horizons
            .iter()
            .zip(aggs)
            .map(|(secs, a)| {
                json!({
                    "horizon_secs": secs,
                    "n": a.n,
                    "per_share": a.mean(),
                    "after_fill_move": a.mean_mid(),
                    "adverse_pct": (a.n > 0).then(|| r6(a.adverse as f64 / a.n as f64 * 100.0)),
                    "missed": a.missed,
                })
            })
            .collect()
    };
    let calibration: Vec<serde_json::Value> = st
        .calibration
        .iter()
        .enumerate()
        .map(|(i, b)| {
            json!({
                "range_pct": [i * 20, (i + 1) * 20],
                "orders": b.n,
                "predicted_pct": (b.n > 0).then(|| r6(b.predicted / b.n as f64 * 100.0)),
                "filled_pct": (b.n > 0).then(|| r6(b.filled as f64 / b.n as f64 * 100.0)),
            })
        })
        .collect();
    let h = &state.hybrid.stats;
    let realized = state.capital.realized;
    let merge = state.stats.merge_pnl;
    let sells = h.profit_sell_pnl + h.loss_sell_pnl;
    json!({
        "enabled": true,
        "config": mq,
        "as_of": now,
        "slots": {
            "limit": cfg.max_concurrent_markets,
            "active": slots.len(),
            "waiting": waiting_count(state),
            "waiting_limit": mq.waiting_max_markets,
            "positions": state.markets.values()
                .filter(|i| i.yes_shares > zero() || i.no_shares > zero()).count(),
            "unpaired_usd": state.unpaired_total(),
            "unpaired_limit_usd": cfg.max_unpaired_total_usd,
        },
        "markets": markets,
        "execution": {
            "decisions": {
                "buy_standard": st.buy_standard, "buy_adaptive": st.buy_adaptive,
                "buy_improved": st.buy_improved, "buy_passive": st.buy_passive,
                "buy_uncertain": st.buy_uncertain, "buy_refused_expected_value": st.buy_refused_ev,
                "buy_refused_adverse_selection": st.buy_refused_adverse,
                "sell_standard": st.sell_standard, "sell_adaptive": st.sell_adaptive,
            },
            "protection": {
                "adverse_pauses": st.adverse_pauses, "adverse_cancels": st.adverse_cancels,
                "size_reductions": st.size_reductions,
            },
            "inventory": {
                "entry_completions": st.entry_completions,
                "waiting_moves": st.waiting_moves, "waiting_returns": st.waiting_returns,
            },
            "fills": {
                "at_limit_after_queue": st.fills_at_limit,
                "through_the_limit": st.fills_through,
                "orders_with_a_fill": st.first_fill_orders,
                "mean_wait_secs": (st.first_fill_orders > 0)
                    .then(|| r6(st.first_fill_wait_secs / st.first_fill_orders as f64)),
            },
            "buy_markout": markout(&st.buy_markout),
            "sell_markout": markout(&st.sell_markout),
            "fill_probability_calibration": calibration,
        },
        "performance": performance(state),
        "pnl_by_mechanism": {
            "merge": merge,
            "profit_sell": h.profit_sell_pnl,
            "loss_sell": h.loss_sell_pnl,
            "loss_merge": h.loss_merge_pnl,
            "settlement_and_other": realized - merge - sells,
            "realized_total": realized,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fill_needs_prints_and_the_queue_to_trade_first() {
        // No expected prints: nothing fills, whatever the book shows.
        assert_eq!(poisson_fill(0.0, 50.0, 0.0, 100.0), (0.0, 0.0));
        // One expected print of 50 shares, no queue: some print arrives with 1 - e^-1.
        let (any, frac) = poisson_fill(1.0, 50.0, 0.0, 100.0);
        assert!((any - (1.0 - (-1.0f64).exp())).abs() < 1e-9);
        assert!(frac > 0.0 && frac < any);
        // A queue of 500 shares needs eleven such prints: far less likely.
        let (behind, _) = poisson_fill(1.0, 50.0, 500.0, 100.0);
        assert!(behind < 1e-6);
        // More flow, more fills; a longer queue, fewer.
        assert!(poisson_fill(5.0, 50.0, 100.0, 100.0).0 > poisson_fill(2.0, 50.0, 100.0, 100.0).0);
        assert!(poisson_fill(5.0, 50.0, 300.0, 100.0).0 < poisson_fill(5.0, 50.0, 100.0, 100.0).0);
    }

    #[test]
    fn the_lower_rate_is_never_above_the_central_one_and_is_zero_on_one_print() {
        let est = estimate_fill(0.01, 40.0, 1.0, 0.0, 100.0, &[60, 900], 900);
        assert_eq!(est.p_decision_low, 0.0);
        assert!(est.p_decision > 0.0);
        let est = estimate_fill(0.01, 40.0, 25.0, 0.0, 100.0, &[60, 900], 900);
        assert!(est.p_decision_low > 0.0 && est.p_decision_low < est.p_decision);
        assert!(est.p[0] < est.p[1]);
    }

    #[test]
    fn the_flow_counts_each_print_once_and_decays() {
        use crate::gdsm::engine::{Book, Level, Print};
        let book = Book {
            bids: vec![Level {
                price: dec("0.40"),
                size: dec("100"),
            }],
            asks: vec![Level {
                price: dec("0.42"),
                size: dec("100"),
            }],
            tick_size: dec("0.01"),
        };
        let print = |id: &str, ts: i64, aggressor| Print {
            id: id.into(),
            leg: Leg::Yes,
            price: dec("0.40"),
            size: dec("50"),
            ts,
            aggressor,
        };
        let mut snap = MarketSnap {
            condition_id: "0xa".into(),
            event_group: "g".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            yes: book.clone(),
            no: book,
            trades: vec![
                print("a", 100, Aggressor::Sell),
                print("b", 100, Aggressor::Sell),
            ],
            data_ok: true,
            book_ts: 100,
            venue_confirmed_ts: 0,
            jump: zero(),
            volatility: zero(),
            liquidity_usd: zero(),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: 0,
            tags: vec![],
            binary: true,
            signed_flow: zero(),
        };
        let mut m = MakerMarket::default();
        observe_prints(&mut m, &snap, 100, 3600.0);
        assert_eq!(m.yes.sell_n, 2.0);
        // The same batch again, plus one new print of the same second and one later.
        snap.trades.push(print("c", 100, Aggressor::Sell));
        snap.trades.push(print("d", 160, Aggressor::Buy));
        observe_prints(&mut m, &snap, 160, 3600.0);
        assert!(m.yes.sell_n > 2.9 && m.yes.sell_n < 3.0, "{}", m.yes.sell_n);
        assert_eq!(m.yes.buy_n, 1.0);
        assert_eq!(m.yes.run, -1);
        // Replaying the batch changes nothing.
        let before = m.clone();
        observe_prints(&mut m, &snap, 160, 3600.0);
        assert_eq!(m, before);
        // An hour later half of it is left.
        m.yes.decay_to(160 + 3600, 3600.0);
        assert!((m.yes.buy_n - 0.5).abs() < 1e-6);
    }
}
