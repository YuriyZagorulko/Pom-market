use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::engine::{dedup_key, normalize_address, BookLevel, OrderBook};

#[derive(Clone, Debug)]
pub struct RawTrade {
    pub dedup_key: String,
    pub fragment_key: String,
    pub source_wallet: String,
    pub tx_hash: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: String,
    pub outcome: Option<String>,
    pub market_title: Option<String>,
    pub market_slug: Option<String>,
    pub event_title: Option<String>,
    pub event_slug: Option<String>,
    pub market_icon: Option<String>,
    pub activity_type: String,
    pub usdc_size: Option<Decimal>,
    pub side: String,
    pub price: Decimal,
    pub size_shares: Decimal,
    pub notional_usd: Decimal,
    pub event_ts: DateTime<Utc>,
    pub origin: String,
    pub raw: Value,
}

pub fn parse_activity_payload(payload: &Value, origin: &str) -> Vec<RawTrade> {
    let rows = match payload {
        Value::Array(items) => items.clone(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("data").or_else(|| map.get("trades")) {
                items.clone()
            } else {
                vec![payload.clone()]
            }
        }
        _ => Vec::new(),
    };
    rows.iter()
        .filter_map(|row| trade_from_value(row, origin))
        .collect()
}

fn trade_from_value(row: &Value, origin: &str) -> Option<RawTrade> {
    let kind = first_str(row, &["type", "activity_type", "event_type"]).unwrap_or_default();
    let kind_l = kind.to_ascii_lowercase();
    if matches!(
        kind_l.as_str(),
        "redeem" | "split" | "merge" | "reward" | "yield" | "conversion"
    ) {
        return None;
    }
    let side_raw = first_str(row, &["side"])?;
    let side = match side_raw.to_ascii_lowercase().as_str() {
        "buy" | "b" | "0" => "buy",
        "sell" | "s" | "1" => "sell",
        _ => return None,
    };
    let wallet = first_str(
        row,
        &["proxy_wallet", "proxyWallet", "user", "maker", "wallet"],
    )?;
    if wallet.len() < 4 {
        return None;
    }
    let token_id = first_str(
        row,
        &["token_id", "tokenId", "asset", "asset_id", "assetId"],
    )?;
    let price = first_decimal(row, &["price"])?;
    let size = first_decimal(row, &["size", "shares", "size_shares"])?;
    if price <= Decimal::ZERO || size <= Decimal::ZERO {
        return None;
    }
    let tx = first_str(
        row,
        &["transaction_hash", "transactionHash", "tx_hash", "txHash"],
    )
    .filter(|s| !s.is_empty());
    let event_ts = first_timestamp(row, &["timestamp", "match_time", "matchTime", "created_at"])?;
    let wallet_n = normalize_address(&wallet);
    let dedup = if let Some(tx) = &tx {
        dedup_key(tx, &wallet_n, &token_id, side)
    } else {
        format!(
            "notx|{wallet_n}|{token_id}|{side}|{}|{price}|{size}",
            event_ts.timestamp_millis()
        )
    };
    // Origin omitted so data_api + rtds duplicates share one fragment (no double-counted size).
    let fragment_key = format!("{dedup}|{price}|{size}");
    let usdc = first_decimal(row, &["usdc_size", "usdcSize"]);
    let notional = usdc
        .filter(|u| *u > Decimal::ZERO)
        .unwrap_or_else(|| (price * size).round_dp(8));
    Some(RawTrade {
        dedup_key: dedup,
        fragment_key,
        source_wallet: wallet_n,
        tx_hash: tx,
        condition_id: first_str(row, &["condition_id", "conditionId"]),
        token_id,
        outcome: first_str(row, &["outcome", "outcome_name"]),
        market_title: first_str(row, &["title", "market_title", "question"]),
        market_slug: first_str(row, &["slug", "market_slug"]),
        event_title: first_str(row, &["event_title", "eventTitle"]),
        event_slug: first_str(row, &["event_slug", "eventSlug"]),
        market_icon: first_str(row, &["icon", "image", "marketImage", "market_image"]),
        activity_type: first_str(row, &["type", "activity_type", "event_type"])
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "trade".to_string()),
        usdc_size: usdc,
        side: side.to_string(),
        price,
        size_shares: size,
        notional_usd: notional,
        event_ts,
        origin: origin.to_string(),
        raw: row.clone(),
    })
}

/// REDEEM / resolution rows from `/v2/activity` (not merged into trade fills).
#[derive(Clone, Debug)]
pub struct RawCashflow {
    pub dedup_key: String,
    pub event_type: String,
    pub resolution_class: String,
    pub source_wallet: String,
    pub tx_hash: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: String,
    pub size_shares: Decimal,
    /// `None` when payout is unknown (do not simulate a credit).
    pub payout_usd: Option<Decimal>,
    pub event_ts: DateTime<Utc>,
    pub origin: String,
    pub raw: Value,
}

