//! HDD archive for sources that already exist in POM Market.
//! Copy ingest and the trading Polygon listener are not called from here.
//! A dataset directory is `v1/provider=<name>/dataset=<name>/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::logic::backoff_with_jitter;
#[cfg(test)]
use super::parquet::file_sha256;
use super::parquet::sync_parent;
use super::recovery::{seal_verified, SegmentManifest};
use crate::data_api_ingest::{decide_pagination_stop, PaginationStopReason, DATA_API_PAGE_SIZE};
use crate::polymarket::rtds::{subscribe_message, trades_from_frame};
use crate::polymarket::{decode_order_filled, order_filled_topic};

pub const ARCHIVE_SCHEMA: &str = "capture-archive-1";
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

pub fn log_key(chain_id: u64, tx_hash: &str, log_index: u64) -> String {
    format!("{chain_id}|{tx_hash}|{log_index}")
}

pub fn rows_from_logs(
    chain_id: u64,
    logs: &[Value],
    seen: &BTreeSet<String>,
    block_ts: &BTreeMap<u64, i64>,
) -> (Vec<ArchiveRow>, usize, Vec<String>) {
    let mut rows = Vec::new();
    let mut duplicates = 0;
    let mut reorgs = Vec::new();
    for log in logs {
        if log.get("removed").and_then(|value| value.as_bool()) == Some(true) {
            reorgs.push(log.to_string());
            rows.push(note_gap("polygon", "order_filled", "log_removed", now_us()));
            continue;
        }
        let tx = text_of(log, &["transactionHash"]).unwrap_or_default();
        let index = hex_u64(log.get("logIndex")).unwrap_or(0);
        let key = log_key(chain_id, &tx, index);
        if tx.is_empty() || seen.contains(&key) || rows.iter().any(|row| row.dedup_key == key) {
            duplicates += 1;
            continue;
        }
        let topics = log
            .get("topics")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let data = log
            .get("data")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let decoded = decode_order_filled(&topics, data, &tx);
        rows.push(ArchiveRow {
            source_ts_ms: hex_u64(log.get("blockNumber")).and_then(|block| block_ts.get(&block).copied()),
            received_at_us: now_us(),
            provider: "polygon".into(),
            dataset: "order_filled".into(),
            event_kind: "OrderFilled".into(),
            wallet: decoded.as_ref().map(|fill| fill.maker.clone()),
            condition_id: None,
            token_id: decoded.as_ref().map(|fill| fill.token_id.clone()),
            trade_id: None,
            tx_hash: Some(tx),
            block_number: hex_u64(log.get("blockNumber")).map(|value| value as i64),
            block_hash: text_of(log, &["blockHash"]),
            tx_index: hex_u64(log.get("transactionIndex")).map(|value| value as i64),
            log_index: Some(index as i64),
            chain_id: Some(chain_id as i64),
            cursor: None,
            page_index: None,
            dedup_key: key,
            raw_payload: log.to_string(),
            normalized_json: decoded
                .map(|fill| json!({ "side": fill.side, "price": fill.price.to_string(), "size": fill.size_shares.to_string(), "maker": fill.maker }).to_string())
                .unwrap_or_else(|| "{}".into()),
        });
    }
    (rows, duplicates, reorgs)
}

pub struct ArchiveSegment {
    tmp: PathBuf,
    final_path: PathBuf,
    rows: Vec<ArchiveRow>,
    gaps: u64,
    closed: bool,
}

impl ArchiveSegment {
    pub fn create(
        cache: &Path,
        provider: &str,
        dataset: &str,
        segment_id: &str,
    ) -> Result<Self, String> {
        let date = chrono::Utc::now().format("%Y-%m-%d");
        let dir = cache
            .join("v1")
            .join(format!("provider={provider}"))
            .join(format!("dataset={dataset}"))
            .join(format!("date={date}"));
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let final_path = dir.join(format!("part-{segment_id}.parquet"));
        let tmp = dir.join(format!("part-{segment_id}.parquet.tmp"));
        Ok(Self {
            tmp,
            final_path,
            rows: Vec::new(),
            gaps: 0,
            closed: false,
        })
    }

    pub fn push(&mut self, row: ArchiveRow) {
        if row.event_kind == "gap" {
            self.gaps += 1;
        }
        self.rows.push(row);
    }

