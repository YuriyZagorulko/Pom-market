//! Ordered archive replay.
//!
//! Equal timestamps are not a tie to be dropped. The order is
//! `(exchange_or_receive_ms, receive_ordinal, segment_sha, row_index)`.
//! A later row in that order is not visible to a decision made at an earlier key.
//! GDSM itself runs on Unix seconds: every row in one second is applied first,
//! and `gdsm::step` then sees that second. A quote placed in the second cannot
//! fill on a print from the same second, because `step` fills resting orders
//! before it places new ones.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;

use arrow_array::{Array, Int64Array, StringArray};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use rust_decimal::Decimal;
use serde_json::Value;
use std::str::FromStr;

use crate::clob_capture::parquet::load_part;
use crate::clob_capture::SCHEMA_VERSION as CLOB_SCHEMA;

pub(crate) const ARCHIVE_SCHEMA: &str = "capture-archive-1";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReplayEvent {
    pub ts_ms: i64,
    pub ordinal: i64,
    #[serde(default)]
    pub event_id: String,
    pub segment_sha: String,
    pub row_index: u32,
    pub condition_id: String,
    pub token_id: String,
    pub provider: String,
    pub dataset: String,
    pub kind: ReplayKind,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ReplayKind {
    Book {
        bids: Vec<(Decimal, Decimal)>,
        asks: Vec<(Decimal, Decimal)>,
        tick: Decimal,
    },
    Level {
        bid: bool,
        price: Decimal,
        size: Decimal,
    },
    Trade {
        id: String,
        price: Decimal,
        size: Decimal,
        aggressor_sell: bool,
    },
    Gap {
        reason: String,
    },
    /// The token's CLOB tick changed (`tick_size_change`). Zero means the new value was missing
    /// or not a usable tick: the replay book then has no tick and the engine does not quote it.
    TickSize {
        tick: Decimal,
    },
}

pub fn cmp_events(left: &ReplayEvent, right: &ReplayEvent) -> std::cmp::Ordering {
    left.ts_ms
        .cmp(&right.ts_ms)
        .then(left.ordinal.cmp(&right.ordinal))
        .then(left.segment_sha.cmp(&right.segment_sha))
        .then(left.row_index.cmp(&right.row_index))
}

pub fn sort_events(events: &mut [ReplayEvent]) {
    events.sort_by(cmp_events);
}

pub(crate) fn keep_event(event: &ReplayEvent, filter: &EventFilter) -> bool {
    keep(event, filter)
}

#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub conditions: Vec<String>,
    pub providers: Vec<String>,
}

/// Read one segment in full (legacy helper: tests, tapes and small archives).
///
/// Production replay never calls this — it streams through `MergedReplayEvents` so the
/// archive is never collected into one `Vec`.
pub fn load_segment_events(path: &Path, filter: &EventFilter) -> Result<Vec<ReplayEvent>, String> {
    if path.extension().and_then(|ext| ext.to_str()) != Some("parquet") {
        return Ok(Vec::new());
    }
    let sha = super::segment_stream::segment_identity(path);
    let mut rows = read_parquet(path, &sha)?;
    rows.retain(|event| keep(event, filter));
    sort_events(&mut rows);
    Ok(rows)
}

/// Load every matching event into memory (legacy helper; not the worker path).
pub fn load_events(root: &Path, filter: &EventFilter) -> Result<Vec<ReplayEvent>, String> {
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut events = Vec::new();
    for path in files {
        if path.extension().and_then(|ext| ext.to_str()) != Some("parquet") {
            continue;
        }
        let sha = super::segment_stream::segment_identity(&path);
        let mut rows = read_parquet(&path, &sha)?;
        rows.retain(|event| keep(event, filter));
        events.extend(rows);
    }
    sort_events(&mut events);
    Ok(events)
}

pub fn visible_book(
    events: &[ReplayEvent],
    token: &str,
    at_ms: i64,
) -> (Vec<(Decimal, Decimal)>, Vec<(Decimal, Decimal)>) {
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();
    for event in events {
        if event.ts_ms > at_ms || event.token_id != token {
            continue;
        }
        apply_book(&mut bids, &mut asks, &event.kind);
    }
    (map_levels(&bids, true), map_levels(&asks, false))
}

