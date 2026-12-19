//! Execution suitability: would the entry engine actually bid in this market now?
//!
//! Market quality (tier, score, tape) answers "is this market good data and liquid enough to
//! look at". Execution suitability answers "does a first purchase here have a positive
//! expected value over its exits" — the decision `maker_quote::decide_entry` takes on the
//! same snapshot, so discovery and the engine cannot disagree about what is tradable.
//!
//! A pair that can be completed is not required and earns nothing by itself: SELL, the
//! second leg with MERGE and holding are scenarios of one valuation
//! (`maker_quote::EntryScenarios`).

use serde::Serialize;

use crate::gdsm::engine::{GdsmConfig, Leg, MarketSnap};
use crate::gdsm::maker_quote::Opportunity;

use super::codes;

#[derive(Clone, Debug, Serialize)]
pub struct ExecutionSuitability {
    /// The entry engine would place a first purchase right now.
    pub executable: bool,
    /// Both legs would be bid: the two bids close a profitable pair.
    pub dual_sided: bool,
    /// One leg would be bid.
    pub first_leg_only: bool,
    /// Leg of the single-leg entry.
    pub first_leg: Option<String>,
    /// Shares of one order at the entry price.
    pub clip_shares: String,
    /// Machine-readable reasons (empty when executable).
    pub codes: Vec<String>,
    pub detail: String,
}

impl ExecutionSuitability {
    fn blocked(detail: impl Into<String>, code: &'static str) -> Self {
        Self {
            executable: false,
            dual_sided: false,
            first_leg_only: false,
            first_leg: None,
            clip_shares: "0".into(),
            codes: vec![code.into()],
            detail: detail.into(),
        }
    }
}

