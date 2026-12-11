//! HDD archive for sources that already exist in POM Market.
//! Copy ingest and the trading Polygon listener are not called from here.
//! A dataset directory is `v1/provider=<name>/dataset=<name>/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[cfg(test)]
use super::parquet::file_sha256;
use crate::data_api_ingest::{decide_pagination_stop, PaginationStopReason, DATA_API_PAGE_SIZE};
use crate::polymarket::rtds::trades_from_frame;

pub const LEADER_DATASET: &str = "leader_trades";
pub const DEFAULT_CONFIRMATIONS: u64 = 12;
pub const DEFAULT_BLOCK_SPAN: u64 = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveRow {
    pub source_ts_ms: Option<i64>,
    pub received_at_us: i64,
    pub provider: String,
    pub dataset: String,
    pub event_kind: String,
    pub wallet: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub trade_id: Option<String>,
    pub tx_hash: Option<String>,
    pub block_number: Option<i64>,
    pub block_hash: Option<String>,
    pub tx_index: Option<i64>,
    pub log_index: Option<i64>,
    pub chain_id: Option<i64>,
    pub cursor: Option<String>,
    pub page_index: Option<i64>,
    pub dedup_key: String,
    pub raw_payload: String,
    pub normalized_json: String,
}

pub fn note_gap(provider: &str, dataset: &str, reason: &str, received_at_us: i64) -> ArchiveRow {
    ArchiveRow {
        source_ts_ms: Some(received_at_us / 1000),
        received_at_us,
        provider: provider.into(),
        dataset: dataset.into(),
        event_kind: "gap".into(),
        wallet: None,
        condition_id: None,
        token_id: None,
        trade_id: None,
        tx_hash: None,
        block_number: None,
        block_hash: None,
        tx_index: None,
        log_index: None,
        chain_id: None,
        cursor: None,
        page_index: None,
        dedup_key: format!("gap|{provider}|{dataset}|{reason}|{received_at_us}"),
        raw_payload: json!({ "event_kind": "gap", "reason": reason }).to_string(),
        normalized_json:
            json!({ "backfill": "unavailable", "recoverable": false, "reason": reason }).to_string(),
    }
}

pub fn archive_rtds_frame(text: &str, received_at_us: i64) -> Result<Vec<ArchiveRow>, String> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("ping") || trimmed.eq_ignore_ascii_case("pong") {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|_| "invalid_payload".to_string())?;
    let topic = value
        .get("topic")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    let kind = value
        .get("type")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    let dataset = match kind {
        "trades" => "trades",
        "orders_matched" => "orders_matched",
        _ => "activity",
    };
    let trades = trades_from_frame(trimmed);
    if trades.is_empty() {
        let key = format!("rtds|{}|{}", dataset, sha256_hex(trimmed.as_bytes()));
        return Ok(vec![raw_row(
            "polymarket_rtds",
            dataset,
            kind_or(kind, topic),
            received_at_us,
            &key,
            trimmed,
            &value,
        )]);
    }
    Ok(trades
        .into_iter()
        .map(|trade| ArchiveRow {
            source_ts_ms: Some(trade.event_ts.timestamp_millis()),
            received_at_us,
            provider: "polymarket_rtds".into(),
            dataset: dataset.into(),
            event_kind: if kind.is_empty() {
                trade.activity_type.clone()
            } else {
                kind.into()
            },
            wallet: Some(trade.source_wallet),
            condition_id: trade.condition_id,
            token_id: Some(trade.token_id),
            trade_id: Some(trade.dedup_key.clone()),
            tx_hash: trade.tx_hash,
            block_number: None,
            block_hash: None,
            tx_index: None,
            log_index: None,
            chain_id: None,
            cursor: None,
            page_index: None,
            dedup_key: format!("rtds|{dataset}|{}", trade.dedup_key),
            raw_payload: trimmed.to_string(),
            normalized_json: trade.raw.to_string(),
        })
        .collect())
}

fn kind_or<'a>(kind: &'a str, topic: &'a str) -> &'a str {
    if kind.is_empty() {
        if topic.is_empty() {
            "activity"
        } else {
            topic
        }
    } else {
        kind
    }
}

