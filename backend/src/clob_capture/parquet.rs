//! Parquet parts for one capture session. A crash leaves the temp file unpublished.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use sha2::{Digest, Sha256};

use super::logic::{fact_key, settle_status, CapturedRow, SCHEMA_VERSION};
use super::recovery::{seal_segment, SegmentManifest};

#[derive(Clone, Debug)]
pub struct ClosedPart {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub status: String,
    pub rows: u64,
    pub snapshots: u64,
    pub deltas: u64,
    pub trades: u64,
    pub gaps: u64,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
}

pub struct PartWriter {
    tmp: PathBuf,
    final_path: PathBuf,
    rows: Vec<Stored>,
    gaps: u64,
    closed: bool,
}

struct Stored {
    ordinal: i64,
    received_at_us: i64,
    session_id: String,
    row: CapturedRow,
}

impl PartWriter {
    pub fn create(
        cache: &Path,
        condition_id: &str,
        token_id: &str,
        date: &str,
        session_id: &str,
    ) -> Result<Self, String> {
        let dir = cache
            .join("v1")
            .join("provider=polymarket_clob")
            .join("dataset=l2_capture")
            .join(format!("condition={}", sanitize(condition_id)))
            .join(format!("token={}", sanitize(token_id)))
            .join(format!("date={date}"));
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let final_path = dir.join(format!("part-{session_id}.parquet"));
        let tmp = dir.join(format!("part-{session_id}.parquet.tmp"));
        Ok(Self {
            tmp,
            final_path,
            rows: Vec::new(),
            gaps: 0,
            closed: false,
        })
    }

    pub fn push(&mut self, ordinal: i64, received_at_us: i64, session_id: &str, row: CapturedRow) {
        self.rows.push(Stored {
            ordinal,
            received_at_us,
            session_id: session_id.to_string(),
            row,
        });
    }

    pub fn note_gap(&mut self) {
        self.gaps += 1;
    }

    pub fn mark_gap(
        &mut self,
        ordinal: i64,
        received_at_us: i64,
        session_id: &str,
        reason: &str,
        started_ms: i64,
    ) {
        self.note_gap();
        let payload = serde_json::json!({
            "event_kind": "gap",
            "reason": reason,
            "backfill": "unavailable",
            "recoverable": false,
            "started_ms": started_ms,
        })
        .to_string();
        self.push(
            ordinal,
            received_at_us,
            session_id,
            CapturedRow {
                event_kind: "gap".into(),
                exchange_ts_ms: Some(started_ms),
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
                detail_raw: Some(reason.to_string()),
                raw_payload: payload,
            },
        );
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn gap_count(&self) -> u64 {
        self.gaps
    }

    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    pub fn close(mut self, requested: &str) -> Result<ClosedPart, String> {
        let status = settle_status(requested, self.gaps, false);
        let path = self.final_path.clone();
        let data_start_ms = self.rows.iter().find_map(|r| r.row.exchange_ts_ms);
        let data_end_ms = self.rows.iter().rev().find_map(|r| r.row.exchange_ts_ms);
        if self.rows.is_empty() && self.gaps == 0 {
            self.closed = true;
            return Ok(ClosedPart {
                path,
                sha256: String::new(),
                bytes: 0,
                status,
                rows: 0,
                snapshots: 0,
                deltas: 0,
                trades: 0,
                gaps: 0,
                data_start_ms: None,
                data_end_ms: None,
            });
        }
        let bytes = write_rows(&self.tmp, &self.rows)?;
        let sha = sha256_hex(&bytes);
        let durable = matches!(
            status.as_str(),
            "complete" | "partial" | "interrupted" | "insufficient_storage"
        );
        if durable {
            fs::rename(&self.tmp, &self.final_path).map_err(|err| err.to_string())?;
            // The temp file is durable. A failed directory sync must not publish a manifest.
            self.closed = true;
            sync_parent(&self.final_path)?;
        }
        let snapshots = self
            .rows
            .iter()
            .filter(|r| r.row.event_kind == "book")
            .count() as u64;
        let deltas = self
            .rows
            .iter()
            .filter(|r| r.row.event_kind == "price_change")
            .count() as u64;
        let trades = self
            .rows
            .iter()
            .filter(|r| r.row.event_kind == "last_trade_price")
            .count() as u64;
        let fact_keys = self
            .rows
            .iter()
            .filter_map(|row| fact_key(&row.row))
            .collect::<Vec<_>>();
        let segment_id = self
            .final_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("part")
            .trim_start_matches("part-")
            .to_string();
        if durable {
            seal_segment(
                &self.final_path,
                &SegmentManifest {
                    segment_id,
                    sha256: sha.clone(),
                    bytes: bytes.len() as u64,
                    status: status.clone(),
                    rows: self.rows.len() as u64,
                    gaps: self.gaps,
                    confirmed: true,
                    backfill: "unavailable".into(),
                    data_start_ms,
                    data_end_ms,
                    fact_keys,
                    books: snapshots,
                    deltas,
                    trades,
                },
            )?;
        }
        let closed = ClosedPart {
            path,
            sha256: sha,
            bytes: bytes.len() as u64,
            status,
            rows: self.rows.len() as u64,
            snapshots,
            deltas,
            trades,
            gaps: self.gaps,
            data_start_ms,
            data_end_ms,
        };
        self.rows.clear();
        self.closed = true;
        Ok(closed)
    }
}

impl Drop for PartWriter {
    fn drop(&mut self) {
        if self.closed || self.rows.is_empty() {
            return;
        }
        let _ = write_rows(&self.tmp, &self.rows);
    }
}

pub fn directory_bytes(root: &Path) -> u64 {
    fn walk(path: &Path, total: &mut u64) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, total);
            } else if let Ok(meta) = entry.metadata() {
                *total += meta.len();
            }
        }
    }
    let mut total = 0;
    walk(root, &mut total);
    total
}

