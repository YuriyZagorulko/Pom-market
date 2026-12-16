//! Strategy metrics computed from the engine state, and the marked equity curve.
//!
//! Every value here is derived from data the engine already records (orders, fills,
//! merges, marks). A value that the recorded data cannot support is `None` and is shown
//! as unavailable: it is never replaced with zero.
//!
//! Drawdown. `Capital::equity()` carries held shares at cost, so it only moves when P&L is
//! realised: a book whose open positions lose value would still show zero drawdown. The
//! curve below marks held shares to the market (mid, and executable bid) on every tick
//! where every share-bearing market has a mark. A tick with any unmarked position is not
//! sampled, so the curve never treats a missing price as zero value.

use serde::{Deserialize, Serialize};

use rust_decimal::Decimal;

use super::engine::{
    dec, one, zero, EngineState, GdsmConfig, OrderLegRole, OrderSide, OrderStatus,
};

const DUST: &str = "0.0000001";

/// Peak and maximum drawdown of equity marked to the market.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct EquityCurve {
    pub samples: u64,
    pub last_ts: Option<i64>,
    pub mid_equity: Option<Decimal>,
    pub bid_equity: Option<Decimal>,
    pub mid_peak: Option<Decimal>,
    pub bid_peak: Option<Decimal>,
    pub mid_max_drawdown: Decimal,
    pub bid_max_drawdown: Decimal,
    /// Ticks skipped because at least one held position had no mark.
    pub skipped_unmarked: u64,
}

/// Marked equity: cash and reservations at face value, held shares at their marks.
/// `None` when any market holding shares has no mark of that kind.
pub fn marked_equity(state: &EngineState) -> (Option<Decimal>, Option<Decimal>) {
    let cash = state.capital.available + state.capital.reserved;
    let mut mid = Some(cash);
    let mut bid = Some(cash);
    let dust = dec(DUST);
    for (id, inv) in &state.markets {
        if inv.yes_shares <= dust && inv.no_shares <= dust {
            continue;
        }
        let mark = state.marks.get(id);
        match mark.and_then(|m| m.mid_value) {
            Some(v) => mid = mid.map(|x| x + v),
            None => mid = None,
        }
        match mark.and_then(|m| m.executable_bid_value) {
            Some(v) => bid = bid.map(|x| x + v),
            None => bid = None,
        }
    }
    (mid, bid)
}

impl EquityCurve {
    /// Record one sample. Call only after the marks were refreshed for `now`.
    pub fn sample(
        &mut self,
        state_mid: Option<Decimal>,
        state_bid: Option<Decimal>,
        bankroll: Decimal,
        now: i64,
    ) {
        if state_mid.is_none() && state_bid.is_none() {
            self.skipped_unmarked += 1;
            return;
        }
        self.samples += 1;
        self.last_ts = Some(now);
        if let Some(eq) = state_mid {
            let peak = self.mid_peak.unwrap_or(bankroll).max(eq);
            self.mid_peak = Some(peak);
            self.mid_equity = Some(eq);
            self.mid_max_drawdown = self.mid_max_drawdown.max(peak - eq);
        } else {
            self.skipped_unmarked += 1;
        }
        if let Some(eq) = state_bid {
            let peak = self.bid_peak.unwrap_or(bankroll).max(eq);
            self.bid_peak = Some(peak);
            self.bid_equity = Some(eq);
            self.bid_max_drawdown = self.bid_max_drawdown.max(peak - eq);
        }
    }

    pub fn mid_drawdown_now(&self) -> Option<Decimal> {
        Some(self.mid_peak? - self.mid_equity?)
    }
}

