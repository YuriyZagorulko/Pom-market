//! Source adapters. Each adapter keeps the original payload byte-for-byte.
//! Wallet and trade identifiers are copied only from fields the payload contains.

use serde_json::Value;

use crate::event::{stable_id, CaptureEvent};

pub fn from_ws_message(raw: &str, received_us: i64) -> Result<Vec<CaptureEvent>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    if let Some(items) = value.as_array() {
        let mut out = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let text = item.to_string();
            out.extend(from_ws_value(&text, item, received_us, index)?);
        }
        return Ok(out);
    }
    from_ws_value(raw, &value, received_us, 0)
}

fn from_ws_value(
    raw: &str,
    value: &Value,
    received_us: i64,
    index: usize,
) -> Result<Vec<CaptureEvent>, String> {
    let kind = text(value, &["event_type", "type"]).unwrap_or_else(|| "unknown".into());
    match kind.as_str() {
        "book" => Ok(vec![book_event(raw, value, received_us)]),
        "price_change" => Ok(price_changes(raw, value, received_us)),
        "last_trade_price" => Ok(vec![trade_print(raw, value, received_us)]),
        "best_bid_ask" => Ok(vec![best_bid_ask(raw, value, received_us)]),
        "tick_size_change" => Ok(vec![tick_size(raw, value, received_us)]),
        "new_market" => Ok(vec![lifecycle(raw, value, received_us, "new_market")]),
        "market_resolved" => Ok(vec![lifecycle(raw, value, received_us, "market_resolved")]),
        _ => {
            let mut event = CaptureEvent::skeleton("clob_ws", &kind, raw, received_us);
            event.event_id = indexed_id("clob_ws", &kind, raw, index);
            event.token_id = text(value, &["asset_id", "assetId"]);
            event.condition_id = text(value, &["market", "conditionId", "condition_id"]);
            event.market_id = text(value, &["id", "market"]);
            event.timestamp_exchange_ms = millis(value.get("timestamp"));
            Ok(vec![event])
        }
    }
}

fn book_event(raw: &str, value: &Value, received_us: i64) -> CaptureEvent {
    let mut event = CaptureEvent::skeleton("clob_ws", "book", raw, received_us);
    event.token_id = text(value, &["asset_id", "assetId"]);
    event.condition_id = text(value, &["market", "conditionId"]);
    event.market_id = event.condition_id.clone();
    event.timestamp_exchange_ms = millis(value.get("timestamp"));
    event.book_hash = text(value, &["hash"]);
    event.tick_size =
        numberish(value.get("tick_size")).or_else(|| numberish(value.get("tickSize")));
    event.min_order_size =
        numberish(value.get("min_order_size")).or_else(|| numberish(value.get("minOrderSize")));
    event.bids_json = value.get("bids").map(|v| v.to_string());
    event.asks_json = value.get("asks").map(|v| v.to_string());
    event
}

fn price_changes(raw: &str, value: &Value, received_us: i64) -> Vec<CaptureEvent> {
    let changes = value
        .get("price_changes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if changes.is_empty() {
        let mut event = CaptureEvent::skeleton("clob_ws", "price_change", raw, received_us);
        fill_level(&mut event, value, value, received_us);
        return vec![event];
    }
    changes
        .iter()
        .enumerate()
        .map(|(index, change)| {
            let mut event = CaptureEvent::skeleton("clob_ws", "price_change", raw, received_us);
            event.event_id = indexed_id("clob_ws", "price_change", raw, index);
            fill_level(&mut event, value, change, received_us);
            event
        })
        .collect()
}

