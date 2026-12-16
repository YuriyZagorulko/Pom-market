//! Read sealed V2 files without rewriting them.
//! Reconstructed book state is derived beside the stored rows.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow_array::{Array, Int64Array, StringArray};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

use crate::book::BookRegistry;
use crate::event::CaptureEvent;

#[derive(Clone, Debug)]
pub struct Scan {
    pub token_id: Option<String>,
    pub event_type: Option<String>,
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
    pub wallet: Option<String>,
    pub side: Option<String>,
}

impl Scan {
    pub fn all() -> Self {
        Self {
            token_id: None,
            event_type: None,
            from_us: None,
            to_us: None,
            wallet: None,
            side: None,
        }
    }
}

pub fn read_events(path: &Path) -> Result<Vec<CaptureEvent>, String> {
    read_filtered(path, &Scan::all())
}

pub fn read_filtered(path: &Path, scan: &Scan) -> Result<Vec<CaptureEvent>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    let reader = builder.build().map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        for event in events_from_batch(&batch)? {
            if keep(&event, scan) {
                out.push(event);
            }
        }
    }
    Ok(out)
}

/// Decode one Parquet record batch of a sealed V2 part into events, in row order.
///
/// Streaming replay reads a part batch by batch; this is the batch form of
/// [`read_events`] and never buffers a whole part.
pub fn events_from_batch(batch: &arrow_array::RecordBatch) -> Result<Vec<CaptureEvent>, String> {
    let mut out = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        out.push(event_from_row(batch, row)?);
    }
    Ok(out)
}

/// Aggregated content of one sealed part, read from a column projection only.
///
/// The historical catalog needs to know which markets a part holds and over what time
/// span so replay can select files without decoding the payload. This reads just
/// `condition_id`, `token_id`, `timestamp_received_us` and `event_type`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartSummary {
    pub condition_id: String,
    pub token_id: String,
    pub events: u64,
    pub books: u64,
    pub trades: u64,
    pub min_recv_us: Option<i64>,
    pub max_recv_us: Option<i64>,
}

/// Per-market aggregation of one part: one row per `(condition_id, token_id)` that has a
/// condition id, sorted for stable catalogs. Rows without a condition id are ignored.
pub fn part_summary(path: &Path) -> Result<Vec<PartSummary>, String> {
    use std::collections::BTreeMap;
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    let wanted = [
        "condition_id",
        "token_id",
        "timestamp_received_us",
        "event_type",
    ];
    let leaves: Vec<usize> = builder
        .parquet_schema()
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, col)| wanted.contains(&col.name()))
        .map(|(index, _)| index)
        .collect();
    if leaves.len() != wanted.len() {
        return Err(format!(
            "part {} is missing catalog columns",
            path.display()
        ));
    }
    let mask = parquet::arrow::ProjectionMask::leaves(builder.parquet_schema(), leaves);
    let reader = builder
        .with_projection(mask)
        .build()
        .map_err(|err| err.to_string())?;
    let mut out: BTreeMap<(String, String), PartSummary> = BTreeMap::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let condition = batch
            .column_by_name("condition_id")
            .ok_or_else(|| "condition_id missing".to_string())?;
        let token = batch
            .column_by_name("token_id")
            .ok_or_else(|| "token_id missing".to_string())?;
        let received = batch
            .column_by_name("timestamp_received_us")
            .ok_or_else(|| "timestamp_received_us missing".to_string())?;
        let kind = batch
            .column_by_name("event_type")
            .ok_or_else(|| "event_type missing".to_string())?;
        for row in 0..batch.num_rows() {
            let condition_id = utf8(condition.as_ref(), row).unwrap_or_default();
            if condition_id.is_empty() {
                continue;
            }
            let token_id = utf8(token.as_ref(), row).unwrap_or_default();
            let event_type = utf8(kind.as_ref(), row).unwrap_or_default();
            let ts = i64_at(received.as_ref(), row);
            let item = out
                .entry((condition_id.clone(), token_id.clone()))
                .or_insert_with(|| PartSummary {
                    condition_id,
                    token_id,
                    ..PartSummary::default()
                });
            item.events = item.events.saturating_add(1);
            match event_type.as_str() {
                "book" => item.books = item.books.saturating_add(1),
                "trade" | "last_trade_price" => item.trades = item.trades.saturating_add(1),
                _ => {}
            }
            if let Some(ts) = ts {
                item.min_recv_us = Some(item.min_recv_us.map_or(ts, |low| low.min(ts)));
                item.max_recv_us = Some(item.max_recv_us.map_or(ts, |high| high.max(ts)));
            }
        }
    }
    Ok(out.into_values().collect())
}

