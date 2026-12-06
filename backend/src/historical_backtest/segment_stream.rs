//! Incremental Parquet segment reader (record batches only; never full segment Vec).

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};

use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::{Deserialize, Serialize};

use super::replay::{
    cmp_events, events_from_archive_batch, events_from_clob_batch, keep_event, parquet_segment_format,
    ParquetSegmentFormat, EventFilter, ReplayEvent,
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
}

impl StreamBudget {
    pub fn from_limits(limits: &crate::historical_replay::ReplayLimits) -> Self {
        let jobs = limits.max_concurrent_jobs.max(1) as u64;
        Self {
            max_batch_rows: limits.max_parquet_batch_rows,
            per_job_bytes: limits.memory_budget_bytes / jobs,
            max_merge_fan_in: limits.max_merge_fan_in.max(2),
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

    pub fn check_before_batch(&self, batch_rows: usize) -> Result<(), String> {
        let estimate = batch_rows.saturating_mul(512) as u64;
        let rss = process_rss_bytes().unwrap_or(0);
        if rss.saturating_add(estimate) > self.per_job_bytes {
            return Err(format!(
                "replay memory budget would be exceeded (rss {rss} + batch ~{estimate} > {} per job)",
                self.per_job_bytes
            ));
        }
        Ok(())
    }

    pub fn check_segment_open(&self, segment_count: usize) -> Result<(), String> {
        let estimate = segment_count.saturating_mul(self.max_batch_rows).saturating_mul(512) as u64;
        let rss = process_rss_bytes().unwrap_or(0);
        if rss.saturating_add(estimate) > self.per_job_bytes {
            return Err(format!(
                "replay cannot open {segment_count} streaming segments within per-job memory budget {} (rss {rss}, need ~{estimate})",
                self.per_job_bytes
            ));
        }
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
    #[derive(serde::Deserialize)]
    struct Seal {
        sha256: String,
    }
    let manifest = crate::clob_capture::manifest_path(path);
    let bytes = std::fs::read(manifest).ok()?;
    let seal: Seal = serde_json::from_slice(&bytes).ok()?;
    let sha = seal.sha256.to_ascii_lowercase();
    (sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(sha)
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

    fn load_next_batch(&mut self) -> Result<bool, String> {
        let Some(batch) = self.batches.next() else {
            return Ok(false);
        };
        let batch = batch.map_err(|err| {
            format!(
                "corrupt parquet row group in {}: {err}",
                self.describe()
            )
        })?;
        self.budget.check_before_batch(batch.num_rows())?;
        let row_start = self.row_in_file;
        let context = self.describe();
        let mut decoded = match self.format {
            ParquetSegmentFormat::Clob => events_from_clob_batch(&batch, &self.sha, row_start),
            ParquetSegmentFormat::Archive => {
                events_from_archive_batch(&batch, &self.sha, &mut self.row_in_file)
            }
        }
        .map_err(|err| format!("unreadable parquet rows in {context}: {err}"))?;
        if matches!(self.format, ParquetSegmentFormat::Clob) {
            self.row_in_file += batch.num_rows() as u32;
        }
        decoded.sort_by(cmp_events);
        decoded.retain(|event| keep_event(event, &self.filter));
        for event in decoded {
            self.pending.push_back(event);
        }
        drop(batch);
        Ok(!self.pending.is_empty())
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