//! Marketlens L2 archive. This module does not call `run_backtest` and does not write live or paper rows.
//!
//! A download requires a dry-run row quote at or under the cap. The API key stays in memory and is
//! not written to the manifest. Fields the file does not contain stay null.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arrow_array::types::Int32Type;
use arrow_array::{
    Array, BooleanArray, DictionaryArray, Float32Array, Float64Array, Int32Array, Int64Array,
    LargeStringArray, RecordBatch, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::engine::{Event, EventKind, Level};

const SOURCE_NAME: &str = "source.parquet";
const NORMALIZED_NAME: &str = "normalized.parquet";
const MANIFEST_NAME: &str = "manifest.json";

#[derive(Clone, Debug)]
pub struct DryRequest {
    pub series_id: String,
    pub after_ms: i64,
    pub before_ms: i64,
    pub coalesce: bool,
    pub max_rows: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadyQuote {
    pub market_id: String,
    pub rows: i64,
    pub events: i64,
    pub url_present: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DryRun {
    pub series_id: String,
    pub after_ms: i64,
    pub before_ms: i64,
    pub coalesce: bool,
    pub rows_charged: i64,
    pub ready: Vec<ReadyQuote>,
    pub pending: usize,
    pub outside_window: usize,
    pub smallest: Option<ReadyQuote>,
    pub download_allowed: bool,
    pub reason: String,
    pub coverage: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub market_id: String,
    pub cache_dir: PathBuf,
    pub coalesce: bool,
    pub max_bytes: u64,
    pub quoted_rows: Option<i64>,
    pub max_rows: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MarketMeta {
    pub market_id: String,
    pub question: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub winner_token: Option<String>,
    pub winning_outcome: Option<String>,
    pub resolved_at_ms: Option<i64>,
    pub open_time_ms: Option<i64>,
    pub close_time_ms: Option<i64>,
    pub tick_size_raw: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayReport {
    pub events: u64,
    pub snapshots: u64,
    pub deltas: u64,
    pub trades: u64,
    pub tick_size_changes: u64,
    pub resolutions: u64,
    pub snapshot_checks: u64,
    pub snapshot_matches: u64,
    pub snapshot_mismatches: u64,
    pub omitted_between_snapshots: u64,
    pub mismatch_ordinals: Vec<i64>,
    pub deltas_before_snapshot: u64,
    pub reseeds: u64,
    pub timestamp_regressions: u64,
    pub sequence_present: bool,
    pub sequence_regressions: u64,
    pub first_ts_ms: Option<i64>,
    pub last_ts_ms: Option<i64>,
    pub deterministic: bool,
    pub state_sha256: String,
    pub engine_events: u64,
    pub receive_timestamp_present: bool,
    pub gaps: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct L2Outcome {
    pub status: String,
    pub market_id: String,
    pub question: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub period_start_ms: Option<i64>,
    pub period_end_ms: Option<i64>,
    pub coalesce: bool,
    pub quoted_rows: Option<i64>,
    pub source_bytes: u64,
    pub source_sha256: Option<String>,
    pub normalized_bytes: u64,
    pub normalized_sha256: Option<String>,
    pub rows: u64,
    pub fields_absent: Vec<String>,
    pub error: Option<String>,
    pub replay: Option<ReplayReport>,
}

#[derive(Clone, Debug)]
struct NormRow {
    archive_ordinal: i64,
    event_type: Option<String>,
    exchange_ts_ms: Option<i64>,
    receive_ts_ms: Option<i64>,
    condition_id: Option<String>,
    token_id: Option<String>,
    price_raw: Option<String>,
    size_raw: Option<String>,
    side: Option<String>,
    sequence: Option<i64>,
    trade_id: Option<String>,
    is_reseed: Option<bool>,
    bids_json: Option<String>,
    asks_json: Option<String>,
    source_sha256: String,
}

#[async_trait]
pub trait L2Source: Send {
    async fn get_json(&mut self, path: &str, query: &[(&str, String)]) -> Result<Value, String>;
    async fn download_market(
        &mut self,
        market_id: &str,
        coalesce: bool,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String>;
}

pub struct MarketlensHttp {
    base: String,
    key: String,
    client: reqwest::Client,
}

impl std::fmt::Debug for MarketlensHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarketlensHttp")
            .field("base", &self.base)
            .field("key", &"redacted")
            .finish()
    }
}

impl MarketlensHttp {
    pub fn open(base: &str, key: &str) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|err| err.to_string())?;
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            key: key.to_string(),
            client,
        })
    }

    fn redact(&self, message: String) -> String {
        if self.key.is_empty() {
            message
        } else {
            message.replace(&self.key, "[redacted]")
        }
    }

    async fn send(
        &self,
        path: &str,
        query: &[(&str, String)],
        auth: bool,
    ) -> Result<reqwest::Response, String> {
        let url = format!("{}{}", self.base, path);
        for attempt in 1..=5 {
            let mut request = self.client.get(&url);
            if auth {
                if self.key.is_empty() {
                    return Err("not_configured".into());
                }
                request = request.header("authorization", format!("Bearer {}", self.key));
            }
            for (name, value) in query {
                request = request.query(&[(name, value)]);
            }
            match request.send().await {
                Err(err) if err.is_timeout() || err.is_connect() => {
                    if attempt == 5 {
                        return Err(self.redact(format!("incomplete: transport {err}")));
                    }
                    tokio::time::sleep(Duration::from_millis(200 * attempt)).await;
                }
                Err(err) => return Err(self.redact(format!("incomplete: transport {err}"))),
                Ok(response) => {
                    let status = response.status();
                    if status.as_u16() == 429 || status.as_u16() == 503 {
                        let wait = retry_after(response.headers());
                        let _ = response.bytes().await;
                        if attempt == 5 {
                            return Err("incomplete: rate limit retries exhausted".into());
                        }
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    return Ok(response);
                }
            }
        }
        Err("incomplete: retries exhausted".into())
    }
}

#[async_trait]
impl L2Source for MarketlensHttp {
    async fn get_json(&mut self, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
        let response = self.send(path, query, true).await?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err("unauthorized".into());
        }
        if status.as_u16() == 404
            || status.as_u16() == 410
            || status.as_u16() == 402
            || status.as_u16() == 403
            || status.as_u16() == 409
        {
            let body = response.text().await.unwrap_or_default();
            return Err(self.redact(format!("unavailable: {status} {}", clip(&body))));
        }
        if !status.is_success() {
            return Err(self.redact(format!("incomplete: http {status}")));
        }
        response
            .json()
            .await
            .map_err(|err| self.redact(format!("incomplete: json {err}")))
    }

    async fn download_market(
        &mut self,
        market_id: &str,
        coalesce: bool,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        if !safe_id(market_id) {
            return Err("unavailable: market id".into());
        }
        let mut query = Vec::new();
        if coalesce {
            query.push(("coalesce", "true".to_string()));
        }
        let response = self
            .send(&format!("/markets/{market_id}/export"), &query, true)
            .await?;
        let status = response.status();
        let next = if status.as_u16() == 301 || status.as_u16() == 302 {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if location.is_empty() {
                return Err("incomplete: redirect without location".into());
            }
            self.client
                .get(location)
                .send()
                .await
                .map_err(|err| self.redact(format!("incomplete: presigned {err}")))?
        } else if status.as_u16() == 401 {
            return Err("unauthorized".into());
        } else if status.is_success() {
            response
        } else if status.as_u16() == 404
            || status.as_u16() == 409
            || status.as_u16() == 402
            || status.as_u16() == 403
        {
            let body = response.text().await.unwrap_or_default();
            return Err(self.redact(format!("unavailable: {status} {}", clip(&body))));
        } else {
            return Err(format!("incomplete: http {status}"));
        };
        if !next.status().is_success() {
            return Err(format!("incomplete: http {}", next.status()));
        }
        let expected = next.content_length();
        if expected.is_some_and(|n| n > max_bytes) {
            return Err("incomplete: exceeds max_bytes".into());
        }
        let bytes = next
            .bytes()
            .await
            .map_err(|err| self.redact(format!("incomplete: body {err}")))?;
        if bytes.len() as u64 > max_bytes {
            return Err("incomplete: exceeds max_bytes".into());
        }
        if expected.is_some_and(|n| n != bytes.len() as u64) {
            return Err("incomplete: content length mismatch".into());
        }
        Ok(bytes.to_vec())
    }
}

pub struct ScriptedL2 {
    pub json: Vec<Result<Value, String>>,
    pub files: Vec<Result<Vec<u8>, String>>,
    pub json_calls: u32,
    pub file_calls: u32,
}

#[async_trait]
impl L2Source for ScriptedL2 {
    async fn get_json(&mut self, _path: &str, _query: &[(&str, String)]) -> Result<Value, String> {
        self.json_calls += 1;
        self.json
            .pop()
            .unwrap_or_else(|| Err("incomplete: no scripted json".into()))
    }

    async fn download_market(
        &mut self,
        _market_id: &str,
        _coalesce: bool,
        _max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        self.file_calls += 1;
        self.files
            .pop()
            .unwrap_or_else(|| Err("incomplete: no scripted file".into()))
    }
}

pub async fn key_status(source: &mut dyn L2Source) -> String {
    match source
        .get_json(
            "/markets",
            &[
                ("limit", "1".to_string()),
                ("platform", "polymarket".to_string()),
            ],
        )
        .await
    {
        Ok(_) => "configured".into(),
        Err(err) if err == "not_configured" => "missing".into(),
        Err(err) if err == "unauthorized" => "rejected".into(),
        Err(err) => err,
    }
}

pub async fn dry_run(source: &mut dyn L2Source, request: &DryRequest) -> Result<DryRun, String> {
    if !safe_id(&request.series_id) || request.before_ms <= request.after_ms {
        return Ok(refused_dry(request, "unavailable window"));
    }
    let query = vec![
        ("after", request.after_ms.to_string()),
        ("before", request.before_ms.to_string()),
        ("dry_run", "true".to_string()),
        (
            "coalesce",
            if request.coalesce { "true" } else { "false" }.to_string(),
        ),
    ];
    let body = source
        .get_json(&format!("/series/{}/export", request.series_id), &query)
        .await?;
    Ok(parse_dry_run(request, &body))
}

pub async fn archive_market(source: &mut dyn L2Source, request: &FetchRequest) -> L2Outcome {
    if !safe_id(&request.market_id) {
        return failed(request, "unavailable", "market id");
    }
    let dir = dataset_dir(request);
    if let Some(done) = cached_complete(&dir) {
        return done;
    }
    let quoted = match request.quoted_rows {
        Some(rows) if rows >= 0 && rows <= request.max_rows => rows,
        Some(rows) => {
            return failed(
                request,
                "unavailable",
                &format!("quote {rows} exceeds max_rows {}", request.max_rows),
            )
        }
        None => return failed(request, "unavailable", "download requires a dry-run quote"),
    };
    let meta = match source
        .get_json(&format!("/markets/{}", request.market_id), &[])
        .await
    {
        Ok(body) => parse_market(&request.market_id, &body),
        Err(err)
            if err.starts_with("unavailable")
                || err == "unauthorized"
                || err == "not_configured" =>
        {
            return failed(
                request,
                if err == "unauthorized" || err == "not_configured" {
                    "unavailable"
                } else {
                    "unavailable"
                },
                &err,
            );
        }
        Err(err) => return failed(request, "incomplete", &err),
    };
    let bytes = match source
        .download_market(&request.market_id, request.coalesce, request.max_bytes)
        .await
    {
        Ok(bytes) => bytes,
        Err(err)
            if err.starts_with("unavailable")
                || err == "unauthorized"
                || err == "not_configured" =>
        {
            return failed(request, "unavailable", &err);
        }
        Err(err) => return failed(request, "incomplete", &err),
    };
    finish_archive(request, &meta, &bytes, Some(quoted))
}

pub fn ingest_local(path: &Path, request: &FetchRequest, meta: &MarketMeta) -> L2Outcome {
    if !safe_id(&request.market_id) {
        return failed(request, "unavailable", "market id");
    }
    let dir = dataset_dir(request);
    if let Some(done) = cached_complete(&dir) {
        return done;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => return failed(request, "unavailable", &err.to_string()),
    };
    if bytes.len() as u64 > request.max_bytes {
        return failed(request, "unavailable", "local file exceeds max_bytes");
    }
    finish_archive(request, meta, &bytes, request.quoted_rows)
}

pub fn replay_file(path: &Path) -> Result<ReplayReport, String> {
    let rows = read_normalized(path)?;
    Ok(replay_rows(&rows))
}

fn finish_archive(
    request: &FetchRequest,
    meta: &MarketMeta,
    bytes: &[u8],
    quoted: Option<i64>,
) -> L2Outcome {
    let dir = dataset_dir(request);
    if let Err(err) = fs::create_dir_all(&dir) {
        return failed(request, "incomplete", &err.to_string());
    }
    let source_path = dir.join(SOURCE_NAME);
    if let Err(err) = atomic_write(&source_path, bytes) {
        return failed(request, "incomplete", &err);
    }
    let source_sha = sha256_hex(bytes);
    let (normalized, absent) = match normalize_source(bytes, meta, &source_sha) {
        Ok(pair) => pair,
        Err(err) => return failed(request, "partial", &err),
    };
    let normalized_bytes = match write_normalized(&dir.join(NORMALIZED_NAME), &normalized) {
        Ok(bytes) => bytes,
        Err(err) => return failed(request, "incomplete", &err),
    };
    let replay = replay_rows(&normalized);
    let mut outcome = L2Outcome {
        status: if replay.snapshot_mismatches == 0
            && replay.deltas_before_snapshot == 0
            && replay.omitted_between_snapshots == 0
            && replay.reseeds == 0
        {
            "complete"
        } else {
            "partial"
        }
        .into(),
        market_id: request.market_id.clone(),
        question: meta.question.clone(),
        condition_id: meta.condition_id.clone(),
        token_id: meta.token_id.clone(),
        period_start_ms: replay.first_ts_ms,
        period_end_ms: replay.last_ts_ms,
        coalesce: request.coalesce,
        quoted_rows: quoted,
        source_bytes: bytes.len() as u64,
        source_sha256: Some(source_sha),
        normalized_bytes: normalized_bytes.len() as u64,
        normalized_sha256: Some(sha256_hex(&normalized_bytes)),
        rows: normalized.len() as u64,
        fields_absent: absent,
        error: None,
        replay: Some(replay),
    };
    if outcome.rows == 0 {
        outcome.status = "complete".into();
    }
    if let Err(err) = atomic_write(
        &dir.join(MANIFEST_NAME),
        serde_json::to_string_pretty(&outcome)
            .unwrap_or_else(|_| "{}".into())
            .as_bytes(),
    ) {
        outcome.status = "incomplete".into();
        outcome.error = Some(err);
    }
    outcome
}

pub fn parse_market(market_id: &str, body: &Value) -> MarketMeta {
    let outcomes = body.get("outcomes").and_then(|v| v.as_array());
    let yes = outcomes.and_then(|rows| {
        rows.iter().find(|row| {
            row.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .eq_ignore_ascii_case("yes")
        })
    });
    let winner_name = body.get("winning_outcome").and_then(|v| v.as_str());
    let winner = winner_name.and_then(|name| {
        outcomes.and_then(|rows| {
            rows.iter()
                .find(|row| row.get("name").and_then(|v| v.as_str()) == Some(name))
        })
    });
    MarketMeta {
        market_id: market_id.to_string(),
        question: body
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        condition_id: body
            .get("platform_market_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        token_id: yes
            .and_then(|row| row.get("platform_token_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        winner_token: winner
            .and_then(|row| row.get("platform_token_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        winning_outcome: winner_name.map(str::to_string),
        resolved_at_ms: json_i64(body.get("resolved_at")),
        open_time_ms: json_i64(body.get("open_time")),
        close_time_ms: json_i64(body.get("close_time")),
        tick_size_raw: body
            .get("tick_size")
            .map(number_literal)
            .filter(|s| !s.is_empty()),
    }
}

fn parse_dry_run(request: &DryRequest, body: &Value) -> DryRun {
    let ready = body
        .get("ready")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let market_id = row.get("market_id").and_then(|v| v.as_str())?.to_string();
                    if !safe_id(&market_id) {
                        return None;
                    }
                    let events = json_i64(row.get("events")).unwrap_or(0);
                    let rows_n = json_i64(row.get("rows")).unwrap_or(events);
                    Some(ReadyQuote {
                        market_id,
                        rows: rows_n,
                        events,
                        url_present: row.get("url").and_then(|v| v.as_str()).is_some(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let smallest = ready.iter().min_by_key(|row| row.rows).cloned();
    let (download_allowed, reason) = match &smallest {
        None => (false, "no ready market in the quoted window".to_string()),
        Some(row) if row.url_present => (
            false,
            "dry-run returned a download url; nothing was fetched".to_string(),
        ),
        Some(row) if row.rows > request.max_rows => (
            false,
            format!(
                "smallest market has {} rows, above {}",
                row.rows, request.max_rows
            ),
        ),
        Some(_) => (true, "quote is within the row cap".to_string()),
    };
    DryRun {
        series_id: request.series_id.clone(),
        after_ms: request.after_ms,
        before_ms: request.before_ms,
        coalesce: request.coalesce,
        rows_charged: json_i64(body.get("rows_charged")).unwrap_or(0),
        pending: body
            .get("pending")
            .and_then(|v| v.as_array())
            .map(|v| v.len())
            .unwrap_or(0),
        outside_window: body
            .get("outside_window")
            .and_then(|v| v.as_array())
            .map(|v| v.len())
            .unwrap_or(0),
        ready,
        smallest,
        download_allowed,
        reason,
        coverage: body.get("coverage").cloned(),
    }
}

fn refused_dry(request: &DryRequest, reason: &str) -> DryRun {
    DryRun {
        series_id: request.series_id.clone(),
        after_ms: request.after_ms,
        before_ms: request.before_ms,
        coalesce: request.coalesce,
        rows_charged: 0,
        ready: Vec::new(),
        pending: 0,
        outside_window: 0,
        smallest: None,
        download_allowed: false,
        reason: reason.into(),
        coverage: None,
    }
}

fn normalize_source(
    bytes: &[u8],
    meta: &MarketMeta,
    source_sha: &str,
) -> Result<(Vec<NormRow>, Vec<String>), String> {
    let cursor = axum::body::Bytes::from(bytes.to_vec());
    let builder =
        ParquetRecordBatchReaderBuilder::try_new(cursor).map_err(|err| err.to_string())?;
    let schema = builder.schema().clone();
    let names = schema
        .fields()
        .iter()
        .map(|f| f.name().as_str())
        .collect::<Vec<_>>();
    let reader = builder.build().map_err(|err| err.to_string())?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let n = batch.num_rows();
        let event_type = optional_strings(&batch, &["event_type", "type"])?;
        let exchange = optional_i64(&batch, &["t", "timestamp", "exchange_ts_ms"])?;
        let receive = optional_i64(&batch, &["receive_ts_ms", "local_timestamp", "received_at"])?;
        let condition = optional_strings(&batch, &["condition_id"])?;
        let token = optional_strings(&batch, &["token_id"])?;
        let price = optional_numbers(&batch, &["price"])?;
        let size = optional_numbers(&batch, &["size"])?;
        let side = optional_strings(&batch, &["side"])?;
        let sequence = optional_i64(&batch, &["sequence", "seq"])?;
        let trade_id = optional_strings(&batch, &["trade_id", "id"])?;
        let reseed = optional_bool(&batch, &["is_reseed"])?;
        let bids = optional_strings(&batch, &["bids"])?;
        let asks = optional_strings(&batch, &["asks"])?;
        for i in 0..n {
            rows.push(NormRow {
                archive_ordinal: rows.len() as i64,
                event_type: event_type.as_ref().and_then(|c| c[i].clone()),
                exchange_ts_ms: exchange.as_ref().and_then(|c| c[i]),
                receive_ts_ms: receive.as_ref().and_then(|c| c[i]),
                condition_id: condition
                    .as_ref()
                    .and_then(|c| c[i].clone())
                    .or_else(|| meta.condition_id.clone()),
                token_id: token
                    .as_ref()
                    .and_then(|c| c[i].clone())
                    .or_else(|| meta.token_id.clone()),
                price_raw: price.as_ref().and_then(|c| c[i].clone()),
                size_raw: size.as_ref().and_then(|c| c[i].clone()),
                side: side.as_ref().and_then(|c| c[i].clone()),
                sequence: sequence.as_ref().and_then(|c| c[i]),
                trade_id: trade_id
                    .as_ref()
                    .and_then(|c| c[i].clone())
                    .filter(|s| !s.is_empty()),
                is_reseed: reseed.as_ref().and_then(|c| c[i]),
                bids_json: bids.as_ref().and_then(|c| c[i].clone()),
                asks_json: asks.as_ref().and_then(|c| c[i].clone()),
                source_sha256: source_sha.to_string(),
            });
        }
    }
    let mut absent = Vec::new();
    let has = |aliases: &[&str]| names.iter().any(|name| aliases.contains(name));
    if !has(&["receive_ts_ms", "local_timestamp", "received_at"]) {
        absent.push("receive_ts_ms".into());
    }
    if !has(&["sequence", "seq"]) {
        absent.push("sequence".into());
    }
    if !has(&["condition_id"]) {
        absent.push("condition_id".into());
    }
    if !has(&["token_id"]) {
        absent.push("token_id".into());
    }
    Ok((rows, absent))
}

fn replay_rows(rows: &[NormRow]) -> ReplayReport {
    let once = replay_once(rows);
    let twice = replay_once(rows);
    let mut report = once;
    report.deterministic = report.state_sha256 == twice.state_sha256;
    report.engine_events = engine_events_from(rows, &MarketMeta::default()).len() as u64;
    report.receive_timestamp_present = rows.iter().any(|r| r.receive_ts_ms.is_some());
    report
}

fn replay_once(rows: &[NormRow]) -> ReplayReport {
    let mut book = Book::default();
    let mut have_book = false;
    let mut dirty = false;
    let mut report = ReplayReport {
        events: rows.len() as u64,
        snapshots: 0,
        deltas: 0,
        trades: 0,
        tick_size_changes: 0,
        resolutions: 0,
        snapshot_checks: 0,
        snapshot_matches: 0,
        snapshot_mismatches: 0,
        omitted_between_snapshots: 0,
        mismatch_ordinals: Vec::new(),
        deltas_before_snapshot: 0,
        reseeds: 0,
        timestamp_regressions: 0,
        sequence_present: rows.iter().any(|r| r.sequence.is_some()),
        sequence_regressions: 0,
        first_ts_ms: None,
        last_ts_ms: None,
        deterministic: true,
        state_sha256: String::new(),
        engine_events: 0,
        receive_timestamp_present: false,
        gaps: Vec::new(),
    };
    let mut previous_ts: Option<i64> = None;
    let mut previous_seq: Option<i64> = None;
    let mut hasher = Sha256::new();
    for row in rows {
        if let Some(ts) = row.exchange_ts_ms {
            if report.first_ts_ms.is_none() {
                report.first_ts_ms = Some(ts);
            }
            if previous_ts.is_some_and(|prev| ts < prev) {
                report.timestamp_regressions += 1;
                push_gap(
                    &mut report,
                    format!("timestamp regression at {}", row.archive_ordinal),
                );
            }
            previous_ts = Some(ts);
            report.last_ts_ms = Some(ts);
        }
        if let Some(seq) = row.sequence {
            if previous_seq.is_some_and(|prev| seq < prev) {
                report.sequence_regressions += 1;
                push_gap(
                    &mut report,
                    format!("sequence regression at {}", row.archive_ordinal),
                );
            }
            previous_seq = Some(seq);
        }
        let kind = row.event_type.as_deref().unwrap_or("").to_ascii_lowercase();
        match kind.as_str() {
            "snapshot" => {
                report.snapshots += 1;
                if row.is_reseed == Some(true) {
                    report.reseeds += 1;
                    push_gap(
                        &mut report,
                        format!("reseed snapshot at {}", row.archive_ordinal),
                    );
                }
                match levels_of(row.bids_json.as_deref(), row.asks_json.as_deref()) {
                    Ok((bids, asks)) => {
                        let same = book.bids == bids && book.asks == asks;
                        if have_book && row.is_reseed != Some(true) {
                            report.snapshot_checks += 1;
                            if same {
                                report.snapshot_matches += 1;
                            } else if dirty {
                                report.snapshot_mismatches += 1;
                                if report.mismatch_ordinals.len() < 10 {
                                    report.mismatch_ordinals.push(row.archive_ordinal);
                                }
                                push_gap(
                                    &mut report,
                                    format!("snapshot mismatch at {}", row.archive_ordinal),
                                );
                            } else {
                                report.omitted_between_snapshots += 1;
                                push_gap(
                                    &mut report,
                                    format!(
                                        "snapshot replaced without a delta at {}",
                                        row.archive_ordinal
                                    ),
                                );
                            }
                        }
                        book.bids = bids;
                        book.asks = asks;
                        have_book = true;
                        dirty = false;
                        hasher.update(book.canonical());
                    }
                    Err(err) => push_gap(
                        &mut report,
                        format!("snapshot parse {err} at {}", row.archive_ordinal),
                    ),
                }
            }
            "delta" | "price_change" => {
                report.deltas += 1;
                if !have_book {
                    report.deltas_before_snapshot += 1;
                    push_gap(
                        &mut report,
                        format!("delta before snapshot at {}", row.archive_ordinal),
                    );
                    continue;
                }
                if let Some(level) = delta_of(row) {
                    apply_delta(&mut book, level.0, level.1, level.2);
                    dirty = true;
                } else {
                    push_gap(
                        &mut report,
                        format!(
                            "delta missing price size or side at {}",
                            row.archive_ordinal
                        ),
                    );
                }
            }
            "trade" => report.trades += 1,
            "tick_size" | "tick_size_change" => report.tick_size_changes += 1,
            "resolution" | "resolved" | "market_resolved" => report.resolutions += 1,
            _ => push_gap(
                &mut report,
                format!("unknown event at {}", row.archive_ordinal),
            ),
        }
    }
    report.state_sha256 = hex::encode(hasher.finalize());
    report
}

pub fn prepare_engine_events(path: &Path, meta: &MarketMeta) -> Result<Vec<Event>, String> {
    Ok(engine_events_from(&read_normalized(path)?, meta))
}

fn engine_events_from(rows: &[NormRow], meta: &MarketMeta) -> Vec<Event> {
    let mut events = Vec::new();
    for row in rows {
        let Some(ts) = row.exchange_ts_ms else {
            continue;
        };
        let Ok(seq) = u32::try_from(row.archive_ordinal) else {
            continue;
        };
        // The export is YES-centric. A missing platform token id stays null in Parquet;
        // the engine event uses the label "yes" and does not treat it as an exchange token id.
        let token = row
            .token_id
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "yes".into());
        let kind_name = row.event_type.as_deref().unwrap_or("");
        let kind = match kind_name.to_ascii_lowercase().as_str() {
            "snapshot" => {
                let Ok((bids, asks)) =
                    levels_of(row.bids_json.as_deref(), row.asks_json.as_deref())
                else {
                    continue;
                };
                EventKind::Snapshot {
                    token,
                    bids: to_levels(&bids),
                    asks: to_levels(&asks),
                }
            }
            "delta" | "price_change" => {
                let Some((side_bid, price, size)) = delta_of(row) else {
                    continue;
                };
                EventKind::Delta {
                    token,
                    side_bid,
                    price,
                    size,
                }
            }
            "trade" => {
                let Some(trade_id) = row.trade_id.clone() else {
                    continue;
                };
                let Some(price) = row
                    .price_raw
                    .as_deref()
                    .and_then(|v| Decimal::from_str_exact_loose(v))
                else {
                    continue;
                };
                let Some(size) = row
                    .size_raw
                    .as_deref()
                    .and_then(|v| Decimal::from_str_exact_loose(v))
                else {
                    continue;
                };
                EventKind::TradePrint {
                    trade_id,
                    token,
                    mirror_id: None,
                    price,
                    size,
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
    let winner = meta
        .winner_token
        .clone()
        .or_else(|| match meta.winning_outcome.as_deref() {
            Some(name) if name.eq_ignore_ascii_case("yes") => Some("yes".into()),
            Some(name) if name.eq_ignore_ascii_case("no") => Some("no".into()),
            _ => None,
        });
    if let (Some(ts), Some(winner)) = (meta.resolved_at_ms, winner) {
        if let Some(market) = meta
            .condition_id
            .clone()
            .or_else(|| Some(meta.market_id.clone()))
        {
            let seq = events.last().map(|e| e.seq.saturating_add(1)).unwrap_or(0);
            events.push(Event {
                seq,
                ts_ms: ts,
                kind: EventKind::Resolved {
                    market,
                    winner_token: winner,
                },
            });
        }
    }
    events
}

trait LooseDecimal {
    fn from_str_exact_loose(raw: &str) -> Option<Decimal>;
}

impl LooseDecimal for Decimal {
    fn from_str_exact_loose(raw: &str) -> Option<Decimal> {
        Decimal::from_str(raw).ok().map(|d| d.normalize())
    }
}

use std::str::FromStr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Book {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
}

impl Book {
    fn canonical(&self) -> String {
        let side = |name: &str, levels: &BTreeMap<Decimal, Decimal>| {
            levels
                .iter()
                .map(|(p, s)| format!("{name}:{p}:{s}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        format!("{}|{}", side("b", &self.bids), side("a", &self.asks))
    }
}

fn levels_of(
    bids: Option<&str>,
    asks: Option<&str>,
) -> Result<(BTreeMap<Decimal, Decimal>, BTreeMap<Decimal, Decimal>), String> {
    Ok((
        parse_levels(bids.unwrap_or("[]"))?,
        parse_levels(asks.unwrap_or("[]"))?,
    ))
}

fn parse_levels(text: &str) -> Result<BTreeMap<Decimal, Decimal>, String> {
    let value: Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
    let rows = value
        .as_array()
        .ok_or_else(|| "levels are not an array".to_string())?;
    let mut map = BTreeMap::new();
    for row in rows {
        let price = Decimal::from_str(&number_literal(row.get("price").unwrap_or(&Value::Null)))
            .map_err(|err| err.to_string())?
            .normalize();
        let size = Decimal::from_str(&number_literal(row.get("size").unwrap_or(&Value::Null)))
            .map_err(|err| err.to_string())?
            .normalize();
        if size.is_zero() {
            map.remove(&price);
        } else {
            map.insert(price, size);
        }
    }
    Ok(map)
}

fn delta_of(row: &NormRow) -> Option<(bool, Decimal, Decimal)> {
    let side = row.side.as_deref()?.to_ascii_uppercase();
    let side_bid = match side.as_str() {
        "BUY" | "BID" => true,
        "SELL" | "ASK" => false,
        _ => return None,
    };
    let price = Decimal::from_str(row.price_raw.as_deref()?)
        .ok()?
        .normalize();
    let size = Decimal::from_str(row.size_raw.as_deref()?)
        .ok()?
        .normalize();
    Some((side_bid, price, size))
}

fn apply_delta(book: &mut Book, side_bid: bool, price: Decimal, size: Decimal) {
    let levels = if side_bid {
        &mut book.bids
    } else {
        &mut book.asks
    };
    if size.is_zero() {
        levels.remove(&price);
    } else {
        levels.insert(price, size);
    }
}

fn to_levels(map: &BTreeMap<Decimal, Decimal>) -> Vec<Level> {
    map.iter()
        .map(|(price, size)| Level {
            price: *price,
            size: *size,
        })
        .collect()
}

fn push_gap(report: &mut ReplayReport, gap: String) {
    if report.gaps.len() < 20 {
        report.gaps.push(gap);
    }
}

fn cached_complete(dir: &Path) -> Option<L2Outcome> {
    let text = fs::read_to_string(dir.join(MANIFEST_NAME)).ok()?;
    let outcome: L2Outcome = serde_json::from_str(&text).ok()?;
    if outcome.status != "complete" && outcome.status != "partial" {
        return None;
    }
    let bytes = fs::read(dir.join(SOURCE_NAME)).ok()?;
    if Some(sha256_hex(&bytes)) != outcome.source_sha256 {
        return None;
    }
    Some(outcome)
}

fn dataset_dir(request: &FetchRequest) -> PathBuf {
    request
        .cache_dir
        .join("v1")
        .join("provider=marketlens")
        .join("dataset=l2")
        .join(format!("market={}", request.market_id))
        .join(format!("coalesce={}", if request.coalesce { 1 } else { 0 }))
}

fn failed(request: &FetchRequest, status: &str, error: &str) -> L2Outcome {
    L2Outcome {
        status: status.into(),
        market_id: request.market_id.clone(),
        question: None,
        condition_id: None,
        token_id: None,
        period_start_ms: None,
        period_end_ms: None,
        coalesce: request.coalesce,
        quoted_rows: request.quoted_rows,
        source_bytes: 0,
        source_sha256: None,
        normalized_bytes: 0,
        normalized_sha256: None,
        rows: 0,
        fields_absent: Vec::new(),
        error: Some(error.to_string()),
        replay: None,
    }
}

fn write_normalized(path: &Path, rows: &[NormRow]) -> Result<Vec<u8>, String> {
    let schema = normalized_schema();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(
                rows.iter().map(|r| r.archive_ordinal).collect::<Vec<_>>(),
            )),
            opt_strings(rows.iter().map(|r| r.event_type.clone()).collect()),
            opt_i64(rows.iter().map(|r| r.exchange_ts_ms).collect()),
            opt_i64(rows.iter().map(|r| r.receive_ts_ms).collect()),
            opt_strings(rows.iter().map(|r| r.condition_id.clone()).collect()),
            opt_strings(rows.iter().map(|r| r.token_id.clone()).collect()),
            opt_strings(rows.iter().map(|r| r.price_raw.clone()).collect()),
            opt_strings(rows.iter().map(|r| r.size_raw.clone()).collect()),
            opt_strings(rows.iter().map(|r| r.side.clone()).collect()),
            opt_i64(rows.iter().map(|r| r.sequence).collect()),
            opt_strings(rows.iter().map(|r| r.trade_id.clone()).collect()),
            Arc::new(BooleanArray::from(
                rows.iter().map(|r| r.is_reseed).collect::<Vec<_>>(),
            )),
            opt_strings(rows.iter().map(|r| r.bids_json.clone()).collect()),
            opt_strings(rows.iter().map(|r| r.asks_json.clone()).collect()),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|r| r.source_sha256.clone())
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .map_err(|err| err.to_string())?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer =
        ArrowWriter::try_new(&mut cursor, schema, Some(props)).map_err(|err| err.to_string())?;
    writer.write(&batch).map_err(|err| err.to_string())?;
    writer.close().map_err(|err| err.to_string())?;
    let bytes = cursor.into_inner();
    atomic_write(path, &bytes)?;
    Ok(bytes)
}

fn normalized_schema() -> std::sync::Arc<Schema> {
    let field = |name: &str, ty: DataType, nullable: bool| Field::new(name, ty, nullable);
    std::sync::Arc::new(Schema::new(vec![
        field("archive_ordinal", DataType::Int64, false),
        field("event_type", DataType::Utf8, true),
        field("exchange_ts_ms", DataType::Int64, true),
        field("receive_ts_ms", DataType::Int64, true),
        field("condition_id", DataType::Utf8, true),
        field("token_id", DataType::Utf8, true),
        field("price_raw", DataType::Utf8, true),
        field("size_raw", DataType::Utf8, true),
        field("side", DataType::Utf8, true),
        field("sequence", DataType::Int64, true),
        field("trade_id", DataType::Utf8, true),
        field("is_reseed", DataType::Boolean, true),
        field("bids_json", DataType::Utf8, true),
        field("asks_json", DataType::Utf8, true),
        field("source_file_sha256", DataType::Utf8, false),
    ]))
}

fn read_normalized(path: &Path) -> Result<Vec<NormRow>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    let reader = builder.build().map_err(|err| err.to_string())?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let n = batch.num_rows();
        let ordinal = required_i64(&batch, "archive_ordinal")?;
        let event_type = optional_strings(&batch, &["event_type"])?;
        let exchange = optional_i64(&batch, &["exchange_ts_ms"])?;
        let receive = optional_i64(&batch, &["receive_ts_ms"])?;
        let condition = optional_strings(&batch, &["condition_id"])?;
        let token = optional_strings(&batch, &["token_id"])?;
        let price = optional_strings(&batch, &["price_raw"])?;
        let size = optional_strings(&batch, &["size_raw"])?;
        let side = optional_strings(&batch, &["side"])?;
        let sequence = optional_i64(&batch, &["sequence"])?;
        let trade_id = optional_strings(&batch, &["trade_id"])?;
        let reseed = optional_bool(&batch, &["is_reseed"])?;
        let bids = optional_strings(&batch, &["bids_json"])?;
        let asks = optional_strings(&batch, &["asks_json"])?;
        let sha = required_strings(&batch, "source_file_sha256")?;
        for i in 0..n {
            rows.push(NormRow {
                archive_ordinal: ordinal[i],
                event_type: event_type.as_ref().and_then(|c| c[i].clone()),
                exchange_ts_ms: exchange.as_ref().and_then(|c| c[i]),
                receive_ts_ms: receive.as_ref().and_then(|c| c[i]),
                condition_id: condition.as_ref().and_then(|c| c[i].clone()),
                token_id: token.as_ref().and_then(|c| c[i].clone()),
                price_raw: price.as_ref().and_then(|c| c[i].clone()),
                size_raw: size.as_ref().and_then(|c| c[i].clone()),
                side: side.as_ref().and_then(|c| c[i].clone()),
                sequence: sequence.as_ref().and_then(|c| c[i]),
                trade_id: trade_id.as_ref().and_then(|c| c[i].clone()),
                is_reseed: reseed.as_ref().and_then(|c| c[i]),
                bids_json: bids.as_ref().and_then(|c| c[i].clone()),
                asks_json: asks.as_ref().and_then(|c| c[i].clone()),
                source_sha256: sha[i].clone(),
            });
        }
    }
    Ok(rows)
}

fn optional_strings(
    batch: &RecordBatch,
    names: &[&str],
) -> Result<Option<Vec<Option<String>>>, String> {
    let Some(col) = names.iter().find_map(|n| batch.column_by_name(n)) else {
        return Ok(None);
    };
    Ok(Some(decode_strings(col)?))
}

fn required_strings(batch: &RecordBatch, name: &str) -> Result<Vec<String>, String> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| format!("{name} missing"))?;
    decode_strings(col)?
        .into_iter()
        .map(|v| v.ok_or_else(|| format!("{name} null")))
        .collect()
}

fn decode_strings(col: &dyn Array) -> Result<Vec<Option<String>>, String> {
    if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
        return Ok((0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
            .collect());
    }
    if let Some(a) = col.as_any().downcast_ref::<LargeStringArray>() {
        return Ok((0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
            .collect());
    }
    if let Some(a) = col.as_any().downcast_ref::<DictionaryArray<Int32Type>>() {
        let dict = a
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| "dictionary values".to_string())?;
        let keys = a.keys();
        return Ok((0..a.len())
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    Some(dict.value(keys.value(i) as usize).to_string())
                }
            })
            .collect());
    }
    Err(format!("unsupported string {}", col.data_type()))
}

fn optional_i64(batch: &RecordBatch, names: &[&str]) -> Result<Option<Vec<Option<i64>>>, String> {
    let Some(col) = names.iter().find_map(|n| batch.column_by_name(n)) else {
        return Ok(None);
    };
    Ok(Some(decode_i64(col)?))
}

fn required_i64(batch: &RecordBatch, name: &str) -> Result<Vec<i64>, String> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| format!("{name} missing"))?;
    decode_i64(col)?
        .into_iter()
        .map(|v| v.ok_or_else(|| format!("{name} null")))
        .collect()
}

fn decode_i64(col: &dyn Array) -> Result<Vec<Option<i64>>, String> {
    if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect());
    }
    if let Some(a) = col.as_any().downcast_ref::<Int32Array>() {
        return Ok((0..a.len())
            .map(|i| (!a.is_null(i)).then(|| i64::from(a.value(i))))
            .collect());
    }
    Err(format!("unsupported int {}", col.data_type()))
}

fn optional_numbers(
    batch: &RecordBatch,
    names: &[&str],
) -> Result<Option<Vec<Option<String>>>, String> {
    let Some(col) = names.iter().find_map(|n| batch.column_by_name(n)) else {
        return Ok(None);
    };
    if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
        return Ok(Some(
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
                .collect(),
        ));
    }
    if let Some(a) = col.as_any().downcast_ref::<Float64Array>() {
        return Ok(Some(
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| format!("{}", a.value(i))))
                .collect(),
        ));
    }
    if let Some(a) = col.as_any().downcast_ref::<Float32Array>() {
        return Ok(Some(
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| format!("{}", a.value(i))))
                .collect(),
        ));
    }
    Ok(Some(
        decode_i64(col)?
            .into_iter()
            .map(|v| v.map(|n| n.to_string()))
            .collect(),
    ))
}