/// Update the curve from the current marks and keep `peak_equity` / `max_drawdown` (the
/// fields older views read) on the mid-marked curve once it has a sample.
pub fn note_marked_equity(state: &mut EngineState, now: i64) {
    let (mid, bid) = marked_equity(state);
    let bankroll = state.capital.bankroll;
    state.equity.sample(mid, bid, bankroll, now);
    if let Some(peak) = state.equity.mid_peak {
        state.peak_equity = peak;
        state.max_drawdown = state.max_drawdown.max(state.equity.mid_max_drawdown);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct ExecutionMetrics {
    pub buy_orders_new: u64,
    pub replaced: u64,
    pub cancelled: u64,
    pub filled: u64,
    pub partial_now: u64,
    pub resting_now: u64,
    /// Orders that received any fill / orders that finished (filled, cancelled, expired).
    pub fill_rate: Option<Decimal>,
    pub median_lifetime_secs: Option<i64>,
    pub max_resting_age_secs: Option<i64>,
    /// Fills booked strictly below the print price they came from (maker at own limit,
    /// print better than the limit). Counts records that carry the print price only.
    pub fills_with_print: u64,
    pub fills_without_print: u64,
    /// Fill price above its order's limit. Must stay zero.
    pub fills_above_limit: u64,
    /// Sum of (fill price - print price) x shares over buy fills that carry a print price.
    pub price_improvement_forgone_usd: Decimal,
    /// Fill quality split (2026-12-14): confirmed through vs queue-estimated vs uncertain.
    #[serde(default)]
    pub fills_confirmed: u64,
    #[serde(default)]
    pub fills_estimated_queue: u64,
    #[serde(default)]
    pub fills_estimated_unknown_queue: u64,
    #[serde(default)]
    pub fills_estimated_unknown_side: u64,
    #[serde(default)]
    pub fills_with_queue_estimate: u64,
    #[serde(default)]
    pub fills_with_unknown_queue: u64,
    #[serde(default)]
    pub fills_rejected_conservative: u64,
    #[serde(default)]
    pub late_arriving_trade_events: u64,
    #[serde(default)]
    pub trade_fill_lag_max_secs: i64,
    #[serde(default)]
    pub fills_before_effective_cancel: u64,
    #[serde(default)]
    pub fills_after_effective_cancel: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct DataQualityMetrics {
    /// Cumulative book-state observations per market-tick (`BookState::code`).
    #[serde(default)]
    pub book_states: std::collections::BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct PairMetrics {
    pub merges: u64,
    pub merged_shares: Decimal,
    /// Per-share pair cost (YES cost + NO cost) / shares over merges, by bucket.
    pub cost_buckets: Vec<(String, u64)>,
    pub avg_pair_cost: Option<Decimal>,
    pub median_completion_secs: Option<i64>,
    pub held_paired_shares: Decimal,
    pub held_unpaired_shares: Decimal,
    /// Paired share fraction of shares held now. None when nothing is held.
    pub pct_paired_now: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct UnpairedMetrics {
    pub positions: u64,
    pub cost_usd: Decimal,
    pub age_buckets: Vec<(String, u64)>,
    pub waiting_for_missing_side: u64,
    pub passive_completion_available: u64,
    pub completable_now: u64,
    pub book_unavailable: u64,
    /// Rows whose excess is non-tradable dust (`dust.rs`); still counted in `positions`/`cost_usd`.
    #[serde(default)]
    pub residual_dust: u64,
    pub approaching_resolution: u64,
    pub unrealized_mid: Option<Decimal>,
    pub unrealized_executable: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct FinancialMetrics {
    pub bankroll: Decimal,
    pub cash_available: Decimal,
    pub reserved: Decimal,
    pub invested: Decimal,
    pub realized: Decimal,
    pub fees_paid: Decimal,
    /// Explicit cost split: trading fill fees, merge fees, and gross realized before those fees.
    #[serde(default)]
    pub trading_fees_paid: Decimal,
    #[serde(default)]
    pub merge_fees_paid: Decimal,
    #[serde(default)]
    pub gross_realized: Decimal,
    pub marked_equity_mid: Option<Decimal>,
    pub marked_equity_bid: Option<Decimal>,
    pub unrealized_mid: Option<Decimal>,
    pub unrealized_executable: Option<Decimal>,
    pub drawdown_now_mid: Option<Decimal>,
    pub max_drawdown_mid: Option<Decimal>,
    pub max_drawdown_bid: Option<Decimal>,
    pub equity_samples: u64,
    /// Cash ledger equity: available + reserved + invested, shares at acquisition cost.
    #[serde(default)]
    pub equity_at_cost: Decimal,
    /// Resolved positions still held, valued at redemption (`resolution.rs`, 2026-12-12).
    #[serde(default)]
    pub resolved_positions: u64,
    #[serde(default)]
    pub resolved_cost: Decimal,
    #[serde(default)]
    pub resolved_redemption_value: Decimal,
    /// `resolved_redemption_value - resolved_cost`. Included in `unrealized_*` and marked
    /// equity; never in `realized`, and no cash moved.
    #[serde(default)]
    pub resolution_valuation_pnl: Decimal,
    /// `equity_at_cost + resolution_valuation_pnl`: equity with resolved positions at
    /// redemption value instead of cost.
    #[serde(default)]
    pub valued_equity: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct StrategyMetrics {
    pub execution: ExecutionMetrics,
    pub pairs: PairMetrics,
    pub unpaired: UnpairedMetrics,
    pub financial: FinancialMetrics,
    pub notes: Vec<String>,
    /// Hold-first metrics (`hold_first::compute_metrics`); present only when the strategy
    /// runs hold-first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_first: Option<super::hold_first::HoldFirstMetrics>,
    /// The unpaired-exposure caps in force (dollars, and shares of the bankroll when dynamic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_limits: Option<super::exposure_limits::ExposureLimitsView>,
    /// Book/data freshness state counters from the engine.
    #[serde(default)]
    pub data_quality: DataQualityMetrics,
}

fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

pub fn pair_cost_bucket(cost: Decimal) -> &'static str {
    if cost < dec("0.90") {
        "<0.90"
    } else if cost < dec("0.95") {
        "0.90-0.95"
    } else if cost < dec("0.98") {
        "0.95-0.98"
    } else if cost < one() {
        "0.98-1.00"
    } else {
        ">=1.00"
    }
}

pub fn age_bucket(secs: i64) -> &'static str {
    match secs {
        s if s < 3_600 => "<1h",
        s if s < 6 * 3_600 => "1-6h",
        s if s < 24 * 3_600 => "6-24h",
        s if s < 72 * 3_600 => "1-3d",
        _ => ">=3d",
    }
}

fn counts(
    labels: &[&'static str],
    items: impl Iterator<Item = &'static str>,
) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = labels.iter().map(|l| (l.to_string(), 0)).collect();
    for item in items {
        if let Some(slot) = out.iter_mut().find(|(l, _)| l == item) {
            slot.1 += 1;
        }
    }
    out
}

pub fn compute(state: &EngineState, cfg: &GdsmConfig, now: i64) -> StrategyMetrics {
    let dust = dec(DUST);
    let mut m = StrategyMetrics::default();
    if super::hold_first::enabled(cfg) {
        m.hold_first = Some(super::hold_first::compute_metrics(state, now));
    }
    m.exposure_limits = Some(super::exposure_limits::view(cfg, state.capital.bankroll));
    m.data_quality.book_states = state.stats.book_states.clone();

    // ---- execution ----
    let buys: Vec<_> = state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Buy)
        .collect();
    let e = &mut m.execution;
    e.buy_orders_new = buys.len() as u64;
    e.replaced = buys
        .iter()
        .filter(|o| o.replaces_order_id.is_some())
        .count() as u64;
    e.cancelled = buys
        .iter()
        .filter(|o| matches!(o.status, OrderStatus::Cancelled | OrderStatus::Expired))
        .count() as u64;
    e.filled = buys
        .iter()
        .filter(|o| o.status == OrderStatus::Filled)
        .count() as u64;
    e.partial_now = buys
        .iter()
        .filter(|o| o.live() && o.filled_shares > dust)
        .count() as u64;
    e.resting_now = buys.iter().filter(|o| o.live()).count() as u64;
    let finished: Vec<_> = buys
        .iter()
        .filter(|o| {
            matches!(
                o.status,
                OrderStatus::Filled | OrderStatus::Cancelled | OrderStatus::Expired
            )
        })
        .collect();
    if !finished.is_empty() {
        let any_fill = finished.iter().filter(|o| o.filled_shares > dust).count();
        e.fill_rate = Some(Decimal::from(any_fill as u64) / Decimal::from(finished.len() as u64));
    }
    e.median_lifetime_secs = median(state.stats.order_lifetimes_secs.clone());
    e.max_resting_age_secs = buys
        .iter()
        .filter(|o| o.live())
        .map(|o| now - o.placed_ts)
        .max();
    let limits: std::collections::BTreeMap<&str, (Decimal, OrderSide)> = state
        .orders
        .iter()
        .map(|o| (o.id.as_str(), (o.limit, o.side)))
        .collect();
    for f in &state.fills {
        let order = limits.get(f.order_id.as_str()).copied();
        if let Some((limit, OrderSide::Buy)) = order {
            if f.price > limit + dust {
                e.fills_above_limit += 1;
            }
        }
        match f.print_price {
            Some(print) => {
                e.fills_with_print += 1;
                if matches!(order, Some((_, OrderSide::Buy))) && f.price > print {
                    e.price_improvement_forgone_usd += (f.price - print) * f.shares;
                }
            }
            None => e.fills_without_print += 1,
        }
        match f.quality {
            super::engine::FillQuality::ConfirmedThrough => e.fills_confirmed += 1,
            super::engine::FillQuality::EstimatedQueue => {
                e.fills_estimated_queue += 1;
                e.fills_with_queue_estimate += 1;
            }
            super::engine::FillQuality::EstimatedUnknownQueue => {
                e.fills_estimated_unknown_queue += 1;
                e.fills_with_unknown_queue += 1;
            }
            super::engine::FillQuality::EstimatedUnknownSide => {
                e.fills_estimated_unknown_side += 1;
            }
            super::engine::FillQuality::BookWalk => {}
        }
    }
    e.fills_rejected_conservative = state.stats.fills_rejected_conservative;
    e.late_arriving_trade_events = state.stats.late_arriving_trade_events;
    e.trade_fill_lag_max_secs = state.stats.trade_fill_lag_max_secs;
    e.fills_before_effective_cancel = state.stats.fills_before_effective_cancel;
    e.fills_after_effective_cancel = state.stats.fills_after_effective_cancel;

    // ---- pairs ----
    let p = &mut m.pairs;
    p.merges = state.merges.len() as u64;
    let mut pair_costs = Vec::new();
    let mut total_cost = zero();
    for mg in &state.merges {
        p.merged_shares += mg.shares;
        if mg.shares > dust {
            let c = (mg.yes_cost + mg.no_cost) / mg.shares;
            pair_costs.push(pair_cost_bucket(c));
            total_cost += mg.yes_cost + mg.no_cost;
        }
    }
    if p.merged_shares > dust {
        p.avg_pair_cost = Some(total_cost / p.merged_shares);
    }
    p.cost_buckets = counts(
        &["<0.90", "0.90-0.95", "0.95-0.98", "0.98-1.00", ">=1.00"],
        pair_costs.into_iter(),
    );
    p.median_completion_secs = median(state.stats.pair_complete_secs.clone());
    for inv in state.markets.values() {
        p.held_paired_shares += inv.paired();
        p.held_unpaired_shares += (inv.yes_shares - inv.no_shares).abs();
    }
    let held = p.held_paired_shares * Decimal::from(2) + p.held_unpaired_shares;
    if held > dust {
        p.pct_paired_now = Some(p.held_paired_shares * Decimal::from(2) / held);
    }

    // ---- unpaired ----
    let u = &mut m.unpaired;
    let report = &state.unpaired_report;
    u.positions = report.len() as u64;
    u.cost_usd = report.values().map(|r| r.unpaired_cost).sum();
    u.age_buckets = counts(
        &["<1h", "1-6h", "6-24h", "1-3d", ">=3d"],
        report.values().map(|r| age_bucket(r.age_secs.unwrap_or(0))),
    );
    use super::positions::CompletionStatus as S;
    for r in report.values() {
        match r.status {
            S::CompletableNow => u.completable_now += 1,
            S::PassiveCompletionAvailable => u.passive_completion_available += 1,
            S::WaitingForMissingSide => u.waiting_for_missing_side += 1,
            S::BookUnavailable => u.book_unavailable += 1,
            S::ResidualDust => u.residual_dust += 1,
        }
        if r.approaching_resolution {
            u.approaching_resolution += 1;
        }
    }
    let sum_opt = |f: &dyn Fn(&super::positions::UnpairedPosition) -> Option<Decimal>| {
        report
            .values()
            .try_fold(zero(), |acc, r| f(r).map(|v| acc + v))
    };
    u.unrealized_mid = sum_opt(&|r| r.unrealized_mid);
    u.unrealized_executable = sum_opt(&|r| r.unrealized_executable_bid);

    // ---- financial ----
    let f = &mut m.financial;
    let c = &state.capital;
    f.bankroll = c.bankroll;
    f.cash_available = c.available;
    f.reserved = c.reserved;
    f.invested = c.invested;
    f.realized = c.realized;
    f.fees_paid = state.fills.iter().map(|x| x.fee).sum();
    f.trading_fees_paid = f.fees_paid;
    f.merge_fees_paid = state
        .merges
        .iter()
        .map(|m| m.shares * cfg.merge_fee_per_share)
        .sum();
    f.gross_realized = c.realized + f.trading_fees_paid + f.merge_fees_paid;
    let (mid, bid) = marked_equity(state);
    f.marked_equity_mid = mid;
    f.marked_equity_bid = bid;
    f.unrealized_mid = mid.map(|e| e - c.equity());
    f.unrealized_executable = bid.map(|e| e - c.equity());
    f.equity_samples = state.equity.samples;
    let res = super::resolution::summary(state);
    f.equity_at_cost = c.equity();
    f.resolved_positions = res.positions;
    f.resolved_cost = res.cost;
    f.resolved_redemption_value = res.redemption_value;
    f.resolution_valuation_pnl = res.valuation_pnl;
    f.valued_equity = c.equity() + res.valuation_pnl;
    if res.positions > 0 {
        m.notes.push(format!(
            "{} resolved position(s) valued at redemption value ({} vs cost {}): valuation only, not settled, no cash moved, not realized P&L",
            res.positions, res.redemption_value, res.cost
        ));
    }
    if state.equity.samples > 0 {
        f.drawdown_now_mid = state.equity.mid_drawdown_now();
        f.max_drawdown_mid = state.equity.mid_peak.map(|_| state.equity.mid_max_drawdown);
        f.max_drawdown_bid = state.equity.bid_peak.map(|_| state.equity.bid_max_drawdown);
    } else {
        m.notes.push(
            "marked drawdown unavailable: no tick yet with every held position marked".into(),
        );
    }
    if e_has_legacy(&m.execution) {
        m.notes.push(
            "some fills predate the limit-price rule and carry no print price: their booked price may be below the order's limit".into(),
        );
    }
    let first_role = state
        .orders
        .iter()
        .filter(|o| o.leg_role == OrderLegRole::FirstLeg && o.filled_shares > dust)
        .count();
    if first_role == 0 && !state.fills.is_empty() {
        m.notes
            .push("no fills attributed to first-leg orders (legacy orders have no role)".into());
    }
    m
}

fn e_has_legacy(e: &ExecutionMetrics) -> bool {
    e.fills_without_print > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::analytics::MarketMark;
    use crate::gdsm::engine::Inventory;

    fn inv(id: &str, yes: &str, no: &str, yes_cost: &str) -> Inventory {
        let mut i = Inventory::new(id, "g", id);
        i.yes_shares = dec(yes);
        i.no_shares = dec(no);
        i.yes_cost = dec(yes_cost);
        i
    }

    #[test]
    fn drawdown_moves_with_marks_even_when_nothing_is_realised() {
        let mut st = EngineState::new(dec("1000"));
        // Bought 100 YES at 0.50: cash 950, invested 50.
        st.capital.available = dec("950");
        st.capital.invested = dec("50");
        st.markets.insert("m".into(), inv("m", "100", "0", "50"));
        st.marks.insert(
            "m".into(),
            MarketMark {
                mid_value: Some(dec("50")),
                executable_bid_value: Some(dec("49")),
                ..Default::default()
            },
        );
        note_marked_equity(&mut st, 1);
        assert_eq!(st.equity.mid_max_drawdown, zero());
        // Price falls to 0.30 mid: nothing realised, cost-basis equity unchanged.
        st.marks.insert(
            "m".into(),
            MarketMark {
                mid_value: Some(dec("30")),
                executable_bid_value: Some(dec("29")),
                ..Default::default()
            },
        );
        note_marked_equity(&mut st, 2);
        assert_eq!(st.capital.realized, zero());
        assert_eq!(st.capital.equity(), dec("1000"));
        assert_eq!(st.equity.mid_max_drawdown, dec("20"));
        assert_eq!(st.equity.bid_max_drawdown, dec("21"));
        assert_eq!(st.max_drawdown, dec("20"));
        let m = compute(&st, &crate::gdsm::engine::paper_10k(), 2);
        assert_eq!(m.financial.max_drawdown_mid, Some(dec("20")));
        assert_eq!(m.financial.unrealized_mid, Some(dec("-20")));
    }

    #[test]
    fn an_unmarked_position_is_not_sampled_as_zero() {
        let mut st = EngineState::new(dec("1000"));
        st.capital.available = dec("950");
        st.capital.invested = dec("50");
        st.markets.insert("m".into(), inv("m", "100", "0", "50"));
        st.marks.insert(
            "m".into(),
            MarketMark {
                unavailable: true,
                ..Default::default()
            },
        );
        note_marked_equity(&mut st, 1);
        assert_eq!(st.equity.samples, 0);
        assert_eq!(st.equity.skipped_unmarked, 1);
        assert_eq!(st.max_drawdown, zero());
        let m = compute(&st, &crate::gdsm::engine::paper_10k(), 1);
        assert_eq!(m.financial.max_drawdown_mid, None);
        assert_eq!(m.financial.marked_equity_mid, None);
        assert!(m.notes.iter().any(|n| n.contains("unavailable")));
    }

    #[test]
    fn buckets() {
        assert_eq!(pair_cost_bucket(dec("0.89")), "<0.90");
        assert_eq!(pair_cost_bucket(dec("0.97")), "0.95-0.98");
        assert_eq!(pair_cost_bucket(dec("0.98")), "0.98-1.00");
        assert_eq!(pair_cost_bucket(dec("1.00")), ">=1.00");
        assert_eq!(age_bucket(30), "<1h");
        assert_eq!(age_bucket(48 * 3600), "1-3d");
    }

    #[test]
    fn fill_quality_and_book_state_metrics_are_exposed() {
        use crate::gdsm::engine::{FillQuality, FillRecord};
        let mut st = EngineState::new(dec("1000"));
        st.stats.book_states.insert("stale_unconfirmed".into(), 3);
        st.stats.fills_rejected_conservative = 2;
        st.stats.late_arriving_trade_events = 4;
        st.stats.fills_before_effective_cancel = 1;
        st.stats.fills_after_effective_cancel = 5;
        let fill = |id: &str, quality: FillQuality| FillRecord {
            id: id.into(),
            order_id: "o".into(),
            condition_id: "m".into(),
            leg: crate::gdsm::engine::Leg::Yes,
            price: dec("0.4"),
            shares: dec("1"),
            notional: dec("0.4"),
            fee: dec("0"),
            quality,
            ts: 1,
            print_price: Some(dec("0.4")),
            observed_ts: Some(2),
            cancel_effective_ts: None,
            cancel_requested_ts: None,
        };
        st.fills.push(fill("f1", FillQuality::ConfirmedThrough));
        st.fills.push(fill("f2", FillQuality::EstimatedQueue));
        st.fills
            .push(fill("f3", FillQuality::EstimatedUnknownQueue));
        let m = compute(&st, &crate::gdsm::engine::paper_10k(), 2);
        assert_eq!(m.execution.fills_confirmed, 1);
        assert_eq!(m.execution.fills_estimated_queue, 1);
        assert_eq!(m.execution.fills_estimated_unknown_queue, 1);
        assert_eq!(m.execution.fills_with_unknown_queue, 1);
        assert_eq!(m.execution.fills_rejected_conservative, 2);
        assert_eq!(m.execution.late_arriving_trade_events, 4);
        assert_eq!(m.execution.fills_before_effective_cancel, 1);
        assert_eq!(m.execution.fills_after_effective_cancel, 5);
        assert_eq!(
            m.data_quality.book_states.get("stale_unconfirmed").copied(),
            Some(3)
        );
    }
}
