//! Residual position policy and auditable decision engine.
//!
//! Timeout changes lifecycle policy. It does not force a market sell.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    buy_on_tick, dec, friction, max_second_leg_price, pair_ok, post_only_bid, Book, EngineState,
    GdsmConfig, Inventory, InventoryPhase, Leg, MarketSnap, Regime, SimMode,
};

fn zero() -> Decimal {
    Decimal::ZERO
}

fn one() -> Decimal {
    Decimal::ONE
}

fn min_d(a: Decimal, b: Decimal) -> Decimal {
    if a < b {
        a
    } else {
        b
    }
}

fn fee_on(notional: Decimal, bps: i32) -> Decimal {
    notional * Decimal::from(bps) / Decimal::from(10_000)
}

/// Persisted per-strategy residual management policy.
///
/// Existing configs without this field deserialize as `ManualReview` so
/// `unwind_enabled=false` strategies do not start selling after upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResidualPolicy {
    WaitForSecondLeg,
    ControlledUnwind,
    #[default]
    ManualReview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidualAction {
    ContinueWaiting,
    QuoteSecondLeg,
    /// Sell some or all of the unpaired first leg into the bid, including a justified loss.
    SellFirstLeg,
    PartialUnwind,
    FullUnwind,
    RequireManualReview,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ResidualEvaluation {
    pub condition_id: String,
    pub event_group: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub yes_avg: Decimal,
    pub no_avg: Decimal,
    pub executable_bid_yes: Option<Decimal>,
    pub executable_ask_yes: Option<Decimal>,
    pub executable_bid_no: Option<Decimal>,
    pub executable_ask_no: Option<Decimal>,
    pub missing_leg: Option<String>,
    pub missing_leg_ask: Option<Decimal>,
    pub max_second_leg_price: Option<Decimal>,
    pub estimated_pair_cost: Option<Decimal>,
    pub expected_merge_proceeds: Option<Decimal>,
    pub expected_pair_profit: Option<Decimal>,
    pub unwind_shares: Decimal,
    pub estimated_unwind_proceeds: Option<Decimal>,
    pub estimated_unwind_pnl: Option<Decimal>,
    pub remaining_capital_at_risk: Decimal,
    pub secs_since_first_fill: Option<i64>,
    pub secs_since_last_fill: Option<i64>,
    pub residual_age_secs: Option<i64>,
    pub policy: ResidualPolicy,
    pub action: ResidualAction,
    pub rejection_reason: String,
    pub ts: i64,
    /// `hold` | `sell` | `buy_second_leg`. Present on every evaluation, including holds.
    #[serde(default)]
    pub decision: String,
    /// Why the other two actions were not taken.
    #[serde(default)]
    pub rejected: Vec<String>,
    /// Fill-sim mode used as the management profile when `adaptive_unpaired` is on.
    #[serde(default)]
    pub sim_mode: String,
    #[serde(default)]
    pub sell_roi: Option<String>,
    /// Hint for the next review. The paper tick still re-reads the book every cycle.
    #[serde(default)]
    pub next_review_secs: i64,
}

impl ResidualPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitForSecondLeg => "wait_for_second_leg",
            Self::ControlledUnwind => "controlled_unwind",
            Self::ManualReview => "manual_review",
        }
    }
}

/// Effective policy: explicit config wins; otherwise `unwind_enabled` maps to
/// controlled unwind only when a loss budget is set.
pub fn effective_policy(cfg: &GdsmConfig) -> ResidualPolicy {
    // Hold-first never unwinds and never hands the residual to a timeout policy.
    if super::hold_first::enabled(cfg) {
        return ResidualPolicy::WaitForSecondLeg;
    }
    match cfg.residual_policy {
        ResidualPolicy::ControlledUnwind => {
            if cfg.unwind_enabled && cfg.unwind_max_loss_usd > zero() {
                ResidualPolicy::ControlledUnwind
            } else {
                ResidualPolicy::ManualReview
            }
        }
        other => other,
    }
}

pub fn heavy_leg(inv: &Inventory) -> Option<Leg> {
    let eps = dec("0.0000001");
    let uy = inv.unpaired(Leg::Yes);
    let un = inv.unpaired(Leg::No);
    if uy > eps && un <= eps {
        Some(Leg::Yes)
    } else if un > eps && uy <= eps {
        Some(Leg::No)
    } else if uy > un && uy > eps {
        Some(Leg::Yes)
    } else if un > uy && un > eps {
        Some(Leg::No)
    } else {
        None
    }
}

fn second_leg_quote_ok(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    inv: &Inventory,
) -> (bool, Option<Decimal>, Option<Decimal>, Option<Decimal>) {
    let Some(filled) = heavy_leg(inv) else {
        return (false, None, None, None);
    };
    let avg = inv.avg(filled);
    let cap = max_second_leg_price(cfg, avg);
    let second = filled.other();
    let book = if second == Leg::Yes {
        &snap.yes
    } else {
        &snap.no
    };
    let ask = book.best_ask().map(|l| l.price);
    let flow = (snap.signed_flow.abs() / dec("1000")).min(dec("0.01"));
    let post =
        post_only_bid(book, Regime::Quiet, zero(), flow).and_then(|px| buy_on_tick(book, px));
    let Some(cap_px) = cap else {
        return (false, ask, None, None);
    };
    let Some(post_px) = post else {
        return (false, ask, Some(cap_px), None);
    };
    let candidate = min_d(post_px, cap_px);
    let Some(limit) = buy_on_tick(book, candidate) else {
        return (false, ask, Some(cap_px), Some(post_px));
    };
    let (yes, no) = match second {
        Leg::Yes => (limit, avg),
        Leg::No => (avg, limit),
    };
    (pair_ok(cfg, yes, no), ask, Some(cap_px), Some(limit))
}