fn optional_bool(batch: &RecordBatch, names: &[&str]) -> Result<Option<Vec<Option<bool>>>, String> {
    let Some(col) = names.iter().find_map(|n| batch.column_by_name(n)) else {
        return Ok(None);
    };
    let Some(a) = col.as_any().downcast_ref::<BooleanArray>() else {
        return Err(format!("unsupported bool {}", col.data_type()));
    };
    Ok(Some(
        (0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect(),
    ))
}

fn opt_strings(values: Vec<Option<String>>) -> std::sync::Arc<dyn Array> {
    std::sync::Arc::new(StringArray::from(values))
}

fn opt_i64(values: Vec<Option<i64>>) -> std::sync::Arc<dyn Array> {
    std::sync::Arc::new(Int64Array::from(values))
}

use std::sync::Arc;

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        file.write_all(bytes).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|err| err.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn clip(body: &str) -> String {
    body.chars().take(180).collect()
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    let seconds = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1)
        .min(120);
    Duration::from_secs(seconds)
}

fn json_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.to_string().parse().ok(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn number_literal(value: &Value) -> String {
    match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
fn vendor_bytes(rows: &[VendorRow]) -> Result<Vec<u8>, String> {
    let schema = std::sync::Arc::new(Schema::new(vec![
        Field::new("event_type", DataType::Utf8, false),
        Field::new("t", DataType::Int64, false),
        Field::new("price", DataType::Float64, true),
        Field::new("size", DataType::Float64, true),
        Field::new("side", DataType::Utf8, true),
        Field::new("trade_id", DataType::Utf8, true),
        Field::new("is_reseed", DataType::Boolean, true),
        Field::new("bids", DataType::Utf8, true),
        Field::new("asks", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            std::sync::Arc::new(StringArray::from(
                rows.iter()
                    .map(|r| r.event_type.clone())
                    .collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(Int64Array::from(
                rows.iter().map(|r| r.t).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(Float64Array::from(
                rows.iter().map(|r| r.price).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(Float64Array::from(
                rows.iter().map(|r| r.size).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(StringArray::from(
                rows.iter().map(|r| r.side.clone()).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(StringArray::from(
                rows.iter().map(|r| r.trade_id.clone()).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(BooleanArray::from(
                rows.iter().map(|r| r.is_reseed).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(StringArray::from(
                rows.iter().map(|r| r.bids.clone()).collect::<Vec<_>>(),
            )),
            std::sync::Arc::new(StringArray::from(
                rows.iter().map(|r| r.asks.clone()).collect::<Vec<_>>(),
            )),
        ],
    )
    .map_err(|err| err.to_string())?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer =
        ArrowWriter::try_new(&mut cursor, schema, None).map_err(|err| err.to_string())?;
    writer.write(&batch).map_err(|err| err.to_string())?;
    writer.close().map_err(|err| err.to_string())?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
struct VendorRow {
    event_type: String,
    t: i64,
    price: Option<f64>,
    size: Option<f64>,
    side: Option<String>,
    trade_id: Option<String>,
    is_reseed: Option<bool>,
    bids: Option<String>,
    asks: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta() -> MarketMeta {
        MarketMeta {
            market_id: "m1".into(),
            question: Some("Will it rain?".into()),
            condition_id: Some("0xabc".into()),
            token_id: Some("yes-token".into()),
            winner_token: Some("yes-token".into()),
            resolved_at_ms: Some(1_700_000_000_100),
            ..MarketMeta::default()
        }
    }

    fn sample_rows() -> Vec<VendorRow> {
        vec![
            VendorRow {
                event_type: "snapshot".into(),
                t: 1_700_000_000_000,
                price: None,
                size: None,
                side: None,
                trade_id: None,
                is_reseed: Some(false),
                bids: Some(r#"[{"price":0.62,"size":10}]"#.into()),
                asks: Some(r#"[{"price":0.63,"size":8}]"#.into()),
            },
            VendorRow {
                event_type: "delta".into(),
                t: 1_700_000_000_010,
                price: Some(0.62),
                size: Some(7.0),
                side: Some("BUY".into()),
                trade_id: None,
                is_reseed: None,
                bids: None,
                asks: None,
            },
            VendorRow {
                event_type: "trade".into(),
                t: 1_700_000_000_020,
                price: Some(0.63),
                size: Some(2.0),
                side: Some("SELL".into()),
                trade_id: Some("trade-1".into()),
                is_reseed: None,
                bids: None,
                asks: None,
            },
            VendorRow {
                event_type: "snapshot".into(),
                t: 1_700_000_000_030,
                price: None,
                size: None,
                side: None,
                trade_id: None,
                is_reseed: Some(false),
                bids: Some(r#"[{"price":0.62,"size":7}]"#.into()),
                asks: Some(r#"[{"price":0.63,"size":8}]"#.into()),
            },
        ]
    }

    #[test]
    fn replay_matches_control_snapshot_and_keeps_absent_fields_null() {
        let bytes = vendor_bytes(&sample_rows()).unwrap();
        let (rows, absent) = normalize_source(&bytes, &meta(), "abc").unwrap();
        assert!(absent.contains(&"receive_ts_ms".to_string()));
        assert!(absent.contains(&"sequence".to_string()));
        assert!(rows.iter().all(|r| r.receive_ts_ms.is_none()));
        assert!(rows.iter().all(|r| r.sequence.is_none()));
        assert_eq!(rows[2].trade_id.as_deref(), Some("trade-1"));
        assert_eq!(rows[0].condition_id.as_deref(), Some("0xabc"));
        let report = replay_rows(&rows);
        assert_eq!(report.snapshot_checks, 1);
        assert_eq!(report.snapshot_matches, 1);
        assert_eq!(report.snapshot_mismatches, 0);
        assert_eq!(report.deltas_before_snapshot, 0);
        assert!(report.deterministic);
        assert!(!report.sequence_present);
        assert!(!report.receive_timestamp_present);
        let events = engine_events_from(&rows, &meta());
        assert!(matches!(events[0].kind, EventKind::Snapshot { .. }));
        assert!(matches!(
            events[1].kind,
            EventKind::Delta { side_bid: true, .. }
        ));
        assert!(matches!(
            events.last().unwrap().kind,
            EventKind::Resolved { .. }
        ));
        let again = engine_events_from(&rows, &meta());
        assert_eq!(events, again);
    }

    #[test]
    fn gap_is_detected_and_not_filled() {
        let mut rows = sample_rows();
        rows.remove(1);
        rows[2].bids = Some(r#"[{"price":0.62,"size":7}]"#.into());
        let bytes = vendor_bytes(&rows).unwrap();
        let (normalized, _) = normalize_source(&bytes, &meta(), "abc").unwrap();
        let report = replay_rows(&normalized);
        assert_eq!(report.snapshot_mismatches, 0);
        assert_eq!(report.omitted_between_snapshots, 1);
        assert!(report.gaps.iter().any(|g| g.contains("without a delta")));
        let adopted = levels_of(
            Some(r#"[{"price":0.62,"size":7}]"#),
            Some(r#"[{"price":0.63,"size":8}]"#),
        )
        .unwrap();
        let mut book = Book::default();
        let (bids, asks) = levels_of(
            Some(r#"[{"price":0.62,"size":10}]"#),
            Some(r#"[{"price":0.63,"size":8}]"#),
        )
        .unwrap();
        book.bids = bids;
        book.asks = asks;
        assert_ne!((book.bids, book.asks), adopted);
    }

    #[test]
    fn a_delta_that_misses_the_next_snapshot_is_not_patched() {
        let mut rows = sample_rows();
        rows[1].size = Some(1.0);
        let (normalized, _) =
            normalize_source(&vendor_bytes(&rows).unwrap(), &meta(), "abc").unwrap();
        let report = replay_rows(&normalized);
        assert_eq!(report.snapshot_mismatches, 1);
        assert_eq!(report.omitted_between_snapshots, 0);
    }

    #[test]
    fn delta_before_snapshot_does_not_invent_a_book() {
        let rows = vec![VendorRow {
            event_type: "delta".into(),
            t: 10,
            price: Some(0.5),
            size: Some(3.0),
            side: Some("BUY".into()),
            trade_id: None,
            is_reseed: None,
            bids: None,
            asks: None,
        }];
        let (normalized, _) =
            normalize_source(&vendor_bytes(&rows).unwrap(), &MarketMeta::default(), "abc").unwrap();
        let report = replay_rows(&normalized);
        assert_eq!(report.deltas_before_snapshot, 1);
        assert_eq!(report.snapshots, 0);
        assert_eq!(report.state_sha256, sha256_hex(b""));
    }

    #[tokio::test]
    async fn dry_run_does_not_download_and_refuses_a_large_quote() {
        let mut source = ScriptedL2 {
            json: vec![Ok(
                json!({"ready": [{"market_id": "m-small", "rows": 10, "events": 10}], "rows_charged": 10, "pending": [], "coverage": {"data_start": 1}}),
            )],
            files: vec![Ok(vec![1, 2, 3])],
            json_calls: 0,
            file_calls: 0,
        };
        let request = DryRequest {
            series_id: "btc-up-or-down-5m".into(),
            after_ms: 10,
            before_ms: 20,
            coalesce: false,
            max_rows: 100,
        };
        let quote = dry_run(&mut source, &request).await.unwrap();
        assert!(quote.download_allowed);
        assert_eq!(source.file_calls, 0);
        source.json.push(Ok(json!({"ready": [{"market_id": "m-big", "rows": 900000, "events": 900000, "url": "https://files.example/secret"}], "rows_charged": 900000})));
        let large = dry_run(
            &mut source,
            &DryRequest {
                max_rows: 1000,
                ..request
            },
        )
        .await
        .unwrap();
        assert!(!large.download_allowed);
        assert_eq!(source.file_calls, 0);
    }

    #[tokio::test]
    async fn archive_requires_a_quote_and_reload_does_not_fetch_again() {
        let bytes = vendor_bytes(&sample_rows()).unwrap();
        let dir = std::env::temp_dir().join(format!("pom-l2-{}", uuid::Uuid::new_v4()));
        let request = FetchRequest {
            market_id: "m1".into(),
            cache_dir: dir.clone(),
            coalesce: true,
            max_bytes: 5_000_000,
            quoted_rows: Some(4),
            max_rows: 100,
        };
        let mut source = ScriptedL2 {
            json: vec![Ok(json!({
                "question": "Will it rain?",
                "platform_market_id": "0xabc",
                "tick_size": 0.01,
                "outcomes": [{"name": "Yes", "platform_token_id": "yes-token"}, {"name": "No", "platform_token_id": "no-token"}],
                "winning_outcome": "Yes",
                "resolved_at": 1700000000100i64
            }))],
            files: vec![Ok(bytes)],
            json_calls: 0,
            file_calls: 0,
        };
        let first = archive_market(&mut source, &request).await;
        assert_eq!(first.status, "complete");
        assert_eq!(first.rows, 4);
        assert_eq!(source.file_calls, 1);
        let sha = first.source_sha256.clone();
        let second = archive_market(&mut source, &request).await;
        assert_eq!(second.source_sha256, sha);
        assert_eq!(source.file_calls, 1);
        let stored = fs::read(
            dir.join("v1/provider=marketlens/dataset=l2/market=m1/coalesce=1/source.parquet"),
        )
        .unwrap();
        assert_eq!(sha256_hex(&stored), sha.unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn short_download_stays_incomplete() {
        let mut source = ScriptedL2 {
            json: vec![Ok(json!({"question": "Q", "outcomes": []}))],
            files: vec![Err("incomplete: content length mismatch".into())],
            json_calls: 0,
            file_calls: 0,
        };
        let request = FetchRequest {
            market_id: "m2".into(),
            cache_dir: std::env::temp_dir().join(format!("pom-l2-{}", uuid::Uuid::new_v4())),
            coalesce: false,
            max_bytes: 1000,
            quoted_rows: Some(1),
            max_rows: 10,
        };
        let outcome = archive_market(&mut source, &request).await;
        assert_eq!(outcome.status, "incomplete");
        assert!(outcome.replay.is_none());
    }

    #[tokio::test]
    async fn http_429_then_redirect_downloads_without_sending_the_key() {
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/markets/m1/export"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "0")
                    .set_body_string("slow"),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/markets/m1/export"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/file.parquet", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/file.parquet"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/file.parquet"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"parquet-body".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let mut http = MarketlensHttp::open(&server.uri(), "mk_test_secret").unwrap();
        let bytes = http.download_market("m1", true, 1_000).await.unwrap();
        assert_eq!(bytes, b"parquet-body");
    }
}
