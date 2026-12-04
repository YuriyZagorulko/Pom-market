//! Pure CLOB capture rules. This module does not open a socket and does not call `run_backtest`.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde_json::Value;
use std::str::FromStr;

use crate::backtest::{Event, EventKind, Level};

pub const SCHEMA_VERSION: &str = "clob-capture-1";

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedRow {
    pub event_kind: String,
    pub exchange_ts_ms: Option<i64>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub price_raw: Option<String>,
    pub size_raw: Option<String>,
    pub side: Option<String>,
    pub source_hash: Option<String>,
    pub best_bid_raw: Option<String>,
    pub best_ask_raw: Option<String>,
    pub bids_json: Option<String>,
    pub asks_json: Option<String>,
    pub tick_size_raw: Option<String>,
    pub detail_raw: Option<String>,
    pub raw_payload: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Events(Vec<CapturedRow>),
    Heartbeat,
}

pub fn parse_frame(text: &str) -> Result<Frame, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty payload".into());
    }
    if trimmed.eq_ignore_ascii_case("ping") || trimmed.eq_ignore_ascii_case("pong") {
        return Ok(Frame::Heartbeat);
    }
    let value: Value =
        serde_json::from_str(trimmed).map_err(|err| format!("invalid payload: {err}"))?;
    let mut rows = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                rows.extend(rows_of(&item, trimmed)?);
            }
        }
        other => rows.extend(rows_of(&other, trimmed)?),
    }
    Ok(Frame::Events(rows))
}

fn infer_event_kind(value: &Value) -> String {
    if value
        .get("price_changes")
        .and_then(|v| v.as_array())
        .is_some_and(|items| !items.is_empty())
    {
        return "price_change".into();
    }
    if value.get("bids").is_some() || value.get("asks").is_some() {
        return "book".into();
    }
    "unknown".into()
}

fn rows_of(value: &Value, raw: &str) -> Result<Vec<CapturedRow>, String> {
    if !value.is_object() {
        return Err("invalid payload: event is not an object".into());
    }
    let kind = text(value, &["event_type", "type"]).unwrap_or_else(|| infer_event_kind(value));
    let exchange_ts_ms = exchange_millis(value.get("timestamp"));
    let condition_id = text(value, &["market", "condition_id"]);
    let base = |token: Option<String>| CapturedRow {
        event_kind: kind.clone(),
        exchange_ts_ms,
        condition_id: condition_id.clone(),
        token_id: token,
        price_raw: None,
        size_raw: None,
        side: None,
        source_hash: text(value, &["hash"]),
        best_bid_raw: None,
        best_ask_raw: None,
        bids_json: None,
        asks_json: None,
        tick_size_raw: None,
        detail_raw: None,
        raw_payload: raw.to_string(),
    };
    match kind.as_str() {
        "price_change" => {
            let changes = value
                .get("price_changes")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if changes.is_empty() {
                let mut row = base(text(value, &["asset_id", "token_id"]));
                row.price_raw = literal(value.get("price"));
                row.size_raw = literal(value.get("size"));
                row.side = text(value, &["side"]);
                return Ok(vec![row]);
            }
            Ok(changes
                .iter()
                .map(|change| {
                    let mut row = base(text(change, &["asset_id", "token_id"]));
                    row.price_raw = literal(change.get("price"));
                    row.size_raw = literal(change.get("size"));
                    row.side = text(change, &["side"]);
                    row.source_hash = text(change, &["hash"]).or(row.source_hash.clone());
                    row.best_bid_raw = literal(change.get("best_bid"));
                    row.best_ask_raw = literal(change.get("best_ask"));
                    row
                })
                .collect())
        }
        "book" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.bids_json = value.get("bids").map(|v| v.to_string());
            row.asks_json = value.get("asks").map(|v| v.to_string());
            row.source_hash = text(value, &["hash"]);
            Ok(vec![row])
        }
        "last_trade_price" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.price_raw = literal(value.get("price"));
            row.size_raw = literal(value.get("size"));
            row.side = text(value, &["side"]);
            Ok(vec![row])
        }
        "tick_size_change" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.tick_size_raw =
                literal(value.get("new_tick_size")).or_else(|| literal(value.get("tick_size")));
            row.detail_raw = literal(value.get("old_tick_size"));
            Ok(vec![row])
        }
        "best_bid_ask" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.best_bid_raw = literal(value.get("best_bid"));
            row.best_ask_raw = literal(value.get("best_ask"));
            Ok(vec![row])
        }
        "market_resolved" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.detail_raw = text(value, &["winning_outcome", "winner"]);
            Ok(vec![row])
        }
        "new_market" => {
            let mut row = base(text(value, &["asset_id", "token_id"]));
            row.detail_raw = text(value, &["question"]);
            Ok(vec![row])
        }
        _ => Ok(vec![base(text(value, &["asset_id", "token_id"]))]),
    }
}

