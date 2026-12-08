//! Merge small sealed Parquet files into larger ones.
//!
//! `.seal.json` stays the source of truth for a file's bytes. `catalog.jsonl`
//! is the reader index and is replaced with one fsynced rename. Source files
//! are deleted only after that catalog names the replacement and no longer
//! names the sources. `verified.jsonl` records hashes after they are checked.
//! It is not a reason to skip a hash, and it is not a second catalog.
//! Migration `0071` is not this catalog and is not written.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::{self, Entry};
use crate::event::{Codec, Layout};
use crate::replay;
use crate::store::{hash_file, seal_rows, Seal};

/// Files at or above this size are left alone. The measured one-hour capture
/// was 103 MB and 2,753 files, so this target is a few files per hour.
pub const TARGET_BYTES: u64 = 32 * 1024 * 1024;
pub const MIN_FILES: usize = 4;
pub const MAX_FILES: usize = 32;

/// Merged parquet is allowed to be larger than the sum of the inputs.
/// Snappy inputs can expand when they are rewritten. Two times the source
/// bytes covers that one output file, which is also the `.parquet.tmp`
/// written before the rename. Sources stay on disk until the catalog names
/// the replacement, so they are counted again.
pub const OUTPUT_EXPANSION: u64 = 2;

/// Seal JSON, the catalog temp file, and block-size rounding. This is not a
/// substitute for the source and output terms.
pub const SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes `statvfs` reported, and the bytes this batch refuses to start without.
///
/// `statvfs` is a preflight. It does not reserve space. A later write can
/// still fail, and that failure leaves the journal recoverable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceRequirement {
    pub path: String,
    pub available: u64,
    pub required: u64,
    pub source_bytes: u64,
    pub output_allowance: u64,
    pub margin: u64,
    pub expansion: u64,
    pub journal_existed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("insufficient space for compaction on {path}: need {required} bytes, {available} bytes free (source seals {source_bytes} bytes stay until the catalog is replaced, output allowance {output_allowance} bytes at {expansion}x for the temp parquet and the sealed parquet, safety margin {margin} bytes). statvfs is a preflight, not a reservation. {next}")]
    InsufficientSpace {
        path: String,
        available: u64,
        required: u64,
        source_bytes: u64,
        output_allowance: u64,
        margin: u64,
        expansion: u64,
        next: &'static str,
    },
    #[error("compaction free-space check failed for {path}: {message}. {next}")]
    Stat {
        path: String,
        message: String,
        next: &'static str,
    },
    #[error("{0}")]
    Other(String),
}

impl CompactError {
    fn other(err: impl ToString) -> Self {
        Self::Other(err.to_string())
    }
}

