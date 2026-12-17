//! Incremental Parquet segment reader (record batches only; never full segment Vec).

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::{Deserialize, Serialize};

use super::replay::{
    cmp_events, events_from_archive_batch, events_from_clob_batch, events_from_v2_batch,
    keep_event, parquet_segment_format, EventFilter, ParquetSegmentFormat, ReplayEvent,
};
use crate::historical_replay::process_rss_bytes;

use super::merge_stats::{record_reader_closed, record_reader_opened};

/// Ordering key for deterministic replay (matches `cmp_events`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventOrderKey {
    pub ts_ms: i64,
    pub ordinal: i64,
    pub segment_sha: String,
    pub row_index: u32,
}

impl EventOrderKey {
    pub fn from_event(event: &ReplayEvent) -> Self {
        Self {
            ts_ms: event.ts_ms,
            ordinal: event.ordinal,
            segment_sha: event.segment_sha.clone(),
            row_index: event.row_index,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SegmentPosition {
    pub segment_sha: String,
    pub next_row_index: u32,
    pub exhausted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TapeCursor {
    pub tape_fingerprint: String,
    pub segment_positions: Vec<SegmentPosition>,
    pub last_key: EventOrderKey,
    pub events_consumed: u64,
}

#[derive(Clone, Debug)]
pub struct StreamBudget {
    pub max_batch_rows: usize,
    pub per_job_bytes: u64,
    pub max_merge_fan_in: usize,
    process_bytes: u64,
    memory: Arc<Mutex<StreamMemory>>,
}

#[derive(Debug, Default)]
struct StreamMemory {
    reserved: usize,
    peak_owned: usize,
    peak_arrow: usize,
    peak_job: usize,
    executor_buffers: usize,
}

pub(crate) fn event_heap_bytes(event: &ReplayEvent) -> usize {
    let strings = event.event_id.capacity()
        + event.segment_sha.capacity()
        + event.condition_id.capacity()
        + event.token_id.capacity()
        + event.provider.capacity()
        + event.dataset.capacity();
    strings + match &event.kind {
        super::replay::ReplayKind::Book { bids, asks, .. } => {
            (bids.capacity() + asks.capacity())
                * std::mem::size_of::<(rust_decimal::Decimal, rust_decimal::Decimal)>()
        }
        super::replay::ReplayKind::Trade { id, .. } => id.capacity(),
        super::replay::ReplayKind::Gap { reason } => reason.capacity(),
        _ => 0,
    }
}

impl StreamBudget {
    pub fn from_limits(limits: &crate::historical_replay::ReplayLimits) -> Self {
        let jobs = limits.max_concurrent_jobs.max(1) as u64;
        Self {
            max_batch_rows: limits.max_parquet_batch_rows,
            per_job_bytes: limits.memory_budget_bytes / jobs,
            max_merge_fan_in: limits.max_merge_fan_in.max(2),
            process_bytes: limits.memory_budget_bytes,
            memory: Arc::default(),
        }
    }

    pub fn check_active_readers(&self, reader_count: usize) -> Result<(), String> {
        if reader_count > self.max_merge_fan_in {
            return Err(format!(
                "replay merge requires {reader_count} parquet readers but max merge fan-in is {}",
                self.max_merge_fan_in
            ));
        }
        Ok(())
    }

    pub(crate) fn check_process(&self) -> Result<(), String> {
        if let Some(rss) = process_rss_bytes() {
            if rss > self.process_bytes {
                return Err(format!(
                    "replay process RSS {rss} exceeds process memory budget {}",
                    self.process_bytes,
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn memory_peaks(&self) -> (usize, usize, usize) {
        let memory = self.memory.lock().expect("stream memory lock");
        (memory.peak_arrow, memory.peak_owned, memory.peak_job)
    }

    pub(crate) fn account_executor(&self, bytes: usize) -> Result<(), String> {
        let mut memory = self.memory.lock().expect("stream memory lock");
        let owned = bytes.saturating_add(memory.reserved);
        self.check_job_bytes(&mut memory, owned)?;
        memory.executor_buffers = bytes;
        Ok(())
    }

    fn check_job_bytes(&self, memory: &mut StreamMemory, bytes: usize) -> Result<(), String> {
        if bytes as u64 > self.per_job_bytes {
            return Err(format!(
                "replay buffers need {bytes} bytes; per-job memory budget is {}",
                self.per_job_bytes,
            ));
        }
        memory.peak_job = memory.peak_job.max(bytes);
        Ok(())
    }

    fn account(
        &self,
        reservation: &mut usize,
        retained: usize,
        arrow: usize,
        transient: usize,
    ) -> Result<(), String> {
        let mut memory = self.memory.lock().expect("stream memory lock");
        let reserved = memory.reserved - *reservation + retained;
        let owned = reserved.saturating_add(arrow).saturating_add(transient);
        let job_owned = owned.saturating_add(memory.executor_buffers);
        self.check_job_bytes(&mut memory, job_owned)?;
        memory.peak_arrow = memory.peak_arrow.max(arrow);
        memory.peak_owned = memory.peak_owned.max(owned);
        memory.reserved = reserved;
        *reservation = retained;
        Ok(())
    }
}

pub fn tape_fingerprint(paths: &[PathBuf], filter: &EventFilter) -> String {
    use sha2::{Digest, Sha256};
    // Segment identity comes from the seal manifest, so fingerprinting a tape never
    // reads (let alone hashes) the Parquet payloads.
    let mut ids: Vec<String> = paths.iter().map(|path| segment_identity(path)).collect();
    ids.sort();
    let body = serde_json::json!({
        "segments": ids,
        "from_ms": filter.from_ms,
        "to_ms": filter.to_ms,
        "conditions": filter.conditions,
        "providers": filter.providers,
    });
    hex::encode(Sha256::digest(body.to_string().as_bytes()))
}

/// Stable identity of one archive segment.
///
/// For a sealed segment this is the SHA-256 the capture wrote into the manifest when it
/// closed the file: a real content hash, obtained from a few hundred bytes of metadata.
/// Unsealed or synthetic segments fall back to a hash of the path, which is still a
/// deterministic identity and still avoids reading the payload.
///
/// Replay uses this for event tie-breaking and for the resume cursor, so it must never
/// require the file contents.
pub fn segment_identity(path: &Path) -> String {
    if let Some(sha) = sealed_manifest_sha(path) {
        return sha;
    }
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()))
}

fn sealed_manifest_sha(path: &Path) -> Option<String> {
    crate::clob_capture::seal_sha256(path)
}

pub struct StreamingSegmentReader {
    path: PathBuf,
    sha: String,
    segment_index: usize,
    filter: EventFilter,
    format: ParquetSegmentFormat,
    batches: parquet::arrow::arrow_reader::ParquetRecordBatchReader,
    row_in_file: u32,
    pending: VecDeque<ReplayEvent>,
    holdback: Option<ReplayEvent>,
    exhausted: bool,
    budget: StreamBudget,
    reserved_bytes: usize,
}

impl StreamingSegmentReader {
    pub fn open(
        path: PathBuf,
        segment_index: usize,
        filter: &EventFilter,
        budget: StreamBudget,
    ) -> Result<Self, String> {
        // Identity only: never hash the payload here. A damaged segment is detected by
        // the decoder below (or by the explicit integrity check), and reported with the
        // file, market and requested window attached.
        let sha = segment_identity(&path);
        let file = File::open(&path)
            .map_err(|err| format!("cannot open segment {}: {err}", path.display()))?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)
            .map_err(|err| format!("unreadable parquet {}: {err}", path.display()))?;
        let format = parquet_segment_format(builder.schema().as_ref());
        let batches = builder
            .with_batch_size(budget.max_batch_rows)
            .build()
            .map_err(|err| format!("unreadable parquet {}: {err}", path.display()))?;
        record_reader_opened();
        Ok(Self {
            path,
            sha,
            segment_index,
            filter: filter.clone(),
            format,
            batches,
            row_in_file: 0,
            pending: VecDeque::new(),
            holdback: None,
            exhausted: false,
            budget,
            reserved_bytes: 0,
        })
    }

    pub fn segment_index(&self) -> usize {
        self.segment_index
    }

    pub fn segment_sha(&self) -> &str {
        &self.sha
    }

    pub fn position(&self) -> SegmentPosition {
        SegmentPosition {
            segment_sha: self.sha.clone(),
            next_row_index: self.row_in_file,
            exhausted: self.exhausted,
        }
    }

    pub fn mark_exhausted(&mut self) {
        self.exhausted = true;
        self.pending.clear();
        self.holdback = None;
    }

    pub fn seek_after(&mut self, key: &EventOrderKey) -> Result<(), String> {
        if self.exhausted {
            return Ok(());
        }
        loop {
            let Some(event) = self.pop_next_inner()? else {
                self.exhausted = true;
                return Ok(());
            };
            if event_key_cmp(&event, key) == std::cmp::Ordering::Greater {
                self.holdback = Some(event);
                return Ok(());
            }
        }
    }

    pub fn seek_to_row(&mut self, next_row_index: u32) -> Result<(), String> {
        while !self.exhausted && self.row_in_file < next_row_index {
            let Some(event) = self.pop_next_inner()? else {
                break;
            };
            let _ = event;
        }
        Ok(())
    }

    pub fn next_event(&mut self) -> Result<Option<ReplayEvent>, String> {
        if self.exhausted {
            return Ok(None);
        }
        if let Some(event) = self.holdback.take() {
            return Ok(Some(event));
        }
        self.pop_next_inner()
    }

    fn pop_next_inner(&mut self) -> Result<Option<ReplayEvent>, String> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            if self.exhausted {
                return Ok(None);
            }
            if !self.load_next_batch()? {
                self.exhausted = true;
                return Ok(None);
            }
        }
    }

    /// Reads the next record batch into `pending`. `false` only at the end of the file.
    fn load_next_batch(&mut self) -> Result<bool, String> {
        self.budget.check_process()?;
        let Some(batch) = self.batches.next() else {
            return Ok(false);
        };
        let batch = batch
            .map_err(|err| format!("corrupt parquet row group in {}: {err}", self.describe()))?;
        let arrow_bytes = batch.get_array_memory_size();
        let pending_bytes = self.pending.capacity() * std::mem::size_of::<ReplayEvent>();
        self.budget.account(&mut self.reserved_bytes, pending_bytes, arrow_bytes, 0)?;
        let row_start = self.row_in_file;
        let context = self.describe();
        let mut decoded = match self.format {
            ParquetSegmentFormat::Clob => events_from_clob_batch(&batch, &self.sha, row_start),
            ParquetSegmentFormat::Archive => {
                events_from_archive_batch(&batch, &self.sha, &mut self.row_in_file)
            }
            ParquetSegmentFormat::CaptureV2 => events_from_v2_batch(&batch, &self.sha, row_start),
        }
        .map_err(|err| format!("unreadable parquet rows in {context}: {err}"))?;
        if !matches!(self.format, ParquetSegmentFormat::Archive) {
            self.row_in_file += batch.num_rows() as u32;
        }
        let decoded_storage = decoded.capacity() * std::mem::size_of::<ReplayEvent>();
        let decoded_heap = decoded.iter().map(event_heap_bytes).sum::<usize>();
        self.budget.account(
            &mut self.reserved_bytes, pending_bytes, arrow_bytes, decoded_storage + decoded_heap,
        )?;
        decoded.sort_unstable_by(cmp_events);
        decoded.retain(|event| keep_event(event, &self.filter));
        self.pending.reserve(decoded.len());
        let pending_bytes = self.pending.capacity() * std::mem::size_of::<ReplayEvent>();
        self.budget.account(
            &mut self.reserved_bytes, pending_bytes + decoded_heap, arrow_bytes, decoded_storage,
        )?;
        for event in decoded {
            self.pending.push_back(event);
        }
        drop(batch);
        // A batch was read. It may hold no row of this replay (rows before the window,
        // rows of other markets): the segment still continues after it.
        Ok(true)
    }

    /// Segment plus the requested markets/window, so a damaged file is never reported
    /// as a nameless error.
    pub fn describe(&self) -> String {
        let markets = if self.filter.conditions.is_empty() {
            "any market".to_string()
        } else {
            self.filter.conditions.join(",")
        };
        let window = match (self.filter.from_ms, self.filter.to_ms) {
            (Some(from), Some(to)) => format!("{from}..{to} ms"),
            (Some(from), None) => format!("from {from} ms"),
            (None, Some(to)) => format!("until {to} ms"),
            (None, None) => "whole archive".into(),
        };
        format!("{} [{markets}, {window}]", self.path.display())
    }
}

pub fn list_sorted_parquet_paths(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk_parquet(root, &mut files);
    files.sort();
    files
        .into_iter()
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
        .collect()
}

fn event_key_cmp(event: &ReplayEvent, key: &EventOrderKey) -> std::cmp::Ordering {
    event
        .ts_ms
        .cmp(&key.ts_ms)
        .then(event.ordinal.cmp(&key.ordinal))
        .then(event.segment_sha.cmp(&key.segment_sha))
        .then(event.row_index.cmp(&key.row_index))
}

impl Drop for StreamingSegmentReader {
    fn drop(&mut self) {
        self.budget.memory.lock().expect("stream memory lock").reserved -= self.reserved_bytes;
        record_reader_closed();
    }
}

fn walk_parquet(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some("catalog") {
                continue;
            }
            walk_parquet(&path, out);
        } else {
            out.push(path);
        }
    }
}
