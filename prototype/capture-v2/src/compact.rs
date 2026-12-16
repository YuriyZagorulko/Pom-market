//! Merge small sealed Parquet files into larger ones.
//!
//! `.seal.json` stays the source of truth for a file's bytes. `catalog.jsonl`
//! is the reader index and is replaced with one fsynced rename. Source files
//! are deleted only after that catalog names the replacement and no longer
//! names the sources. `verified.jsonl` records hashes after they are checked.
//! It is not a reason to skip a hash, and it is not a second catalog.
//! Migration `0071` is not this catalog and is not written.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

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
    /// Planned batches dropped because a source was gone before the output
    /// was published. The sources that remain stay catalogued.
    pub abandoned: usize,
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
    allocate: F,
) -> Result<Report, CompactError>
where
    F: FnMut(u32, u64) -> Result<u64, String>,
{
    run_allocating_locked(root, options, allocate, None)
}

/// `publish_lock` is held while the catalog is replaced. An open store takes the
/// same lock for each catalog append, so an append made while this batch was
/// being written is kept by the replacement instead of landing in the old file.
pub(crate) fn run_allocating_locked<F>(
    root: &Path,
    options: &Options,
    mut allocate: F,
    publish_lock: Option<&Mutex<()>>,
) -> Result<Report, CompactError>
where
    F: FnMut(u32, u64) -> Result<u64, String>,
{
    let mut report = Report::default();
    resume_journal(root, &mut report, publish_lock)?;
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
        finish(root, &journal, &mut report, publish_lock).map_err(CompactError::other)?;
    }
    Ok(report)
}

fn resume_journal(
    root: &Path,
    report: &mut Report,
    publish_lock: Option<&Mutex<()>>,
) -> Result<(), CompactError> {
    if let Some(journal) = read_journal(root).map_err(CompactError::other)? {
        if journal.stage == "planned" {
            if let Some(source_bytes) = bytes_of_present_paths(root, &journal.sources)? {
                require_space(root, &journal.output, source_bytes, true)?;
            }
        }
        finish(root, &journal, report, publish_lock).map_err(CompactError::other)?;
    }
    Ok(())
}

