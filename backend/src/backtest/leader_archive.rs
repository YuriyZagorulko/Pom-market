//! Leader-trade archive. This module does not call `run_backtest` and does not write live or paper rows.
//!
//! `/v2/trades` timestamps observed on 2026-11-28 are integer seconds. They stay seconds.
//! `visible_at_ms` is `timestamp_seconds * 1000 + detection_lag_ms` and is labeled as derived.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const ORDER_FILLED_TOPIC: &str =
    "0xd543adfd945773f1a62f74f0ee55a5e3b9b1a28262980ba90b1a89f2ea84d8ee";

const COLUMNS: &[&str] = &[
    "wallet",
    "condition_id",
    "token_id",
    "outcome",
    "outcome_index",
    "side",
    "price_raw",
    "size_raw",
    "timestamp_raw",
    "timestamp_unit",
    "visible_at_ms",
    "trade_id",
    "transaction_hash",
    "dedup_key",
    "raw_json",
];

#[derive(Clone, Debug)]
pub struct ArchiveRequest {
    pub wallet: String,
    pub start_s: i64,
    pub end_s: i64,
    pub detection_lag_ms: i64,
    pub cache_dir: PathBuf,
    pub max_pages: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FilePart {
    pub path: String,
    pub sha256: String,
    pub rows: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArchiveOutcome {
    pub status: String,
    pub rows: u64,
    pub fetched: u64,
    pub transactions: u64,
    pub markets: u64,
    pub bytes: u64,
    pub content_sha256: Option<String>,
    pub next_cursor: Option<String>,
    pub timestamp_unit: Option<String>,
    pub trade_id_field: String,
    pub error: Option<String>,
    pub files: Vec<FilePart>,
}

#[derive(Clone, Debug, Serialize)]
pub struct QualityReport {
    pub status: String,
    pub rows: u64,
    pub unique_dedup: u64,
    pub wallets: usize,
    pub days: Vec<String>,
    pub markets: usize,
    pub transactions: usize,
    pub multi_fill_transactions: usize,
    pub timestamp_units: Vec<String>,
    pub missing_trade_id: u64,
    pub missing_transaction_hash: u64,
    pub duplicate_dedup: u64,
    pub content_sha256: Option<String>,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub struct TradePage {
    pub rows: Vec<Value>,
    pub next_cursor: Option<String>,
}

#[derive(Debug)]
pub enum FetchFail {
    Unavailable(String),
    Incomplete(String),
}

#[async_trait]
pub trait TradePages {
    async fn fetch_page(&mut self, cursor: Option<String>) -> Result<TradePage, FetchFail>;
}

pub struct ScriptedPages {
    pub steps: Vec<Result<TradePage, String>>,
    pub calls: u32,
    pub unavailable: bool,
}

#[async_trait]
impl TradePages for ScriptedPages {
    async fn fetch_page(&mut self, _cursor: Option<String>) -> Result<TradePage, FetchFail> {
        self.calls += 1;
        if self.unavailable {
            return Err(FetchFail::Unavailable("not served".into()));
        }
        let step = self.steps.remove(0);
        match step {
            Ok(page) => Ok(page),
            Err(message) => Err(FetchFail::Incomplete(message)),
        }
    }
}

pub struct DataApiTrades {
    client: reqwest::Client,
    base: String,
    wallet: String,
    start_s: i64,
    end_s: i64,
    retries: u32,
}

impl DataApiTrades {
    pub fn open(
        base: impl Into<String>,
        wallet: impl Into<String>,
        start_s: i64,
        end_s: i64,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("http client");
        Self {
            client,
            base: base.into(),
            wallet: wallet.into(),
            start_s,
            end_s,
            retries: 5,
        }
    }
}

#[async_trait]
impl TradePages for DataApiTrades {
    async fn fetch_page(&mut self, cursor: Option<String>) -> Result<TradePage, FetchFail> {
        let mut last = "data api request failed".to_string();
        for attempt in 0..self.retries {
            let start = self.start_s.to_string();
            let end = self.end_s.to_string();
            let mut request = self
                .client
                .get(format!("{}/v2/trades", self.base.trim_end_matches('/')))
                .query(&[
                    ("user", self.wallet.as_str()),
                    ("start", start.as_str()),
                    ("end", end.as_str()),
                    ("limit", "200"),
                    ("taker_only", "false"),
                    ("filter_amount", "0"),
                ]);
            if let Some(cursor) = &cursor {
                request = request.query(&[("cursor", cursor)]);
            }
            match request.send().await {
                Ok(response)
                    if response.status().as_u16() == 429 || response.status().as_u16() == 503 =>
                {
                    let wait = retry_after(response.headers()).min(Duration::from_secs(120));
                    last = format!("HTTP {}", response.status());
                    tokio::time::sleep(wait).await;
                    let _ = attempt;
                    continue;
                }
                Ok(response) if matches!(response.status().as_u16(), 400 | 404 | 410) => {
                    return Err(FetchFail::Unavailable(format!(
                        "HTTP {}",
                        response.status()
                    )));
                }
                Ok(response) if !response.status().is_success() => {
                    last = format!("HTTP {}", response.status());
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                    continue;
                }
                Ok(response) => {
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|err| FetchFail::Incomplete(err.to_string()))?;
                    let body: Value = serde_json::from_slice(&bytes)
                        .map_err(|err| FetchFail::Incomplete(err.to_string()))?;
                    let rows = body
                        .get("data")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let next = body
                        .pointer("/pagination/next_cursor")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let has_more = body
                        .pointer("/pagination/has_more")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(next.is_some());
                    if has_more && next.is_none() {
                        return Err(FetchFail::Incomplete("has_more without cursor".into()));
                    }
                    return Ok(TradePage {
                        rows,
                        next_cursor: if has_more { next } else { None },
                    });
                }
                Err(err) => {
                    last = if err.is_timeout() {
                        "timeout".into()
                    } else {
                        "connection failed".into()
                    };
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                }
            }
        }
        Err(FetchFail::Incomplete(last))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DiskManifest {
    status: String,
    next_cursor: Option<String>,
    pages: u32,
    content_sha256: Option<String>,
    timestamp_unit: Option<String>,
    trade_id_field: String,
    error: Option<String>,
    rows: u64,
    fetched: u64,
}

#[derive(Clone, Debug)]
struct Candidate {
    wallet: String,
    condition_id: String,
    token_id: String,
    outcome: String,
    outcome_index: String,
    side: String,
    price_raw: String,
    size_raw: String,
    timestamp_raw: String,
    timestamp_unit: String,
    visible_at_ms: i64,
    trade_id: Option<String>,
    transaction_hash: String,
    fingerprint: String,
    raw_json: String,
}

#[derive(Clone, Debug)]
struct StoredTrade {
    candidate: Candidate,
    dedup_key: String,
}

pub async fn archive_leader_trades<S: TradePages>(
    source: &mut S,
    request: &ArchiveRequest,
) -> ArchiveOutcome {
    let wallet = request.wallet.trim().to_ascii_lowercase();
    if !is_wallet(&wallet) || request.end_s < request.start_s {
        return outcome_status("unavailable", Some("wallet or window is not usable"), None);
    }
    let root = dataset_dir(
        &request.cache_dir,
        &wallet,
        request.start_s,
        request.end_s,
        request.detection_lag_ms,
    );
    if let Ok(existing) = fs::read(root.join("manifest.json")) {
        if let Ok(manifest) = serde_json::from_slice::<DiskManifest>(&existing) {
            if manifest.status == "complete" && parts_present(&root) {
                let files = list_parts(&root);
                return ArchiveOutcome {
                    status: "complete".into(),
                    rows: manifest.rows,
                    fetched: manifest.fetched,
                    transactions: 0,
                    markets: 0,
                    bytes: files.iter().map(|f| f.bytes).sum(),
                    content_sha256: manifest.content_sha256,
                    next_cursor: None,
                    timestamp_unit: manifest.timestamp_unit,
                    trade_id_field: manifest.trade_id_field,
                    error: None,
                    files,
                };
            }
        }
    }
    let _ = fs::create_dir_all(root.join("staging"));
    let mut manifest = read_manifest(&root).unwrap_or(DiskManifest {
        status: "incomplete".into(),
        next_cursor: None,
        pages: 0,
        content_sha256: None,
        timestamp_unit: None,
        trade_id_field: "absent".into(),
        error: None,
        rows: 0,
        fetched: 0,
    });
    let mut cursor = manifest.next_cursor.clone();
    let mut pages_this_call = 0u32;
    loop {
        if request.max_pages.is_some_and(|max| pages_this_call >= max) {
            manifest.status = "incomplete".into();
            manifest.error = Some("page cap reached before cursor ended".into());
            write_manifest(&root, &manifest);
            return finish_incomplete(&root, &manifest);
        }
        match source.fetch_page(cursor.clone()).await {
            Err(FetchFail::Unavailable(message)) if manifest.pages == 0 => {
                return outcome_status("unavailable", Some(&message), None);
            }
            Err(FetchFail::Unavailable(message)) | Err(FetchFail::Incomplete(message)) => {
                manifest.status = "incomplete".into();
                manifest.error = Some(message);
                manifest.next_cursor = cursor;
                write_manifest(&root, &manifest);
                return finish_incomplete(&root, &manifest);
            }
            Ok(page) => {
                pages_this_call += 1;
                manifest.pages += 1;
                manifest.fetched += page.rows.len() as u64;
                if !page.rows.is_empty() {
                    let path = root
                        .join("staging")
                        .join(format!("page-{:05}.parquet", manifest.pages));
                    if let Err(err) = write_raw_page(&path, &page.rows) {
                        manifest.status = "incomplete".into();
                        manifest.error = Some(err);
                        write_manifest(&root, &manifest);
                        return finish_incomplete(&root, &manifest);
                    }
                }
                cursor = page.next_cursor.clone();
                manifest.next_cursor = cursor.clone();
                manifest.status = "incomplete".into();
                write_manifest(&root, &manifest);
                if cursor.is_none() {
                    break;
                }
            }
        }
    }
    match compact(&root, request.detection_lag_ms) {
        Ok(done) => {
            manifest.status = done.status.clone();
            manifest.rows = done.rows;
            manifest.content_sha256 = done.content_sha256.clone();
            manifest.timestamp_unit = done.timestamp_unit.clone();
            manifest.trade_id_field = done.trade_id_field.clone();
            manifest.error = done.error.clone();
            manifest.next_cursor = None;
            write_manifest(&root, &manifest);
            let _ = fs::remove_dir_all(root.join("staging"));
            done
        }
        Err(message) => {
            manifest.status = "partial".into();
            manifest.error = Some(message);
            write_manifest(&root, &manifest);
            finish_incomplete(&root, &manifest)
        }
    }
}

pub fn sample_transactions(dir: &Path, limit: usize) -> Result<Vec<(String, Vec<Value>)>, String> {
    let rows = read_tree(&dir.join("date"))?;
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in rows {
        if row.candidate.transaction_hash.is_empty() {
            continue;
        }
        grouped
            .entry(row.candidate.transaction_hash.clone())
            .or_default()
            .push(json!({
                "proxy_wallet": row.candidate.wallet,
                "token_id": row.candidate.token_id,
                "side": row.candidate.side,
                "price_raw": row.candidate.price_raw,
                "size_raw": row.candidate.size_raw,
                "transaction_hash": row.candidate.transaction_hash,
            }));
    }
    let mut multi: Vec<_> = grouped
        .iter()
        .filter(|(_, rows)| rows.len() > 1)
        .map(|(tx, rows)| (tx.clone(), rows.clone()))
        .collect();
    let mut single: Vec<_> = grouped
        .iter()
        .filter(|(_, rows)| rows.len() == 1)
        .map(|(tx, rows)| (tx.clone(), rows.clone()))
        .collect();
    multi.append(&mut single);
    multi.truncate(limit);
    Ok(multi)
}

pub fn inspect_archive(dir: &Path) -> Result<QualityReport, String> {
    let manifest = read_manifest(dir).map_err(|err| err.to_string())?;
    let rows = if manifest.status == "complete" {
        read_tree(&dir.join("date"))?
    } else {
        read_tree(&dir.join("staging"))?
    };
    Ok(quality_of(&manifest.status, &rows, manifest.content_sha256))
}

#[derive(Clone, Debug, Serialize)]
pub struct RoleCheck {
    pub wallet: String,
    pub role: String,
    pub side_matches: bool,
    pub size_matches: bool,
    pub price_matches: bool,
    pub log_index: Option<u64>,
    pub note: String,
}

#[derive(Clone, Debug)]
struct ChainFill {
    log_index: u64,
    maker: String,
    taker: String,
    side_buy: bool,
    token_id: String,
    shares: Decimal,
    price: Decimal,
}

pub fn verify_fills_against_receipt(rows: &[Value], receipt: &Value) -> Vec<RoleCheck> {
    let fills = decode_order_filled(receipt);
    rows.iter()
        .filter_map(|row| {
            let wallet = raw_str(row, "proxy_wallet")?.to_ascii_lowercase();
            let token = raw_str(row, "token_id")?;
            let side = raw_str(row, "side")?.to_ascii_lowercase();
            let price = raw_str(row, "price_raw").or_else(|| raw_str(row, "price"))?;
            let size = raw_str(row, "size_raw").or_else(|| raw_str(row, "size"))?;
            let price_n: Decimal = price.parse().ok()?;
            let size_n: Decimal = size.parse().ok()?;
            let side_buy = side == "buy";
            let mut best: Option<RoleCheck> = None;
            for fill in &fills {
                if fill.token_id != token {
                    continue;
                }
                let (role, expected_buy) = if fill.maker == wallet {
                    ("maker", fill.side_buy)
                } else if fill.taker == wallet {
                    ("taker", !fill.side_buy)
                } else {
                    continue;
                };
                let check = RoleCheck {
                    wallet: wallet.clone(),
                    role: role.into(),
                    side_matches: expected_buy == side_buy,
                    size_matches: close(fill.shares, size_n),
                    price_matches: close(fill.price, price_n),
                    log_index: Some(fill.log_index),
                    note: "matched OrderFilled".into(),
                };
                let score = u8::from(check.side_matches)
                    + u8::from(check.size_matches)
                    + u8::from(check.price_matches);
                let replace = best
                    .as_ref()
                    .map(|b| {
                        u8::from(b.side_matches)
                            + u8::from(b.size_matches)
                            + u8::from(b.price_matches)
                            < score
                    })
                    .unwrap_or(true);
                if replace {
                    best = Some(check);
                }
            }
            Some(best.unwrap_or(RoleCheck {
                wallet,
                role: "unmatched".into(),
                side_matches: false,
                size_matches: false,
                price_matches: false,
                log_index: None,
                note: "no OrderFilled log for this wallet and token".into(),
            }))
        })
        .collect()
}

fn decode_order_filled(receipt: &Value) -> Vec<ChainFill> {
    let logs = receipt
        .get("logs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    logs.iter()
        .enumerate()
        .filter_map(|(index, log)| {
            let topics = log.get("topics")?.as_array()?;
            let topic0 = topics.first()?.as_str()?.to_ascii_lowercase();
            if topic0 != ORDER_FILLED_TOPIC {
                return None;
            }
            let maker = topic_address(topics.get(2)?.as_str()?)?;
            let taker = topic_address(topics.get(3)?.as_str()?)?;
            let data = log.get("data")?.as_str()?.trim_start_matches("0x");
            if data.len() < 64 * 5 {
                return None;
            }
            let side = u64::from_str_radix(&data[0..64], 16).ok()?;
            let token_id = hex_word_to_dec(&data[64..128]);
            let maker_amt: Decimal = hex_word_to_dec(&data[128..192]).parse().ok()?;
            let taker_amt: Decimal = hex_word_to_dec(&data[192..256]).parse().ok()?;
            let scale = Decimal::from(1_000_000);
            let (shares, paid) = if side == 0 {
                (taker_amt / scale, maker_amt / scale)
            } else {
                (maker_amt / scale, taker_amt / scale)
            };
            if shares <= Decimal::ZERO {
                return None;
            }
            Some(ChainFill {
                log_index: log
                    .get("logIndex")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(index as u64),
                maker,
                taker,
                side_buy: side == 0,
                token_id,
                shares,
                price: paid / shares,
            })
        })
        .collect()
}

fn compact(root: &Path, lag_ms: i64) -> Result<ArchiveOutcome, String> {
    let mut raw_rows = Vec::new();
    let staging = root.join("staging");
    if staging.exists() {
        let mut paths: Vec<_> = fs::read_dir(&staging)
            .map_err(|err| err.to_string())?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        paths.sort();
        for path in paths {
            raw_rows.extend(read_raw_page(&path)?);
        }
    }
    let mut candidates = Vec::new();
    let mut trade_id_field = "absent".to_string();
    for row in raw_rows {
        if let Some(candidate) = candidate_from_row(&row, lag_ms, &mut trade_id_field) {
            candidates.push(candidate);
        }
    }
    let fetched = candidates.len() as u64;
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut stored = Vec::new();
    let mut ordered: Vec<usize> = (0..candidates.len()).collect();
    ordered.sort_by_key(|i| candidates[*i].fingerprint.clone());
    for index in ordered {
        let candidate = candidates[index].clone();
        let ordinal = counts.entry(candidate.fingerprint.clone()).or_insert(0);
        let dedup_key = format!("{}:{ordinal}", sha256_hex(candidate.fingerprint.as_bytes()));
        *ordinal += 1;
        stored.push(StoredTrade {
            candidate,
            dedup_key,
        });
    }
    stored.sort_by(|a, b| a.dedup_key.cmp(&b.dedup_key));
    let mut by_date: BTreeMap<String, Vec<StoredTrade>> = BTreeMap::new();
    for row in stored {
        let date = date_of(&row.candidate.timestamp_raw, &row.candidate.timestamp_unit)
            .unwrap_or_else(|| "undated".into());
        by_date.entry(date).or_default().push(row);
    }
    let date_root = root.join("date");
    let _ = fs::remove_dir_all(&date_root);
    fs::create_dir_all(&date_root).map_err(|err| err.to_string())?;
    let mut files = Vec::new();
    let mut units = BTreeSet::new();
    for (date, rows) in &by_date {
        let path = date_root.join(format!("date={date}")).join("part.parquet");
        fs::create_dir_all(path.parent().unwrap()).map_err(|err| err.to_string())?;
        write_stored(&path, rows)?;
        let mut meta = file_part(&path)?;
        meta.rows = rows.len() as u64;
        for row in rows {
            units.insert(row.candidate.timestamp_unit.clone());
        }
        files.push(meta);
    }
    let status = if units.len() > 1 || by_date.contains_key("undated") {
        "partial"
    } else {
        "complete"
    };
    let content = content_sha(&files_rows(root)?);
    let markets = files_rows(root)?
        .iter()
        .map(|r| r.candidate.condition_id.clone())
        .collect::<BTreeSet<_>>()
        .len() as u64;
    let txs = files_rows(root)?
        .iter()
        .map(|r| r.candidate.transaction_hash.clone())
        .collect::<BTreeSet<_>>()
        .len() as u64;
    Ok(ArchiveOutcome {
        status: status.into(),
        rows: fetched,
        fetched,
        transactions: txs,
        markets,
        bytes: files.iter().map(|f| f.bytes).sum(),
        content_sha256: Some(content),
        next_cursor: None,
        timestamp_unit: if units.len() == 1 {
            units.iter().next().cloned()
        } else {
            None
        },
        trade_id_field,
        error: if status == "partial" {
            Some("timestamp units are mixed or a timestamp could not be dated".into())
        } else {
            None
        },
        files,
    })
}

fn files_rows(root: &Path) -> Result<Vec<StoredTrade>, String> {
    read_stored_tree(&root.join("date"))
}

fn candidate_from_row(row: &Value, lag_ms: i64, trade_id_field: &mut String) -> Option<Candidate> {
    let wallet = raw_str(row, "proxy_wallet")?.to_ascii_lowercase();
    let side = raw_str(row, "side")?.to_ascii_lowercase();
    if side != "buy" && side != "sell" {
        return None;
    }
    let timestamp_raw = raw_number(row, "timestamp")?;
    let timestamp_unit = timestamp_unit(&timestamp_raw)?;
    let visible_at_ms = visible_at(&timestamp_raw, &timestamp_unit, lag_ms)?;
    let price_raw = raw_number(row, "price")?;
    let size_raw = raw_number(row, "size")?;
    let transaction_hash = raw_str(row, "transaction_hash")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let trade_id = raw_str(row, "id")
        .or_else(|| raw_str(row, "trade_id"))
        .or_else(|| raw_str(row, "tradeId"));
    if trade_id.is_some() {
        *trade_id_field = "present".to_string();
    }
    let condition_id = raw_str(row, "condition_id").unwrap_or_default();
    let token_id = raw_str(row, "token_id").unwrap_or_default();
    let outcome = raw_str(row, "outcome").unwrap_or_default();
    let outcome_index = raw_number(row, "outcome_index").unwrap_or_default();
    let fingerprint = format!(
        "{wallet}|{condition_id}|{token_id}|{side}|{price_raw}|{size_raw}|{timestamp_raw}|{transaction_hash}|{outcome}|{outcome_index}|{}",
        trade_id.clone().unwrap_or_default()
    );
    Some(Candidate {
        wallet,
        condition_id,
        token_id,
        outcome,
        outcome_index,
        side,
        price_raw,
        size_raw,
        timestamp_raw,
        timestamp_unit,
        visible_at_ms,
        trade_id,
        transaction_hash,
        fingerprint,
        raw_json: serde_json::to_string(row).unwrap_or_else(|_| "{}".into()),
    })
}

fn timestamp_unit(raw: &str) -> Option<String> {
    if raw.contains('.') {
        return Some("fractional_seconds".into());
    }
    let n: i64 = raw.parse().ok()?;
    if n.abs() >= 10_000_000_000_000 {
        Some("microseconds".into())
    } else if n.abs() >= 10_000_000_000 {
        Some("milliseconds".into())
    } else {
        Some("seconds".into())
    }
}

fn visible_at(raw: &str, unit: &str, lag_ms: i64) -> Option<i64> {
    let n: i64 = raw.parse().ok()?;
    match unit {
        "seconds" => n.checked_mul(1000)?.checked_add(lag_ms),
        "milliseconds" => n.checked_add(lag_ms),
        _ => None,
    }
}

fn date_of(raw: &str, unit: &str) -> Option<String> {
    let n: i64 = raw.parse().ok()?;
    let secs = match unit {
        "seconds" => n,
        "milliseconds" => n / 1000,
        _ => return None,
    };
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.format("%Y-%m-%d").to_string())
}

fn dataset_dir(cache: &Path, wallet: &str, start_s: i64, end_s: i64, lag_ms: i64) -> PathBuf {
    cache
        .join("v1")
        .join("provider=polymarket_data_api")
        .join("dataset=leader_trades")
        .join(format!("wallet={wallet}"))
        .join(format!("start={start_s}"))
        .join(format!("end={end_s}"))
        .join(format!("lag_ms={lag_ms}"))
}

fn is_wallet(wallet: &str) -> bool {
    let rest = wallet.strip_prefix("0x").unwrap_or("");
    rest.len() == 40 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

fn raw_str(row: &Value, key: &str) -> Option<String> {
    match row.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn raw_number(row: &Value, key: &str) -> Option<String> {
    match row.get(key)? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(1))
}

fn write_manifest(root: &Path, manifest: &DiskManifest) {
    let _ = fs::create_dir_all(root);
    let tmp = root.join("manifest.json.tmp");
    if let Ok(body) = serde_json::to_vec_pretty(manifest) {
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(tmp, root.join("manifest.json"));
        }
    }
}

fn read_manifest(root: &Path) -> Result<DiskManifest, std::io::Error> {
    let bytes = fs::read(root.join("manifest.json"))?;
    serde_json::from_slice(&bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn finish_incomplete(root: &Path, manifest: &DiskManifest) -> ArchiveOutcome {
    ArchiveOutcome {
        status: manifest.status.clone(),
        rows: manifest.rows,
        fetched: manifest.fetched,
        transactions: 0,
        markets: 0,
        bytes: 0,
        content_sha256: manifest.content_sha256.clone(),
        next_cursor: manifest.next_cursor.clone(),
        timestamp_unit: manifest.timestamp_unit.clone(),
        trade_id_field: manifest.trade_id_field.clone(),
        error: manifest.error.clone(),
        files: list_parts(root),
    }
}

fn outcome_status(status: &str, error: Option<&str>, cursor: Option<String>) -> ArchiveOutcome {
    ArchiveOutcome {
        status: status.into(),
        rows: 0,
        fetched: 0,
        transactions: 0,
        markets: 0,
        bytes: 0,
        content_sha256: None,
        next_cursor: cursor,
        timestamp_unit: None,
        trade_id_field: "absent".into(),
        error: error.map(str::to_string),
        files: Vec::new(),
    }
}

fn parts_present(root: &Path) -> bool {
    root.join("date").exists() || root.join("manifest.json").exists()
}

fn list_parts(root: &Path) -> Vec<FilePart> {
    let mut files = Vec::new();
    let date = root.join("date");
    if date.exists() {
        let mut paths = Vec::new();
        let _ = walk_parquet(&date, &mut paths);
        for path in paths {
            if let Ok(part) = file_part(&path) {
                files.push(part);
            }
        }
    }
    files
}

fn file_part(path: &Path) -> Result<FilePart, String> {
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    Ok(FilePart {
        path: path.display().to_string(),
        sha256: sha256_hex(&bytes),
        rows: 0,
        bytes: bytes.len() as u64,
    })
}

fn content_sha(rows: &[StoredTrade]) -> String {
    let mut lines: Vec<String> = rows
        .iter()
        .map(|r| format!("{}|{}", r.dedup_key, r.candidate.fingerprint))
        .collect();
    lines.sort();
    sha256_hex(lines.join("\n").as_bytes())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn schema() -> Arc<Schema> {
    let fields = COLUMNS
        .iter()
        .map(|name| {
            let ty = if *name == "visible_at_ms" {
                DataType::Int64
            } else {
                DataType::Utf8
            };
            Field::new(*name, ty, *name == "trade_id")
        })
        .collect::<Vec<_>>();
    Arc::new(Schema::new(fields))
}

fn write_raw_page(path: &Path, rows: &[Value]) -> Result<(), String> {
    let stored: Vec<StoredTrade> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let raw = serde_json::to_string(row).unwrap_or_else(|_| "{}".into());
            StoredTrade {
                candidate: Candidate {
                    wallet: String::new(),
                    condition_id: String::new(),
                    token_id: String::new(),
                    outcome: String::new(),
                    outcome_index: String::new(),
                    side: String::new(),
                    price_raw: String::new(),
                    size_raw: String::new(),
                    timestamp_raw: String::new(),
                    timestamp_unit: String::new(),
                    visible_at_ms: 0,
                    trade_id: None,
                    transaction_hash: String::new(),
                    fingerprint: String::new(),
                    raw_json: raw,
                },
                dedup_key: format!("page-{i}"),
            }
        })
        .collect();
    write_stored(path, &stored)
}

fn write_stored(path: &Path, rows: &[StoredTrade]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let tmp = path.with_extension("parquet.tmp");
    let batch = batch_of(rows)?;
    let file = File::create(&tmp).map_err(|err| err.to_string())?;
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_created_by("pom-leader-archive-1".into())
        .build();
    let mut writer =
        ArrowWriter::try_new(file, schema(), Some(props)).map_err(|err| err.to_string())?;
    if !rows.is_empty() {
        writer.write(&batch).map_err(|err| err.to_string())?;
    }
    writer.close().map_err(|err| err.to_string())?;
    fs::rename(&tmp, path).map_err(|err| err.to_string())?;
    Ok(())
}

fn batch_of(rows: &[StoredTrade]) -> Result<RecordBatch, String> {
    let col = |f: fn(&StoredTrade) -> String| {
        Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
            as Arc<dyn arrow_array::Array>
    };
    let columns: Vec<Arc<dyn arrow_array::Array>> = vec![
        col(|r| r.candidate.wallet.clone()),
        col(|r| r.candidate.condition_id.clone()),
        col(|r| r.candidate.token_id.clone()),
        col(|r| r.candidate.outcome.clone()),
        col(|r| r.candidate.outcome_index.clone()),
        col(|r| r.candidate.side.clone()),
        col(|r| r.candidate.price_raw.clone()),
        col(|r| r.candidate.size_raw.clone()),
        col(|r| r.candidate.timestamp_raw.clone()),
        col(|r| r.candidate.timestamp_unit.clone()),
        Arc::new(Int64Array::from(
            rows.iter()
                .map(|r| r.candidate.visible_at_ms)
                .collect::<Vec<_>>(),
        )),
        Arc::new(StringArray::from(
            rows.iter()
                .map(|r| r.candidate.trade_id.clone())
                .collect::<Vec<_>>(),
        )),
        col(|r| r.candidate.transaction_hash.clone()),
        col(|r| r.dedup_key.clone()),
        col(|r| r.candidate.raw_json.clone()),
    ];
    RecordBatch::try_new(schema(), columns).map_err(|err| err.to_string())
}

fn read_raw_page(path: &Path) -> Result<Vec<Value>, String> {
    let rows = read_stored(path)?;
    rows.into_iter()
        .map(|row| serde_json::from_str(&row.candidate.raw_json).map_err(|err| err.to_string()))
        .collect()
}

fn read_tree(dir: &Path) -> Result<Vec<StoredTrade>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    walk_parquet(dir, &mut paths)?;
    paths.sort();
    let mut rows = Vec::new();
    for path in paths {
        rows.extend(read_stored(&path)?);
    }
    Ok(rows)
}

fn read_stored_tree(dir: &Path) -> Result<Vec<StoredTrade>, String> {
    read_tree(dir)
}

fn walk_parquet(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|err| err.to_string())? {
        let entry = entry.map_err(|err| err.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            walk_parquet(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
            out.push(path);
        }
    }
    Ok(())
}

fn read_stored(path: &Path) -> Result<Vec<StoredTrade>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    let reader = builder.build().map_err(|err| err.to_string())?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let n = batch.num_rows();
        let text = |name: &str| string_col(&batch, name);
        let visible = batch
            .column_by_name("visible_at_ms")
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>().cloned())
            .ok_or_else(|| "visible_at_ms missing".to_string())?;
        let wallets = text("wallet")?;
        let conditions = text("condition_id")?;
        let tokens = text("token_id")?;
        let outcomes = text("outcome")?;
        let indexes = text("outcome_index")?;
        let sides = text("side")?;
        let prices = text("price_raw")?;
        let sizes = text("size_raw")?;
        let stamps = text("timestamp_raw")?;
        let units = text("timestamp_unit")?;
        let ids = text("trade_id")?;
        let txs = text("transaction_hash")?;
        let keys = text("dedup_key")?;
        let raws = text("raw_json")?;
        for i in 0..n {
            rows.push(StoredTrade {
                dedup_key: keys[i].clone().unwrap_or_default(),
                candidate: Candidate {
                    wallet: wallets[i].clone().unwrap_or_default(),
                    condition_id: conditions[i].clone().unwrap_or_default(),
                    token_id: tokens[i].clone().unwrap_or_default(),
                    outcome: outcomes[i].clone().unwrap_or_default(),
                    outcome_index: indexes[i].clone().unwrap_or_default(),
                    side: sides[i].clone().unwrap_or_default(),
                    price_raw: prices[i].clone().unwrap_or_default(),
                    size_raw: sizes[i].clone().unwrap_or_default(),
                    timestamp_raw: stamps[i].clone().unwrap_or_default(),
                    timestamp_unit: units[i].clone().unwrap_or_default(),
                    visible_at_ms: visible.value(i),
                    trade_id: ids[i].clone().filter(|s| !s.is_empty()),
                    transaction_hash: txs[i].clone().unwrap_or_default(),
                    fingerprint: String::new(),
                    raw_json: raws[i].clone().unwrap_or_default(),
                },
            });
        }
    }
    Ok(rows)
}

fn string_col(batch: &RecordBatch, name: &str) -> Result<Vec<Option<String>>, String> {
    let array = batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<StringArray>().cloned())
        .ok_or_else(|| format!("{name} missing"))?;
    Ok((0..array.len())
        .map(|i| {
            if array.is_null(i) {
                None
            } else {
                Some(array.value(i).to_string())
            }
        })
        .collect())
}

