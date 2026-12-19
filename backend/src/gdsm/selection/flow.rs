//! Trade-flow inputs for market rotation (F3): the public tape over the flow window.
//!
//! `GET {data_api}/v2/trades?conditionId=…&limit=500&cursor=…`, newest first, paged until the
//! window start. Requests share the process-wide Data API rate slot with the paper loop. The
//! tape is cached per market for [`TAPE_TTL_SECS`]: rotation decisions are daily, a few hours
//! of staleness cannot change them, and scans must not re-read the same week of prints.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Mutex;

use rust_decimal::Decimal;
use serde_json::Value;

use super::super::engine::MarketSnap;
use super::super::rotation::{compute_flow, FlowMetrics, MarketRotationConfig, TapePrint};

const PAGE: usize = 500;
/// 20 pages = 10 000 prints. Beyond that a market is far above every threshold anyway; the
/// metrics are then lower bounds (`tape_complete = false`).
const MAX_PAGES: usize = 20;
pub const TAPE_TTL_SECS: i64 = 6 * 3600;

type Cached = (i64, Vec<TapePrint>, bool);
static TAPE_CACHE: Mutex<Option<HashMap<String, Cached>>> = Mutex::new(None);

fn decimal(v: Option<&Value>) -> Option<Decimal> {
    match v? {
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        Value::String(s) => Decimal::from_str(s).ok(),
        _ => None,
    }
}

/// Parses one Data API page into prints of this market's two tokens.
pub(crate) fn parse_page(body: &Value, yes_token: &str, no_token: &str) -> Vec<TapePrint> {
    let Some(rows) = body.get("data").and_then(|v| v.as_array()) else {
        return vec![];
    };
    rows.iter()
        .filter_map(|row| {
            let token = row
                .get("token_id")
                .or_else(|| row.get("asset"))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })?;
            let yes = if token == yes_token {
                true
            } else if token == no_token {
                false
            } else {
                return None;
            };
            let mut ts = row.get("timestamp").and_then(|v| v.as_i64())?;
            if ts > 10_000_000_000 {
                ts /= 1000;
            }
            let sell = row.get("side").and_then(|v| v.as_str())? == "SELL";
            Some(TapePrint {
                ts,
                yes,
                sell,
                price: decimal(row.get("price"))?,
                size: decimal(row.get("size"))?,
            })
        })
        .collect()
}

async fn fetch_tape(
    http: &reqwest::Client,
    data_api: &str,
    condition_id: &str,
    yes_token: &str,
    no_token: &str,
    since: i64,
) -> Result<(Vec<TapePrint>, bool), String> {
    let url = format!("{}/v2/trades", data_api.trim_end_matches('/'));
    let mut prints = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        super::super::runtime::discovery_trades_rate_slot().await;
        let mut query: Vec<(&str, String)> = vec![
            ("conditionId", condition_id.to_string()),
            ("limit", PAGE.to_string()),
            ("taker_only", "true".to_string()),
        ];
        if let Some(c) = &cursor {
            query.push(("cursor", c.clone()));
        }
        let response = http
            .get(&url)
            .query(&query)
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("tape request: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("tape HTTP {}", response.status()));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("tape json: {e}"))?;
        let rows = body
            .get("data")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        let oldest = body
            .get("data")
            .and_then(|v| v.as_array())
            .and_then(|rows| {
                rows.iter()
                    .filter_map(|r| r.get("timestamp")?.as_i64())
                    .min()
            });
        prints.extend(parse_page(&body, yes_token, no_token));
        cursor = body
            .get("pagination")
            .and_then(|p| p.get("next_cursor"))
            .and_then(|c| c.as_str())
            .map(str::to_string);
        let reached_start = oldest.is_some_and(|ts| ts < since);
        if rows == 0 || cursor.is_none() || reached_start {
            return Ok((prints, true));
        }
    }
    Ok((prints, false))
}

/// The market's tape since `now - window` (cached), and whether it is complete.
pub(crate) async fn tape_window(
    http: &reqwest::Client,
    data_api: &str,
    condition_id: &str,
    yes_token: &str,
    no_token: &str,
    now: i64,
    cfg: &MarketRotationConfig,
) -> Result<(Vec<TapePrint>, bool), String> {
    let since = now - i64::from(cfg.flow_window_days) * 86_400;
    {
        let guard = TAPE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, prints, complete)) = guard.as_ref().and_then(|m| m.get(condition_id)) {
            if now - at < TAPE_TTL_SECS {
                return Ok((prints.clone(), *complete));
            }
        }
    }
    let (prints, complete) =
        fetch_tape(http, data_api, condition_id, yes_token, no_token, since).await?;
    let mut guard = TAPE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _, _)| now - *at < TAPE_TTL_SECS);
    map.insert(condition_id.to_string(), (now, prints.clone(), complete));
    Ok((prints, complete))
}

/// Flow metrics for a market whose current books are in `snap`.
pub(crate) async fn flow_for_snap(
    http: &reqwest::Client,
    data_api: &str,
    snap: &MarketSnap,
    now: i64,
    cfg: &MarketRotationConfig,
) -> Result<FlowMetrics, String> {
    let (prints, complete) = tape_window(
        http,
        data_api,
        &snap.condition_id,
        &snap.yes_token,
        &snap.no_token,
        now,
        cfg,
    )
    .await?;
    let bid = |book: &super::super::engine::Book| book.best_bid().map(|l| (l.price, l.size));
    Ok(compute_flow(
        &prints,
        bid(&snap.yes),
        bid(&snap.no),
        now,
        cfg,
        complete,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_tokens_and_ignores_others() {
        let body = serde_json::json!({"data": [
            {"token_id": "Y", "side": "SELL", "price": 0.4, "size": 10.0, "timestamp": 1_800_000_000},
            {"asset": "N", "side": "BUY", "price": "0.61", "size": "5", "timestamp": 1_800_000_000_000i64},
            {"token_id": "Z", "side": "SELL", "price": 0.4, "size": 10.0, "timestamp": 1_800_000_000},
            {"token_id": "Y", "side": "SELL", "price": 0.4, "timestamp": 1_800_000_000}
        ]});
        let p = parse_page(&body, "Y", "N");
        assert_eq!(p.len(), 2);
        assert!(p[0].yes && p[0].sell);
        assert_eq!(p[0].price, Decimal::from_str("0.4").unwrap());
        assert!(!p[1].yes && !p[1].sell);
        assert_eq!(
            p[1].ts, 1_800_000_000,
            "millisecond timestamps are normalized"
        );
    }
}
