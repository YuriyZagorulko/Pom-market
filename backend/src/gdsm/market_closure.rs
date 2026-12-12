//! Closed / resolved market detection (2026-12-12).
//!
//! Gamma discovery lists only open markets, so a market that closes after admission never
//! reappears in a scan and its universe entry kept `closed: false` forever; its book then
//! answers 404 on every tick. This module decides, from the venue's authoritative CLOB market
//! metadata (`GET /markets/{condition_id}`), whether such a market is permanently closed.
//!
//! The rule is deliberately one-sided. Only a well-formed answer for the same condition id that
//! says `closed: true` **and** `accepting_orders: false` counts as closed. Everything else —
//! a book 404, a metadata 404, HTTP 5xx, a timeout, a parse error, a mismatched id, a closed
//! flag while orders are still accepted — is `Unknown`, and an unknown market is left exactly
//! as it is. A temporary API failure therefore can never remove an active market.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::engine::Leg;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MarketClosure {
    /// The venue reports the market open.
    Open,
    /// The venue reports the market closed and not accepting orders. `winner` is the outcome
    /// the venue marks as winning, when it has resolved.
    Closed { winner: Option<Leg> },
    /// No authoritative answer; nothing may be concluded.
    Unknown { reason: String },
}

impl MarketClosure {
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed { winner: Some(_) } => "resolved",
            Self::Closed { winner: None } => "closed",
            Self::Unknown { .. } => "unknown",
        }
    }
}

fn unknown(reason: impl Into<String>) -> MarketClosure {
    MarketClosure::Unknown {
        reason: reason.into(),
    }
}

/// Classifies one CLOB `/markets/{condition_id}` body for `condition_id`.
pub fn classify_clob_market(condition_id: &str, market: &Value) -> MarketClosure {
    let Some(obj) = market.as_object() else {
        return unknown("metadata is not an object");
    };
    let id = obj
        .get("condition_id")
        .or_else(|| obj.get("conditionId"))
        .and_then(Value::as_str);
    if !id.is_some_and(|id| id.eq_ignore_ascii_case(condition_id)) {
        return unknown("metadata is for another condition id");
    }
    let closed = obj.get("closed").and_then(Value::as_bool);
    let accepting = obj
        .get("accepting_orders")
        .or_else(|| obj.get("acceptingOrders"))
        .and_then(Value::as_bool);
    match (closed, accepting) {
        (Some(false), _) => MarketClosure::Open,
        (Some(true), Some(false)) => MarketClosure::Closed {
            winner: winner(obj.get("tokens")),
        },
        (Some(true), _) => unknown("closed flag set while orders are still accepted"),
        (None, _) => unknown("metadata has no closed flag"),
    }
}

/// The result of one metadata request. Any request error is `Unknown`, including a 404.
pub fn classify_fetch(condition_id: &str, fetched: Result<Value, String>) -> MarketClosure {
    match fetched {
        Ok(body) => classify_clob_market(condition_id, &body),
        Err(err) => unknown(format!("metadata request failed: {err}")),
    }
}

fn winner(tokens: Option<&Value>) -> Option<Leg> {
    let tokens = tokens?.as_array()?;
    let mut found = None;
    for t in tokens {
        if t.get("winner").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let leg = match t
            .get("outcome")
            .and_then(Value::as_str)
            .map(|o| o.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("yes") => Leg::Yes,
            Some("no") => Leg::No,
            _ => return None,
        };
        if found.is_some() {
            // Two winners is not a binary resolution this engine settles; report no winner.
            return None;
        }
        found = Some(leg);
    }
    found
}

#[cfg(test)]
#[path = "market_closure_tests.rs"]
mod tests;