fn quality_of(status: &str, rows: &[StoredTrade], content: Option<String>) -> QualityReport {
    let mut dedup = BTreeSet::new();
    let mut dup = 0u64;
    let mut wallets = BTreeSet::new();
    let mut days = BTreeSet::new();
    let mut markets = BTreeSet::new();
    let mut txs: BTreeMap<String, usize> = BTreeMap::new();
    let mut units = BTreeSet::new();
    let mut missing_id = 0u64;
    let mut missing_tx = 0u64;
    for row in rows {
        if !dedup.insert(row.dedup_key.clone()) {
            dup += 1;
        }
        if !row.candidate.wallet.is_empty() {
            wallets.insert(row.candidate.wallet.clone());
        }
        if !row.candidate.condition_id.is_empty() {
            markets.insert(row.candidate.condition_id.clone());
        }
        if row.candidate.transaction_hash.is_empty() {
            missing_tx += 1;
        } else {
            *txs.entry(row.candidate.transaction_hash.clone())
                .or_insert(0) += 1;
        }
        if row.candidate.trade_id.is_none() {
            missing_id += 1;
        }
        if !row.candidate.timestamp_unit.is_empty() {
            units.insert(row.candidate.timestamp_unit.clone());
        }
        if let Some(day) = date_of(&row.candidate.timestamp_raw, &row.candidate.timestamp_unit) {
            days.insert(day);
        }
    }
    QualityReport {
        status: status.into(),
        rows: rows.len() as u64,
        unique_dedup: dedup.len() as u64,
        wallets: wallets.len(),
        days: days.into_iter().collect(),
        markets: markets.len(),
        transactions: txs.len(),
        multi_fill_transactions: txs.values().filter(|n| **n > 1).count(),
        timestamp_units: units.into_iter().collect(),
        missing_trade_id: missing_id,
        missing_transaction_hash: missing_tx,
        duplicate_dedup: dup,
        content_sha256: content,
        bytes: 0,
    }
}

