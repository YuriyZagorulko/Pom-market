//! On-demand public market data for operator views (Liquidation Preview, residual
//! detail, HARD CLOSE execution). Read-only. A read that fails is reported as
//! unavailable, never replaced by an invented price.

use std::collections::BTreeMap;

use chrono::Utc;
use futures_util::stream::{self, StreamExt};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::Value;

use crate::polymarket::http::{PublicClient, PublicHost};

use super::liquidation::BookQuote;

/// Read the books for `tokens`, at most 8 at a time. Missing entries failed to load.
pub async fn fetch_quotes(
    client: &PublicClient,
    tokens: &[String],
) -> (BTreeMap<String, BookQuote>, BTreeMap<String, String>) {
    let mut unique: Vec<String> = tokens.iter().filter(|t| !t.is_empty()).cloned().collect();
    unique.sort();
    unique.dedup();
    let results: Vec<(String, Result<BookQuote, String>)> = stream::iter(unique)
        .map(|token| async move {
            let fetched = client
                .order_book_timed(&token, Some(std::time::Duration::from_secs(8)))
                .await
                .map(|fetch| BookQuote {
                    min_order_size: fetch.book.min_order_size,
                    book: super::runtime::fetch_to_book(&fetch),
                    fetched_at: Utc::now().timestamp(),
                    venue_ts: fetch.timestamp_secs,
                });
            (token, fetched)
        })
        .buffer_unordered(8)
        .collect()
        .await;
    let mut quotes = BTreeMap::new();
    let mut errors = BTreeMap::new();
    for (token, result) in results {
        match result {
            Ok(q) => {
                quotes.insert(token, q);
            }
            Err(err) => {
                errors.insert(token, err);
            }
        }
    }
    (quotes, errors)
}

#[derive(Clone, Debug, Serialize)]
pub struct TradePrint {
    pub outcome: String,
    pub side: Option<String>,
    pub price: Decimal,
    pub size: Decimal,
    pub ts: i64,
}

fn num(v: Option<&Value>) -> Option<Decimal> {
    match v? {
        Value::Number(n) => n.to_string().parse().ok(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn id_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Recent public trades for a market (Data API). `Err` when the tape is unavailable.
pub async fn recent_trades(
    client: &PublicClient,
    condition_id: &str,
    yes_token: &str,
    no_token: &str,
) -> Result<Vec<TradePrint>, String> {
    let body = client
        .public_get_json(
            PublicHost::DataApi,
            "/v2/trades",
            &[("conditionId", condition_id), ("limit", "50")],
        )
        .await?;
    let rows = body
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| body.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in rows {
        if let Some(cid) = row.get("condition_id").and_then(|v| v.as_str()) {
            if cid != condition_id {
                continue;
            }
        }
        let asset = id_str(row.get("token_id").or_else(|| row.get("asset")));
        let outcome = if asset == yes_token {
            "YES"
        } else if asset == no_token {
            "NO"
        } else {
            continue;
        };
        let (Some(price), Some(size)) = (num(row.get("price")), num(row.get("size"))) else {
            continue;
        };
        let mut ts = row.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        if ts > 10_000_000_000 {
            ts /= 1000;
        }
        out.push(TradePrint {
            outcome: outcome.into(),
            side: row
                .get("side")
                .and_then(|v| v.as_str())
                .map(|s| s.to_ascii_uppercase()),
            price,
            size,
            ts,
        });
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.ts));
    Ok(out)
}

#[derive(Clone, Debug, Serialize)]
pub struct PricePoint {
    pub t: i64,
    pub p: Decimal,
}

/// Price history for one token (CLOB `/prices-history`). `Err` when unavailable.
pub async fn price_history(client: &PublicClient, token: &str) -> Result<Vec<PricePoint>, String> {
    let body = client
        .public_get_json(
            PublicHost::Clob,
            "/prices-history",
            &[("market", token), ("interval", "1w"), ("fidelity", "60")],
        )
        .await?;
    let rows = body
        .get("history")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(rows
        .iter()
        .filter_map(|r| {
            Some(PricePoint {
                t: r.get("t").and_then(|v| v.as_i64())?,
                p: num(r.get("p"))?,
            })
        })
        .collect())
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct MarketMeta {
    pub question: Option<String>,
    pub description: Option<String>,
    pub slug: Option<String>,
    pub event_slug: Option<String>,
    pub url: Option<String>,
    pub active: Option<bool>,
    pub closed: Option<bool>,
    pub accepting_orders: Option<bool>,
    pub end_date: Option<String>,
    pub resolution_status: Option<String>,
    pub outcomes: Option<Value>,
    pub last_trade_price: Option<Decimal>,
    pub available: bool,
    pub error: Option<String>,
}

/// Gamma metadata for one condition. `available=false` with the error when it cannot be read.
pub async fn market_meta(client: &PublicClient, condition_id: &str) -> MarketMeta {
    match client
        .public_get_json(
            PublicHost::Gamma,
            "/markets",
            &[("condition_ids", condition_id), ("limit", "1")],
        )
        .await
    {
        Ok(body) => {
            let row = body
                .as_array()
                .and_then(|rows| rows.first().cloned())
                .unwrap_or(Value::Null);
            if row.is_null() {
                return MarketMeta {
                    available: false,
                    error: Some("market not found in Gamma".into()),
                    ..Default::default()
                };
            }
            let s = |k: &str| row.get(k).and_then(|v| v.as_str()).map(str::to_string);
            let b = |k: &str| row.get(k).and_then(|v| v.as_bool());
            let event_slug = row
                .get("events")
                .and_then(|v| v.as_array())
                .and_then(|events| events.first())
                .and_then(|e| e.get("slug"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let slug = s("slug");
            let url = event_slug
                .as_ref()
                .map(|e| format!("https://polymarket.com/event/{e}"))
                .or_else(|| {
                    slug.as_ref()
                        .map(|m| format!("https://polymarket.com/market/{m}"))
                });
            MarketMeta {
                question: s("question"),
                description: s("description"),
                slug,
                event_slug,
                url,
                active: b("active"),
                closed: b("closed"),
                accepting_orders: b("acceptingOrders"),
                end_date: s("endDate"),
                resolution_status: s("umaResolutionStatus"),
                outcomes: row.get("outcomes").cloned(),
                last_trade_price: num(row.get("lastTradePrice")),
                available: true,
                error: None,
            }
        }
        Err(err) => MarketMeta {
            available: false,
            error: Some(err),
            ..Default::default()
        },
    }
}