/// Executable bid-side VWAP for `shares`. None if the visible book cannot fill.
pub fn bid_side_vwap(book: &Book, shares: Decimal) -> Option<Decimal> {
    if shares <= zero() {
        return None;
    }
    let mut left = shares;
    let mut proceeds = zero();
    let mut levels = book.bids.clone();
    levels.sort_by(|a, b| b.price.cmp(&a.price));
    for level in levels {
        if level.size <= zero() || level.price <= zero() {
            continue;
        }
        let take = min_d(left, level.size);
        proceeds += take * level.price;
        left -= take;
        if left <= dec("0.0000001") {
            return Some(proceeds / shares);
        }
    }
    None
}

fn unwind_preview(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    inv: &Inventory,
    shares: Decimal,
) -> (Option<Decimal>, Option<Decimal>) {
    let Some(heavy) = heavy_leg(inv) else {
        return (None, None);
    };
    let available = inv.unpaired(heavy);
    let size = min_d(shares, available);
    if size <= zero() {
        return (None, None);
    }
    let book = if heavy == Leg::Yes {
        &snap.yes
    } else {
        &snap.no
    };
    let Some(px) = bid_side_vwap(book, size) else {
        return (None, None);
    };
    let notional = px * size;
    let fee = fee_on(notional, cfg.fee_bps);
    let proceeds = notional - fee;
    let cost = size * inv.avg(heavy);
    (Some(proceeds), Some(proceeds - cost))
}

fn pair_preview(
    cfg: &GdsmConfig,
    inv: &Inventory,
    second_limit: Decimal,
) -> (Option<Decimal>, Option<Decimal>, Option<Decimal>) {
    let Some(filled) = heavy_leg(inv) else {
        return (None, None, None);
    };
    let shares = inv.unpaired(filled);
    if shares <= zero() {
        return (None, None, None);
    }
    let (yes, no) = match filled {
        Leg::Yes => (inv.avg(Leg::Yes), second_limit),
        Leg::No => (second_limit, inv.avg(Leg::No)),
    };
    let pair_cost = yes + no + friction(cfg, yes, no);
    let merge = shares * (one() - cfg.merge_fee_per_share);
    let profit = shares * (one() - pair_cost);
    (Some(pair_cost), Some(merge), Some(profit))
}

/// Evaluate one residual market. Pure: does not mutate engine state.
/// `sim` is the fill model. It also selects adaptive thresholds when
/// `config.adaptive_unpaired` is set. Existing callers keep today's actions.
pub fn evaluate(
    cfg: &GdsmConfig,
    inv: &Inventory,
    snap: Option<&MarketSnap>,
    now: i64,
) -> ResidualEvaluation {
    evaluate_for(cfg, SimMode::Conservative, inv, snap, now)
}

