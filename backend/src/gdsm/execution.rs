//! Order lifecycle: meaningful reprice, hysteresis, and cancel classification.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::GdsmConfig;

fn zero() -> Decimal {
    Decimal::ZERO
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelClass {
    Risk,
    Economics,
    ExecutionEfficiency,
    Stale,
    Lifecycle,
    ExchangeSync,
}

impl CancelClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Risk => "risk",
            Self::Economics => "economics",
            Self::ExecutionEfficiency => "execution_efficiency",
            Self::Stale => "stale",
            Self::Lifecycle => "lifecycle",
            Self::ExchangeSync => "exchange_sync",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepriceDecision {
    Hold,
    Replace,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RepriceVerdict {
    pub decision: RepriceDecision,
    pub reason: &'static str,
    pub improvement_ticks: Decimal,
}

/// Ticks required before an execution-efficiency replace.
pub fn meaningful_ticks(cfg: &GdsmConfig) -> Decimal {
    let a = if cfg.min_reprice_ticks > zero() {
        cfg.min_reprice_ticks
    } else {
        Decimal::ONE
    };
    let b = if cfg.min_meaningful_improve_ticks > zero() {
        cfg.min_meaningful_improve_ticks
    } else {
        a
    };
    if a > b {
        a
    } else {
        b
    }
}

pub fn classify_cancel_trigger(trigger: &str) -> CancelClass {
    match trigger {
        "REPRICE_REDUCE_ONLY"
        | "REGIME_EVENT_HALT"
        | "REGIME_DATA_HALT"
        | "REGIME_DAILY_LOSS_HALT"
        | "REJECT_QUOTE_UNWIND_BLOCK"
        | "ACCOUNT_SOFT_CLOSE"
        | "ACCOUNT_EMERGENCY_STOP"
        | "ACCOUNT_HARD_CLOSE" => CancelClass::Risk,
        "REPRICE_PAIR_FAIL" => CancelClass::Economics,
        "REPRICE_STALE" | "CANCEL_STALE_SECOND_LEG" | "CANCEL_STALE_FIRST_LEG" => {
            CancelClass::Stale
        }
        "REPRICE_REPLACE" => CancelClass::ExecutionEfficiency,
        "REPRICE_NO_TARGET" => CancelClass::Economics,
        "UNWIND_CANCEL_BUYS" | "CANCEL_ROTATION" | "CANCEL_MARKET_CLOSED" => CancelClass::Lifecycle,
        _ => CancelClass::ExchangeSync,
    }
}

/// Whether a live order should be replaced for execution efficiency.
/// Risk/economics cancellations are decided by the caller before this.
pub fn execution_reprice(
    distance_ticks: Decimal,
    cfg: &GdsmConfig,
    last_target: Option<Decimal>,
    new_target: Decimal,
    last_direction: i8,
    new_direction: i8,
    tick: Decimal,
) -> RepriceVerdict {
    let need = meaningful_ticks(cfg);
    if distance_ticks < need {
        return RepriceVerdict {
            decision: RepriceDecision::Hold,
            reason: "price move below meaningful improvement threshold",
            improvement_ticks: distance_ticks,
        };
    }
    if cfg.reprice_hysteresis_ticks > zero() {
        if let Some(prev) = last_target {
            // Hysteresis is counted in ticks of this book, like `distance_ticks`.
            let Some(tick) = super::engine::valid_tick(tick) else {
                return RepriceVerdict {
                    decision: RepriceDecision::Hold,
                    reason: "invalid tick metadata: keep the existing bid",
                    improvement_ticks: distance_ticks,
                };
            };
            let drift = ((new_target - prev).abs() / tick).round_dp(0);
            if drift < cfg.reprice_hysteresis_ticks {
                return RepriceVerdict {
                    decision: RepriceDecision::Hold,
                    reason: "reprice hysteresis: target has not moved enough",
                    improvement_ticks: distance_ticks,
                };
            }
        }
        if last_direction != 0 && new_direction != 0 && last_direction != new_direction {
            if distance_ticks < need + cfg.reprice_hysteresis_ticks {
                return RepriceVerdict {
                    decision: RepriceDecision::Hold,
                    reason: "reprice hysteresis: oscillating quote",
                    improvement_ticks: distance_ticks,
                };
            }
        }
    }
    RepriceVerdict {
        decision: RepriceDecision::Replace,
        reason: "meaningful price improvement",
        improvement_ticks: distance_ticks,
    }
}

/// Keep a resting bid instead of cancelling or chasing a lower touch.
///
/// A bid at or through the ask is never kept. With `hold_competitive`, a missing
/// target or a lower target does not pull a still-post-only bid off the book.
/// `min_life_secs` blocks early replaces the same way, and does not protect a cross.
pub fn keep_resting_bid(
    hold_competitive: bool,
    min_life_secs: i64,
    age_secs: i64,
    limit: Decimal,
    target: Option<Decimal>,
    ask: Option<Decimal>,
) -> bool {
    if ask.is_some_and(|ask| limit >= ask) {
        return false;
    }
    if min_life_secs > 0 && age_secs < min_life_secs {
        return true;
    }
    if !hold_competitive {
        return false;
    }
    match target {
        None => true,
        Some(target) if target < limit => true,
        Some(_) => false,
    }
}

pub fn price_direction(from: Decimal, to: Decimal) -> i8 {
    if to > from {
        1
    } else if to < from {
        -1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{dec, paper_10k};

    #[test]
    fn insignificant_move_holds() {
        let mut cfg = paper_10k();
        cfg.min_reprice_ticks = Decimal::ONE;
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = zero();
        let v = execution_reprice(dec("1"), &cfg, None, dec("0.41"), 0, 1, dec("0.01"));
        assert_eq!(v.decision, RepriceDecision::Hold);
    }

    #[test]
    fn meaningful_move_replaces() {
        let mut cfg = paper_10k();
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = zero();
        let v = execution_reprice(dec("2"), &cfg, None, dec("0.42"), 0, 1, dec("0.01"));
        assert_eq!(v.decision, RepriceDecision::Replace);
    }

    #[test]
    fn hysteresis_blocks_oscillation() {
        let mut cfg = paper_10k();
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = Decimal::ONE;
        let v = execution_reprice(
            dec("2"),
            &cfg,
            Some(dec("0.40")),
            dec("0.42"),
            1,
            -1,
            dec("0.01"),
        );
        assert_eq!(v.decision, RepriceDecision::Hold);
        assert!(v.reason.contains("oscillat"));
    }

    #[test]
    fn competitive_bid_is_kept_when_the_touch_drops_or_disappears() {
        let limit = dec("0.028");
        let ask = Some(dec("0.04"));
        assert!(keep_resting_bid(
            true,
            0,
            5_000,
            limit,
            Some(dec("0.021")),
            ask
        ));
        assert!(keep_resting_bid(true, 0, 5_000, limit, None, ask));
        assert!(keep_resting_bid(true, 0, 5_000, limit, None, None));
        assert!(!keep_resting_bid(
            true,
            0,
            5_000,
            limit,
            Some(dec("0.030")),
            ask
        ));
        assert!(!keep_resting_bid(
            false,
            0,
            5_000,
            limit,
            Some(dec("0.021")),
            ask
        ));
        assert!(!keep_resting_bid(
            true,
            0,
            5_000,
            dec("0.04"),
            Some(dec("0.03")),
            ask
        ));
        assert!(keep_resting_bid(
            false,
            120,
            40,
            limit,
            Some(dec("0.030")),
            ask
        ));
        assert!(!keep_resting_bid(
            false,
            120,
            121,
            limit,
            Some(dec("0.030")),
            ask
        ));
    }

    #[test]
    fn risk_cancel_class() {
        assert_eq!(
            classify_cancel_trigger("REPRICE_REDUCE_ONLY"),
            CancelClass::Risk
        );
        assert_eq!(
            classify_cancel_trigger("REPRICE_PAIR_FAIL"),
            CancelClass::Economics
        );
        assert_eq!(
            classify_cancel_trigger("REPRICE_REPLACE"),
            CancelClass::ExecutionEfficiency
        );
    }
}