pub fn event_ids(path: &Path) -> Result<Vec<String>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|err| err.to_string())?
        .build()
        .map_err(|err| err.to_string())?;
    let mut ids = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let col = batch
            .column_by_name("event_id")
            .ok_or_else(|| "event_id missing".to_string())?;
        for row in 0..batch.num_rows() {
            ids.push(utf8(col.as_ref(), row).unwrap_or_default());
        }
    }
    Ok(ids)
}

/// `(event_id, ingest_seq)` of every row, reading only those two columns.
pub fn ids_and_seqs(path: &Path) -> Result<Vec<(String, i64)>, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|err| err.to_string())?;
    let leaves: Vec<usize> = builder
        .parquet_schema()
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, col)| col.name() == "event_id" || col.name() == "ingest_seq")
        .map(|(index, _)| index)
        .collect();
    let mask = parquet::arrow::ProjectionMask::leaves(builder.parquet_schema(), leaves);
    let reader = builder
        .with_projection(mask)
        .build()
        .map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let ids = batch
            .column_by_name("event_id")
            .ok_or_else(|| "event_id missing".to_string())?;
        let seqs = batch
            .column_by_name("ingest_seq")
            .ok_or_else(|| "ingest_seq missing".to_string())?;
        for row in 0..batch.num_rows() {
            let seq = i64_at(seqs.as_ref(), row).ok_or_else(|| "ingest_seq null".to_string())?;
            out.push((utf8(ids.as_ref(), row).unwrap_or_default(), seq));
        }
    }
    Ok(out)
}

/// Lowest `ingest_seq` in a part: the column statistics of the footer when every
/// row group has them, else the column itself.
pub fn min_ingest_seq(path: &Path) -> Result<Option<i64>, String> {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    use parquet::file::statistics::Statistics;
    let file = File::open(path).map_err(|err| err.to_string())?;
    let reader = SerializedFileReader::new(file).map_err(|err| err.to_string())?;
    let meta = reader.metadata();
    let column = meta
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .position(|col| col.name() == "ingest_seq")
        .ok_or_else(|| "ingest_seq missing".to_string())?;
    let mut low: Option<i64> = None;
    let mut complete = true;
    for group in meta.row_groups() {
        if group.num_rows() == 0 {
            continue;
        }
        match group.column(column).statistics() {
            Some(Statistics::Int64(stats)) if stats.min_opt().is_some() => {
                let min = *stats.min_opt().unwrap();
                low = Some(low.map_or(min, |low| low.min(min)));
            }
            _ => complete = false,
        }
    }
    if complete {
        return Ok(low);
    }
    Ok(ids_and_seqs(path)?.into_iter().map(|(_, seq)| seq).min())
}

pub fn reconstruct(events: &[CaptureEvent], token_id: &str) -> crate::book::TokenBook {
    let mut books = BookRegistry::default();
    let mut ordered = events.to_vec();
    ordered.sort_by(|a, b| {
        a.timestamp_received_us
            .cmp(&b.timestamp_received_us)
            .then(a.ingest_seq.cmp(&b.ingest_seq))
    });
    for event in &mut ordered {
        if event.token_id.as_deref() == Some(token_id)
            || event.event_type == "gap" && event.token_id.is_none()
        {
            books.observe(event);
        }
    }
    books
        .tokens
        .remove(token_id)
        .unwrap_or_else(|| crate::book::TokenBook::new(token_id))
}