pub fn parse_activity_cashflows(payload: &Value, origin: &str) -> Vec<RawCashflow> {
    let rows = match payload {
        Value::Array(items) => items.clone(),
        Value::Object(map) => map
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    rows.iter()
        .filter_map(|row| cashflow_from_value(row, origin))
        .collect()
}

fn cashflow_from_value(row: &Value, origin: &str) -> Option<RawCashflow> {
    let kind = first_str(row, &["type", "activity_type", "event_type"]).unwrap_or_default();
    if kind.to_ascii_lowercase() != "redeem" {
        return None;
    }
    let wallet = first_str(
        row,
        &["proxy_wallet", "proxyWallet", "user", "maker", "wallet"],
    )?;
    let token_id = first_str(
        row,
        &["token_id", "tokenId", "asset", "asset_id", "assetId"],
    )?;
    let size = first_decimal(row, &["size", "shares", "size_shares"])?;
    if size <= Decimal::ZERO {
        return None;
    }
    let event_ts = first_timestamp(row, &["timestamp", "match_time", "matchTime", "created_at"])?;
    let tx = first_str(
        row,
        &["transaction_hash", "transactionHash", "tx_hash", "txHash"],
    )
    .filter(|s| !s.is_empty());
    let payout_field = row.get("usdc_size").or_else(|| row.get("usdcSize"));
    let payout_usd = payout_field.and_then(value_decimal);
    let resolution_class = if payout_field.is_none() {
        "unresolved".to_string()
    } else if payout_usd.unwrap_or(Decimal::ZERO) > Decimal::ZERO {
        "winning".to_string()
    } else {
        "losing".to_string()
    };
    let payout_key = payout_usd
        .map(|p| p.normalize().to_string())
        .unwrap_or_else(|| "na".to_string());
    let wallet_n = normalize_address(&wallet);
    let dedup = if let Some(tx) = &tx {
        format!(
            "redeem|{tx}|{wallet_n}|{token_id}|{}|{payout_key}",
            size.normalize()
        )
    } else {
        format!(
            "redeem|notx|{wallet_n}|{token_id}|{}|{payout_key}|{}",
            size.normalize(),
            event_ts.timestamp_millis()
        )
    };
    Some(RawCashflow {
        dedup_key: dedup,
        event_type: "redeem".to_string(),
        resolution_class,
        source_wallet: wallet_n,
        tx_hash: tx,
        condition_id: first_str(row, &["condition_id", "conditionId"]),
        token_id,
        size_shares: size,
        payout_usd,
        event_ts,
        origin: origin.to_string(),
        raw: row.clone(),
    })
}

/// Unix seconds from a CLOB `/book` payload. Milliseconds above 1e12 are converted.
/// A missing or unusable value is `None`. The caller must not invent "now".
/// Venue book clock in milliseconds, for ordering two reads of one book. `None`
/// unless the payload carries a millisecond clock.
pub fn book_timestamp_ms(payload: &Value) -> Option<i64> {
    let value = payload
        .get("timestamp")
        .or_else(|| payload.get("timestamp_ms"))?;
    let raw = match value {
        Value::String(text) => text.parse::<i64>().ok()?,
        Value::Number(number) => number.as_i64()?,
        _ => return None,
    };
    (raw >= 1_000_000_000_000).then_some(raw)
}

pub fn book_timestamp_secs(payload: &Value) -> Option<i64> {
    let value = payload
        .get("timestamp")
        .or_else(|| payload.get("timestamp_ms"))?;
    let raw = match value {
        Value::String(text) => text.parse::<i64>().ok()?,
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value as i64)
        })?,
        _ => return None,
    };
    if raw <= 0 {
        return None;
    }
    let secs = if raw >= 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    if secs < 1_000_000_000 {
        return None;
    }
    Some(secs)
}

/// Venue clock at which a `/book` response was produced, from its HTTP `Date` header.
/// This is evidence that the book was still current at that moment even when its own
/// `timestamp` (last change) is old. A response served from a cache is not evidence:
/// `cf-cache-status` HIT / STALE / UPDATING / REVALIDATED, or any `Age` above zero,
/// returns `None`. A missing or unparseable `Date` returns `None`. The caller must not
/// replace a `None` with the local clock.
pub fn book_served_at_secs(
    date: Option<&str>,
    cache_status: Option<&str>,
    age: Option<&str>,
) -> Option<i64> {
    if let Some(status) = cache_status {
        let status = status.trim().to_ascii_uppercase();
        if matches!(
            status.as_str(),
            "HIT" | "STALE" | "UPDATING" | "REVALIDATED"
        ) {
            return None;
        }
    }
    if let Some(age) = age {
        match age.trim().parse::<i64>() {
            Ok(0) => {}
            _ => return None,
        }
    }
    let parsed = DateTime::parse_from_rfc2822(date?.trim()).ok()?;
    let secs = parsed.timestamp();
    if secs < 1_000_000_000 {
        return None;
    }
    Some(secs)
}

