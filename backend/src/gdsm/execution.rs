//! Order lifecycle: meaningful reprice, hysteresis, and cancel classification.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{dec, GdsmConfig};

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
        | "REJECT_QUOTE_UNWIND_BLOCK" => CancelClass::Risk,
        "REPRICE_PAIR_FAIL" => CancelClass::Economics,
        "REPRICE_STALE" => CancelClass::Stale,
        "REPRICE_REPLACE" => CancelClass::ExecutionEfficiency,
        "REPRICE_NO_TARGET" => CancelClass::Economics,
        "UNWIND_CANCEL_BUYS" => CancelClass::Lifecycle,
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
            let tick = dec("0.01");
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
    use crate::gdsm::engine::paper_10k;

    #[test]
    fn insignificant_move_holds() {
        let mut cfg = paper_10k();
        cfg.min_reprice_ticks = Decimal::ONE;
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = zero();
        let v = execution_reprice(dec("1"), &cfg, None, dec("0.41"), 0, 1);
        assert_eq!(v.decision, RepriceDecision::Hold);
    }

    #[test]
    fn meaningful_move_replaces() {
        let mut cfg = paper_10k();
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = zero();
        let v = execution_reprice(dec("2"), &cfg, None, dec("0.42"), 0, 1);
        assert_eq!(v.decision, RepriceDecision::Replace);
    }

    #[test]
    fn hysteresis_blocks_oscillation() {
        let mut cfg = paper_10k();
        cfg.min_meaningful_improve_ticks = dec("2");
        cfg.reprice_hysteresis_ticks = Decimal::ONE;
        let v = execution_reprice(dec("2"), &cfg, Some(dec("0.40")), dec("0.42"), 1, -1);
        assert_eq!(v.decision, RepriceDecision::Hold);
        assert!(v.reason.contains("oscillat"));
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