pub fn evaluate_for(
    cfg: &GdsmConfig,
    sim: SimMode,
    inv: &Inventory,
    snap: Option<&MarketSnap>,
    now: i64,
) -> ResidualEvaluation {
    let policy = effective_policy(cfg);
    let heavy = heavy_leg(inv);
    let missing = heavy.map(|l| format!("{:?}", l.other()).to_ascii_lowercase());
    let (yes_bid, yes_ask, no_bid, no_ask) = match snap {
        Some(s) => (
            s.yes.best_bid().map(|l| l.price),
            s.yes.best_ask().map(|l| l.price),
            s.no.best_bid().map(|l| l.price),
            s.no.best_ask().map(|l| l.price),
        ),
        None => (None, None, None, None),
    };
    let avg_filled = heavy.map(|l| inv.avg(l)).unwrap_or(zero());
    let cap = if avg_filled > zero() {
        max_second_leg_price(cfg, avg_filled)
    } else {
        None
    };
    let (can_quote, missing_ask, _, second_limit) = match snap {
        Some(s) => second_leg_quote_ok(s, cfg, inv),
        None => (false, None, cap, None),
    };
    let (pair_cost, merge_proceeds, pair_profit) = match second_limit {
        Some(px) => pair_preview(cfg, inv, px),
        None => (None, None, None),
    };
    let unwind_cap_shares = heavy
        .map(|l| {
            let available = inv.unpaired(l);
            let frac = if cfg.unwind_max_fraction > zero() {
                min_d(cfg.unwind_max_fraction, one())
            } else {
                one()
            };
            (available * frac).max(zero())
        })
        .unwrap_or(zero());
    let (unwind_proceeds, unwind_pnl) = match snap {
        Some(s) if unwind_cap_shares > zero() => unwind_preview(s, cfg, inv, unwind_cap_shares),
        _ => (None, None),
    };
    let capital_at_risk = inv.unpaired_cost();
    let first_fill = inv.first_fill_ts.or(inv.unpaired_since);
    let last_fill = inv.last_fill_ts.or(inv.unpaired_since);
    let residual_age = inv.unpaired_since.map(|t| (now - t).max(0));

    let mut action = ResidualAction::ContinueWaiting;
    let mut reason = "hold residual; no policy action".to_string();

    if heavy.is_none() {
        action = ResidualAction::RequireManualReview;
        reason = "no unpaired inventory to manage".into();
    } else if can_quote && second_limit.is_some() {
        action = ResidualAction::QuoteSecondLeg;
        reason = "pair economics allow a post-only second-leg bid".into();
    } else {
        match policy {
            ResidualPolicy::WaitForSecondLeg => {
                action = ResidualAction::ContinueWaiting;
                if snap.is_none() {
                    reason = "market data unavailable; keep waiting for second leg".into();
                } else if cap.is_none() {
                    reason = "filled-leg average leaves no economic second-leg cap".into();
                } else if missing_ask.is_some_and(|ask| cap.is_some_and(|c| ask > c)) {
                    reason = "second-leg ask is above the inventory-aware cap; wait".into();
                } else {
                    reason = "second-leg post-only bid is not currently executable; wait".into();
                }
            }
            ResidualPolicy::ManualReview => {
                action = ResidualAction::RequireManualReview;
                reason = "residual_policy=manual_review; operator exit required".into();
            }
            ResidualPolicy::ControlledUnwind => match (unwind_proceeds, unwind_pnl) {
                (None, _) => {
                    action = ResidualAction::ContinueWaiting;
                    reason =
                        "controlled unwind unavailable: insufficient bid-side liquidity".into();
                }
                (Some(_), Some(pnl)) => {
                    let loss = if pnl < zero() { -pnl } else { zero() };
                    if cfg.unwind_max_loss_usd <= zero() {
                        action = ResidualAction::RequireManualReview;
                        reason = "controlled unwind requires unwind_max_loss_usd > 0".into();
                    } else if loss > cfg.unwind_max_loss_usd {
                        let available = heavy.map(|l| inv.unpaired(l)).unwrap_or(zero());
                        let avg = avg_filled.max(dec("0.0001"));
                        let max_loss_shares = (cfg.unwind_max_loss_usd / avg).min(available);
                        if max_loss_shares > dec("0.01") && max_loss_shares < available {
                            if let Some(s) = snap {
                                let (_, part_pnl) = unwind_preview(s, cfg, inv, max_loss_shares);
                                if part_pnl.is_some_and(|p| {
                                    let l = if p < zero() { -p } else { zero() };
                                    l <= cfg.unwind_max_loss_usd
                                }) {
                                    action = ResidualAction::PartialUnwind;
                                    reason = "full unwind exceeds max loss; partial reduction within budget".into();
                                } else {
                                    action = ResidualAction::RequireManualReview;
                                    reason = "unwind loss exceeds unwind_max_loss_usd".into();
                                }
                            } else {
                                action = ResidualAction::RequireManualReview;
                                reason = "unwind loss exceeds unwind_max_loss_usd".into();
                            }
                        } else {
                            action = ResidualAction::RequireManualReview;
                            reason = "unwind loss exceeds unwind_max_loss_usd".into();
                        }
                    } else if unwind_cap_shares + dec("0.0000001")
                        >= heavy.map(|l| inv.unpaired(l)).unwrap_or(zero())
                    {
                        action = ResidualAction::FullUnwind;
                        reason = "controlled unwind: executable bid-side loss within budget".into();
                    } else {
                        action = ResidualAction::PartialUnwind;
                        reason = "controlled unwind: reduce unpaired inventory within fraction and loss budget".into();
                    }
                }
                _ => {
                    action = ResidualAction::ContinueWaiting;
                    reason = "unwind mark unavailable".into();
                }
            },
        }
    }

    let mut ev = ResidualEvaluation {
        condition_id: inv.condition_id.clone(),
        event_group: inv.event_group.clone(),
        yes_shares: inv.yes_shares,
        no_shares: inv.no_shares,
        yes_avg: inv.avg(Leg::Yes),
        no_avg: inv.avg(Leg::No),
        executable_bid_yes: yes_bid,
        executable_ask_yes: yes_ask,
        executable_bid_no: no_bid,
        executable_ask_no: no_ask,
        missing_leg: missing,
        missing_leg_ask: missing_ask,
        max_second_leg_price: cap,
        estimated_pair_cost: pair_cost,
        expected_merge_proceeds: merge_proceeds,
        expected_pair_profit: pair_profit,
        unwind_shares: unwind_cap_shares,
        estimated_unwind_proceeds: unwind_proceeds,
        estimated_unwind_pnl: unwind_pnl,
        remaining_capital_at_risk: capital_at_risk,
        secs_since_first_fill: first_fill.map(|t| (now - t).max(0)),
        secs_since_last_fill: last_fill.map(|t| (now - t).max(0)),
        residual_age_secs: residual_age,
        policy,
        action,
        rejection_reason: reason,
        ts: now,
        decision: String::new(),
        rejected: Vec::new(),
        sim_mode: sim_label(sim).into(),
        sell_roi: None,
        next_review_secs: 0,
    };
    if super::hold_first::adaptive_selling_enabled(cfg) {
        apply_adaptive(&mut ev, cfg, sim, inv, snap, now);
    } else {
        ev.decision = decision_label(ev.action).into();
    }
    ev
}

fn sim_label(sim: SimMode) -> &'static str {
    match sim {
        SimMode::Conservative => "conservative",
        SimMode::Optimistic => "optimistic",
    }
}

fn decision_label(action: ResidualAction) -> &'static str {
    match action {
        ResidualAction::QuoteSecondLeg => "buy_second_leg",
        ResidualAction::SellFirstLeg
        | ResidualAction::PartialUnwind
        | ResidualAction::FullUnwind => "sell",
        ResidualAction::ContinueWaiting | ResidualAction::RequireManualReview => "hold",
    }
}

struct AdaptiveLimits {
    min_roi: Decimal,
    min_pnl: Decimal,
    next_review_secs: i64,
}