    pub fn close(mut self) -> Result<SealedSegment, String> {
        if self.rows.is_empty() {
            self.closed = true;
            return Err("empty segment is not published".into());
        }
        let bytes = write_rows(&self.tmp, &self.rows)?;
        let sha = sha256_hex(&bytes);
        fs::rename(&self.tmp, &self.final_path).map_err(|err| err.to_string())?;
        self.closed = true;
        sync_parent(&self.final_path)?;
        let status = if self.gaps == 0 {
            "complete"
        } else {
            "partial"
        };
        let keys: Vec<String> = self
            .rows
            .iter()
            .filter(|row| row.event_kind != "gap")
            .map(|row| row.dedup_key.clone())
            .collect();
        let segment_id = self
            .final_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("part")
            .trim_start_matches("part-")
            .to_string();
        if let Err(err) = seal_verified(
            &self.final_path,
            &SegmentManifest {
                segment_id,
                sha256: sha.clone(),
                bytes: bytes.len() as u64,
                status: status.into(),
                rows: self.rows.len() as u64,
                gaps: self.gaps,
                confirmed: true,
                backfill: "unavailable".into(),
                data_start_ms: self.rows.iter().find_map(|row| row.source_ts_ms),
                data_end_ms: self.rows.iter().rev().find_map(|row| row.source_ts_ms),
                fact_keys: keys.clone(),
                books: self
                    .rows
                    .iter()
                    .filter(|row| row.event_kind == "book")
                    .count() as u64,
                deltas: self
                    .rows
                    .iter()
                    .filter(|row| row.event_kind == "price_change")
                    .count() as u64,
                trades: self
                    .rows
                    .iter()
                    .filter(|row| row.event_kind == "last_trade_price" || row.event_kind == "trade")
                    .count() as u64,
            },
        ) {
            if !super::recovery::manifest_path(&self.final_path).is_file() {
                let _ = fs::remove_file(&self.final_path);
            }
            return Err(err);
        }
        let sealed = SealedSegment {
            path: self.final_path.clone(),
            sha256: sha,
            rows: self.rows.len() as u64,
            keys,
        };
        self.rows.clear();
        Ok(sealed)
    }
}

impl Drop for ArchiveSegment {
    fn drop(&mut self) {
        if self.closed || self.rows.is_empty() {
            return;
        }
        let _ = write_rows(&self.tmp, &self.rows);
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SealedSegment {
    pub path: PathBuf,
    pub sha256: String,
    pub rows: u64,
    pub keys: Vec<String>,
}

pub fn store_cursor(dir: &Path, name: &str, value: &impl Serialize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("capture directory is unavailable".into());
    }
    let path = dir.join(name);
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| err.to_string())?;
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        file.write_all(&bytes).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    sync_parent(&path)
}

pub fn load_cursor<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    serde_json::from_slice(&bytes).map_err(|err| err.to_string())
}

pub fn topic_hex() -> String {
    format!("0x{}", hex::encode(order_filled_topic()))
}

pub fn rtds_subscribe() -> String {
    subscribe_message()
}

pub fn retry_delay(attempt: u64) -> Duration {
    backoff_with_jitter(attempt)
}

fn write_rows(path: &Path, rows: &[ArchiveRow]) -> Result<Vec<u8>, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let schema = schema();
    let opt = |values: Vec<Option<String>>| Arc::new(StringArray::from(values)) as Arc<dyn Array>;
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(
                rows.iter()
                    .enumerate()
                    .map(|(index, _)| index as i64)
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.source_ts_ms).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter()
                    .map(|row| row.received_at_us)
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.provider.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.dataset.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.event_kind.clone())
                    .collect::<Vec<_>>(),
            )),
            opt(rows.iter().map(|row| row.wallet.clone()).collect()),
            opt(rows.iter().map(|row| row.condition_id.clone()).collect()),
            opt(rows.iter().map(|row| row.token_id.clone()).collect()),
            opt(rows.iter().map(|row| row.trade_id.clone()).collect()),
            opt(rows.iter().map(|row| row.tx_hash.clone()).collect()),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.block_number).collect::<Vec<_>>(),
            )),
            opt(rows.iter().map(|row| row.block_hash.clone()).collect()),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.tx_index).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.log_index).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.chain_id).collect::<Vec<_>>(),
            )),
            opt(rows.iter().map(|row| row.cursor.clone()).collect()),
            Arc::new(Int64Array::from(
                rows.iter().map(|row| row.page_index).collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.dedup_key.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.raw_payload.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.normalized_json.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(vec![
                ARCHIVE_SCHEMA.to_string();
                rows.len()
            ])),
        ],
    )
    .map_err(|err| err.to_string())?;
    let file = File::create(path).map_err(|err| err.to_string())?;
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer =
        ArrowWriter::try_new(file, schema, Some(props)).map_err(|err| err.to_string())?;
    writer.write(&batch).map_err(|err| err.to_string())?;
    writer.close().map_err(|err| err.to_string())?;
    let file = File::open(path).map_err(|err| err.to_string())?;
    file.sync_all().map_err(|err| err.to_string())?;
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    let _ =
        ParquetRecordBatchReaderBuilder::try_new(File::open(path).map_err(|err| err.to_string())?)
            .map_err(|err| err.to_string())?;
    Ok(bytes)
}