/// Settle an unfinished compaction before an open store reconciles seals into the
/// catalog. Reconcile appends every `.seal.json` it finds, so a compaction output
/// left at `planned` would otherwise be catalogued next to its sources, and the
/// next resume would delete a file the catalog names.
///
/// `planned`: the output is discarded and the batch abandoned; the sources were
/// never removed from the catalog. If the catalog already names the output (a
/// reconcile by an older build), the batch is finished instead. `published` and
/// `catalog` are finished forward.
pub(crate) fn resume_at_open(root: &Path, retire_at_ms: Option<i64>) -> Result<Report, String> {
    let mut report = Report::default();
    let Some(mut journal) = read_journal(root)? else {
        return Ok(report);
    };
    if journal.stage == "planned" {
        let named = catalog::load(root)?
            .iter()
            .any(|entry| entry.path == journal.output);
        if named {
            // Catalogued by an older build's reconcile. Finish only if the output
            // holds exactly the sources' events; otherwise the file is not this
            // batch's output and nothing is deleted.
            if output_matches_sources(root, &journal)? {
                journal.stage = "published".into();
                write_journal(root, &journal)?;
            } else {
                remove_journal(root)?;
                report.abandoned += 1;
                return Ok(report);
            }
        } else {
            remove_output(root, &journal)?;
            remove_journal(root)?;
            report.abandoned += 1;
            return Ok(report);
        }
    }
    finish_with(root, &journal, &mut report, None, retire_at_ms)?;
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

fn finish(
    root: &Path,
    journal: &Journal,
    report: &mut Report,
    publish_lock: Option<&Mutex<()>>,
) -> Result<(), String> {
    finish_with(root, journal, report, publish_lock, None)
}

/// `retire_at_ms`: when set, retired sources are listed in `retired.jsonl` and kept
/// on disk until [`sweep_retired`] deletes them, so a reader still holding the
/// previous catalog can finish. `None` deletes them now.
fn finish_with(
    root: &Path,
    journal: &Journal,
    report: &mut Report,
    publish_lock: Option<&Mutex<()>>,
    retire_at_ms: Option<i64>,
) -> Result<(), String> {
    if journal.stage == "planned" {
        fault("before_output");
        remove_output(root, journal)?;
        let mut sources = Vec::with_capacity(journal.sources.len());
        for path in &journal.sources {
            match read_seal_at(root, path)? {
                Some(seal) if root.join(path).is_file() => sources.push(seal),
                _ => {
                    // A source went away before anything was published (retention, or an
                    // operator). The rest stay catalogued; nothing is lost by dropping the batch.
                    remove_output(root, journal)?;
                    remove_journal(root)?;
                    report.abandoned += 1;
                    return Ok(());
                }
            }
        }
        let mut events = Vec::new();
        for seal in &sources {
            let path = root.join(&seal.path);
            let (sha, bytes) = hash_file(&path).map_err(|err| err.to_string())?;
            if sha != seal.sha256 || bytes != seal.bytes {
                return Err(format!(
                    "refusing to compact a mismatched seal {}",
                    seal.path
                ));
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
        return finish_with(root, &published, report, publish_lock, retire_at_ms);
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
        {
            let _guard =
                publish_lock.map(|lock| lock.lock().unwrap_or_else(|err| err.into_inner()));
            catalog::publish_replacement(root, &journal.sources, &entry)?;
        }
        fault("after_catalog_before_retire");
        let mut published = journal.clone();
        published.stage = "catalog".into();
        write_journal(root, &published)?;
        return finish_with(root, &published, report, publish_lock, retire_at_ms);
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
                return Err(format!("catalog still names compaction source {source}"));
            }
        }
        match retire_at_ms {
            Some(at_ms) => add_retired(root, &journal.sources, at_ms)?,
            None => {
                for source in &journal.sources {
                    delete_part(root, source)?;
                }
            }
        }
        remove_journal(root)?;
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

/// Background compaction policy for an open store.
///
/// Small seals are merged by time window, then by day:
/// * while a UTC day is open, every closed `window_secs` window of a shard is merged
///   into one part (seals are grouped by the receive time of their first row);
/// * once the day has closed, that day's parts of a shard are merged up to
///   `target_bytes`.
///
/// A row is therefore rewritten at most twice. Merging the newest small seals into
/// a growing file on every cycle would rewrite the same bytes hundreds of times a day.
#[derive(Clone, Debug)]
pub struct Schedule {
    pub window_secs: u64,
    /// A window or a day is merged only this long after it ends, so seals still in
    /// the sealer queue have reached the catalog.
    pub grace_secs: u64,
    /// Upper bound of one batch's source bytes, and the size at which a part is left alone.
    pub target_bytes: u64,
    pub max_files: usize,
    /// Upper bound of one batch's rows. A batch is decoded in memory (about 7 KiB a
    /// row was measured on production rows), so this bounds the compactor's memory.
    /// A part with at least half this many rows is settled and is not planned again.
    pub max_rows: u64,
    /// Replaced sources stay on disk this long, so a replay that loaded the previous
    /// catalog can still open them. `0` deletes them when the catalog is replaced.
    pub retire_delay_secs: u64,
}

/// Counters for status output. `catalog_files`, `small_files` and `eligible_files`
/// describe the last plan; the rest accumulate over the life of the store.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stats {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub window_secs: u64,
    #[serde(default)]
    pub target_bytes: u64,
    #[serde(default)]
    pub cycles: u64,
    #[serde(default)]
    pub batches: u64,
    #[serde(default)]
    pub sources: u64,
    #[serde(default)]
    pub outputs: u64,
    #[serde(default)]
    pub rows: u64,
    #[serde(default)]
    pub abandoned: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_cycle_ms: u64,
    #[serde(default)]
    pub max_cycle_ms: u64,
    #[serde(default)]
    pub busy_ms_total: u64,
    #[serde(default)]
    pub last_cycle_at_ms: Option<i64>,
    #[serde(default)]
    pub catalog_files: u64,
    #[serde(default)]
    pub small_files: u64,
    #[serde(default)]
    pub eligible_files: u64,
    /// Replaced sources waiting out the retire delay.
    #[serde(default)]
    pub retired_pending: u64,
    #[serde(default)]
    pub retired_deleted: u64,
    /// Storage budget (`CAPTURE_V2_MAX_BYTES`); 0 = no retention.
    #[serde(default)]
    pub retention_max_bytes: u64,
    /// Parquet bytes on disk at the last pass, parts already retired excluded.
    #[serde(default)]
    pub retention_used_bytes: u64,
    #[serde(default)]
    pub retention_runs: u64,
    #[serde(default)]
    pub retention_retired_parts: u64,
    #[serde(default)]
    pub retention_retired_bytes: u64,
    #[serde(default)]
    pub retention_blocked_by_replay: bool,
    #[serde(default)]
    pub retention_errors: u64,
    #[serde(default)]
    pub retention_last_error: String,
    /// Operator variables that were refused at open (kept their default).
    #[serde(default)]
    pub config_warnings: Vec<String>,
}

struct Planned {
    sources: Vec<Seal>,
    shard: u32,
    date: String,
    codec: String,
    layout: String,
}

struct Plan {
    batches: Vec<Planned>,
    catalog_files: u64,
    small_files: u64,
    eligible_files: u64,
    part_floor: HashMap<u32, u64>,
}

const US_PER_SEC: i64 = 1_000_000;
const US_PER_DAY: i64 = 86_400 * US_PER_SEC;

/// Days since 1970-01-01 for `YYYY-MM-DD`, or `None` for anything else.
fn civil_days(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Read the catalog once and each catalogued seal once. A seal the catalog does
/// not name yet is never selected.
fn plan_scheduled(root: &Path, schedule: &Schedule, now_us: i64) -> Result<Plan, String> {
    let window_us = (schedule.window_secs.max(1) as i64).saturating_mul(US_PER_SEC);
    let grace_us = (schedule.grace_secs as i64).saturating_mul(US_PER_SEC);
    let entries = catalog::load(root)?;
    let mut plan = Plan {
        batches: Vec::new(),
        catalog_files: entries.len() as u64,
        small_files: 0,
        eligible_files: 0,
        part_floor: HashMap::new(),
    };
    // (date, shard, window or i64::MAX for a closed day) -> seals
    let mut buckets: BTreeMap<(String, u32, i64), Vec<Seal>> = BTreeMap::new();
    // Part numbers on disk, catalogued or not (a seal the writer has not published
    // yet, or a part of an abandoned batch). Names only; nothing is read.
    for path in crate::store::walk_public(&root.join("capture_v2")).unwrap_or_default() {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let Some(number) = name
            .strip_prefix("part-")
            .and_then(|rest| rest.split('.').next())
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        let shard = path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|dir| dir.to_str())
            .and_then(|dir| dir.strip_prefix("shard="))
            .and_then(|digits| digits.parse::<u32>().ok());
        if let Some(shard) = shard {
            let floor = plan.part_floor.entry(shard).or_insert(0);
            *floor = (*floor).max(number.saturating_add(1));
        }
    }
    let settled_rows = (schedule.max_rows / 2).max(1);
    for entry in entries {
        if entry.bytes >= schedule.target_bytes || entry.rows >= settled_rows {
            // Settled: never merged again, and its seal is not read every cycle.
            continue;
        }
        let Some(seal) = read_seal_at(root, &entry.path)? else {
            continue;
        };
        if seal.sha256 != entry.sha256 || !root.join(&seal.path).is_file() {
            continue;
        }
        let floor = plan.part_floor.entry(seal.shard).or_insert(0);
        *floor = (*floor).max(seal.part_no.saturating_add(1));
        plan.small_files += 1;
        let (Some(start), Some(day)) = (seal.data_start_us, civil_days(&seal.date)) else {
            continue;
        };
        let day_end = (day + 1).saturating_mul(US_PER_DAY);
        let window = if now_us >= day_end.saturating_add(grace_us) {
            i64::MAX
        } else {
            let window = start.div_euclid(window_us);
            let window_end = (window + 1).saturating_mul(window_us);
            if now_us < window_end.saturating_add(grace_us) {
                continue;
            }
            window
        };
        plan.eligible_files += 1;
        buckets
            .entry((seal.date.clone(), seal.shard, window))
            .or_default()
            .push(seal);
    }
    let max_files = schedule.max_files.max(2);
    for ((date, shard, _), mut seals) in buckets {
        seals.sort_by_key(|seal| seal.part_no);
        let mut run: Vec<Seal> = Vec::new();
        let mut run_bytes = 0u64;
        let mut run_rows = 0u64;
        let emit = |run: Vec<Seal>, plan: &mut Plan| {
            if run.len() >= 2 {
                plan.batches.push(Planned {
                    codec: run[0].codec.clone(),
                    layout: run[0].layout.clone(),
                    sources: run,
                    shard,
                    date: date.clone(),
                });
            }
        };
        for seal in seals {
            let full = run.len() >= max_files
                || run_bytes.saturating_add(seal.bytes) > schedule.target_bytes
                || run_rows.saturating_add(seal.rows) > schedule.max_rows.max(1);
            if !run.is_empty() && full {
                emit(std::mem::take(&mut run), &mut plan);
                run_bytes = 0;
                run_rows = 0;
            }
            run_bytes = run_bytes.saturating_add(seal.bytes);
            run_rows = run_rows.saturating_add(seal.rows);
            run.push(seal);
        }
        emit(run, &mut plan);
    }
    Ok(plan)
}

/// One background cycle: settle an unfinished journal, plan, then merge batch by
/// batch until the plan is done or `stop` is set. `allocate` must hand out part
/// numbers from the open writer's cursor.
pub(crate) fn run_scheduled<F>(
    root: &Path,
    schedule: &Schedule,
    now_us: i64,
    mut allocate: F,
    publish_lock: &Mutex<()>,
    stop: &AtomicBool,
    stats: &mut Stats,
) -> Result<Report, CompactError>
where
    F: FnMut(u32, u64) -> Result<u64, String>,
{
    let mut report = Report::default();
    let retire_at = (schedule.retire_delay_secs > 0).then_some(now_us / 1000);
    if let Some(journal) = read_journal(root).map_err(CompactError::other)? {
        if journal.stage == "planned" {
            if let Some(source_bytes) = bytes_of_present_paths(root, &journal.sources)? {
                require_space(root, &journal.output, source_bytes, true)?;
            }
        }
        finish_with(root, &journal, &mut report, Some(publish_lock), retire_at)
            .map_err(CompactError::other)?;
    }
    let (deleted, pending) = sweep_retired(
        root,
        (schedule.retire_delay_secs as i64).saturating_mul(1000),
        now_us / 1000,
    )
    .map_err(CompactError::other)?;
    stats.retired_deleted = stats.retired_deleted.saturating_add(deleted as u64);
    stats.retired_pending = pending as u64;
    let plan = plan_scheduled(root, schedule, now_us).map_err(CompactError::other)?;
    stats.catalog_files = plan.catalog_files;
    stats.small_files = plan.small_files;
    stats.eligible_files = plan.eligible_files;
    for batch in plan.batches {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let minimum = plan.part_floor.get(&batch.shard).copied().unwrap_or(0);
        let part_no = allocate(batch.shard, minimum).map_err(CompactError::other)?;
        let output = output_path(&batch.date, batch.shard, part_no);
        if root.join(&output).exists() {
            return Err(CompactError::other(format!(
                "compaction refused to overwrite existing part {output}"
            )));
        }
        let source_bytes = batch
            .sources
            .iter()
            .fold(0u64, |sum, seal| sum.saturating_add(seal.bytes));
        require_space(root, &output, source_bytes, false)?;
        let journal = Journal {
            stage: "planned".into(),
            sources: batch.sources.iter().map(|seal| seal.path.clone()).collect(),
            output,
            shard: batch.shard,
            part_no,
            date: batch.date,
            codec: batch.codec,
            layout: batch.layout,
        };
        write_journal(root, &journal).map_err(CompactError::other)?;
        finish_with(root, &journal, &mut report, Some(publish_lock), retire_at)
            .map_err(CompactError::other)?;
    }
    stats.retired_pending = load_retired(root)
        .map(|rows| rows.len() as u64)
        .unwrap_or(0);
    Ok(report)
}

fn output_path(date: &str, shard: u32, part_no: u64) -> String {
    format!("capture_v2/date={date}/shard={shard:02}/part-{part_no:06}.parquet")
}

/// Sum of the sources that still exist; `None` when one is gone (the batch will be
/// abandoned, so no space is needed).
fn bytes_of_present_paths(root: &Path, paths: &[String]) -> Result<Option<u64>, CompactError> {
    let mut sum = 0u64;
    for path in paths {
        match fs::metadata(root.join(path)) {
            Ok(meta) => sum = sum.saturating_add(meta.len()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(CompactError::other(format!(
                    "compaction source {path} could not be measured: {err}"
                )))
            }
        }
    }
    Ok(Some(sum))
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
    read_seal_at(root, rel)?.ok_or_else(|| format!("compacted seal is missing: {rel}"))
}

/// The `.seal.json` next to `rel`, read directly. `None` when it does not exist.
/// One file per lookup: scanning every seal per batch made a day of parts quadratic.
fn read_seal_at(root: &Path, rel: &str) -> Result<Option<Seal>, String> {
    let parquet = root.join(rel);
    let mut name = parquet.file_name().unwrap_or_default().to_os_string();
    name.push(".seal.json");
    let path = parquet.with_file_name(name);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    let seal: Seal = serde_json::from_str(&text)
        .map_err(|err| format!("unreadable seal {}: {err}", path.display()))?;
    if seal.path != rel {
        return Err(format!("seal {} names {}", path.display(), seal.path));
    }
    Ok(Some(seal))
}

/// True when the output's seal verifies and its event ids are exactly the union
/// of the sources' event ids.
fn output_matches_sources(root: &Path, journal: &Journal) -> Result<bool, String> {
    let Some(seal) = read_seal_at(root, &journal.output)? else {
        return Ok(false);
    };
    let path = root.join(&journal.output);
    let Ok((sha, bytes)) = hash_file(&path) else {
        return Ok(false);
    };
    if sha != seal.sha256 || bytes != seal.bytes {
        return Ok(false);
    }
    let mut expected = std::collections::BTreeSet::new();
    for source in &journal.sources {
        if !root.join(source).is_file() {
            return Ok(false);
        }
        for event in replay::read_events(&root.join(source))? {
            expected.insert(event.event_id);
        }
    }
    let found: std::collections::BTreeSet<String> = replay::read_events(&path)?
        .into_iter()
        .map(|event| event.event_id)
        .collect();
    Ok(found == expected)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Retired {
    path: String,
    retired_ms: i64,
}

fn retired_path(root: &Path) -> PathBuf {
    root.join("retired.jsonl")
}

fn load_retired(root: &Path) -> Result<Vec<Retired>, String> {
    let text = match fs::read_to_string(retired_path(root)) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str::<Retired>(line).ok())
        .collect())
}

/// Paths compaction has replaced but not yet deleted. Reconcile must not put them
/// back in the catalog: their rows are already in the compacted part.
pub(crate) fn retired_paths(root: &Path) -> std::collections::HashSet<String> {
    load_retired(root)
        .unwrap_or_default()
        .into_iter()
        .map(|row| row.path)
        .collect()
}

fn write_retired(root: &Path, rows: &[Retired]) -> Result<(), String> {
    let path = retired_path(root);
    if rows.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.to_string()),
        }
    } else {
        let tmp = path.with_extension("jsonl.next");
        {
            let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
            for row in rows {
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
    }
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| err.to_string())
}

