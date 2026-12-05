//! Residual position policy and auditable decision engine.
//!
//! Timeout changes lifecycle policy. It does not force a market sell.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    buy_on_tick, dec, friction, max_second_leg_price, pair_ok, post_only_bid, Book, EngineState,
    GdsmConfig, Inventory, InventoryPhase, Leg, MarketSnap, Regime,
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
    let post = post_only_bid(book, Regime::Quiet, zero(), flow).and_then(|px| buy_on_tick(book, px));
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
pub fn evaluate(
    cfg: &GdsmConfig,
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
            ResidualPolicy::ControlledUnwind => {
                match (unwind_proceeds, unwind_pnl) {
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
                            let max_loss_shares =
                                (cfg.unwind_max_loss_usd / avg).min(available);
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
                            reason = "controlled unwind: executable bid-side loss within budget"
                                .into();
                        } else {
                            action = ResidualAction::PartialUnwind;
                            reason = "controlled unwind: reduce unpaired inventory within fraction and loss budget".into();
                        }
                    }
                    _ => {
                        action = ResidualAction::ContinueWaiting;
                        reason = "unwind mark unavailable".into();
                    }
                }
            }
        }
    }

    ResidualEvaluation {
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
    }
}

pub fn record_evaluation(state: &mut EngineState, eval: ResidualEvaluation) {
    const CAP: usize = 64;
    if let Some(inv) = state.markets.get_mut(&eval.condition_id) {
        inv.last_residual = Some(eval.clone());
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
    use crate::gdsm::engine::{paper_10k, Book, Level, MarketSnap};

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
        let mut cfg = paper_10k();
        cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
        let inv = inv_no("50", "20"); // avg 0.40, cap 0.57
        let s = snap("0.55", "0.58", "0.40", "0.43");
        let ev = evaluate(&cfg, &inv, Some(&s), 5_000);
        assert_eq!(ev.action, ResidualAction::QuoteSecondLeg);
        assert!(ev.max_second_leg_price.is_some());
    }

    #[test]
    fn wait_policy_holds_when_second_leg_not_quoteable() {
        let mut cfg = paper_10k();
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
        let mut cfg = paper_10k();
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
        let mut cfg = paper_10k();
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
        let mut cfg = paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        let inv = inv_no("10", "4");
        let s = uneconomic_yes("0.39", "0.41");
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(ev.action, ResidualAction::FullUnwind, "{}", ev.rejection_reason);
        assert!(ev.estimated_unwind_proceeds.is_some());
        assert!(ev.estimated_unwind_pnl.is_some());
    }

    #[test]
    fn unwind_unavailable_without_bids() {
        let mut cfg = paper_10k();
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
        let mut cfg = paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("25");
        assert_eq!(effective_policy(&cfg), ResidualPolicy::ControlledUnwind);
        cfg.unwind_enabled = false;
        assert_eq!(effective_policy(&cfg), ResidualPolicy::ManualReview);
    }

    #[test]
    fn controlled_unwind_partial_fraction() {
        let mut cfg = paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        cfg.unwind_max_fraction = dec("0.5");
        let inv = inv_no("10", "4");
        let s = uneconomic_yes("0.39", "0.41");
        let ev = evaluate(&cfg, &inv, Some(&s), 200_000);
        assert_eq!(ev.action, ResidualAction::PartialUnwind, "{}", ev.rejection_reason);
        assert_eq!(ev.unwind_shares, dec("5"));
    }

    #[test]
    fn timeout_does_not_equal_liquidation() {
        let mut cfg = paper_10k();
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
}