fn fill_level(event: &mut CaptureEvent, parent: &Value, change: &Value, _received_us: i64) {
    event.condition_id = text(parent, &["market", "conditionId"])
        .or_else(|| text(change, &["market", "conditionId"]));
    event.market_id = event.condition_id.clone();
    event.token_id = text(change, &["asset_id", "assetId"]).or_else(|| text(parent, &["asset_id"]));
    event.price = numberish(change.get("price"));
    event.size = numberish(change.get("size"));
    event.side = text(change, &["side"]);
    event.book_hash = text(change, &["hash"]);
    event.timestamp_exchange_ms =
        millis(parent.get("timestamp")).or_else(|| millis(change.get("timestamp")));
    // The hash is the documented "hash of the order that caused this change".
    // It is not an order id, owner, or a lifecycle key. Leave trade_id empty.
}

fn trade_print(raw: &str, value: &Value, received_us: i64) -> CaptureEvent {
    let mut event = CaptureEvent::skeleton("clob_ws", "last_trade_price", raw, received_us);
    event.token_id = text(value, &["asset_id", "assetId"]);
    event.condition_id = text(value, &["market", "conditionId"]);
    event.market_id = event.condition_id.clone();
    event.price = numberish(value.get("price"));
    event.size = numberish(value.get("size"));
    event.side = text(value, &["side"]);
    event.transaction_hash = text(value, &["transaction_hash", "transactionHash"]);
    event.timestamp_exchange_ms = millis(value.get("timestamp"));
    event.liquidity_effect = Some("executed".into());
    event
}

fn best_bid_ask(raw: &str, value: &Value, received_us: i64) -> CaptureEvent {
    let mut event = CaptureEvent::skeleton("clob_ws", "best_bid_ask", raw, received_us);
    event.token_id = text(value, &["asset_id", "assetId"]);
    event.condition_id = text(value, &["market", "conditionId"]);
    event.market_id = event.condition_id.clone();
    // price holds best bid and size holds best ask so the book check can see both
    // without inventing extra schema columns. The raw payload remains authoritative.
    event.price = numberish(value.get("best_bid")).or_else(|| numberish(value.get("bestBid")));
    event.size = numberish(value.get("best_ask")).or_else(|| numberish(value.get("bestAsk")));
    event.timestamp_exchange_ms = millis(value.get("timestamp"));
    event
}

fn tick_size(raw: &str, value: &Value, received_us: i64) -> CaptureEvent {
    let mut event = CaptureEvent::skeleton("clob_ws", "tick_size_change", raw, received_us);
    event.token_id = text(value, &["asset_id", "assetId"]);
    event.condition_id = text(value, &["market", "conditionId"]);
    event.market_id = event.condition_id.clone();
    event.previous_size =
        numberish(value.get("old_tick_size")).or_else(|| numberish(value.get("oldTickSize")));
    event.tick_size =
        numberish(value.get("new_tick_size")).or_else(|| numberish(value.get("newTickSize")));
    event.timestamp_exchange_ms = millis(value.get("timestamp"));
    event
}

fn lifecycle(raw: &str, value: &Value, received_us: i64, kind: &str) -> CaptureEvent {
    let mut event = CaptureEvent::skeleton("clob_ws", kind, raw, received_us);
    event.market_id = text(value, &["id"]);
    event.condition_id = text(value, &["conditionId", "condition_id", "market"]);
    event.outcome = text(value, &["winningOutcome", "winning_outcome"]);
    event.token_id = text(value, &["winningAssetId", "winning_asset_id"]);
    event.tick_size = numberish(value.get("orderPriceMinTickSize"));
    event.timestamp_exchange_ms = millis(value.get("timestamp"));
    event
}

pub fn from_data_api_trade(raw_row: &str, received_us: i64) -> Result<CaptureEvent, String> {
    let value: Value = serde_json::from_str(raw_row).map_err(|err| err.to_string())?;
    let mut event = CaptureEvent::skeleton("data_api_v2", "trade", raw_row, received_us);
    event.condition_id = text(&value, &["condition_id", "conditionId"]);
    event.market_id = event.condition_id.clone();
    event.token_id = text(&value, &["token_id", "tokenId"]);
    event.outcome = text(&value, &["outcome"]);
    event.side = text(&value, &["side"]);
    event.price = numberish(value.get("price"));
    event.size = numberish(value.get("size"));
    event.transaction_hash = text(&value, &["transaction_hash", "transactionHash"]);
    event.wallet_address = text(&value, &["proxy_wallet", "proxyWallet"]);
    event.timestamp_exchange_ms = millis(value.get("timestamp")).map(|seconds_or_ms| {
        if seconds_or_ms < 10_000_000_000 {
            seconds_or_ms.saturating_mul(1000)
        } else {
            seconds_or_ms
        }
    });
    event.liquidity_effect = Some("executed".into());
    // The row has no maker/taker role field. Do not invent one.
    Ok(event)
}