fn keep(event: &CaptureEvent, scan: &Scan) -> bool {
    if let Some(token) = &scan.token_id {
        if event.token_id.as_ref() != Some(token) {
            return false;
        }
    }
    if let Some(kind) = &scan.event_type {
        if &event.event_type != kind {
            return false;
        }
    }
    if let Some(from) = scan.from_us {
        if event.timestamp_received_us < from {
            return false;
        }
    }
    if let Some(to) = scan.to_us {
        if event.timestamp_received_us > to {
            return false;
        }
    }
    if let Some(wallet) = &scan.wallet {
        if event.wallet_address.as_ref() != Some(wallet) {
            return false;
        }
    }
    if let Some(side) = &scan.side {
        if event.side.as_deref() != Some(side.as_str()) {
            return false;
        }
    }
    true
}

fn event_from_row(batch: &arrow_array::RecordBatch, row: usize) -> Result<CaptureEvent, String> {
    let col = |name: &str| batch.column_by_name(name);
    let raw = utf8(col("raw_payload").ok_or("raw_payload")?.as_ref(), row).unwrap_or_default();
    let mut event = CaptureEvent::skeleton(
        &utf8(col("source").ok_or("source")?.as_ref(), row).unwrap_or_default(),
        &utf8(col("event_type").ok_or("event_type")?.as_ref(), row).unwrap_or_default(),
        &raw,
        i64_at(col("timestamp_received_us").ok_or("ts")?.as_ref(), row).unwrap_or(0),
    );
    event.event_id = utf8(col("event_id").ok_or("id")?.as_ref(), row).unwrap_or_default();
    event.raw_payload = raw;
    event.ingest_seq = i64_at(col("ingest_seq").ok_or("seq")?.as_ref(), row).unwrap_or(0);
    if let Some(column) = col("schema_version") {
        if let Some(value) = utf8(column.as_ref(), row) {
            event.schema_version = value;
        }
    }
    event.market_id = col("market_id").and_then(|c| utf8(c.as_ref(), row));
    event.condition_id = col("condition_id").and_then(|c| utf8(c.as_ref(), row));
    event.token_id = col("token_id").and_then(|c| utf8(c.as_ref(), row));
    event.outcome = col("outcome").and_then(|c| utf8(c.as_ref(), row));
    event.timestamp_exchange_ms =
        col("timestamp_exchange_ms").and_then(|c| i64_at(c.as_ref(), row));
    event.timestamp_ingested_us = col("timestamp_ingested_us")
        .and_then(|c| i64_at(c.as_ref(), row))
        .unwrap_or(0);
    event.sequence_number = col("sequence_number").and_then(|c| i64_at(c.as_ref(), row));
    if let Some(column) = col("provenance") {
        if let Some(value) = utf8(column.as_ref(), row) {
            event.provenance = value;
        }
    }
    event.wallet_role = col("wallet_role").and_then(|c| utf8(c.as_ref(), row));
    event.side = col("side").and_then(|c| utf8(c.as_ref(), row));
    event.price = col("price").and_then(|c| utf8(c.as_ref(), row));
    event.size = col("size").and_then(|c| utf8(c.as_ref(), row));
    event.previous_size = col("previous_size").and_then(|c| utf8(c.as_ref(), row));
    event.delta = col("delta").and_then(|c| utf8(c.as_ref(), row));
    event.liquidity_effect = col("liquidity_effect").and_then(|c| utf8(c.as_ref(), row));
    event.trade_id = col("trade_id").and_then(|c| utf8(c.as_ref(), row));
    event.transaction_hash = col("transaction_hash").and_then(|c| utf8(c.as_ref(), row));
    event.wallet_address = col("wallet_address").and_then(|c| utf8(c.as_ref(), row));
    event.book_hash = col("book_hash").and_then(|c| utf8(c.as_ref(), row));
    event.tick_size = col("tick_size").and_then(|c| utf8(c.as_ref(), row));
    event.min_order_size = col("min_order_size").and_then(|c| utf8(c.as_ref(), row));
    event.bids_json = col("bids_json").and_then(|c| utf8(c.as_ref(), row));
    event.asks_json = col("asks_json").and_then(|c| utf8(c.as_ref(), row));
    Ok(event)
}