pub fn parse_order_book(payload: &Value) -> Option<OrderBook> {
    let bids = levels(payload.get("bids")?);
    let asks = levels(payload.get("asks")?);
    let tick = payload
        .get("tick_size")
        .or_else(|| payload.get("tickSize"))
        .and_then(value_decimal)
        .unwrap_or(Decimal::new(1, 2));
    let min_order_size = payload
        .get("min_order_size")
        .or_else(|| payload.get("minOrderSize"))
        .and_then(value_decimal)
        .unwrap_or(Decimal::ZERO);
    Some(
        OrderBook {
            bids,
            asks,
            tick,
            min_order_size,
        }
        .normalized(),
    )
}

fn levels(value: &Value) -> Vec<BookLevel> {
    let Value::Array(items) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let (price, size) = if let Value::Object(map) = item {
                let price = map.get("price").and_then(value_decimal)?;
                let size = map
                    .get("size")
                    .or_else(|| map.get("amount"))
                    .and_then(value_decimal)?;
                (price, size)
            } else if let Value::Array(pair) = item {
                (value_decimal(pair.first()?)?, value_decimal(pair.get(1)?)?)
            } else {
                return None;
            };
            Some(BookLevel { price, size })
        })
        .collect()
}

fn first_str(row: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = row.get(*key) {
            match value {
                Value::String(s) if !s.is_empty() => return Some(s.clone()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn first_decimal(row: &Value, keys: &[&str]) -> Option<Decimal> {
    for key in keys {
        if let Some(value) = row.get(*key) {
            if let Some(d) = value_decimal(value) {
                return Some(d);
            }
        }
    }
    None
}

fn value_decimal(value: &Value) -> Option<Decimal> {
    match value {
        Value::String(s) => Decimal::from_str_exact(s).ok().or_else(|| s.parse().ok()),
        Value::Number(n) => Decimal::from_str_exact(&n.to_string()).ok(),
        _ => None,
    }
}

fn first_timestamp(row: &Value, keys: &[&str]) -> Option<DateTime<Utc>> {
    for key in keys {
        let Some(value) = row.get(*key) else { continue };
        if let Some(ts) = parse_timestamp(value) {
            return Some(ts);
        }
    }
    None
}

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::Number(n) => {
            let n = n.as_i64()?;
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            Utc.timestamp_opt(secs, 0).single()
        }
        Value::String(s) => {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&Utc));
            }
            let n: i64 = s.parse().ok()?;
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            Utc.timestamp_opt(secs, 0).single()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_v2_envelope_and_camel_case_and_skips_redeem() {
        let payload = json!({
            "data": [
                {
                    "proxy_wallet": "0xAa",
                    "transaction_hash": "0xabc",
                    "token_id": "55",
                    "condition_id": "c1",
                    "side": "BUY",
                    "price": "0.42",
                    "size": "10",
                    "timestamp": 1_700_000_000,
                    "title": "Market",
                    "slug": "market"
                },
                {
                    "proxyWallet": "0xAa",
                    "transactionHash": "0xabc",
                    "asset": "55",
                    "side": "buy",
                    "price": 0.42,
                    "size": 3,
                    "timestamp": "1700000000000"
                },
                {"type": "REDEEM", "side": "SELL", "price": "1", "size": "1", "proxy_wallet": "0xAa", "token_id": "1", "timestamp": 1}
            ]
        });
        let trades = parse_activity_payload(&payload, "data_api");
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].dedup_key, trades[1].dedup_key);
        assert_ne!(trades[0].size_shares, trades[1].size_shares);
        assert_eq!(trades[0].side, "buy");
    }

    #[test]
    fn parses_live_v2_activity_trade() {
        let payload = json!({
            "data": [{
                "proxy_wallet": "0x4aba910be73fbaf43d2c8abdca7b8bb4533bf791",
                "timestamp": 1794175027,
                "condition_id": "0xcda676875a6c0a7f3969d2cf6ce9ac3692094a5a92f0bd563f701cf6795edde7",
                "type": "TRADE",
                "size": 7.0,
                "price": 0.739,
                "token_id": "56206431132243753610537917136876004064403943701239790116852423493128959129886",
                "side": "BUY",
                "title": "Will the price of Ethereum be above $2,100 on November 9?",
                "slug": "ethereum-above-2100-on-november-9-2026",
                "outcome": "Yes",
                "transaction_hash": "0x1bd772b6550efe975d53f9c85d1c56644833aa0debbb52ebbc08ab3e77163b13"
            }],
            "pagination": {"has_more": true, "next_cursor": "cursor"}
        });
        let trades = parse_activity_payload(&payload, "data_api");
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].side, "buy");
        assert_eq!(trades[0].outcome.as_deref(), Some("Yes"));
        assert_eq!(trades[0].size_shares.normalize().to_string(), "7");
        assert!(trades[0]
            .dedup_key
            .contains("0x1bd772b6550efe975d53f9c85d1c56644833aa0debbb52ebbc08ab3e77163b13"));
        let again = parse_activity_payload(&payload, "rtds");
        assert_eq!(trades[0].dedup_key, again[0].dedup_key);
        assert_eq!(trades[0].fragment_key, again[0].fragment_key);
    }

    #[test]
    fn parses_icon_event_slug_and_usdc_size() {
        let payload = json!([{
            "proxy_wallet": "0xAa",
            "transaction_hash": "0xicon",
            "token_id": "1",
            "side": "BUY",
            "price": "0.40",
            "size": "25",
            "usdcSize": 10,
            "timestamp": 1_700_000_000,
            "type": "TRADE",
            "title": "Q",
            "slug": "market-slug",
            "eventSlug": "event-slug",
            "icon": "https://polymarket-upload.s3.us-east-2.amazonaws.com/test.png"
        }]);
        let trades = parse_activity_payload(&payload, "data_api");
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].event_slug.as_deref(), Some("event-slug"));
        assert_eq!(trades[0].activity_type, "trade");
        assert_eq!(
            trades[0].market_icon.as_deref(),
            Some("https://polymarket-upload.s3.us-east-2.amazonaws.com/test.png")
        );
        assert_eq!(trades[0].usdc_size.unwrap().normalize().to_string(), "10");
        assert_eq!(trades[0].notional_usd.normalize().to_string(), "10");
        assert!(trades[0].event_title.is_none());
    }

    #[test]
    fn book_sorts_asks_ascending() {
        let book = parse_order_book(&json!({
            "asks": [{"price": "0.62", "size": "5"}, {"price": "0.48", "size": "8"}],
            "bids": [{"price": "0.40", "size": "2"}, {"price": "0.44", "size": "1"}],
            "tick_size": "0.01"
        }))
        .unwrap();
        assert_eq!(book.asks[0].price.to_string(), "0.48");
        assert_eq!(book.bids[0].price.to_string(), "0.44");
        assert!(book_timestamp_secs(&json!({"bids": [], "asks": []})).is_none());
    }

    #[test]
    fn book_timestamp_keeps_seconds_and_milliseconds() {
        assert_eq!(
            book_timestamp_secs(&json!({"timestamp": "1700000000000"})),
            Some(1_700_000_000)
        );
        assert_eq!(
            book_timestamp_secs(&json!({"timestamp": 1_700_000_060})),
            Some(1_700_000_060)
        );
        assert!(book_timestamp_secs(&json!({"timestamp": "not-a-time"})).is_none());
        assert!(book_timestamp_secs(&json!({"timestamp": 0})).is_none());
    }

    #[test]
    fn book_served_at_reads_an_uncached_venue_date_only() {
        let date = Some("Tue, 08 Dec 2026 23:16:28 GMT");
        let expected = Utc
            .with_ymd_and_hms(2026, 12, 8, 23, 16, 28)
            .unwrap()
            .timestamp();
        assert_eq!(
            book_served_at_secs(date, Some("DYNAMIC"), None),
            Some(expected)
        );
        assert_eq!(
            book_served_at_secs(date, Some("miss"), Some("0")),
            Some(expected)
        );
        assert_eq!(book_served_at_secs(date, None, None), Some(expected));
        // A cached copy says nothing about the book now.
        assert_eq!(book_served_at_secs(date, Some("HIT"), None), None);
        assert_eq!(book_served_at_secs(date, Some("STALE"), None), None);
        assert_eq!(book_served_at_secs(date, Some("DYNAMIC"), Some("12")), None);
        assert_eq!(book_served_at_secs(date, None, Some("junk")), None);
        // No venue clock means no evidence.
        assert_eq!(book_served_at_secs(None, Some("DYNAMIC"), None), None);
        assert_eq!(book_served_at_secs(Some("yesterday"), None, None), None);
    }
}
