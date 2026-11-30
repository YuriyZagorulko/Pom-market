//! Pure GDSM decision, inventory, and paper-fill model.
//! Fills require a public trade. A quote is not filled because the touch
//! equals the limit. Conservative ignores trades at the limit. Optimistic
//! may take them only after an estimated queue and labels that fill estimated.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap_or_else(|_| panic!("decimal {s}"))
}

fn zero() -> Decimal {
    Decimal::ZERO
}

fn one() -> Decimal {
    Decimal::ONE
}

fn min_d(a: Decimal, b: Decimal) -> Decimal {
    if a < b { a } else { b }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteMode {
    Simultaneous,
    /// One leg first, the second only when its ask still clears the pair limit.
    Asymmetric,
    /// Same one-leg-then-the-other path. Kept as its own name for new strategies.
    Sequential,
    Hybrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimMode {
    Conservative,
    Optimistic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Leg {
    Yes,
    No,
}

impl Leg {
    pub fn other(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    Quiet,
    Trending,
    Event,
    ReduceOnly,
    Halted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Open,
    Partial,
    Filled,
    CancelPending,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillQuality {
    /// A seller printed strictly through our bid after the order existed.
    ConfirmedThrough,
    /// Print at the limit. Visible bid size is not our queue position, so this stays an estimate.
    EstimatedQueue,
    /// Price would reach the bid, but the tape did not say the aggressor was a seller.
    EstimatedUnknownSide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Aggressor {
    #[default]
    Unknown,
    /// Taker sold. This is the print that can hit a resting buy.
    Sell,
    /// Taker bought. This lifts the ask and does not fill our bid.
    Buy,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GdsmConfig {
    pub reserve_ratio: Decimal,
    pub max_deployed_usd: Decimal,
    pub min_clip_usd: Decimal,
    pub max_clip_usd: Decimal,
    pub max_pair_cost: Decimal,
    pub min_net_edge: Decimal,
    pub fee_bps: i32,
    pub capital_cost_bps: i32,
    pub merge_fee_per_share: Decimal,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_unpaired_total_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    pub horizon_min_days: i64,
    pub horizon_max_days: i64,
    pub min_liquidity_usd: Decimal,
    pub min_depth_usd: Decimal,
    pub max_spread: Decimal,
    pub max_volatility: Decimal,
    pub include_elections: bool,
    pub allowlist: Vec<String>,
    pub blocklist: Vec<String>,
    pub second_leg_timeout_secs: i64,
    pub book_stale_secs: i64,
    pub cancel_delay_secs: i64,
    pub event_jump: Decimal,
    pub trend_volatility: Decimal,
    pub categories: Vec<String>,
    /// When set, the category list is not required. Neg-risk and non-binary markets stay out.
    #[serde(default)]
    pub all_binary: bool,
    /// 0 means no cap.
    #[serde(default)]
    pub max_open_orders: u32,
    /// 0 means no cap. A market we already hold does not consume a new slot.
    #[serde(default)]
    pub max_concurrent_markets: u32,
    /// 0 disables the daily stop. New quotes stop once today's realized loss reaches this.
    #[serde(default)]
    pub max_daily_loss_usd: Decimal,
}

pub fn paper_10k() -> GdsmConfig {
    GdsmConfig {
        reserve_ratio: dec("0.30"),
        max_deployed_usd: dec("7000"),
        min_clip_usd: dec("15"),
        max_clip_usd: dec("40"),
        max_pair_cost: dec("0.98"),
        min_net_edge: dec("0.01"),
        fee_bps: 0,
        capital_cost_bps: 0,
        merge_fee_per_share: zero(),
        max_unpaired_per_market_usd: dec("2000"),
        max_unpaired_total_usd: dec("3000"),
        max_event_group_unpaired_usd: dec("3000"),
        horizon_min_days: 7,
        horizon_max_days: 90,
        min_liquidity_usd: dec("500"),
        min_depth_usd: dec("50"),
        max_spread: dec("0.06"),
        max_volatility: dec("0.08"),
        include_elections: false,
        allowlist: vec![],
        blocklist: vec![],
        second_leg_timeout_secs: 48 * 3600,
        book_stale_secs: 15,
        cancel_delay_secs: 2,
        event_jump: dec("0.08"),
        trend_volatility: dec("0.04"),
        categories: vec![
            "geopolitics".into(),
            "international-conflicts".into(),
            "military".into(),
            "sanctions".into(),
            "international-relations".into(),
            "politics".into(),
        ],
        all_binary: false,
        max_open_orders: 40,
        max_concurrent_markets: 20,
        max_daily_loss_usd: dec("500"),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Level {
    pub price: Decimal,
    pub size: Decimal,
}

fn default_tick() -> Decimal {
    dec("0.01")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Book {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    /// CLOB tick for this token. A buy is rounded down so it stays post-only.
    #[serde(default = "default_tick")]
    pub tick_size: Decimal,
}

impl Book {
    pub fn best_bid(&self) -> Option<&Level> {
        self.bids.iter().max_by(|a, b| a.price.cmp(&b.price))
    }
    pub fn best_ask(&self) -> Option<&Level> {
        self.asks.iter().min_by(|a, b| a.price.cmp(&b.price))
    }
    pub fn spread(&self) -> Option<Decimal> {
        Some(self.best_ask()?.price - self.best_bid()?.price)
    }
    /// Notional of every bid, not only the top level.
    pub fn bid_depth_usd(&self) -> Decimal {
        self.bids.iter().map(|level| level.price * level.size).sum()
    }

    /// Average ask paid to buy `shares`, walking from the best ask outward.
    /// None when the visible book cannot fill the size.
    pub fn ask_vwap(&self, shares: Decimal) -> Option<Decimal> {
        if shares <= zero() {
            return None;
        }
        let mut left = shares;
        let mut cost = zero();
        let mut levels = self.asks.clone();
        levels.sort_by(|a, b| a.price.cmp(&b.price));
        for level in levels {
            if level.size <= zero() || level.price <= zero() {
                continue;
            }
            let take = min_d(left, level.size);
            cost += take * level.price;
            left -= take;
            if left <= dec("0.0000001") {
                return Some(cost / shares);
            }
        }
        None
    }

    pub fn microprice(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        let denom = bid.size + ask.size;
        if denom <= zero() {
            return Some((bid.price + ask.price) / Decimal::from(2));
        }
        Some((bid.price * ask.size + ask.price * bid.size) / denom)
    }
    pub fn valid(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => b.price > zero() && a.price > b.price && a.price < one(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Print {
    pub id: String,
    pub leg: Leg,
    pub price: Decimal,
    pub size: Decimal,
    pub ts: i64,
    /// Taker side from the public tape. Missing means the print cannot confirm a maker fill.
    #[serde(default)]
    pub aggressor: Aggressor,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarketSnap {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_token: String,
    pub no_token: String,
    pub yes: Book,
    pub no: Book,
    pub trades: Vec<Print>,
    pub data_ok: bool,
    pub book_ts: i64,
    pub jump: Decimal,
    pub volatility: Decimal,
    pub liquidity_usd: Decimal,
    pub neg_risk: bool,
    pub closed: bool,
    pub resolved: bool,
    pub end_ts: i64,
    pub tags: Vec<String>,
    pub binary: bool,
    pub signed_flow: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Capital {
    pub bankroll: Decimal,
    pub available: Decimal,
    pub reserved: Decimal,
    pub invested: Decimal,
    pub realized: Decimal,
}

impl Capital {
    pub fn funded(bankroll: Decimal) -> Self {
        Self {
            bankroll,
            available: bankroll,
            reserved: zero(),
            invested: zero(),
            realized: zero(),
        }
    }

    pub fn identity_ok(&self) -> bool {
        let left = self.bankroll + self.realized;
        let right = self.available + self.reserved + self.invested;
        (left - right).abs() <= dec("0.0000001")
    }

    pub fn equity(&self) -> Decimal {
        self.available + self.reserved + self.invested
    }

    pub fn deployed(&self) -> Decimal {
        self.reserved + self.invested
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Inventory {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub realized: Decimal,
    pub unpaired_since: Option<i64>,
    pub merged_shares: Decimal,
}

impl Inventory {
    pub fn new(condition_id: &str, event_group: &str, title: &str) -> Self {
        Self {
            condition_id: condition_id.into(),
            event_group: event_group.into(),
            title: title.into(),
            yes_shares: zero(),
            no_shares: zero(),
            yes_cost: zero(),
            no_cost: zero(),
            realized: zero(),
            unpaired_since: None,
            merged_shares: zero(),
        }
    }

    pub fn shares(&self, leg: Leg) -> Decimal {
        match leg {
            Leg::Yes => self.yes_shares,
            Leg::No => self.no_shares,
        }
    }

    pub fn cost(&self, leg: Leg) -> Decimal {
        match leg {
            Leg::Yes => self.yes_cost,
            Leg::No => self.no_cost,
        }
    }

    pub fn avg(&self, leg: Leg) -> Decimal {
        let sh = self.shares(leg);
        if sh <= zero() { zero() } else { self.cost(leg) / sh }
    }

    pub fn paired(&self) -> Decimal {
        min_d(self.yes_shares, self.no_shares)
    }

    pub fn unpaired(&self, leg: Leg) -> Decimal {
        (self.shares(leg) - self.paired()).max(zero())
    }

    pub fn unpaired_cost(&self) -> Decimal {
        self.unpaired(Leg::Yes) * self.avg(Leg::Yes) + self.unpaired(Leg::No) * self.avg(Leg::No)
    }

    pub fn pair_cost(&self) -> Option<Decimal> {
        if self.yes_shares <= zero() || self.no_shares <= zero() {
            None
        } else {
            Some(self.avg(Leg::Yes) + self.avg(Leg::No))
        }
    }

    fn add(&mut self, leg: Leg, shares: Decimal, cost: Decimal, now: i64) {
        match leg {
            Leg::Yes => {
                self.yes_shares += shares;
                self.yes_cost += cost;
            }
            Leg::No => {
                self.no_shares += shares;
                self.no_cost += cost;
            }
        }
        self.touch_unpaired(now);
    }

    fn touch_unpaired(&mut self, now: i64) {
        let unpaired = self.unpaired(Leg::Yes) + self.unpaired(Leg::No);
        if unpaired <= dec("0.0000001") {
            self.unpaired_since = None;
        } else if self.unpaired_since.is_none() {
            self.unpaired_since = Some(now);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RestingOrder {
    pub id: String,
    pub condition_id: String,
    pub leg: Leg,
    pub limit: Decimal,
    pub original_shares: Decimal,
    pub filled_shares: Decimal,
    pub reserved_usd: Decimal,
    pub status: OrderStatus,
    pub placed_ts: i64,
    pub cancel_effective_ts: Option<i64>,
    pub queue_ahead: Option<Decimal>,
    pub queue_estimated: bool,
}

impl RestingOrder {
    pub fn remaining(&self) -> Decimal {
        (self.original_shares - self.filled_shares).max(zero())
    }
    pub fn live(&self) -> bool {
        matches!(self.status, OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending)
            && self.remaining() > zero()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FillRecord {
    pub id: String,
    pub order_id: String,
    pub condition_id: String,
    pub leg: Leg,
    pub price: Decimal,
    pub shares: Decimal,
    pub notional: Decimal,
    pub fee: Decimal,
    pub quality: FillQuality,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MergeRecord {
    pub id: String,
    pub condition_id: String,
    pub shares: Decimal,
    pub yes_cost: Decimal,
    pub no_cost: Decimal,
    pub collateral: Decimal,
    pub pnl: Decimal,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct GdsmStats {
    #[serde(default)]
    pub refusals: BTreeMap<String, u64>,
    #[serde(default)]
    pub cancelled: u64,
    #[serde(default)]
    pub second_leg_secs: Vec<i64>,
    #[serde(default)]
    pub max_unpaired_usd: Decimal,
    #[serde(default)]
    pub markets_paired: u64,
    #[serde(default)]
    pub markets_one_sided: u64,
    #[serde(default)]
    pub merge_shares: Decimal,
    #[serde(default)]
    pub merge_cost: Decimal,
    #[serde(default)]
    pub merge_pnl: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EngineState {
    pub capital: Capital,
    pub markets: BTreeMap<String, Inventory>,
    pub orders: Vec<RestingOrder>,
    pub fills: Vec<FillRecord>,
    pub merges: Vec<MergeRecord>,
    pub fill_keys: BTreeSet<String>,
    pub merge_keys: BTreeSet<String>,
    pub settle_keys: BTreeSet<String>,
    pub regime: Regime,
    pub peak_equity: Decimal,
    pub max_drawdown: Decimal,
    #[serde(default)]
    pub stats: GdsmStats,
    pub seq: u64,
    /// Last observed YES microprice, used by the live tick to measure a real jump.
    #[serde(default)]
    pub last_yes_mid: BTreeMap<String, Decimal>,
    /// UTC day number (`now / 86400`) of `day_realized_base`.
    #[serde(default)]
    pub day_stamp: i64,
    #[serde(default)]
    pub day_realized_base: Decimal,
}

impl EngineState {
    pub fn new(bankroll: Decimal) -> Self {
        Self {
            capital: Capital::funded(bankroll),
            markets: BTreeMap::new(),
            orders: vec![],
            fills: vec![],
            merges: vec![],
            fill_keys: BTreeSet::new(),
            merge_keys: BTreeSet::new(),
            settle_keys: BTreeSet::new(),
            regime: Regime::Quiet,
            peak_equity: bankroll,
            max_drawdown: zero(),
            stats: GdsmStats::default(),
            seq: 0,
            last_yes_mid: BTreeMap::new(),
            day_stamp: 0,
            day_realized_base: zero(),
        }
    }

    /// Paper value of shares that could merge, using fill averages. Not a mid mark.
    pub fn unrealized_pair_pnl(&self, cfg: &GdsmConfig) -> Decimal {
        self.markets.values().map(|market| {
            let shares = market.paired();
            if shares <= zero() {
                return zero();
            }
            let edge = one() - market.avg(Leg::Yes) - market.avg(Leg::No) - friction(cfg, market.avg(Leg::Yes), market.avg(Leg::No));
            shares * edge
        }).sum()
    }

    pub fn note_equity(&mut self) {
        let eq = self.capital.equity();
        if eq > self.peak_equity {
            self.peak_equity = eq;
        }
        let dd = self.peak_equity - eq;
        if dd > self.max_drawdown {
            self.max_drawdown = dd;
        }
    }

    pub fn unpaired_total(&self) -> Decimal {
        self.markets.values().map(|m| m.unpaired_cost()).sum()
    }

    pub fn group_unpaired(&self, group: &str) -> Decimal {
        self.markets
            .values()
            .filter(|m| m.event_group == group)
            .map(|m| m.unpaired_cost())
            .sum()
    }

    pub fn pending_usd(&self, condition: &str) -> Decimal {
        self.orders
            .iter()
            .filter(|o| o.live() && o.condition_id == condition)
            .map(|o| o.reserved_usd)
            .sum()
    }

    pub fn group_pending(&self, group: &str) -> Decimal {
        self.orders
            .iter()
            .filter(|o| o.live())
            .filter(|o| {
                self.markets
                    .get(&o.condition_id)
                    .map(|m| m.event_group == group)
                    .unwrap_or(false)
            })
            .map(|o| o.reserved_usd)
            .sum()
    }
}

#[derive(Clone, Debug)]
pub struct StepInput<'a> {
    pub now: i64,
    pub mode: QuoteMode,
    pub sim: SimMode,
    pub config: &'a GdsmConfig,
    pub snaps: &'a [MarketSnap],
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StepReport {
    pub regime: Regime,
    pub new_fills: Vec<FillRecord>,
    pub new_merges: Vec<MergeRecord>,
    pub placed: Vec<String>,
    pub cancelled: Vec<String>,
    pub notes: Vec<String>,
}

pub fn screen_meta(
    condition_id: &str,
    tags: &[String],
    neg_risk: bool,
    closed: bool,
    resolved: bool,
    binary: bool,
    end_ts: i64,
    cfg: &GdsmConfig,
    now: i64,
) -> Result<(), String> {
    if cfg.blocklist.iter().any(|c| c == condition_id) {
        return Err("blocklist".into());
    }
    if closed || resolved {
        return Err("closed or resolved".into());
    }
    if neg_risk {
        return Err("neg risk is excluded".into());
    }
    if !binary {
        return Err("only binary yes/no".into());
    }
        let allowed = cfg.allowlist.iter().any(|c| c == condition_id);
    if !allowed && !cfg.all_binary {
        let tagset: BTreeSet<_> = tags.iter().map(|t| t.to_ascii_lowercase()).collect();
        let election = tagset.iter().any(|t| t.contains("election"));
        let wanted: BTreeSet<_> = cfg.categories.iter().map(|t| t.to_ascii_lowercase()).collect();
        let tagged = tagset.iter().any(|t| {
            wanted.iter().any(|w| t.contains(w.as_str()) || w.contains(t.as_str()))
        });
        if !tagged && !(election && cfg.include_elections) {
            return Err(if election { "elections disabled" } else { "category not selected" }.into());
        }
    }
    let days = (end_ts - now) / 86400;
    if days < cfg.horizon_min_days || days > cfg.horizon_max_days {
        return Err("horizon outside 7-90 days".into());
    }
    Ok(())
}

pub fn screen_market(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> Result<(), String> {
    screen_meta(
        &snap.condition_id,
        &snap.tags,
        snap.neg_risk,
        snap.closed,
        snap.resolved,
        snap.binary,
        snap.end_ts,
        cfg,
        now,
    )?;
    if !snap.yes.valid() || !snap.no.valid() {
        return Err("unusable book".into());
    }
    if snap.liquidity_usd < cfg.min_liquidity_usd {
        return Err("liquidity".into());
    }
    if snap.volatility > cfg.max_volatility {
        return Err("volatility".into());
    }
    for book in [&snap.yes, &snap.no] {
        let spread = book.spread().ok_or("spread")?;
        if spread > cfg.max_spread {
            return Err("spread".into());
        }
        if book.bid_depth_usd() < cfg.min_depth_usd {
            return Err("depth".into());
        }
    }
    if !snap.data_ok || now - snap.book_ts > cfg.book_stale_secs {
        return Err("stale book".into());
    }
    Ok(())
}

fn fee_on(notional: Decimal, bps: i32) -> Decimal {
    notional * Decimal::from(bps) / Decimal::from(10_000)
}

fn friction(cfg: &GdsmConfig, yes_px: Decimal, no_px: Decimal) -> Decimal {
    let gross = yes_px + no_px;
    fee_on(gross, cfg.fee_bps) + fee_on(one(), cfg.capital_cost_bps) + cfg.merge_fee_per_share
}

fn pair_ok(cfg: &GdsmConfig, yes_px: Decimal, no_px: Decimal) -> bool {
    let all_in = yes_px + no_px + friction(cfg, yes_px, no_px);
    all_in <= cfg.max_pair_cost && (one() - all_in) >= cfg.min_net_edge
}

pub fn step(state: &mut EngineState, input: StepInput<'_>) -> StepReport {
    let mut report = StepReport {
        regime: Regime::Quiet,
        new_fills: vec![],
        new_merges: vec![],
        placed: vec![],
        cancelled: vec![],
        notes: vec![],
    };
    let regime = detect_regime(state, input.config, input.now, input.snaps);
    state.regime = regime;
    report.regime = regime;

    if matches!(regime, Regime::Halted | Regime::Event) {
        cancel_all(state, input.now, input.config, &mut report);
    }
    apply_cancels(state, input.now);
    apply_trades(state, input.config, input.sim, input.snaps, &mut report);
    merge_ready(state, input.config, input.now, &mut report);
    let daily_stop = daily_loss_hit(state, input.config, input.now);
    if daily_stop {
        cancel_all(state, input.now, input.config, &mut report);
        report.notes.push("daily loss limit: no new quotes".into());
    }

    if matches!(regime, Regime::Halted | Regime::Event) || daily_stop {
        remember_mids(state, input.snaps);
        record_stats(state, &report, input.now);
        state.note_equity();
        debug_assert!(state.capital.identity_ok());
        return report;
    }

    for snap in input.snaps {
        if let Err(reason) = screen_market(snap, input.config, input.now) {
            report.notes.push(format!("{} skipped: {reason}", snap.condition_id));
            continue;
        }
        quote(state, input.mode, input.config, input.now, snap, regime, &mut report);
    }
    remember_mids(state, input.snaps);
    record_stats(state, &report, input.now);
    state.note_equity();
    debug_assert!(state.capital.identity_ok());
    report
}

fn record_stats(state: &mut EngineState, report: &StepReport, now: i64) {
    state.stats.cancelled += report.cancelled.len() as u64;
    for note in &report.notes {
        let key = bucket_note(note);
        *state.stats.refusals.entry(key).or_insert(0) += 1;
    }
    let locked = state.unpaired_total();
    if locked > state.stats.max_unpaired_usd {
        state.stats.max_unpaired_usd = locked;
    }
    let mut paired = 0u64;
    let mut one_sided = 0u64;
    for market in state.markets.values() {
        let yes = market.yes_shares > zero();
        let no = market.no_shares > zero();
        if (yes && no) || market.merged_shares > zero() {
            paired += 1;
        }
        if yes ^ no {
            one_sided += 1;
        }
    }
    state.stats.markets_paired = paired;
    state.stats.markets_one_sided = one_sided;
    let _ = now;
}

fn bucket_note(note: &str) -> String {
    const KEYS: &[&str] = &[
        "tick rounding erased the edge",
        "ask depth short of the clip",
        "executable ask for the clip breaks the pair limit",
        "daily loss",
        "second leg not placed",
        "second leg limit",
        "max open orders",
        "max concurrent markets",
        "skipped: depth",
        "skipped: spread",
        "skipped: stale",
        "capital limit",
        "unpaired",
    ];
    KEYS.iter().find(|key| note.contains(**key)).map(|key| (*key).to_string()).unwrap_or_else(|| "other".into())
}

fn remember_mids(state: &mut EngineState, snaps: &[MarketSnap]) {
    for snap in snaps {
        if let Some(mid) = snap.yes.microprice() {
            state.last_yes_mid.insert(snap.condition_id.clone(), mid);
        }
    }
}

fn detect_regime(state: &EngineState, cfg: &GdsmConfig, now: i64, snaps: &[MarketSnap]) -> Regime {
    if snaps.iter().any(|s| !s.data_ok || now - s.book_ts > cfg.book_stale_secs) {
        return Regime::Halted;
    }
    if snaps.iter().any(|s| s.jump.abs() >= cfg.event_jump) {
        return Regime::Event;
    }
    let timed_out = state.markets.values().any(|m| {
        m.unpaired_since
            .map(|t| now - t >= cfg.second_leg_timeout_secs && m.unpaired_cost() > zero())
            .unwrap_or(false)
    });
    let cap = state.unpaired_total() >= cfg.max_unpaired_total_usd - dec("0.01");
    if timed_out || cap {
        return Regime::ReduceOnly;
    }
    if snaps.iter().any(|s| s.volatility >= cfg.trend_volatility) {
        return Regime::Trending;
    }
    Regime::Quiet
}

fn cancel_all(state: &mut EngineState, now: i64, cfg: &GdsmConfig, report: &mut StepReport) {
    for order in &mut state.orders {
        if order.live() && order.status != OrderStatus::CancelPending {
            order.status = OrderStatus::CancelPending;
            order.cancel_effective_ts = Some(now + cfg.cancel_delay_secs);
            report.cancelled.push(order.id.clone());
        }
    }
}

fn apply_cancels(state: &mut EngineState, now: i64) {
    let mut release = zero();
    for order in &mut state.orders {
        if order.status == OrderStatus::CancelPending && order.cancel_effective_ts.unwrap_or(i64::MAX) <= now {
            release += order.reserved_usd;
            order.reserved_usd = zero();
            order.status = OrderStatus::Cancelled;
        }
    }
    state.capital.reserved = (state.capital.reserved - release).max(zero());
    state.capital.available += release;
}

fn apply_trades(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    sim: SimMode,
    snaps: &[MarketSnap],
    report: &mut StepReport,
) {
    let mut seen = state.fill_keys.clone();
    let mut produced: Vec<(Decimal, FillRecord, String, String)> = Vec::new();
    for snap in snaps {
        if !snap.data_ok {
            continue;
        }
        for print in &snap.trades {
            // One print is a single traded size. Later orders on the same leg
            // only see what earlier live orders have not already taken.
            let mut left = print.size;
            for order in state.orders.iter_mut() {
                if !order.live() || order.condition_id != snap.condition_id || order.leg != print.leg {
                    continue;
                }
                let key = format!("{}:{}", print.id, order.id);
                if seen.contains(&key) {
                    continue;
                }
                if print.ts < order.placed_ts {
                    seen.insert(key);
                    continue;
                }
                if order.cancel_effective_ts.is_some_and(|t| print.ts >= t) {
                    seen.insert(key);
                    continue;
                }
                if print.aggressor == Aggressor::Buy {
                    seen.insert(key);
                    continue;
                }
                if pair_price_breaks(&state.markets, order, print.price, cfg) {
                    report.notes.push(format!(
                        "{} rejected fill at {}: actual purchase breaks the pair limit",
                        order.condition_id, print.price
                    ));
                    seen.insert(key);
                    continue;
                }
                let (take, quality) = match (sim, print.aggressor) {
                    (SimMode::Conservative, Aggressor::Unknown) => {
                        report.notes.push(format!(
                            "{} ignored print {}: aggressor side is missing",
                            order.condition_id, print.id
                        ));
                        (zero(), FillQuality::EstimatedUnknownSide)
                    }
                    (_, aggressor) => {
                        if print.price < order.limit {
                            let quality = if aggressor == Aggressor::Sell {
                                FillQuality::ConfirmedThrough
                            } else {
                                FillQuality::EstimatedUnknownSide
                            };
                            (min_d(order.remaining(), left), quality)
                        } else if sim == SimMode::Optimistic && print.price == order.limit {
                            let ahead = order.queue_ahead.unwrap_or(zero());
                            let after_queue = (left - ahead).max(zero());
                            order.queue_estimated = true;
                            order.queue_ahead = Some((ahead - left).max(zero()));
                            let quality = if aggressor == Aggressor::Sell {
                                FillQuality::EstimatedQueue
                            } else {
                                FillQuality::EstimatedUnknownSide
                            };
                            (min_d(order.remaining(), after_queue), quality)
                        } else {
                            (zero(), FillQuality::ConfirmedThrough)
                        }
                    }
                };
                if take <= zero() {
                    seen.insert(key);
                    continue;
                }
                let notional = take * print.price;
                let fee = fee_on(notional, cfg.fee_bps);
                let cost = notional + fee;
                if cost > order.reserved_usd + dec("0.0000001") {
                    continue;
                }
                order.filled_shares += take;
                order.reserved_usd -= cost;
                let leftover = if order.remaining() <= dec("0.0000001") {
                    let left = order.reserved_usd;
                    order.reserved_usd = zero();
                    order.status = OrderStatus::Filled;
                    left
                } else {
                    order.status = OrderStatus::Partial;
                    zero()
                };
                state.seq += 1;
                let rec = FillRecord {
                    id: format!("fill-{}", state.seq),
                    order_id: order.id.clone(),
                    condition_id: snap.condition_id.clone(),
                    leg: order.leg,
                    price: print.price,
                    shares: take,
                    notional,
                    fee,
                    quality,
                    ts: print.ts,
                };
                seen.insert(key.clone());
                left -= take;
                produced.push((leftover, rec, snap.event_group.clone(), key));
            }
        }
    }
    for (leftover, rec, group, key) in produced {
        state.capital.reserved = (state.capital.reserved - rec.notional - rec.fee - leftover).max(zero());
        state.capital.invested += rec.notional;
        state.capital.available += leftover;
        state.capital.realized -= rec.fee;
        let title = snaps
            .iter()
            .find(|s| s.condition_id == rec.condition_id)
            .map(|s| s.title.clone())
            .unwrap_or_default();
        let inv = state
            .markets
            .entry(rec.condition_id.clone())
            .or_insert_with(|| Inventory::new(&rec.condition_id, &group, &title));
        let other_before = inv.shares(rec.leg.other());
        let since = inv.unpaired_since;
        inv.add(rec.leg, rec.shares, rec.notional, rec.ts);
        if other_before <= zero() && inv.shares(rec.leg) > zero() && inv.shares(rec.leg.other()) > zero() {
            if let Some(started) = since {
                state.stats.second_leg_secs.push((rec.ts - started).max(0));
            }
        }
        state.fill_keys.insert(key);
        report.new_fills.push(rec.clone());
        state.fills.push(rec);
    }
    state.fill_keys.extend(seen);
}

fn merge_ready(state: &mut EngineState, cfg: &GdsmConfig, now: i64, report: &mut StepReport) {
    let ids: Vec<String> = state.markets.keys().cloned().collect();
    for id in ids {
        if let Some(rec) = merge_market(state, cfg, &id, now) {
            report.new_merges.push(rec);
        }
    }
}

fn merge_market(state: &mut EngineState, cfg: &GdsmConfig, condition: &str, now: i64) -> Option<MergeRecord> {
    let inv = state.markets.get(condition)?;
    let shares = inv.paired();
    if shares <= dec("0.0000001") {
        return None;
    }
    let next_merged = inv.merged_shares + shares;
    let key = format!("merge:{condition}:{next_merged}");
    if state.merge_keys.contains(&key) {
        return None;
    }
    let yes_avg = inv.avg(Leg::Yes);
    let no_avg = inv.avg(Leg::No);
    if !pair_ok(cfg, yes_avg, no_avg) {
        return None;
    }
    let yes_cost = shares * yes_avg;
    let no_cost = shares * no_avg;
    let collateral = shares * (one() - cfg.merge_fee_per_share);
    let pnl = collateral - yes_cost - no_cost;
    let inv = state.markets.get_mut(condition)?;
    inv.yes_shares -= shares;
    inv.no_shares -= shares;
    inv.yes_cost = (inv.yes_cost - yes_cost).max(zero());
    inv.no_cost = (inv.no_cost - no_cost).max(zero());
    inv.merged_shares = next_merged;
    inv.realized += pnl;
    inv.touch_unpaired(now);
    state.capital.invested = (state.capital.invested - yes_cost - no_cost).max(zero());
    state.capital.available += collateral;
    state.capital.realized += pnl;
    state.stats.merge_shares += shares;
    state.stats.merge_cost += yes_cost + no_cost;
    state.stats.merge_pnl += pnl;
    state.merge_keys.insert(key.clone());
    state.seq += 1;
    let rec = MergeRecord {
        id: key,
        condition_id: condition.into(),
        shares,
        yes_cost,
        no_cost,
        collateral,
        pnl,
        ts: now,
    };
    state.merges.push(rec.clone());
    Some(rec)
}

pub fn settle(state: &mut EngineState, condition: &str, winner: Leg, now: i64) -> Result<Decimal, String> {
    let key = format!("settle:{condition}");
    if state.settle_keys.contains(&key) {
        return Ok(zero());
    }
    let Some(inv) = state.markets.get(condition).cloned() else {
        return Err("unknown market".into());
    };
    let mut payout = zero();
    let mut release = zero();
    for leg in [Leg::Yes, Leg::No] {
        let shares = inv.shares(leg);
        let cost = inv.cost(leg);
        let pay = if leg == winner { shares * one() } else { zero() };
        payout += pay;
        release += cost;
        let pnl = pay - cost;
        state.capital.realized += pnl;
    }
    state.capital.invested = (state.capital.invested - release).max(zero());
    state.capital.available += payout;
    if let Some(inv) = state.markets.get_mut(condition) {
        inv.yes_shares = zero();
        inv.no_shares = zero();
        inv.yes_cost = zero();
        inv.no_cost = zero();
        inv.unpaired_since = None;
        inv.realized += payout - release;
    }
    state.settle_keys.insert(key);
    state.note_equity();
    let _ = now;
    Ok(payout)
}

fn quote(
    state: &mut EngineState,
    mode: QuoteMode,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
) {
    let flow = (snap.signed_flow.abs() / dec("1000")).min(dec("0.01"));
    let yes_raw = post_only_bid(&snap.yes, regime, skew(state, snap, Leg::Yes, cfg), flow);
    let no_raw = post_only_bid(&snap.no, regime, skew(state, snap, Leg::No, cfg), flow);
    let yes_bid = yes_raw.and_then(|px| buy_on_tick(&snap.yes, px));
    let no_bid = no_raw.and_then(|px| buy_on_tick(&snap.no, px));
    let (Some(yes_bid), Some(no_bid)) = (yes_bid, no_bid) else {
        let reason = if yes_raw.is_some() && no_raw.is_some() {
            "tick rounding erased the edge"
        } else {
            "no post-only price"
        };
        report.notes.push(format!("{} {reason}", snap.condition_id));
        return;
    };
    let raw_pair = yes_raw.zip(no_raw).is_some_and(|(yes, no)| pair_ok(cfg, yes, no));
    let both = pair_ok(cfg, yes_bid, no_bid);
    if raw_pair && !both {
        report.notes.push(format!("{} tick rounding erased the edge", snap.condition_id));
    }
    let want_both = match mode {
        QuoteMode::Simultaneous => true,
        QuoteMode::Asymmetric | QuoteMode::Sequential => false,
        QuoteMode::Hybrid => both,
    };
    if want_both {
        if !both {
            report.notes.push(format!("{} simultaneous pair above limit", snap.condition_id));
            return;
        }
        place_leg(state, cfg, now, snap, Leg::Yes, yes_bid, regime, report);
        place_leg(state, cfg, now, snap, Leg::No, no_bid, regime, report);
        return;
    }
    // Asymmetric, or hybrid when a simultaneous pair is not available.
    let inv = state.markets.get(&snap.condition_id);
    let yes_sh = inv.map(|m| m.yes_shares).unwrap_or(zero());
    let no_sh = inv.map(|m| m.no_shares).unwrap_or(zero());
    if yes_sh <= zero() && no_sh <= zero() {
        if matches!(regime, Regime::ReduceOnly) {
            report.notes.push(format!("{} reduce-only, no new first leg", snap.condition_id));
            return;
        }
        let first = first_leg(snap);
        let px = if first == Leg::Yes { yes_bid } else { no_bid };
        place_leg(state, cfg, now, snap, first, px, regime, report);
        return;
    }
    let heavy = if yes_sh >= no_sh { Leg::Yes } else { Leg::No };
    let second = heavy.other();
    let own_avg = inv.map(|m| m.avg(heavy)).unwrap_or(zero());
    let px = if second == Leg::Yes { yes_bid } else { no_bid };
    let book = if second == Leg::Yes { &snap.yes } else { &snap.no };
    let Some(ask) = book.best_ask().map(|level| level.price) else {
        report.notes.push(format!("{} second leg has no ask", snap.condition_id));
        return;
    };
    let (yes_buy, no_buy) = match second {
        Leg::Yes => (ask, own_avg),
        Leg::No => (own_avg, ask),
    };
    if !pair_ok(cfg, yes_buy, no_buy) {
        report.notes.push(format!(
            "{} second leg not placed: ask {ask} is the buy price and breaks the pair limit; the bid is not a purchase",
            snap.condition_id
        ));
        return;
    }
    let (yes_limit, no_limit) = match second {
        Leg::Yes => (px, own_avg),
        Leg::No => (own_avg, px),
    };
    if !pair_ok(cfg, yes_limit, no_limit) {
        report.notes.push(format!(
            "{} second leg limit {px} plus the filled leg breaks the pair limit",
            snap.condition_id
        ));
        return;
    }
    let shares = (cfg.max_clip_usd / px).floor();
    match book.ask_vwap(shares) {
        None => {
            report.notes.push(format!("{} ask depth short of the clip", snap.condition_id));
            return;
        }
        Some(vwap) => {
            let (yes_exe, no_exe) = match second {
                Leg::Yes => (vwap, own_avg),
                Leg::No => (own_avg, vwap),
            };
            if !pair_ok(cfg, yes_exe, no_exe) {
                report.notes.push(format!(
                    "{} executable ask for the clip breaks the pair limit",
                    snap.condition_id
                ));
                return;
            }
        }
    }
    place_leg(state, cfg, now, snap, second, px, regime, report);
}

fn pair_price_breaks(
    markets: &BTreeMap<String, Inventory>,
    order: &RestingOrder,
    price: Decimal,
    cfg: &GdsmConfig,
) -> bool {
    let Some(inv) = markets.get(&order.condition_id) else {
        return false;
    };
    let other = order.leg.other();
    if inv.shares(other) <= zero() {
        return false;
    }
    let (yes, no) = match order.leg {
        Leg::Yes => (price, inv.avg(Leg::No)),
        Leg::No => (inv.avg(Leg::Yes), price),
    };
    !pair_ok(cfg, yes, no)
}

/// Buy limits round down to the token tick and must stay strictly below the ask.
pub fn buy_on_tick(book: &Book, price: Decimal) -> Option<Decimal> {
    let tick = if book.tick_size > zero() { book.tick_size } else { default_tick() };
    let px = (price / tick).floor() * tick;
    let ask = book.best_ask()?.price;
    if px <= zero() || px >= ask { None } else { Some(px) }
}

fn first_leg(snap: &MarketSnap) -> Leg {
    let yes = snap.yes.best_bid().map(|level| level.price).unwrap_or(one());
    let no = snap.no.best_bid().map(|level| level.price).unwrap_or(one());
    if yes < no { Leg::Yes } else if no < yes { Leg::No } else { Leg::Yes }
}

fn skew(state: &EngineState, snap: &MarketSnap, leg: Leg, cfg: &GdsmConfig) -> Decimal {
    let Some(inv) = state.markets.get(&snap.condition_id) else {
        return zero();
    };
    let excess = inv.unpaired(leg) * inv.avg(leg);
    if cfg.max_unpaired_per_market_usd <= zero() {
        return zero();
    }
    (excess / cfg.max_unpaired_per_market_usd).min(one())
}

fn post_only_bid(book: &Book, regime: Regime, skew_penalty: Decimal, flow_shade: Decimal) -> Option<Decimal> {
    let bid = book.best_bid()?.price;
    let ask = book.best_ask()?.price;
    if ask <= bid {
        return None;
    }
    let mut price = bid;
    if regime == Regime::Trending {
        price -= dec("0.01");
    }
    price -= skew_penalty * dec("0.02");
    price -= flow_shade;
    if price >= ask {
        price = ask - dec("0.01");
    }
    if price <= zero() || price >= ask {
        return None;
    }
    Some(price)
}

fn daily_loss_hit(state: &mut EngineState, cfg: &GdsmConfig, now: i64) -> bool {
    if cfg.max_daily_loss_usd <= zero() {
        return false;
    }
    let day = now.div_euclid(86_400);
    if state.day_stamp != day {
        state.day_stamp = day;
        state.day_realized_base = state.capital.realized;
    }
    state.capital.realized - state.day_realized_base <= -cfg.max_daily_loss_usd
}

fn place_leg(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    leg: Leg,
    limit: Decimal,
    regime: Regime,
    report: &mut StepReport,
) {
    if state.orders.iter().any(|o| o.live() && o.condition_id == snap.condition_id && o.leg == leg) {
        return;
    }
    if cfg.max_open_orders > 0 && state.orders.iter().filter(|o| o.live()).count() >= cfg.max_open_orders as usize {
        report.notes.push(format!("{} max open orders", snap.condition_id));
        return;
    }
    let already_here = state.markets.get(&snap.condition_id).is_some_and(|m| m.yes_shares > zero() || m.no_shares > zero())
        || state.orders.iter().any(|o| o.live() && o.condition_id == snap.condition_id);
    if cfg.max_concurrent_markets > 0 && !already_here {
        let active = state
            .markets
            .iter()
            .filter(|(id, m)| {
                m.yes_shares > zero()
                    || m.no_shares > zero()
                    || state.orders.iter().any(|o| o.live() && o.condition_id == **id)
            })
            .count();
        if active >= cfg.max_concurrent_markets as usize {
            report.notes.push(format!("{} max concurrent markets", snap.condition_id));
            return;
        }
    }
    let inv = state.markets.get(&snap.condition_id);
    if matches!(regime, Regime::ReduceOnly) {
        let heavy = inv.map(|m| m.unpaired(leg) > m.unpaired(leg.other())).unwrap_or(false);
        if heavy || inv.map(|m| m.shares(leg) >= m.shares(leg.other()) && m.shares(leg) > zero()).unwrap_or(false) {
            report.notes.push(format!("{} reduce-only blocks more {:?}", snap.condition_id, leg));
            return;
        }
    }
    let mut clip = cfg.max_clip_usd;
    if regime == Regime::Trending {
        clip /= Decimal::from(2);
    }
    clip = min_d(clip, cfg.max_clip_usd);
    if clip < cfg.min_clip_usd {
        clip = cfg.min_clip_usd;
    }
    let room_deploy = cfg.max_deployed_usd - state.capital.deployed();
    let room_cash = state.capital.available;
    clip = min_d(clip, min_d(room_deploy, room_cash));
    if clip + dec("0.0000001") < cfg.min_clip_usd {
        report.notes.push(format!("{} capital limit", snap.condition_id));
        return;
    }
    let shares = (clip / limit).floor();
    if shares <= zero() {
        return;
    }
    let notional = shares * limit;
    let fee = fee_on(notional, cfg.fee_bps);
    let reserve = notional + fee;
    let projected_unpaired = inv.map(|m| m.unpaired_cost()).unwrap_or(zero())
        + state.pending_usd(&snap.condition_id)
        + reserve;
    if projected_unpaired > cfg.max_unpaired_per_market_usd {
        report.notes.push(format!("{} unpaired market limit", snap.condition_id));
        return;
    }
    let pending_all: Decimal = state.orders.iter().filter(|o| o.live()).map(|o| o.reserved_usd).sum();
    if state.unpaired_total() + pending_all + reserve > cfg.max_unpaired_total_usd {
        report.notes.push(format!("{} unpaired total limit", snap.condition_id));
        return;
    }
    if state.group_unpaired(&snap.event_group) + state.group_pending(&snap.event_group) + reserve
        > cfg.max_event_group_unpaired_usd
    {
        report.notes.push(format!("{} event group limit", snap.event_group));
        return;
    }
    if state.capital.available < reserve || state.capital.deployed() + reserve > cfg.max_deployed_usd {
        report.notes.push(format!("{} insufficient collateral", snap.condition_id));
        return;
    }
    state.seq += 1;
    let id = format!("ord-{}-{}-{}", snap.condition_id, leg_tag(leg), state.seq);
    state.capital.available -= reserve;
    state.capital.reserved += reserve;
    let book = match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let queue_ahead = book.best_bid().map(|b| b.size);
    state.orders.push(RestingOrder {
        id: id.clone(),
        condition_id: snap.condition_id.clone(),
        leg,
        limit,
        original_shares: shares,
        filled_shares: zero(),
        reserved_usd: reserve,
        status: OrderStatus::Open,
        placed_ts: now,
        cancel_effective_ts: None,
        queue_ahead,
        queue_estimated: true,
    });
    report.placed.push(id);
    state.markets.entry(snap.condition_id.clone()).or_insert_with(|| {
        Inventory::new(&snap.condition_id, &snap.event_group, &snap.title)
    });
}

fn leg_tag(leg: Leg) -> &'static str {
    match leg {
        Leg::Yes => "yes",
        Leg::No => "no",
    }
}

pub fn release_orders(state: &mut EngineState) {
    let mut release = zero();
    for order in &mut state.orders {
        if order.live() {
            release += order.reserved_usd;
            order.reserved_usd = zero();
            order.status = OrderStatus::Cancelled;
        }
    }
    state.capital.reserved = (state.capital.reserved - release).max(zero());
    state.capital.available += release;
}

pub fn replay(
    mode: QuoteMode,
    sim: SimMode,
    cfg: &GdsmConfig,
    bankroll: Decimal,
    snaps_over_time: &[Vec<MarketSnap>],
    start_ts: i64,
) -> EngineState {
    let mut state = EngineState::new(bankroll);
    for (i, snaps) in snaps_over_time.iter().enumerate() {
        step(
            &mut state,
            StepInput {
                now: start_ts + i as i64,
                mode,
                sim,
                config: cfg,
                snaps,
            },
        );
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_small() -> GdsmConfig {
        let mut c = paper_10k();
        c.min_clip_usd = dec("10");
        c.max_clip_usd = dec("40");
        c.min_depth_usd = dec("10");
        c.min_liquidity_usd = dec("10");
        c.max_unpaired_per_market_usd = dec("80");
        c.max_unpaired_total_usd = dec("100");
        c.max_event_group_unpaired_usd = dec("100");
        c.max_deployed_usd = dec("200");
        c.reserve_ratio = dec("0.30");
        c.book_stale_secs = 30;
        c.second_leg_timeout_secs = 100;
        c
    }

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level { price: dec(bid), size: dec(bsz) }],
            asks: vec![Level { price: dec(ask), size: dec(asz) }],
            tick_size: dec("0.01"),
        }
    }

    fn snap(now: i64) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "iran".into(),
            title: "Ceasefire".into(),
            yes_token: "yes".into(),
            no_token: "no".into(),
            yes: book("0.40", "500", "0.43", "500"),
            no: book("0.52", "500", "0.55", "500"),
            trades: vec![],
            data_ok: true,
            book_ts: now,
            jump: zero(),
            volatility: dec("0.01"),
            liquidity_usd: dec("5000"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 20 * 86400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        }
    }

    fn sell(id: &str, leg: Leg, price: &str, size: &str, ts: i64) -> Print {
        sell_at(id, leg, dec(price), dec(size), ts)
    }

    fn sell_at(id: &str, leg: Leg, price: Decimal, size: Decimal, ts: i64) -> Print {
        Print { id: id.into(), leg, price, size, ts, aggressor: Aggressor::Sell }
    }

    fn run(mode: QuoteMode, sim: SimMode, snaps: Vec<MarketSnap>, now: i64, cfg: &GdsmConfig) -> (EngineState, StepReport) {
        let mut state = EngineState::new(dec("10000"));
        let report = step(
            &mut state,
            StepInput { now, mode, sim, config: cfg, snaps: &snaps },
        );
        (state, report)
    }

    #[test]
    fn both_legs_fill_and_merge() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, placed) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(placed.placed.len(), 2);
        let mut s2 = snap(now + 5);
        s2.trades = vec![
            sell("t-yes", Leg::Yes, "0.39", "1000", now + 4),
            sell("t-no", Leg::No, "0.51", "1000", now + 4),
        ];
        s2.book_ts = now + 5;
        let report = step(&mut state, StepInput { now: now + 5, mode: QuoteMode::Simultaneous, sim: SimMode::Conservative, config: &cfg, snaps: &[s2] });
        assert_eq!(report.new_fills.len(), 2);
        assert_eq!(report.new_merges.len(), 1);
        let m = &report.new_merges[0];
        assert!(m.pnl > zero());
        assert!(state.capital.identity_ok());
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.paired(), zero());
        assert!(inv.merged_shares > zero());
    }

    #[test]
    fn fee_is_charged_once_and_identity_holds() {
        let mut cfg = cfg_small();
        cfg.fee_bps = 100;
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let limit = state.orders[0].limit;
        let leg = state.orders[0].leg;
        let mut s2 = snap(now + 3);
        s2.book_ts = now + 3;
        s2.trades = vec![sell_at("fee", leg, limit - dec("0.01"), dec("1000"), now + 2)];
        let report = step(
            &mut state,
            StepInput {
                now: now + 3,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[s2],
            },
        );
        assert_eq!(report.new_fills.len(), 1);
        assert!(report.new_fills[0].fee > zero());
        assert!(state.capital.realized < zero());
        assert!(state.capital.identity_ok());
        let again = step(
            &mut state,
            StepInput {
                now: now + 4,
                mode: QuoteMode::Asymmetric,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap(now + 4)],
            },
        );
        assert!(again.new_fills.is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn first_leg_only_stays_unpaired() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 1);
        let leg = state.orders[0].leg;
        let mut s2 = snap(now + 3);
        s2.book_ts = now + 3;
        s2.trades = vec![sell_at("only", leg, state.orders[0].limit - dec("0.01"), dec("1000"), now + 2)];
        let report = step(&mut state, StepInput { now: now + 3, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[s2] });
        assert_eq!(report.new_fills.len(), 1);
        assert!(report.new_merges.is_empty());
        let inv = state.markets.get("c1").unwrap();
        assert!(inv.unpaired(leg) > zero());
        assert_eq!(inv.paired(), zero());
    }

    #[test]
    fn partial_fills_merge_only_the_overlap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let yes = state.orders.iter().find(|o| o.leg == Leg::Yes).unwrap().limit;
        let no = state.orders.iter().find(|o| o.leg == Leg::No).unwrap().limit;
        let mut s2 = snap(now + 2);
        s2.book_ts = now + 2;
        s2.trades = vec![
            sell_at("py", Leg::Yes, yes - dec("0.01"), dec("10"), now + 1),
            sell_at("pn", Leg::No, no - dec("0.01"), dec("4"), now + 1),
        ];
        let report = step(&mut state, StepInput { now: now + 2, mode: QuoteMode::Simultaneous, sim: SimMode::Conservative, config: &cfg, snaps: &[s2] });
        assert_eq!(report.new_merges.len(), 1);
        assert_eq!(report.new_merges[0].shares, dec("4"));
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.unpaired(Leg::Yes), dec("6"));
        assert_eq!(inv.unpaired(Leg::No), zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn yes_heavier_and_no_heavier() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("100"), dec("40"), now);
        inv.add(Leg::No, dec("60"), dec("30"), now);
        state.capital.available -= dec("70");
        state.capital.invested += dec("70");
        state.markets.insert("c1".into(), inv);
        assert_eq!(state.markets["c1"].paired(), dec("60"));
        assert_eq!(state.markets["c1"].unpaired(Leg::Yes), dec("40"));
        let rec = merge_market(&mut state, &cfg, "c1", now).unwrap();
        assert_eq!(rec.shares, dec("60"));
        assert_eq!(state.markets["c1"].unpaired(Leg::Yes), dec("40"));
        assert_eq!(state.markets["c1"].yes_shares, dec("40"));
        assert_eq!(state.markets["c1"].no_shares, zero());

        let mut inv = Inventory::new("c2", "iran", "Other");
        inv.add(Leg::No, dec("80"), dec("40"), now);
        inv.add(Leg::Yes, dec("25"), dec("10"), now);
        state.markets.insert("c2".into(), inv);
        let rec = merge_market(&mut state, &cfg, "c2", now).unwrap();
        assert_eq!(rec.shares, dec("25"));
        assert_eq!(state.markets["c2"].unpaired(Leg::No), dec("55"));
    }

    #[test]
    fn merge_is_idempotent() {
        let cfg = cfg_small();
        let now = 10;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("5"), now);
        state.capital.available -= dec("9");
        state.capital.invested += dec("9");
        state.markets.insert("c1".into(), inv);
        let first = merge_market(&mut state, &cfg, "c1", now).unwrap();
        let again = merge_market(&mut state, &cfg, "c1", now);
        assert!(again.is_none());
        assert_eq!(state.merges.len(), 1);
        assert_eq!(state.capital.realized, first.pnl);
        let dup = state.merge_keys.clone();
        state.merge_keys = dup;
        assert!(merge_market(&mut state, &cfg, "c1", now).is_none());
    }

    #[test]
    fn insufficient_collateral_and_caps() {
        let mut cfg = cfg_small();
        cfg.min_clip_usd = dec("40");
        cfg.max_clip_usd = dec("40");
        cfg.max_deployed_usd = dec("30");
        let now = 1_000_000;
        let (state, report) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("capital")));
        assert_eq!(state.capital.available, dec("10000"));

        cfg.max_deployed_usd = dec("5000");
        cfg.max_unpaired_per_market_usd = dec("20");
        let (state, report) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("unpaired")));
        assert_eq!(state.capital.reserved, zero());
    }

    #[test]
    fn touch_does_not_fill_conservative_and_optimistic_is_estimated() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut conservative, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let limit = conservative.orders[0].limit;
        let leg = conservative.orders[0].leg;
        let mut s = snap(now + 2);
        s.book_ts = now + 2;
        s.trades = vec![sell_at("touch", leg, limit, dec("100"), now + 1)];
        let report = step(&mut conservative, StepInput { now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[s.clone()] });
        assert!(report.new_fills.is_empty());

        let (mut optimistic, _) = run(QuoteMode::Asymmetric, SimMode::Optimistic, vec![snap(now)], now, &cfg);
        optimistic.orders[0].queue_ahead = None;
        let report = step(&mut optimistic, StepInput { now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Optimistic, config: &cfg, snaps: &[s] });
        assert_eq!(report.new_fills.len(), 1);
        assert_eq!(report.new_fills[0].quality, FillQuality::EstimatedQueue);
    }

    #[test]
    fn jump_stale_and_data_loss_halt_quotes() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 2);
        let mut jumped = snap(now + 1);
        jumped.book_ts = now + 1;
        jumped.jump = dec("0.10");
        let report = step(&mut state, StepInput { now: now + 1, mode: QuoteMode::Simultaneous, sim: SimMode::Conservative, config: &cfg, snaps: &[jumped] });
        assert_eq!(report.regime, Regime::Event);
        assert!(!report.cancelled.is_empty());

        let mut stale = snap(now);
        stale.book_ts = now - 100;
        let (state, report) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![stale], now, &cfg);
        assert_eq!(report.regime, Regime::Halted);
        assert!(state.orders.iter().all(|o| !o.live() || o.status == OrderStatus::CancelPending));

        let mut dead = snap(now);
        dead.data_ok = false;
        let (_, report) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![dead], now, &cfg);
        assert_eq!(report.regime, Regime::Halted);
    }

    #[test]
    fn cancel_delay_allows_a_print_before_it_is_effective() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut jump = snap(now);
        jump.jump = dec("0.2");
        let report = step(&mut state, StepInput { now, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[jump] });
        assert_eq!(report.regime, Regime::Event);
        let mut during = snap(now + 1);
        during.book_ts = now + 1;
        during.trades = vec![sell_at("during", leg, limit - dec("0.01"), dec("1"), now + 1)];
        let report = step(&mut state, StepInput { now: now + 1, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[during] });
        assert_eq!(report.new_fills.len(), 1, "print before cancel delay still fills");
        let mut after = snap(now + 5);
        after.book_ts = now + 5;
        after.trades = vec![sell_at("after", leg, limit - dec("0.01"), dec("100"), now + 5)];
        let report = step(&mut state, StepInput { now: now + 5, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[after] });
        assert!(report.new_fills.is_empty());
    }

    #[test]
    fn restart_roundtrip_does_not_repeat_merge_or_settlement() {
        let cfg = cfg_small();
        let now = 50;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("10"), dec("4"), now);
        state.capital.available -= dec("8");
        state.capital.invested += dec("8");
        state.markets.insert("c1".into(), inv);
        merge_market(&mut state, &cfg, "c1", now).unwrap();
        let raw = serde_json::to_string(&state).unwrap();
        let mut restored: EngineState = serde_json::from_str(&raw).unwrap();
        assert!(merge_market(&mut restored, &cfg, "c1", now).is_none());
        let mut leftover = Inventory::new("c1", "g", "t");
        leftover.add(Leg::Yes, dec("3"), dec("1.5"), now);
        restored.markets.insert("c1".into(), leftover);
        restored.capital.invested += dec("1.5");
        restored.capital.available -= dec("1.5");
        let pay = settle(&mut restored, "c1", Leg::Yes, now).unwrap();
        assert_eq!(pay, dec("3"));
        let again = settle(&mut restored, "c1", Leg::Yes, now).unwrap();
        assert_eq!(again, zero());
        assert!(restored.capital.identity_ok());
    }

    #[test]
    fn settlement_after_merge_pays_only_the_leftover() {
        let cfg = cfg_small();
        let now = 20;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("4"), now);
        inv.add(Leg::No, dec("6"), dec("3"), now);
        state.capital.available -= dec("7");
        state.capital.invested += dec("7");
        state.markets.insert("c1".into(), inv);
        let merged = merge_market(&mut state, &cfg, "c1", now).unwrap();
        assert_eq!(merged.shares, dec("6"));
        let realized_after_merge = state.capital.realized;
        let pay = settle(&mut state, "c1", Leg::Yes, now).unwrap();
        assert_eq!(pay, dec("4"));
        assert!(state.capital.realized > realized_after_merge);
        assert_eq!(state.markets["c1"].yes_shares, zero());
        assert_eq!(settle(&mut state, "c1", Leg::Yes, now).unwrap(), zero());
    }

    #[test]
    fn correlated_group_blocks_the_second_market() {
        let mut cfg = cfg_small();
        cfg.max_event_group_unpaired_usd = dec("30");
        cfg.min_clip_usd = dec("20");
        cfg.max_clip_usd = dec("20");
        cfg.max_unpaired_per_market_usd = dec("100");
        cfg.max_unpaired_total_usd = dec("100");
        let now = 1_000_000;
        let a = snap(now);
        let mut b = snap(now);
        b.condition_id = "c2".into();
        b.title = "Second".into();
        let (state, report) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![a, b], now, &cfg);
        let placed_markets: BTreeSet<_> = state.orders.iter().map(|o| o.condition_id.clone()).collect();
        assert_eq!(placed_markets.len(), 1);
        assert!(report.notes.iter().any(|n| n.contains("event group")));
    }

    #[test]
    fn hybrid_uses_simultaneous_only_when_the_pair_is_cheap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (_, cheap) = run(QuoteMode::Hybrid, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(cheap.placed.len(), 2);
        let mut rich = snap(now);
        rich.no = book("0.70", "500", "0.73", "500");
        let (_, rich_report) = run(QuoteMode::Hybrid, SimMode::Conservative, vec![rich], now, &cfg);
        assert_eq!(rich_report.placed.len(), 1);
    }

    #[test]
    fn screen_rejects_sports_name_without_tag_neg_risk_and_elections() {
        let cfg = paper_10k();
        let now = 1_700_000_000;
        let mut sport = snap(now);
        sport.tags = vec!["sports".into()];
        sport.title = "Iran mentioned in a football title".into();
        assert!(screen_market(&sport, &cfg, now).is_err());
        let mut neg = snap(now);
        neg.neg_risk = true;
        assert!(screen_market(&neg, &cfg, now).unwrap_err().contains("neg risk"));
        let mut election = snap(now);
        election.tags = vec!["elections".into()];
        assert!(screen_market(&election, &cfg, now).is_err());
        let mut cfg_e = cfg.clone();
        cfg_e.include_elections = true;
        assert!(screen_market(&election, &cfg_e, now).is_ok());
    }

    #[test]
    fn same_trade_does_not_fill_twice() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut s = snap(now + 2);
        s.book_ts = now + 2;
        s.trades = vec![sell_at("once", leg, limit - dec("0.01"), dec("1000"), now + 1)];
        step(&mut state, StepInput { now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[s.clone()] });
        let shares = state.markets["c1"].shares(leg);
        let report = step(&mut state, StepInput { now: now + 3, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[s] });
        assert!(report.new_fills.is_empty());
        assert_eq!(state.markets["c1"].shares(leg), shares);
    }

    #[test]
    fn three_modes_on_the_same_tape_are_comparable() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let quiet = snap(now);
        let mut hit = snap(now + 5);
        hit.book_ts = now + 5;
        hit.trades = vec![
            sell("y", Leg::Yes, "0.39", "100", now + 4),
            sell("n", Leg::No, "0.51", "100", now + 4),
        ];
        let tape = vec![vec![quiet], vec![hit]];
        let sim = SimMode::Conservative;
        let a = replay(QuoteMode::Simultaneous, sim, &cfg, dec("10000"), &tape, now);
        let b = replay(QuoteMode::Asymmetric, sim, &cfg, dec("10000"), &tape, now);
        let c = replay(QuoteMode::Hybrid, sim, &cfg, dec("10000"), &tape, now);
        assert!(a.capital.identity_ok() && b.capital.identity_ok() && c.capital.identity_ok());
        assert!(!a.merges.is_empty());
        assert_eq!(a.merges.len(), c.merges.len());
        assert!(b.merges.len() <= a.merges.len());
    }

    #[test]
    fn tape_before_the_order_or_a_buy_aggressor_is_not_our_fill() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut buy = sell_at("buy", leg, limit - dec("0.02"), dec("50"), now + 1);
        buy.aggressor = Aggressor::Buy;
        let mut unknown = sell_at("unknown", leg, limit - dec("0.02"), dec("50"), now + 1);
        unknown.aggressor = Aggressor::Unknown;
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![
            sell_at("before", leg, limit - dec("0.02"), dec("50"), now - 10),
            buy,
            unknown,
        ];
        let report = step(&mut state, StepInput {
            now: now + 2,
            mode: QuoteMode::Asymmetric,
            sim: SimMode::Conservative,
            config: &cfg,
            snaps: &[frame],
        });
        assert!(report.new_fills.is_empty());
        let inv = state.markets.get("c1").unwrap();
        assert_eq!(inv.yes_shares, zero());
        assert_eq!(inv.no_shares, zero());
        assert!(state.capital.identity_ok());
        assert_eq!(state.capital.invested, zero());
    }

    #[test]
    fn conservative_and_optimistic_see_the_same_tape_differently() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (base, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = base.orders[0].leg;
        let limit = base.orders[0].limit;
        let mut buy = sell_at("buy", leg, limit - dec("0.02"), dec("20"), now + 1);
        buy.aggressor = Aggressor::Buy;
        let mut unknown = sell_at("unknown", leg, limit - dec("0.02"), dec("7"), now + 1);
        unknown.aggressor = Aggressor::Unknown;
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![
            sell_at("before", leg, limit - dec("0.02"), dec("20"), now - 3),
            buy,
            sell_at("through", leg, limit - dec("0.02"), dec("4"), now + 1),
            sell_at("touch", leg, limit, dec("1"), now + 1),
            unknown,
        ];
        let mut conservative = base.clone();
        let mut optimistic = base;
        optimistic.orders[0].queue_ahead = None;
        let c = step(&mut conservative, StepInput {
            now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[frame.clone()],
        });
        let o = step(&mut optimistic, StepInput {
            now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Optimistic, config: &cfg, snaps: &[frame],
        });
        assert_eq!(c.new_fills.len(), 1);
        assert_eq!(c.new_fills[0].quality, FillQuality::ConfirmedThrough);
        assert_eq!(c.new_fills[0].shares, dec("4"));
        let kinds: Vec<_> = o.new_fills.iter().map(|f| f.quality).collect();
        assert!(kinds.contains(&FillQuality::ConfirmedThrough));
        assert!(kinds.contains(&FillQuality::EstimatedQueue));
        assert!(kinds.contains(&FillQuality::EstimatedUnknownSide));
        assert!(o.new_fills.iter().all(|f| f.quality != FillQuality::ConfirmedThrough || f.shares == dec("4")));
        assert!(conservative.capital.identity_ok() && optimistic.capital.identity_ok());
    }

    #[test]
    fn bid_sum_does_not_buy_the_second_leg_when_the_ask_is_too_expensive() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut first = snap(now);
        first.yes = book("0.60", "500", "0.63", "500");
        first.no = book("0.64", "500", "0.67", "500");
        let (mut state, placed) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![first.clone()], now, &cfg);
        assert_eq!(placed.placed.len(), 1);
        assert_eq!(state.orders[0].leg, Leg::Yes);
        let limit = state.orders[0].limit;
        let mut hit = first;
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at("yes-fill", Leg::Yes, limit - dec("0.01"), dec("1000"), now + 1)];
        step(&mut state, StepInput {
            now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[hit],
        });
        let avg = state.markets["c1"].avg(Leg::Yes);
        let mut later = snap(now + 4);
        later.book_ts = now + 4;
        later.yes = book("0.58", "500", "0.61", "500");
        later.no = book("0.36", "500", "0.40", "500");
        let report = step(&mut state, StepInput {
            now: now + 4, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[later],
        });
        assert!(avg + dec("0.36") <= cfg.max_pair_cost);
        assert!(avg + dec("0.40") > cfg.max_pair_cost);
        assert!(report.notes.iter().any(|n| n.contains("bid is not a purchase")));
        assert!(state.orders.iter().all(|o| !o.live()));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn a_fill_below_the_bid_is_refused_when_it_breaks_the_pair_cap() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let mut state = EngineState::new(dec("10000"));
        let mut inv = Inventory::new("c1", "iran", "Ceasefire");
        inv.add(Leg::Yes, dec("10"), dec("7"), now);
        state.capital.available -= dec("7");
        state.capital.invested += dec("7");
        state.markets.insert("c1".into(), inv);
        let mut report = StepReport {
            regime: Regime::Quiet, new_fills: vec![], new_merges: vec![], placed: vec![], cancelled: vec![], notes: vec![],
        };
        place_leg(&mut state, &cfg, now, &snap(now), Leg::No, dec("0.40"), Regime::Quiet, &mut report);
        assert_eq!(report.placed.len(), 1);
        let mut frame = snap(now + 2);
        frame.book_ts = now + 2;
        frame.trades = vec![sell_at("too-dear", Leg::No, dec("0.39"), dec("100"), now + 1)];
        let out = step(&mut state, StepInput {
            now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[frame],
        });
        assert!(out.new_fills.is_empty());
        assert!(out.notes.iter().any(|n| n.contains("actual purchase breaks the pair limit")));
        assert_eq!(state.markets["c1"].no_shares, zero());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn merge_does_not_pay_when_fill_averages_exceed_the_cap() {
        let cfg = cfg_small();
        let now = 50;
        let mut state = EngineState::new(dec("1000"));
        let mut inv = Inventory::new("c1", "g", "t");
        inv.add(Leg::Yes, dec("10"), dec("6"), now);
        inv.add(Leg::No, dec("10"), dec("5"), now);
        state.capital.available -= dec("11");
        state.capital.invested += dec("11");
        state.markets.insert("c1".into(), inv);
        let cash = state.capital.available;
        assert!(merge_market(&mut state, &cfg, "c1", now).is_none());
        assert!(state.merges.is_empty());
        assert_eq!(state.capital.available, cash);
        assert_eq!(state.markets["c1"].yes_shares, dec("10"));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn restart_keeps_the_open_leg_and_does_not_repeat_merge() {
        let cfg = cfg_small();
        let now = 1_000_000;
        let (mut state, _) = run(QuoteMode::Asymmetric, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at("leg-1", leg, limit - dec("0.01"), dec("1000"), now + 1)];
        step(&mut state, StepInput {
            now: now + 2, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[hit.clone()],
        });
        let raw = serde_json::to_vec(&state).unwrap();
        let mut restored: EngineState = serde_json::from_slice(&raw).unwrap();
        assert_eq!(restored.markets["c1"].shares(leg), state.markets["c1"].shares(leg));
        assert!(restored.capital.identity_ok());
        let again = step(&mut restored, StepInput {
            now: now + 3, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[hit],
        });
        assert!(again.new_fills.is_empty());
        if restored.orders.iter().all(|o| !o.live()) {
            let mut second = snap(now + 5);
            second.book_ts = now + 5;
            let quote = step(&mut restored, StepInput {
                now: now + 5, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[second],
            });
            assert_eq!(quote.placed.len(), 1);
        }
        let other = restored.orders.iter().find(|o| o.live()).unwrap().clone();
        let mut second = snap(now + 8);
        second.book_ts = now + 8;
        second.trades = vec![sell_at("leg-2", other.leg, other.limit - dec("0.01"), dec("1000"), other.placed_ts)];
        let merged = step(&mut restored, StepInput {
            now: now + 8, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[second.clone()],
        });
        assert_eq!(merged.new_merges.len(), 1);
        let after = serde_json::to_vec(&restored).unwrap();
        let mut again_state: EngineState = serde_json::from_slice(&after).unwrap();
        let replay = step(&mut again_state, StepInput {
            now: now + 7, mode: QuoteMode::Asymmetric, sim: SimMode::Conservative, config: &cfg, snaps: &[second],
        });
        assert!(replay.new_merges.is_empty());
        assert_eq!(again_state.merges.len(), 1);
        assert!(again_state.capital.identity_ok());
    }

    #[test]
    fn sequential_buys_one_leg_until_the_ask_clears() {
        let cfg = cfg_small();
        let now = 1_800_000_000;
        let (state, report) = run(QuoteMode::Sequential, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(report.placed.len(), 1);
        assert!(state.capital.identity_ok());
        assert!(state.orders.iter().filter(|o| o.live()).count() == 1);
    }

    #[test]
    fn all_binary_does_not_require_a_geopolitics_tag() {
        let mut cfg = paper_10k();
        cfg.all_binary = true;
        let now = 1_800_000_000;
        let err = screen_meta("c", &["sports".into()], false, false, false, true, now + 20 * 86400, &cfg, now);
        assert!(err.is_ok());
        cfg.all_binary = false;
        assert!(screen_meta("c", &["sports".into()], false, false, false, true, now + 20 * 86400, &cfg, now).is_err());
    }

    #[test]
    fn open_order_cap_stops_the_second_leg() {
        let mut cfg = cfg_small();
        cfg.max_open_orders = 1;
        let now = 1_800_000_000;
        let (state, report) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![snap(now)], now, &cfg);
        assert_eq!(state.orders.iter().filter(|o| o.live()).count(), 1);
        assert!(report.notes.iter().any(|n| n.contains("max open orders")));
    }

    #[test]
    fn daily_loss_cancels_new_quotes_without_breaking_cash() {
        let mut cfg = cfg_small();
        cfg.max_daily_loss_usd = dec("1");
        let now: i64 = 1_800_000_000;
        let mut state = EngineState::new(dec("10000"));
        state.capital.realized = dec("-2");
        state.capital.available = dec("9998");
        state.day_stamp = now.div_euclid(86_400);
        state.day_realized_base = zero();
        let report = step(&mut state, StepInput {
            now, mode: QuoteMode::Hybrid, sim: SimMode::Conservative, config: &cfg, snaps: &[snap(now)],
        });
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("daily loss")));
        assert!(state.orders.iter().all(|o| !o.live()));
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn buy_rounds_down_to_the_tick_and_stays_below_the_ask() {
        let mut book = book("0.03", "100", "0.04", "100");
        book.tick_size = dec("0.01");
        assert_eq!(buy_on_tick(&book, dec("0.037")), Some(dec("0.03")));
        book.tick_size = dec("0.001");
        assert_eq!(buy_on_tick(&book, dec("0.0376")), Some(dec("0.037")));
        book.tick_size = dec("0.01");
        assert_eq!(buy_on_tick(&book, dec("0.04")), None);
        assert_eq!(buy_on_tick(&book, dec("0.009")), None);
    }

    #[test]
    fn tick_rounding_that_kills_the_edge_does_not_quote() {
        let mut cfg = cfg_small();
        cfg.max_pair_cost = dec("0.97");
        cfg.min_net_edge = dec("0.01");
        let now = 1_800_000_000;
        let mut frame = snap(now);
        frame.yes = book("0.006", "2000", "0.04", "2000");
        frame.yes.tick_size = dec("0.01");
        frame.no = book("0.006", "2000", "0.04", "2000");
        frame.no.tick_size = dec("0.01");
        let (_state, report) = run(QuoteMode::Simultaneous, SimMode::Conservative, vec![frame], now, &cfg);
        assert!(report.placed.is_empty());
        assert!(report.notes.iter().any(|n| n.contains("tick rounding erased the edge")));
    }

    #[test]
    fn depth_adds_every_bid_level() {
        let mut frame = snap(1_800_000_000);
        frame.yes.bids = vec![
            Level { price: dec("0.40"), size: dec("10") },
            Level { price: dec("0.39"), size: dec("200") },
        ];
        assert!(frame.yes.best_bid().unwrap().price * frame.yes.best_bid().unwrap().size < dec("50"));
        assert!(frame.yes.bid_depth_usd() > dec("50"));
    }

    #[test]
    fn thin_top_ask_does_not_price_the_whole_clip() {
        let mut cfg = cfg_small();
        cfg.max_clip_usd = dec("20");
        cfg.min_clip_usd = dec("10");
        let now = 1_800_000_000;
        let (mut state, _) = run(QuoteMode::Sequential, SimMode::Conservative, vec![snap(now)], now, &cfg);
        let leg = state.orders[0].leg;
        let limit = state.orders[0].limit;
        let mut hit = snap(now + 2);
        hit.book_ts = now + 2;
        hit.trades = vec![sell_at("leg-1", leg, limit - dec("0.01"), dec("1000"), now + 1)];
        let other = leg.other();
        let wide = if other == Leg::Yes { &mut hit.yes } else { &mut hit.no };
        wide.asks = vec![Level { price: dec("0.90"), size: dec("500") }];
        step(&mut state, StepInput {
            now: now + 2, mode: QuoteMode::Sequential, sim: SimMode::Conservative, config: &cfg, snaps: &[hit],
        });
        let mut later = snap(now + 4);
        later.book_ts = now + 4;
        let other = leg.other();
        let book = if other == Leg::Yes { &mut later.yes } else { &mut later.no };
        let top = book.asks[0].price;
        book.asks = vec![
            Level { price: top, size: dec("1") },
            Level { price: top + dec("0.15"), size: dec("500") },
        ];
        let report = step(&mut state, StepInput {
            now: now + 4, mode: QuoteMode::Sequential, sim: SimMode::Conservative, config: &cfg, snaps: &[later],
        });
        assert!(report.notes.iter().any(|n| n.contains("executable ask for the clip breaks the pair limit") || n.contains("ask depth short of the clip") || n.contains("second leg not placed")));
        assert!(state.orders.iter().all(|o| o.leg == leg || !o.live()));
    }

    #[test]
    fn first_leg_follows_the_bid_not_the_microprice() {
        let now = 1_800_000_000;
        let mut frame = snap(now);
        frame.yes = Book {
            bids: vec![Level { price: dec("0.42"), size: dec("30") }],
            asks: vec![Level { price: dec("0.43"), size: dec("500") }],
            tick_size: dec("0.01"),
        };
        frame.no = Book {
            bids: vec![Level { price: dec("0.40"), size: dec("500") }],
            asks: vec![Level { price: dec("0.46"), size: dec("30") }],
            tick_size: dec("0.01"),
        };
        let (state, _) = run(QuoteMode::Sequential, SimMode::Conservative, vec![frame], now, &cfg_small());
        assert_eq!(state.orders[0].leg, Leg::No);
    }

    #[test]
    fn one_print_cannot_fill_two_orders_beyond_its_size() {
        let cfg = cfg_small();
        let now = 1_900_000;
        let mut state = EngineState::new(dec("1000"));
        for (id, seq) in [("ord-a", 1u64), ("ord-b", 2)] {
            state.orders.push(RestingOrder {
                id: id.into(),
                condition_id: "c1".into(),
                leg: Leg::Yes,
                limit: dec("0.40"),
                original_shares: dec("30"),
                filled_shares: zero(),
                reserved_usd: dec("12"),
                status: OrderStatus::Open,
                placed_ts: now,
                cancel_effective_ts: None,
                queue_ahead: Some(zero()),
                queue_estimated: false,
            });
            state.seq = seq;
        }
        state.capital.available -= dec("24");
        state.capital.reserved = dec("24");
        let mut frame = snap(now + 5);
        frame.trades = vec![sell("once", Leg::Yes, "0.39", "40", now + 5)];
        let report = step(
            &mut state,
            StepInput { now: now + 5, mode: QuoteMode::Simultaneous, sim: SimMode::Conservative, config: &cfg, snaps: &[frame] },
        );
        let filled: Decimal = report.new_fills.iter().map(|fill| fill.shares).sum();
        assert_eq!(filled, dec("40"));
        assert_eq!(state.orders[0].filled_shares, dec("30"));
        assert_eq!(state.orders[1].filled_shares, dec("10"));
        assert!(report.new_fills.iter().all(|fill| fill.price == dec("0.39")));
        assert!(state.capital.identity_ok());
    }
}