pub fn free_bytes(path: &Path) -> u64 {
    let mut current = path.to_path_buf();
    while !current.exists() {
        if !current.pop() {
            current = PathBuf::from("/");
            break;
        }
    }
    let c = std::ffi::CString::new(current.to_string_lossy().as_bytes())
        .unwrap_or_else(|_| std::ffi::CString::new("/").unwrap());
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
    if rc != 0 {
        return 0;
    }
    stat.f_bavail as u64 * stat.f_frsize as u64
}

fn write_rows(path: &Path, rows: &[Stored]) -> Result<Vec<u8>, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let schema = schema();
    let opt = |values: Vec<Option<String>>| Arc::new(StringArray::from(values)) as Arc<dyn Array>;
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(
                rows.iter().map(|r| r.ordinal).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter()
                    .map(|r| r.row.exchange_ts_ms)
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter().map(|r| r.received_at_us).collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|r| r.session_id.clone())
                    .collect::<Vec<_>>(),
            )),
            opt(rows.iter().map(|r| r.row.condition_id.clone()).collect()),
            opt(rows.iter().map(|r| r.row.token_id.clone()).collect()),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|r| r.row.event_kind.clone())
                    .collect::<Vec<_>>(),
            )),
            opt(rows.iter().map(|r| r.row.price_raw.clone()).collect()),
            opt(rows.iter().map(|r| r.row.size_raw.clone()).collect()),
            opt(rows.iter().map(|r| r.row.side.clone()).collect()),
            opt(rows.iter().map(|r| r.row.source_hash.clone()).collect()),
            opt(rows.iter().map(|r| r.row.best_bid_raw.clone()).collect()),
            opt(rows.iter().map(|r| r.row.best_ask_raw.clone()).collect()),
            opt(rows.iter().map(|r| r.row.bids_json.clone()).collect()),
            opt(rows.iter().map(|r| r.row.asks_json.clone()).collect()),
            opt(rows.iter().map(|r| r.row.tick_size_raw.clone()).collect()),
            opt(rows.iter().map(|r| r.row.detail_raw.clone()).collect()),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|r| r.row.raw_payload.clone())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(vec![
                SCHEMA_VERSION.to_string();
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
    // fsync before the caller renames this temp file. A power loss can then lose the
    // temp name, not a half-written Parquet that has already replaced the original.
    let file = File::open(path).map_err(|err| err.to_string())?;
    file.sync_all().map_err(|err| err.to_string())?;
    drop(file);
    let mut file = File::open(path).map_err(|err| err.to_string())?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes).map_err(|err| err.to_string())?;
    Ok(bytes)
}