fn raw_row(
    provider: &str,
    dataset: &str,
    kind: &str,
    received_at_us: i64,
    key: &str,
    raw: &str,
    value: &Value,
) -> ArchiveRow {
    ArchiveRow {
        source_ts_ms: value.get("timestamp").and_then(json_millis),
        received_at_us,
        provider: provider.into(),
        dataset: dataset.into(),
        event_kind: if kind.is_empty() {
            "activity".into()
        } else {
            kind.into()
        },
        wallet: text_of(value, &["proxyWallet", "proxy_wallet", "user", "wallet"]),
        condition_id: text_of(value, &["conditionId", "condition_id", "market"]),
        token_id: text_of(value, &["asset", "asset_id", "token_id"]),
        trade_id: text_of(value, &["id", "trade_id"]),
        tx_hash: text_of(value, &["transactionHash", "transaction_hash"]),
        block_number: None,
        block_hash: None,
        tx_index: None,
        log_index: None,
        chain_id: None,
        cursor: None,
        page_index: None,
        dedup_key: key.into(),
        raw_payload: raw.into(),
        normalized_json: value.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCursor {
    pub wallet: String,
    pub endpoint: String,
    pub cursor: Option<String>,
    pub page_index: u64,
    pub status: String,
    #[serde(default)]
    pub historical_complete: bool,
}

#[derive(Clone, Debug)]
pub struct ArchivedPage {
    pub rows: Vec<ArchiveRow>,
    pub duplicates: usize,
    pub cursor: ApiCursor,
}

pub fn accept_archived_page(
    cursor: &ApiCursor,
    body: &Value,
    seen: &BTreeSet<String>,
    cycle_page: usize,
    max_pages: usize,
    sealed: bool,
) -> Result<ArchivedPage, String> {
    if !sealed {
        return Err("cursor stays until the page is durable".into());
    }
    if cursor.status == "complete" {
        return Ok(ArchivedPage {
            rows: Vec::new(),
            duplicates: 0,
            cursor: cursor.clone(),
        });
    }
    Ok(plan_archived_page(
        cursor, body, seen, cycle_page, max_pages,
    ))
}

pub fn plan_archived_page(
    cursor: &ApiCursor,
    body: &Value,
    seen: &BTreeSet<String>,
    cycle_page: usize,
    max_pages: usize,
) -> ArchivedPage {
    let items = page_items(body);
    let next = body
        .pointer("/pagination/next_cursor")
        .or_else(|| body.get("next_cursor"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let repeated = next
        .as_ref()
        .is_some_and(|value| cursor.cursor.as_ref() == Some(value));
    let mut rows = Vec::new();
    let mut duplicates = 0;
    for item in &items {
        let key = page_key(&cursor.endpoint, &cursor.wallet, item);
        if seen.contains(&key) || rows.iter().any(|row: &ArchiveRow| row.dedup_key == key) {
            duplicates += 1;
            continue;
        }
        rows.push(page_row(cursor, item, &key));
    }
    let recorded = cursor.cursor.clone().or(next.clone());
    for row in &mut rows {
        row.cursor = recorded.clone();
    }
    let stop = if repeated {
        Some(PaginationStopReason::RepeatedCursor)
    } else {
        decide_pagination_stop(
            items.len(),
            DATA_API_PAGE_SIZE,
            cycle_page,
            max_pages,
            !items.is_empty() && rows.is_empty(),
            next.is_some(),
        )
    };
    let mut updated = cursor.clone();
    updated.page_index = cursor.page_index.saturating_add(1);
    match stop {
        Some(PaginationStopReason::PageBudget) => {
            updated.cursor = next.or(cursor.cursor.clone());
            updated.status = "paused".into();
        }
        Some(_) => {
            updated.cursor = None;
            updated.status = "complete".into();
            updated.historical_complete = true;
        }
        None => {
            updated.cursor = next;
            updated.status = "running".into();
        }
    }
    ArchivedPage {
        rows,
        duplicates,
        cursor: updated,
    }
}

fn page_items(body: &Value) -> Vec<Value> {
    match body {
        Value::Array(items) => items.clone(),
        Value::Object(map) => map
            .get("data")
            .or_else(|| map.get("trades"))
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_else(|| vec![body.clone()]),
        _ => Vec::new(),
    }
}

fn page_key(endpoint: &str, wallet: &str, item: &Value) -> String {
    if let Some(tx) = text_of(item, &["transactionHash", "transaction_hash"]) {
        let asset = text_of(item, &["asset", "asset_id", "token_id"]).unwrap_or_default();
        let side = text_of(item, &["side"]).unwrap_or_default();
        return format!("data-api|{endpoint}|{wallet}|{tx}|{asset}|{side}");
    }
    format!(
        "data-api|{endpoint}|{wallet}|{}",
        sha256_hex(item.to_string().as_bytes())
    )
}

fn page_row(cursor: &ApiCursor, item: &Value, key: &str) -> ArchiveRow {
    ArchiveRow {
        source_ts_ms: item.get("timestamp").and_then(json_millis),
        received_at_us: now_us(),
        provider: "polymarket_data_api".into(),
        dataset: cursor.endpoint.clone(),
        event_kind: text_of(item, &["type", "activity_type"]).unwrap_or_else(|| "trade".into()),
        wallet: text_of(item, &["proxyWallet", "proxy_wallet", "user", "wallet"])
            .or_else(|| Some(cursor.wallet.clone())),
        condition_id: text_of(item, &["conditionId", "condition_id", "market"]),
        token_id: text_of(item, &["asset", "asset_id", "token_id"]),
        trade_id: text_of(item, &["id", "trade_id"]),
        tx_hash: text_of(item, &["transactionHash", "transaction_hash"]),
        block_number: None,
        block_hash: None,
        tx_index: None,
        log_index: None,
        chain_id: None,
        cursor: cursor.cursor.clone(),
        page_index: Some(cursor.page_index as i64),
        dedup_key: key.into(),
        raw_payload: item.to_string(),
        normalized_json: item.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainCursor {
    pub chain_id: u64,
    pub safe_block: u64,
    pub hashes: BTreeMap<u64, String>,
    pub reorgs: u64,
}

pub fn next_confirmed_range(
    cursor: &ChainCursor,
    head: u64,
    depth: u64,
    span: u64,
) -> Option<(u64, u64)> {
    let safe_head = head.saturating_sub(depth);
    if safe_head <= cursor.safe_block || span == 0 {
        return None;
    }
    let from = cursor.safe_block.saturating_add(1);
    Some((
        from,
        safe_head.min(from.saturating_add(span.saturating_sub(1))),
    ))
}

pub fn rewind_for_reorg(
    cursor: &ChainCursor,
    block: u64,
    observed_hash: &str,
) -> Option<ChainCursor> {
    let known = cursor.hashes.get(&block)?;
    if known == observed_hash {
        return None;
    }
    let mut hashes = cursor.hashes.clone();
    hashes.retain(|number, _| *number < block);
    Some(ChainCursor {
        chain_id: cursor.chain_id,
        safe_block: block.saturating_sub(1),
        hashes,
        reorgs: cursor.reorgs.saturating_add(1),
    })
}

pub fn commit_confirmed_range(
    cursor: &ChainCursor,
    from: u64,
    to: u64,
    hashes: &BTreeMap<u64, String>,
    sealed: bool,
) -> Result<ChainCursor, String> {
    if !sealed {
        return Err("checkpoint stays until the range is durable".into());
    }
    if to < from {
        return Err("empty block range".into());
    }
    for block in from..=to {
        if !hashes.contains_key(&block) {
            return Err(format!("block {block} has no hash"));
        }
    }
    let mut next = cursor.clone();
    for block in from..=to {
        if let Some(previous) = next.hashes.get(&block) {
            if previous != &hashes[&block] {
                return Err(format!("block {block} changed before commit"));
            }
        }
        next.hashes.insert(block, hashes[&block].clone());
    }
    while next.hashes.len() > 256 {
        let oldest = *next.hashes.keys().next().unwrap();
        next.hashes.remove(&oldest);
    }
    next.safe_block = to;
    Ok(next)
}


#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SealedSegment {
    pub path: PathBuf,
    pub sha256: String,
    pub rows: u64,
    pub keys: Vec<String>,
}

fn text_of(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|item| item.as_str())
            .map(str::to_string)
            .filter(|item| !item.is_empty())
    })
}

fn json_millis(value: &Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .map(|item| item.to_string())
        .or_else(|| value.as_str().map(str::to_string))?;
    let number: i64 = raw.parse().ok()?;
    if raw.len() >= 13 {
        Some(number)
    } else if raw.len() >= 10 {
        Some(number.saturating_mul(1000))
    } else {
        None
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_micros() as i64)
        .unwrap_or(0)
}

#[allow(dead_code)]
pub fn archive_can_import_leader() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor() -> ApiCursor {
        ApiCursor {
            wallet: "0xabc".into(),
            endpoint: "activity".into(),
            cursor: None,
            page_index: 0,
            status: "running".into(),
            historical_complete: false,
        }
    }

    fn item(tx: &str) -> Value {
        json!({
            "proxyWallet": "0xAa",
            "asset": "55",
            "conditionId": "c",
            "side": "BUY",
            "price": "0.4",
            "size": "2",
            "timestamp": 1_700_000_000,
            "transactionHash": tx,
            "type": "TRADE"
        })
    }

    #[test]
    fn rtds_keeps_the_trade_the_raw_frame_and_a_gap_has_no_replay() {
        let frame = r#"{"topic":"activity","type":"trades","payload":{"proxyWallet":"0xAa","asset":"55","conditionId":"c","side":"BUY","price":"0.4","size":"2","timestamp":1700000000,"transactionHash":"0xabc"}}"#;
        let rows = archive_rtds_frame(frame, 50).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].dataset, "trades");
        assert_eq!(rows[0].wallet.as_deref(), Some("0xaa"));
        assert_eq!(rows[0].token_id.as_deref(), Some("55"));
        assert_eq!(rows[0].tx_hash.as_deref(), Some("0xabc"));
        assert!(rows[0].raw_payload.contains("0xabc"));
        let again = archive_rtds_frame(frame, 60).unwrap();
        assert_eq!(rows[0].dedup_key, again[0].dedup_key);
        let matched = archive_rtds_frame(r#"{"topic":"activity","type":"orders_matched","payload":{"proxyWallet":"0xAa","asset":"55","conditionId":"c","side":"BUY","price":"0.4","size":"2","timestamp":1700000001,"transactionHash":"0xdef"}}"#, 70).unwrap();
        assert_eq!(matched[0].dataset, "orders_matched");
        assert!(archive_rtds_frame("{", 1).is_err());
        assert!(archive_rtds_frame("pong", 1).unwrap().is_empty());
        let gap = note_gap("polymarket_rtds", "trades", "disconnect", 80);
        assert!(gap.normalized_json.contains("unavailable"));
        assert_eq!(gap.event_kind, "gap");
    }

    #[test]
    fn data_api_cursor_waits_for_a_durable_page_and_a_replay_does_not_duplicate() {
        let full: Vec<_> = (0..100)
            .map(|index| item(&format!("0x{index:x}")))
            .collect();
        let body = json!({ "data": full, "pagination": { "next_cursor": "cursor-2" } });
        let err =
            accept_archived_page(&cursor(), &body, &BTreeSet::new(), 0, 50, false).unwrap_err();
        assert!(err.contains("durable"));
        let first = accept_archived_page(&cursor(), &body, &BTreeSet::new(), 0, 50, true).unwrap();
        assert_eq!(first.rows.len(), 100);
        assert_eq!(first.cursor.cursor.as_deref(), Some("cursor-2"));
        assert_eq!(first.cursor.status, "running");
        assert!(!first.cursor.historical_complete);
        let paused =
            accept_archived_page(&cursor(), &body, &BTreeSet::new(), 49, 50, true).unwrap();
        assert_eq!(paused.cursor.status, "paused");
        assert_eq!(paused.cursor.cursor.as_deref(), Some("cursor-2"));
        let short = json!({ "data": [item("0xabc"), item("0xabc")], "pagination": { "next_cursor": "cursor-2" } });
        let done = accept_archived_page(&cursor(), &short, &BTreeSet::new(), 0, 50, true).unwrap();
        assert_eq!(done.rows.len(), 1);
        assert_eq!(done.duplicates, 1);
        assert_eq!(done.rows[0].page_index, Some(0));
        assert_eq!(done.rows[0].cursor.as_deref(), Some("cursor-2"));
        assert!(done.rows[0].raw_payload.contains("0xabc"));
        assert_eq!(done.cursor.status, "complete");
        assert!(done.cursor.historical_complete);
        assert!(done.cursor.cursor.is_none());
        let mut seen = BTreeSet::new();
        seen.insert(done.rows[0].dedup_key.clone());
        let replay = accept_archived_page(&cursor(), &short, &seen, 0, 50, true).unwrap();
        assert!(replay.rows.is_empty());
        assert_eq!(replay.duplicates, 2);
        assert_eq!(replay.cursor.status, "complete");
    }

}