fn add_retired(root: &Path, sources: &[String], at_ms: i64) -> Result<(), String> {
    let mut rows = load_retired(root)?;
    for source in sources {
        if !rows.iter().any(|row| &row.path == source) {
            rows.push(Retired {
                path: source.clone(),
                retired_ms: at_ms,
            });
        }
    }
    write_retired(root, &rows)
}

/// The seal first, then the parquet: a parquet without a seal is ignored by open
/// and by reconcile, a seal without its parquet would fail open.
fn delete_part(root: &Path, rel: &str) -> Result<(), String> {
    let parquet = root.join(rel);
    let mut name = parquet.file_name().unwrap_or_default().to_os_string();
    name.push(".seal.json");
    let seal = parquet.with_file_name(name);
    for (index, path) in [&seal, &parquet].into_iter().enumerate() {
        if index == 1 {
            fault("delete_between_seal_and_parquet");
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("{}: {err}", path.display())),
        }
    }
    Ok(())
}

/// Delete retired sources older than `delay_ms`. A path the catalog names again is
/// never deleted (it is dropped from the list instead). Returns (deleted, still kept).
pub(crate) fn sweep_retired(
    root: &Path,
    delay_ms: i64,
    now_ms: i64,
) -> Result<(usize, usize), String> {
    let rows = load_retired(root)?;
    if rows.is_empty() {
        return Ok((0, 0));
    }
    let named: std::collections::HashSet<String> = catalog::load(root)?
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    let mut kept = Vec::new();
    let mut deleted = 0;
    for row in rows {
        if named.contains(&row.path) {
            continue;
        }
        if now_ms.saturating_sub(row.retired_ms) >= delay_ms {
            delete_part(root, &row.path)?;
            deleted += 1;
        } else {
            kept.push(row);
        }
    }
    fault("sweep_before_list_rewrite");
    write_retired(root, &kept)?;
    Ok((deleted, kept.len()))
}

/// Outcome of one retention pass.
#[derive(Clone, Debug, Default)]
pub struct Retention {
    /// Parquet bytes on disk that are not already retired.
    pub used_bytes: u64,
    pub retired_parts: usize,
    pub retired_bytes: u64,
    /// Retired parts deleted by the sweep at the start of this pass.
    pub swept: usize,
    pub over_budget: bool,
    /// Over budget, but a live replay guard protects every part.
    pub blocked_by_replay: bool,
}

/// Keep the published store within `max_bytes`.
///
/// The oldest catalogued parts are removed the same way compaction removes its
/// sources, never by deleting a file a reader may still be told about:
/// 1. their paths go into `retired.jsonl` (fsynced): the intent, then
///    `retention.floor` is raised to their highest `wal_seq_end`;
/// 2. the catalog is republished without them (one fsynced rename, under the
///    store's catalog lock);
/// 3. `sweep_retired` deletes seal, then parquet, after `delay_ms`.
///
/// A crash after 1 leaves the parts catalogued: the next sweep drops a path the
/// catalog still names from the list, so the parts stay live and the next pass
/// plans again. A crash after 2 is finished by the sweep. A crash inside the
/// delete leaves a parquet without a seal, which open and reconcile ignore and the
/// sweep removes. Parts already retired are not counted as used, so a pass never
/// deletes more because the previous one is still waiting out the delay.
pub(crate) fn retain_within(
    root: &Path,
    max_bytes: u64,
    replay_active: bool,
    publish_lock: &Mutex<()>,
    delay_ms: i64,
    now_ms: i64,
) -> Result<Retention, String> {
    let mut out = Retention::default();
    out.swept = sweep_retired(root, delay_ms, now_ms)?.0;
    let retired = retired_paths(root);
    let catalog = catalog::load(root)?;
    let named: HashMap<&str, &Entry> = catalog
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    // A batch left at `planned` keeps its sources and output until it is settled.
    let journaled: std::collections::HashSet<String> = read_journal(root)?
        .map(|journal| {
            journal
                .sources
                .into_iter()
                .chain([journal.output])
                .collect()
        })
        .unwrap_or_default();
    let mut used = 0u64;
    let mut candidates = Vec::new();
    let mut on_disk = Vec::new();
    for path in crate::store::walk_public(root).map_err(|err| err.to_string())? {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().into_owned();
        if !rel.ends_with(".parquet") {
            continue;
        }
        on_disk.push((rel.clone(), path.clone()));
        if retired.contains(&rel) {
            continue;
        }
        let bytes = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        used += bytes;
        // Only a part the catalog names can be retired; an unpublished seal, a
        // compaction output in flight and an orphan parquet are counted only.
        if let Some(entry) = named.get(rel.as_str()) {
            if !journaled.contains(&rel) {
                candidates.push((entry.wal_seq_end, rel, bytes));
            }
        }
    }
    out.used_bytes = used;
    out.over_budget = used > max_bytes;
    // The dedup index keeps every generation a part on disk can still be read
    // from. Measured again when the part holding the minimum has left the disk
    // (swept by retention or compaction) or nothing was written yet.
    let holder_gone = match catalog::kept_from_holder(root) {
        Some((_, holder)) => holder.is_empty() || !root.join(&holder).is_file(),
        None => true,
    };
    if holder_gone {
        write_kept_from_disk(root, &on_disk, publish_lock)?;
    }
    if !out.over_budget {
        return Ok(out);
    }
    if replay_active {
        out.blocked_by_replay = true;
        return Ok(out);
    }
    // Oldest in ingest order first, across shards, so what stays is (nearly) a
    // suffix of the sequence; see `catalog::retention_floor` for the overlap.
    candidates.sort();
    let mut running = used;
    let mut paths = Vec::new();
    let mut floor = -1i64;
    for (seq_end, rel, bytes) in candidates {
        if running <= max_bytes {
            break;
        }
        running = running.saturating_sub(bytes);
        out.retired_bytes += bytes;
        floor = floor.max(seq_end);
        paths.push(rel);
    }
    if paths.is_empty() {
        return Ok(out);
    }
    add_retired(root, &paths, now_ms)?;
    fault("retention_after_intent");
    catalog::raise_retention_floor(root, floor)?;
    {
        let _publishing = publish_lock.lock().unwrap_or_else(|err| err.into_inner());
        catalog::publish_removal(root, &paths)?;
    }
    fault("retention_after_catalog");
    out.retired_parts = paths.len();
    Ok(out)
}

/// `retention.kept_from` = the lowest ingest sequence of the parts still on disk.
/// The footers are read first without a lock; then, under the catalog lock the
/// writer takes to lower the value after a seal, parts that appeared meanwhile
/// are read and the value is written. Nothing is written when no part exists.
fn write_kept_from_disk(
    root: &Path,
    on_disk: &[(String, PathBuf)],
    publish_lock: &Mutex<()>,
) -> Result<(), String> {
    fn fold(low: &mut Option<(i64, String)>, rel: &str, path: &Path) -> Result<(), String> {
        match crate::replay::min_ingest_seq(path) {
            Ok(Some(seq)) => {
                if low.as_ref().map_or(true, |(current, _)| seq < *current) {
                    *low = Some((seq, rel.to_string()));
                }
            }
            Ok(None) => {}
            // A part removed between the walk and the read is gone; any other
            // failure keeps the old value rather than guessing.
            Err(_) if !path.exists() => {}
            Err(err) => return Err(format!("{rel}: {err}")),
        }
        Ok(())
    }
    let mut low: Option<(i64, String)> = None;
    for (rel, path) in on_disk {
        fold(&mut low, rel, path)?;
    }
    let seen: std::collections::HashSet<&str> =
        on_disk.iter().map(|(rel, _)| rel.as_str()).collect();
    let _publishing = publish_lock.lock().unwrap_or_else(|err| err.into_inner());
    for path in crate::store::walk_public(root).map_err(|err| err.to_string())? {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().into_owned();
        if rel.ends_with(".parquet") && !seen.contains(rel.as_str()) {
            fold(&mut low, &rel, &path)?;
        }
    }
    match low {
        Some((seq, holder)) => catalog::write_kept_from(root, seq, &holder),
        None => Ok(()),
    }
}