fn utf8(array: &dyn Array, row: usize) -> Option<String> {
    if array.is_null(row) {
        return None;
    }
    if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
        return Some(values.value(row).to_string());
    }
    if let Some(values) = array
        .as_any()
        .downcast_ref::<arrow_array::DictionaryArray<arrow_array::types::UInt16Type>>()
    {
        let keys = values.keys();
        let key = keys.value(row) as usize;
        let dict = values.values();
        return utf8(dict.as_ref(), key);
    }
    if let Some(values) = array
        .as_any()
        .downcast_ref::<arrow_array::DictionaryArray<arrow_array::types::UInt32Type>>()
    {
        let key = values.keys().value(row) as usize;
        return utf8(values.values().as_ref(), key);
    }
    None
}

fn i64_at(array: &dyn Array, row: usize) -> Option<i64> {
    if array.is_null(row) {
        return None;
    }
    array
        .as_any()
        .downcast_ref::<Int64Array>()
        .map(|values| values.value(row))
}

#[allow(dead_code)]
fn _schema_touch(schema: Arc<arrow_schema::Schema>) -> usize {
    schema.fields().len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CaptureEvent;
    use crate::store::{Config, Store};

    fn event(
        id: &str,
        kind: &str,
        condition: Option<&str>,
        token: Option<&str>,
        us: i64,
    ) -> CaptureEvent {
        let raw = format!(r#"{{"id":"{id}"}}"#);
        let mut event = CaptureEvent::skeleton("test", kind, &raw, us);
        event.event_id = id.into();
        event.condition_id = condition.map(str::to_string);
        event.token_id = token.map(str::to_string);
        event
    }

    #[test]
    fn part_summary_aggregates_markets_books_trades_and_span() {
        let root = std::env::temp_dir().join(format!("capv2-part-summary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::new(&root);
        cfg.shards = 1;
        cfg.row_group_rows = 1;
        cfg.target_bytes = u64::MAX;
        cfg.max_age_us = i64::MAX;
        let mut store = Store::open(cfg).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let base = 1_700_000_000_000_000i64;
        store
            .push(event("b1", "book", Some("cond-a"), Some("yes"), base))
            .unwrap();
        store
            .push(event("b2", "book", Some("cond-a"), Some("yes"), base + 500))
            .unwrap();
        store
            .push(event(
                "t1",
                "last_trade_price",
                Some("cond-a"),
                Some("yes"),
                base + 1_000,
            ))
            .unwrap();
        store
            .push(event(
                "b3",
                "book",
                Some("cond-a"),
                Some("no"),
                base + 2_000,
            ))
            .unwrap();
        // A `gap` row carries no condition id in V2; it must not create a market entry.
        store
            .push(event("g1", "gap", None, None, base + 3_000))
            .unwrap();
        store.shutdown().unwrap();

        let parquet = crate::store::walk_public(&root.join("capture_v2"))
            .unwrap()
            .into_iter()
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
            .expect("sealed part");
        let summary = part_summary(&parquet).unwrap();
        assert_eq!(summary.len(), 2, "{summary:?}");
        let yes = summary
            .iter()
            .find(|row| row.token_id == "yes")
            .expect("yes token");
        assert_eq!(yes.condition_id, "cond-a");
        assert_eq!(yes.events, 3);
        assert_eq!(yes.books, 2);
        assert_eq!(yes.trades, 1);
        assert_eq!(yes.min_recv_us, Some(base));
        assert_eq!(yes.max_recv_us, Some(base + 1_000));
        let no = summary
            .iter()
            .find(|row| row.token_id == "no")
            .expect("no token");
        assert_eq!(no.events, 1);
        assert_eq!(no.books, 1);
        assert_eq!(no.trades, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn part_summary_is_empty_for_a_part_without_condition_ids() {
        let root = std::env::temp_dir().join(format!("capv2-part-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = Config::new(&root);
        cfg.shards = 1;
        cfg.row_group_rows = 1;
        cfg.target_bytes = u64::MAX;
        cfg.max_age_us = i64::MAX;
        let mut store = Store::open(cfg).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(event("g1", "gap", None, None, 1_700_000_000_000_000))
            .unwrap();
        store.shutdown().unwrap();
        let parquet = crate::store::walk_public(&root.join("capture_v2"))
            .unwrap()
            .into_iter()
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
            .expect("sealed part");
        assert!(part_summary(&parquet).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