impl SpaceRequirement {
    fn into_error(self) -> CompactError {
        let next = if self.journal_existed {
            "The existing compaction journal was left unchanged."
        } else {
            "No compaction journal was written."
        };
        CompactError::InsufficientSpace {
            path: self.path,
            available: self.available,
            required: self.required,
            source_bytes: self.source_bytes,
            output_allowance: self.output_allowance,
            margin: self.margin,
            expansion: self.expansion,
            next,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub target_bytes: u64,
    pub min_files: usize,
    pub max_files: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target_bytes: TARGET_BYTES,
            min_files: MIN_FILES,
            max_files: MAX_FILES,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub batches: usize,
    pub sources: usize,
    pub output_files: usize,
    pub rows: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Journal {
    stage: String,
    sources: Vec<String>,
    output: String,
    shard: u32,
    part_no: u64,
    date: String,
    codec: String,
    layout: String,
}

pub fn run(root: &Path) -> Result<Report, CompactError> {
    run_with(root, &Options::default())
}

pub fn run_with(root: &Path, options: &Options) -> Result<Report, CompactError> {
    run_allocating(root, options, |shard, minimum| {
        crate::store::reserve_persisted(root, shard, minimum)
    })
}

/// `allocate(shard, minimum)` returns a part number that no live writer will use.
/// The number is reserved before this function writes `compact.journal`.
pub(crate) fn run_allocating<F>(
    root: &Path,
    options: &Options,
    mut allocate: F,
) -> Result<Report, CompactError>
where
    F: FnMut(u32, u64) -> Result<u64, String>,
{
    let mut report = Report::default();
    if let Some(journal) = read_journal(root).map_err(CompactError::other)? {
        if journal.stage == "planned" {
            let source_bytes = bytes_of_paths(root, &journal.sources)?;
            require_space(root, &journal.output, source_bytes, true)?;
        }
        finish(root, &journal, &mut report).map_err(CompactError::other)?;
    }
    while let Some(batch) = select(root, options, &mut allocate).map_err(CompactError::other)? {
        let source_bytes = batch
            .sources
            .iter()
            .fold(0u64, |sum, seal| sum.saturating_add(seal.bytes));
        let output = output_path(&batch.date, batch.shard, batch.part_no);
        require_space(root, &output, source_bytes, false)?;
        let journal = Journal {
            stage: "planned".into(),
            sources: batch.sources.iter().map(|seal| seal.path.clone()).collect(),
            output,
            shard: batch.shard,
            part_no: batch.part_no,
            date: batch.date.clone(),
            codec: batch.codec.clone(),
            layout: batch.layout.clone(),
        };
        write_journal(root, &journal).map_err(CompactError::other)?;
        finish(root, &journal, &mut report).map_err(CompactError::other)?;
    }
    Ok(report)
}

/// Free bytes required before this batch may write a journal or an output.
///
/// `source_bytes` is the sum of the selected parquet files. Each selected
/// file is smaller than `options.target_bytes`, and a batch holds at most
/// `options.max_files` of them, so this sum is bounded by that product when
/// the product fits in `u64`. `target_bytes == u64::MAX` means the caller
/// did not set a byte cap. The check then uses the selected files only.
pub fn required_free_bytes(source_bytes: u64) -> (u64, u64, u64) {
    let output_allowance = source_bytes.saturating_mul(OUTPUT_EXPANSION);
    let required = source_bytes
        .saturating_add(output_allowance)
        .saturating_add(SPACE_MARGIN_BYTES);
    (source_bytes, output_allowance, required)
}

struct Batch {
    sources: Vec<Seal>,
    shard: u32,
    date: String,
    part_no: u64,
    codec: String,
    layout: String,
}

fn select<F>(root: &Path, options: &Options, allocate: &mut F) -> Result<Option<Batch>, String>
where
    F: FnMut(u32, u64) -> Result<u64, String>,
{
    let published: std::collections::HashSet<String> = catalog::load(root)?
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    let mut seals = list_seals(root)?;
    seals.retain(|seal| published.contains(&seal.path) && seal.bytes < options.target_bytes);
    seals.sort_by(|left, right| {
        left.date
            .cmp(&right.date)
            .then(left.shard.cmp(&right.shard))
            .then(left.part_no.cmp(&right.part_no))
    });
    let mut index = 0;
    while index < seals.len() {
        let date = seals[index].date.clone();
        let shard = seals[index].shard;
        let mut group = Vec::new();
        while index < seals.len() && seals[index].date == date && seals[index].shard == shard {
            group.push(seals[index].clone());
            index += 1;
        }
        if group.len() < options.min_files.max(2) {
            continue;
        }
        let take = options.max_files.max(2).min(group.len());
        let sources: Vec<Seal> = group.into_iter().take(take).collect();
        let disk_max = list_seals(root)?
            .into_iter()
            .filter(|seal| seal.date == date && seal.shard == shard)
            .map(|seal| seal.part_no)
            .max()
            .unwrap_or(0);
        let part_no = allocate(shard, disk_max.saturating_add(1))?;
        let rel = output_path(&date, shard, part_no);
        if root.join(&rel).exists() {
            return Err(format!(
                "compaction refused to overwrite existing part {rel}"
            ));
        }
        return Ok(Some(Batch {
            codec: sources[0].codec.clone(),
            layout: sources[0].layout.clone(),
            sources,
            shard,
            date,
            part_no,
        }));
    }
    Ok(None)
}

fn finish(root: &Path, journal: &Journal, report: &mut Report) -> Result<(), String> {
    if journal.stage == "planned" {
        fault("before_output");
        remove_output(root, journal)?;
        let seals = list_seals(root)?;
        let sources: Vec<Seal> = journal
            .sources
            .iter()
            .map(|path| {
                seals
                    .iter()
                    .find(|seal| &seal.path == path)
                    .cloned()
                    .ok_or_else(|| format!("compaction source disappeared: {path}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut events = Vec::new();
        for seal in &sources {
            let path = root.join(&seal.path);
            let (sha, bytes) = hash_file(&path).map_err(|err| err.to_string())?;
            if sha != seal.sha256 || bytes != seal.bytes {
                return Err(format!("refusing to compact a mismatched seal {}", seal.path));
            }
            events.extend(replay::read_events(&path)?);
        }
        fault("during_output");
        events.sort_by(|left, right| {
            left.ingest_seq
                .cmp(&right.ingest_seq)
                .then(left.event_id.cmp(&right.event_id))
        });
        let mut kept = Vec::new();
        let mut previous = None;
        for event in events {
            if previous.as_ref() == Some(&event.event_id) {
                continue;
            }
            previous = Some(event.event_id.clone());
            kept.push(event);
        }
        let codec = if journal.codec.starts_with("zstd") {
            Codec::Zstd(1)
        } else {
            Codec::Snappy
        };
        let layout = if journal.layout == "raw" {
            Layout::Raw
        } else {
            Layout::Normalized
        };
        #[cfg(test)]
        if take_output_failure() {
            let tmp = root.join(&journal.output).with_extension("tmp");
            if let Some(parent) = tmp.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&tmp, b"partial");
            return Err("compaction output write failed after the free-space preflight".into());
        }
        let seal = seal_rows(
            root,
            &crate::store::event_schema(layout),
            codec,
            layout,
            journal.shard,
            journal.part_no,
            &kept,
            2048,
        )
        .map_err(|err| err.to_string())?;
        if seal.path != journal.output {
            return Err(format!(
                "compaction output {} did not match the journal {}",
                seal.path, journal.output
            ));
        }
        fault("after_publish_before_catalog");
        let mut published = journal.clone();
        published.stage = "published".into();
        write_journal(root, &published)?;
        return finish(root, &published, report);
    }
    if journal.stage == "published" {
        let output = load_seal(root, &journal.output)?;
        let entry = Entry {
            path: output.path.clone(),
            sha256: output.sha256.clone(),
            rows: output.rows,
            bytes: output.bytes,
            shard: output.shard,
            wal_seq_end: output.wal_seq_end,
        };
        catalog::publish_replacement(root, &journal.sources, &entry)?;
        fault("after_catalog_before_retire");
        let mut published = journal.clone();
        published.stage = "catalog".into();
        write_journal(root, &published)?;
        return finish(root, &published, report);
    }
    if journal.stage == "catalog" {
        let catalog = catalog::load(root)?;
        if !catalog.iter().any(|entry| entry.path == journal.output) {
            return Err(format!(
                "catalog is missing compacted output {}",
                journal.output
            ));
        }
        for source in &journal.sources {
            if catalog.iter().any(|entry| &entry.path == source) {
                return Err(format!(
                    "catalog still names compaction source {source}"
                ));
            }
            let parquet = root.join(source);
            let mut name = parquet
                .file_name()
                .unwrap_or_default()
                .to_os_string();
            name.push(".seal.json");
            let seal = parquet.with_file_name(name);
            let _ = fs::remove_file(&parquet);
            let _ = fs::remove_file(&seal);
        }
        let _ = fs::remove_file(journal_path(root));
        report.batches += 1;
        report.sources += journal.sources.len();
        report.output_files += 1;
        if let Ok(output) = load_seal(root, &journal.output) {
            report.rows += output.rows;
        }
        return Ok(());
    }
    Err(format!("unknown compaction stage {}", journal.stage))
}

fn output_path(date: &str, shard: u32, part_no: u64) -> String {
    format!("capture_v2/date={date}/shard={shard:02}/part-{part_no:06}.parquet")
}

fn bytes_of_paths(root: &Path, paths: &[String]) -> Result<u64, CompactError> {
    let mut sum = 0u64;
    for path in paths {
        let meta = fs::metadata(root.join(path)).map_err(|err| {
            CompactError::other(format!("compaction source {path} could not be measured: {err}"))
        })?;
        sum = sum.saturating_add(meta.len());
    }
    Ok(sum)
}

fn require_space(
    root: &Path,
    output_rel: &str,
    source_bytes: u64,
    journal_existed: bool,
) -> Result<(), CompactError> {
    let (source_bytes, output_allowance, required) = required_free_bytes(source_bytes);
    let path = existing_ancestor(root, output_rel);
    let available = match filesystem_free_bytes(&path) {
        Ok(bytes) => bytes,
        Err(message) => {
            return Err(CompactError::Stat {
                path: path.display().to_string(),
                message,
                next: if journal_existed {
                    "The existing compaction journal was left unchanged."
                } else {
                    "No compaction journal was written."
                },
            });
        }
    };
    if available >= required {
        return Ok(());
    }
    Err(SpaceRequirement {
        path: path.display().to_string(),
        available,
        required,
        source_bytes,
        output_allowance,
        margin: SPACE_MARGIN_BYTES,
        expansion: OUTPUT_EXPANSION,
        journal_existed,
    }
    .into_error())
}

fn existing_ancestor(root: &Path, output_rel: &str) -> PathBuf {
    let mut cursor = root.join(output_rel);
    loop {
        if cursor.exists() {
            return cursor;
        }
        match cursor.parent() {
            Some(parent) if parent != cursor => cursor = parent.to_path_buf(),
            _ => return root.to_path_buf(),
        }
    }
}

fn filesystem_free_bytes(path: &Path) -> Result<u64, String> {
    #[cfg(test)]
    {
        match space_probe() {
            SpaceProbe::Live => {}
            SpaceProbe::Bytes(bytes) => return Ok(bytes),
            SpaceProbe::Err(message) => return Err(message.to_string()),
        }
    }
    live_free_bytes(path)
}

pub(crate) fn live_free_bytes(path: &Path) -> Result<u64, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let text = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("path {} contains an interior nul", path.display()))?;
    let mut stat = Statvfs {
        f_bsize: 0,
        f_frsize: 0,
        f_blocks: 0,
        f_bfree: 0,
        f_bavail: 0,
        f_files: 0,
        f_ffree: 0,
        f_favail: 0,
        f_fsid: 0,
        f_flag: 0,
        f_namemax: 0,
        spare: [0; 6],
    };
    let rc = unsafe { statvfs(text.as_ptr(), &mut stat) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(err.to_string());
    }
    if stat.f_frsize == 0 {
        return Err(format!(
            "statvfs on {} reported a zero fragment size",
            path.display()
        ));
    }
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[repr(C)]
struct Statvfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
    spare: [i32; 6],
}

extern "C" {
    fn statvfs(path: *const i8, buf: *mut Statvfs) -> i32;
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum SpaceProbe {
    Live,
    Bytes(u64),
    Err(&'static str),
}

#[cfg(test)]
thread_local! {
    static SPACE_PROBE: std::cell::Cell<SpaceProbe> = const { std::cell::Cell::new(SpaceProbe::Live) };
    static FAIL_OUTPUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn space_probe() -> SpaceProbe {
    SPACE_PROBE.with(|probe| probe.get())
}

#[cfg(test)]
fn take_output_failure() -> bool {
    FAIL_OUTPUT.with(|flag| flag.replace(false))
}

fn remove_output(root: &Path, journal: &Journal) -> Result<(), String> {
    let catalog = catalog::load(root).unwrap_or_default();
    if catalog.iter().any(|entry| entry.path == journal.output) {
        return Ok(());
    }
    let parquet = root.join(&journal.output);
    let tmp = parquet.with_extension("tmp");
    let mut name = parquet.file_name().unwrap_or_default().to_os_string();
    name.push(".seal.json");
    let seal = parquet.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let _ = fs::remove_file(&parquet);
    let _ = fs::remove_file(&seal);
    Ok(())
}

fn list_seals(root: &Path) -> Result<Vec<Seal>, String> {
    let base = root.join("capture_v2");
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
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
            let seal: Seal = serde_json::from_str(&text)
                .map_err(|err| format!("unreadable seal {}: {err}", path.display()))?;
            out.push(seal);
        }
    }
    Ok(out)
}

fn load_seal(root: &Path, rel: &str) -> Result<Seal, String> {
    list_seals(root)?
        .into_iter()
        .find(|seal| seal.path == rel)
        .ok_or_else(|| format!("compacted seal is missing: {rel}"))
}

fn journal_path(root: &Path) -> PathBuf {
    root.join("compact.journal")
}

fn read_journal(root: &Path) -> Result<Option<Journal>, String> {
    let path = journal_path(root);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let journal = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    Ok(Some(journal))
}

fn write_journal(root: &Path, journal: &Journal) -> Result<(), String> {
    let path = journal_path(root);
    let tmp = path.with_extension("writing");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        let body = serde_json::to_vec_pretty(journal).map_err(|err| err.to_string())?;
        file.write_all(&body).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    if let Some(parent) = path.parent() {
        let dir = File::open(parent).map_err(|err| err.to_string())?;
        dir.sync_all().map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Part number reserved by an unfinished compaction journal.
pub(crate) fn reserved_part(root: &Path) -> Option<(u32, u64)> {
    let text = fs::read_to_string(root.join("compact.journal")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let shard = value.get("shard")?.as_u64()? as u32;
    let part = value.get("part_no")?.as_u64()?;
    Some((shard, part))
}

fn fault(stage: &str) {
    if std::env::var("CAPTURE_V2_COMPACT_FAULT").ok().as_deref() == Some(stage) {
        std::process::exit(99);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CaptureEvent;
    use crate::store::{Config, Store};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("capv2-compact-{label}-{nanos}"))
    }

    fn seal_many(root: &Path, count: usize) {
        let _ = fs::remove_dir_all(root);
        let mut config = Config::new(root);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for index in 0..count {
            let mut event = CaptureEvent::skeleton(
                "test",
                "gap",
                &format!(r#"{{"id":{index}}}"#),
                1_700_000_000_000_000 + index as i64,
            );
            event.event_id = format!("e{index}");
            event.token_id = Some("yes".into());
            event.condition_id = Some("cond".into());
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
    }

    fn options_for_tests() -> Options {
        Options {
            target_bytes: u64::MAX,
            min_files: 2,
            max_files: 8,
        }
    }

    #[test]
    fn compaction_keeps_every_event_and_a_second_pass_is_idle() {
        let root = dir("keep");
        seal_many(&root, 4);
        let before = catalog::load_events(&root).unwrap();
        let report = run_with(&root, &options_for_tests()).unwrap();
        assert_eq!(report.batches, 1);
        assert_eq!(report.sources, 4);
        let after = catalog::load_events(&root).unwrap();
        assert_eq!(
            before
                .iter()
                .map(|event| event.event_id.clone())
                .collect::<Vec<_>>(),
            after
                .iter()
                .map(|event| event.event_id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(catalog::load(&root).unwrap().len(), 1);
        let again = run_with(&root, &options_for_tests()).unwrap();
        assert_eq!(again.batches, 0);
        assert_eq!(catalog::load_events(&root).unwrap().len(), 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bench_real_hour_when_requested() {
        let Ok(root) = std::env::var("CAPTURE_V2_BENCH_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let seals_before = list_seals(&root).unwrap().len();
        let started = std::time::Instant::now();
        {
            let store = Store::open(Config::production(&root)).unwrap();
            drop(store);
        }
        let first_open_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        {
            let store = Store::open(Config::production(&root)).unwrap();
            drop(store);
        }
        let second_open_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        let report = Store::compact_directory(&root).unwrap();
        let compact_ms = started.elapsed().as_millis();
        let seals_after = list_seals(&root).unwrap().len();
        let started = std::time::Instant::now();
        let loaded = catalog::load_events(&root).unwrap();
        let load_ms = started.elapsed().as_millis();
        fs::write(
            root.join("bench.txt"),
            format!(
                "seals_before={seals_before} seals_after={seals_after} first_open_ms={first_open_ms} second_open_ms={second_open_ms} compact_ms={compact_ms} batches={} rows={} load_ms={load_ms} events={}\n",
                report.batches, report.rows, loaded.len()
            ),
        )
        .unwrap();
    }

    #[test]
    fn fault_child() {
        let Ok(root) = std::env::var("CAPTURE_V2_COMPACT_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let options = options_for_tests();
        let _ = run_with(&root, &options);
        std::process::exit(0);
    }

    #[test]
    fn an_interrupted_compaction_resumes_without_losing_events() {
        let stages = [
            "before_output",
            "during_output",
            "after_publish_before_catalog",
            "after_catalog_before_retire",
        ];
        let exe = std::env::current_exe().unwrap();
        for stage in stages {
            let root = dir(stage);
            seal_many(&root, 4);
            let status = std::process::Command::new(&exe)
                .args(["--exact", "compact::tests::fault_child", "--test-threads=1"])
                .env("CAPTURE_V2_COMPACT_ROOT", &root)
                .env("CAPTURE_V2_COMPACT_FAULT", stage)
                .status()
                .unwrap();
            assert!(!status.success(), "{stage} did not stop");
            let report = run_with(&root, &options_for_tests()).unwrap();
            assert!(report.batches >= 1, "{stage}");
            let ids: Vec<_> = catalog::load_events(&root)
                .unwrap()
                .into_iter()
                .map(|event| event.event_id)
                .collect();
            assert_eq!(ids, vec!["e0", "e1", "e2", "e3"], "{stage}");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_reader_discards_a_catalog_snapshot_retired_during_the_read() {
        let root = dir("retire-reader");
        seal_many(&root, 4);
        let expected = catalog::load_events(&root).unwrap();
        let hook_root = root.clone();
        catalog::run_after_next_catalog_load(Box::new(move || {
            run_with(&hook_root, &options_for_tests()).unwrap();
        }));
        let loaded = catalog::read_range(&root, &catalog::Query::full()).unwrap();
        assert_eq!(
            loaded
                .events
                .iter()
                .map(|event| event.event_id.as_str())
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|event| event.event_id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(catalog::load(&root).unwrap().len(), 1);
        let reopened = Store::open(Config::new(&root)).unwrap();
        drop(reopened);
        let again = catalog::load_events(&root).unwrap();
        assert_eq!(again.len(), expected.len());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn readers_during_compaction_each_see_one_complete_generation() {
        let root = dir("concurrent");
        seal_many(&root, 8);
        let expected: Vec<String> = catalog::load_events(&root)
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let root = root.clone();
            let stop = stop.clone();
            let errors = errors.clone();
            let expected = expected.clone();
            handles.push(std::thread::spawn(move || {
                let mut reads = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || reads == 0 {
                    match catalog::read_range(&root, &catalog::Query::full()) {
                        Ok(loaded) => {
                            let ids: Vec<String> = loaded
                                .events
                                .iter()
                                .map(|event| event.event_id.clone())
                                .collect();
                            if ids != expected {
                                errors.lock().unwrap().push(format!("ids {ids:?}"));
                                break;
                            }
                            reads += 1;
                        }
                        Err(err) => {
                            errors.lock().unwrap().push(err);
                            break;
                        }
                    }
                    if stop.load(std::sync::atomic::Ordering::Relaxed) && reads > 0 {
                        break;
                    }
                }
                reads
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let report = run_with(&root, &options_for_tests()).unwrap();
        assert!(report.batches >= 1);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut total_reads = 0usize;
        for handle in handles {
            total_reads += handle.join().unwrap();
        }
        let failures = errors.lock().unwrap().clone();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(total_reads >= 3, "readers={total_reads}");
        let final_ids: Vec<String> = catalog::load_events(&root)
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect();
        assert_eq!(final_ids, expected);
        let reopened = Store::open(Config::new(&root)).unwrap();
        drop(reopened);
        assert!(catalog::load_events(&root).unwrap().len() == expected.len());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn readers_span_a_killed_compactor_and_two_cycles() {
        let root = dir("overlap-kill");
        seal_many(&root, 12);
        let expected: Vec<String> = (0..12).map(|index| format!("e{index}")).collect();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let after = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let root = root.clone();
            let stop = stop.clone();
            let after = after.clone();
            let errors = errors.clone();
            let expected = expected.clone();
            handles.push(std::thread::spawn(move || {
                let mut reads = 0usize;
                let mut after_reads = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || reads == 0 {
                    match catalog::read_range(&root, &catalog::Query::full()) {
                        Ok(loaded) => {
                            let ids: Vec<String> = loaded
                                .events
                                .iter()
                                .map(|event| event.event_id.clone())
                                .collect();
                            if ids != expected {
                                errors.lock().unwrap().push(format!("ids {ids:?}"));
                                break;
                            }
                            reads += 1;
                            if after.load(std::sync::atomic::Ordering::Relaxed) {
                                after_reads += 1;
                            }
                        }
                        Err(err) => {
                            errors.lock().unwrap().push(err);
                            break;
                        }
                    }
                    if stop.load(std::sync::atomic::Ordering::Relaxed) && reads > 0 {
                        break;
                    }
                }
                (reads, after_reads)
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(&exe)
            .args(["--exact", "compact::tests::fault_child", "--test-threads=1"])
            .env("CAPTURE_V2_COMPACT_ROOT", &root)
            .env("CAPTURE_V2_COMPACT_FAULT", "after_catalog_before_retire")
            .status()
            .unwrap();
        assert!(!status.success(), "compactor was not interrupted");
        let resumed = run_with(&root, &options_for_tests()).unwrap();
        assert!(
            resumed.batches >= 2,
            "expected the interrupted batch plus another cycle, got {resumed:?}"
        );
        after.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(30));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut total_reads = 0usize;
        let mut after_reads = 0usize;
        for handle in handles {
            let (reads, later) = handle.join().unwrap();
            total_reads += reads;
            after_reads += later;
        }
        let failures = errors.lock().unwrap().clone();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(total_reads >= 3, "readers={total_reads}");
        assert!(after_reads >= 3, "after_publication={after_reads}");
        let final_ids: Vec<String> = catalog::load_events(&root)
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect();
        assert_eq!(final_ids, expected);
        let missing = catalog::read_range(
            &root.join("not-a-catalog"),
            &catalog::Query::full(),
        );
        let message = missing.expect_err("missing catalog");
        assert!(
            message.contains("will not fall back"),
            "{message}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn read_open_file(file: &mut File) -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn hold_catalog_files(root: &Path) -> Vec<(PathBuf, File, Vec<u8>)> {
        catalog::load(root)
            .unwrap()
            .into_iter()
            .map(|entry| {
                let path = root.join(&entry.path);
                let mut file = File::open(&path).unwrap();
                let bytes = read_open_file(&mut file);
                (path, file, bytes)
            })
            .collect()
    }

    fn ids_of(events: &[CaptureEvent]) -> Vec<String> {
        events.iter().map(|event| event.event_id.clone()).collect()
    }

    fn events_from_held_files(held: &[(PathBuf, File, Vec<u8>)]) -> Vec<String> {
        let mut ids = Vec::new();
        for (index, (_, _, bytes)) in held.iter().enumerate() {
            let path = std::env::temp_dir().join(format!(
                "capv2-held-{}-{index}.parquet",
                std::process::id()
            ));
            fs::write(&path, bytes).unwrap();
            ids.extend(ids_of(&replay::read_events(&path).unwrap()));
            let _ = fs::remove_file(&path);
        }
        ids.sort();
        ids
    }

    #[test]
    fn an_open_file_keeps_its_bytes_after_the_source_is_unlinked() {
        let root = dir("unlink-hold");
        seal_many(&root, 4);
        let expected = ids_of(&catalog::load_events(&root).unwrap());
        let mut held = hold_catalog_files(&root);
        assert!(!held.is_empty());
        let report = run_with(&root, &options_for_tests()).unwrap();
        assert!(report.batches >= 1);
        for (path, file, original) in &mut held {
            assert!(!path.exists(), "source still linked: {}", path.display());
            assert_eq!(read_open_file(file), *original);
        }
        let mut from_fds = events_from_held_files(&held);
        from_fds.sort();
        let mut expected_sorted = expected.clone();
        expected_sorted.sort();
        assert_eq!(from_fds, expected_sorted);
        let mut published = ids_of(&catalog::load_events(&root).unwrap());
        published.sort();
        assert_eq!(published, expected_sorted);
        let catalog = catalog::load(&root).unwrap();
        assert!(catalog.iter().all(|entry| root.join(&entry.path).is_file()));
        assert!(catalog.iter().all(|entry| held.iter().all(|(path, _, _)| {
            path.file_name() != root.join(&entry.path).file_name()
        })));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_open_file_survives_each_compaction_interrupt_stage() {
        let stages = [
            "before_output",
            "during_output",
            "after_publish_before_catalog",
            "after_catalog_before_retire",
        ];
        let exe = std::env::current_exe().unwrap();
        for stage in stages {
            let root = dir(stage);
            seal_many(&root, 4);
            let expected = ids_of(&catalog::load_events(&root).unwrap());
            let mut held = hold_catalog_files(&root);
            let status = std::process::Command::new(&exe)
                .args(["--exact", "compact::tests::fault_child", "--test-threads=1"])
                .env("CAPTURE_V2_COMPACT_ROOT", &root)
                .env("CAPTURE_V2_COMPACT_FAULT", stage)
                .status()
                .unwrap();
            assert!(!status.success(), "{stage} did not stop");
            for (_, file, original) in &mut held {
                assert_eq!(read_open_file(file), *original, "{stage} corrupted an open seal");
            }
            let report = run_with(&root, &options_for_tests()).unwrap();
            assert!(report.batches >= 1, "{stage}");
            for (path, file, original) in &mut held {
                assert!(!path.exists(), "{stage} left {}", path.display());
                assert_eq!(read_open_file(file), *original, "{stage} after resume");
            }
            let mut published = ids_of(&catalog::load_events(&root).unwrap());
            published.sort();
            let mut expected_sorted = expected.clone();
            expected_sorted.sort();
            assert_eq!(published, expected_sorted, "{stage}");
            let _ = fs::remove_dir_all(&root);
        }
    }

    struct ProbeGuard;

    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            SPACE_PROBE.with(|probe| probe.set(SpaceProbe::Live));
            FAIL_OUTPUT.with(|flag| flag.set(false));
        }
    }

    fn catalog_bytes(root: &Path) -> Vec<u8> {
        fs::read(root.join("catalog.jsonl")).unwrap_or_default()
    }

    fn source_paths(root: &Path) -> Vec<String> {
        catalog::load(root)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    #[test]
    fn enough_free_space_lets_compaction_finish() {
        let _guard = ProbeGuard;
        let root = dir("space-ok");
        seal_many(&root, 4);
        let before = ids_of(&catalog::load_events(&root).unwrap());
        let report = run_with(&root, &options_for_tests()).unwrap();
        assert!(report.batches >= 1, "{report:?}");
        let mut after = ids_of(&catalog::load_events(&root).unwrap());
        after.sort();
        let mut before = before;
        before.sort();
        assert_eq!(after, before);
        assert!(!root.join("compact.journal").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn insufficient_free_space_is_refused_before_any_journal() {
        let _guard = ProbeGuard;
        let root = dir("space-low");
        seal_many(&root, 4);
        let catalog = catalog_bytes(&root);
        let sources = source_paths(&root);
        SPACE_PROBE.with(|probe| probe.set(SpaceProbe::Bytes(1024)));
        let err = run_with(&root, &options_for_tests()).unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(err, CompactError::InsufficientSpace { .. }),
            "{message}"
        );
        assert!(message.contains("No compaction journal was written"), "{message}");
        assert!(message.contains("need "), "{message}");
        assert!(!root.join("compact.journal").exists());
        assert_eq!(catalog_bytes(&root), catalog);
        assert_eq!(source_paths(&root), sources);
        for path in &sources {
            assert!(root.join(path).is_file(), "{path}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_output_write_keeps_the_catalog_and_resumes() {
        let _guard = ProbeGuard;
        let root = dir("space-retry");
        seal_many(&root, 4);
        let expected = ids_of(&catalog::load_events(&root).unwrap());
        let catalog = catalog_bytes(&root);
        let sources = source_paths(&root);
        FAIL_OUTPUT.with(|flag| flag.set(true));
        let err = run_with(&root, &options_for_tests()).unwrap_err();
        assert!(
            err.to_string().contains("output write failed"),
            "{err}"
        );
        assert!(root.join("compact.journal").is_file());
        assert_eq!(catalog_bytes(&root), catalog);
        for path in &sources {
            assert!(root.join(path).is_file(), "{path}");
        }
        assert!(
            root.join("capture_v2")
                .join("date=2023-11-14")
                .join("shard=00")
                .join("part-000005.parquet.tmp")
                .is_file()
                || walk_tmp(&root),
            "partial output was not left behind"
        );
        let report = run_with(&root, &options_for_tests()).unwrap();
        assert!(report.batches >= 1, "{report:?}");
        let mut after = ids_of(&catalog::load_events(&root).unwrap());
        after.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(after, expected);
        assert!(!root.join("compact.journal").exists());
        let _ = fs::remove_dir_all(&root);
    }

    fn walk_tmp(root: &Path) -> bool {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|ext| ext.to_str()) == Some("tmp") {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn a_statvfs_error_refuses_compaction_without_a_journal() {
        let _guard = ProbeGuard;
        let root = dir("space-stat");
        seal_many(&root, 4);
        let catalog = catalog_bytes(&root);
        SPACE_PROBE.with(|probe| probe.set(SpaceProbe::Err("statvfs: permission denied")));
        let err = run_with(&root, &options_for_tests()).unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, CompactError::Stat { .. }), "{message}");
        assert!(message.contains("statvfs: permission denied"), "{message}");
        assert!(message.contains("No compaction journal was written"), "{message}");
        assert!(!root.join("compact.journal").exists());
        assert_eq!(catalog_bytes(&root), catalog);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ingest_continues_after_a_preflight_rejection() {
        let _guard = ProbeGuard;
        let root = dir("space-ingest");
        let mut config = Config::new(&root);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for index in 0..4 {
            let mut event = CaptureEvent::skeleton(
                "test",
                "gap",
                &format!(r#"{{"id":{index}}}"#),
                1_700_000_000_000_000 + index,
            );
            event.event_id = format!("e{index}");
            event.token_id = Some("yes".into());
            event.condition_id = Some("cond".into());
            store.push(event).unwrap();
        }
        let catalog = catalog_bytes(&root);
        SPACE_PROBE.with(|probe| probe.set(SpaceProbe::Bytes(0)));
        let err = store.compact_open().unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(err, crate::store::Error::InsufficientSpace(_)),
            "{message}"
        );
        assert!(message.contains("No compaction journal was written"), "{message}");
        assert_eq!(catalog_bytes(&root), catalog);
        assert!(!root.join("compact.journal").exists());
        let mut extra = CaptureEvent::skeleton("test", "gap", r#"{"id":4}"#, 1_700_000_000_000_004);
        extra.event_id = "e4".into();
        extra.token_id = Some("yes".into());
        extra.condition_id = Some("cond".into());
        store.set_now_us(1_700_000_000_000_004);
        store.push(extra).unwrap();
        store.shutdown().unwrap();
        let mut ids = ids_of(&catalog::load_events(&root).unwrap());
        ids.sort();
        assert_eq!(ids, vec!["e0", "e1", "e2", "e3", "e4"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn max_files_splits_a_group_and_keeps_every_id() {
        let root = dir("max-files");
        seal_many(&root, 6);
        let options = Options {
            target_bytes: u64::MAX,
            min_files: 2,
            max_files: 2,
        };
        let report = run_with(&root, &options).unwrap();
        assert!(report.batches >= 2, "{report:?}");
        let mut ids = ids_of(&catalog::load_events(&root).unwrap());
        ids.sort();
        assert_eq!(ids, vec!["e0", "e1", "e2", "e3", "e4", "e5"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_at_the_byte_target_are_left_sealed() {
        let root = dir("target-bytes");
        seal_many(&root, 4);
        let before = catalog_bytes(&root);
        let options = Options {
            target_bytes: 1,
            min_files: 2,
            max_files: 8,
        };
        let report = run_with(&root, &options).unwrap();
        assert_eq!(report.batches, 0, "{report:?}");
        assert!(!root.join("compact.journal").exists());
        assert_eq!(catalog_bytes(&root), before);
        let mut ids = ids_of(&catalog::load_events(&root).unwrap());
        ids.sort();
        assert_eq!(ids, vec!["e0", "e1", "e2", "e3"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_window_with_no_seal_returns_no_events_and_no_error() {
        let root = dir("empty-window");
        seal_many(&root, 4);
        let loaded = catalog::read_range(
            &root,
            &catalog::Query {
                from_us: Some(1_800_000_000_000_000),
                to_us: Some(1_800_000_001_000_000),
                condition_id: None,
                token_id: None,
                contiguous: false,
            },
        )
        .unwrap();
        assert!(loaded.events.is_empty());
        assert_eq!(loaded.seals, 0);
        let full = catalog::load_events(&root).unwrap();
        assert_eq!(full.len(), 4);
        let _ = fs::remove_dir_all(&root);
    }

    /// Driver for a real filesystem ENOSPC run. It does nothing unless
    /// `CAPTURE_V2_ENOSPC_ROOT` and `CAPTURE_V2_ENOSPC_CMD` are set, so the
    /// ordinary suite never touches a caller-supplied directory.
    #[test]
    fn enospc_driver_when_requested() {
        let Ok(root) = std::env::var("CAPTURE_V2_ENOSPC_ROOT") else {
            return;
        };
        let Ok(cmd) = std::env::var("CAPTURE_V2_ENOSPC_CMD") else {
            return;
        };
        let root = PathBuf::from(root);
        match cmd.as_str() {
            "seed" => enospc_seed(&root),
            "compact" => enospc_compact(&root),
            "ids" => enospc_ids(&root),
            "ingest" => enospc_ingest(&root),
            other => panic!("unknown CAPTURE_V2_ENOSPC_CMD {other}"),
        }
    }

    fn enospc_seed(root: &Path) {
        let count: usize = std::env::var("CAPTURE_V2_ENOSPC_COUNT")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(4);
        let bytes: usize = std::env::var("CAPTURE_V2_ENOSPC_BYTES")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(8_000_000);
        let mut config = Config::new(root);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        config.wal_max_bytes = 512 * 1024 * 1024;
        config.unsealed_max_bytes = 512 * 1024 * 1024;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for index in 0..count {
            let blob = enospc_blob(bytes, index as u64 + 1);
            let mut event = CaptureEvent::skeleton(
                "test",
                "gap",
                &format!(r#"{{"id":{index},"blob":"{blob}"}}"#),
                1_700_000_000_000_000 + index as i64,
            );
            event.event_id = format!("e{index}");
            event.token_id = Some("yes".into());
            event.condition_id = Some("cond".into());
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
        println!("SEED_OK count={count} payload_bytes={bytes}");
        enospc_ids(root);
    }

    fn enospc_blob(bytes: usize, seed: u64) -> String {
        let mut out = String::with_capacity(bytes);
        let mut state = seed;
        while out.len() < bytes {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            out.push_str(&format!("{state:016x}"));
        }
        out.truncate(bytes);
        out
    }

    fn enospc_compact(root: &Path) {
        match run(root) {
            Ok(report) => println!(
                "COMPACT_OK batches={} sources={} outputs={} rows={}",
                report.batches, report.sources, report.output_files, report.rows
            ),
            Err(err) => println!("COMPACT_ERR {err}"),
        }
        match read_journal(root) {
            Ok(Some(journal)) => println!("JOURNAL {}", journal.stage),
            Ok(None) => println!("JOURNAL absent"),
            Err(err) => println!("JOURNAL unreadable {err}"),
        }
    }

    fn enospc_ids(root: &Path) {
        let mut events = catalog::load_events(root).unwrap();
        events.sort_by_key(|event| event.ingest_seq);
        let mut seen = std::collections::HashSet::new();
        let mut dups = 0usize;
        let mut monotonic = true;
        let mut previous: Option<i64> = None;
        for event in &events {
            if !seen.insert(event.event_id.clone()) {
                dups += 1;
            }
            if let Some(prev) = previous {
                if event.ingest_seq <= prev {
                    monotonic = false;
                }
            }
            previous = Some(event.ingest_seq);
            println!("EVENT {} seq={}", event.event_id, event.ingest_seq);
        }
        println!(
            "IDS count={} unique={} dups={} monotonic={}",
            events.len(),
            seen.len(),
            dups,
            monotonic
        );
        for entry in catalog::load(root).unwrap() {
            println!("CATALOG {}", entry.path);
        }
    }

    fn enospc_ingest(root: &Path) {
        let mut config = Config::new(root);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_100);
        let mut event = CaptureEvent::skeleton(
            "test",
            "gap",
            r#"{"id":"after"}"#,
            1_700_000_000_000_100,
        );
        event.event_id = "e-after".into();
        event.token_id = Some("yes".into());
        event.condition_id = Some("cond".into());
        store.push(event).unwrap();
        store.shutdown().unwrap();
        println!("INGEST_OK e-after");
        enospc_ids(root);
    }

    #[test]
    fn compare_two_captures_when_requested() {
        let Ok(left_root) = std::env::var("CAPTURE_V2_EQUIV_A") else {
            return;
        };
        let Ok(right_root) = std::env::var("CAPTURE_V2_EQUIV_B") else {
            return;
        };
        let left = catalog::load_events(Path::new(&left_root)).unwrap();
        let right = catalog::load_events(Path::new(&right_root)).unwrap();
        let signature = |events: &[CaptureEvent]| {
            events
                .iter()
                .map(|event| {
                    format!(
                        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                        event.event_id,
                        event.ingest_seq,
                        event.timestamp_received_us,
                        event.event_type,
                        event.condition_id.as_deref().unwrap_or(""),
                        event.token_id.as_deref().unwrap_or(""),
                        event.price.as_deref().unwrap_or(""),
                        event.size.as_deref().unwrap_or(""),
                        event.side.as_deref().unwrap_or(""),
                        event.bids_json.as_deref().unwrap_or(""),
                        event.asks_json.as_deref().unwrap_or(""),
                        event.raw_payload
                    )
                })
                .collect::<Vec<_>>()
        };
        let left_ids = signature(&left);
        let right_ids = signature(&right);
        let mut books = 0usize;
        let mut books_without_levels = 0usize;
        let mut trades = 0usize;
        let mut changes = 0usize;
        let mut other = 0usize;
        let mut markets = std::collections::BTreeSet::new();
        let mut tokens = std::collections::BTreeSet::new();
        for event in &left {
            match event.event_type.as_str() {
                "book" => {
                    books += 1;
                    if event.bids_json.as_deref().unwrap_or("").is_empty()
                        || event.asks_json.as_deref().unwrap_or("").is_empty()
                    {
                        books_without_levels += 1;
                    }
                }
                "trade" => trades += 1,
                "price_change" => changes += 1,
                _ => other += 1,
            }
            if let Some(condition) = &event.condition_id {
                markets.insert(condition.clone());
            }
            if let Some(token) = &event.token_id {
                tokens.insert(token.clone());
            }
        }
        let mut seqs = std::collections::HashSet::with_capacity(left.len());
        let mut min_seq = i64::MAX;
        let mut max_seq = i64::MIN;
        for event in &left {
            min_seq = min_seq.min(event.ingest_seq);
            max_seq = max_seq.max(event.ingest_seq);
            seqs.insert(event.ingest_seq);
        }
        let seq_contiguous = !left.is_empty()
            && min_seq == 0
            && max_seq == left.len() as i64 - 1
            && seqs.len() == left.len();
        let compared = left_ids.len().min(right_ids.len());
        let mut mismatches = 0usize;
        let mut first_mismatch = None;
        for index in 0..compared {
            if left_ids[index] != right_ids[index] {
                mismatches += 1;
                if first_mismatch.is_none() {
                    first_mismatch = Some(index);
                }
            }
        }
        mismatches += left_ids.len().abs_diff(right_ids.len());
        let path = PathBuf::from("/tmp/capture-v2-equiv.txt");
        fs::write(
            &path,
            format!(
                "left={} right={} equal={} mismatches={mismatches} first_mismatch={first_mismatch:?} seq_contiguous={seq_contiguous} seq_min={min_seq} seq_max={max_seq} seq_unique={} books={books} books_without_levels={books_without_levels} trades={trades} price_change={changes} other={other} markets={} tokens={} from={} to={}\nfields=event_id,ingest_seq,timestamp_received_us,event_type,condition_id,token_id,price,size,side,bids_json,asks_json,raw_payload\n",
                left.len(),
                right.len(),
                mismatches == 0,
                seqs.len(),
                markets.len(),
                tokens.len(),
                left.first().map(|event| event.timestamp_received_us).unwrap_or(0),
                left.last().map(|event| event.timestamp_received_us).unwrap_or(0),
            ),
        )
        .unwrap();
        assert!(mismatches == 0, "see {}", path.display());
    }

    #[test]
    fn time_open_when_requested() {
        let Ok(root) = std::env::var("CAPTURE_V2_TIME_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let seals = list_seals(&root).unwrap().len();
        let started = std::time::Instant::now();
        drop(Store::open(Config::production(&root)).unwrap());
        let first_ms = started.elapsed().as_millis();
        let started = std::time::Instant::now();
        drop(Store::open(Config::production(&root)).unwrap());
        let second_ms = started.elapsed().as_millis();
        let out = std::env::var("CAPTURE_V2_TIME_OUT")
            .unwrap_or_else(|_| format!("/tmp/capture-v2-open-{}.txt", std::process::id()));
        fs::write(
            out,
            format!("root={} seals={seals} first_open_ms={first_ms} second_open_ms={second_ms}\n", root.display()),
        )
        .unwrap();
    }

    #[test]
    fn compact_directory_when_requested() {
        let Ok(root) = std::env::var("CAPTURE_V2_COMPACT_TRY") else {
            return;
        };
        let out = std::env::var("CAPTURE_V2_COMPACT_OUT")
            .unwrap_or_else(|_| "/tmp/capture-v2-compact-try.txt".into());
        let started = std::time::Instant::now();
        let result = Store::compact_directory(Path::new(&root));
        let ms = started.elapsed().as_millis();
        let line = match result {
            Ok(report) => format!(
                "ok ms={ms} batches={} sources={} outputs={} rows={}\n",
                report.batches, report.sources, report.output_files, report.rows
            ),
            Err(err) => format!("err ms={ms} {err}\n"),
        };
        fs::write(out, line).unwrap();
    }
}
