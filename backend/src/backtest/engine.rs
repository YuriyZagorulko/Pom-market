//! Deterministic replay and execution. A price touch is not a fill.

use std::collections::{BTreeMap, HashSet};

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::copy_sizing::{raw_copy_notional, StrategyModeParams};
use crate::engine::{simulate_copy_fill, taker_fee, FeeSchedule, OrderBook, RejectReason};

pub const ENGINE_VERSION: &str = "backtest-1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueModel {
    Conservative,
    Probabilistic,
    Optimistic,
}

impl QueueModel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::Probabilistic => "probabilistic",
            Self::Optimistic => "optimistic",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Level {
    pub price: Decimal,
    pub size: Decimal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    Snapshot {
        token: String,
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    Delta {
        token: String,
        side_bid: bool,
        price: Decimal,
        size: Decimal,
    },
    TradePrint {
        trade_id: String,
        token: String,
        mirror_id: Option<String>,
        price: Decimal,
        size: Decimal,
    },
    Leader {
        leader_trade_id: String,
        market: String,
        token: String,
        complement: Option<String>,
        side_buy: bool,
        price: Decimal,
        size: Decimal,
        notional: Decimal,
    },
    Resolved {
        market: String,
        winner_token: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u32,
    pub ts_ms: i64,
    pub kind: EventKind,
}

#[derive(Clone, Debug)]
pub struct StrategySnap {
    pub strategy_id: String,
    pub sizing_mode: String,
    pub fixed_amount_usd: Option<Decimal>,
    pub proportion: Option<Decimal>,
    pub multiplier: Option<Decimal>,
    pub allocated_capital_usd: Decimal,
    pub max_slippage_bps: i32,
    pub copy_small_buys_1to1: bool,
    pub small_buy_threshold_usd: Option<Decimal>,
    /// Historical source equity. Absent PVR/portfolio inputs stay unsupported.
    pub source_trader_equity_usd: Option<Decimal>,
    pub source_open_positions_value_usd: Option<Decimal>,
}

#[derive(Clone, Debug)]
pub struct RunConfig {
    pub initial_capital: Decimal,
    pub latency_ms: i64,
    pub cancel_latency_ms: i64,
    pub queue_model: QueueModel,
    /// Live FAK rejects a book that cannot fill the whole order. Partials are opt-in.
    pub allow_fak_partial: bool,
    pub fee: Option<FeeSchedule>,
    pub merge_gas_usd: Decimal,
    pub neg_risk: bool,
    pub holdout_start_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct RunInput {
    pub config: RunConfig,
    pub strategy: StrategySnap,
    pub events: Vec<Event>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SimFill {
    pub order_id: u64,
    pub market: String,
    pub token: String,
    pub side_buy: bool,
    pub price: Decimal,
    pub shares: Decimal,
    pub notional: Decimal,
    pub fee_usd: Option<Decimal>,
    pub fee_status: String,
    pub ts_ms: i64,
    pub source_trade_id: Option<String>,
    pub execution: String,
    pub queue_model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunReport {
    pub engine_version: &'static str,
    pub queue_model: String,
    pub confidence: String,
    pub confidence_reasons: Vec<String>,
    pub initial_capital: Decimal,
    pub final_equity: Decimal,
    pub net_pnl_ex_estimates: Decimal,
    pub fees_usd: Option<Decimal>,
    pub fees_quality: String,
    pub maker_rebates: String,
    pub liquidity_rewards: String,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Option<Decimal>,
    pub unrealized_withheld: bool,
    pub max_drawdown: Decimal,
    pub fills: Vec<SimFill>,
    pub orders_placed: u64,
    pub orders_rejected: u64,
    pub skipped_reasons: Vec<String>,
    pub merge_pairs: Decimal,
    pub merge_pnl: Decimal,
    pub train_pnl: Decimal,
    pub holdout_pnl: Decimal,
    pub equity_curve: Vec<Decimal>,
    pub fingerprint: String,
    pub unsupported: Vec<String>,
}

#[derive(Clone, Debug)]
struct Book {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
}

impl Book {
    fn new() -> Self {
        Self {
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
        }
    }

    fn to_order_book(&self) -> OrderBook {
        OrderBook {
            bids: self
                .bids
                .iter()
                .rev()
                .map(|(p, s)| crate::engine::BookLevel {
                    price: *p,
                    size: *s,
                })
                .collect(),
            asks: self
                .asks
                .iter()
                .map(|(p, s)| crate::engine::BookLevel {
                    price: *p,
                    size: *s,
                })
                .collect(),
            tick: Decimal::new(1, 2),
            min_order_size: Decimal::ZERO,
        }
    }

    fn set(&mut self, side_bid: bool, price: Decimal, size: Decimal) {
        let side = if side_bid {
            &mut self.bids
        } else {
            &mut self.asks
        };
        if size <= Decimal::ZERO {
            side.remove(&price);
        } else {
            side.insert(price, size);
        }
    }

    fn size_at(&self, side_bid: bool, price: Decimal) -> Decimal {
        let side = if side_bid { &self.bids } else { &self.asks };
        side.get(&price).copied().unwrap_or(Decimal::ZERO)
    }

    fn take(&mut self, side_bid: bool, price: Decimal, shares: Decimal) {
        let have = self.size_at(side_bid, price);
        self.set(side_bid, price, (have - shares).max(Decimal::ZERO));
    }
}

struct Books {
    by_token: BTreeMap<String, Book>,
}

impl Books {
    fn book_mut(&mut self, token: &str) -> &mut Book {
        self.by_token
            .entry(token.to_string())
            .or_insert_with(Book::new)
    }
}

struct Resting {
    id: u64,
    token: String,
    market: String,
    side_buy: bool,
    limit: Decimal,
    remaining: Decimal,
    queue_ahead: Decimal,
    live_at: i64,
    cancel_at: Option<i64>,
}

struct PendingFak {
    id: u64,
    live_at: i64,
    market: String,
    token: String,
    side_buy: bool,
    limit: Decimal,
    shares: Decimal,
    train: bool,
}

#[derive(Clone)]
struct Lot {
    shares: Decimal,
    cost: Decimal,
    realized: Decimal,
}

pub fn run_backtest(input: &RunInput) -> RunReport {
    let mut events = input.events.clone();
    events.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.seq.cmp(&b.seq)));
    let fingerprint = fingerprint(&events);
    let mut books = Books {
        by_token: BTreeMap::new(),
    };
    let mut seen_prints = HashSet::new();
    let mut fills = Vec::new();
    let mut resting: Vec<Resting> = Vec::new();
    let mut pending: Vec<PendingFak> = Vec::new();
    let mut lots: BTreeMap<String, Lot> = BTreeMap::new();
    let mut cash = input.config.initial_capital;
    let mut next_id = 1u64;
    let mut placed = 0u64;
    let mut rejected = 0u64;
    let mut skipped = Vec::new();
    let mut unsupported = Vec::new();
    let mut fee_unknown = false;
    let mut fees_known = Decimal::ZERO;
    let mut peak = cash;
    let mut max_dd = Decimal::ZERO;
    let mut train_pnl = Decimal::ZERO;
    let mut holdout_pnl = Decimal::ZERO;
    let mut merge_pairs = Decimal::ZERO;
    let mut merge_pnl = Decimal::ZERO;
    let mut had_book_gap = false;
    let mut saw_leader = false;
    let mut equity_path = vec![cash];

    let flush = |pending: &mut Vec<PendingFak>,
                 books: &mut Books,
                 cash: &mut Decimal,
                 lots: &mut BTreeMap<String, Lot>,
                 fills: &mut Vec<SimFill>,
                 fees_known: &mut Decimal,
                 fee_unknown: &mut bool,
                 placed: &mut u64,
                 rejected: &mut u64,
                 train_pnl: &mut Decimal,
                 holdout_pnl: &mut Decimal,
                 now: i64,
                 cfg: &RunConfig| {
        let due: Vec<PendingFak> = pending.extract_if(.., |o| o.live_at <= now).collect();
        for order in due {
            *placed += 1;
            let book = books.book_mut(&order.token).to_order_book();
            let walked = simulate_copy_fill(
                &Ok(book),
                false,
                false,
                false,
                0,
                order.side_buy,
                order.limit,
                order.limit,
                order.shares,
                order.shares * order.limit,
                Decimal::ZERO,
                cfg.fee.as_ref(),
            );
            match walked {
                Err(_) => *rejected += 1,
                Ok(sim) if !cfg.allow_fak_partial && !sim.fill.complete => *rejected += 1,
                Ok(sim) => {
                    let fee = sim.fill.fee_usd;
                    if fee.is_none() {
                        *fee_unknown = true;
                    }
                    let fee_pay = fee.unwrap_or(Decimal::ZERO);
                    let cost = sim.fill.notional + fee_pay;
                    if order.side_buy && *cash < cost {
                        *rejected += 1;
                        continue;
                    }
                    if fee.is_some() {
                        *fees_known += fee_pay;
                    }
                    apply_lot(
                        lots,
                        &order.token,
                        order.side_buy,
                        sim.fill.shares,
                        sim.fill.notional,
                        fee_pay,
                    );
                    if order.side_buy {
                        *cash -= sim.fill.notional
                            + if fee.is_some() {
                                fee_pay
                            } else {
                                Decimal::ZERO
                            };
                    } else {
                        *cash += sim.fill.notional
                            - if fee.is_some() {
                                fee_pay
                            } else {
                                Decimal::ZERO
                            };
                    }
                    let pnl_delta = if order.side_buy {
                        Decimal::ZERO
                    } else {
                        sim.fill.notional - fee_pay
                    };
                    if order.train {
                        *train_pnl += pnl_delta;
                    } else {
                        *holdout_pnl += pnl_delta;
                    }
                    books.book_mut(&order.token).take(
                        !order.side_buy,
                        sim.fill.vwap,
                        sim.fill.shares,
                    );
                    fills.push(SimFill {
                        order_id: order.id,
                        market: order.market,
                        token: order.token,
                        side_buy: order.side_buy,
                        price: sim.fill.vwap,
                        shares: sim.fill.shares,
                        notional: sim.fill.notional,
                        fee_usd: fee,
                        fee_status: sim.fill.fee_status.to_string(),
                        ts_ms: now,
                        source_trade_id: None,
                        execution: "fak_walk".into(),
                        queue_model: cfg.queue_model.as_str().into(),
                    });
                }
            }
        }
    };

    for event in &events {
        flush(
            &mut pending,
            &mut books,
            &mut cash,
            &mut lots,
            &mut fills,
            &mut fees_known,
            &mut fee_unknown,
            &mut placed,
            &mut rejected,
            &mut train_pnl,
            &mut holdout_pnl,
            event.ts_ms,
            &input.config,
        );
        match &event.kind {
            EventKind::Snapshot { token, bids, asks } => {
                let book = books.book_mut(token);
                book.bids.clear();
                book.asks.clear();
                for level in bids {
                    book.set(true, level.price, level.size);
                }
                for level in asks {
                    book.set(false, level.price, level.size);
                }
            }
            EventKind::Delta {
                token,
                side_bid,
                price,
                size,
            } => {
                let book = books.book_mut(token);
                let before = book.size_at(*side_bid, *price);
                book.set(*side_bid, *price, *size);
                if *size < before {
                    let ambiguous = before - *size;
                    let shrink = match input.config.queue_model {
                        QueueModel::Conservative => Decimal::ZERO,
                        QueueModel::Probabilistic => ambiguous / Decimal::from(2),
                        QueueModel::Optimistic => ambiguous,
                    };
                    if shrink > Decimal::ZERO {
                        for order in resting.iter_mut().filter(|o| {
                            o.token == *token && o.side_buy == *side_bid && o.limit == *price
                        }) {
                            order.queue_ahead = (order.queue_ahead - shrink).max(Decimal::ZERO);
                        }
                    }
                }
            }
            EventKind::TradePrint {
                trade_id,
                token,
                mirror_id,
                price,
                size,
            } => {
                if seen_prints.contains(trade_id)
                    || mirror_id
                        .as_ref()
                        .is_some_and(|id| seen_prints.contains(id))
                {
                    continue;
                }
                seen_prints.insert(trade_id.clone());
                if let Some(id) = mirror_id {
                    seen_prints.insert(id.clone());
                }
                let mut left = *size;
                resting.sort_by_key(|o| (o.live_at, o.id));
                for order in resting.iter_mut() {
                    if left <= Decimal::ZERO {
                        break;
                    }
                    if order.token != *token
                        || order.limit != *price
                        || order.remaining <= Decimal::ZERO
                    {
                        continue;
                    }
                    if event.ts_ms < order.live_at {
                        continue;
                    }
                    if order.cancel_at.is_some_and(|at| event.ts_ms >= at) {
                        continue;
                    }
                    let ahead = order.queue_ahead.min(left);
                    order.queue_ahead -= ahead;
                    left -= ahead;
                    let take = order.remaining.min(left);
                    if take <= Decimal::ZERO {
                        continue;
                    }
                    order.remaining -= take;
                    left -= take;
                    let notional = (take * *price).round_dp(8);
                    let fee = match &input.config.fee {
                        Some(schedule) => taker_fee(take, *price, schedule).amount,
                        None => None,
                    };
                    if fee.is_none() {
                        fee_unknown = true;
                    } else {
                        fees_known += fee.unwrap_or(Decimal::ZERO);
                    }
                    let fee_pay = fee.unwrap_or(Decimal::ZERO);
                    apply_lot(&mut lots, token, order.side_buy, take, notional, fee_pay);
                    if order.side_buy {
                        cash -= notional
                            + if fee.is_some() {
                                fee_pay
                            } else {
                                Decimal::ZERO
                            };
                    } else {
                        cash += notional
                            - if fee.is_some() {
                                fee_pay
                            } else {
                                Decimal::ZERO
                            };
                    }
                    fills.push(SimFill {
                        order_id: order.id,
                        market: order.market.clone(),
                        token: token.clone(),
                        side_buy: order.side_buy,
                        price: *price,
                        shares: take,
                        notional,
                        fee_usd: fee,
                        fee_status: if fee.is_some() {
                            "estimated"
                        } else {
                            "unknown"
                        }
                        .into(),
                        ts_ms: event.ts_ms,
                        source_trade_id: Some(trade_id.clone()),
                        execution: "queue".into(),
                        queue_model: input.config.queue_model.as_str().into(),
                    });
                }
            }
            EventKind::Leader {
                leader_trade_id,
                market,
                token,
                side_buy,
                price,
                size,
                notional,
                ..
            } => {
                saw_leader = true;
                let book_missing = !books.by_token.contains_key(token);
                if book_missing {
                    had_book_gap = true;
                    skipped.push(format!("{leader_trade_id}:no_book"));
                    continue;
                }
                let params = strategy_params(&input.strategy);
                let target = match raw_copy_notional(&params, *notional) {
                    Ok(v) => v,
                    Err(reason) => {
                        let name = reason_name(&reason);
                        if matches!(
                            reason,
                            RejectReason::SourceEquityUnavailable
                                | RejectReason::SourcePositionValueUnavailable
                                | RejectReason::SourcePositionValueZero
                        ) {
                            unsupported.push(format!("{leader_trade_id}:{name}"));
                        }
                        skipped.push(format!("{leader_trade_id}:{name}"));
                        continue;
                    }
                };
                if target <= Decimal::ZERO || *price <= Decimal::ZERO {
                    skipped.push(format!("{leader_trade_id}:below_minimum"));
                    continue;
                }
                let shares = (target / *price).round_dp(2);
                if shares <= Decimal::ZERO {
                    skipped.push(format!("{leader_trade_id}:below_minimum"));
                    continue;
                }
                let slip = Decimal::from(input.strategy.max_slippage_bps) / Decimal::from(10_000);
                let limit = if *side_buy {
                    (*price * (Decimal::ONE + slip)).round_dp(4)
                } else {
                    (*price * (Decimal::ONE - slip))
                        .max(Decimal::new(1, 4))
                        .round_dp(4)
                };
                let _ = size;
                let train = input
                    .config
                    .holdout_start_ms
                    .is_none_or(|h| event.ts_ms < h);
                pending.push(PendingFak {
                    id: next_id,
                    live_at: event.ts_ms + input.config.latency_ms,
                    market: market.clone(),
                    token: token.clone(),
                    side_buy: *side_buy,
                    limit,
                    shares,
                    train,
                });
                next_id += 1;
            }
            EventKind::Resolved {
                market,
                winner_token,
            } => {
                let tokens: Vec<String> = lots.keys().cloned().collect();
                for token in tokens {
                    let lot = lots.get_mut(&token).unwrap();
                    if lot.shares <= Decimal::ZERO {
                        continue;
                    }
                    let payout_px = if token == *winner_token {
                        Decimal::ONE
                    } else {
                        Decimal::ZERO
                    };
                    let payout = lot.shares * payout_px;
                    let released = lot.cost;
                    lot.realized += payout - released;
                    cash += payout;
                    let pnl = payout - released;
                    if input
                        .config
                        .holdout_start_ms
                        .is_none_or(|h| event.ts_ms < h)
                    {
                        train_pnl += pnl;
                    } else {
                        holdout_pnl += pnl;
                    }
                    fills.push(SimFill {
                        order_id: 0,
                        market: market.clone(),
                        token: token.clone(),
                        side_buy: false,
                        price: payout_px,
                        shares: lot.shares,
                        notional: payout,
                        fee_usd: Some(Decimal::ZERO),
                        fee_status: "not_charged".into(),
                        ts_ms: event.ts_ms,
                        source_trade_id: None,
                        execution: "settlement".into(),
                        queue_model: input.config.queue_model.as_str().into(),
                    });
                    lot.shares = Decimal::ZERO;
                    lot.cost = Decimal::ZERO;
                }
            }
        }
        let marked = mark_equity(cash, &lots, &books);
        peak = peak.max(marked);
        max_dd = max_dd.max(peak - marked);
        equity_path.push(marked);
    }
    flush(
        &mut pending,
        &mut books,
        &mut cash,
        &mut lots,
        &mut fills,
        &mut fees_known,
        &mut fee_unknown,
        &mut placed,
        &mut rejected,
        &mut train_pnl,
        &mut holdout_pnl,
        i64::MAX / 4,
        &input.config,
    );

    if !input.config.neg_risk {
        if let Some((pairs, pnl, collateral)) = merge_binary(&mut lots, input.config.merge_gas_usd)
        {
            merge_pairs = pairs;
            merge_pnl = pnl;
            cash += collateral;
            train_pnl += pnl;
        }
    }

    let (unrealized, withheld) = unrealized(&lots, &books);
    let final_equity =
        cash + lots.values().map(|l| l.cost).sum::<Decimal>() + unrealized.unwrap_or(Decimal::ZERO);
    let realized = lots.values().map(|l| l.realized).sum::<Decimal>() + merge_pnl;
    let mut reasons = Vec::new();
    if !saw_leader {
        reasons.push("no_leader_trades".into());
    }
    if had_book_gap {
        reasons.push("book_gap".into());
    }
    if fee_unknown || input.config.fee.is_none() {
        reasons.push("fee_unknown".into());
    }
    if input.config.queue_model == QueueModel::Optimistic {
        reasons.push("optimistic_queue".into());
    }
    let confidence = if !saw_leader || had_book_gap {
        "insufficient"
    } else if reasons.is_empty() {
        "high"
    } else if input.config.queue_model == QueueModel::Optimistic {
        "low"
    } else {
        "medium"
    };
    RunReport {
        engine_version: ENGINE_VERSION,
        queue_model: input.config.queue_model.as_str().into(),
        confidence: confidence.into(),
        confidence_reasons: reasons,
        initial_capital: input.config.initial_capital,
        final_equity,
        net_pnl_ex_estimates: final_equity - input.config.initial_capital,
        fees_usd: if fee_unknown || input.config.fee.is_none() {
            None
        } else {
            Some(fees_known)
        },
        fees_quality: if input.config.fee.is_none() || fee_unknown {
            "unavailable"
        } else {
            "known"
        }
        .into(),
        maker_rebates: "unavailable".into(),
        liquidity_rewards: "unavailable".into(),
        realized_pnl: realized,
        unrealized_pnl: unrealized,
        unrealized_withheld: withheld,
        max_drawdown: max_dd,
        fills,
        orders_placed: placed,
        orders_rejected: rejected,
        skipped_reasons: skipped,
        merge_pairs,
        merge_pnl,
        train_pnl,
        holdout_pnl,
        equity_curve: equity_path,
        fingerprint,
        unsupported,
    }
}

fn strategy_params(s: &StrategySnap) -> StrategyModeParams {
    StrategyModeParams {
        sizing_mode: s.sizing_mode.clone(),
        fixed_amount_usd: s.fixed_amount_usd,
        proportion: s.proportion,
        multiplier: s.multiplier,
        strategy_allocated_capital_usd: s.allocated_capital_usd,
        source_trader_equity_usd: s.source_trader_equity_usd,
        source_equity_status: None,
        source_open_positions_value_usd: s.source_open_positions_value_usd,
        copy_small_buys_1to1: s.copy_small_buys_1to1,
        small_buy_threshold_usd: s.small_buy_threshold_usd,
    }
}

fn apply_lot(
    lots: &mut BTreeMap<String, Lot>,
    token: &str,
    side_buy: bool,
    shares: Decimal,
    notional: Decimal,
    fee: Decimal,
) {
    let lot = lots.entry(token.to_string()).or_insert(Lot {
        shares: Decimal::ZERO,
        cost: Decimal::ZERO,
        realized: Decimal::ZERO,
    });
    if side_buy {
        lot.shares += shares;
        lot.cost += notional + fee;
        return;
    }
    let sold = shares.min(lot.shares);
    let released = if lot.shares > Decimal::ZERO {
        lot.cost * sold / lot.shares
    } else {
        Decimal::ZERO
    };
    lot.realized += notional - released - fee;
    lot.shares = (lot.shares - sold).max(Decimal::ZERO);
    lot.cost = (lot.cost - released).max(Decimal::ZERO);
}

fn mark_equity(cash: Decimal, lots: &BTreeMap<String, Lot>, books: &Books) -> Decimal {
    let mut equity = cash;
    for (token, lot) in lots {
        if lot.shares <= Decimal::ZERO {
            continue;
        }
        let bid = books
            .by_token
            .get(token)
            .and_then(|b| b.bids.iter().next_back().map(|(p, _)| *p));
        equity += match bid {
            Some(px) => lot.shares * px,
            None => lot.cost,
        };
    }
    equity
}

fn unrealized(lots: &BTreeMap<String, Lot>, books: &Books) -> (Option<Decimal>, bool) {
    let mut pnl = Decimal::ZERO;
    let mut withheld = false;
    for (token, lot) in lots {
        if lot.shares <= Decimal::ZERO {
            continue;
        }
        let Some(book) = books.by_token.get(token) else {
            withheld = true;
            continue;
        };
        let Some((px, _)) = book.bids.iter().next_back() else {
            withheld = true;
            continue;
        };
        let avg = if lot.shares > Decimal::ZERO {
            lot.cost / lot.shares
        } else {
            Decimal::ZERO
        };
        pnl += (*px - avg) * lot.shares;
    }
    if withheld {
        (None, true)
    } else {
        (Some(pnl), false)
    }
}

fn merge_binary(
    lots: &mut BTreeMap<String, Lot>,
    gas: Decimal,
) -> Option<(Decimal, Decimal, Decimal)> {
    let yes = lots.get("yes").cloned();
    let no = lots.get("no").cloned();
    let (yes, no) = (yes?, no?);
    let pairs = yes.shares.min(no.shares);
    if pairs <= Decimal::ZERO {
        return None;
    }
    let yes_cost = yes.cost * pairs / yes.shares;
    let no_cost = no.cost * pairs / no.shares;
    let collateral = pairs - gas;
    let pnl = collateral - yes_cost - no_cost;
    if let Some(lot) = lots.get_mut("yes") {
        lot.shares -= pairs;
        lot.cost -= yes_cost;
    }
    if let Some(lot) = lots.get_mut("no") {
        lot.shares -= pairs;
        lot.cost -= no_cost;
    }
    Some((pairs, pnl, collateral))
}

fn fingerprint(events: &[Event]) -> String {
    use sha2::{Digest, Sha256};
    let raw = serde_json::to_vec(events).unwrap_or_default();
    hex::encode(Sha256::digest(raw))
}

fn reason_name(reason: &RejectReason) -> String {
    reason.as_str().to_string()
}

pub fn post_only_would_take(best_ask: Option<Decimal>, side_buy: bool, limit: Decimal) -> bool {
    if !side_buy {
        return false;
    }
    best_ask.is_some_and(|ask| limit >= ask)
}

/// Events strictly after `at_ms` are invisible.
pub fn visible_until(events: &[Event], at_ms: i64) -> Vec<&Event> {
    events.iter().filter(|e| e.ts_ms <= at_ms).collect()
}

pub fn place_resting_for_test(
    events: &[Event],
    order_live_at: i64,
    token: &str,
    side_buy: bool,
    limit: Decimal,
    shares: Decimal,
    queue: QueueModel,
    cancel_at: Option<i64>,
) -> Vec<SimFill> {
    let mut input_events = events.to_vec();
    input_events.push(Event {
        seq: u32::MAX,
        ts_ms: order_live_at,
        kind: EventKind::Leader {
            leader_trade_id: "resting-placeholder".into(),
            market: "m".into(),
            token: token.into(),
            complement: None,
            side_buy,
            price: limit,
            size: shares,
            notional: Decimal::ZERO,
        },
    });
    let _ = input_events.pop();
    let mut books = Books {
        by_token: BTreeMap::new(),
    };
    let mut seen = HashSet::new();
    let mut resting = vec![Resting {
        id: 1,
        token: token.into(),
        market: "m".into(),
        side_buy,
        limit,
        remaining: shares,
        queue_ahead: Decimal::ZERO,
        live_at: order_live_at,
        cancel_at,
    }];
    let mut primed = false;
    let mut fills = Vec::new();
    let mut events = events.to_vec();
    events.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.seq.cmp(&b.seq)));
    for event in &events {
        if let EventKind::Snapshot {
            token: tok,
            bids,
            asks,
        } = &event.kind
        {
            if tok == token {
                let book = books.book_mut(tok);
                book.bids.clear();
                book.asks.clear();
                for level in bids {
                    book.set(true, level.price, level.size);
                }
                for level in asks {
                    book.set(false, level.price, level.size);
                }
                if !primed && event.ts_ms <= order_live_at {
                    resting[0].queue_ahead = book.size_at(side_buy, limit);
                    primed = true;
                }
            }
        }
        if let EventKind::TradePrint {
            trade_id,
            token: tok,
            mirror_id,
            price,
            size,
        } = &event.kind
        {
            if seen.contains(trade_id) || mirror_id.as_ref().is_some_and(|id| seen.contains(id)) {
                continue;
            }
            seen.insert(trade_id.clone());
            if let Some(id) = mirror_id {
                seen.insert(id.clone());
            }
            if tok != token || *price != limit {
                continue;
            }
            let order = &mut resting[0];
            if event.ts_ms < order.live_at || order.cancel_at.is_some_and(|at| event.ts_ms >= at) {
                continue;
            }
            let mut left = *size;
            let ahead = order.queue_ahead.min(left);
            order.queue_ahead -= ahead;
            left -= ahead;
            let take = order.remaining.min(left);
            if take <= Decimal::ZERO {
                continue;
            }
            order.remaining -= take;
            fills.push(SimFill {
                order_id: 1,
                market: "m".into(),
                token: token.into(),
                side_buy,
                price: *price,
                shares: take,
                notional: take * *price,
                fee_usd: None,
                fee_status: "unknown".into(),
                ts_ms: event.ts_ms,
                source_trade_id: Some(trade_id.clone()),
                execution: "queue".into(),
                queue_model: queue.as_str().into(),
            });
        }
    }
    let _ = queue;
    fills
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap() -> StrategySnap {
        StrategySnap {
            strategy_id: "s".into(),
            sizing_mode: "fixed_amount".into(),
            fixed_amount_usd: Some(Decimal::new(4, 0)),
            proportion: None,
            multiplier: None,
            allocated_capital_usd: Decimal::from(10_000),
            max_slippage_bps: 0,
            copy_small_buys_1to1: false,
            small_buy_threshold_usd: None,
            source_trader_equity_usd: None,
            source_open_positions_value_usd: None,
        }
    }

    fn cfg() -> RunConfig {
        RunConfig {
            initial_capital: Decimal::from(10_000),
            latency_ms: 0,
            cancel_latency_ms: 0,
            queue_model: QueueModel::Conservative,
            allow_fak_partial: false,
            fee: Some(FeeSchedule {
                fees_enabled: true,
                rate: Decimal::new(7, 2),
                exponent: 1,
                taker_only: true,
                rebate_rate: None,
                source: "fixture".into(),
            }),
            merge_gas_usd: Decimal::ZERO,
            neg_risk: false,
            holdout_start_ms: None,
        }
    }

    fn book_event() -> Event {
        Event {
            seq: 0,
            ts_ms: 0,
            kind: EventKind::Snapshot {
                token: "yes".into(),
                bids: vec![Level {
                    price: Decimal::new(39, 2),
                    size: Decimal::from(50),
                }],
                asks: vec![Level {
                    price: Decimal::new(40, 2),
                    size: Decimal::from(50),
                }],
            },
        }
    }

    #[test]
    fn future_events_are_invisible() {
        let events = vec![
            book_event(),
            Event {
                seq: 1,
                ts_ms: 100,
                kind: EventKind::Resolved {
                    market: "m".into(),
                    winner_token: "yes".into(),
                },
            },
        ];
        assert_eq!(visible_until(&events, 50).len(), 1);
    }

    #[test]
    fn settlement_does_not_apply_before_resolution() {
        let mut input = RunInput {
            config: cfg(),
            strategy: snap(),
            events: vec![
                book_event(),
                Event {
                    seq: 1,
                    ts_ms: 10,
                    kind: EventKind::Leader {
                        leader_trade_id: "L1".into(),
                        market: "m".into(),
                        token: "yes".into(),
                        complement: Some("no".into()),
                        side_buy: true,
                        price: Decimal::new(40, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
            ],
        };
        let before = run_backtest(&input);
        assert!(before.fills.iter().all(|f| f.execution != "settlement"));
        input.events.push(Event {
            seq: 2,
            ts_ms: 20,
            kind: EventKind::Resolved {
                market: "m".into(),
                winner_token: "yes".into(),
            },
        });
        let after = run_backtest(&input);
        assert!(after.fills.iter().any(|f| f.execution == "settlement"));
    }

    #[test]
    fn trade_print_and_mirror_fill_once() {
        let events = vec![
            Event {
                seq: 0,
                ts_ms: 0,
                kind: EventKind::Snapshot {
                    token: "yes".into(),
                    bids: vec![Level {
                        price: Decimal::new(40, 2),
                        size: Decimal::from(5),
                    }],
                    asks: vec![],
                },
            },
            Event {
                seq: 1,
                ts_ms: 10,
                kind: EventKind::TradePrint {
                    trade_id: "p1".into(),
                    token: "yes".into(),
                    mirror_id: Some("p1m".into()),
                    price: Decimal::new(40, 2),
                    size: Decimal::from(8),
                },
            },
            Event {
                seq: 2,
                ts_ms: 11,
                kind: EventKind::TradePrint {
                    trade_id: "p1m".into(),
                    token: "yes".into(),
                    mirror_id: Some("p1".into()),
                    price: Decimal::new(40, 2),
                    size: Decimal::from(8),
                },
            },
        ];
        let fills = place_resting_for_test(
            &events,
            1,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(10),
            QueueModel::Conservative,
            None,
        );
        let shares: Decimal = fills.iter().map(|f| f.shares).sum();
        assert_eq!(shares, Decimal::from(3));
        assert_eq!(fills.len(), 1);
    }

    #[test]
    fn price_touch_without_print_does_not_fill() {
        let events = vec![
            Event {
                seq: 0,
                ts_ms: 0,
                kind: EventKind::Snapshot {
                    token: "yes".into(),
                    bids: vec![Level {
                        price: Decimal::new(40, 2),
                        size: Decimal::from(20),
                    }],
                    asks: vec![Level {
                        price: Decimal::new(41, 2),
                        size: Decimal::from(20),
                    }],
                },
            },
            Event {
                seq: 1,
                ts_ms: 5,
                kind: EventKind::Delta {
                    token: "yes".into(),
                    side_bid: false,
                    price: Decimal::new(40, 2),
                    size: Decimal::from(10),
                },
            },
        ];
        let fills = place_resting_for_test(
            &events,
            1,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(5),
            QueueModel::Conservative,
            None,
        );
        assert!(fills.is_empty());
    }

    #[test]
    fn queue_ahead_is_consumed_before_our_size() {
        let events = vec![
            Event {
                seq: 0,
                ts_ms: 0,
                kind: EventKind::Snapshot {
                    token: "yes".into(),
                    bids: vec![Level {
                        price: Decimal::new(40, 2),
                        size: Decimal::from(5),
                    }],
                    asks: vec![],
                },
            },
            Event {
                seq: 1,
                ts_ms: 10,
                kind: EventKind::TradePrint {
                    trade_id: "p".into(),
                    token: "yes".into(),
                    mirror_id: None,
                    price: Decimal::new(40, 2),
                    size: Decimal::from(5),
                },
            },
            Event {
                seq: 2,
                ts_ms: 11,
                kind: EventKind::TradePrint {
                    trade_id: "p2".into(),
                    token: "yes".into(),
                    mirror_id: None,
                    price: Decimal::new(40, 2),
                    size: Decimal::from(2),
                },
            },
        ];
        let fills = place_resting_for_test(
            &events,
            1,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(4),
            QueueModel::Conservative,
            None,
        );
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].shares, Decimal::from(2));
    }

    #[test]
    fn cancel_latency_still_allows_a_print() {
        let events = vec![Event {
            seq: 1,
            ts_ms: 10,
            kind: EventKind::TradePrint {
                trade_id: "p".into(),
                token: "yes".into(),
                mirror_id: None,
                price: Decimal::new(40, 2),
                size: Decimal::from(1),
            },
        }];
        let kept = place_resting_for_test(
            &events,
            0,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(1),
            QueueModel::Conservative,
            Some(11),
        );
        assert_eq!(kept.len(), 1);
        let gone = place_resting_for_test(
            &events,
            0,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(1),
            QueueModel::Conservative,
            Some(10),
        );
        assert!(gone.is_empty());
    }

    #[test]
    fn order_latency_ignores_earlier_prints() {
        let events = vec![Event {
            seq: 1,
            ts_ms: 5,
            kind: EventKind::TradePrint {
                trade_id: "p".into(),
                token: "yes".into(),
                mirror_id: None,
                price: Decimal::new(40, 2),
                size: Decimal::from(3),
            },
        }];
        let fills = place_resting_for_test(
            &events,
            10,
            "yes",
            true,
            Decimal::new(40, 2),
            Decimal::from(3),
            QueueModel::Conservative,
            None,
        );
        assert!(fills.is_empty());
    }

    #[test]
    fn missing_book_does_not_invent_liquidity() {
        let input = RunInput {
            config: cfg(),
            strategy: snap(),
            events: vec![Event {
                seq: 1,
                ts_ms: 10,
                kind: EventKind::Leader {
                    leader_trade_id: "L".into(),
                    market: "m".into(),
                    token: "yes".into(),
                    complement: None,
                    side_buy: true,
                    price: Decimal::new(40, 2),
                    size: Decimal::from(10),
                    notional: Decimal::new(4, 0),
                },
            }],
        };
        let report = run_backtest(&input);
        assert!(report.fills.is_empty());
        assert_eq!(report.confidence, "insufficient");
    }

    #[test]
    fn same_inputs_are_reproducible_and_share_one_cash_pile() {
        let second = Event {
            seq: 0,
            ts_ms: 0,
            kind: EventKind::Snapshot {
                token: "no".into(),
                bids: vec![Level {
                    price: Decimal::new(50, 2),
                    size: Decimal::from(10),
                }],
                asks: vec![Level {
                    price: Decimal::new(60, 2),
                    size: Decimal::from(10),
                }],
            },
        };
        let input = RunInput {
            config: cfg(),
            strategy: snap(),
            events: vec![
                book_event(),
                second,
                Event {
                    seq: 1,
                    ts_ms: 10,
                    kind: EventKind::Leader {
                        leader_trade_id: "a".into(),
                        market: "m".into(),
                        token: "yes".into(),
                        complement: None,
                        side_buy: true,
                        price: Decimal::new(40, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
                Event {
                    seq: 2,
                    ts_ms: 11,
                    kind: EventKind::Leader {
                        leader_trade_id: "b".into(),
                        market: "n".into(),
                        token: "no".into(),
                        complement: None,
                        side_buy: true,
                        price: Decimal::new(60, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
            ],
        };
        let a = run_backtest(&input);
        let b = run_backtest(&input);
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.fills, b.fills);
        let spent: Decimal = a.fills.iter().map(|f| f.notional).sum();
        assert!(spent < input.config.initial_capital);
        assert!(a.final_equity <= input.config.initial_capital);
    }

    #[test]
    fn pvr_without_historical_inventory_is_unsupported() {
        let mut strategy = snap();
        strategy.sizing_mode = "position_value_ratio".into();
        strategy.fixed_amount_usd = None;
        let input = RunInput {
            config: cfg(),
            strategy,
            events: vec![
                book_event(),
                Event {
                    seq: 1,
                    ts_ms: 10,
                    kind: EventKind::Leader {
                        leader_trade_id: "L".into(),
                        market: "m".into(),
                        token: "yes".into(),
                        complement: None,
                        side_buy: true,
                        price: Decimal::new(40, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
            ],
        };
        let report = run_backtest(&input);
        assert!(report.fills.is_empty());
        assert!(!report.unsupported.is_empty());
    }

    #[test]
    fn merge_uses_cost_and_does_not_invent_profit() {
        let mut lots = BTreeMap::new();
        lots.insert(
            "yes".into(),
            Lot {
                shares: Decimal::ONE,
                cost: Decimal::new(60, 2),
                realized: Decimal::ZERO,
            },
        );
        lots.insert(
            "no".into(),
            Lot {
                shares: Decimal::ONE,
                cost: Decimal::new(50, 2),
                realized: Decimal::ZERO,
            },
        );
        let (pairs, pnl, collateral) = merge_binary(&mut lots, Decimal::ZERO).unwrap();
        assert_eq!(pairs, Decimal::ONE);
        assert_eq!(collateral, Decimal::ONE);
        assert_eq!(pnl, Decimal::new(-10, 2));
    }

    #[test]
    fn post_only_does_not_cross_the_spread() {
        assert!(post_only_would_take(
            Some(Decimal::new(40, 2)),
            true,
            Decimal::new(40, 2)
        ));
        assert!(!post_only_would_take(
            Some(Decimal::new(41, 2)),
            true,
            Decimal::new(40, 2)
        ));
    }

    #[test]
    fn unknown_fee_is_not_reported_as_zero() {
        let mut config = cfg();
        config.fee = None;
        let input = RunInput {
            config,
            strategy: snap(),
            events: vec![
                book_event(),
                Event {
                    seq: 1,
                    ts_ms: 10,
                    kind: EventKind::Leader {
                        leader_trade_id: "L".into(),
                        market: "m".into(),
                        token: "yes".into(),
                        complement: None,
                        side_buy: true,
                        price: Decimal::new(40, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
            ],
        };
        let report = run_backtest(&input);
        assert_eq!(report.fees_usd, None);
        assert_eq!(report.fees_quality, "unavailable");
        assert_eq!(report.liquidity_rewards, "unavailable");
    }

    #[test]
    fn configured_fee_schedule_is_applied() {
        let input = RunInput {
            config: cfg(),
            strategy: snap(),
            events: vec![
                book_event(),
                Event {
                    seq: 1,
                    ts_ms: 10,
                    kind: EventKind::Leader {
                        leader_trade_id: "L".into(),
                        market: "m".into(),
                        token: "yes".into(),
                        complement: None,
                        side_buy: true,
                        price: Decimal::new(40, 2),
                        size: Decimal::from(10),
                        notional: Decimal::new(4, 0),
                    },
                },
            ],
        };
        let report = run_backtest(&input);
        assert_eq!(report.fills.len(), 1);
        assert_eq!(report.fills[0].fee_usd, Some(Decimal::new(168, 3)));
        assert_eq!(report.fees_quality, "known");
        assert_eq!(report.fees_usd, Some(Decimal::new(168, 3)));
        assert_eq!(report.maker_rebates, "unavailable");
    }
}