pub(crate) fn apply_book(
    bids: &mut BTreeMap<Decimal, Decimal>,
    asks: &mut BTreeMap<Decimal, Decimal>,
    kind: &ReplayKind,
) {
    match kind {
        ReplayKind::Book {
            bids: next_bids,
            asks: next_asks,
            ..
        } => {
            bids.clear();
            asks.clear();
            for (price, size) in next_bids {
                if *size > Decimal::ZERO {
                    bids.insert(*price, *size);
                }
            }
            for (price, size) in next_asks {
                if *size > Decimal::ZERO {
                    asks.insert(*price, *size);
                }
            }
        }
        ReplayKind::Level { bid, price, size } => {
            let side = if *bid { &mut *bids } else { &mut *asks };
            if *size <= Decimal::ZERO {
                side.remove(price);
            } else {
                side.insert(*price, *size);
            }
        }
        ReplayKind::Gap { .. } => {
            bids.clear();
            asks.clear();
        }
        ReplayKind::Trade { .. } | ReplayKind::TickSize { .. } => {}
    }
}

fn map_levels(side: &BTreeMap<Decimal, Decimal>, bids: bool) -> Vec<(Decimal, Decimal)> {
    let mut levels: Vec<_> = side.iter().map(|(price, size)| (*price, *size)).collect();
    if bids {
        levels.sort_by(|left, right| right.0.cmp(&left.0));
    } else {
        levels.sort_by(|left, right| left.0.cmp(&right.0));
    }
    levels
}

fn keep(event: &ReplayEvent, filter: &EventFilter) -> bool {
    if filter.from_ms.is_some_and(|from| event.ts_ms < from)
        || filter.to_ms.is_some_and(|to| event.ts_ms > to)
    {
        return false;
    }
    if !filter.conditions.is_empty()
        && !filter.conditions.iter().any(|id| id == &event.condition_id)
        && !(event.condition_id.is_empty()
            && event.token_id.is_empty()
            && matches!(event.kind, ReplayKind::Gap { .. }))
    {
        return false;
    }
    if !filter.providers.is_empty() && !filter.providers.iter().any(|id| id == &event.provider) {
        return false;
    }
    !event.condition_id.is_empty()
        || event.token_id.is_empty() && matches!(event.kind, ReplayKind::Gap { .. })
}

fn read_parquet(path: &Path, sha: &str) -> Result<Vec<ReplayEvent>, String> {
    // Dispatch on the part's own schema. The V1 reader indexes columns with `unwrap()`, so
    // handing it a Capture V2 part panics instead of returning an error; V2 is the only
    // tape new data arrives on, so it is decoded natively.
    match parquet_format_of(path)? {
        ParquetSegmentFormat::Clob => {
            let rows = load_part(path)?;
            Ok(rows
                .into_iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    clob_event(sha, index as u32, row.ordinal, row.received_at_us, row.row)
                })
                .collect())
        }
        ParquetSegmentFormat::CaptureV2 => read_capture_v2(path, sha),
        ParquetSegmentFormat::Archive => read_archive(path, sha),
    }
}

fn parquet_format_of(path: &Path) -> Result<ParquetSegmentFormat, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    Ok(parquet_segment_format(builder.schema()))
}

/// Decode a whole Capture V2 part, a batch at a time, into replay events.
fn read_capture_v2(path: &Path, sha: &str) -> Result<Vec<ReplayEvent>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|err| err.to_string())?
        .build()
        .map_err(|err| err.to_string())?;
    let mut events = Vec::new();
    let mut row = 0u32;
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        events.extend(events_from_v2_batch(&batch, sha, row)?);
        row += batch.num_rows() as u32;
    }
    Ok(events)
}