fn schema() -> Arc<Schema> {
    let field = |name: &str, ty: DataType, nullable: bool| Field::new(name, ty, nullable);
    Arc::new(Schema::new(vec![
        field("receive_ordinal", DataType::Int64, false),
        field("exchange_ts_ms", DataType::Int64, true),
        field("received_at_us", DataType::Int64, false),
        field("connection_session_id", DataType::Utf8, false),
        field("condition_id", DataType::Utf8, true),
        field("token_id", DataType::Utf8, true),
        field("event_kind", DataType::Utf8, false),
        field("price_raw", DataType::Utf8, true),
        field("size_raw", DataType::Utf8, true),
        field("side", DataType::Utf8, true),
        field("source_event_hash", DataType::Utf8, true),
        field("best_bid_raw", DataType::Utf8, true),
        field("best_ask_raw", DataType::Utf8, true),
        field("bids_json", DataType::Utf8, true),
        field("asks_json", DataType::Utf8, true),
        field("tick_size_raw", DataType::Utf8, true),
        field("detail_raw", DataType::Utf8, true),
        field("raw_payload", DataType::Utf8, false),
        field("schema_version", DataType::Utf8, false),
    ]))
}

fn sanitize(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".into()
    } else {
        cleaned
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Counters for archive hashing. Replay must never move these: only the explicit
/// "Check data integrity" operation is allowed to read whole segments for a checksum.
static HASH_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HASH_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn hash_probe() -> (u64, u64) {
    (
        HASH_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        HASH_BYTES.load(std::sync::atomic::Ordering::Relaxed),
    )
}

pub(crate) fn reset_hash_probe() {
    HASH_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
    HASH_BYTES.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    /// Per-thread counters, so a unit test can prove that the call it just made on this
    /// thread did not hash anything even while other tests run in parallel. Test-only:
    /// release builds keep no thread-local state on the hashing path.
    static THREAD_HASH_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static THREAD_HASH_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn thread_hash_probe() -> (u64, u64) {
    (
        THREAD_HASH_CALLS.with(|cell| cell.get()),
        THREAD_HASH_BYTES.with(|cell| cell.get()),
    )
}

#[cfg(test)]
pub(crate) fn reset_thread_hash_probe() {
    THREAD_HASH_CALLS.with(|cell| cell.set(0));
    THREAD_HASH_BYTES.with(|cell| cell.set(0));
}

/// SHA-256 of a file, streamed in 1 MiB chunks so a large segment never becomes one
/// allocation. Used by segment sealing and by the explicit integrity check.
pub(crate) fn file_sha256(path: &Path) -> Result<String, String> {
    use std::io::Read;
    const CHUNK: usize = 1024 * 1024;
    let mut file = File::open(path).map_err(|err| err.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
    }
    HASH_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    HASH_BYTES.fetch_add(total, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    {
        THREAD_HASH_CALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
        THREAD_HASH_BYTES.with(|cell| cell.set(cell.get().saturating_add(total)));
    }
    Ok(hex::encode(hasher.finalize()))
}

#[derive(Clone, Debug)]
pub struct PartRow {
    pub ordinal: i64,
    pub received_at_us: i64,
    pub session_id: String,
    pub row: CapturedRow,
}

pub fn load_part(path: &Path) -> Result<Vec<PartRow>, String> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    let file = File::open(path).map_err(|err| err.to_string())?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|err| err.to_string())?
        .build()
        .map_err(|err| err.to_string())?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|err| err.to_string())?;
        let ordinal = batch
            .column_by_name("receive_ordinal")
            .unwrap()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let ts = batch
            .column_by_name("exchange_ts_ms")
            .unwrap()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let received = batch
            .column_by_name("received_at_us")
            .unwrap()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let session = batch
            .column_by_name("connection_session_id")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let kind = batch
            .column_by_name("event_kind")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let text = |name: &str| {
            batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .clone()
        };
        let condition = text("condition_id");
        let token = text("token_id");
        let price = text("price_raw");
        let size = text("size_raw");
        let side = text("side");
        let hash = text("source_event_hash");
        let bid = text("best_bid_raw");
        let ask = text("best_ask_raw");
        let bids = text("bids_json");
        let asks = text("asks_json");
        let tick = text("tick_size_raw");
        let detail = text("detail_raw");
        let raw = text("raw_payload");
        let cell = |column: &StringArray, i: usize| {
            (!column.is_null(i)).then(|| column.value(i).to_string())
        };
        for i in 0..batch.num_rows() {
            rows.push(PartRow {
                ordinal: ordinal.value(i),
                received_at_us: received.value(i),
                session_id: session.value(i).to_string(),
                row: CapturedRow {
                    event_kind: kind.value(i).to_string(),
                    exchange_ts_ms: (!ts.is_null(i)).then(|| ts.value(i)),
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
                    raw_payload: raw.value(i).to_string(),
                },
            });
        }
    }
    Ok(rows)
}