fn text(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    })
}

fn literal(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Millisecond timestamps stay milliseconds. Second-sized integers are not multiplied into fake milliseconds.
fn exchange_millis(value: Option<&Value>) -> Option<i64> {
    let raw = literal(value)?;
    if raw.contains('.') || raw.contains('-') || raw.chars().any(|c| !c.is_ascii_digit()) {
        return None;
    }
    let n: i64 = raw.parse().ok()?;
    if raw.len() >= 13 {
        Some(n)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncState {
    AwaitingSnapshot,
    Synced,
    Gapped,
}

#[derive(Clone, Debug, Default)]
pub struct Book {
    pub bids: BTreeMap<Decimal, Decimal>,
    pub asks: BTreeMap<Decimal, Decimal>,
}

#[derive(Clone, Debug)]
pub struct TokenSync {
    pub state: SyncState,
    pub book: Book,
}

impl Default for TokenSync {
    fn default() -> Self {
        Self {
            state: SyncState::AwaitingSnapshot,
            book: Book::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Apply {
    Synced,
    Applied,
    Ignored,
    Removed,
}

pub fn apply_row(sync: &mut TokenSync, row: &CapturedRow) -> Apply {
    match row.event_kind.as_str() {
        "book" => match levels(row.bids_json.as_deref(), row.asks_json.as_deref()) {
            Some((bids, asks)) => {
                sync.book.bids = bids;
                sync.book.asks = asks;
                sync.state = SyncState::Synced;
                Apply::Synced
            }
            None => Apply::Ignored,
        },
        "price_change" => {
            if sync.state == SyncState::AwaitingSnapshot {
                sync.state = SyncState::Synced;
            }
            if sync.state != SyncState::Synced {
                return Apply::Ignored;
            }
            let Some(side_bid) = side_bid(row.side.as_deref()) else {
                return Apply::Ignored;
            };
            let Some(price) = dec(row.price_raw.as_deref()) else {
                return Apply::Ignored;
            };
            let Some(size) = dec(row.size_raw.as_deref()) else {
                return Apply::Ignored;
            };
            let levels = if side_bid {
                &mut sync.book.bids
            } else {
                &mut sync.book.asks
            };
            if size.is_zero() {
                levels.remove(&price);
                Apply::Removed
            } else {
                levels.insert(price, size);
                Apply::Applied
            }
        }
        _ => Apply::Ignored,
    }
}

pub fn gap_all(tokens: &mut BTreeMap<String, TokenSync>) {
    for token in tokens.values_mut() {
        if token.state == SyncState::Synced {
            token.state = SyncState::Gapped;
        }
    }
}

fn side_bid(side: Option<&str>) -> Option<bool> {
    match side?.to_ascii_uppercase().as_str() {
        "BUY" | "BID" => Some(true),
        "SELL" | "ASK" => Some(false),
        _ => None,
    }
}

fn dec(raw: Option<&str>) -> Option<Decimal> {
    Decimal::from_str(raw?).ok().map(|d| d.normalize())
}

fn levels(
    bids: Option<&str>,
    asks: Option<&str>,
) -> Option<(BTreeMap<Decimal, Decimal>, BTreeMap<Decimal, Decimal>)> {
    Some((
        parse_levels(bids.unwrap_or("[]"))?,
        parse_levels(asks.unwrap_or("[]"))?,
    ))
}

fn parse_levels(text: &str) -> Option<BTreeMap<Decimal, Decimal>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let rows = value.as_array()?;
    let mut map = BTreeMap::new();
    for row in rows {
        let price = dec(literal(row.get("price")).as_deref())?;
        let size = dec(literal(row.get("size")).as_deref())?;
        if size.is_zero() {
            map.remove(&price);
        } else {
            map.insert(price, size);
        }
    }
    Some(map)
}

pub fn adapt_events(rows: &[CapturedRow], gap_count: u64) -> Result<Vec<Event>, String> {
    if gap_count > 0 {
        return Err("interval has a gap".into());
    }
    let mut saw_book = false;
    let mut events = Vec::new();
    for (ordinal, row) in rows.iter().enumerate() {
        if row.event_kind == "gap" {
            return Err("interval has a gap".into());
        }
        let Some(token) = row.token_id.clone() else {
            continue;
        };
        let Some(ts) = row.exchange_ts_ms else {
            continue;
        };
        let Ok(seq) = u32::try_from(ordinal) else {
            continue;
        };
        let kind = match row.event_kind.as_str() {
            "book" => {
                let (bids, asks) = levels(row.bids_json.as_deref(), row.asks_json.as_deref())
                    .ok_or_else(|| "book levels".to_string())?;
                saw_book = true;
                EventKind::Snapshot {
                    token,
                    bids: to_levels(&bids),
                    asks: to_levels(&asks),
                }
            }
            "price_change" => {
                if !saw_book {
                    return Err("delta before snapshot".into());
                }
                let side_bid =
                    side_bid(row.side.as_deref()).ok_or_else(|| "delta side".to_string())?;
                let price =
                    dec(row.price_raw.as_deref()).ok_or_else(|| "delta price".to_string())?;
                let size = dec(row.size_raw.as_deref()).ok_or_else(|| "delta size".to_string())?;
                EventKind::Delta {
                    token,
                    side_bid,
                    price,
                    size,
                }
            }
            "last_trade_price" => {
                let trade_id = row
                    .source_hash
                    .clone()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "trade hash absent".to_string())?;
                let price =
                    dec(row.price_raw.as_deref()).ok_or_else(|| "trade price".to_string())?;
                let size = dec(row.size_raw.as_deref()).ok_or_else(|| "trade size".to_string())?;
                EventKind::TradePrint {
                    trade_id,
                    token,
                    mirror_id: None,
                    price,
                    size,
                }
            }
            "market_resolved" => {
                let winner = row
                    .detail_raw
                    .clone()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "winner absent".to_string())?;
                let market = row.condition_id.clone().unwrap_or(token);
                EventKind::Resolved {
                    market,
                    winner_token: winner,
                }
            }
            _ => continue,
        };
        events.push(Event {
            seq,
            ts_ms: ts,
            kind,
        });
    }
    if !saw_book {
        return Err("initial snapshot absent".into());
    }
    Ok(events)
}

fn to_levels(map: &BTreeMap<Decimal, Decimal>) -> Vec<Level> {
    map.iter()
        .map(|(price, size)| Level {
            price: *price,
            size: *size,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesiredToken {
    pub condition_id: String,
    pub token_id: String,
    pub outcome: String,
    pub consumers: BTreeSet<String>,
}

pub fn merge_targets(parts: Vec<DesiredToken>) -> Vec<DesiredToken> {
    let mut by_token: BTreeMap<String, DesiredToken> = BTreeMap::new();
    for part in parts {
        if part.token_id.is_empty() || part.condition_id.is_empty() {
            continue;
        }
        by_token
            .entry(part.token_id.clone())
            .and_modify(|existing| {
                existing.consumers.extend(part.consumers.iter().cloned());
                if existing.outcome.is_empty() {
                    existing.outcome = part.outcome.clone();
                }
            })
            .or_insert(part);
    }
    by_token.into_values().collect()
}

pub fn subscription_diff(
    active: &BTreeSet<String>,
    desired: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let add: Vec<_> = desired.difference(active).cloned().collect();
    let remove: Vec<_> = active.difference(desired).cloned().collect();
    (add, remove)
}

pub fn initial_subscribe(tokens: &[String]) -> String {
    serde_json::json!({
        "assets_ids": tokens,
        "type": "market",
        "custom_feature_enabled": true
    })
    .to_string()
}

pub fn dynamic_subscribe(tokens: &[String]) -> String {
    serde_json::json!({
        "assets_ids": tokens,
        "operation": "subscribe",
        "custom_feature_enabled": true
    })
    .to_string()
}

pub fn dynamic_unsubscribe(tokens: &[String]) -> String {
    serde_json::json!({ "assets_ids": tokens, "operation": "unsubscribe" }).to_string()
}

pub fn backoff_with_jitter(attempt: u64) -> std::time::Duration {
    let base = (1u64 << attempt.min(5)).min(30);
    let jitter = attempt.wrapping_mul(17) % 5;
    std::time::Duration::from_secs(base + jitter)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskDecision {
    Ok,
    Warn,
    Stop,
}

pub fn disk_decision(
    used_bytes: u64,
    free_bytes: u64,
    warn_bytes: u64,
    limit_bytes: u64,
    free_floor_bytes: u64,
) -> DiskDecision {
    if used_bytes >= limit_bytes || free_bytes < free_floor_bytes {
        DiskDecision::Stop
    } else if used_bytes >= warn_bytes {
        DiskDecision::Warn
    } else {
        DiskDecision::Ok
    }
}

/// Stable identity for an event that must not be stored twice.
/// Book snapshots are excluded: after a gap the same hash is a new snapshot.
/// A timestamp alone is never the key.
pub fn fact_key(row: &CapturedRow) -> Option<String> {
    let token = row.token_id.as_deref().filter(|value| !value.is_empty())?;
    match row.event_kind.as_str() {
        "book" | "gap" | "best_bid_ask" => None,
        "last_trade_price" | "market_resolved" => {
            if let Some(hash) = row.source_hash.as_deref().filter(|value| !value.is_empty()) {
                return Some(format!("{}|{token}|{hash}", row.event_kind));
            }
            let ts = row.exchange_ts_ms?;
            Some(format!(
                "{}|{token}|{ts}|{}|{}|{}",
                row.event_kind,
                row.price_raw.as_deref().unwrap_or(""),
                row.size_raw.as_deref().unwrap_or(""),
                row.side.as_deref().unwrap_or("")
            ))
        }
        other => {
            let hash = row
                .source_hash
                .as_deref()
                .filter(|value| !value.is_empty())?;
            Some(format!("{other}|{token}|{hash}"))
        }
    }
}

pub fn settle_status(requested: &str, gap_count: u64, still_open: bool) -> String {
    if still_open {
        return "capturing".into();
    }
    if requested == "insufficient_storage" {
        return "insufficient_storage".into();
    }
    if requested == "unavailable" {
        return "unavailable".into();
    }
    if gap_count > 0 {
        return if requested == "interrupted" {
            "interrupted"
        } else {
            "partial"
        }
        .into();
    }
    "complete".into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    Stored,
    Gap,
}

pub fn admit(len: usize, capacity: usize) -> Admit {
    if len >= capacity {
        Admit::Gap
    } else {
        Admit::Stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn book() -> String {
        json!({
            "event_type": "book",
            "asset_id": "yes-token",
            "market": "0xabc",
            "timestamp": "1780697557998",
            "hash": "abc",
            "bids": [{"price": "0.42", "size": "10"}],
            "asks": [{"price": "0.44", "size": "8"}]
        })
        .to_string()
    }

    #[test]
    fn parses_each_event_and_keeps_the_raw_payload() {
        let raw = book();
        let Frame::Events(rows) = parse_frame(&raw).unwrap() else {
            panic!("events")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_kind, "book");
        assert_eq!(rows[0].exchange_ts_ms, Some(1_780_697_557_998));
        assert_eq!(rows[0].raw_payload, raw);
        assert_eq!(rows[0].token_id.as_deref(), Some("yes-token"));

        let changes = json!({
            "event_type": "price_change",
            "market": "0xabc",
            "timestamp": "1780697558000",
            "price_changes": [
                {"asset_id": "yes-token", "price": "0.42", "size": "0", "side": "BUY", "hash": "h1"},
                {"asset_id": "no-token", "price": "0.58", "size": "4", "side": "SELL", "hash": "h2"}
            ]
        })
        .to_string();
        let Frame::Events(rows) = parse_frame(&changes).unwrap() else {
            panic!("events")
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].size_raw.as_deref(), Some("0"));
        assert_eq!(rows[1].token_id.as_deref(), Some("no-token"));
        assert_eq!(rows[0].raw_payload, changes);
        assert_eq!(rows[0].exchange_ts_ms, rows[1].exchange_ts_ms);

        let legacy = json!({
            "market": "0xabc",
            "timestamp": "1780697558000",
            "price_changes": [
                {"asset_id": "yes-token", "price": "0.42", "size": "1", "side": "BUY"}
            ]
        })
        .to_string();
        let Frame::Events(rows) = parse_frame(&legacy).unwrap() else {
            panic!("events")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_kind, "price_change");

        for (kind, body) in [
            (
                "last_trade_price",
                json!({"event_type":"last_trade_price","asset_id":"yes-token","price":"0.42","size":"2","side":"BUY","timestamp":"1780697558001","hash":"t"}),
            ),
            (
                "tick_size_change",
                json!({"event_type":"tick_size_change","asset_id":"yes-token","old_tick_size":"0.01","new_tick_size":"0.001","timestamp":"1780697558002"}),
            ),
            (
                "best_bid_ask",
                json!({"event_type":"best_bid_ask","asset_id":"yes-token","best_bid":"0.41","best_ask":"0.43","timestamp":"1780697558003"}),
            ),
            (
                "market_resolved",
                json!({"event_type":"market_resolved","market":"0xabc","winning_outcome":"Yes","timestamp":"1780697558004"}),
            ),
            (
                "new_market",
                json!({"event_type":"new_market","market":"0xabc","question":"Rain?","timestamp":"1780697558005"}),
            ),
        ] {
            let text = body.to_string();
            let Frame::Events(rows) = parse_frame(&text).unwrap() else {
                panic!("{kind}")
            };
            assert_eq!(rows[0].event_kind, kind);
            assert_eq!(rows[0].raw_payload, text);
        }
    }

    #[test]
    fn same_timestamp_is_not_collapsed_and_seconds_are_not_promoted() {
        let text = json!([
            {"event_type":"best_bid_ask","asset_id":"a","best_bid":"0.1","best_ask":"0.2","timestamp":"1780697558000"},
            {"event_type":"best_bid_ask","asset_id":"b","best_bid":"0.3","best_ask":"0.4","timestamp":"1780697558000"}
        ])
        .to_string();
        let Frame::Events(rows) = parse_frame(&text).unwrap() else {
            panic!("events")
        };
        assert_eq!(rows.len(), 2);
        assert!(parse_frame(
            r#"{"event_type":"book","asset_id":"a","timestamp":"1780697558","bids":[],"asks":[]}"#
        )
        .unwrap()
        .events()[0]
            .exchange_ts_ms
            .is_none());
    }

    #[test]
    fn unknown_and_invalid_payloads_are_distinct() {
        let Frame::Events(rows) =
            parse_frame(r#"{"event_type":"future_thing","asset_id":"a"}"#).unwrap()
        else {
            panic!("events")
        };
        assert_eq!(rows[0].event_kind, "future_thing");
        assert!(parse_frame("{").is_err());
        let Frame::Events(rows) = parse_frame(r#"{"event_type":"price_change","timestamp":"1780697558000","price_changes":[{"price":"0.2","size":"1","side":"BUY"}]}"#).unwrap() else { panic!("events") };
        assert!(rows[0].token_id.is_none());
    }

    #[test]
    fn size_zero_removes_a_level_and_a_gap_blocks_the_old_book() {
        let Frame::Events(book_rows) = parse_frame(&book()).unwrap() else {
            panic!("book")
        };
        let mut sync = TokenSync::default();
        assert_eq!(apply_row(&mut sync, &book_rows[0]), Apply::Synced);
        let remove = CapturedRow {
            event_kind: "price_change".into(),
            token_id: Some("yes-token".into()),
            price_raw: Some("0.42".into()),
            size_raw: Some("0".into()),
            side: Some("BUY".into()),
            exchange_ts_ms: Some(1),
            ..empty()
        };
        assert_eq!(apply_row(&mut sync, &remove), Apply::Removed);
        assert!(sync.book.bids.is_empty());
        let mut map = BTreeMap::from([("yes-token".into(), sync)]);
        gap_all(&mut map);
        assert_eq!(map["yes-token"].state, SyncState::Gapped);
        assert_eq!(
            apply_row(map.get_mut("yes-token").unwrap(), &remove),
            Apply::Ignored
        );
        assert!(adapt_events(&[book_rows[0].clone()], 1).is_err());
        let rebuilt = CapturedRow {
            event_kind: "book".into(),
            token_id: Some("yes-token".into()),
            bids_json: Some(r#"[{"price":"0.42","size":"7"}]"#.into()),
            asks_json: Some("[]".into()),
            exchange_ts_ms: Some(2),
            raw_payload: "snapshot".into(),
            ..empty()
        };
        assert_eq!(
            apply_row(map.get_mut("yes-token").unwrap(), &rebuilt),
            Apply::Synced
        );
        assert_eq!(map["yes-token"].book.bids.len(), 1);
        assert_eq!(map["yes-token"].state, SyncState::Synced);
    }

    #[test]
    fn adapter_requires_a_snapshot_and_replays_a_clean_interval() {
        let Frame::Events(book_rows) = parse_frame(&book()).unwrap() else {
            panic!("book")
        };
        let delta = CapturedRow {
            event_kind: "price_change".into(),
            token_id: Some("yes-token".into()),
            price_raw: Some("0.42".into()),
            size_raw: Some("6".into()),
            side: Some("BUY".into()),
            exchange_ts_ms: Some(1_780_697_557_999),
            raw_payload: "delta".into(),
            ..empty()
        };
        assert!(adapt_events(&[delta.clone()], 0).is_err());
        let events = adapt_events(&[book_rows[0].clone(), delta], 0).unwrap();
        assert!(matches!(events[0].kind, EventKind::Snapshot { .. }));
        assert!(matches!(
            events[1].kind,
            EventKind::Delta { side_bid: true, .. }
        ));
        assert_eq!(
            events,
            adapt_events(&[book_rows[0].clone(), events_delta()], 0).unwrap()
        );
    }

    fn events_delta() -> CapturedRow {
        CapturedRow {
            event_kind: "price_change".into(),
            token_id: Some("yes-token".into()),
            price_raw: Some("0.42".into()),
            size_raw: Some("6".into()),
            side: Some("BUY".into()),
            exchange_ts_ms: Some(1_780_697_557_999),
            raw_payload: "delta".into(),
            ..empty()
        }
    }

    #[test]
    fn one_token_serves_many_consumers_and_yes_no_stay_distinct() {
        let merged = merge_targets(vec![
            DesiredToken {
                condition_id: "0xabc".into(),
                token_id: "yes".into(),
                outcome: "yes".into(),
                consumers: BTreeSet::from(["s1".into()]),
            },
            DesiredToken {
                condition_id: "0xabc".into(),
                token_id: "yes".into(),
                outcome: "yes".into(),
                consumers: BTreeSet::from(["s2".into()]),
            },
            DesiredToken {
                condition_id: "0xabc".into(),
                token_id: "no".into(),
                outcome: "no".into(),
                consumers: BTreeSet::from(["s1".into()]),
            },
        ]);
        assert_eq!(merged.len(), 2);
        let yes = merged.iter().find(|row| row.token_id == "yes").unwrap();
        assert_eq!(yes.consumers.len(), 2);
        let one_consumer = merge_targets(vec![DesiredToken {
            condition_id: "0xabc".into(),
            token_id: "yes".into(),
            outcome: "yes".into(),
            consumers: BTreeSet::from(["s1".into()]),
        }]);
        let (add_none, remove_none) = subscription_diff(
            &BTreeSet::from(["yes".into()]),
            &one_consumer
                .iter()
                .map(|row| row.token_id.clone())
                .collect(),
        );
        assert!(add_none.is_empty());
        assert!(remove_none.is_empty());
        let (add, remove) = subscription_diff(
            &BTreeSet::from(["yes".into()]),
            &BTreeSet::from(["yes".into(), "no".into()]),
        );
        assert_eq!(add, vec!["no".to_string()]);
        assert!(remove.is_empty());
        let message = initial_subscribe(&["yes".into()]);
        assert!(message.contains("\"type\":\"market\""));
        assert!(message.contains("custom_feature_enabled"));
        assert!(dynamic_subscribe(&["no".into()]).contains("subscribe"));
        assert!(dynamic_unsubscribe(&["yes".into()]).contains("unsubscribe"));
    }

    #[test]
    fn disk_limit_and_status_and_backpressure() {
        assert_eq!(
            disk_decision(10, 5_000, 100, 1_000, 1_000),
            DiskDecision::Ok
        );
        assert_eq!(
            disk_decision(100, 5_000, 100, 1_000, 1_000),
            DiskDecision::Warn
        );
        assert_eq!(
            disk_decision(1_000, 5_000, 100, 1_000, 1_000),
            DiskDecision::Stop
        );
        assert_eq!(disk_decision(10, 10, 100, 1_000, 1_000), DiskDecision::Stop);
        assert_eq!(settle_status("complete", 0, true), "capturing");
        assert_eq!(settle_status("complete", 0, false), "complete");
        assert_eq!(settle_status("complete", 1, false), "partial");
        assert_eq!(settle_status("interrupted", 1, false), "interrupted");
        assert_eq!(admit(1, 2), Admit::Stored);
        assert_eq!(admit(2, 2), Admit::Gap);
    }

    fn empty() -> CapturedRow {
        CapturedRow {
            event_kind: String::new(),
            exchange_ts_ms: None,
            condition_id: None,
            token_id: None,
            price_raw: None,
            size_raw: None,
            side: None,
            source_hash: None,
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: None,
            asks_json: None,
            tick_size_raw: None,
            detail_raw: None,
            raw_payload: String::new(),
        }
    }

    impl Frame {
        fn events(self) -> Vec<CapturedRow> {
            match self {
                Frame::Events(rows) => rows,
                Frame::Heartbeat => Vec::new(),
            }
        }
    }
}