pub(crate) fn clob_event(
    sha: &str,
    index: u32,
    ordinal: i64,
    received_at_us: i64,
    row: crate::clob_capture::CapturedRow,
) -> Option<ReplayEvent> {
    let ts_ms = row.exchange_ts_ms.unwrap_or(received_at_us / 1000);
    let condition_id = row.condition_id.unwrap_or_default();
    let token_id = row.token_id.unwrap_or_default();
    let kind = match row.event_kind.as_str() {
        "book" => ReplayKind::Book {
            bids: levels(row.bids_json.as_deref().unwrap_or("[]")),
            asks: levels(row.asks_json.as_deref().unwrap_or("[]")),
            tick: decimal(row.tick_size_raw.as_deref().unwrap_or("0.01"))
                .unwrap_or(Decimal::new(1, 2)),
        },
        "price_change" => {
            let price = decimal(row.price_raw.as_deref()?)?;
            let size = decimal(row.size_raw.as_deref()?).unwrap_or(Decimal::ZERO);
            ReplayKind::Level {
                bid: is_bid(row.side.as_deref().unwrap_or("")),
                price,
                size,
            }
        }
        "last_trade_price" => ReplayKind::Trade {
            id: row
                .source_hash
                .clone()
                .unwrap_or_else(|| format!("{sha}:{index}")),
            price: decimal(row.price_raw.as_deref()?)?,
            size: decimal(row.size_raw.as_deref()?)?,
            aggressor_sell: is_sell(row.side.as_deref().unwrap_or("")),
        },
        "gap" => ReplayKind::Gap {
            reason: row.detail_raw.unwrap_or_else(|| "gap".into()),
        },
        _ => return None,
    };
    Some(ReplayEvent {
        ts_ms,
        ordinal,
        event_id: format!("{sha}:{index}"),
        segment_sha: sha.into(),
        row_index: index,
        condition_id,
        token_id,
        provider: "polymarket_clob".into(),
        dataset: "l2_capture".into(),
        kind,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParquetSegmentFormat {
    Clob,
    Archive,
    /// A sealed Capture V2 part (schema `capture-v2.*`). V2 is the only capture
    /// architecture; this format is the one replay reads for new data.
    CaptureV2,
}

pub(crate) fn parquet_segment_format(schema: &arrow_schema::Schema) -> ParquetSegmentFormat {
    let has = |name: &str| schema.field_with_name(name).is_ok();
    if has("connection_session_id") {
        return ParquetSegmentFormat::Clob;
    }
    // A Capture V2 part: the ingest sequence and the receive clock are V2-only columns
    // (V1 wrote `received_at_us`), so no V1 or archive schema can be mistaken for it.
    if has("event_id") && has("ingest_seq") && has("timestamp_received_us") && has("raw_payload") {
        return ParquetSegmentFormat::CaptureV2;
    }
    ParquetSegmentFormat::Archive
}

/// Decode one Capture V2 batch into replay events.
///
/// Row identity is `(segment sha, absolute row index)` and the tie-break ordinal is the
/// V2 `ingest_seq`, so a replay is deterministic across merges and restarts.
pub(crate) fn events_from_v2_batch(
    batch: &arrow_array::RecordBatch,
    sha: &str,
    start_row_index: u32,
) -> Result<Vec<ReplayEvent>, String> {
    let events = capture_v2::replay::events_from_batch(batch)?;
    let mut out = Vec::with_capacity(events.len());
    for (offset, event) in events.into_iter().enumerate() {
        if let Some(mut replay) = super::v2_source::to_replay(&event)? {
            replay.segment_sha = sha.into();
            replay.row_index = start_row_index + offset as u32;
            out.push(replay);
        }
    }
    Ok(out)
}

pub(crate) fn events_from_clob_batch(
    batch: &arrow_array::RecordBatch,
    sha: &str,
    start_row_index: u32,
) -> Result<Vec<ReplayEvent>, String> {
    if let Ok(rows) = decode_clob_stored_batch(batch) {
        let mut events = Vec::new();
        for (offset, row) in rows.into_iter().enumerate() {
            let index = start_row_index + offset as u32;
            if let Some(event) = clob_event(sha, index, row.ordinal, row.received_at_us, row.row) {
                events.push(event);
            }
        }
        return Ok(events);
    }
    Err("clob batch decode failed".into())
}

fn decode_clob_stored_batch(
    batch: &arrow_array::RecordBatch,
) -> Result<Vec<crate::clob_capture::parquet::PartRow>, String> {
    use arrow_array::StringArray;
    let ordinal = batch
        .column_by_name("receive_ordinal")
        .ok_or("missing receive_ordinal")?
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("receive_ordinal type")?;
    let ts = batch
        .column_by_name("exchange_ts_ms")
        .ok_or("missing exchange_ts_ms")?
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("exchange_ts_ms type")?;
    let received = batch
        .column_by_name("received_at_us")
        .ok_or("missing received_at_us")?
        .as_any()
        .downcast_ref::<Int64Array>()
        .ok_or("received_at_us type")?;
    let session = batch
        .column_by_name("connection_session_id")
        .ok_or("missing connection_session_id")?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or("connection_session_id type")?;
    let kind = batch
        .column_by_name("event_kind")
        .ok_or("missing event_kind")?
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or("event_kind type")?;
    let text = |name: &str| -> Result<StringArray, String> {
        Ok(batch
            .column_by_name(name)
            .ok_or_else(|| format!("missing {name}"))?
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| format!("{name} type"))?
            .clone())
    };
    let condition = text("condition_id")?;
    let token = text("token_id")?;
    let price = text("price_raw")?;
    let size = text("size_raw")?;
    let side = text("side")?;
    let hash = text("source_event_hash")?;
    let bid = text("best_bid_raw")?;
    let ask = text("best_ask_raw")?;
    let bids = text("bids_json")?;
    let asks = text("asks_json")?;
    let tick = text("tick_size_raw")?;
    let detail = text("detail_raw")?;
    let raw = text("raw_payload")?;
    let cell =
        |column: &StringArray, i: usize| (!column.is_null(i)).then(|| column.value(i).to_string());
    let mut rows = Vec::with_capacity(batch.num_rows());
    for i in 0..batch.num_rows() {
        rows.push(crate::clob_capture::parquet::PartRow {
            ordinal: if ordinal.is_null(i) {
                i as i64
            } else {
                ordinal.value(i)
            },
            received_at_us: if received.is_null(i) {
                0
            } else {
                received.value(i)
            },
            session_id: if session.is_null(i) {
                String::new()
            } else {
                session.value(i).to_string()
            },
            row: crate::clob_capture::CapturedRow {
                event_kind: if kind.is_null(i) {
                    String::new()
                } else {
                    kind.value(i).to_string()
                },
                exchange_ts_ms: if ts.is_null(i) {
                    None
                } else {
                    Some(ts.value(i))
                },
                condition_id: cell(&condition, i),
                token_id: cell(&token, i),
                price_raw: cell(&price, i),
                size_raw: cell(&size, i),
                side: cell(&side, i),
                source_hash: cell(&hash, i),
                best_bid_raw: cell(&bid, i),
                best_ask_raw: cell(&ask, i),
                bids_json: cell(&bids, i),
                asks_json: cell(&asks, i),
                tick_size_raw: cell(&tick, i),
                detail_raw: cell(&detail, i),
                raw_payload: cell(&raw, i).unwrap_or_else(|| "{}".into()),
            },
        });
    }
    Ok(rows)
}

pub(crate) fn events_from_archive_batch(
    batch: &arrow_array::RecordBatch,
    sha: &str,
    row_in_file: &mut u32,
) -> Result<Vec<ReplayEvent>, String> {
    let schema = text_col(batch, "schema_version");
    let schema_name = cell(&schema, 0).unwrap_or("");
    if schema_name != ARCHIVE_SCHEMA && schema_name != CLOB_SCHEMA {
        return Err("parquet schema is not a capture archive".into());
    }
    let ordinal = i64_col(batch, "receive_ordinal");
    let source_ts = i64_col(batch, "source_ts_ms");
    let received = i64_col(batch, "received_at_us");
    let kind = text_col(batch, "event_kind");
    let provider = text_col(batch, "provider");
    let dataset = text_col(batch, "dataset");
    let condition = text_col(batch, "condition_id");
    let token = text_col(batch, "token_id");
    let trade_id = text_col(batch, "trade_id");
    let dedup = text_col(batch, "dedup_key");
    let normalized = text_col(batch, "normalized_json");
    let mut events = Vec::new();
    for row in 0..batch.num_rows() {
        let ts_ms = cell_i64(&source_ts, row)
            .or_else(|| cell_i64(&received, row).map(|us| us / 1000))
            .unwrap_or(0);
        let body: Value =
            serde_json::from_str(cell(&normalized, row).unwrap_or("{}")).unwrap_or(Value::Null);
        let event_kind = cell(&kind, row).unwrap_or("");
        let parsed = if event_kind == "gap" {
            Some(ReplayKind::Gap {
                reason: text_of(&body, &["reason"]).unwrap_or_else(|| "gap".into()),
            })
        } else if let (Some(price), Some(size)) = (
            decimal_of(body.get("price")),
            decimal_of(body.get("size")).or_else(|| decimal_of(body.get("size_shares"))),
        ) {
            Some(ReplayKind::Trade {
                id: cell(&trade_id, row)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .or_else(|| cell(&dedup, row).map(str::to_string))
                    .unwrap_or_else(|| format!("{sha}:{row_in_file}")),
                price,
                size,
                aggressor_sell: is_sell(&text_of(&body, &["side"]).unwrap_or_default()),
            })
        } else {
            None
        };
        if let Some(kind) = parsed {
            events.push(ReplayEvent {
                ts_ms,
                ordinal: cell_i64(&ordinal, row).unwrap_or(*row_in_file as i64),
                event_id: format!("{sha}:{row_in_file}"),
                segment_sha: sha.into(),
                row_index: *row_in_file,
                condition_id: cell(&condition, row).unwrap_or("").to_string(),
                token_id: cell(&token, row).unwrap_or("").to_string(),
                provider: cell(&provider, row).unwrap_or("").to_string(),
                dataset: cell(&dataset, row).unwrap_or("").to_string(),
                kind,
            });
        }
        *row_in_file += 1;
    }
    Ok(events)
}

fn read_archive(path: &Path, sha: &str) -> Result<Vec<ReplayEvent>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|err| err.to_string())?
        .build()
        .map_err(|err| err.to_string())?;
    let mut events = Vec::new();
    let mut index = 0u32;
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let schema = text_col(&batch, "schema_version");
        let schema_name = cell(&schema, 0).unwrap_or("");
        if schema_name != ARCHIVE_SCHEMA && schema_name != CLOB_SCHEMA {
            return Err("parquet schema is not a capture archive".into());
        }
        let ordinal = i64_col(&batch, "receive_ordinal");
        let source_ts = i64_col(&batch, "source_ts_ms");
        let received = i64_col(&batch, "received_at_us");
        let kind = text_col(&batch, "event_kind");
        let provider = text_col(&batch, "provider");
        let dataset = text_col(&batch, "dataset");
        let condition = text_col(&batch, "condition_id");
        let token = text_col(&batch, "token_id");
        let trade_id = text_col(&batch, "trade_id");
        let dedup = text_col(&batch, "dedup_key");
        let normalized = text_col(&batch, "normalized_json");
        for row in 0..batch.num_rows() {
            let ts_ms = cell_i64(&source_ts, row)
                .or_else(|| cell_i64(&received, row).map(|us| us / 1000))
                .unwrap_or(0);
            let body: Value =
                serde_json::from_str(cell(&normalized, row).unwrap_or("{}")).unwrap_or(Value::Null);
            let event_kind = cell(&kind, row).unwrap_or("");
            let parsed = if event_kind == "gap" {
                Some(ReplayKind::Gap {
                    reason: text_of(&body, &["reason"]).unwrap_or_else(|| "gap".into()),
                })
            } else if let (Some(price), Some(size)) = (
                decimal_of(body.get("price")),
                decimal_of(body.get("size")).or_else(|| decimal_of(body.get("size_shares"))),
            ) {
                Some(ReplayKind::Trade {
                    id: cell(&trade_id, row)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .or_else(|| cell(&dedup, row).map(str::to_string))
                        .unwrap_or_else(|| format!("{sha}:{index}")),
                    price,
                    size,
                    aggressor_sell: is_sell(&text_of(&body, &["side"]).unwrap_or_default()),
                })
            } else {
                None
            };
            if let Some(kind) = parsed {
                events.push(ReplayEvent {
                    ts_ms,
                    ordinal: cell_i64(&ordinal, row).unwrap_or(index as i64),
                    event_id: format!("{sha}:{index}"),
                    segment_sha: sha.into(),
                    row_index: index,
                    condition_id: cell(&condition, row).unwrap_or("").to_string(),
                    token_id: cell(&token, row).unwrap_or("").to_string(),
                    provider: cell(&provider, row).unwrap_or("").to_string(),
                    dataset: cell(&dataset, row).unwrap_or("").to_string(),
                    kind,
                });
            }
            index += 1;
        }
    }
    Ok(events)
}

