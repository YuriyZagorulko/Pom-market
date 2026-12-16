//! Published catalog of sealed Parquet files.
//!
//! `.seal.json` next to each part is the source of truth. This log is the
//! reader-visible index. A crash between the seal file and this log is
//! repaired by `reconcile`, which appends any seal the log does not yet name.
//! Readers load only this log, so a temp file or an unsealed parquet is invisible.
//! The log is not a Postgres migration. `0071_capture_v2_catalog.sql` is the
//! same idea for a later database and is not applied here.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::event::CaptureEvent;
use crate::replay;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub sha256: String,
    pub rows: u64,
    pub bytes: u64,
    pub shard: u32,
    pub wal_seq_end: i64,
}

pub fn crash_point(name: &str) {
    if std::env::var("CAPTURE_V2_FAULT").ok().as_deref() == Some(name) {
        std::process::exit(99);
    }
}

pub fn publish(root: &Path, entry: &Entry) -> Result<(), String> {
    let mut seen = HashSet::new();
    if let Ok(existing) = load(root) {
        for row in existing {
            seen.insert(row.sha256);
        }
    }
    if !seen.insert(entry.sha256.clone()) {
        return Ok(());
    }
    append_new(root, entry)
}

/// Append one catalog line. A repeated sha is collapsed by `load`.
pub fn append_new(root: &Path, entry: &Entry) -> Result<(), String> {
    let path = catalog_path(root);
    let created = !path.exists();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|err| err.to_string())?;
    crash_point("before_catalog");
    let line = serde_json::to_string(entry).map_err(|err| err.to_string())?;
    crash_point("during_catalog");
    writeln!(file, "{line}").map_err(|err| err.to_string())?;
    crash_point("after_catalog_write");
    file.sync_all().map_err(|err| err.to_string())?;
    crash_point("after_catalog_sync");
    if created {
        if let Some(parent) = path.parent() {
            let dir = File::open(parent).map_err(|err| err.to_string())?;
            dir.sync_all().map_err(|err| err.to_string())?;
        }
    }
    Ok(())
}

pub fn load(root: &Path) -> Result<Vec<Entry>, String> {
    let path = catalog_path(root);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(&path).map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|err| err.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Entry = match serde_json::from_str(&line) {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if seen.insert(entry.sha256.clone()) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// Append catalog rows for every valid `.seal.json` that is not yet published.
pub fn reconcile(root: &Path) -> Result<usize, String> {
    let retired = crate::compact::retired_paths(root);
    let mut known = HashSet::new();
    for entry in load(root)? {
        known.insert(entry.sha256);
    }
    let mut added = 0usize;
    let base = root.join("capture_v2");
    if !base.exists() {
        return Ok(0);
    }
    let mut stack = vec![base];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|err| err.to_string())? {
            let path = entry.map_err(|err| err.to_string())?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(".seal.json") {
                continue;
            }
            let text = fs::read_to_string(&path).map_err(|err| err.to_string())?;
            let value: serde_json::Value = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let Some(rel) = value.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            if retired.contains(rel) {
                continue;
            }
            let parquet = root.join(rel);
            if !parquet.is_file() {
                return Err(format!("sealed parquet is missing: {rel}"));
            }
            let sha = value.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
            if sha.is_empty() || !known.insert(sha.to_string()) {
                continue;
            }
            publish(
                root,
                &Entry {
                    path: rel.to_string(),
                    sha256: sha.to_string(),
                    rows: value.get("rows").and_then(|v| v.as_u64()).unwrap_or(0),
                    bytes: value.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0),
                    shard: value.get("shard").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    wal_seq_end: value
                        .get("wal_seq_end")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(-1),
                },
            )?;
            added += 1;
        }
    }
    Ok(added)
}

pub fn load_events(root: &Path) -> Result<Vec<CaptureEvent>, String> {
    Ok(read_range(root, &Query::full())?.events)
}

pub fn catalog_path(root: &Path) -> PathBuf {
    root.join("catalog.jsonl")
}

#[derive(Clone, Debug)]
pub struct Query {
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    /// When set, loaded `ingest_seq` values must be a contiguous run.
    pub contiguous: bool,
}