fn adaptive_limits(sim: SimMode) -> AdaptiveLimits {
    match sim {
        SimMode::Optimistic => AdaptiveLimits {
            min_roi: dec("0.04"),
            min_pnl: dec("0.50"),
            next_review_secs: 300,
        },
        SimMode::Conservative => AdaptiveLimits {
            min_roi: dec("0.12"),
            min_pnl: dec("2"),
            next_review_secs: 900,
        },
    }
}

/// Shares the book can actually take, and the volume-weighted price.
fn take_levels(
    levels: &[super::engine::Level],
    shares: Decimal,
    bids: bool,
) -> Option<(Decimal, Decimal)> {
    if shares <= zero() {
        return None;
    }
    let mut ranked = levels.to_vec();
    if bids {
        ranked.sort_by(|a, b| b.price.cmp(&a.price));
    } else {
        ranked.sort_by(|a, b| a.price.cmp(&b.price));
    }
    let mut left = shares;
    let mut notional = zero();
    let mut taken = zero();
    for level in ranked {
        if level.size <= zero() || level.price <= zero() {
            continue;
        }
        let take = min_d(left, level.size);
        notional += take * level.price;
        taken += take;
        left -= take;
        if left <= dec("0.0000001") {
            break;
        }
    }
    if taken <= dec("0.0000001") {
        return None;
    }
    Some((taken, notional / taken))
}

fn apply_adaptive(
    ev: &mut ResidualEvaluation,
    cfg: &GdsmConfig,
    sim: SimMode,
    inv: &Inventory,
    snap: Option<&MarketSnap>,
    now: i64,
) {
    let limits = adaptive_limits(sim);
    ev.next_review_secs = limits.next_review_secs;
    ev.sim_mode = sim_label(sim).into();
    // The residual quote that ran before this overlay prices a capped bid.
    // Pair cost and pair profit below must describe the ask the decision uses.
    ev.estimated_pair_cost = None;
    ev.expected_pair_profit = None;
    let Some(heavy) = heavy_leg(inv) else {
        ev.decision = "hold".into();
        return;
    };
    let Some(snap) = snap else {
        ev.action = ResidualAction::ContinueWaiting;
        ev.rejection_reason = "market data unavailable; hold, no sell and no second-leg bid".into();
        ev.rejected = vec![
            "sell: no executable bid".into(),
            "buy_second_leg: no executable ask".into(),
        ];
        ev.decision = "hold".into();
        return;
    };
    if snap.book_ts + cfg.book_stale_secs < now {
        ev.action = ResidualAction::ContinueWaiting;
        ev.rejection_reason = "quotes are stale; hold until the book is fresh".into();
        ev.rejected = vec!["sell: stale bid".into(), "buy_second_leg: stale ask".into()];
        ev.decision = "hold".into();
        return;
    }
    let unpaired = inv.unpaired(heavy);
    let avg = inv.avg(heavy);
    let (own_book, other_book) = match heavy {
        Leg::Yes => (&snap.yes, &snap.no),
        Leg::No => (&snap.no, &snap.yes),
    };
    let sell = take_levels(&own_book.bids, unpaired, true);
    let buy = take_levels(&other_book.asks, unpaired, false);

    let mut sell_ok = false;
    let mut sell_pnl = None;
    let mut sell_shares = zero();
    let sell_reject;
    if let Some((taken, vwap)) = sell {
        let notional = vwap * taken;
        let fee = fee_on(notional, cfg.fee_bps);
        let pnl = notional - fee - taken * avg;
        let cost = taken * avg;
        let roi = if cost > zero() { pnl / cost } else { zero() };
        sell_pnl = Some(pnl);
        sell_shares = taken;
        ev.sell_roi = Some(roi.to_string());
        ev.estimated_unwind_proceeds = Some(notional - fee);
        ev.estimated_unwind_pnl = Some(pnl);
        ev.unwind_shares = taken;
        if pnl >= limits.min_pnl && roi >= limits.min_roi {
            sell_ok = true;
            sell_reject = format!("sell available: pnl {pnl} roi {roi} on {taken} @ {vwap}");
        } else {
            // 2026-12-10: there is no loss-percentage exit. A price decline is reported (loss
            // fraction, time to resolution) but never by itself a reason to sell: an exit must
            // clear the profit rule, i.e. be the better economic use of the position.
            let loss_frac = if pnl < zero() && cost > zero() {
                (-pnl) / cost
            } else {
                zero()
            };
            let life = (snap.end_ts - now).max(0);
            sell_reject = format!(
                "sell rejected: pnl {pnl} roi {roi} below the profit rule; loss fraction {loss_frac} and {life}s to resolution are not sell reasons"
            );
        }
    } else {
        sell_reject = "sell rejected: visible bid depth cannot take any of the position".into();
    }

    let mut buy_ok = false;
    let mut buy_profit_per = None;
    let mut buy_reject = "buy_second_leg: opposite ask is not inside pair economics".to_string();
    if let Some((taken, ask_vwap)) = buy {
        let (yes, no) = match heavy {
            Leg::Yes => (avg, ask_vwap),
            Leg::No => (ask_vwap, avg),
        };
        let all_in = yes + no + friction(cfg, yes, no);
        let profit = taken * (one() - all_in);
        ev.estimated_pair_cost = Some(all_in);
        ev.expected_pair_profit = Some(profit);
        if pair_ok(cfg, yes, no) {
            buy_ok = true;
            buy_profit_per = Some(one() - all_in);
            buy_reject = format!("second leg available at {ask_vwap}; pair {all_in}");
        } else {
            buy_reject = format!(
                "buy_second_leg rejected: pair cost {all_in} fails max_pair_cost {} or min edge {}",
                cfg.max_pair_cost, cfg.min_net_edge
            );
        }
    }

    let sell_per = sell_pnl.map(|pnl| {
        if sell_shares > zero() {
            pnl / sell_shares
        } else {
            zero()
        }
    });
    let choose_sell =
        sell_ok && (!buy_ok || sell_per.unwrap_or(zero()) > buy_profit_per.unwrap_or(zero()));
    // A profitable pair beats a profitable sale when the locked merge edge per share
    // is at least as large. Conservative prefers the pair on a tie.
    let choose_buy = buy_ok && !choose_sell;

    if choose_buy {
        ev.action = ResidualAction::QuoteSecondLeg;
        ev.decision = "buy_second_leg".into();
        ev.rejection_reason = buy_reject.clone();
        ev.rejected = vec![
            sell_reject,
            "hold rejected: second leg is the better locked edge".into(),
        ];
    } else if choose_sell {
        ev.action = ResidualAction::SellFirstLeg;
        ev.decision = "sell".into();
        ev.rejection_reason = sell_reject.clone();
        ev.rejected = vec![
            buy_reject,
            "hold rejected: exit is the better use of the position".into(),
        ];
    } else {
        // Neither lifting the ask nor selling clears the rules. A passive completion bid can
        // still rest at the opposite touch when the touch is inside the completion cap
        // (2026-12-10). Resting it lets the pair complete when a seller arrives; it is the
        // same capped second-leg bid `quote()` places, so the ceiling and edge still hold.
        let path = super::feasibility::assess_passive_completion_path(
            snap,
            cfg,
            heavy,
            avg,
            Decimal::from(cfg.first_leg_completion_gap_ticks),
        );
        if path.feasible {
            ev.action = ResidualAction::QuoteSecondLeg;
            ev.decision = "rest_second_leg".into();
            ev.rejection_reason = format!("passive completion: {}; {buy_reject}", path.detail);
            ev.rejected = vec![
                sell_reject,
                buy_reject,
                "hold rejected: a passive completion bid can rest inside the cap".into(),
            ];
            return;
        }
        ev.action = ResidualAction::ContinueWaiting;
        ev.decision = "hold".into();
        ev.rejection_reason = format!(
            "hold: {sell_reject}. {buy_reject}. Passive completion: {} ({}). Age {}s is not a reason to trade.",
            path.code,
            path.detail,
            ev.residual_age_secs.unwrap_or(0)
        );
        ev.rejected = vec![sell_reject, buy_reject];
    }
}