pub fn store_part(path: &Path, rows: &[PartRow]) -> Result<(String, u64), String> {
    let stored: Vec<Stored> = rows
        .iter()
        .cloned()
        .map(|row| Stored {
            ordinal: row.ordinal,
            received_at_us: row.received_at_us,
            session_id: row.session_id,
            row: row.row,
        })
        .collect();
    let tmp = path.with_extension("writing");
    let bytes = write_rows(&tmp, &stored)?;
    let sha = sha256_hex(&bytes);
    fs::rename(&tmp, path).map_err(|err| err.to_string())?;
    // fsync the directory so the rename survives power loss. The database manifest
    // is a separate commit and is reconciled by the retention journal if this process stops.
    sync_parent(path)?;
    Ok((sha, bytes.len() as u64))
}

pub fn sync_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    let dir = File::open(parent).map_err(|err| err.to_string())?;
    dir.sync_all().map_err(|err| err.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::logic::CapturedRow;

    fn row() -> CapturedRow {
        CapturedRow {
            event_kind: "book".into(),
            exchange_ts_ms: Some(1_780_697_557_998),
            condition_id: Some("0xabc".into()),
            token_id: Some("yes-token".into()),
            price_raw: None,
            size_raw: None,
            side: None,
            source_hash: Some("h".into()),
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: Some(r#"[{"price":"0.42","size":"10"}]"#.into()),
            asks_json: Some("[]".into()),
            tick_size_raw: None,
            detail_raw: None,
            raw_payload: r#"{"event_type":"book"}"#.into(),
        }
    }

    #[test]
    fn the_seal_hashes_the_final_parquet_content() {
        // A manifest SHA-256 must describe the bytes that are actually on disk after the
        // rename, not an in-memory buffer that could still change.
        let dir = std::env::temp_dir().join(format!("seal-final-{}", uuid::Uuid::new_v4()));
        let mut writer = PartWriter::create(&dir, "cond-seal", "tok-seal", "2023-11-14", "seal")
            .expect("writer");
        writer.push(
            1,
            1_700_000_000_000_000,
            "seal",
            CapturedRow {
                event_kind: "book".into(),
                exchange_ts_ms: Some(1_700_000_000_000),
                condition_id: Some("cond-seal".into()),
                token_id: Some("tok-seal".into()),
                price_raw: None,
                size_raw: None,
                side: None,
                source_hash: None,
                best_bid_raw: None,
                best_ask_raw: None,
                bids_json: Some("[{\"price\":\"0.40\",\"size\":\"10\"}]".into()),
                asks_json: Some("[{\"price\":\"0.42\",\"size\":\"10\"}]".into()),
                tick_size_raw: Some("0.01".into()),
                detail_raw: None,
                raw_payload: "{}".into(),
            },
        );
        let closed = writer.close("complete").expect("sealed segment");
        let on_disk = file_sha256(&closed.path).expect("hash final file");
        assert_eq!(on_disk, closed.sha256, "close() must return the final hash");
        let manifest: crate::clob_capture::recovery::SegmentManifest = serde_json::from_slice(
            &std::fs::read(crate::clob_capture::manifest_path(&closed.path)).expect("manifest"),
        )
        .expect("manifest json");
        assert_eq!(
            manifest.sha256, on_disk,
            "the sealed manifest must describe the final on-disk content"
        );
        assert_eq!(manifest.bytes, closed.bytes);
        assert_eq!(manifest.books, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn crash_before_close_leaves_an_unpublished_temp_file() {
        let dir = std::env::temp_dir().join(format!("clob-tmp-{}", uuid::Uuid::new_v4()));
        let mut writer =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-28", "session").unwrap();
        writer.push(0, 1, "session", row());
        drop(writer);
        let unpublished = recover_unpublished(&dir);
        assert_eq!(unpublished.len(), 1);
        assert!(unpublished[0].extension().unwrap() == "tmp");
        assert!(std::fs::read_dir(unpublished[0].parent().unwrap())
            .unwrap()
            .flatten()
            .all(|e| e.path().extension().unwrap() != "parquet"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_gapped_part_is_not_complete() {
        let dir = std::env::temp_dir().join(format!("clob-tmp-{}", uuid::Uuid::new_v4()));
        let mut writer =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-28", "session").unwrap();
        writer.push(0, 1, "session", row());
        writer.note_gap();
        let closed = writer.close("complete").unwrap();
        assert_eq!(closed.status, "partial");
        assert!(closed.path.exists());
        assert_eq!(closed.sha256.len(), 64);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn replay_reads_a_rotated_segment_from_the_capture_directory() {
        use crate::clob_capture::logic::adapt_events;
        use arrow_array::{Array, StringArray};
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        let dir = std::env::temp_dir().join(format!("clob-replay-{}", uuid::Uuid::new_v4()));
        let mut writer =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-28", "segment-a").unwrap();
        writer.push(0, 1, "session", row());
        let mut delta = row();
        delta.event_kind = "price_change".into();
        delta.price_raw = Some("0.42".into());
        delta.size_raw = Some("3".into());
        delta.side = Some("BUY".into());
        writer.push(1, 2, "session", delta);
        let closed = writer.close("complete").unwrap();
        assert!(closed.path.starts_with(&dir));
        assert_eq!(closed.sha256.len(), 64);
        let bytes = std::fs::read(&closed.path).unwrap();
        assert_eq!(sha256_hex(&bytes), closed.sha256);
        let file = std::fs::File::open(&closed.path).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap();
        let mut rows = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let kind = batch
                .column_by_name("event_kind")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let token = batch
                .column_by_name("token_id")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let price = batch
                .column_by_name("price_raw")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let size = batch
                .column_by_name("size_raw")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let side = batch
                .column_by_name("side")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let bids = batch
                .column_by_name("bids_json")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let asks = batch
                .column_by_name("asks_json")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let raw = batch
                .column_by_name("raw_payload")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let ts = batch
                .column_by_name("exchange_ts_ms")
                .unwrap()
                .as_any()
                .downcast_ref::<arrow_array::Int64Array>()
                .unwrap();
            for i in 0..batch.num_rows() {
                rows.push(CapturedRow {
                    event_kind: kind.value(i).into(),
                    exchange_ts_ms: Some(ts.value(i)),
                    condition_id: Some("0xabc".into()),
                    token_id: Some(token.value(i).into()),
                    price_raw: (!price.is_null(i)).then(|| price.value(i).to_string()),
                    size_raw: (!size.is_null(i)).then(|| size.value(i).to_string()),
                    side: (!side.is_null(i)).then(|| side.value(i).to_string()),
                    source_hash: None,
                    best_bid_raw: None,
                    best_ask_raw: None,
                    bids_json: (!bids.is_null(i)).then(|| bids.value(i).to_string()),
                    asks_json: (!asks.is_null(i)).then(|| asks.value(i).to_string()),
                    tick_size_raw: None,
                    detail_raw: None,
                    raw_payload: raw.value(i).into(),
                });
            }
        }
        let events = adapt_events(&rows, 0).unwrap();
        assert_eq!(events.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub fn recover_unpublished(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    fn walk(path: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                found.push(path);
            }
        }
    }
    walk(dir, &mut found);
    found
}