fn schema() -> Arc<Schema> {
    let field = |name: &str, ty: DataType, nullable: bool| Field::new(name, ty, nullable);
    Arc::new(Schema::new(vec![
        field("receive_ordinal", DataType::Int64, false),
        field("source_ts_ms", DataType::Int64, true),
        field("received_at_us", DataType::Int64, false),
        field("provider", DataType::Utf8, false),
        field("dataset", DataType::Utf8, false),
        field("event_kind", DataType::Utf8, false),
        field("wallet", DataType::Utf8, true),
        field("condition_id", DataType::Utf8, true),
        field("token_id", DataType::Utf8, true),
        field("trade_id", DataType::Utf8, true),
        field("tx_hash", DataType::Utf8, true),
        field("block_number", DataType::Int64, true),
        field("block_hash", DataType::Utf8, true),
        field("tx_index", DataType::Int64, true),
        field("log_index", DataType::Int64, true),
        field("chain_id", DataType::Int64, true),
        field("cursor", DataType::Utf8, true),
        field("page_index", DataType::Int64, true),
        field("dedup_key", DataType::Utf8, false),
        field("raw_payload", DataType::Utf8, false),
        field("normalized_json", DataType::Utf8, false),
        field("schema_version", DataType::Utf8, false),
    ]))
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

fn hex_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?.as_str().or_else(|| value?.as_u64().map(|_| ""))?;
    if raw.is_empty() {
        return value?.as_u64();
    }
    let hex = raw.trim_start_matches("0x");
    u64::from_str_radix(hex, 16).ok()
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

pub fn archive_wallets() -> Vec<String> {
    std::env::var("CAPTURE_ARCHIVE_WALLETS")
        .unwrap_or_default()
        .split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|wallet| wallet.len() >= 4)
        .map(str::to_ascii_lowercase)
        .collect()
}

pub fn dataset_root(cache: &Path, provider: &str, dataset: &str) -> PathBuf {
    cache
        .join("v1")
        .join(format!("provider={provider}"))
        .join(format!("dataset={dataset}"))
}

pub struct PolygonJob {
    pub cache: PathBuf,
    pub rpc: String,
    pub chain_id: u64,
    pub addresses: Vec<String>,
    pub depth: u64,
    pub span: u64,
    pub halt: tokio::sync::watch::Receiver<bool>,
}

pub async fn run_rtds_archive(
    cache: PathBuf,
    url: String,
    mut halt: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let mut seen = load_provider_keys(&cache, "polymarket_rtds");
    let mut attempt = 0u64;
    loop {
        if *halt.borrow() {
            return Ok(());
        }
        match connect_async(&url).await {
            Ok((mut socket, _)) => {
                if socket
                    .send(Message::Text(rtds_subscribe().into()))
                    .await
                    .is_err()
                {
                    seal_groups(
                        &cache,
                        &[note_gap(
                            "polymarket_rtds",
                            "activity",
                            "subscribe_failed",
                            now_us(),
                        )],
                        &mut seen,
                    )?;
                    attempt = attempt.saturating_add(1);
                } else {
                    let _ = pump_rtds(&cache, &mut socket, &mut seen, &mut halt).await?;
                    if *halt.borrow() {
                        let _ = super::recovery::append_lifecycle(
                            &provider_root(&cache, "polymarket_rtds"),
                            "stopped",
                            "halt",
                        );
                        return Ok(());
                    }
                    seal_groups(
                        &cache,
                        &[note_gap(
                            "polymarket_rtds",
                            "activity",
                            "disconnect",
                            now_us(),
                        )],
                        &mut seen,
                    )?;
                    attempt = 0;
                }
            }
            Err(err) => {
                seal_groups(
                    &cache,
                    &[note_gap(
                        "polymarket_rtds",
                        "activity",
                        "connect_failed",
                        now_us(),
                    )],
                    &mut seen,
                )?;
                tracing::warn!(error = %crate::security::redact(&err.to_string()), "rtds archive connect failed");
                attempt = attempt.saturating_add(1);
            }
        }
        tokio::select! {
            _ = halt.changed() => {
                if *halt.borrow() {
                    return Ok(());
                }
            }
            _ = tokio::time::sleep(retry_delay(attempt)) => {}
        }
    }
}

