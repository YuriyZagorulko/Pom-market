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

const ARCHIVE_SCHEMA: &str = "capture-archive-1";

#[derive(Clone, Debug, PartialEq)]
pub struct ReplayEvent {
    pub ts_ms: i64,
    pub ordinal: i64,
    pub segment_sha: String,
    pub row_index: u32,
    pub condition_id: String,
    pub token_id: String,
    pub provider: String,
    pub dataset: String,
    pub kind: ReplayKind,
}

#[derive(Clone, Debug, PartialEq)]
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
}

pub fn sort_events(events: &mut [ReplayEvent]) {
    events.sort_by(|left, right| {
        left.ts_ms
            .cmp(&right.ts_ms)
            .then(left.ordinal.cmp(&right.ordinal))
            .then(left.segment_sha.cmp(&right.segment_sha))
            .then(left.row_index.cmp(&right.row_index))
    });
}

#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub conditions: Vec<String>,
    pub providers: Vec<String>,
}

pub fn load_events(root: &Path, filter: &EventFilter) -> Result<Vec<ReplayEvent>, String> {
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut events = Vec::new();
    for path in files {
        if path.extension().and_then(|ext| ext.to_str()) != Some("parquet") {
            continue;
        }
        let sha = crate::clob_capture::parquet::file_sha256(&path).unwrap_or_default();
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
        ReplayKind::Trade { .. } => {}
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
    {
        return false;
    }
    if !filter.providers.is_empty() && !filter.providers.iter().any(|id| id == &event.provider) {
        return false;
    }
    !event.condition_id.is_empty()
}

fn read_parquet(path: &Path, sha: &str) -> Result<Vec<ReplayEvent>, String> {
    if let Ok(rows) = load_part(path) {
        return Ok(rows
            .into_iter()
            .enumerate()
            .filter_map(|(index, row)| {
                clob_event(sha, index as u32, row.ordinal, row.received_at_us, row.row)
            })
            .collect());
    }
    read_archive(path, sha)
}

fn clob_event(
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
        segment_sha: sha.into(),
        row_index: index,
        condition_id,
        token_id,
        provider: "polymarket_clob".into(),
        dataset: "l2_capture".into(),
        kind,
    })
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