/// Persist a no-trade hold when the book cannot be used. Does not read bids or asks
/// and does not choose a sell or a second-leg buy.
pub fn record_untradable_hold(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    condition_id: &str,
    sim: SimMode,
    now: i64,
    reason: &str,
) {
    let Some(inv) = state.markets.get(condition_id).cloned() else {
        return;
    };
    if heavy_leg(&inv).is_none() {
        return;
    }
    let mut ev = evaluate_for(cfg, sim, &inv, None, now);
    ev.action = ResidualAction::ContinueWaiting;
    ev.decision = "hold".into();
    ev.rejection_reason = reason.to_string();
    ev.rejected = vec![reason.to_string()];
    ev.estimated_pair_cost = None;
    ev.expected_pair_profit = None;
    ev.expected_merge_proceeds = None;
    ev.estimated_unwind_pnl = None;
    ev.estimated_unwind_proceeds = None;
    ev.sell_roi = None;
    record_evaluation(state, ev);
}

pub fn record_evaluation(state: &mut EngineState, eval: ResidualEvaluation) {
    const CAP: usize = 64;
    let mut repeated = false;
    if let Some(inv) = state.markets.get_mut(&eval.condition_id) {
        repeated = inv.last_residual.as_ref().is_some_and(|last| {
            last.action == eval.action
                && last.decision == eval.decision
                && last.rejection_reason == eval.rejection_reason
        });
        inv.last_residual = Some(eval.clone());
    }
    // The log records changes of decision. The latest evaluation of every market is
    // always in `last_residual`.
    if repeated {
        return;
    }
    state.residual_log.push(eval);
    if state.residual_log.len() > CAP {
        let drop = state.residual_log.len() - CAP;
        state.residual_log.drain(0..drop);
    }
}

