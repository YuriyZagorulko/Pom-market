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
        for row in 0..batch.num_rows() {
            let event = event_from_row(&batch, row)?;
            if keep(&event, scan) {
                out.push(event);
            }
        }
    }
    Ok(out)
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
    let reader = builder.with_projection(mask).build().map_err(|err| err.to_string())?;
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