fn levels(raw: &str) -> Vec<(Decimal, Decimal)> {
    let Ok(Value::Array(items)) = serde_json::from_str(raw) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let price = decimal_of(item.get("price"))?;
            let size = decimal_of(item.get("size")).unwrap_or(Decimal::ZERO);
            Some((price, size))
        })
        .collect()
}

fn decimal(raw: &str) -> Option<Decimal> {
    Decimal::from_str(raw.trim()).ok()
}

fn decimal_of(value: Option<&Value>) -> Option<Decimal> {
    match value? {
        Value::String(text) => decimal(text),
        Value::Number(number) => decimal(&number.to_string()),
        _ => None,
    }
}

fn text_of(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(|item| item.as_str())
                .map(str::to_string)
        })
        .filter(|item| !item.is_empty())
}

fn is_bid(side: &str) -> bool {
    matches!(side.to_ascii_lowercase().as_str(), "buy" | "bid" | "b")
}

fn is_sell(side: &str) -> bool {
    matches!(side.to_ascii_lowercase().as_str(), "sell" | "ask" | "s")
}

fn cell(values: &[Option<String>], row: usize) -> Option<&str> {
    values
        .get(row)
        .and_then(|value| value.as_deref())
        .filter(|value| !value.is_empty())
}

fn cell_i64(values: &[Option<i64>], row: usize) -> Option<i64> {
    values.get(row).copied().flatten()
}