/// `opportunity` is the entry decision already taken on `snap` for the score, so quality
/// and execution are judged on the same book and prints.
pub fn assess_execution_suitability(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    opportunity: &Opportunity,
    now: i64,
) -> ExecutionSuitability {
    if opportunity.code == "no_price" {
        return ExecutionSuitability::blocked(
            "no post-only bid on either leg",
            codes::EXEC_NO_POST_ONLY_BID,
        );
    }
    if snap.end_ts > now && snap.end_ts - now <= cfg.opening_horizon_secs() {
        return ExecutionSuitability::blocked(
            format!(
                "the market ends in {} s, inside the opening horizon of {} s",
                snap.end_ts - now,
                cfg.opening_horizon_secs()
            ),
            codes::EXEC_RESIDUAL_HORIZON,
        );
    }
    if !opportunity.entry {
        let code = match opportunity.code.as_str() {
            "no_flow" => codes::EXEC_LIQUIDITY_FAILED,
            _ => codes::EXEC_NOT_EXECUTABLE,
        };
        return ExecutionSuitability::blocked(opportunity.note.clone(), code);
    }
    let clip = opportunity
        .price
        .filter(|px| *px > rust_decimal::Decimal::ZERO)
        .map(|px| (cfg.max_clip_usd / px).floor())
        .unwrap_or_default();
    ExecutionSuitability {
        executable: true,
        dual_sided: opportunity.pair,
        first_leg_only: !opportunity.pair,
        first_leg: (!opportunity.pair)
            .then_some(opportunity.leg)
            .flatten()
            .map(|leg| match leg {
                Leg::Yes => "yes".into(),
                Leg::No => "no".into(),
            }),
        clip_shares: format!("{clip}"),
        codes: vec![],
        detail: opportunity.note.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{
        dec, paper_10k, Aggressor, Book, EngineState, Level, MarketSnap, Print,
    };
    use crate::gdsm::maker_quote::{opportunity, MakerQuotingConfig};

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level {
                price: dec(bid),
                size: dec(bsz),
            }],
            asks: vec![Level {
                price: dec(ask),
                size: dec(asz),
            }],
            tick_size: dec("0.01"),
        }
    }

    /// `n` prints of each aggressor side on each leg, spread over the last ten minutes.
    fn two_way_flow(now: i64, yes: (&str, &str), no: (&str, &str), n: i64) -> Vec<Print> {
        let mut out = vec![];
        for i in 0..n {
            let ts = now - 600 + i * (600 / n.max(1));
            for (leg, (bid, ask)) in [(Leg::Yes, yes), (Leg::No, no)] {
                for (side, px) in [(Aggressor::Sell, bid), (Aggressor::Buy, ask)] {
                    out.push(Print {
                        id: format!("{leg:?}-{side:?}-{i}"),
                        leg,
                        price: dec(px),
                        size: dec("400"),
                        ts,
                        aggressor: side,
                    });
                }
            }
        }
        out
    }

    fn snap(now: i64, yes: Book, no: Book, trades: Vec<Print>) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes,
            no,
            trades,
            data_ok: true,
            book_ts: now,
            venue_confirmed_ts: 0,
            jump: dec("0"),
            volatility: dec("0.002"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: dec("0"),
            tape_since: 0,
        }
    }

    /// The valuation the recommended profile runs (the test base switches it off).
    fn valued() -> GdsmConfig {
        let mut cfg = paper_10k();
        cfg.maker_quoting = MakerQuotingConfig::default();
        cfg
    }

    fn assess(cfg: &GdsmConfig, s: &MarketSnap, now: i64) -> ExecutionSuitability {
        let state = EngineState::new(dec("10000"));
        let opp = opportunity(&state, cfg, s, now);
        assess_execution_suitability(s, cfg, &opp, now)
    }

    #[test]
    fn a_two_way_market_whose_bids_close_a_pair_is_dual_sided() {
        let now = 1_700_000_000i64;
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
            two_way_flow(now, ("0.40", "0.43"), ("0.52", "0.55"), 12),
        );
        let out = assess(&valued(), &s, now);
        assert!(out.executable, "{}", out.detail);
        assert!(out.dual_sided && !out.first_leg_only, "{}", out.detail);
        assert!(out.codes.is_empty(), "{:?}", out.codes);
    }

    /// The merge-first strategy refused this market: no second-leg price closes a pair.
    /// A purchase that a maker sale pays for needs no pair.
    #[test]
    fn a_market_without_a_completable_pair_is_executable_when_a_sale_pays() {
        let now = 1_700_000_000i64;
        // A merge ceiling of 0.90: no pair of bids in this book closes inside it, so there
        // is no pair entry and no merge route. Each leg has a three-cent spread and trades
        // both ways.
        let s = snap(
            now,
            book("0.47", "800", "0.50", "800"),
            book("0.52", "800", "0.55", "800"),
            two_way_flow(now, ("0.47", "0.50"), ("0.52", "0.55"), 12),
        );
        let mut cfg = valued();
        cfg.max_pair_cost = dec("0.90");
        let out = assess(&cfg, &s, now);
        assert!(out.executable, "{}", out.detail);
        assert!(!out.dual_sided, "{}", out.detail);
        assert!(
            out.first_leg_only && out.first_leg.is_some(),
            "{}",
            out.detail
        );
    }

    /// A wide spread with nobody trading earns nothing: no fill, no exit.
    #[test]
    fn a_market_without_trade_flow_is_not_executable() {
        let now = 1_700_000_000i64;
        let s = snap(
            now,
            book("0.40", "800", "0.50", "800"),
            book("0.45", "800", "0.60", "800"),
            vec![],
        );
        let out = assess(&valued(), &s, now);
        assert!(!out.executable, "{}", out.detail);
        assert!(!out.codes.is_empty());
    }

    /// Sellers hit the bid but nobody lifts the ask and the pair is closed: the purchase
    /// would have no way out. A directional buy is refused.
    #[test]
    fn a_purchase_with_no_observed_way_out_is_not_executable() {
        let now = 1_700_000_000i64;
        let mut trades = two_way_flow(now, ("0.45", "0.50"), ("0.54", "0.59"), 12);
        trades.retain(|p| p.leg == Leg::Yes && p.aggressor == Aggressor::Sell);
        let s = snap(
            now,
            book("0.45", "800", "0.50", "800"),
            book("0.54", "800", "0.59", "800"),
            trades,
        );
        let out = assess(&valued(), &s, now);
        assert!(!out.executable, "{}", out.detail);
    }

    #[test]
    fn a_market_ending_inside_the_opening_horizon_is_not_executable() {
        let now = 1_700_000_000i64;
        let cfg = valued();
        let mut s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
            two_way_flow(now, ("0.40", "0.43"), ("0.52", "0.55"), 12),
        );
        s.end_ts = now + cfg.opening_horizon_secs() / 2;
        let out = assess(&cfg, &s, now);
        assert!(!out.executable, "{}", out.detail);
        assert!(
            out.codes.iter().any(|c| c == codes::EXEC_RESIDUAL_HORIZON),
            "{:?}",
            out.codes
        );
    }

    #[test]
    fn a_book_without_a_post_only_bid_is_blocked_with_its_own_code() {
        let now = 1_700_000_000i64;
        let empty = Book {
            bids: vec![],
            asks: vec![],
            tick_size: dec("0.01"),
        };
        let s = snap(now, empty.clone(), empty, vec![]);
        let out = assess(&valued(), &s, now);
        assert!(!out.executable);
        assert_eq!(out.codes, vec![codes::EXEC_NO_POST_ONLY_BID.to_string()]);
    }
}
