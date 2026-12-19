//! Order lifecycle helpers: cancel classification and the keep rule of a resting bid.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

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