fn text_col(batch: &arrow_array::RecordBatch, name: &str) -> Vec<Option<String>> {
    let Some(column) = batch.column_by_name(name) else {
        return vec![None; batch.num_rows()];
    };
    let Some(array) = column.as_any().downcast_ref::<StringArray>() else {
        return vec![None; batch.num_rows()];
    };
    (0..array.len())
        .map(|index| {
            if array.is_null(index) {
                None
            } else {
                Some(array.value(index).to_string())
            }
        })
        .collect()
}

fn i64_col(batch: &arrow_array::RecordBatch, name: &str) -> Vec<Option<i64>> {
    let Some(column) = batch.column_by_name(name) else {
        return vec![None; batch.num_rows()];
    };
    let Some(array) = column.as_any().downcast_ref::<Int64Array>() else {
        return vec![None; batch.num_rows()];
    };
    (0..array.len())
        .map(|index| {
            if array.is_null(index) {
                None
            } else {
                Some(array.value(index))
            }
        })
        .collect()
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some("catalog") {
                continue;
            }
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: i64, ordinal: i64, token: &str, price: &str) -> ReplayEvent {
        ReplayEvent {
            ts_ms: ts,
            ordinal,
            event_id: format!("{ordinal}"),
            segment_sha: "a".into(),
            row_index: ordinal as u32,
            condition_id: "c".into(),
            token_id: token.into(),
            provider: "polymarket_clob".into(),
            dataset: "l2_capture".into(),
            kind: ReplayKind::Level {
                bid: true,
                price: Decimal::from_str(price).unwrap(),
                size: Decimal::ONE,
            },
        }
    }

    #[test]
    fn equal_timestamps_follow_ordinal_and_the_future_stays_hidden() {
        let mut events = vec![
            event(1_000, 2, "yes", "0.42"),
            event(1_000, 1, "yes", "0.40"),
            event(2_000, 0, "yes", "0.90"),
        ];
        sort_events(&mut events);
        assert_eq!(events[0].ordinal, 1);
        let (bids, _) = visible_book(&events, "yes", 1_000);
        assert_eq!(bids[0].0, Decimal::from_str("0.42").unwrap());
        let (earlier, _) = visible_book(&events, "yes", 999);
        assert!(earlier.is_empty());
        let (later_hidden, _) = visible_book(&events, "yes", 1_000);
        assert!(later_hidden
            .iter()
            .all(|level| level.0 != Decimal::from_str("0.90").unwrap()));
    }
}