pub fn phase_after_timeout(cfg: &GdsmConfig, selling: bool) -> InventoryPhase {
    match effective_policy(cfg) {
        ResidualPolicy::WaitForSecondLeg => InventoryPhase::ResidualWaiting,
        ResidualPolicy::ControlledUnwind => {
            if selling {
                InventoryPhase::UnwindInProgress
            } else {
                InventoryPhase::UnwindRequired
            }
        }
        ResidualPolicy::ManualReview => InventoryPhase::ManualResidual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{legacy_policy_paper_10k, Book, Level, MarketSnap};

    fn inv_no(shares: &str, cost: &str) -> Inventory {
        let mut inv = Inventory::new("c1", "netanyahu", "Netanyahu Dec 13");
        inv.no_shares = dec(shares);
        inv.no_cost = dec(cost);
        inv.unpaired_since = Some(1_000);
        inv.first_fill_ts = Some(1_000);
        inv.last_fill_ts = Some(1_200);
        inv
    }

    fn snap(yes_bid: &str, yes_ask: &str, no_bid: &str, no_ask: &str) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "netanyahu".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes: Book {
                bids: vec![Level {
                    price: dec(yes_bid),
                    size: dec("200"),
                }],
                asks: vec![Level {
                    price: dec(yes_ask),
                    size: dec("200"),
                }],
                tick_size: dec("0.01"),
            },
            no: Book {
                bids: vec![Level {
                    price: dec(no_bid),
                    size: dec("200"),
                }],
                asks: vec![Level {
                    price: dec(no_ask),
                    size: dec("200"),
                }],
                tick_size: dec("0.01"),
            },
            trades: vec![],
            data_ok: true,
            book_ts: 10_000,
            venue_confirmed_ts: 0,
            jump: zero(),
            volatility: dec("0.01"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: 9_999_999,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        }
    }

    #[test]
    fn wait_policy_quotes_when_second_leg_economic() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
        let inv = inv_no("50", "20"); // avg 0.40, cap 0.57
        let s = snap("0.55", "0.58", "0.40", "0.43");
        let ev = evaluate(&cfg, &inv, Some(&s), 5_000);
        assert_eq!(ev.action, ResidualAction::QuoteSecondLeg);
        assert!(ev.max_second_leg_price.is_some());
    }

    #[test]
    fn wait_policy_holds_when_second_leg_not_quoteable() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
        let inv = inv_no("171.83", "64.35");
        let mut s = snap("0.62", "0.66", "0.36", "0.39");
        s.yes.bids.clear();
        s.yes.asks.clear();
        let ev = evaluate(&cfg, &inv, Some(&s), 1_000 + 172_801);
        assert_eq!(ev.action, ResidualAction::ContinueWaiting);
        assert_eq!(ev.policy, ResidualPolicy::WaitForSecondLeg);
    }

    #[test]
    fn manual_review_never_unwinds() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ManualReview;
        assert_eq!(effective_policy(&cfg), ResidualPolicy::ManualReview);
        let inv = inv_no("40", "16");
        let mut s = snap("0.90", "0.95", "0.20", "0.23");
        s.yes.bids.clear();
        s.yes.asks.clear();
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(ev.action, ResidualAction::RequireManualReview);
        assert_ne!(ev.action, ResidualAction::FullUnwind);
        assert_ne!(ev.action, ResidualAction::PartialUnwind);
    }

    fn uneconomic_yes(no_bid: &str, no_ask: &str) -> MarketSnap {
        let mut s = snap("0.90", "0.95", no_bid, no_ask);
        s.yes.bids.clear();
        s.yes.asks.clear();
        s
    }

    #[test]
    fn controlled_unwind_respects_max_loss() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("1");
        let inv = inv_no("100", "50");
        let s = uneconomic_yes("0.10", "0.12");
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert!(
            matches!(
                ev.action,
                ResidualAction::RequireManualReview | ResidualAction::PartialUnwind
            ),
            "{:?}",
            ev.action
        );
    }

    #[test]
    fn controlled_unwind_full_when_loss_within_budget() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        let inv = inv_no("10", "4");
        let s = uneconomic_yes("0.39", "0.41");
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(
            ev.action,
            ResidualAction::FullUnwind,
            "{}",
            ev.rejection_reason
        );
        assert!(ev.estimated_unwind_proceeds.is_some());
        assert!(ev.estimated_unwind_pnl.is_some());
    }

    #[test]
    fn unwind_unavailable_without_bids() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        let inv = inv_no("10", "4");
        let mut s = uneconomic_yes("0.39", "0.41");
        s.no.bids.clear();
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(ev.action, ResidualAction::ContinueWaiting);
        assert!(ev.rejection_reason.contains("liquidity"));
    }

    #[test]
    fn existing_unwind_flag_maps_to_controlled() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("25");
        assert_eq!(effective_policy(&cfg), ResidualPolicy::ControlledUnwind);
        cfg.unwind_enabled = false;
        assert_eq!(effective_policy(&cfg), ResidualPolicy::ManualReview);
    }

    #[test]
    fn controlled_unwind_partial_fraction() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        cfg.unwind_max_fraction = dec("0.5");
        let inv = inv_no("10", "4");
        let s = uneconomic_yes("0.39", "0.41");
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(
            ev.action,
            ResidualAction::PartialUnwind,
            "{}",
            ev.rejection_reason
        );
        assert_eq!(ev.unwind_shares, dec("5"));
    }

    #[test]
    fn timeout_does_not_equal_liquidation() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
        assert_eq!(
            phase_after_timeout(&cfg, false),
            InventoryPhase::ResidualWaiting
        );
        cfg.residual_policy = ResidualPolicy::ManualReview;
        assert_eq!(
            phase_after_timeout(&cfg, false),
            InventoryPhase::ManualResidual
        );
    }

    #[test]
    fn bid_vwap_walks_depth() {
        let book = Book {
            bids: vec![
                Level {
                    price: dec("0.40"),
                    size: dec("5"),
                },
                Level {
                    price: dec("0.38"),
                    size: dec("5"),
                },
            ],
            asks: vec![],
            tick_size: dec("0.01"),
        };
        let vwap = bid_side_vwap(&book, dec("10")).unwrap();
        assert_eq!(vwap, dec("0.39"));
        assert!(bid_side_vwap(&book, dec("11")).is_none());
    }

    fn inv_yes(shares: &str, cost: &str, since: i64) -> Inventory {
        let mut inv = Inventory::new("c1", "g", "title");
        inv.yes_shares = dec(shares);
        inv.yes_cost = dec(cost);
        inv.unpaired_since = Some(since);
        inv.first_fill_ts = Some(since);
        inv.last_fill_ts = Some(since);
        inv.phase = InventoryPhase::SecondLegCompletion;
        inv
    }

    fn fresh(mut s: MarketSnap, now: i64, end: i64) -> MarketSnap {
        s.book_ts = now;
        s.end_ts = end;
        s
    }

    #[test]
    fn adaptive_off_does_not_sell_a_profitable_first_leg() {
        let cfg = legacy_policy_paper_10k();
        assert!(!cfg.adaptive_unpaired);
        let inv = inv_yes("100", "50", 1_000);
        let s = fresh(
            snap("0.55", "0.56", "0.40", "0.70"),
            2_000,
            2_000 + 60 * 86_400,
        );
        let ev = evaluate_for(&cfg, SimMode::Optimistic, &inv, Some(&s), 2_000);
        assert_ne!(ev.action, ResidualAction::SellFirstLeg);
        assert_eq!(ev.decision, "buy_second_leg");
    }

    #[test]
    fn optimistic_takes_a_smaller_profit_than_conservative() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let s = fresh(snap("0.55", "0.56", "0.40", "0.70"), now, now + 60 * 86_400);
        let opt = evaluate_for(&cfg, SimMode::Optimistic, &inv, Some(&s), now);
        let con = evaluate_for(&cfg, SimMode::Conservative, &inv, Some(&s), now);
        assert_eq!(
            opt.action,
            ResidualAction::SellFirstLeg,
            "{}",
            opt.rejection_reason
        );
        assert_eq!(opt.decision, "sell");
        // Conservative does not sell. The NO bid (0.40) is inside the completion cap, so it
        // rests a passive second-leg bid instead of doing nothing (2026-12-10).
        assert_eq!(
            con.action,
            ResidualAction::QuoteSecondLeg,
            "{}",
            con.rejection_reason
        );
        assert_eq!(con.decision, "rest_second_leg");
        assert!(con.rejected.iter().any(|r| r.starts_with("sell rejected")));
    }

    #[test]
    fn both_modes_buy_the_second_leg_inside_the_pair_ceiling() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let s = fresh(snap("0.52", "0.53", "0.40", "0.44"), now, now + 60 * 86_400);
        for sim in [SimMode::Optimistic, SimMode::Conservative] {
            let ev = evaluate_for(&cfg, sim, &inv, Some(&s), now);
            assert_eq!(
                ev.action,
                ResidualAction::QuoteSecondLeg,
                "{:?} {}",
                sim,
                ev.rejection_reason
            );
            assert_eq!(ev.decision, "buy_second_leg");
            assert!(ev.estimated_pair_cost.unwrap() <= cfg.max_pair_cost);
        }
    }

    #[test]
    fn a_rich_bid_beats_a_thin_pair() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let s = fresh(snap("0.70", "0.71", "0.20", "0.44"), now, now + 60 * 86_400);
        let ev = evaluate_for(&cfg, SimMode::Conservative, &inv, Some(&s), now);
        assert_eq!(
            ev.action,
            ResidualAction::SellFirstLeg,
            "{}",
            ev.rejection_reason
        );
    }

    #[test]
    fn expensive_second_leg_is_not_bought_and_a_modest_loss_is_held() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 1_000 + 3 * 86_400;
        let s = fresh(snap("0.42", "0.43", "0.55", "0.70"), now, now + 60 * 86_400);
        for sim in [SimMode::Optimistic, SimMode::Conservative] {
            let ev = evaluate_for(&cfg, sim, &inv, Some(&s), now);
            assert_eq!(ev.decision, "hold", "{:?} {}", sim, ev.rejection_reason);
            assert!(ev.estimated_pair_cost.unwrap() > dec("1"));
            assert_eq!(ev.expected_pair_profit, Some(dec("-20")));
        }
    }

    #[test]
    fn pair_profit_matches_all_in_for_profit_breakeven_and_loss() {
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let profit = fresh(snap("0.52", "0.53", "0.40", "0.44"), now, now + 60 * 86_400);
        let ev = evaluate_for(&cfg, SimMode::Conservative, &inv, Some(&profit), now);
        assert_eq!(ev.estimated_pair_cost, Some(dec("0.94")));
        assert_eq!(ev.expected_pair_profit, Some(dec("6")));

        let even = fresh(snap("0.48", "0.52", "0.46", "0.50"), now, now + 60 * 86_400);
        let ev = evaluate_for(&cfg, SimMode::Conservative, &inv, Some(&even), now);
        assert_eq!(ev.estimated_pair_cost, Some(dec("1.00")));
        assert_eq!(ev.expected_pair_profit, Some(Decimal::ZERO));
        // Lifting the 0.50 ask breaks even, so no buy; the 0.46 bid is inside the cap, so a
        // passive completion bid rests there.
        assert_eq!(ev.decision, "rest_second_leg");

        cfg.fee_bps = 100;
        let charged = fresh(snap("0.52", "0.53", "0.40", "0.44"), now, now + 60 * 86_400);
        let ev = evaluate_for(&cfg, SimMode::Conservative, &inv, Some(&charged), now);
        assert_eq!(ev.estimated_pair_cost, Some(dec("0.9494")));
        assert_eq!(ev.expected_pair_profit, Some(dec("5.06")));
        assert!(ev.expected_pair_profit.unwrap() < dec("6"));
    }

    #[test]
    fn a_price_decline_alone_never_sells_in_either_mode() {
        // 2026-12-10: the 35% / 55% loss exits are gone. A 40% decline with 10 days left and
        // no economic second leg is held in both modes; so is a 90% decline one day out.
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 5_000;
        for (bid, ask, life) in [
            ("0.30", "0.31", 10 * 86_400),
            ("0.05", "0.06", 86_400),
            ("0.01", "0.02", 3_600),
        ] {
            let s = fresh(snap(bid, ask, "0.65", "0.80"), now, now + life);
            for sim in [SimMode::Optimistic, SimMode::Conservative] {
                let ev = evaluate_for(&cfg, sim, &inv, Some(&s), now);
                assert_ne!(
                    ev.action,
                    ResidualAction::SellFirstLeg,
                    "{sim:?} bid {bid}: {}",
                    ev.rejection_reason
                );
                assert_ne!(ev.decision, "sell");
                assert!(
                    ev.rejection_reason.contains("not sell reasons"),
                    "{}",
                    ev.rejection_reason
                );
            }
        }
    }

    #[test]
    fn a_profitable_exit_is_still_a_sell() {
        // The remaining sell rule is economic: the bid must clear min P&L and min ROI for the
        // mode and beat the pair edge. A loss is never a sell reason.
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let s = fresh(snap("0.60", "0.61", "0.45", "0.70"), now, now + 60 * 86_400);
        let opt = evaluate_for(&cfg, SimMode::Optimistic, &inv, Some(&s), now);
        assert_eq!(
            opt.action,
            ResidualAction::SellFirstLeg,
            "{}",
            opt.rejection_reason
        );
    }

    #[test]
    fn weeks_of_holding_do_not_force_a_trade() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let since = 1_000;
        let now = since + 40 * 86_400;
        let inv = inv_yes("100", "50", since);
        // NO bid 0.50 is above the completion cap (0.47 after a 0.50 YES): nothing to do.
        let s = fresh(snap("0.50", "0.51", "0.50", "0.55"), now, now + 50 * 86_400);
        for sim in [SimMode::Optimistic, SimMode::Conservative] {
            let ev = evaluate_for(&cfg, sim, &inv, Some(&s), now);
            assert_eq!(ev.decision, "hold", "{:?} {}", sim, ev.rejection_reason);
            assert!(ev.rejection_reason.contains("not a reason to trade"));
        }
        // When the NO bid falls inside the cap, a passive bid rests: no sale, no lifted ask.
        let s = fresh(snap("0.50", "0.51", "0.45", "0.55"), now, now + 50 * 86_400);
        for sim in [SimMode::Optimistic, SimMode::Conservative] {
            let ev = evaluate_for(&cfg, sim, &inv, Some(&s), now);
            assert_eq!(
                ev.decision, "rest_second_leg",
                "{:?} {}",
                sim, ev.rejection_reason
            );
            assert_ne!(ev.action, ResidualAction::SellFirstLeg);
        }
    }

    /// Scenario C/D (2026-12-10): the missing side moves. Above the cap the position holds
    /// (nothing forced, no sale on a modest loss); when it comes back inside the cap the
    /// passive completion resumes. Both modes agree on this; they differ only on exits.
    #[test]
    fn completion_resumes_when_the_missing_side_comes_back_inside_the_cap() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let away = fresh(snap("0.47", "0.48", "0.56", "0.60"), now, now + 60 * 86_400);
        let back = fresh(
            snap("0.47", "0.48", "0.46", "0.52"),
            now + 600,
            now + 60 * 86_400,
        );
        for sim in [SimMode::Optimistic, SimMode::Conservative] {
            let held = evaluate_for(&cfg, sim, &inv, Some(&away), now);
            assert_eq!(held.decision, "hold", "{:?} {}", sim, held.rejection_reason);
            assert!(held
                .rejection_reason
                .contains("completion_path_unrealistic"));
            let resumed = evaluate_for(&cfg, sim, &inv, Some(&back), now + 600);
            assert_eq!(
                resumed.decision, "rest_second_leg",
                "{:?} {}",
                sim, resumed.rejection_reason
            );
            assert_eq!(resumed.action, ResidualAction::QuoteSecondLeg);
        }
    }

    /// The two adaptive modes, stated as numbers so a change to either is a visible diff.
    #[test]
    fn adaptive_mode_limits_are_explicit() {
        let o = adaptive_limits(SimMode::Optimistic);
        let c = adaptive_limits(SimMode::Conservative);
        assert_eq!(
            (o.min_roi, o.min_pnl, o.next_review_secs),
            (dec("0.04"), dec("0.50"), 300)
        );
        assert_eq!(
            (c.min_roi, c.min_pnl, c.next_review_secs),
            (dec("0.12"), dec("2"), 900)
        );
        // Optimistic takes smaller profits sooner. Neither mode has a loss exit.
        assert!(o.min_roi < c.min_roi && o.min_pnl < c.min_pnl);
    }

    #[test]
    fn stale_quotes_hold_even_when_the_bid_looks_profitable() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let mut s = snap("0.80", "0.81", "0.10", "0.20");
        s.book_ts = 0;
        s.end_ts = 100_000;
        let ev = evaluate_for(&cfg, SimMode::Optimistic, &inv, Some(&s), 100);
        assert_eq!(ev.decision, "hold");
        assert!(ev.rejection_reason.contains("stale"));
    }

    #[test]
    fn a_decision_round_trips_through_json() {
        let mut cfg = legacy_policy_paper_10k();
        cfg.adaptive_unpaired = true;
        let inv = inv_yes("100", "50", 1_000);
        let now = 2_000;
        let s = fresh(snap("0.55", "0.56", "0.40", "0.70"), now, now + 60 * 86_400);
        let ev = evaluate_for(&cfg, SimMode::Optimistic, &inv, Some(&s), now);
        let raw = serde_json::to_value(&ev).unwrap();
        let back: ResidualEvaluation = serde_json::from_value(raw).unwrap();
        assert_eq!(back.decision, "sell");
        assert_eq!(back.action, ResidualAction::SellFirstLeg);
    }
}
