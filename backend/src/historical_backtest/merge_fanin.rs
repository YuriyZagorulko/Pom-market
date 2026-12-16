//! Hierarchical fan-in merge when leaf segment count exceeds `max_fan_in`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::merge_stats::record_heap_size;
use super::replay::{cmp_events, EventFilter, ReplayEvent};
use super::segment_stream::{
    EventOrderKey, SegmentPosition, StreamBudget, StreamingSegmentReader, TapeCursor,
};

#[derive(Clone)]
enum Source {
    Parquet {
        paths: Vec<PathBuf>,
        base_index: usize,
    },
    Jsonl(PathBuf),
}

impl Source {
    fn cleanup(&self) {
        if let Source::Jsonl(path) = self {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FanInPrepSnapshot {
    pub segments_total: u64,
    pub segments_merged: u64,
    pub intermediate_runs_created: u64,
    pub disk_used_bytes: u64,
    pub disk_limit_bytes: u64,
    pub elapsed_ms: u64,
}

pub type FanInPrepListener = Box<dyn FnMut(FanInPrepSnapshot)>;

/// Error returned when a stop request interrupts dataset preparation.
pub const CANCELLED_MSG: &str = "dataset preparation cancelled";

fn dir_disk_bytes(dir: &Path) -> u64 {
    let Ok(read) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn check_disk_budget(work_dir: &Path, limit_bytes: u64) -> Result<(), String> {
    if limit_bytes == 0 {
        return Ok(());
    }
    let used = dir_disk_bytes(work_dir);
    if used > limit_bytes {
        return Err(format!(
            "replay fan-in temp disk {used} bytes exceeds limit {limit_bytes}"
        ));
    }
    Ok(())
}

struct JsonlReader {
    lines: std::io::Lines<BufReader<File>>,
    exhausted: bool,
}

impl JsonlReader {
    fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        Ok(Self {
            lines: BufReader::new(file).lines(),
            exhausted: false,
        })
    }

    fn next_event(&mut self) -> Result<Option<ReplayEvent>, String> {
        if self.exhausted {
            return Ok(None);
        }
        while let Some(line) = self.lines.next() {
            let line = line.map_err(|e| e.to_string())?;
            if line.trim().is_empty() {
                continue;
            }
            let event: ReplayEvent = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            return Ok(Some(event));
        }
        self.exhausted = true;
        Ok(None)
    }
}

struct ParquetHead {
    reader: StreamingSegmentReader,
    leaf_index: usize,
}

struct JsonlHead {
    reader: JsonlReader,
}

enum Head {
    Parquet(ParquetHead),
    Jsonl(JsonlHead),
}

struct HeapEntry {
    head_index: usize,
    event: ReplayEvent,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for HeapEntry {}
impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_events(&other.event, &self.event)
    }
}

fn open_heads(
    sources: &[Source],
    filter: &EventFilter,
    budget: &StreamBudget,
    cursor: Option<&TapeCursor>,
) -> Result<(BinaryHeap<HeapEntry>, Vec<Option<Head>>), String> {
    let reader_count = sources
        .iter()
        .map(|source| match source {
            Source::Parquet { paths, .. } => paths.len(),
            Source::Jsonl(_) => 1,
        })
        .sum();
    budget.check_active_readers(reader_count)?;
    let mut heads: Vec<Option<Head>> = Vec::new();
    let mut heap = BinaryHeap::new();
    for source in sources {
        match source {
            Source::Parquet { paths, base_index } => {
                for (offset, path) in paths.iter().enumerate() {
                    let leaf_index = base_index + offset;
                    let mut reader = StreamingSegmentReader::open(
                        path.clone(),
                        leaf_index,
                        filter,
                        budget.clone(),
                    )?;
                    if let Some(cursor) = cursor {
                        if leaf_index < cursor.segment_positions.len() {
                            let pos = &cursor.segment_positions[leaf_index];
                            if pos.segment_sha != reader.segment_sha() {
                                return Err(format!("segment sha mismatch at leaf {leaf_index}"));
                            }
                            if pos.exhausted {
                                reader.mark_exhausted();
                            } else if pos.next_row_index > 0 {
                                reader.seek_to_row(pos.next_row_index)?;
                            }
                        }
                        reader.seek_after(&cursor.last_key)?;
                    }
                    let head_index = heads.len();
                    if let Some(event) = reader.next_event()? {
                        heap.push(HeapEntry { head_index, event });
                        heads.push(Some(Head::Parquet(ParquetHead { reader, leaf_index })));
                    } else {
                        heads.push(None);
                    }
                }
            }
            Source::Jsonl(path) => {
                let mut reader = JsonlReader::open(path)?;
                let head_index = heads.len();
                if let Some(event) = reader.next_event()? {
                    heap.push(HeapEntry { head_index, event });
                    heads.push(Some(Head::Jsonl(JsonlHead { reader })));
                } else {
                    heads.push(None);
                }
            }
        }
    }
    record_heap_size(heap.len());
    Ok((heap, heads))
}

fn merge_sources_to_jsonl(
    sources: &[Source],
    filter: &EventFilter,
    budget: &StreamBudget,
    cursor: Option<&TapeCursor>,
    out_path: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let (mut heap, mut heads) = open_heads(sources, filter, budget, cursor)?;
    let mut file = BufWriter::new(File::create(out_path).map_err(|e| e.to_string())?);
    let mut written = 0u64;
    while let Some(entry) = heap.pop() {
        // Preparation can run for minutes on a large tape; honour stop requests.
        if written % 2048 == 0 && cancel() {
            return Err(CANCELLED_MSG.into());
        }
        written += 1;
        let line = serde_json::to_string(&entry.event).map_err(|e| e.to_string())?;
        writeln!(file, "{line}").map_err(|e| e.to_string())?;
        let head_index = entry.head_index;
        if let Some(head) = heads.get_mut(head_index).and_then(|h| h.as_mut()) {
            let next = match head {
                Head::Parquet(active) => active.reader.next_event()?,
                Head::Jsonl(active) => active.reader.next_event()?,
            };
            if let Some(event) = next {
                heap.push(HeapEntry { head_index, event });
                record_heap_size(heap.len());
            } else {
                *heads.get_mut(head_index).unwrap() = None;
            }
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn hierarchical_reduce(
    paths: Vec<PathBuf>,
    filter: &EventFilter,
    budget: &StreamBudget,
    fan_in: usize,
    work_dir: &Path,
    cursor: Option<&TapeCursor>,
    temp_disk_limit_bytes: u64,
    prep: &mut Option<FanInPrepListener>,
    cancel: &dyn Fn() -> bool,
) -> Result<Source, String> {
    if paths.is_empty() {
        return Ok(Source::Parquet {
            paths: vec![],
            base_index: 0,
        });
    }
    let segments_total = paths.len() as u64;
    let mut segments_merged = 0u64;
    let mut intermediate_runs_created = 0u64;
    let started = Instant::now();
    let mut emit_prep = |segments_merged: u64, intermediate_runs_created: u64| {
        if let Some(listener) = prep.as_deref_mut() {
            listener(FanInPrepSnapshot {
                segments_total,
                segments_merged,
                intermediate_runs_created,
                disk_used_bytes: dir_disk_bytes(work_dir),
                disk_limit_bytes: temp_disk_limit_bytes,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
    };
    let mut sources: Vec<Source> = paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| Source::Parquet {
            paths: vec![path],
            base_index: index,
        })
        .collect();
    emit_prep(segments_merged, intermediate_runs_created);
    let mut level = 0u32;
    while sources.len() > 1 {
        if cancel() {
            return Err(CANCELLED_MSG.into());
        }
        let mut next = Vec::new();
        for (group, chunk) in sources.chunks(fan_in).enumerate() {
            if cancel() {
                return Err(CANCELLED_MSG.into());
            }
            if chunk.len() == 1 {
                next.push(chunk[0].clone());
                continue;
            }
            let out = work_dir.join(format!("replay-l{level}-g{group}.jsonl"));
            merge_sources_to_jsonl(
                chunk,
                filter,
                budget,
                if level == 0 { cursor } else { None },
                &out,
                cancel,
            )?;
            intermediate_runs_created += 1;
            segments_merged = segments_merged.saturating_add(chunk.len() as u64);
            check_disk_budget(work_dir, temp_disk_limit_bytes)?;
            emit_prep(segments_merged, intermediate_runs_created);
            next.push(Source::Jsonl(out));
            for source in chunk {
                source.cleanup();
            }
        }
        sources = next;
        level += 1;
    }
    segments_merged = segments_merged.max(segments_total);
    emit_prep(segments_merged, intermediate_runs_created);
    Ok(sources.pop().expect("non-empty sources"))
}

pub struct FanInMergedReplay {
    sources: Vec<Source>,
    filter: EventFilter,
    budget: StreamBudget,
    work_dir: PathBuf,
    cursor: Option<TapeCursor>,
    heap: BinaryHeap<HeapEntry>,
    heads: Vec<Option<Head>>,
    events_yielded: u64,
    max_events: Option<u64>,
    last_key: Option<EventOrderKey>,
    chunks_total: u64,
    leaf_positions: Vec<SegmentPosition>,
    /// `segment_sha -> leaf_positions index`, so a merged (JSONL) head can still advance
    /// the per-leaf resume positions. Without it a fan-in cursor never moves and every
    /// resumed batch replays the tape from the same point.
    leaf_index_by_sha: BTreeMap<String, usize>,
}

impl FanInMergedReplay {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        paths: Vec<PathBuf>,
        filter: &EventFilter,
        budget: StreamBudget,
        fan_in: usize,
        max_events: Option<u64>,
        cursor: Option<&TapeCursor>,
        temp_disk_limit_bytes: u64,
        prep: &mut Option<FanInPrepListener>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let chunks_total = paths.len() as u64;
        let leaf_positions = if let Some(cursor) = cursor {
            cursor.segment_positions.clone()
        } else {
            paths
                .iter()
                .map(|path| SegmentPosition {
                    segment_sha: super::segment_stream::segment_identity(path),
                    next_row_index: 0,
                    exhausted: false,
                })
                .collect()
        };
        let work_dir = std::env::temp_dir().join(format!("replay-fanin-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
        let final_source = match hierarchical_reduce(
            paths,
            filter,
            &budget,
            fan_in,
            &work_dir,
            cursor,
            temp_disk_limit_bytes,
            prep,
            cancel,
        ) {
            Ok(source) => source,
            Err(err) => {
                // Never leak a partially written preparation directory.
                let _ = fs::remove_dir_all(&work_dir);
                return Err(err);
            }
        };
        let (heap, heads) =
            open_heads(std::slice::from_ref(&final_source), filter, &budget, cursor)?;
        let leaf_index_by_sha: BTreeMap<String, usize> = leaf_positions
            .iter()
            .enumerate()
            .filter(|(_, pos)| !pos.segment_sha.is_empty())
            .map(|(index, pos)| (pos.segment_sha.clone(), index))
            .collect();
        Ok(Self {
            sources: vec![final_source],
            filter: filter.clone(),
            budget,
            work_dir,
            cursor: cursor.cloned(),
            heap,
            heads,
            events_yielded: cursor.map(|c| c.events_consumed).unwrap_or(0),
            max_events,
            last_key: cursor.map(|c| c.last_key.clone()),
            chunks_total,
            leaf_positions,
            leaf_index_by_sha,
        })
    }

    pub fn chunks_total(&self) -> u64 {
        self.chunks_total
    }

    pub fn events_yielded(&self) -> u64 {
        self.events_yielded
    }

    pub fn tape_cursor(&self, tape_fingerprint: String) -> TapeCursor {
        TapeCursor {
            tape_fingerprint,
            segment_positions: self.leaf_positions.clone(),
            last_key: self.last_key.clone().unwrap_or(EventOrderKey {
                ts_ms: 0,
                ordinal: 0,
                segment_sha: String::new(),
                row_index: 0,
            }),
            events_consumed: self.events_yielded,
        }
    }
}

impl Drop for FanInMergedReplay {
    fn drop(&mut self) {
        for source in &self.sources {
            source.cleanup();
        }
        let _ = fs::remove_dir_all(&self.work_dir);
    }
}

impl Iterator for FanInMergedReplay {
    type Item = Result<ReplayEvent, String>;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.heap.pop()?;
        if let Some(limit) = self.max_events {
            if self.events_yielded >= limit {
                return Some(Err(format!(
                    "streaming tape exceeded max events limit {limit}"
                )));
            }
        }
        let event = entry.event;
        self.last_key = Some(EventOrderKey::from_event(&event));
        if let Head::Parquet(active) = self.heads.get(entry.head_index)?.as_ref()? {
            if let Some(pos) = self.leaf_positions.get_mut(active.leaf_index) {
                pos.next_row_index = event.row_index.saturating_add(1);
                pos.segment_sha = event.segment_sha.clone();
            }
        } else if let Some(leaf) = self.leaf_index_by_sha.get(&event.segment_sha).copied() {
            // Merged (JSONL) or intermediate head: advance the *original* leaf position
            // from the event's own segment identity so the cursor keeps moving.
            if let Some(pos) = self.leaf_positions.get_mut(leaf) {
                pos.next_row_index = event.row_index.saturating_add(1);
                pos.exhausted = false;
            }
        }

        self.events_yielded += 1;
        let head_index = entry.head_index;
        if let Some(head) = self.heads.get_mut(head_index).and_then(|h| h.as_mut()) {
            let next = match head {
                Head::Parquet(active) => active.reader.next_event().transpose(),
                Head::Jsonl(active) => active.reader.next_event().transpose(),
            };
            match next {
                Some(Ok(event)) => {
                    self.heap.push(HeapEntry { head_index, event });
                    record_heap_size(self.heap.len());
                }
                Some(Err(err)) => return Some(Err(err)),
                None => {
                    if let Head::Parquet(active) = head {
                        if let Some(pos) = self.leaf_positions.get_mut(active.leaf_index) {
                            pos.exhausted = true;
                        }
                    }
                    self.heads[head_index] = None;
                }
            }
        }
        Some(Ok(event))
    }
}

/// Direct k-way merge for at most `fan_in` leaf parquet files.
pub struct DirectMergedReplay {
    heap: BinaryHeap<HeapEntry>,
    heads: Vec<Option<Head>>,
    events_yielded: u64,
    max_events: Option<u64>,
    last_key: Option<EventOrderKey>,
    leaf_positions: Vec<SegmentPosition>,
    chunks_total: u64,
}

impl DirectMergedReplay {
    pub fn open_paths(
        paths: Vec<PathBuf>,
        filter: &EventFilter,
        budget: StreamBudget,
        max_events: Option<u64>,
        cursor: Option<&TapeCursor>,
    ) -> Result<Self, String> {
        budget.check_active_readers(paths.len())?;
        let source = Source::Parquet {
            paths: paths.clone(),
            base_index: 0,
        };
        let leaf_positions = if let Some(cursor) = cursor {
            cursor.segment_positions.clone()
        } else {
            paths
                .iter()
                .map(|path| SegmentPosition {
                    segment_sha: super::segment_stream::segment_identity(path),
                    next_row_index: 0,
                    exhausted: false,
                })
                .collect()
        };
        let (heap, heads) = open_heads(std::slice::from_ref(&source), filter, &budget, cursor)?;
        Ok(Self {
            heap,
            heads,
            events_yielded: cursor.map(|c| c.events_consumed).unwrap_or(0),
            max_events,
            last_key: cursor.map(|c| c.last_key.clone()),
            leaf_positions,
            chunks_total: paths.len() as u64,
        })
    }

    pub fn chunks_total(&self) -> u64 {
        self.chunks_total
    }

    pub fn events_yielded(&self) -> u64 {
        self.events_yielded
    }

    pub fn tape_cursor(&self, tape_fingerprint: String) -> TapeCursor {
        TapeCursor {
            tape_fingerprint,
            segment_positions: self.leaf_positions.clone(),
            last_key: self.last_key.clone().unwrap_or(EventOrderKey {
                ts_ms: 0,
                ordinal: 0,
                segment_sha: String::new(),
                row_index: 0,
            }),
            events_consumed: self.events_yielded,
        }
    }
}

impl Iterator for DirectMergedReplay {
    type Item = Result<ReplayEvent, String>;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.heap.pop()?;
        if let Some(limit) = self.max_events {
            if self.events_yielded >= limit {
                return Some(Err(format!(
                    "streaming tape exceeded max events limit {limit}"
                )));
            }
        }
        let event = entry.event;
        self.last_key = Some(EventOrderKey::from_event(&event));
        if let Head::Parquet(active) = self.heads.get(entry.head_index)?.as_ref()? {
            if let Some(pos) = self.leaf_positions.get_mut(active.leaf_index) {
                pos.next_row_index = event.row_index.saturating_add(1);
                pos.segment_sha = event.segment_sha.clone();
            }
        }
        self.events_yielded += 1;
        let head_index = entry.head_index;
        if let Some(head) = self.heads.get_mut(head_index).and_then(|h| h.as_mut()) {
            let next = match head {
                Head::Parquet(active) => active.reader.next_event().transpose(),
                Head::Jsonl(active) => active.reader.next_event().transpose(),
            };
            match next {
                Some(Ok(next_event)) => {
                    self.heap.push(HeapEntry {
                        head_index,
                        event: next_event,
                    });
                    record_heap_size(self.heap.len());
                }
                Some(Err(err)) => return Some(Err(err)),
                None => {
                    if let Head::Parquet(active) = head {
                        if let Some(pos) = self.leaf_positions.get_mut(active.leaf_index) {
                            pos.exhausted = true;
                        }
                    }
                    self.heads[head_index] = None;
                }
            }
        }
        Some(Ok(event))
    }
}