fn topic_address(topic: &str) -> Option<String> {
    let hex = topic.trim_start_matches("0x");
    if hex.len() < 40 {
        return None;
    }
    Some(format!("0x{}", &hex[hex.len() - 40..].to_ascii_lowercase()))
}

fn hex_word_to_dec(hex: &str) -> String {
    let mut dec = vec![0u8];
    for c in hex.trim_start_matches('0').chars() {
        let Some(val) = c.to_digit(16) else { continue };
        let mut carry = val;
        for digit in &mut dec {
            let x = (*digit as u32) * 16 + carry;
            *digit = (x % 10) as u8;
            carry = x / 10;
        }
        while carry > 0 {
            dec.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    if dec.iter().all(|d| *d == 0) {
        return "0".into();
    }
    dec.into_iter()
        .rev()
        .map(|d| char::from(b'0' + d))
        .collect()
}

fn close(left: Decimal, right: Decimal) -> bool {
    (left - right).abs() <= Decimal::new(1, 5)
}

#[cfg(test)]
fn row_json(price: &str, size: &str, ts: i64, token: &str, tx: &str, wallet: &str) -> Value {
    json!({
        "proxy_wallet": wallet,
        "condition_id": "0xabc",
        "token_id": token,
        "outcome": "Yes",
        "outcome_index": 0,
        "side": "BUY",
        "price": price,
        "size": size,
        "timestamp": ts,
        "transaction_hash": tx,
        "title": "Fixture"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(dir: &Path) -> ArchiveRequest {
        ArchiveRequest {
            wallet: "0x770aa4475a0a99a630ea38b147fac051deda1151".into(),
            start_s: 1_795_000_000,
            end_s: 1_795_900_000,
            detection_lag_ms: 1_500,
            cache_dir: dir.to_path_buf(),
            max_pages: None,
        }
    }

    fn page(rows: Vec<Value>, next: Option<&str>) -> TradePage {
        TradePage {
            rows,
            next_cursor: next.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn unavailable_window_is_not_a_successful_archive() {
        let dir = std::env::temp_dir().join(format!("leader-unavail-{}", uuid::Uuid::new_v4()));
        let mut source = ScriptedPages {
            steps: vec![],
            calls: 0,
            unavailable: true,
        };
        let outcome = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(outcome.status, "unavailable");
        assert_ne!(outcome.status, "complete");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn http_429_retries_and_then_stores_the_page() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .with_priority(2)
            .mount(&server)
            .await;
        let body = row_json(
            "0.40",
            "2",
            1_795_830_000,
            "11",
            "0xabc",
            "0x770aa4475a0a99a630ea38b147fac051deda1151",
        );
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [body],
                "pagination": {"has_more": false, "next_cursor": null}
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("leader-429-{}", uuid::Uuid::new_v4()));
        let mut source = DataApiTrades::open(
            server.uri(),
            "0x770aa4475a0a99a630ea38b147fac051deda1151",
            1_795_000_000,
            1_795_900_000,
        );
        let outcome = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(outcome.status, "complete");
        assert_eq!(outcome.rows, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn empty_success_is_complete_and_reload_does_not_fetch_again() {
        let dir = std::env::temp_dir().join(format!("leader-empty-{}", uuid::Uuid::new_v4()));
        let mut source = ScriptedPages {
            steps: vec![Ok(page(vec![], None))],
            calls: 0,
            unavailable: false,
        };
        let first = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(first.status, "complete");
        assert_eq!(first.rows, 0);
        assert_eq!(source.calls, 1);
        let again = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(again.status, "complete");
        assert_eq!(source.calls, 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn interrupted_pagination_stays_incomplete_and_resumes() {
        let dir = std::env::temp_dir().join(format!("leader-resume-{}", uuid::Uuid::new_v4()));
        let row = row_json(
            "0.37",
            "5",
            1_795_830_833,
            "44",
            "0xabc",
            "0x770aa4475a0a99a630ea38b147fac051deda1151",
        );
        let mut source = ScriptedPages {
            steps: vec![
                Ok(page(vec![row.clone()], Some("cursor-1"))),
                Err("connection failed".into()),
                Ok(page(
                    vec![row_json(
                        "0.63",
                        "15",
                        1_796_030_833,
                        "29",
                        "0xdef",
                        "0x770aa4475a0a99a630ea38b147fac051deda1151",
                    )],
                    None,
                )),
            ],
            calls: 0,
            unavailable: false,
        };
        let partial = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(partial.status, "incomplete");
        assert_eq!(partial.next_cursor.as_deref(), Some("cursor-1"));
        let done = archive_leader_trades(&mut source, &req(&dir)).await;
        assert_eq!(done.status, "complete");
        assert_eq!(done.rows, 2);
        let report = inspect_archive(&dataset_dir(
            &dir,
            &req(&dir).wallet,
            req(&dir).start_s,
            req(&dir).end_s,
            1_500,
        ))
        .unwrap();
        assert_eq!(report.rows, 2);
        assert!(report.days.len() >= 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn identical_fills_are_kept_and_reload_hash_matches() {
        let row = row_json(
            "0.50",
            "1",
            1_795_830_000,
            "7",
            "0xaaa",
            "0x770aa4475a0a99a630ea38b147fac051deda1151",
        );
        let dir_a = std::env::temp_dir().join(format!("leader-a-{}", uuid::Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("leader-b-{}", uuid::Uuid::new_v4()));
        let mut a = ScriptedPages {
            steps: vec![Ok(page(vec![row.clone(), row.clone()], None))],
            calls: 0,
            unavailable: false,
        };
        let mut b = ScriptedPages {
            steps: vec![Ok(page(vec![row.clone(), row], None))],
            calls: 0,
            unavailable: false,
        };
        let left = archive_leader_trades(&mut a, &req(&dir_a)).await;
        let right = archive_leader_trades(&mut b, &req(&dir_b)).await;
        assert_eq!(left.rows, 2);
        assert_eq!(left.content_sha256, right.content_sha256);
        let report = inspect_archive(&dataset_dir(
            &dir_a,
            &req(&dir_a).wallet,
            1_795_000_000,
            1_795_900_000,
            1_500,
        ))
        .unwrap();
        assert_eq!(report.unique_dedup, 2);
        assert_eq!(report.timestamp_units, vec!["seconds".to_string()]);
        let stored = read_tree(
            &dataset_dir(
                &dir_a,
                &req(&dir_a).wallet,
                1_795_000_000,
                1_795_900_000,
                1_500,
            )
            .join("date"),
        )
        .unwrap();
        assert_eq!(stored[0].candidate.timestamp_raw, "1795830000");
        assert_eq!(stored[0].candidate.visible_at_ms, 1_795_830_000_000 + 1_500);
        assert!(stored[0].candidate.trade_id.is_none());
        let _ = fs::remove_dir_all(dir_a);
        let _ = fs::remove_dir_all(dir_b);
    }

    #[test]
    fn fractional_timestamp_is_not_promoted_to_microseconds() {
        assert_eq!(
            timestamp_unit("1795830833.5").as_deref(),
            Some("fractional_seconds")
        );
        assert!(visible_at("1795830833.5", "fractional_seconds", 0).is_none());
        assert_eq!(timestamp_unit("1795830833").as_deref(), Some("seconds"));
    }

    #[test]
    fn order_filled_maker_buy_matches_api_row() {
        let token = "44946576096797886274286699708169632898346282579316561857117585845481375879459";
        let data = format!(
            "0x{}{}{}{}{}",
            format!("{:064x}", 0u8),
            dec_to_hex_word(token),
            format!("{:064x}", 1_850_000u64),
            format!("{:064x}", 5_000_000u64),
            format!("{:064x}", 0u64),
        );
        let maker = "0xa9c961c61e594e843f9b2ae7f656b5eee55e74c6";
        let taker = "0x770aa4475a0a99a630ea38b147fac051deda1151";
        let receipt = json!({
            "logs": [{
                "logIndex": "0x16",
                "topics": [
                    ORDER_FILLED_TOPIC,
                    "0x00000000000000000000000000000000000000000000000000000000000000aa",
                    format!("0x000000000000000000000000{}", &maker[2..]),
                    format!("0x000000000000000000000000{}", &taker[2..])
                ],
                "data": data
            }]
        });
        let row = json!({
            "proxy_wallet": maker,
            "token_id": token,
            "side": "BUY",
            "price_raw": "0.37",
            "size_raw": "5"
        });
        let checks = verify_fills_against_receipt(&[row], &receipt);
        assert_eq!(checks[0].role, "maker");
        assert!(checks[0].side_matches && checks[0].size_matches && checks[0].price_matches);
    }

    #[test]
    fn taker_side_is_the_opposite_of_the_maker_order() {
        let token = "11";
        let data = format!(
            "0x{}{}{}{}{}",
            format!("{:064x}", 0u8),
            dec_to_hex_word(token),
            format!("{:064x}", 3_700_000u64),
            format!("{:064x}", 10_000_000u64),
            format!("{:064x}", 0u64),
        );
        let maker = "0x890e22f535cddba750269d4837327936ea537ec1";
        let taker = "0x770aa4475a0a99a630ea38b147fac051deda1151";
        let receipt = json!({
            "logs": [{
                "topics": [
                    ORDER_FILLED_TOPIC,
                    "0x11",
                    format!("0x000000000000000000000000{}", &maker[2..]),
                    format!("0x000000000000000000000000{}", &taker[2..])
                ],
                "data": data
            }]
        });
        let row = json!({
            "proxy_wallet": taker,
            "token_id": token,
            "side": "SELL",
            "price_raw": "0.37",
            "size_raw": "10"
        });
        let checks = verify_fills_against_receipt(&[row], &receipt);
        assert_eq!(checks[0].role, "taker");
        assert!(checks[0].side_matches && checks[0].size_matches);
    }

    fn dec_to_hex_word(dec: &str) -> String {
        let mut digits: Vec<u8> = dec.bytes().map(|b| b - b'0').collect();
        let mut out = String::new();
        if digits.iter().all(|d| *d == 0) {
            return "0".repeat(64);
        }
        while digits.iter().any(|d| *d != 0) {
            let mut rem = 0u32;
            for digit in &mut digits {
                let cur = rem * 10 + *digit as u32;
                *digit = (cur / 16) as u8;
                rem = cur % 16;
            }
            out.push(char::from_digit(rem, 16).unwrap());
        }
        let mut hex: String = out.chars().rev().collect();
        while hex.len() < 64 {
            hex.insert(0, '0');
        }
        hex
    }
}