pub fn from_rest_book(raw: &str, received_us: i64) -> Result<CaptureEvent, String> {
    let value: Value = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    let mut event = book_event(raw, &value, received_us);
    event.source = "clob_rest".into();
    event.event_id = stable_id("clob_rest", "book", raw);
    Ok(event)
}

fn indexed_id(source: &str, kind: &str, raw: &str, index: usize) -> String {
    format!("{}:{index}", stable_id(source, kind, raw))
}

fn text(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(found) = value.get(*key) {
            match found {
                Value::String(text) if !text.is_empty() => return Some(text.clone()),
                Value::Number(number) => return Some(number.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn numberish(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn millis(value: Option<&Value>) -> Option<i64> {
    let text = numberish(value)?;
    text.parse::<i64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_price_change_keeps_raw_and_does_not_invent_an_owner() {
        let raw = r#"{
            "event_type":"price_change",
            "market":"0xabc",
            "price_changes":[{
                "asset_id":"token-1",
                "price":"0.50",
                "size":"0",
                "side":"BUY",
                "hash":"56621a121a47ed9333273e21c83b660cff37ae50"
            }],
            "timestamp":"1757908892351"
        }"#;
        let rows = from_ws_message(raw, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].raw_payload, raw);
        assert_eq!(rows[0].size.as_deref(), Some("0"));
        assert_eq!(rows[0].price.as_deref(), Some("0.50"));
        assert!(rows[0].wallet_address.is_none());
        assert!(rows[0].trade_id.is_none());
        assert_eq!(
            rows[0].book_hash.as_deref(),
            Some("56621a121a47ed9333273e21c83b660cff37ae50")
        );
    }

    #[test]
    fn data_api_trade_copies_wallet_and_not_a_role() {
        let raw = r#"{
            "proxy_wallet":"0x1111111111111111111111111111111111111111",
            "side":"BUY",
            "token_id":"999",
            "condition_id":"0xcond",
            "size":1.5,
            "price":0.42,
            "timestamp":1796601395,
            "outcome":"Yes",
            "transaction_hash":"0xtx"
        }"#;
        let event = from_data_api_trade(raw, 50).unwrap();
        assert_eq!(
            event.wallet_address.as_deref(),
            Some("0x1111111111111111111111111111111111111111")
        );
        assert_eq!(event.price.as_deref(), Some("0.42"));
        assert_eq!(event.size.as_deref(), Some("1.5"));
        assert_eq!(event.timestamp_exchange_ms, Some(1_796_601_395_000));
        assert!(event.raw_payload.contains("proxy_wallet"));
        assert!(event.trade_id.is_none());
    }

    #[test]
    fn rest_book_preserves_every_level() {
        let levels = (0..25)
            .map(|i| format!(r#"{{"price":"0.{i:02}","size":"{i}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let raw = format!(
            r#"{{"market":"0xm","asset_id":"tok","bids":[{levels}],"asks":[],"tick_size":"0.001","min_order_size":"5","hash":"h","timestamp":"10"}}"#
        );
        let event = from_rest_book(&raw, 1).unwrap();
        let bids: serde_json::Value =
            serde_json::from_str(event.bids_json.as_deref().unwrap()).unwrap();
        assert_eq!(bids.as_array().unwrap().len(), 25);
        assert_eq!(event.tick_size.as_deref(), Some("0.001"));
        assert_eq!(event.min_order_size.as_deref(), Some("5"));
    }
}