async fn pump_rtds<S>(
    cache: &Path,
    socket: &mut S,
    seen: &mut BTreeSet<String>,
    halt: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String>
where
    S: Sink<tokio_tungstenite::tungstenite::Message, Error = tokio_tungstenite::tungstenite::Error>
        + Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;

    let mut buffer = Vec::new();
    let mut last = tokio::time::Instant::now();
    let mut opened = last;
    loop {
        if *halt.borrow() {
            seal_groups(cache, &buffer, seen)?;
            return Ok(());
        }
        if last.elapsed() > Duration::from_secs(30) {
            seal_groups(cache, &buffer, seen)?;
            return Ok(());
        }
        if !buffer.is_empty()
            && (buffer.len() >= 2_000 || opened.elapsed() >= Duration::from_secs(60))
        {
            seal_groups(cache, &buffer, seen)?;
            buffer.clear();
            opened = tokio::time::Instant::now();
        }
        match tokio::time::timeout(Duration::from_secs(5), socket.next()).await {
            Err(_) => {
                if socket.send(Message::Text("ping".into())).await.is_err() {
                    seal_groups(cache, &buffer, seen)?;
                    return Ok(());
                }
            }
            Ok(None) | Ok(Some(Ok(Message::Close(_)))) => {
                seal_groups(cache, &buffer, seen)?;
                return Ok(());
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                last = tokio::time::Instant::now();
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                last = tokio::time::Instant::now();
                match archive_rtds_frame(&text, now_us()) {
                    Ok(rows) => {
                        for row in rows {
                            if row.event_kind != "gap" && seen.contains(&row.dedup_key) {
                                continue;
                            }
                            buffer.push(row);
                        }
                    }
                    Err(_) => buffer.push(note_gap(
                        "polymarket_rtds",
                        "activity",
                        "invalid_payload",
                        now_us(),
                    )),
                }
            }
            Ok(Some(Err(err))) => {
                tracing::warn!(error = %crate::security::redact(&err.to_string()), "rtds archive read failed");
                seal_groups(cache, &buffer, seen)?;
                return Ok(());
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

pub async fn run_data_api_archive(
    cache: PathBuf,
    base: String,
    wallets: Vec<String>,
    mut halt: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    if wallets.is_empty() {
        return Ok(());
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| crate::security::redact(&err.to_string()))?;
    let max_pages = std::env::var("CAPTURE_ARCHIVE_MAX_PAGES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(50);
    let delay = Duration::from_millis(
        std::env::var("CAPTURE_ARCHIVE_PAGE_DELAY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(200),
    );
    loop {
        if *halt.borrow() {
            return Ok(());
        }
        for wallet in &wallets {
            for endpoint in ["activity", "trades"] {
                pull_data_endpoint(
                    &http, &cache, &base, wallet, endpoint, max_pages, delay, &mut halt,
                )
                .await?;
                if *halt.borrow() {
                    return Ok(());
                }
            }
        }
        tokio::select! {
            _ = halt.changed() => {
                if *halt.borrow() {
                    return Ok(());
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(8)) => {}
        }
    }
}

async fn pull_data_endpoint(
    http: &reqwest::Client,
    cache: &Path,
    base: &str,
    wallet: &str,
    endpoint: &str,
    max_pages: usize,
    delay: Duration,
    halt: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let root = dataset_root(cache, "polymarket_data_api", endpoint);
    fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let name = cursor_name(wallet, endpoint);
    let path = root.join(&name);
    let mut cursor = if path.is_file() {
        load_cursor::<ApiCursor>(&path)?
    } else {
        ApiCursor {
            wallet: wallet.into(),
            endpoint: endpoint.into(),
            cursor: None,
            page_index: 0,
            status: "running".into(),
            historical_complete: false,
        }
    };
    if cursor.status == "paused" {
        cursor.status = "running".into();
    }
    if cursor.status == "complete" {
        cursor.cursor = None;
        cursor.page_index = 0;
        cursor.status = "running".into();
    }
    let mut seen = load_fact_keys(cache, "polymarket_data_api", endpoint);
    for cycle_page in 0..max_pages {
        if *halt.borrow() || cursor.status != "running" {
            break;
        }
        let body =
            match fetch_data_page(http, base, endpoint, wallet, cursor.cursor.as_deref()).await {
                Ok(body) => body,
                Err(err) => {
                    let _ = super::recovery::append_lifecycle(&root, "retry", &err);
                    break;
                }
            };
        let planned = plan_archived_page(&cursor, &body, &seen, cycle_page, max_pages);
        if !planned.rows.is_empty() {
            seal_groups(cache, &planned.rows, &mut seen)?;
        }
        store_cursor(&root, &name, &planned.cursor)?;
        cursor = planned.cursor;
        if cursor.status != "running" {
            break;
        }
        tokio::time::sleep(delay).await;
    }
    Ok(())
}

async fn fetch_data_page(
    http: &reqwest::Client,
    base: &str,
    endpoint: &str,
    wallet: &str,
    cursor: Option<&str>,
) -> Result<Value, String> {
    let url = format!("{}/v2/{endpoint}", base.trim_end_matches('/'));
    let mut attempt = 0u64;
    loop {
        let mut request = http.get(&url).query(&[("user", wallet), ("limit", "100")]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        match request.send().await {
            Err(_) if attempt < 4 => {
                tokio::time::sleep(retry_delay(attempt)).await;
                attempt += 1;
            }
            Err(_) => return Err(format!("data api {endpoint} unreachable")),
            Ok(response) => {
                let status = response.status();
                if status.as_u16() == 404 || status.as_u16() == 410 {
                    return Ok(json!({"data": []}));
                }
                if status.as_u16() == 429 || status.is_server_error() {
                    if attempt >= 4 {
                        return Err(format!("data api {endpoint} HTTP {status}"));
                    }
                    tokio::time::sleep(retry_delay(attempt)).await;
                    attempt += 1;
                    continue;
                }
                if !status.is_success() {
                    return Err(format!("data api {endpoint} HTTP {status}"));
                }
                return response
                    .json()
                    .await
                    .map_err(|_| format!("data api {endpoint} response is not json"));
            }
        }
    }
}

pub async fn run_polygon_archive(mut job: PolygonJob) -> Result<(), String> {
    let root = dataset_root(&job.cache, "polygon", "order_filled");
    fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "polygon http client failed".to_string())?;
    let topic = topic_hex();
    let mut seen = load_fact_keys(&job.cache, "polygon", "order_filled");
    let checkpoint = root.join("chain-checkpoint.json");
    let mut cursor = if checkpoint.is_file() {
        Some(load_cursor::<ChainCursor>(&checkpoint)?)
    } else {
        None
    };
    let mut attempt = 0u64;
    loop {
        if *job.halt.borrow() {
            return Ok(());
        }
        let current = if let Some(current) = cursor.clone() {
            current
        } else {
            let head = match rpc_u64(&http, &job.rpc, "eth_blockNumber", json!([])).await {
                Ok(head) => head,
                Err(err) => {
                    tracing::warn!(error = %err, "polygon archive head check paused");
                    if wait_or_stop(&mut job.halt, retry_delay(attempt)).await {
                        return Ok(());
                    }
                    attempt = attempt.saturating_add(1);
                    continue;
                }
            };
            let start = std::env::var("CAPTURE_POLYGON_START_BLOCK")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(head.saturating_sub(job.depth));
            let created = ChainCursor {
                chain_id: job.chain_id,
                safe_block: start.saturating_sub(1),
                hashes: BTreeMap::new(),
                reorgs: 0,
            };
            store_cursor(&root, "chain-checkpoint.json", &created)?;
            cursor = Some(created.clone());
            attempt = 0;
            created
        };
        match find_archive_reorg(&http, &job.rpc, &current, job.depth).await {
            Ok(Some((rewound, block, previous, observed))) => {
                let mut row = note_gap("polygon", "order_filled", "reorg", now_us());
                row.block_number = Some(block as i64);
                row.block_hash = Some(observed.clone());
                row.chain_id = Some(job.chain_id as i64);
                row.normalized_json = json!({
                    "backfill": "reorg",
                    "recoverable": true,
                    "reason": "reorg",
                    "block": block,
                    "previous_hash": previous,
                    "observed_hash": observed
                })
                .to_string();
                seal_groups(&job.cache, &[row], &mut seen)?;
                store_cursor(&root, "chain-checkpoint.json", &rewound)?;
                cursor = Some(rewound);
                continue;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "polygon archive reorg check paused");
                if wait_or_stop(&mut job.halt, retry_delay(attempt)).await {
                    return Ok(());
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        }
        let head = match rpc_u64(&http, &job.rpc, "eth_blockNumber", json!([])).await {
            Ok(head) => head,
            Err(err) => {
                tracing::warn!(error = %err, "polygon archive head check paused");
                if wait_or_stop(&mut job.halt, retry_delay(attempt)).await {
                    return Ok(());
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };
        let Some((from, to)) = next_confirmed_range(&current, head, job.depth, job.span) else {
            if wait_or_stop(&mut job.halt, Duration::from_secs(12)).await {
                return Ok(());
            }
            continue;
        };
        let mut hashes = BTreeMap::new();
        let mut times = BTreeMap::new();
        let mut range_failed = false;
        for block in from..=to {
            match rpc_block(&http, &job.rpc, block).await {
                Ok((hash, timestamp)) => {
                    hashes.insert(block, hash);
                    times.insert(block, timestamp);
                }
                Err(err) => {
                    tracing::warn!(error = %err, block, "polygon archive block read paused");
                    range_failed = true;
                    break;
                }
            }
        }
        if range_failed {
            if wait_or_stop(&mut job.halt, retry_delay(attempt)).await {
                return Ok(());
            }
            attempt = attempt.saturating_add(1);
            continue;
        }
        let mut logs = Vec::new();
        for address in &job.addresses {
            match rpc_logs(&http, &job.rpc, address, &topic, from, to).await {
                Ok(page) => logs.extend(page),
                Err(err) => {
                    tracing::warn!(error = %err, "polygon archive log read paused");
                    range_failed = true;
                    break;
                }
            }
        }
        if range_failed {
            if wait_or_stop(&mut job.halt, retry_delay(attempt)).await {
                return Ok(());
            }
            attempt = attempt.saturating_add(1);
            continue;
        }
        let (rows, _, _) = rows_from_logs(job.chain_id, &logs, &seen, &times);
        if !rows.is_empty() {
            seal_groups(&job.cache, &rows, &mut seen)?;
        }
        let committed = commit_confirmed_range(&current, from, to, &hashes, true)?;
        store_cursor(&root, "chain-checkpoint.json", &committed)?;
        cursor = Some(committed);
        attempt = 0;
    }
}

async fn wait_or_stop(halt: &mut tokio::sync::watch::Receiver<bool>, delay: Duration) -> bool {
    tokio::select! {
        result = halt.changed() => {
            let _ = result;
        }
        _ = tokio::time::sleep(delay) => {}
    }
    *halt.borrow()
}

async fn find_archive_reorg(
    http: &reqwest::Client,
    rpc: &str,
    cursor: &ChainCursor,
    depth: u64,
) -> Result<Option<(ChainCursor, u64, String, String)>, String> {
    let floor = cursor.safe_block.saturating_sub(depth);
    let mut changed = Vec::new();
    for block in cursor
        .hashes
        .keys()
        .copied()
        .filter(|block| *block >= floor && *block <= cursor.safe_block)
    {
        let (observed, _) = rpc_block(http, rpc, block).await?;
        if let Some(previous) = cursor.hashes.get(&block) {
            if previous != &observed {
                changed.push((block, previous.clone(), observed));
            }
        }
    }
    changed.sort_by_key(|(block, _, _)| *block);
    let Some((block, previous, observed)) = changed.into_iter().next() else {
        return Ok(None);
    };
    Ok(rewind_for_reorg(cursor, block, &observed).map(|next| (next, block, previous, observed)))
}

async fn rpc_u64(
    http: &reqwest::Client,
    rpc: &str,
    method: &str,
    params: Value,
) -> Result<u64, String> {
    let result = rpc_result(http, rpc, method, params).await?;
    let hex = result.as_str().unwrap_or("0x0");
    u64::from_str_radix(hex.trim_start_matches("0x"), 16)
        .map_err(|_| format!("{method} result is not a block number"))
}

async fn rpc_block(http: &reqwest::Client, rpc: &str, block: u64) -> Result<(String, i64), String> {
    let result = rpc_result(
        http,
        rpc,
        "eth_getBlockByNumber",
        json!([format!("0x{block:x}"), false]),
    )
    .await?;
    if result.is_null() {
        return Err(format!("block {block} is not available"));
    }
    let hash = result
        .get("hash")
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("block {block} has no hash"))?
        .to_string();
    let raw = result
        .get("timestamp")
        .and_then(|value| value.as_str())
        .unwrap_or("0x0");
    let seconds = i64::from_str_radix(raw.trim_start_matches("0x"), 16).unwrap_or(0);
    Ok((hash, seconds.saturating_mul(1000)))
}

async fn rpc_logs(
    http: &reqwest::Client,
    rpc: &str,
    address: &str,
    topic: &str,
    from: u64,
    to: u64,
) -> Result<Vec<Value>, String> {
    let result = rpc_result(
        http,
        rpc,
        "eth_getLogs",
        json!([{
            "address": address,
            "fromBlock": format!("0x{from:x}"),
            "toBlock": format!("0x{to:x}"),
            "topics": [topic]
        }]),
    )
    .await?;
    Ok(result.as_array().cloned().unwrap_or_default())
}

async fn rpc_result(
    http: &reqwest::Client,
    rpc: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    let mut attempt = 0u64;
    loop {
        let response = http.post(rpc).json(&body).send().await;
        match response {
            Err(_) if attempt < 4 => {
                tokio::time::sleep(retry_delay(attempt)).await;
                attempt += 1;
            }
            Err(_) => return Err(format!("polygon rpc {method} unreachable")),
            Ok(response) => {
                let status = response.status();
                if status.as_u16() == 429 || status.is_server_error() {
                    if attempt >= 4 {
                        return Err(format!("polygon rpc {method} HTTP {status}"));
                    }
                    tokio::time::sleep(retry_delay(attempt)).await;
                    attempt += 1;
                    continue;
                }
                let payload: Value = response
                    .json()
                    .await
                    .map_err(|_| format!("polygon rpc {method} response is not json"))?;
                if let Some(error) = payload.get("error") {
                    let text = error.to_string().to_ascii_lowercase();
                    if attempt < 4
                        && (text.contains("rate")
                            || text.contains("429")
                            || text.contains("too many"))
                    {
                        tokio::time::sleep(retry_delay(attempt)).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(format!("polygon rpc {method} rejected the request"));
                }
                return Ok(payload.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }
}

fn seal_groups(
    cache: &Path,
    rows: &[ArchiveRow],
    seen: &mut BTreeSet<String>,
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut groups: BTreeMap<(String, String), Vec<ArchiveRow>> = BTreeMap::new();
    for row in rows {
        if row.event_kind != "gap"
            && (seen.contains(&row.dedup_key)
                || groups
                    .values()
                    .flatten()
                    .any(|existing| existing.dedup_key == row.dedup_key))
        {
            continue;
        }
        groups
            .entry((row.provider.clone(), row.dataset.clone()))
            .or_default()
            .push(row.clone());
    }
    for ((provider, dataset), group) in groups {
        let mut segment = ArchiveSegment::create(
            cache,
            &provider,
            &dataset,
            &uuid::Uuid::new_v4().to_string(),
        )?;
        for row in &group {
            segment.push(row.clone());
        }
        let sealed = segment.close()?;
        seen.extend(sealed.keys);
    }
    Ok(())
}

fn load_provider_keys(cache: &Path, provider: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let root = cache.join("v1").join(format!("provider={provider}"));
    let mut files = Vec::new();
    walk_files(&root, &mut files);
    for path in files {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".manifest.json"))
        {
            if let Ok(manifest) = load_cursor::<SegmentManifest>(&path) {
                keys.extend(manifest.fact_keys);
            }
        }
    }
    keys
}

fn load_fact_keys(cache: &Path, provider: &str, dataset: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut files = Vec::new();
    walk_files(&dataset_root(cache, provider, dataset), &mut files);
    for path in files {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".manifest.json"))
        {
            if let Ok(manifest) = load_cursor::<SegmentManifest>(&path) {
                keys.extend(manifest.fact_keys);
            }
        }
    }
    keys
}

fn provider_root(cache: &Path, provider: &str) -> PathBuf {
    cache.join("v1").join(format!("provider={provider}"))
}

fn cursor_name(wallet: &str, endpoint: &str) -> String {
    let safe: String = wallet
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    format!("cursor-{endpoint}-{safe}.json")
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, out);
        } else {
            out.push(path);
        }
    }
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

    #[test]
    fn polygon_commits_only_a_sealed_range_and_a_reorg_rewinds_without_a_new_key() {
        let cursor = ChainCursor {
            chain_id: 137,
            safe_block: 10,
            hashes: BTreeMap::new(),
            reorgs: 0,
        };
        assert_eq!(
            next_confirmed_range(&cursor, 30, DEFAULT_CONFIRMATIONS, DEFAULT_BLOCK_SPAN),
            Some((11, 18))
        );
        assert!(
            next_confirmed_range(&cursor, 20, DEFAULT_CONFIRMATIONS, DEFAULT_BLOCK_SPAN).is_none()
        );
        let mut hashes = BTreeMap::new();
        hashes.insert(11, "h11".into());
        hashes.insert(12, "h12".into());
        assert!(commit_confirmed_range(&cursor, 11, 12, &hashes, false).is_err());
        let committed = commit_confirmed_range(&cursor, 11, 12, &hashes, true).unwrap();
        assert_eq!(committed.safe_block, 12);
        let reorg = rewind_for_reorg(&committed, 12, "other").unwrap();
        assert_eq!(reorg.safe_block, 11);
        assert_eq!(reorg.reorgs, 1);
        assert!(!reorg.hashes.contains_key(&12));
        let log = json!({
            "transactionHash": "0xabc",
            "logIndex": "0x1",
            "transactionIndex": "0x0",
            "blockNumber": "0xb",
            "blockHash": "h11",
            "removed": false,
            "data": "0x",
            "topics": []
        });
        let times = BTreeMap::new();
        let (rows, duplicates, _) =
            rows_from_logs(137, &[log.clone(), log.clone()], &BTreeSet::new(), &times);
        assert_eq!(rows.len(), 1);
        assert_eq!(duplicates, 1);
        assert_eq!(rows[0].dedup_key, log_key(137, "0xabc", 1));
        let mut seen = BTreeSet::new();
        seen.insert(rows[0].dedup_key.clone());
        let (again, duplicates, _) = rows_from_logs(137, &[log], &seen, &times);
        assert!(again.is_empty());
        assert_eq!(duplicates, 1);
        let removed = json!({"removed": true, "transactionHash": "0xabc", "logIndex": "0x1"});
        let (gaps, _, notes) = rows_from_logs(137, &[removed], &BTreeSet::new(), &times);
        assert_eq!(gaps[0].event_kind, "gap");
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn a_sealed_archive_segment_is_readable_and_leader_files_stay_apart() {
        let dir = std::env::temp_dir().join(format!("archive-seal-{}", uuid::Uuid::new_v4()));
        let mut segment =
            ArchiveSegment::create(&dir, "polymarket_data_api", "activity", "page-1").unwrap();
        let page = accept_archived_page(
            &cursor(),
            &json!({"data":[item("0xabc")],"pagination":{"next_cursor":"c"}}),
            &BTreeSet::new(),
            0,
            50,
            true,
        )
        .unwrap();
        segment.push(page.rows[0].clone());
        let sealed = segment.close().unwrap();
        assert_eq!(file_sha256(&sealed.path).unwrap(), sealed.sha256);
        assert_eq!(sealed.rows, 1);
        assert!(sealed
            .path
            .to_string_lossy()
            .contains("provider=polymarket_data_api"));
        assert!(sealed.path.to_string_lossy().contains("dataset=activity"));
        assert_eq!(page.rows[0].cursor.as_deref(), Some("c"));
        store_cursor(
            sealed.path.parent().unwrap(),
            "cursor-0xabc.json",
            &page.cursor,
        )
        .unwrap();
        let loaded: ApiCursor =
            load_cursor(&sealed.path.parent().unwrap().join("cursor-0xabc.json")).unwrap();
        assert!(loaded.cursor.is_none());
        assert_eq!(loaded.status, "complete");
        assert!(loaded.historical_complete);
        assert!(!archive_can_import_leader());
        assert_ne!(LEADER_DATASET, "activity");
        assert_ne!(LEADER_DATASET, "trades");
        let err = crate::backtest::marketlens_preflight(true).unwrap_err();
        assert!(err.contains("not downloaded"));
        let mut crashed =
            ArchiveSegment::create(&dir, "polymarket_rtds", "trades", "open").unwrap();
        crashed.push(note_gap("polymarket_rtds", "trades", "disconnect", 1));
        drop(crashed);
        let tmp = std::fs::read_dir(dir.join("v1/provider=polymarket_rtds/dataset=trades"))
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains("date="));
        assert!(tmp);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn retry_delay_is_bounded() {
        assert!(retry_delay(8) <= Duration::from_secs(35));
        assert!(rtds_subscribe().contains("orders_matched"));
        assert!(topic_hex().starts_with("0x"));
    }
}