fn remove_journal(root: &Path) -> Result<(), String> {
    match fs::remove_file(journal_path(root)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    }
    File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|err| err.to_string())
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
        let missing = catalog::read_range(&root.join("not-a-catalog"), &catalog::Query::full());
        let message = missing.expect_err("missing catalog");
        assert!(message.contains("will not fall back"), "{message}");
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
            let path = std::env::temp_dir()
                .join(format!("capv2-held-{}-{index}.parquet", std::process::id()));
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
        assert!(catalog.iter().all(|entry| held
            .iter()
            .all(|(path, _, _)| { path.file_name() != root.join(&entry.path).file_name() })));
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
                assert_eq!(
                    read_open_file(file),
                    *original,
                    "{stage} corrupted an open seal"
                );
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
        assert!(
            message.contains("No compaction journal was written"),
            "{message}"
        );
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
        assert!(err.to_string().contains("output write failed"), "{err}");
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
        assert!(
            message.contains("No compaction journal was written"),
            "{message}"
        );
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
        assert!(
            message.contains("No compaction journal was written"),
            "{message}"
        );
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
        let mut event =
            CaptureEvent::skeleton("test", "gap", r#"{"id":"after"}"#, 1_700_000_000_000_100);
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
            format!(
                "root={} seals={seals} first_open_ms={first_ms} second_open_ms={second_ms}\n",
                root.display()
            ),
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

/// Background compaction on an open, writing store.
#[cfg(test)]
mod background_tests {
    use super::*;
    use crate::event::CaptureEvent;
    use crate::store::{Config, Store};
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn now_us() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64
    }

    fn dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "capv2-bg-{label}-{}-{}",
            std::process::id(),
            now_us()
        ))
    }

    /// Async seal every 50 ms, 1 s windows, no grace, a cycle every 50 ms.
    fn bg_config(root: &Path) -> Config {
        let mut config = Config::new(root);
        config.async_seal = true;
        config.seal_max_age_ms = 50;
        config.seal_flush_rows = 100_000;
        config.wal_sync_every = 1;
        config.compact_window_secs = 1;
        config.compact_grace_secs = 0;
        config.compact_interval_ms = 50;
        // Concurrent readers in these tests read the whole store many times a second.
        config.compact_retire_delay_secs = 30;
        config
    }

    fn event(index: usize, received_us: i64) -> CaptureEvent {
        let gap = index % 97 == 5;
        let kind = if gap { "gap" } else { "price_change" };
        let token = format!("tok{}", index % 8);
        let raw = if gap {
            format!(
                r#"{{"event_type":"gap","asset_id":"{token}","reason":"websocket_disconnected","received_us":{received_us},"outage_seq":{index}}}"#
            )
        } else {
            format!(r#"{{"i":{index},"asset_id":"{token}"}}"#)
        };
        let mut event = CaptureEvent::skeleton("test", kind, &raw, received_us);
        event.event_id = format!("e{index:06}");
        event.token_id = Some(token);
        event.condition_id = Some(format!("cond{}", index % 4));
        event
    }

    fn parquet_count(root: &Path) -> usize {
        crate::store::walk_public(&root.join("capture_v2"))
            .unwrap_or_default()
            .iter()
            .filter(|path| {
                path.extension()
                    .map(|ext| ext == "parquet")
                    .unwrap_or(false)
            })
            .count()
    }

    fn all_events(root: &Path) -> Vec<CaptureEvent> {
        catalog::read_range(root, &catalog::Query::full())
            .unwrap()
            .events
    }

    fn assert_exactly(root: &Path, count: usize) {
        let events = all_events(root);
        let ids: HashSet<&str> = events.iter().map(|event| event.event_id.as_str()).collect();
        assert_eq!(ids.len(), events.len(), "duplicate event ids");
        assert_eq!(events.len(), count);
        for index in 0..count {
            assert!(
                ids.contains(format!("e{index:06}").as_str()),
                "lost e{index:06}"
            );
        }
        // Every catalogued path exists, and no row is catalogued twice (a reader
        // would silently drop the second copy, so count the rows themselves).
        let entries = catalog::load(root).unwrap();
        for entry in &entries {
            assert!(
                root.join(&entry.path).is_file(),
                "catalog names missing {}",
                entry.path
            );
        }
        let catalogued: u64 = entries.iter().map(|entry| entry.rows).sum();
        assert_eq!(catalogued, count as u64, "catalogued rows vs unique events");
    }

    /// Settled: at least two whole cycles finished (after `after_cycles`) without a
    /// new batch. A long cycle in progress never counts as idle.
    ///
    /// The budget follows the slowest cycle this store has run (measured 9.5 s for a
    /// single cycle on a builder host running parallel cargo builds), because settling
    /// needs two more finished cycles; a fixed 30 s budget is a healthy-host floor, not
    /// a guarantee. The wait itself is still condition-driven: the test returns as soon
    /// as the batch counter is stable across two cycles.
    fn wait_idle(store: &mut Store, after_cycles: u64, timeout: Duration) -> Stats {
        let started = Instant::now();
        let mut mark: Option<(u64, u64)> = None;
        loop {
            // Async seals reach the catalog on the writer thread; a live recorder
            // does this on every push, an idle test has to ask.
            store.checkpoint().unwrap();
            let stats = store.compaction_stats();
            let budget = timeout.max(Duration::from_millis(stats.max_cycle_ms.max(1)) * 4);
            if stats.cycles > after_cycles {
                match mark {
                    Some((cycles, batches)) if stats.batches == batches => {
                        if stats.cycles >= cycles + 2 {
                            return stats;
                        }
                    }
                    _ => mark = Some((stats.cycles, stats.batches)),
                }
            }
            assert!(
                started.elapsed() < budget,
                "compaction did not settle: {stats:?}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    #[test]
    fn continuous_write_and_concurrent_replay_reads_keep_every_event_exactly_once() {
        let root = dir("live");
        let mut store = Store::open(bg_config(&root)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let root = root.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut reads = 0u64;
                let mut last = 0usize;
                let mut failures = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let query = catalog::Query {
                        contiguous: false,
                        ..catalog::Query::full()
                    };
                    match catalog::read_range(&root, &query) {
                        Ok(loaded) => {
                            let ids: HashSet<&str> = loaded
                                .events
                                .iter()
                                .map(|event| event.event_id.as_str())
                                .collect();
                            if ids.len() != loaded.events.len() {
                                failures.push(format!(
                                    "duplicates in a read of {}",
                                    loaded.events.len()
                                ));
                            }
                            if loaded.events.len() < last {
                                failures
                                    .push(format!("read shrank {last} -> {}", loaded.events.len()));
                            }
                            last = loaded.events.len();
                            reads += 1;
                        }
                        // Before the first seal there is no catalog to read yet.
                        Err(err) if err.contains("is not published") && last == 0 => {}
                        Err(err) => failures.push(err),
                    }
                }
                (reads, failures)
            })
        };
        // ~4.5 s of writes, about 1,100 events/s, so several 1 s windows close and merge
        // while the writer is sealing new parts every 50 ms.
        let total = 5_000usize;
        let started = Instant::now();
        let mut slowest = Duration::ZERO;
        for index in 0..total {
            let pushed = Instant::now();
            store.push(event(index, now_us())).unwrap();
            slowest = slowest.max(pushed.elapsed());
            if index % 25 == 24 {
                std::thread::sleep(Duration::from_millis(22));
            }
        }
        let writing = started.elapsed();
        std::thread::sleep(Duration::from_millis(1_300));
        let cycles = store.compaction_stats().cycles;
        let stats = wait_idle(&mut store, cycles, Duration::from_secs(30));
        assert!(stats.batches >= 4, "{stats:?}");
        assert_eq!(stats.errors, 0, "{stats:?}");
        assert!(stats.cycles >= 3, "{stats:?}");
        store.shutdown().unwrap();
        stop.store(true, Ordering::Relaxed);
        let (reads, failures) = reader.join().unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(reads >= 3, "reader ran {reads} times");
        assert!(!root.join("compact.journal").exists());
        let files = catalog::load(&root).unwrap().len();
        let on_disk = parquet_count(&root);
        // 5,000 events in ~4.5 s through 4 shards sealed every 50 ms is hundreds of
        // parts; after the windows merge it is about one per shard per window (plus
        // the parts sealed at shutdown). Replaced sources wait out the retire delay.
        let mut buckets = std::collections::BTreeSet::new();
        for entry in catalog::load(&root).unwrap() {
            let seal = read_seal_at(&root, &entry.path).unwrap().unwrap();
            buckets.insert((seal.shard, seal.data_start_us.unwrap() / US_PER_SEC));
        }
        // At most one part per shard and closed window, plus what shutdown sealed.
        assert!(
            files <= buckets.len() + 8,
            "{files} parts in {} windows",
            buckets.len()
        );
        // How much that saves depends on how many windows the write spread over
        // (machine load); that merging happened at all does not.
        assert!(
            stats.outputs > 0 && stats.sources > stats.outputs,
            "{files} parts, {stats:?}"
        );
        assert!(root.join("retired.jsonl").is_file());
        assert_exactly(&root, total);
        // Gap rows keep their payload; the WAL watermark and sequence stay contiguous.
        let events = all_events(&root);
        let gaps = events
            .iter()
            .filter(|event| event.event_type == "gap")
            .count();
        assert_eq!(gaps, (0..total).filter(|index| index % 97 == 5).count());
        for gap in events.iter().filter(|event| event.event_type == "gap") {
            assert!(
                gap.raw_payload.contains("\"outage_seq\""),
                "{}",
                gap.raw_payload
            );
        }
        // Every seal's time range covers exactly its rows.
        for entry in catalog::load(&root).unwrap() {
            let seal = read_seal_at(&root, &entry.path).unwrap().unwrap();
            let rows = replay::read_events(&root.join(&entry.path)).unwrap();
            let min = rows.iter().map(|event| event.timestamp_received_us).min();
            let max = rows.iter().map(|event| event.timestamp_received_us).max();
            assert!(
                seal.data_start_us >= min && seal.data_start_us <= max,
                "{entry:?}"
            );
            assert_eq!(
                seal.wal_seq_end,
                rows.iter().map(|event| event.ingest_seq).max().unwrap()
            );
        }
        // A reopened writer continues the sequence past everything compacted.
        let mut reopened = Store::open(Config::new(&root)).unwrap();
        let outcome = reopened.push(event(total, now_us())).unwrap();
        assert_eq!(outcome.ingest_seq, total as i64);
        reopened.shutdown().unwrap();
        assert_exactly(&root, total + 1);
        eprintln!(
            "live: wrote {total} in {writing:?}, slowest push {slowest:?}, reads {reads}, {stats:?}, catalogued {files} in {} windows, on disk {on_disk}",
            buckets.len()
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Events received `days_ago` days back, spread over the first `minutes` minutes of
    /// that UTC day, so their windows and day are already closed.
    fn past(index: usize, days_ago: i64, count: usize, minutes: i64) -> CaptureEvent {
        let day_start = (now_us().div_euclid(US_PER_DAY) - days_ago) * US_PER_DAY;
        let offset = (index as i64 * minutes * 60 * US_PER_SEC) / count.max(1) as i64;
        event(index, day_start + offset)
    }

    /// One sealed part per event, spread over five closed days, oldest first.
    fn small_parts(root: &Path, count: usize) -> u64 {
        let mut config = Config::new(root);
        config.wal_sync_every = 1;
        config.target_bytes = 1;
        config.row_group_rows = 1;
        let mut store = Store::open(config).unwrap();
        for index in 0..count {
            store
                .push(past(index, days_ago_of(index, count), count, 600))
                .unwrap();
        }
        store.shutdown().unwrap();
        catalog::load(root)
            .unwrap()
            .iter()
            .map(|entry| entry.bytes)
            .sum()
    }

    fn days_ago_of(index: usize, count: usize) -> i64 {
        5 - (index * 5 / count) as i64
    }

    fn retention_config(root: &Path, budget: u64, delay_secs: u64) -> Config {
        let mut config = Config::new(root);
        config.wal_sync_every = 1;
        config.target_bytes = 1;
        config.row_group_rows = 1;
        config.compact_interval_ms = 50;
        config.compact_retire_delay_secs = delay_secs;
        config.retention_max_bytes = Some(budget);
        config
    }

    /// What a reader and a reopen depend on after any retention step, finished or not:
    /// every catalogued part has its parquet and seal, no seal on disk lacks its parquet,
    /// the store opens, no event is duplicated, and everything that is gone is from a
    /// day no newer than anything that is left.
    fn assert_retention_consistent(root: &Path, count: usize) -> HashSet<usize> {
        for entry in catalog::load(root).unwrap() {
            assert!(
                root.join(&entry.path).is_file(),
                "catalog names missing {}",
                entry.path
            );
            let mut seal = root.join(&entry.path).into_os_string();
            seal.push(".seal.json");
            assert!(
                PathBuf::from(seal).is_file(),
                "catalog names {} without its seal",
                entry.path
            );
        }
        for path in crate::store::walk_public(root).unwrap() {
            let name = path.to_string_lossy().into_owned();
            if let Some(parquet) = name.strip_suffix(".seal.json") {
                assert!(Path::new(parquet).is_file(), "seal without parquet: {name}");
            }
        }
        let store = Store::open(Config::new(root)).unwrap();
        store.shutdown().unwrap();
        let events = all_events(root);
        let kept: HashSet<usize> = events
            .iter()
            .map(|event| event.event_id.trim_start_matches('e').parse().unwrap())
            .collect();
        assert_eq!(kept.len(), events.len(), "duplicate event ids");
        let old: Vec<usize> = kept
            .iter()
            .copied()
            .filter(|index| *index < count)
            .collect();
        if let Some(newest_removed) = (0..count)
            .filter(|index| !kept.contains(index))
            .map(|i| days_ago_of(i, count))
            .min()
        {
            let oldest_kept = old
                .iter()
                .map(|i| days_ago_of(*i, count))
                .max()
                .unwrap_or(i64::MIN);
            assert!(
                newest_removed >= oldest_kept,
                "retention removed a newer day before an older one"
            );
        }
        kept
    }

    fn wait_for(store: &mut Store, timeout: Duration, done: impl Fn(&Stats) -> bool) -> Stats {
        let started = Instant::now();
        loop {
            store.checkpoint().unwrap();
            let stats = store.compaction_stats();
            if done(&stats) {
                return stats;
            }
            assert!(
                started.elapsed() < timeout,
                "retention did not settle: {stats:?}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    #[test]
    fn retention_retires_the_oldest_parts_while_the_writer_appends_and_the_store_reopens() {
        let root = dir("retain-live");
        let old = 80;
        let total = small_parts(&root, old);
        let part = total / old as u64;
        let live = 200;
        let budget = total / 2 + part * live as u64;
        let mut store = Store::open(retention_config(&root, budget, 0)).unwrap();
        // The writer appends to the catalog under the same lock the removal publishes under.
        for index in old..old + live {
            store.push(event(index, now_us())).unwrap();
            if index % 20 == 0 {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        let stats = wait_for(&mut store, Duration::from_secs(30), |stats| {
            stats.retention_retired_parts > 0
                && stats.retention_used_bytes <= budget
                && stats.retired_pending == 0
        });
        let stats = wait_for(&mut store, Duration::from_secs(30), |now| {
            now.retention_runs >= stats.retention_runs + 2
        });
        store.shutdown().unwrap();
        assert_eq!(stats.retention_errors, 0, "{stats:?}");
        assert!(!root.join("retired.jsonl").exists());
        let entries = catalog::load(&root).unwrap();
        assert!(entries.iter().map(|entry| entry.bytes).sum::<u64>() <= budget);
        // Before the fix the parquet went and its seal and catalog row stayed: open
        // failed with "sealed parquet is missing" and readers hit a missing file.
        assert_eq!(
            parquet_count(&root),
            entries.len(),
            "retired files left on disk"
        );
        let kept = assert_retention_consistent(&root, old);
        assert!(kept.len() < old + live, "nothing was retired");
        for index in old..old + live {
            assert!(
                kept.contains(&index),
                "a live event e{index:06} was retired"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_retired_part_stays_readable_until_the_delay_and_readers_never_fail() {
        let root = dir("retain-delay");
        let count = 60;
        let total = small_parts(&root, count);
        let before = catalog::load(&root).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let root = root.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut reads = 0;
                while !stop.load(Ordering::Relaxed) {
                    catalog::read_range(&root, &catalog::Query::full())
                        .expect("reader failed during retention");
                    reads += 1;
                }
                reads
            })
        };
        let mut store = Store::open(retention_config(&root, total / 2, 30)).unwrap();
        let stats = wait_for(&mut store, Duration::from_secs(20), |stats| {
            stats.retention_retired_parts > 0
        });
        let stats = wait_for(&mut store, Duration::from_secs(20), |now| {
            now.retention_runs >= stats.retention_runs + 3
        });
        store.shutdown().unwrap();
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
        assert_eq!(stats.retention_errors, 0, "{stats:?}");
        assert!(stats.retired_pending == 0 || stats.retention_retired_parts > 0);
        // The catalog no longer names them, but a reader that loaded the catalog
        // before the removal still reads every part it was told about.
        let after = catalog::load(&root).unwrap();
        assert!(after.len() < before.len());
        assert!(after.iter().map(|entry| entry.bytes).sum::<u64>() <= total / 2);
        for entry in &before {
            replay::read_events(&root.join(&entry.path)).unwrap();
        }
        // Later passes did not retire more because the first one was still pending.
        assert_eq!(
            stats.retention_retired_parts as usize,
            before.len() - after.len()
        );
        let (deleted, kept) = sweep_retired(&root, 30_000, now_us() / 1000 + 31_000).unwrap();
        assert_eq!((deleted, kept), (before.len() - after.len(), 0));
        assert_eq!(parquet_count(&root), after.len());
        assert_retention_consistent(&root, count);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_retention_floor_allows_the_retired_prefix_and_still_catches_a_later_hole() {
        let root = dir("floor");
        small_parts(&root, 30);
        let mut entries = catalog::load(&root).unwrap();
        entries.sort_by_key(|entry| entry.wal_seq_end);
        // Losing a part above any floor is a hole the reader reports.
        catalog::publish_removal(&root, &[entries[20].path.clone()]).unwrap();
        let err = catalog::read_range(&root, &catalog::Query::full()).unwrap_err();
        assert!(err.contains("missing ingest sequence"), "{err}");
        // Retiring an interleaved prefix raises the floor first: continuity holds above it.
        let removed: Vec<String> = [0usize, 2, 3, 5]
            .iter()
            .map(|i| entries[*i].path.clone())
            .collect();
        let lost = entries[20].path.clone();
        catalog::publish(&root, &entries[20]).unwrap();
        catalog::raise_retention_floor(&root, entries[5].wal_seq_end).unwrap();
        catalog::publish_removal(&root, &removed).unwrap();
        let loaded = catalog::read_range(&root, &catalog::Query::full()).unwrap();
        assert_eq!(loaded.events.len(), 26);
        // Kept parts below the floor are still returned, not hidden.
        assert!(loaded
            .events
            .iter()
            .any(|event| event.ingest_seq == entries[1].wal_seq_end));
        catalog::publish_removal(&root, &[lost]).unwrap();
        assert!(catalog::read_range(&root, &catalog::Query::full()).is_err());
        // The floor never moves down.
        catalog::raise_retention_floor(&root, 1).unwrap();
        assert_eq!(catalog::retention_floor(&root), entries[5].wal_seq_end);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_live_replay_guard_blocks_retention_and_a_dead_one_does_not() {
        let root = dir("retain-guard");
        let count = 40;
        let total = small_parts(&root, count);
        let guard = crate::service::ReplayGuard::acquire(&root).unwrap();
        let mut store = Store::open(retention_config(&root, total / 2, 0)).unwrap();
        let stats = wait_for(&mut store, Duration::from_secs(10), |stats| {
            stats.retention_runs >= 3
        });
        assert!(stats.retention_blocked_by_replay, "{stats:?}");
        assert_eq!(stats.retention_retired_parts, 0);
        assert_eq!(catalog::load(&root).unwrap().len(), count);
        drop(guard);
        // A guard file of a pid that no longer runs does not protect anything.
        fs::write(root.join("replay.active").join("stale"), "999999\n").unwrap();
        let stats = wait_for(&mut store, Duration::from_secs(10), |stats| {
            stats.retention_retired_parts > 0
        });
        store.shutdown().unwrap();
        assert!(!stats.retention_blocked_by_replay);
        assert_retention_consistent(&root, count);
        let _ = fs::remove_dir_all(&root);
    }

    /// Twelve writer days under a manual clock with compaction, retention and a
    /// concurrent reader (as a replay) running. Old ids come back on later days
    /// with new timestamps; every one must be a duplicate while any of its events
    /// can still be read, and only frozen generations entirely below what the
    /// disk still holds may be retired.
    #[test]
    fn dedup_generations_hold_across_days_compaction_retention_and_reopen() {
        let root = dir("gen-days");
        let per_day = 60usize;
        let days = 12usize;
        let first_day = now_us().div_euclid(US_PER_DAY) - days as i64 - 2;
        let mut pushed_new = 0u64;
        let mut repushed = 0u64;
        let mut config = bg_config(&root);
        config.manual_clock = true;
        config.compact_retire_delay_secs = 1; // readers keep a retired file for a second
                                              // Phase 1: ten days, no budget. Reader runs throughout.
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let root = root.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if root.join("catalog.jsonl").exists() {
                        // A part another shard's sealer has not published yet is a
                        // sequence hole the reader reports; a vanished file is a bug.
                        match catalog::read_range(&root, &catalog::Query::full()) {
                            Ok(_) => reads += 1,
                            Err(err) if err.starts_with("missing ingest sequence") => {}
                            Err(err) => panic!("reader failed: {err}"),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                reads
            })
        };
        let write_day =
            |store: &mut Store, day: usize, pushed_new: &mut u64, repushed: &mut u64| {
                let start = (first_day + day as i64) * US_PER_DAY;
                for n in 0..per_day {
                    let at = start + (n as i64 + 1) * 60 * US_PER_SEC;
                    store.set_now_us(at);
                    store.push(event(day * per_day + n, at)).unwrap();
                    *pushed_new += 1;
                }
                // Ids of this day, of the previous day and of the first days again,
                // with new timestamps.
                for back in [0usize, 1, 2, 7, 9, 11] {
                    if back > day {
                        continue;
                    }
                    let index = (day - back) * per_day + (day * 7 + back) % per_day;
                    let at = start + 23 * 3600 * US_PER_SEC + back as i64;
                    store.set_now_us(at);
                    match store.push(event(index, at)) {
                        Err(crate::store::Error::Duplicate(_)) => {}
                        other => panic!("e{index:06} came back on day {day}: {other:?}"),
                    }
                    *repushed += 1;
                }
                store.checkpoint().unwrap();
            };
        {
            let mut store = Store::open(config.clone()).unwrap();
            for day in 0..10 {
                write_day(&mut store, day, &mut pushed_new, &mut repushed);
            }
            let gens = store.dedup_generations();
            assert_eq!(gens.len(), 10, "{gens:?}");
            assert_eq!(
                gens.iter().filter(|gen| gen.3).count(),
                3,
                "days 0..=2 are frozen: {gens:?}"
            );
            // Ids of days 0..=2 offered again on days 7..=9 were answered from disk.
            let dedup = store.dedup_stats();
            assert!(
                dedup.frozen_hits >= 3 && dedup.block_reads >= dedup.frozen_hits,
                "{dedup:?}"
            );
            let stats = store.shutdown().unwrap();
            assert_eq!(
                stats.accepted, pushed_new,
                "a re-delivered id was accepted again"
            );
            assert_eq!(stats.duplicates, repushed);
        }
        let used: u64 = catalog::load(&root)
            .unwrap()
            .iter()
            .map(|entry| entry.bytes)
            .sum();
        // Phase 2: two more days under a budget that forces the oldest days out.
        config.retention_max_bytes = Some(used / 2);
        let accepted_before = pushed_new;
        {
            let mut store = Store::open(config.clone()).unwrap();
            for day in 10..days {
                write_day(&mut store, day, &mut pushed_new, &mut repushed);
            }
            wait_for(&mut store, Duration::from_secs(60), |stats| {
                stats.retention_retired_parts > 0
                    && stats.retired_pending == 0
                    && stats.retention_runs >= 3
            });
            let stats = store.shutdown().unwrap();
            assert_eq!(
                stats.accepted,
                pushed_new - accepted_before,
                "re-accepted after reopen"
            );
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0, "the reader never ran");
        // Reopen: retirement runs at open against `retention.kept_from`.
        let mut store = Store::open(config.clone()).unwrap();
        let kept_from = catalog::kept_from(&root).expect("retention wrote kept_from");
        let gens = store.dedup_generations();
        let on_disk = all_events(&root);
        let low_on_disk = on_disk.iter().map(|event| event.ingest_seq).min().unwrap();
        assert!(
            kept_from <= low_on_disk,
            "kept_from {kept_from} above data {low_on_disk}"
        );
        assert!(
            gens.len() < days,
            "no generation was retired: {gens:?} kept_from {kept_from} low {low_on_disk} rows {}",
            on_disk.len()
        );
        // Retired generations ended at or below kept_from; the seven hot days stay.
        assert!(
            gens[0].1 <= kept_from,
            "a generation with data on disk was retired: {gens:?} kept_from {kept_from}"
        );
        assert!(
            gens.len() >= crate::dedup::HOT_DAYS as usize,
            "a hot generation was retired: {gens:?}"
        );
        let ids: HashSet<String> = on_disk.iter().map(|event| event.event_id.clone()).collect();
        assert_eq!(ids.len(), on_disk.len(), "an id is stored twice");
        // 0 lost: every unique new id is on disk unless retention removed its part
        // (then its sequence is below what the disk holds).
        let retired_ids = (0..days * per_day)
            .filter(|index| !ids.contains(&format!("e{index:06}")))
            .count();
        assert!(
            retired_ids > 0 && retired_ids < days * per_day,
            "retired {retired_ids}"
        );
        // A new id's sequence is its index (duplicates take no sequence). Every
        // missing id was removed by retention: at or below the retention floor.
        let floor = catalog::retention_floor(&root);
        for index in 0..days * per_day {
            if !ids.contains(&format!("e{index:06}")) {
                assert!(
                    index as i64 <= floor,
                    "e{index:06} lost above the retention floor {floor}"
                );
            }
        }
        // 0 re-accepted: every id still on disk is a duplicate now.
        let before = store.stats().duplicates;
        for event in &on_disk {
            let mut again = event.clone();
            again.timestamp_received_us += 1;
            match store.push(again) {
                Err(crate::store::Error::Duplicate(_)) => {}
                other => panic!("{} on disk was accepted again: {other:?}", event.event_id),
            }
        }
        assert_eq!(
            store.stats().duplicates - before,
            on_disk.len() as u64,
            "an id on disk was accepted again"
        );
        assert_eq!(store.stats().accepted, 0);
        // The frozen days were all retired; the retired ids are below kept_from.
        assert_eq!(store.dedup_stats().frozen_gens, 0);
        store.shutdown().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retention_fault_child() {
        let Ok(root) = std::env::var("CAPTURE_V2_RT_ROOT") else {
            return;
        };
        let budget: u64 = std::env::var("CAPTURE_V2_RT_BUDGET")
            .unwrap()
            .parse()
            .unwrap();
        let mut store = Store::open(retention_config(Path::new(&root), budget, 0)).unwrap();
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            store.checkpoint().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        std::process::exit(0);
    }

    #[test]
    fn retention_killed_at_every_step_reopens_consistent_and_finishes() {
        let exe = std::env::current_exe().unwrap();
        let count = 60;
        for stage in [
            "retention_after_intent",
            "retention_after_catalog",
            "delete_between_seal_and_parquet",
            "sweep_before_list_rewrite",
        ] {
            let root = dir(stage);
            let total = small_parts(&root, count);
            let budget = total / 2;
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "compact::background_tests::retention_fault_child",
                    "--test-threads=1",
                ])
                .env("CAPTURE_V2_RT_ROOT", &root)
                .env("CAPTURE_V2_RT_BUDGET", budget.to_string())
                .env("CAPTURE_V2_COMPACT_FAULT", stage)
                .env("RUST_MIN_STACK", "8388608")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(99), "{stage}: the fault did not fire");
            // Reopened without retention: consistent, nothing lost that was not retired.
            let kept = assert_retention_consistent(&root, count);
            if stage == "retention_after_intent" {
                // The intent alone changes nothing: the parts are still published.
                assert_eq!(kept.len(), count, "{stage}");
                assert!(
                    !root.join("retired.jsonl").exists(),
                    "{stage}: stale intent kept"
                );
            }
            // Retention resumes and finishes.
            let mut store = Store::open(retention_config(&root, budget, 0)).unwrap();
            wait_for(&mut store, Duration::from_secs(20), |stats| {
                stats.retention_runs >= 2
                    && stats.retention_used_bytes <= budget
                    && stats.retired_pending == 0
            });
            let stats = store.compaction_stats();
            store.shutdown().unwrap();
            assert_eq!(stats.retention_errors, 0, "{stage}: {stats:?}");
            let entries = catalog::load(&root).unwrap();
            assert!(
                entries.iter().map(|entry| entry.bytes).sum::<u64>() <= budget,
                "{stage}"
            );
            assert!(!root.join("retired.jsonl").exists(), "{stage}");
            assert_eq!(
                parquet_count(&root),
                entries.len(),
                "{stage}: orphan files left"
            );
            let kept = assert_retention_consistent(&root, count);
            assert!(kept.len() < count, "{stage}");
            eprintln!("{stage}: {} of {count} events kept", kept.len());
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_closed_day_is_merged_to_one_part_per_shard_over_several_cycles() {
        let root = dir("day");
        let mut config = bg_config(&root);
        config.compact_window_secs = 60;
        config.compact_interval_ms = 30;
        config.compact_max_files = 8; // forces several batches and a second pass
        let mut store = Store::open(config).unwrap();
        let total = 2_000;
        for index in 0..total {
            store.push(past(index, 2, total, 30)).unwrap();
            if index % 50 == 49 {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        // A writer hands buffered rows to the sealer on its next push; a live
        // recorder always has one. This one lands in today's open window.
        std::thread::sleep(Duration::from_millis(300));
        store.push(event(total, now_us())).unwrap();
        let stats = wait_idle(&mut store, 0, Duration::from_secs(60));
        let old_day = past(0, 2, 1, 1);
        let old_date = crate::store::date_of(old_day.timestamp_received_us);
        let mut per_shard: BTreeMap<u32, usize> = BTreeMap::new();
        for entry in catalog::load(&root).unwrap() {
            if entry.path.contains(&format!("date={old_date}/")) {
                *per_shard.entry(entry.shard).or_default() += 1;
            }
        }
        store.shutdown().unwrap();
        assert_eq!(stats.errors, 0, "{stats:?}");
        assert!(stats.cycles >= 2 && stats.batches >= 4, "{stats:?}");
        assert_eq!(per_shard.len(), 4, "{per_shard:?}");
        assert!(per_shard.values().all(|count| *count == 1), "{per_shard:?}");
        assert_exactly(&root, total + 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_open_window_and_an_open_day_are_left_alone() {
        let root = dir("open-window");
        let mut config = bg_config(&root);
        config.compact_window_secs = 3_600;
        config.compact_grace_secs = 3_600;
        let mut store = Store::open(config).unwrap();
        for index in 0..200 {
            store.push(event(index, now_us())).unwrap();
            if index % 20 == 19 {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        std::thread::sleep(Duration::from_millis(400));
        let before = parquet_count(&root);
        let stats = store.compaction_stats();
        store.shutdown().unwrap();
        assert!(before >= 4, "{before}");
        assert_eq!(stats.batches, 0, "{stats:?}");
        assert!(stats.cycles >= 2, "{stats:?}");
        assert_eq!(stats.eligible_files, 0, "{stats:?}");
        assert_exactly(&root, 200);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bg_fault_child() {
        let Ok(root) = std::env::var("CAPTURE_V2_BG_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let count: usize = std::env::var("CAPTURE_V2_BG_COUNT")
            .unwrap()
            .parse()
            .unwrap();
        let mut config = bg_config(&root);
        config.compact_window_secs = 60;
        config.compact_interval_ms = 1_500; // first cycle after the closed-day rows are in
        let mut store = Store::open(config).unwrap();
        let counter = root.join("pushed");
        // The fault exits from the maintenance thread at any moment; a plain
        // `fs::write` interrupted there leaves an empty counter.
        let note = |pushed: usize| {
            let tmp = root.join("pushed.next");
            fs::write(&tmp, pushed.to_string()).unwrap();
            fs::rename(&tmp, &counter).unwrap();
        };
        for index in 0..count {
            store.push(past(index, 1, count, 20)).unwrap();
            note(index + 1);
        }
        // Live rows keep arriving (open window, never compacted), so the WAL holds
        // unsealed rows when the compaction thread exits this process.
        for live in 0..4_000 {
            store.push(event(count + live, now_us())).unwrap();
            note(count + live + 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::process::exit(0);
    }

    #[test]
    fn a_compactor_killed_at_every_stage_reopens_and_finishes_without_loss() {
        let exe = std::env::current_exe().unwrap();
        let count = 600;
        for stage in [
            "before_output",
            "during_output",
            "after_publish_before_catalog",
            "after_catalog_before_retire",
        ] {
            let root = dir(stage);
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "compact::background_tests::bg_fault_child",
                    "--test-threads=1",
                ])
                .env("CAPTURE_V2_BG_ROOT", &root)
                .env("CAPTURE_V2_BG_COUNT", count.to_string())
                .env("CAPTURE_V2_COMPACT_FAULT", stage)
                .env("RUST_MIN_STACK", "8388608")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(99), "{stage}: the fault did not fire");
            let acked: usize = fs::read_to_string(root.join("pushed"))
                .map(|text| text.trim().parse().unwrap())
                .unwrap_or(0);
            // Reopen without background compaction: the journal is settled before WAL
            // recovery, and recovered rows are sealed into fresh part numbers.
            let store = Store::open(Config::new(&root)).unwrap();
            store.shutdown().unwrap();
            assert!(!root.join("compact.journal").exists(), "{stage}");
            let found = all_events(&root).len();
            // Every acknowledged push is durable; the push after the last counter
            // write may or may not have been acknowledged.
            assert!(
                found == acked || found == acked + 1,
                "{stage}: {found} events, {acked} pushes acknowledged"
            );
            assert_exactly(&root, found);
            // A background writer then finishes the merge in later cycles.
            let mut config = bg_config(&root);
            config.compact_window_secs = 60;
            let mut store = Store::open(config).unwrap();
            let stats = wait_idle(&mut store, 0, Duration::from_secs(30));
            store.shutdown().unwrap();
            assert_eq!(stats.errors, 0, "{stage}: {stats:?}");
            assert_exactly(&root, found);
            eprintln!(
                "{stage}: {found} events kept ({acked} acknowledged), {} parts after",
                parquet_count(&root)
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_planned_output_is_not_catalogued_next_to_its_sources_on_reopen() {
        let exe = std::env::current_exe().unwrap();
        let root = dir("planned-reopen");
        {
            let mut config = Config::new(&root);
            config.wal_sync_every = 1;
            config.target_bytes = 1;
            config.row_group_rows = 1;
            let mut store = Store::open(config).unwrap();
            for index in 0..6 {
                store.push(past(index, 1, 6, 1)).unwrap();
            }
            store.shutdown().unwrap();
        }
        let sources = catalog::load(&root).unwrap().len();
        assert!(sources >= 4, "{sources}");
        let status = std::process::Command::new(&exe)
            .args(["--exact", "compact::tests::fault_child", "--test-threads=1"])
            .env("CAPTURE_V2_COMPACT_ROOT", &root)
            .env("CAPTURE_V2_COMPACT_FAULT", "after_publish_before_catalog")
            .env("RUST_MIN_STACK", "8388608")
            .status()
            .unwrap();
        assert!(!status.success());
        let journal = read_journal(&root).unwrap().unwrap();
        assert_eq!(journal.stage, "planned");
        assert!(root.join(&journal.output).is_file());
        // Before the fix, reconcile catalogued the output next to its sources and
        // the next resume deleted a file the catalog named.
        let store = Store::open(Config::new(&root)).unwrap();
        drop(store);
        let catalog = catalog::load(&root).unwrap();
        assert!(!catalog.iter().any(|entry| entry.path == journal.output));
        assert_eq!(catalog.len(), sources);
        assert!(!root.join(&journal.output).exists());
        assert!(read_journal(&root).unwrap().is_none());
        assert_exactly(&root, 6);
        // The sources compact normally afterwards.
        let report = run_with(
            &root,
            &Options {
                target_bytes: u64::MAX,
                min_files: 2,
                max_files: 8,
            },
        )
        .unwrap();
        assert!(report.batches >= 1);
        assert_exactly(&root, 6);
        let _ = fs::remove_dir_all(&root);
    }

    fn compacted_store(label: &str, count: usize) -> PathBuf {
        let root = dir(label);
        let mut config = bg_config(&root);
        config.compact_window_secs = 60;
        let mut store = Store::open(config).unwrap();
        for index in 0..count {
            store.push(past(index, 1, count, 10)).unwrap();
            if index % 40 == 39 {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        let stats = wait_idle(&mut store, 0, Duration::from_secs(30));
        store.shutdown().unwrap();
        assert!(stats.batches >= 1, "{stats:?}");
        root
    }

    #[test]
    fn a_lost_catalog_is_rebuilt_from_the_compacted_seals() {
        let root = compacted_store("lost-catalog", 400);
        let before = catalog::load(&root).unwrap();
        fs::remove_file(root.join("catalog.jsonl")).unwrap();
        let store = Store::open(Config::new(&root)).unwrap();
        drop(store);
        let mut after = catalog::load(&root).unwrap();
        let mut expected = before.clone();
        after.sort_by(|a, b| a.path.cmp(&b.path));
        expected.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(after, expected);
        assert_exactly(&root, 400);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_compacted_part_rewritten_with_the_same_length_fails_the_digest() {
        let root = compacted_store("digest-output", 400);
        let entry = catalog::load(&root).unwrap().into_iter().next().unwrap();
        let path = root.join(&entry.path);
        let original = fs::read(&path).unwrap();
        let mut bytes = original.clone();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x55;
        fs::write(&path, &bytes).unwrap();
        assert!(Store::open(Config::new(&root)).is_err());
        assert!(catalog::read_range(&root, &catalog::Query::full()).is_err());
        fs::write(&path, &original).unwrap();
        drop(Store::open(Config::new(&root)).unwrap());
        assert_exactly(&root, 400);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_damaged_after_open_stops_the_batch_and_changes_nothing() {
        let root = dir("digest-source");
        {
            let mut config = Config::new(&root);
            config.wal_sync_every = 1;
            config.target_bytes = 1;
            config.row_group_rows = 1;
            let mut store = Store::open(config).unwrap();
            for index in 0..6 {
                store.push(past(index, 1, 6, 1)).unwrap();
            }
            store.shutdown().unwrap();
        }
        let before = catalog::load(&root).unwrap();
        let victim = root.join(&before[1].path);
        let original = fs::read(&victim).unwrap();
        let mut bytes = original.clone();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x55;
        fs::write(&victim, &bytes).unwrap();
        let schedule = Schedule {
            window_secs: 60,
            grace_secs: 0,
            target_bytes: 64 << 20,
            max_files: 64,
            max_rows: 1_000_000,
            retire_delay_secs: 0,
        };
        let lock = Mutex::new(());
        let stop = AtomicBool::new(false);
        let mut stats = Stats::default();
        let err = run_scheduled(
            &root,
            &schedule,
            now_us(),
            |shard, minimum| crate::store::reserve_persisted(&root, shard, minimum),
            &lock,
            &stop,
            &mut stats,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mismatched seal"), "{err}");
        assert_eq!(catalog::load(&root).unwrap(), before);
        // Restored bytes: the next cycle finishes the same batch.
        fs::write(&victim, &original).unwrap();
        let report = run_scheduled(
            &root,
            &schedule,
            now_us(),
            |shard, minimum| crate::store::reserve_persisted(&root, shard, minimum),
            &lock,
            &stop,
            &mut stats,
        )
        .unwrap();
        assert!(report.batches >= 1, "{report:?}");
        assert_exactly(&root, 6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_removed_before_publication_abandons_the_batch() {
        let root = dir("abandon");
        {
            let mut config = Config::new(&root);
            config.wal_sync_every = 1;
            config.target_bytes = 1;
            config.row_group_rows = 1;
            let mut store = Store::open(config).unwrap();
            for index in 0..6 {
                store.push(past(index, 1, 6, 1)).unwrap();
            }
            store.shutdown().unwrap();
        }
        let entries = catalog::load(&root).unwrap();
        let journal = Journal {
            stage: "planned".into(),
            sources: entries.iter().map(|entry| entry.path.clone()).collect(),
            output: output_path("1970-01-01", 0, 999_999),
            shard: 0,
            part_no: 999_999,
            date: "1970-01-01".into(),
            codec: "snappy".into(),
            layout: "normalized".into(),
        };
        write_journal(&root, &journal).unwrap();
        fs::remove_file(root.join(&entries[0].path)).unwrap();
        let mut report = Report::default();
        resume_journal(&root, &mut report, None).unwrap();
        assert_eq!(report.abandoned, 1);
        assert!(read_journal(&root).unwrap().is_none());
        assert_eq!(catalog::load(&root).unwrap(), entries);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn library_default_is_off_and_the_production_recorder_is_on() {
        // `Config::new` is the library and test default; the recorder opens
        // `Config::production(..).with_compaction_env()`.
        let root = dir("off");
        let store = Store::open(Config::new(&root)).unwrap();
        assert!(!store.compaction_stats().enabled);
        drop(store);
        let _ = fs::remove_dir_all(&root);
        let root = dir("on");
        let none = |_: &str| None::<String>;
        let store = Store::open(Config::production(&root).with_compaction_vars(none)).unwrap();
        let stats = store.compaction_stats();
        assert!(stats.enabled);
        assert_eq!(stats.window_secs, 900);
        assert!(stats.config_warnings.is_empty());
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    fn with_vars(pairs: &[(&str, &str)]) -> Config {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::production("/nonexistent").with_compaction_vars(move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn the_operator_switch_turns_compaction_off_and_on() {
        for off in ["off", "OFF", " Off ", "0", "false", "no", "disabled"] {
            let cfg = with_vars(&[("CAPTURE_V2_COMPACT", off)]);
            assert_eq!(cfg.compact_window_secs, 0, "{off:?}");
            assert!(cfg.compact_env_warnings.is_empty(), "{off:?}");
        }
        for on in ["on", "1", "true", "ON", "", "yes"] {
            let cfg = with_vars(&[("CAPTURE_V2_COMPACT", on)]);
            assert_eq!(cfg.compact_window_secs, 900, "{on:?}");
            assert!(cfg.compact_env_warnings.is_empty(), "{on:?}");
        }
        // Tuning variables are ignored when the switch is off.
        let cfg = with_vars(&[
            ("CAPTURE_V2_COMPACT", "off"),
            ("CAPTURE_V2_COMPACT_WINDOW_SECS", "600"),
        ]);
        assert_eq!(cfg.compact_window_secs, 0);
        let cfg = with_vars(&[
            ("CAPTURE_V2_COMPACT", "on"),
            ("CAPTURE_V2_COMPACT_WINDOW_SECS", "1800"),
            ("CAPTURE_V2_COMPACT_INTERVAL_SECS", "30"),
            ("CAPTURE_V2_COMPACT_TARGET_MIB", "32"),
            ("CAPTURE_V2_COMPACT_MAX_ROWS", "10000"),
        ]);
        assert_eq!(cfg.compact_window_secs, 1800);
        assert_eq!(cfg.compact_interval_ms, 30_000);
        assert_eq!(cfg.compact_target_bytes, 32 * 1024 * 1024);
        assert_eq!(cfg.compact_max_rows, 10_000);
    }

    #[test]
    fn a_bad_operator_value_keeps_the_default_and_is_reported() {
        let cfg = with_vars(&[("CAPTURE_V2_COMPACT", "of")]);
        assert_eq!(cfg.compact_window_secs, 900);
        assert_eq!(cfg.compact_env_warnings.len(), 1);
        let cfg = with_vars(&[
            ("CAPTURE_V2_COMPACT_WINDOW_SECS", "5"),
            ("CAPTURE_V2_COMPACT_TARGET_MIB", "lots"),
            ("CAPTURE_V2_COMPACT_MAX_ROWS", "-1"),
            ("CAPTURE_V2_COMPACT_INTERVAL_SECS", "0"),
        ]);
        assert_eq!(cfg.compact_window_secs, 900);
        assert_eq!(cfg.compact_interval_ms, 60_000);
        assert_eq!(cfg.compact_target_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.compact_max_rows, 25_000);
        assert_eq!(
            cfg.compact_env_warnings.len(),
            4,
            "{:?}",
            cfg.compact_env_warnings
        );
        // The warnings reach status.json through the compaction stats.
        let root = dir("warn");
        let mut cfg = with_vars(&[("CAPTURE_V2_COMPACT", "maybe")]);
        cfg.root = root.clone();
        let store = Store::open(cfg).unwrap();
        let stats = store.compaction_stats();
        assert!(stats.enabled);
        assert_eq!(stats.config_warnings.len(), 1);
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn civil_days_matches_the_calendar() {
        assert_eq!(civil_days("1970-01-01"), Some(0));
        assert_eq!(civil_days("2026-12-13"), Some(20_800));
        assert_eq!(civil_days("2000-03-01"), Some(11_017));
        assert_eq!(civil_days("2026-13-01"), None);
        assert_eq!(civil_days("x"), None);
    }
}