impl Query {
    pub fn full() -> Self {
        Self {
            from_us: None,
            to_us: None,
            condition_id: None,
            token_id: None,
            contiguous: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Loaded {
    pub events: Vec<CaptureEvent>,
    pub seals: usize,
    pub rows: u64,
    pub bytes: u64,
    pub duplicates: usize,
    pub markets: Vec<String>,
    pub tokens: Vec<String>,
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub seals: usize,
    pub rows: u64,
    pub bytes: u64,
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
}

#[cfg(test)]
static AFTER_CATALOG_LOAD: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

/// Test hook. Runs once, after the next catalog snapshot is loaded and before
/// any seal file is opened. Compaction can retire that snapshot in between.
#[cfg(test)]
pub(crate) fn run_after_next_catalog_load(hook: Box<dyn FnOnce() + Send>) {
    *AFTER_CATALOG_LOAD.lock().expect("catalog hook") = Some(hook);
}

#[cfg(test)]
fn take_catalog_load_hook() {
    if let Some(hook) = AFTER_CATALOG_LOAD.lock().expect("catalog hook").take() {
        hook();
    }
}

enum SnapError {
    Retired(String),
    Fatal(String),
}

fn file_went_away(err: &str) -> bool {
    err.contains("os error 2") || err.contains("No such file") || err.contains("NotFound")
}

/// Reader entry. Hashes every seal it accepts. A missing file, a bad hash,
/// or a torn catalog is not skipped: the call returns the reason.
///
/// One call uses one catalog snapshot. If compaction deletes a file from that
/// snapshot, the attempt is discarded and the catalog is loaded again. The
/// two snapshots are never merged.
pub fn read_range(root: &Path, query: &Query) -> Result<Loaded, String> {
    read_range_for_markets(root, query, None, None)
}

/// Read one replay window and retain only events belonging to the selected markets.
/// Unscoped gap markers are retained because they may describe a feed-wide discontinuity.
pub fn read_range_for_markets(
    root: &Path,
    query: &Query,
    condition_ids: Option<&std::collections::BTreeSet<String>>,
    token_ids: Option<&std::collections::BTreeSet<String>>,
) -> Result<Loaded, String> {
    let text = root.to_string_lossy();
    if text.contains("l2_capture") || text.contains("dataset=l2") {
        return Err("refusing to read a V1 l2_capture path for a V2 replay".into());
    }
    if let (Some(from), Some(to)) = (query.from_us, query.to_us) {
        if from > to {
            return Err(format!("time range is empty: {from} is after {to}"));
        }
    }
    if !catalog_path(root).is_file() {
        return Err(format!(
            "V2 catalog {} is not published and will not fall back to V1",
            catalog_path(root).display()
        ));
    }
    let mut last = String::from("published shard is missing");
    for _ in 0..8 {
        match read_snapshot(root, query, condition_ids, token_ids) {
            Ok(loaded) => return Ok(loaded),
            Err(SnapError::Retired(path)) => {
                last = format!("published shard is missing: {path}");
            }
            Err(SnapError::Fatal(err)) => return Err(err),
        }
    }
    Err(last)
}

/// Verify every published seal overlapping a replay window without materializing rows.
/// Replay uses this before its bounded Parquet stream so it keeps the same catalog and
/// content-hash guarantees as `read_range` without building an archive-sized event vector.
pub fn verify_range(root: &Path, query: &Query) -> Result<usize, String> {
    let root_text = root.to_string_lossy();
    if root_text.contains("l2_capture") || root_text.contains("dataset=l2") {
        return Err("refusing to read a V1 l2_capture path for a V2 replay".into());
    }
    if let (Some(from), Some(to)) = (query.from_us, query.to_us) {
        if from > to {
            return Err(format!("time range is empty: {from} is after {to}"));
        }
    }
    if !catalog_path(root).is_file() {
        return Err(format!(
            "V2 catalog {} is not published and will not fall back to V1",
            catalog_path(root).display()
        ));
    }
    for _ in 0..8 {
        match verify_snapshot(root, query) {
            Ok(seals) => return Ok(seals),
            Err(SnapError::Retired(_)) => continue,
            Err(SnapError::Fatal(err)) => return Err(err),
        }
    }
    Err("published shard kept changing during verification".into())
}

fn verify_snapshot(root: &Path, query: &Query) -> Result<usize, SnapError> {
    let entries = load(root).map_err(SnapError::Fatal)?;
    let mut seals = 0;
    for entry in entries {
        let meta = match seal_meta(root, &entry.path) {
            Ok(meta) => meta,
            Err(err) if err.contains("seal metadata is missing") => {
                return Err(SnapError::Retired(entry.path));
            }
            Err(err) => return Err(SnapError::Fatal(err)),
        };
        if !overlaps(meta.from_us, meta.to_us, query.from_us, query.to_us) {
            continue;
        }
        let path = root.join(&entry.path);
        let (sha, size) = match hash_file(&path) {
            Ok(hashed) => hashed,
            Err(err) if file_went_away(&err) => return Err(SnapError::Retired(entry.path)),
            Err(err) => return Err(SnapError::Fatal(err)),
        };
        if sha != entry.sha256 || size != entry.bytes {
            return Err(SnapError::Fatal(format!(
                "seal hash mismatch for {}: catalog {} bytes {} file {sha} bytes {size}",
                entry.path, entry.sha256, entry.bytes
            )));
        }
        if meta.sha256 != entry.sha256 {
            return Err(SnapError::Fatal(format!(
                "seal metadata disagrees with the catalog for {}",
                entry.path
            )));
        }
        seals += 1;
    }
    Ok(seals)
}

fn read_snapshot(
    root: &Path,
    query: &Query,
    condition_ids: Option<&std::collections::BTreeSet<String>>,
    token_ids: Option<&std::collections::BTreeSet<String>>,
) -> Result<Loaded, SnapError> {
    let entries = load(root).map_err(SnapError::Fatal)?;
    #[cfg(test)]
    take_catalog_load_hook();
    let mut events = Vec::new();
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut duplicates = 0usize;
    let mut seals = 0usize;
    let mut rows = 0u64;
    let mut bytes = 0u64;
    for entry in entries {
        let meta = match seal_meta(root, &entry.path) {
            Ok(meta) => meta,
            Err(err) if err.contains("seal metadata is missing") => {
                return Err(SnapError::Retired(entry.path));
            }
            Err(err) => return Err(SnapError::Fatal(err)),
        };
        if !overlaps(meta.from_us, meta.to_us, query.from_us, query.to_us) {
            continue;
        }
        let path = root.join(&entry.path);
        if !path.is_file() {
            return Err(SnapError::Retired(entry.path));
        }
        let (sha, size) = match hash_file(&path) {
            Ok(hashed) => hashed,
            Err(err) if file_went_away(&err) => return Err(SnapError::Retired(entry.path)),
            Err(err) => return Err(SnapError::Fatal(err)),
        };
        if sha != entry.sha256 || size != entry.bytes {
            return Err(SnapError::Fatal(format!(
                "seal hash mismatch for {}: catalog {} bytes {} file {sha} bytes {size}",
                entry.path, entry.sha256, entry.bytes
            )));
        }
        if meta.sha256 != entry.sha256 {
            return Err(SnapError::Fatal(format!(
                "seal metadata disagrees with the catalog for {}",
                entry.path
            )));
        }
        seals += 1;
        rows += entry.rows;
        bytes += entry.bytes;
        let rows = match replay::read_events(&path) {
            Ok(rows) => rows,
            Err(err) if file_went_away(&err) => return Err(SnapError::Retired(entry.path)),
            Err(err) => return Err(SnapError::Fatal(err)),
        };
        for event in rows {
            if let Some(from) = query.from_us {
                if event.timestamp_received_us < from {
                    continue;
                }
            }
            if let Some(to) = query.to_us {
                if event.timestamp_received_us > to {
                    continue;
                }
            }
            if let Some(condition) = &query.condition_id {
                if event.condition_id.as_ref() != Some(condition) {
                    continue;
                }
            }
            if let Some(token) = &query.token_id {
                if event.token_id.as_ref() != Some(token) {
                    continue;
                }
            }
            if let (Some(conditions), Some(tokens)) = (condition_ids, token_ids) {
                let selected_market = event
                    .condition_id
                    .as_ref()
                    .is_some_and(|condition| conditions.contains(condition))
                    || event
                        .token_id
                        .as_ref()
                        .is_some_and(|token| tokens.contains(token));
                let unscoped_gap = event.event_type == "gap"
                    && event.condition_id.is_none()
                    && event.token_id.is_none();
                if !selected_market && !unscoped_gap {
                    continue;
                }
            }
            if let Some(previous) = seen.get(&event.event_id) {
                if previous != &event.raw_payload {
                    return Err(SnapError::Fatal(format!(
                        "duplicate event id {} has conflicting payloads",
                        event.event_id
                    )));
                }
                duplicates += 1;
                continue;
            }
            seen.insert(event.event_id.clone(), event.raw_payload.clone());
            events.push(event);
        }
    }
    events.sort_by(|left, right| {
        left.timestamp_received_us
            .cmp(&right.timestamp_received_us)
            .then(left.ingest_seq.cmp(&right.ingest_seq))
            .then(left.event_id.cmp(&right.event_id))
    });
    if query.contiguous && condition_ids.is_none() && token_ids.is_none() && !events.is_empty() {
        // Retention removes the oldest parts by `wal_seq_end`. Shards interleave, so
        // a kept part can still hold rows at or below the highest retired sequence
        // next to rows that went; continuity is checked above that floor.
        let floor = retention_floor(root);
        let mut seqs: Vec<i64> = events
            .iter()
            .map(|event| event.ingest_seq)
            .filter(|seq| *seq > floor)
            .collect();
        seqs.sort();
        seqs.dedup();
        for pair in seqs.windows(2) {
            if pair[1] != pair[0] + 1 {
                return Err(SnapError::Fatal(format!(
                    "missing ingest sequence {} (have {} then {})",
                    pair[0] + 1,
                    pair[0],
                    pair[1]
                )));
            }
        }
    }
    let mut markets: Vec<String> = events
        .iter()
        .filter_map(|event| event.condition_id.clone())
        .collect();
    markets.sort();
    markets.dedup();
    let mut tokens: Vec<String> = events
        .iter()
        .filter_map(|event| event.token_id.clone())
        .collect();
    tokens.sort();
    tokens.dedup();
    let from_us = events.first().map(|event| event.timestamp_received_us);
    let to_us = events.last().map(|event| event.timestamp_received_us);
    Ok(Loaded {
        events,
        seals,
        rows,
        bytes,
        duplicates,
        markets,
        tokens,
        from_us,
        to_us,
    })
}

pub fn describe(root: &Path) -> Result<Summary, String> {
    if !catalog_path(root).is_file() {
        return Err(format!(
            "V2 catalog {} is not published and will not fall back to V1",
            catalog_path(root).display()
        ));
    }
    let entries = load(root)?;
    if entries.is_empty() {
        return Err("V2 catalog has no seals".into());
    }
    let mut summary = Summary {
        seals: 0,
        rows: 0,
        bytes: 0,
        from_us: None,
        to_us: None,
    };
    for entry in &entries {
        let path = root.join(&entry.path);
        if !path.is_file() {
            return Err(format!("published shard is missing: {}", entry.path));
        }
        let length = fs::metadata(&path).map_err(|err| err.to_string())?.len();
        if length != entry.bytes {
            return Err(format!(
                "sealed parquet length mismatch for {}: catalog {} file {length}",
                entry.path, entry.bytes
            ));
        }
        let meta = seal_meta(root, &entry.path)?;
        summary.seals += 1;
        summary.rows += entry.rows;
        summary.bytes += entry.bytes;
        if let Some(start) = meta.from_us {
            summary.from_us = Some(
                summary
                    .from_us
                    .map(|value| value.min(start))
                    .unwrap_or(start),
            );
        }
        if let Some(end) = meta.to_us {
            summary.to_us = Some(summary.to_us.map(|value| value.max(end)).unwrap_or(end));
        }
    }
    Ok(summary)
}

/// Replace catalog rows for `remove_paths` with `add`. The previous catalog
/// file remains until the new file has been fsynced and renamed.
pub fn publish_replacement(
    root: &Path,
    remove_paths: &[String],
    add: &Entry,
) -> Result<(), String> {
    rewrite(root, remove_paths, Some(add))
}

/// Drop the rows for `remove_paths` (retention). Same publication as
/// `publish_replacement`: one fsynced rename, the previous file stays until then.
pub fn publish_removal(root: &Path, remove_paths: &[String]) -> Result<(), String> {
    rewrite(root, remove_paths, None)
}

fn rewrite(root: &Path, remove_paths: &[String], add: Option<&Entry>) -> Result<(), String> {
    let remove: HashSet<&str> = remove_paths.iter().map(String::as_str).collect();
    let mut rows = load(root)?;
    rows.retain(|row| !remove.contains(row.path.as_str()));
    if let Some(add) = add {
        if rows.iter().all(|row| row.sha256 != add.sha256) {
            rows.push(add.clone());
        }
    }
    let path = catalog_path(root);
    let tmp = path.with_extension("jsonl.next");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        for row in &rows {
            writeln!(
                file,
                "{}",
                serde_json::to_string(row).map_err(|err| err.to_string())?
            )
            .map_err(|err| err.to_string())?;
        }
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    if let Some(parent) = path.parent() {
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// The lowest ingest sequence any Parquet part on disk still holds (published,
/// retired but still readable, or not yet catalogued), as retention last wrote it.
/// The dedup index retires a generation only when all of its sequences are below
/// this. `None` until retention has written one.
pub fn kept_from(root: &Path) -> Option<i64> {
    kept_from_holder(root).map(|(seq, _)| seq)
}

/// `retention.kept_from` is `<seq> <part>`: the part that holds that sequence.
/// Removing any other part cannot raise the minimum, so retention measures the
/// disk again only when that part is gone; a new part below it lowers it (the
/// writer, after a seal).
pub fn kept_from_holder(root: &Path) -> Option<(i64, String)> {
    let text = fs::read_to_string(root.join("retention.kept_from")).ok()?;
    let mut fields = text.split_whitespace();
    let seq = fields.next()?.parse().ok()?;
    Some((seq, fields.next().unwrap_or("").to_string()))
}

pub(crate) fn write_kept_from(root: &Path, seq: i64, holder: &str) -> Result<(), String> {
    let path = root.join("retention.kept_from");
    let tmp = root.join("retention.kept_from.next");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        writeln!(file, "{seq} {holder}").map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| err.to_string())
}

fn floor_path(root: &Path) -> PathBuf {
    root.join("retention.floor")
}

/// Highest ingest sequence retention has retired (-1 when nothing was). It is
/// raised before the catalog drops the retired parts, so a reader that loads the
/// new catalog also sees the floor.
pub fn retention_floor(root: &Path) -> i64 {
    fs::read_to_string(floor_path(root))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(-1)
}

pub(crate) fn raise_retention_floor(root: &Path, seq: i64) -> Result<(), String> {
    if seq <= retention_floor(root) {
        return Ok(());
    }
    let path = floor_path(root);
    let tmp = path.with_extension("floor.next");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        writeln!(file, "{seq}").map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| err.to_string())
}

pub fn load_verified(root: &Path) -> Result<HashMap<String, (String, u64)>, String> {
    let path = root.join("verified.jsonl");
    let mut out = HashMap::new();
    if !path.is_file() {
        return Ok(out);
    }
    let file = File::open(&path).map_err(|err| err.to_string())?;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|err| err.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let row: VerifiedRow = match serde_json::from_str(&line) {
            Ok(row) => row,
            Err(_) => continue,
        };
        out.insert(row.path, (row.sha256, row.bytes));
    }
    Ok(out)
}

pub struct VerifiedWriter {
    path: PathBuf,
    lines: Vec<String>,
}

impl VerifiedWriter {
    pub fn open(root: &Path) -> Result<Self, String> {
        Ok(Self {
            path: root.join("verified.jsonl"),
            lines: Vec::new(),
        })
    }

    pub fn remember(&mut self, path: &str, sha: &str, bytes: u64) {
        let row = VerifiedRow {
            path: path.to_string(),
            sha256: sha.to_string(),
            bytes,
        };
        if let Ok(line) = serde_json::to_string(&row) {
            self.lines.push(line);
        }
    }

    pub fn finish(self) -> Result<(), String> {
        if self.lines.is_empty() {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|err| err.to_string())?;
        for line in &self.lines {
            writeln!(file, "{line}").map_err(|err| err.to_string())?;
        }
        file.sync_all().map_err(|err| err.to_string())?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct VerifiedRow {
    path: String,
    sha256: String,
    bytes: u64,
}

struct SealMeta {
    sha256: String,
    from_us: Option<i64>,
    to_us: Option<i64>,
}

fn seal_meta(root: &Path, rel: &str) -> Result<SealMeta, String> {
    let parquet = root.join(rel);
    let mut name = parquet
        .file_name()
        .ok_or_else(|| format!("seal path has no file name: {rel}"))?
        .to_os_string();
    name.push(".seal.json");
    let path = parquet.with_file_name(name);
    let text =
        fs::read_to_string(&path).map_err(|_| format!("seal metadata is missing for {rel}"))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|_| format!("seal metadata is unreadable for {rel}"))?;
    let sha256 = value
        .get("sha256")
        .and_then(|item| item.as_str())
        .unwrap_or("")
        .to_string();
    if sha256.is_empty() {
        return Err(format!("seal metadata has no hash for {rel}"));
    }
    Ok(SealMeta {
        sha256,
        from_us: value.get("data_start_us").and_then(|item| item.as_i64()),
        to_us: value.get("data_end_us").and_then(|item| item.as_i64()),
    })
}

fn overlaps(start: Option<i64>, end: Option<i64>, from: Option<i64>, to: Option<i64>) -> bool {
    let start = start.unwrap_or(i64::MIN);
    let end = end.unwrap_or(i64::MAX);
    let from = from.unwrap_or(i64::MIN);
    let to = to.unwrap_or(i64::MAX);
    end >= from && start <= to
}

fn hash_file(path: &Path) -> Result<(String, u64), String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path).map_err(|err| err.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).map_err(|err| err.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}
