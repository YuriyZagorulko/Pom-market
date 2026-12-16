//! Durable ingestion: WAL, bounded per-shard Parquet writers, atomic seal.
//!
//! An open Parquet file is not the durability boundary. The WAL durable prefix
//! is. `PushOutcome.durable` is true only after that prefix is fsynced.
//!
//! A seal is complete only after, in order: the parquet file is renamed and
//! its directory is fsynced, `committed.ids` is fsynced, the dedup log is
//! flushed, and the catalog line is appended and fsynced. The watermark and
//! the WAL compaction run only after that catalog append succeeds. A failed
//! catalog append returns an error. The next open publishes the seal from
//! its `.seal.json` once.
//!
//! Part numbers come from `part-cursor.json`, which is fsynced before a part
//! or a compaction output is created. A crash burns the reserved number.
//! Compaction and the writer share that cursor, so a merged part cannot reuse
//! the next live part number. Recovery reads `.seal.json` files, not only the
//! catalog, and ignores a torn last WAL or dedup frame.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::book::BookRegistry;
use crate::dedup::IdIndex;
use crate::event::{shard_key, shard_of, CaptureEvent, Codec, Layout, SCHEMA_VERSION};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(String),
    #[error("duplicate event {0}")]
    Duplicate(String),
    #[error("disk full on shard {0}")]
    DiskFull(u32),
    #[error("{0}")]
    InsufficientSpace(String),
    #[error("backpressure on shard {0}: {1} buffered rows")]
    Backpressure(u32, usize),
    /// A store written before the dedup generations (`committed.ids` / `dedup/log`).
    /// The recorder no longer migrates that format: a full reset starts a fresh store.
    #[error("incompatible legacy capture store: {0}")]
    LegacyStore(String),
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn map_compact_error(err: crate::compact::CompactError) -> Error {
    match err {
        crate::compact::CompactError::InsufficientSpace { .. } => {
            Error::InsufficientSpace(err.to_string())
        }
        crate::compact::CompactError::Stat { .. } => Error::Io(err.to_string()),
        crate::compact::CompactError::Other(message) => Error::Io(message),
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub root: PathBuf,
    pub shards: u32,
    pub target_bytes: u64,
    pub max_age_us: i64,
    pub row_group_rows: usize,
    pub max_buffered_rows: usize,
    pub codec: Codec,
    pub layout: Layout,
    pub wal_sync_every: u32,
    pub wal_sync_max_age_us: i64,
    /// Dedup bucket frames flush after this many ids, or after `dedup_batch_age_us`.
    pub dedup_batch_max: usize,
    pub dedup_batch_age_us: i64,
    pub manual_clock: bool,
    /// When set, Parquet encoding runs on a seal thread. The ingest path only
    /// appends the WAL and queues row batches.
    pub async_seal: bool,
    pub seal_queue_bound: usize,
    /// Async sealer closes a shard after this many buffered rows.
    pub seal_flush_rows: usize,
    /// Async sealer closes a shard this many milliseconds after its oldest row.
    pub seal_max_age_ms: u64,
    /// Ingest refuses new events when unsealed payload exceeds this many bytes.
    pub unsealed_max_bytes: u64,
    /// Ingest refuses new events when the WAL file exceeds this many bytes
    /// and compaction cannot yet drop records.
    pub wal_max_bytes: u64,
    /// Flushed event ids may grow until this count. The next new id returns
    /// an error instead of being treated as a duplicate or dropped.
    pub dedup_max_ids: usize,
    /// Test hook. The seal thread takes this lock before each receive.
    pub sealer_gate: Option<Arc<Mutex<()>>>,
    /// Background compaction window. `0` leaves background compaction off;
    /// `compact_open` and `compact_directory` still work.
    pub compact_window_secs: u64,
    pub compact_grace_secs: u64,
    /// How often the compaction thread plans a cycle.
    pub compact_interval_ms: u64,
    pub compact_target_bytes: u64,
    pub compact_max_files: usize,
    pub compact_max_rows: u64,
    /// Replaced sources are deleted this long after the catalog stops naming them.
    pub compact_retire_delay_secs: u64,
    /// Operator variables that could not be applied (see `with_compaction_vars`).
    pub compact_env_warnings: Vec<String>,
    /// Storage budget for published parts. When set, the maintenance thread retires
    /// the oldest catalogued parts while the store is above it (`compact::retain_within`).
    pub retention_max_bytes: Option<u64>,
}

impl Config {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            shards: 4,
            target_bytes: 32 * 1024 * 1024,
            max_age_us: 15 * 60 * 1_000_000,
            row_group_rows: 4_096,
            max_buffered_rows: 8_192,
            codec: Codec::Snappy,
            layout: Layout::Normalized,
            wal_sync_every: 64,
            wal_sync_max_age_us: 1_000_000,
            dedup_batch_max: 16,
            dedup_batch_age_us: 1_000_000,
            manual_clock: false,
            async_seal: false,
            seal_queue_bound: 2,
            sealer_gate: None,
            seal_flush_rows: 4_096,
            seal_max_age_ms: 30_000,
            unsealed_max_bytes: 64 * 1024 * 1024,
            wal_max_bytes: 64 * 1024 * 1024,
            dedup_max_ids: 32_000_000,
            compact_window_secs: 0,
            compact_grace_secs: 60,
            compact_interval_ms: 60_000,
            compact_target_bytes: 64 * 1024 * 1024,
            compact_max_files: 4_096,
            compact_max_rows: 25_000,
            compact_retire_delay_secs: 0,
            compact_env_warnings: Vec::new(),
            retention_max_bytes: None,
        }
    }

    /// Production recorder settings. Async seal is on: a shard part closes after
    /// 5 s, 2048 rows or 8 MiB, whichever comes first (`max_age_us` applies only to
    /// the synchronous path). Background compaction is on.
    pub fn production(root: impl Into<PathBuf>) -> Self {
        let mut cfg = Self::new(root);
        cfg.shards = 4;
        cfg.target_bytes = 8 * 1024 * 1024;
        cfg.max_age_us = 6 * 60 * 60 * 1_000_000;
        cfg.codec = Codec::Snappy;
        cfg.async_seal = true;
        cfg.wal_sync_every = 16;
        cfg.wal_sync_max_age_us = 1_000_000;
        cfg.seal_flush_rows = 2_048;
        cfg.seal_max_age_ms = 5_000;
        cfg.unsealed_max_bytes = 16 * 1024 * 1024;
        cfg.wal_max_bytes = 32 * 1024 * 1024;
        // Live seals close every 5 s per shard, so a day is tens of thousands of
        // small parts. The compaction thread merges each closed 15-minute window,
        // then each closed day, off the ingest thread.
        cfg.compact_window_secs = 900;
        cfg.compact_grace_secs = 60;
        cfg.compact_interval_ms = 60_000;
        cfg.compact_target_bytes = 64 * 1024 * 1024;
        cfg.compact_max_files = 4_096;
        // ~170 MiB peak per batch at the measured ~7 KiB of decoded row; a part of
        // 25k production rows is about 8 MB on disk.
        cfg.compact_max_rows = 25_000;
        // A replay that loaded the catalog before a merge reads the old parts; one
        // hour is well past a full read of the compacted store.
        cfg.compact_retire_delay_secs = 3_600;
        cfg
    }

    /// Operator overrides for background compaction, read once at open:
    /// `CAPTURE_V2_COMPACT=off` turns it off; `CAPTURE_V2_COMPACT_WINDOW_SECS`,
    /// `CAPTURE_V2_COMPACT_INTERVAL_SECS`, `CAPTURE_V2_COMPACT_TARGET_MIB` and
    /// `CAPTURE_V2_COMPACT_MAX_ROWS` tune it.
    pub fn with_compaction_env(self) -> Self {
        self.with_compaction_vars(|name| std::env::var(name).ok())
    }

    /// `with_compaction_env` over any variable source. A value that cannot be
    /// read keeps the default and is listed in `compact_env_warnings`, which the
    /// recorder publishes in `status.json`: a typo never stops recording and is
    /// never silent.
    pub fn with_compaction_vars(mut self, var: impl Fn(&str) -> Option<String>) -> Self {
        let mut warn = |text: String| self.compact_env_warnings.push(text);
        let mut off = false;
        if let Some(raw) = var("CAPTURE_V2_COMPACT") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "off" | "0" | "false" | "no" | "disabled" => off = true,
                "" | "on" | "1" | "true" | "yes" | "enabled" => {}
                _ => warn(format!(
                    "CAPTURE_V2_COMPACT={raw:?} is not on/off; compaction keeps its default"
                )),
            }
        }
        let mut number = |name: &str, range: std::ops::RangeInclusive<u64>| -> Option<u64> {
            let raw = var(name)?;
            if raw.trim().is_empty() {
                return None;
            }
            match raw.trim().parse::<u64>() {
                Ok(v) if range.contains(&v) => Some(v),
                _ => {
                    warn(format!(
                        "{name}={raw:?} is outside {}..={}; the default is kept",
                        range.start(),
                        range.end()
                    ));
                    None
                }
            }
        };
        let window = number("CAPTURE_V2_COMPACT_WINDOW_SECS", 60..=86_400);
        let interval = number("CAPTURE_V2_COMPACT_INTERVAL_SECS", 1..=86_400);
        let target = number("CAPTURE_V2_COMPACT_TARGET_MIB", 1..=1_024);
        let rows = number("CAPTURE_V2_COMPACT_MAX_ROWS", 1_000..=1_000_000);
        if off {
            self.compact_window_secs = 0;
            return self;
        }
        if self.compact_window_secs > 0 {
            if let Some(secs) = window {
                self.compact_window_secs = secs;
            }
            if let Some(secs) = interval {
                self.compact_interval_ms = secs * 1000;
            }
            if let Some(mib) = target {
                self.compact_target_bytes = mib * 1024 * 1024;
            }
            if let Some(rows) = rows {
                self.compact_max_rows = rows;
            }
        }
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct PushOutcome {
    pub ingest_seq: i64,
    pub shard: u32,
    pub sealed: bool,
    /// True only when this event's WAL record is inside the synced prefix.
    /// Dedup batching is not part of this bit. Call `sync_durable` before a
    /// cursor move when `wal_sync_every` is greater than one.
    pub durable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreStats {
    pub accepted: u64,
    pub duplicates: u64,
    pub sealed_files: u64,
    pub sealed_rows: u64,
    pub sealed_bytes: u64,
    pub wal_bytes_written: u64,
    #[serde(default)]
    pub durability_latency: crate::durability::DurabilityLatency,
    pub flush_us: Vec<u64>,
    pub rotate_us: Vec<u64>,
    pub recovered_events: u64,
    pub discarded_tmp: u64,
    pub registered_orphans: u64,
    #[serde(default)]
    pub seal_thread: String,
    #[serde(default)]
    pub wal_fsyncs: u64,
    #[serde(default)]
    pub dedup_fsyncs: u64,
    #[serde(default)]
    pub dedup_pending: u64,
    /// Dedup generations rebuilt from parts at open (damaged or missing file).
    #[serde(default)]
    pub dedup_rebuilt_gens: u64,
    /// Dedup generations retired after retention removed all their events.
    #[serde(default)]
    pub dedup_retired_gens: u64,
    /// Ids read back from seals written before their dedup batch was durable.
    #[serde(default)]
    pub dedup_restored_ids: u64,
    #[serde(default)]
    pub unsealed_bytes: u64,
    #[serde(default)]
    pub wal_outstanding_bytes: u64,
    #[serde(default)]
    pub backpressure_events: u64,
    #[serde(default)]
    pub oldest_unsealed_ms: u64,
    #[serde(default)]
    pub catalog_errors: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Seal {
    pub(crate) path: String,
    pub(crate) sha256: String,
    pub(crate) rows: u64,
    pub(crate) bytes: u64,
    pub(crate) shard: u32,
    pub(crate) date: String,
    pub(crate) part_no: u64,
    pub(crate) wal_seq_end: i64,
    pub(crate) codec: String,
    pub(crate) layout: String,
    pub(crate) schema_version: String,
    pub(crate) data_start_us: Option<i64>,
    pub(crate) data_end_us: Option<i64>,
}

struct OpenPart {
    tmp: PathBuf,
    final_path: PathBuf,
    writer: ArrowWriter<File>,
    rows_in_file: u64,
    opened_us: i64,
    date: String,
    part_no: u64,
    last_seq: i64,
    start_us: Option<i64>,
    end_us: Option<i64>,
}

struct Shard {
    buffer: Vec<CaptureEvent>,
    open: Option<OpenPart>,
    next_part: u64,
    /// Highest ingest sequence routed to this shard.
    last_pushed: i64,
    /// A lower bound of the sequences of this shard not yet in a published seal
    /// (`None`: every row is sealed). The dedup index keeps their generations.
    unsealed_low: Option<i64>,
}

pub struct Store {
    /// Exclusive owner of `cfg.root`. Dropped after the sealer has joined,
    /// which releases the kernel lock even if this process is killed.
    #[allow(dead_code)]
    dir_lock: DirLock,
    cfg: Config,
    wal: Wal,
    shards: Vec<Shard>,
    books: BookRegistry,
    ids: IdIndex,
    /// Highest ingest_seq included in a validated seal for that shard.
    /// -1 means nothing is sealed. This is the WAL truncation watermark.
    sealed_through: Vec<i64>,
    committed_seq: i64,
    stats: StoreStats,
    now_us: i64,
    fail_shards: HashSet<u32>,
    schema: Arc<Schema>,
    seal_tx: Option<SyncSender<SealMsg>>,
    seal_rx: Option<Receiver<SealNote>>,
    seal_thread: Option<JoinHandle<()>>,
    stop_seal: Option<Arc<AtomicBool>>,
    /// Bytes the seal thread is holding and has not finished writing.
    seal_pending_bytes: Arc<AtomicU64>,
    oldest_unsealed_ms: Arc<AtomicU64>,
    published: HashSet<String>,
    /// Next unused part number per shard. Shared with the async sealer.
    /// Compaction reserves from this cursor before it writes.
    parts: Arc<Mutex<PartCursor>>,
    catalog_failures: u32,
    dedup_retire_checked_ms: i64,
    /// Held for every catalog append and for a compaction catalog replacement.
    catalog_lock: Arc<Mutex<()>>,
    /// Held by one compaction batch at a time, and by retention, so a compaction
    /// journal never races another compactor or a delete.
    maintenance: Arc<Mutex<()>>,
    compactor: Option<JoinHandle<()>>,
    stop_compactor: Arc<AtomicBool>,
    compact_stats: Arc<Mutex<crate::compact::Stats>>,
}

/// Monotonic part numbers for one capture directory.
///
/// `next[shard]` is the next part number that has not been reserved. Opening a
/// live part, sealing on the async thread, and compaction all reserve through
/// this cursor before creating a file. The value is fsynced to
/// `part-cursor.json` before the caller may write that part. A crash after the
/// reservation burns the number. It is never reused, including when compaction
/// is interrupted and resumed from `compact.journal`.
struct PartCursor {
    root: PathBuf,
    next: Vec<u64>,
}

impl PartCursor {
    fn new(root: PathBuf, shards: usize) -> Self {
        Self {
            root,
            next: vec![1; shards.max(1)],
        }
    }

    fn apply_floor(&mut self, floor: &[u64]) -> Result<()> {
        if let Ok(text) = fs::read_to_string(self.root.join("part-cursor.json")) {
            if let Ok(saved) = serde_json::from_str::<Vec<u64>>(&text) {
                for (index, value) in saved.into_iter().enumerate() {
                    if index < self.next.len() {
                        self.next[index] = self.next[index].max(value);
                    }
                }
            }
        }
        for (index, value) in floor.iter().enumerate() {
            if index < self.next.len() {
                self.next[index] = self.next[index].max(*value);
            }
        }
        self.persist()
    }

    fn reserve(&mut self, shard: u32, minimum: u64) -> Result<u64> {
        let index = shard as usize;
        if index >= self.next.len() {
            return Err(Error::Io(format!(
                "shard {shard} is outside the part cursor"
            )));
        }
        let chosen = minimum.max(self.next[index]);
        self.next[index] = chosen.saturating_add(1);
        self.persist()?;
        Ok(chosen)
    }

    fn persist(&self) -> Result<()> {
        let body = serde_json::to_vec(&self.next).map_err(|err| Error::Io(err.to_string()))?;
        atomic_write(&self.root.join("part-cursor.json"), &body)
    }
}

/// Reserve a part when no writer is open. Compaction after `Store` is dropped
/// uses the same `part-cursor.json` the writer persisted.
pub(crate) fn reserve_persisted(
    root: &Path,
    shard: u32,
    minimum: u64,
) -> std::result::Result<u64, String> {
    let path = root.join("part-cursor.json");
    let mut next: Vec<u64> = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| vec![1]);
    let index = shard as usize;
    if next.len() <= index {
        next.resize(index + 1, 1);
    }
    let chosen = minimum.max(next[index]);
    next[index] = chosen.saturating_add(1);
    let body = serde_json::to_vec(&next).map_err(|err| err.to_string())?;
    atomic_write(&path, &body).map_err(|err| err.to_string())?;
    Ok(chosen)
}

fn lock_parts(parts: &Mutex<PartCursor>) -> std::sync::MutexGuard<'_, PartCursor> {
    parts.lock().unwrap_or_else(|err| err.into_inner())
}

/// Process-wide exclusive ownership of one capture directory.
///
/// `flock(LOCK_EX | LOCK_NB)` is taken on `capture.lock` and held until this
/// value is dropped. The kernel releases that lock when the process exits,
/// including after `SIGKILL`, so a leftover lock file is not a stale owner.
/// The file is never unlinked: replacing it would let two processes lock two
/// different inodes.
struct DirLock {
    _file: File,
}

impl DirLock {
    fn acquire(root: &Path) -> Result<Self> {
        let path = root.join("capture.lock");
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)?;
        // Linux: LOCK_EX = 2, LOCK_NB = 4. The call is atomic; two processes
        // cannot both observe success.
        let rc = unsafe { flock(file.as_raw_fd(), 2 | 4) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(11)
                || err.raw_os_error() == Some(35)
            {
                return Err(Error::Io(format!(
                    "capture directory {} is owned by another process",
                    root.display()
                )));
            }
            return Err(err.into());
        }
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        file.sync_all()?;
        Ok(Self { _file: file })
    }

    #[cfg(test)]
    fn cloexec(&self) -> bool {
        use std::os::unix::io::AsRawFd;
        // F_GETFD = 1, FD_CLOEXEC = 1. Rust opens this file with O_CLOEXEC, so a
        // child that reaches exec cannot keep the flock. The fork-before-exec
        // window is only the test harness, which spawns this binary.
        unsafe { fcntl(self._file.as_raw_fd(), 1) & 1 == 1 }
    }
}

#[cfg(test)]
extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

impl Store {
    pub fn open(cfg: Config) -> Result<Self> {
        fs::create_dir_all(&cfg.root)?;
        fs::create_dir_all(cfg.root.join("capture_v2"))?;
        // Fail before the WAL/dedup rebuild on a pre-generation store. `rebuild_dedup` reads
        // every part in the id ranges; on a 23k-part 2026-12-13 store that looked like a hang
        // at `opening store` (2026-12-14). Compatibility was retired with the full capture
        // reset: refuse it, leave every file untouched, and let the operator use a fresh dir.
        let legacy_committed = cfg.root.join("committed.ids");
        let legacy_dedup_log = cfg.root.join("dedup").join("log");
        if legacy_committed.exists() || legacy_dedup_log.exists() {
            return Err(Error::LegacyStore(format!(
                "{} contains committed.ids or dedup/log (pre-generation dedup). This recorder \
                 neither migrates nor rebuilds that format; start with an empty capture store. \
                 Existing files were not modified.",
                cfg.root.display()
            )));
        }
        let part_root = cfg.root.clone();
        let shard_slots = cfg.shards.max(1) as usize;
        let dir_lock = DirLock::acquire(&cfg.root)?;
        let mut store = Self {
            dir_lock,
            schema: event_schema(cfg.layout),
            wal: Wal::open(&cfg.root)?,
            shards: (0..cfg.shards.max(1))
                .map(|_| Shard {
                    buffer: Vec::new(),
                    open: None,
                    next_part: 1,
                    last_pushed: -1,
                    unsealed_low: None,
                })
                .collect(),
            books: BookRegistry::default(),
            ids: IdIndex::open(
                &cfg.root,
                cfg.dedup_batch_max,
                std::time::Duration::from_micros(cfg.dedup_batch_age_us.max(0) as u64),
                cfg.dedup_max_ids,
            )?,
            sealed_through: vec![-1; cfg.shards.max(1) as usize],
            committed_seq: -1,
            stats: StoreStats::default(),
            now_us: system_now_us(),
            fail_shards: HashSet::new(),
            cfg,
            seal_tx: None,
            seal_rx: None,
            seal_thread: None,
            stop_seal: None,
            seal_pending_bytes: Arc::new(AtomicU64::new(0)),
            oldest_unsealed_ms: Arc::new(AtomicU64::new(0)),
            published: HashSet::new(),
            parts: Arc::new(Mutex::new(PartCursor::new(part_root, shard_slots))),
            catalog_failures: 0,
            dedup_retire_checked_ms: 0,
            catalog_lock: Arc::new(Mutex::new(())),
            maintenance: Arc::new(Mutex::new(())),
            compactor: None,
            stop_compactor: Arc::new(AtomicBool::new(false)),
            compact_stats: Arc::new(Mutex::new(crate::compact::Stats::default())),
        };
        // Settle an unfinished compaction first. WAL recovery below seals rows into
        // new parts; it must not take the part number a `planned` journal reserved,
        // and reconcile must not catalogue a half-done output next to its sources.
        let retire_at = (store.cfg.compact_retire_delay_secs > 0).then(|| system_now_us() / 1000);
        crate::compact::resume_at_open(&store.cfg.root, retire_at).map_err(Error::Io)?;
        crate::compact::sweep_retired(
            &store.cfg.root,
            (store.cfg.compact_retire_delay_secs as i64).saturating_mul(1000),
            system_now_us() / 1000,
        )
        .map_err(Error::Io)?;
        store.recover()?;
        store.bootstrap_parts()?;
        crate::catalog::reconcile(&store.cfg.root).map_err(Error::Io)?;
        store.rebuild_dedup()?;
        store.retire_dedup(true)?;
        if let Ok(entries) = crate::catalog::load(&store.cfg.root) {
            store.published = entries.into_iter().map(|entry| entry.sha256).collect();
        }
        store.start_sealer()?;
        store.start_compactor()?;
        Ok(store)
    }

    pub fn stats(&self) -> &StoreStats {
        &self.stats
    }

    pub fn books(&self) -> &BookRegistry {
        &self.books
    }

    pub fn set_now_us(&mut self, now_us: i64) {
        self.now_us = now_us;
    }

    pub fn advance_us(&mut self, delta: i64) {
        self.now_us = self.now_us.saturating_add(delta);
    }

    pub fn fail_shard(&mut self, shard: u32) {
        self.fail_shards.insert(shard);
    }

    pub fn clear_failures(&mut self) {
        self.fail_shards.clear();
    }

    pub fn root(&self) -> &Path {
        &self.cfg.root
    }

    #[cfg(test)]
    fn lock_is_cloexec(&self) -> bool {
        self.dir_lock.cloexec()
    }

    /// Merge small sealed Parquet files. The directory lock is held for the
    /// call. A store must not be open on `root` in this process: `flock` is
    /// per process, so call this only after the writer has been dropped.
    pub fn compact_directory(root: &Path) -> Result<crate::compact::Report> {
        let _lock = DirLock::acquire(root)?;
        crate::compact::run(root).map_err(map_compact_error)
    }

    /// One scheduled compaction cycle on a directory no writer holds (operator tool
    /// and benchmarks). The directory lock is held for the call.
    pub fn compact_directory_scheduled(
        root: &Path,
        schedule: &crate::compact::Schedule,
        now_us: i64,
    ) -> Result<(crate::compact::Report, crate::compact::Stats)> {
        let _lock = DirLock::acquire(root)?;
        let lock = Mutex::new(());
        let stop = AtomicBool::new(false);
        let mut stats = crate::compact::Stats::default();
        let report = crate::compact::run_scheduled(
            root,
            schedule,
            now_us,
            |shard, minimum| reserve_persisted(root, shard, minimum),
            &lock,
            &stop,
            &mut stats,
        )
        .map_err(map_compact_error)?;
        Ok((report, stats))
    }

    /// Compact seals this open store has already published. Catalog appends
    /// happen on this thread, so the call does not take a second directory lock
    /// and does not race another writer. A seal the sealer has not handed back
    /// yet is absent from the catalog and is left in place.
    pub fn compact_open(&mut self) -> Result<crate::compact::Report> {
        self.poll_notes()?;
        let parts = Arc::clone(&self.parts);
        let maintenance = Arc::clone(&self.maintenance);
        let _busy = maintenance.lock().unwrap_or_else(|err| err.into_inner());
        crate::compact::run_allocating_locked(
            &self.cfg.root,
            &crate::compact::Options::default(),
            move |shard, minimum| {
                let mut cursor = lock_parts(&parts);
                cursor
                    .reserve(shard, minimum)
                    .map_err(|err| err.to_string())
            },
            Some(&self.catalog_lock),
        )
        .map_err(map_compact_error)
    }

    /// Background compaction counters (a copy).
    pub fn compaction_stats(&self) -> crate::compact::Stats {
        lock_any(&self.compact_stats).clone()
    }

    /// Run `work` while no compaction batch is in progress. Retention uses this,
    /// so it never deletes a part a batch is reading.
    pub fn with_maintenance<T>(&self, work: impl FnOnce() -> T) -> T {
        let _busy = lock_any(&self.maintenance);
        work()
    }

    fn start_compactor(&mut self) -> Result<()> {
        let mut stats = lock_any(&self.compact_stats);
        stats.enabled = self.cfg.compact_window_secs > 0;
        stats.window_secs = self.cfg.compact_window_secs;
        stats.target_bytes = self.cfg.compact_target_bytes;
        stats.config_warnings = self.cfg.compact_env_warnings.clone();
        stats.retention_max_bytes = self.cfg.retention_max_bytes.unwrap_or(0);
        drop(stats);
        let compaction = self.cfg.compact_window_secs > 0;
        if (!compaction && self.cfg.retention_max_bytes.is_none()) || self.compactor.is_some() {
            return Ok(());
        }
        let retention = self.cfg.retention_max_bytes;
        let schedule = crate::compact::Schedule {
            window_secs: self.cfg.compact_window_secs,
            grace_secs: self.cfg.compact_grace_secs,
            target_bytes: self.cfg.compact_target_bytes,
            max_files: self.cfg.compact_max_files,
            max_rows: self.cfg.compact_max_rows,
            retire_delay_secs: self.cfg.compact_retire_delay_secs,
        };
        let root = self.cfg.root.clone();
        let interval = Duration::from_millis(self.cfg.compact_interval_ms.max(100));
        let parts = Arc::clone(&self.parts);
        let catalog_lock = Arc::clone(&self.catalog_lock);
        let maintenance = Arc::clone(&self.maintenance);
        let stop = Arc::clone(&self.stop_compactor);
        let stats = Arc::clone(&self.compact_stats);
        let handle = thread::Builder::new()
            .name("capture-v2-maintenance".into())
            // Parquet encode and decode use deep frames; the default 2 MiB spawn
            // stack overflowed in a nested test of the same path.
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                lower_thread_priority();
                serve_compaction(
                    root,
                    compaction,
                    schedule,
                    retention,
                    interval,
                    parts,
                    catalog_lock,
                    maintenance,
                    stop,
                    stats,
                );
            })
            .map_err(|err| Error::Io(format!("compaction thread: {err}")))?;
        self.compactor = Some(handle);
        Ok(())
    }

    fn stop_compactor(&mut self) {
        self.stop_compactor.store(true, Ordering::Relaxed);
        if let Some(handle) = self.compactor.take() {
            let _ = handle.join();
        }
    }

    /// Fail the next `count` catalog appends. The parquet and seal are still
    /// written. The call returns an error and does not advance the in-memory
    /// watermark. The next open reconciles the seal into the catalog.
    pub fn fail_next_catalog_appends(&mut self, count: u32) {
        self.catalog_failures = count;
    }

    pub fn push(&mut self, mut event: CaptureEvent) -> Result<PushOutcome> {
        if self
            .ids
            .contains(&event.event_id)
            .map_err(|err| Error::Io(err.to_string()))?
        {
            self.stats.duplicates += 1;
            return Err(Error::Duplicate(event.event_id));
        }
        let key = shard_key(event.token_id.as_deref(), &event.event_id);
        let shard = shard_of(&key, self.cfg.shards);
        if self.fail_shards.contains(&shard) {
            return Err(Error::DiskFull(shard));
        }
        if self.cfg.async_seal {
            let n = self.shards.len();
            for shard in 0..n {
                self.async_flush(shard as u32, false)?;
            }
        }
        self.enforce_limits(shard)?;
        if self.shards[shard as usize].buffer.len() >= self.cfg.max_buffered_rows {
            return Err(Error::Backpressure(
                shard,
                self.shards[shard as usize].buffer.len(),
            ));
        }
        let now = self.clock();
        event.timestamp_ingested_us = now;
        self.books.observe(&mut event);
        let seq = self.wal.next_seq;
        event.ingest_seq = seq;
        let durable = self.wal.append(&event, now, &self.cfg)?;
        self.stats.wal_bytes_written = self.wal.bytes_written;
        self.stats.wal_fsyncs = self.wal.fsyncs;
        self.stats
            .durability_latency
            .clone_from(&self.wal.timing.latency);
        self.ids
            .insert_unsealed(&event.event_id, seq, now)
            .map_err(|err| Error::Io(err.to_string()))?;
        self.note_pushed(shard, seq);
        self.ids
            .flush_if_due()
            .map_err(|err| Error::Io(err.to_string()))?;
        self.stats.dedup_fsyncs = self.ids.fsyncs();
        self.stats.dedup_pending = self.ids.pending_len() as u64;
        self.shards[shard as usize].buffer.push(event);
        self.wal.next_seq += 1;
        self.stats.accepted += 1;
        let sealed = if self.cfg.async_seal {
            self.async_flush(shard, false)?;
            false
        } else {
            self.maybe_flush(shard, false)?
        };
        Ok(PushOutcome {
            ingest_seq: seq,
            shard,
            sealed,
            durable,
        })
    }

    /// WAL fsync plus a dedup batch fsync. Trade cursors move only after this.
    pub fn sync_durable(&mut self) -> Result<()> {
        self.wal.sync()?;
        self.stats.wal_fsyncs = self.wal.fsyncs;
        self.stats
            .durability_latency
            .clone_from(&self.wal.timing.latency);
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        self.stats.dedup_fsyncs = self.ids.fsyncs();
        self.stats.dedup_pending = self.ids.pending_len() as u64;
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        self.sync_durable()?;
        self.poll_notes()?;
        self.persist_checkpoint()?;
        Ok(())
    }

    pub fn shutdown(mut self) -> Result<StoreStats> {
        self.stop_compactor();
        if self.cfg.async_seal {
            let n = self.shards.len();
            for shard in 0..n {
                self.async_flush(shard as u32, true)?;
            }
            if let Some(tx) = &self.seal_tx {
                let _ = tx.send(SealMsg::Finish);
            }
            if let Some(rx) = self.seal_rx.take() {
                while let Ok(note) = rx.recv() {
                    match note {
                        SealNote::Sealed(seal) => self.record_async_seal(seal)?,
                        SealNote::Finished { thread } => {
                            self.stats.seal_thread = thread;
                            break;
                        }
                        SealNote::Failed(message) => return Err(Error::Io(message)),
                    }
                }
            }
            if let Some(handle) = self.seal_thread.take() {
                let _ = handle.join();
            }
            self.seal_tx.take();
            self.sync_durable()?;
            self.persist_checkpoint()?;
            return Ok(self.stats.clone());
        }
        self.seal_all()?;
        self.sync_durable()?;
        Ok(self.stats.clone())
    }

    fn start_sealer(&mut self) -> Result<()> {
        if !self.cfg.async_seal || self.seal_thread.is_some() {
            return Ok(());
        }
        let (tx, rx) = mpsc::sync_channel(self.cfg.seal_queue_bound.max(1));
        let (note_tx, note_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let gate = self.cfg.sealer_gate.clone();
        let root = self.cfg.root.clone();
        let schema = Arc::clone(&self.schema);
        let codec = self.cfg.codec;
        let layout = self.cfg.layout;
        let target = self.cfg.target_bytes;
        let flush_rows = self.cfg.seal_flush_rows.max(1);
        let max_age = Duration::from_millis(self.cfg.seal_max_age_ms);
        let global_max = self.cfg.unsealed_max_bytes;
        let pending_bytes = Arc::clone(&self.seal_pending_bytes);
        let oldest_ms = Arc::clone(&self.oldest_unsealed_ms);
        let row_group = self.cfg.row_group_rows;
        let shard_count = self.shards.len();
        let parts = Arc::clone(&self.parts);
        let handle = thread::spawn(move || {
            serve_seal(
                rx,
                note_tx,
                stop_for_thread,
                gate,
                root,
                schema,
                codec,
                layout,
                target,
                flush_rows,
                max_age,
                global_max,
                pending_bytes,
                oldest_ms,
                row_group,
                shard_count,
                parts,
            );
        });
        self.seal_tx = Some(tx);
        self.seal_rx = Some(note_rx);
        self.seal_thread = Some(handle);
        self.stop_seal = Some(stop);
        Ok(())
    }

    fn async_flush(&mut self, shard: u32, force: bool) -> Result<()> {
        self.poll_notes()?;
        let Some(tx) = self.seal_tx.clone() else {
            return Ok(());
        };
        let shard_i = shard as usize;
        let ready = force || !self.shards[shard_i].buffer.is_empty();
        if !ready || self.shards[shard_i].buffer.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.shards[shard_i].buffer);
        let bytes = rows
            .iter()
            .map(|event| event.raw_payload.len() as u64)
            .sum::<u64>();
        let message = SealMsg::Rows { shard, rows };
        if force {
            tx.send(message)
                .map_err(|_| Error::Io("seal thread stopped".into()))?;
            self.seal_pending_bytes.fetch_add(bytes, Ordering::Relaxed);
            return Ok(());
        }
        match tx.try_send(message) {
            Ok(()) => {
                self.seal_pending_bytes.fetch_add(bytes, Ordering::Relaxed);
                Ok(())
            }
            Err(TrySendError::Full(SealMsg::Rows { rows, .. })) => {
                self.shards[shard_i].buffer = rows;
                Ok(())
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                Err(Error::Io("seal thread stopped".into()))
            }
        }
    }

    fn poll_notes(&mut self) -> Result<()> {
        let mut notes = Vec::new();
        if let Some(rx) = self.seal_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(note) => notes.push(note),
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        for note in notes {
            match note {
                SealNote::Sealed(seal) => self.record_async_seal(seal)?,
                SealNote::Finished { thread } => self.stats.seal_thread = thread,
                SealNote::Failed(message) => return Err(Error::Io(message)),
            }
        }
        Ok(())
    }

    fn record_async_seal(&mut self, seal: Seal) -> Result<()> {
        let path = self.cfg.root.join(&seal.path);
        let rows = crate::replay::ids_and_seqs(&path).map_err(Error::Io)?;
        for (id, _) in &rows {
            self.ids
                .mark_sealed(id)
                .map_err(|err| Error::Io(err.to_string()))?;
        }
        self.lower_kept_from(rows.iter().map(|(_, seq)| *seq).min(), &seal.path)?;
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        self.publish_catalog(&seal)?;
        self.wal.timing.parquet_published(&rows, Instant::now());
        self.stats
            .durability_latency
            .clone_from(&self.wal.timing.latency);
        self.note_sealed(seal.shard, seal.wal_seq_end);
        if (seal.shard as usize) < self.shards.len() {
            let shard = &mut self.shards[seal.shard as usize];
            shard.next_part = shard.next_part.max(seal.part_no + 1);
        }
        self.committed_seq = self.committed_seq.max(seal.wal_seq_end);
        self.stats.sealed_files += 1;
        self.stats.sealed_rows += seal.rows;
        self.stats.sealed_bytes += seal.bytes;
        // Compaction rewrites a small WAL. Doing it on every seal fsynced a
        // growing side file often enough to push the latency tail. 256 KiB
        // keeps the WAL bounded without a sync per part.
        if self.wal_file_bytes() > 256 * 1024 {
            self.persist_checkpoint()?;
        }
        Ok(())
    }

    /// A new part can hold sequences below `retention.kept_from` (rows that were
    /// still unsealed when retention last measured the disk, or WAL rows sealed by
    /// recovery). Lowered under the catalog lock, which retention holds while it
    /// writes the value, so neither write hides the other.
    fn lower_kept_from(&self, low: Option<i64>, part: &str) -> Result<()> {
        let Some(low) = low else { return Ok(()) };
        let _catalog = lock_any(&self.catalog_lock);
        match crate::catalog::kept_from(&self.cfg.root) {
            Some(kept) if kept > low => {
                crate::catalog::write_kept_from(&self.cfg.root, low, part).map_err(Error::Io)
            }
            _ => Ok(()),
        }
    }

    fn publish_catalog(&mut self, seal: &Seal) -> Result<()> {
        if self.catalog_failures > 0 {
            self.catalog_failures -= 1;
            self.stats.catalog_errors += 1;
            return Err(Error::Io(
                "catalog append failed before the seal was published".into(),
            ));
        }
        if self.published.contains(&seal.sha256) {
            return Ok(());
        }
        let _catalog = lock_any(&self.catalog_lock);
        crate::catalog::append_new(
            &self.cfg.root,
            &crate::catalog::Entry {
                path: seal.path.clone(),
                sha256: seal.sha256.clone(),
                rows: seal.rows,
                bytes: seal.bytes,
                shard: seal.shard,
                wal_seq_end: seal.wal_seq_end,
            },
        )
        .map_err(Error::Io)?;
        self.published.insert(seal.sha256.clone());
        Ok(())
    }

    fn enforce_limits(&mut self, shard: u32) -> Result<()> {
        self.poll_notes()?;
        let local = self.local_buffered_bytes();
        let pending = self.seal_pending_bytes.load(Ordering::Relaxed);
        self.stats.unsealed_bytes = local.saturating_add(pending);
        self.stats.wal_outstanding_bytes = self.wal_file_bytes();
        self.stats.oldest_unsealed_ms = self.oldest_unsealed_ms.load(Ordering::Relaxed);
        if self.stats.unsealed_bytes > self.cfg.unsealed_max_bytes {
            self.stats.backpressure_events += 1;
            return Err(Error::Backpressure(shard, local as usize));
        }
        if self.stats.wal_outstanding_bytes > self.cfg.wal_max_bytes {
            let _ = self.persist_checkpoint();
            self.stats.wal_outstanding_bytes = self.wal_file_bytes();
            if self.stats.wal_outstanding_bytes > self.cfg.wal_max_bytes {
                self.stats.backpressure_events += 1;
                return Err(Error::Backpressure(
                    shard,
                    self.stats.wal_outstanding_bytes as usize,
                ));
            }
        }
        Ok(())
    }

    fn local_buffered_bytes(&self) -> u64 {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .buffer
                    .iter()
                    .map(|event| event.raw_payload.len() as u64)
                    .sum::<u64>()
            })
            .sum()
    }

    fn wal_file_bytes(&self) -> u64 {
        fs::metadata(self.cfg.root.join("ingest.wal"))
            .map(|meta| meta.len())
            .unwrap_or(0)
    }

    fn note_sealed(&mut self, shard: u32, seq: i64) {
        let Some(slot) = self.sealed_through.get_mut(shard as usize) else {
            return;
        };
        if seq > *slot {
            *slot = seq;
        }
        if let Some(state) = self.shards.get_mut(shard as usize) {
            if state.unsealed_low.is_some() {
                state.unsealed_low = (state.last_pushed > seq).then(|| seq.saturating_add(1));
            }
        }
    }

    fn note_pushed(&mut self, shard: u32, seq: i64) {
        if let Some(state) = self.shards.get_mut(shard as usize) {
            state.last_pushed = state.last_pushed.max(seq);
            state.unsealed_low.get_or_insert(seq);
        }
    }

    /// Rebuild dedup generations whose file was missing or damaged, from the ids
    /// of every part on disk (published, retired-but-readable or orphan) whose
    /// sequences fall in the generation's range.
    fn rebuild_dedup(&mut self) -> Result<()> {
        let ranges = self.ids.rebuild_ranges();
        if ranges.is_empty() {
            return Ok(());
        }
        let mut found: Vec<Vec<String>> = vec![Vec::new(); ranges.len()];
        for path in walk_public(&self.cfg.root)? {
            if !path.to_string_lossy().ends_with(".parquet") {
                continue;
            }
            for (id, seq) in crate::replay::ids_and_seqs(&path).map_err(Error::Io)? {
                if let Some(slot) = ranges
                    .iter()
                    .position(|(_, first, end)| seq >= *first && seq < *end)
                {
                    found[slot].push(id);
                }
            }
        }
        for ((day, _, _), ids) in ranges.iter().zip(found) {
            self.ids
                .rebuild(*day, &ids)
                .map_err(|err| Error::Io(err.to_string()))?;
        }
        self.stats.dedup_rebuilt_gens += ranges.len() as u64;
        Ok(())
    }

    /// Drop dedup generations no event can come back from: every sequence of the
    /// generation is below `retention.kept_from` (the lowest sequence of any part
    /// on disk, written by retention) and below every unsealed row. Runs at open
    /// and then at most once a minute from the checkpoint.
    fn retire_dedup(&mut self, force: bool) -> Result<()> {
        let now_ms = system_now_us() / 1000;
        if !force && now_ms - self.dedup_retire_checked_ms < 60_000 {
            return Ok(());
        }
        self.dedup_retire_checked_ms = now_ms;
        let Some(kept_from) = crate::catalog::kept_from(&self.cfg.root) else {
            return Ok(());
        };
        let unsealed = self
            .shards
            .iter()
            .filter_map(|shard| shard.unsealed_low)
            .min()
            .unwrap_or(i64::MAX);
        let retired = self
            .ids
            .retire_below(kept_from.min(unsealed))
            .map_err(|err| Error::Io(err.to_string()))?;
        self.stats.dedup_retired_gens += retired as u64;
        Ok(())
    }

    /// Dedup index counters (generations, memory, lookups).
    pub fn dedup_stats(&self) -> crate::dedup::DedupStats {
        self.ids.stats()
    }

    /// Dedup generations, oldest first: (day, first_seq, end_seq, frozen).
    pub fn dedup_generations(&self) -> Vec<(u32, i64, i64, bool)> {
        self.ids.generations()
    }

    fn clock(&mut self) -> i64 {
        if self.cfg.manual_clock {
            self.now_us
        } else {
            self.now_us = system_now_us();
            self.now_us
        }
    }

    fn maybe_flush(&mut self, shard: u32, force: bool) -> Result<bool> {
        let now = if self.cfg.manual_clock {
            self.now_us
        } else {
            system_now_us()
        };
        let shard_i = shard as usize;
        let buffered = self.shards[shard_i].buffer.len();
        let aged = self.shards[shard_i]
            .open
            .as_ref()
            .map(|open| {
                self.cfg.max_age_us > 0 && now.saturating_sub(open.opened_us) >= self.cfg.max_age_us
            })
            .unwrap_or(false);
        let date_changed = self.shards[shard_i]
            .open
            .as_ref()
            .and_then(|open| {
                self.shards[shard_i]
                    .buffer
                    .last()
                    .map(|event| date_of(event.timestamp_received_us) != open.date)
            })
            .unwrap_or(false);
        if buffered == 0 && !force {
            return Ok(false);
        }
        if !force && !aged && !date_changed && buffered < self.cfg.row_group_rows {
            return Ok(false);
        }
        self.flush_buffer(shard)?;
        let oversized = self.shards[shard_i]
            .open
            .as_ref()
            .map(|open| open.writer.bytes_written() as u64 >= self.cfg.target_bytes)
            .unwrap_or(false);
        if force || aged || date_changed || oversized {
            self.seal(shard)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn flush_buffer(&mut self, shard: u32) -> Result<()> {
        let started = std::time::Instant::now();
        let shard_i = shard as usize;
        if self.shards[shard_i].buffer.is_empty() {
            return Ok(());
        }
        if self.fail_shards.contains(&shard) {
            return Err(Error::DiskFull(shard));
        }
        let now = if self.cfg.manual_clock {
            self.now_us
        } else {
            system_now_us()
        };
        if self.shards[shard_i].open.is_none() {
            let date = date_of(
                self.shards[shard_i]
                    .buffer
                    .first()
                    .map(|event| event.timestamp_received_us)
                    .unwrap_or(now),
            );
            self.open_part(shard, &date, now)?;
        }
        let rows = std::mem::take(&mut self.shards[shard_i].buffer);
        let batch = batch_from(&self.schema, &rows, self.cfg.layout);
        let open = self.shards[shard_i]
            .open
            .as_mut()
            .ok_or_else(|| Error::Io("part missing".into()))?;
        open.writer
            .write(&batch)
            .map_err(|err| Error::Io(err.to_string()))?;
        open.writer
            .flush()
            .map_err(|err| Error::Io(err.to_string()))?;
        open.rows_in_file += rows.len() as u64;
        if let Some(first) = rows.first() {
            open.start_us.get_or_insert(first.timestamp_received_us);
        }
        if let Some(last) = rows.last() {
            open.end_us = Some(last.timestamp_received_us);
            open.last_seq = last.ingest_seq;
        }
        self.stats
            .flush_us
            .push(started.elapsed().as_micros() as u64);
        Ok(())
    }

    fn open_part(&mut self, shard: u32, date: &str, now: i64) -> Result<()> {
        let shard_i = shard as usize;
        let part_no = {
            let minimum = self.shards[shard_i].next_part;
            let mut cursor = lock_parts(&self.parts);
            cursor.reserve(shard, minimum)?
        };
        self.shards[shard_i].next_part = part_no.saturating_add(1);
        let dir = self
            .cfg
            .root
            .join("capture_v2")
            .join(format!("date={date}"))
            .join(format!("shard={shard:02}"));
        fs::create_dir_all(&dir)?;
        let final_path = dir.join(format!("part-{part_no:06}.parquet"));
        let tmp = dir.join(format!("part-{part_no:06}.parquet.tmp"));
        let file = File::create(&tmp)?;
        let writer = ArrowWriter::try_new(
            file,
            Arc::clone(&self.schema),
            Some(props(self.cfg.codec, self.cfg.row_group_rows)),
        )
        .map_err(|err| Error::Io(err.to_string()))?;
        self.shards[shard_i].open = Some(OpenPart {
            tmp,
            final_path,
            writer,
            rows_in_file: 0,
            opened_us: now,
            date: date.into(),
            part_no,
            last_seq: -1,
            start_us: None,
            end_us: None,
        });
        Ok(())
    }

    fn seal(&mut self, shard: u32) -> Result<()> {
        let started = std::time::Instant::now();
        self.flush_buffer(shard)?;
        let shard_i = shard as usize;
        let Some(open) = self.shards[shard_i].open.take() else {
            return Ok(());
        };
        if open.rows_in_file == 0 {
            let _ = fs::remove_file(&open.tmp);
            return Ok(());
        }
        crate::catalog::crash_point("before_data_write");
        let meta = open
            .writer
            .close()
            .map_err(|err| Error::Io(err.to_string()))?;
        crate::catalog::crash_point("during_data_write");
        let footer_rows = meta.num_rows as u64;
        if footer_rows != open.rows_in_file {
            let _ = fs::remove_file(&open.tmp);
            return Err(Error::Io(format!(
                "row count mismatch: counted {} footer {}",
                open.rows_in_file, footer_rows
            )));
        }
        fsync_path(&open.tmp)?;
        crate::catalog::crash_point("after_data_sync");
        let (sha, bytes) = hash_file(&open.tmp)?;
        fs::rename(&open.tmp, &open.final_path)?;
        crate::catalog::crash_point("after_data_rename");
        fsync_dir(open.final_path.parent().unwrap())?;
        let (sha_final, bytes_final) = hash_file(&open.final_path)?;
        if sha_final != sha || bytes_final != bytes {
            return Err(Error::Io("renamed file hash mismatch".into()));
        }
        let seal = Seal {
            path: path_rel(&self.cfg.root, &open.final_path),
            sha256: sha_final,
            rows: footer_rows,
            bytes,
            shard,
            date: open.date,
            part_no: open.part_no,
            wal_seq_end: open.last_seq,
            codec: codec_name(self.cfg.codec),
            layout: layout_name(self.cfg.layout).into(),
            schema_version: SCHEMA_VERSION.into(),
            data_start_us: open.start_us,
            data_end_us: open.end_us,
        };
        crate::catalog::crash_point("before_seal_meta");
        write_seal(&self.cfg.root, &seal)?;
        crate::catalog::crash_point("after_seal_meta_sync");
        let rows =
            crate::replay::ids_and_seqs(&self.cfg.root.join(&seal.path)).map_err(Error::Io)?;
        for (id, _) in &rows {
            self.ids
                .mark_sealed(id)
                .map_err(|err| Error::Io(err.to_string()))?;
        }
        self.lower_kept_from(rows.iter().map(|(_, seq)| *seq).min(), &seal.path)?;
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        self.publish_catalog(&seal)?;
        self.wal.timing.parquet_published(&rows, Instant::now());
        self.stats
            .durability_latency
            .clone_from(&self.wal.timing.latency);
        crate::catalog::crash_point("before_watermark");
        self.note_sealed(shard, seal.wal_seq_end);
        crate::catalog::crash_point("after_watermark");
        self.shards[shard_i].next_part = self.shards[shard_i]
            .next_part
            .max(open.part_no.saturating_add(1));
        self.committed_seq = self.committed_seq.max(seal.wal_seq_end);
        self.stats.sealed_files += 1;
        self.stats.sealed_rows += seal.rows;
        self.stats.sealed_bytes += seal.bytes;
        self.persist_checkpoint()?;
        self.stats
            .rotate_us
            .push(started.elapsed().as_micros() as u64);
        Ok(())
    }

    fn seal_all(&mut self) -> Result<()> {
        let n = self.shards.len();
        for shard in 0..n {
            self.seal(shard as u32)?;
        }
        Ok(())
    }

    fn persist_checkpoint(&mut self) -> Result<()> {
        let book_path = self.cfg.root.join("book-checkpoint.json");
        let body = serde_json::to_vec(&self.books).map_err(|err| Error::Io(err.to_string()))?;
        atomic_write(&book_path, &body)?;
        // Every id accepted so far is durable before `wal.ckpt` names a sequence:
        // open re-reads only the ids of seals that end above it.
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        let ckpt = format!("{}\n", self.committed_seq);
        atomic_write(&self.cfg.root.join("wal.ckpt"), ckpt.as_bytes())?;
        self.retire_dedup(false)?;
        self.wal.compact(&self.sealed_through)?;
        self.stats
            .durability_latency
            .clone_from(&self.wal.timing.latency);
        self.stats.wal_bytes_written = self.wal.bytes_written;
        Ok(())
    }

    fn recover(&mut self) -> Result<()> {
        self.discard_tmp()?;
        self.load_seals()?;
        if let Ok(text) = fs::read_to_string(self.cfg.root.join("book-checkpoint.json")) {
            if let Ok(books) = serde_json::from_str::<BookRegistry>(&text) {
                self.books = books;
            }
        }
        let pending = self.wal.durable_records()?;
        let wal_high = pending
            .iter()
            .map(|event| event.ingest_seq)
            .max()
            .unwrap_or(-1);
        self.ensure_sequence_sources(wal_high)?;
        let mut replayed = HashSet::new();
        for event in pending {
            let key = shard_key(event.token_id.as_deref(), &event.event_id);
            let shard = shard_of(&key, self.cfg.shards);
            if event.ingest_seq <= self.sealed_through[shard as usize] {
                continue;
            }
            if !replayed.insert(event.event_id.clone()) {
                continue;
            }
            if !self
                .ids
                .contains(&event.event_id)
                .map_err(|err| Error::Io(err.to_string()))?
            {
                self.ids
                    .insert_unsealed(
                        &event.event_id,
                        event.ingest_seq,
                        event.timestamp_ingested_us,
                    )
                    .map_err(|err| Error::Io(err.to_string()))?;
            }
            let key = shard_key(event.token_id.as_deref(), &event.event_id);
            let shard = shard_of(&key, self.cfg.shards);
            self.note_pushed(shard, event.ingest_seq);
            self.books.observe(&mut event.clone());
            self.shards[shard as usize].buffer.push(event);
            self.stats.recovered_events += 1;
        }
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        if self.stats.recovered_events > 0 {
            self.seal_all()?;
        }
        let seal_high = self.sealed_through.iter().copied().max().unwrap_or(-1);
        let floor = seal_high.max(wal_high);
        self.wal.next_seq = floor
            .checked_add(1)
            .ok_or_else(|| Error::Io("ingest sequence exhausted".into()))?;
        Ok(())
    }

    /// Seal watermarks, the durable WAL, and `wal.ckpt` must name one high
    /// sequence. A checkpoint ahead of both seals and the WAL is ambiguous:
    /// open fails instead of minting a sequence that recovery would skip.
    fn ensure_sequence_sources(&self, wal_high: i64) -> Result<()> {
        let seal_high = self.sealed_through.iter().copied().max().unwrap_or(-1);
        let known = seal_high.max(wal_high);
        let path = self.cfg.root.join("wal.ckpt");
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(());
        };
        let Ok(ckpt) = text.trim().parse::<i64>() else {
            return Ok(());
        };
        if ckpt > known {
            return Err(Error::Io(format!(
                "sequence sources disagree: wal.ckpt {ckpt} is ahead of seal watermark {seal_high} and wal high {wal_high}"
            )));
        }
        Ok(())
    }

    fn discard_tmp(&mut self) -> Result<()> {
        let root = self.cfg.root.join("capture_v2");
        if !root.exists() {
            return Ok(());
        }
        for entry in walk(&root)? {
            if entry.extension().and_then(|ext| ext.to_str()) == Some("tmp") {
                let _ = fs::remove_file(&entry);
                self.stats.discarded_tmp += 1;
            }
        }
        Ok(())
    }

    fn bootstrap_parts(&mut self) -> Result<()> {
        let mut floor: Vec<u64> = self.shards.iter().map(|shard| shard.next_part).collect();
        if let Ok(paths) = walk(&self.cfg.root.join("capture_v2")) {
            for path in paths {
                observe_part_file(&mut floor, &path);
            }
        }
        if let Some((shard, part)) = crate::compact::reserved_part(&self.cfg.root) {
            if let Some(slot) = floor.get_mut(shard as usize) {
                *slot = (*slot).max(part.saturating_add(1));
            }
        }
        let mut cursor = lock_parts(&self.parts);
        cursor.apply_floor(&floor)?;
        for (index, shard) in self.shards.iter_mut().enumerate() {
            shard.next_part = cursor.next[index];
        }
        Ok(())
    }

    fn load_seals(&mut self) -> Result<()> {
        let root = self.cfg.root.join("capture_v2");
        if !root.exists() {
            return Ok(());
        }
        // `verified.jsonl` records hashes after they are checked. It is not a
        // reason to skip the hash: a same-length overwrite keeps `seal.bytes`
        // and would otherwise be accepted.
        let mut verified_out =
            crate::catalog::VerifiedWriter::open(&self.cfg.root).map_err(Error::Io)?;
        // A seal can be written before the dedup batch holding its ids reached
        // disk (the async sealer runs ahead of the writer's batch). Every id with
        // a sequence at or below `wal.ckpt` was flushed first (`persist_checkpoint`);
        // the ids of a seal ending above it are read back into the index. A store
        // that has just moved `committed.ids` in already has every sealed id.
        let dedup_durable = if self.ids.stats().legacy_ids_migrated > 0 {
            i64::MAX
        } else {
            fs::read_to_string(self.cfg.root.join("wal.ckpt"))
                .ok()
                .and_then(|text| text.trim().parse::<i64>().ok())
                .unwrap_or(-1)
        };
        for entry in walk(&root)? {
            if entry.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if !entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .ends_with(".seal.json")
            {
                continue;
            }
            let text = fs::read_to_string(&entry)?;
            let seal: Seal =
                serde_json::from_str(&text).map_err(|err| Error::Io(err.to_string()))?;
            let parquet = self.cfg.root.join(&seal.path);
            if !parquet.is_file() {
                return Err(Error::Io(format!(
                    "sealed parquet is missing: {}",
                    seal.path
                )));
            }
            let (sha, bytes) = hash_file(&parquet)?;
            if sha != seal.sha256 || bytes != seal.bytes {
                return Err(Error::Io(format!("seal mismatch {}", seal.path)));
            }
            verified_out.remember(&seal.path, &sha, bytes);
            if seal.wal_seq_end > dedup_durable {
                for (id, seq) in crate::replay::ids_and_seqs(&parquet).map_err(Error::Io)? {
                    if self
                        .ids
                        .ensure_sealed(&id, seq, system_now_us())
                        .map_err(|err| Error::Io(err.to_string()))?
                    {
                        self.stats.dedup_restored_ids += 1;
                    }
                }
            }
            self.committed_seq = self.committed_seq.max(seal.wal_seq_end);
            self.note_sealed(seal.shard, seal.wal_seq_end);
            let shard = &mut self.shards[seal.shard as usize];
            shard.next_part = shard.next_part.max(seal.part_no + 1);
            self.stats.sealed_files += 1;
            self.stats.sealed_rows += seal.rows;
            self.stats.sealed_bytes += seal.bytes;
            self.stats.registered_orphans += 1;
        }
        verified_out.finish().map_err(Error::Io)?;
        self.ids.flush().map_err(|err| Error::Io(err.to_string()))?;
        if let Ok(text) = fs::read_to_string(self.cfg.root.join("wal.ckpt")) {
            if let Ok(seq) = text.trim().parse::<i64>() {
                self.committed_seq = self.committed_seq.max(seq);
            }
        }
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The compactor must be gone before the directory lock is released.
        self.stop_compactor();
        if let Some(stop) = &self.stop_seal {
            stop.store(true, Ordering::Relaxed);
        }
        self.seal_tx.take();
        if let Some(handle) = self.seal_thread.take() {
            let _ = handle.join();
        }
    }
}

fn lock_any<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Nice 10 for the calling thread only. Linux applies `setpriority` to a thread id,
/// and the default I/O scheduler class follows the nice value.
fn lower_thread_priority() {
    extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn gettid() -> i32;
    }
    unsafe {
        let tid = gettid();
        if tid > 0 {
            let _ = setpriority(0, tid as u32, 10);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn serve_compaction(
    root: PathBuf,
    compaction: bool,
    schedule: crate::compact::Schedule,
    retention: Option<u64>,
    interval: Duration,
    parts: Arc<Mutex<PartCursor>>,
    catalog_lock: Arc<Mutex<()>>,
    maintenance: Arc<Mutex<()>>,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<crate::compact::Stats>>,
) {
    let mut next = Instant::now() + interval.min(Duration::from_secs(5));
    loop {
        while Instant::now() < next {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(
                Duration::from_millis(100).min(next.saturating_duration_since(Instant::now())),
            );
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let started = Instant::now();
        let mut snapshot = lock_any(&stats).clone();
        let result = if compaction {
            let _busy = lock_any(&maintenance);
            Some(crate::compact::run_scheduled(
                &root,
                &schedule,
                system_now_us(),
                |shard, minimum| {
                    lock_parts(&parts)
                        .reserve(shard, minimum)
                        .map_err(|err| err.to_string())
                },
                &catalog_lock,
                &stop,
                &mut snapshot,
            ))
        } else {
            None
        };
        let kept = retention
            .filter(|_| !stop.load(Ordering::Relaxed))
            .map(|max_bytes| {
                let _busy = lock_any(&maintenance);
                crate::compact::retain_within(
                    &root,
                    max_bytes,
                    crate::service::replay_in_progress(&root),
                    &catalog_lock,
                    (schedule.retire_delay_secs as i64).saturating_mul(1000),
                    system_now_us() / 1000,
                )
            });
        let elapsed = started.elapsed().as_millis() as u64;
        {
            let mut shared = lock_any(&stats);
            match &kept {
                Some(Ok(pass)) => {
                    shared.retention_runs += 1;
                    shared.retention_used_bytes = pass.used_bytes;
                    shared.retention_retired_parts += pass.retired_parts as u64;
                    shared.retention_retired_bytes += pass.retired_bytes;
                    shared.retention_blocked_by_replay = pass.blocked_by_replay;
                }
                Some(Err(err)) => {
                    shared.retention_runs += 1;
                    shared.retention_errors += 1;
                    shared.retention_last_error = err.clone();
                }
                None => {}
            }
            shared.catalog_files = snapshot.catalog_files;
            shared.small_files = snapshot.small_files;
            shared.eligible_files = snapshot.eligible_files;
            shared.retired_pending = snapshot.retired_pending;
            shared.retired_deleted = snapshot.retired_deleted
                + kept
                    .as_ref()
                    .and_then(|pass| pass.as_ref().ok())
                    .map_or(0, |pass| pass.swept as u64);
            shared.cycles += 1;
            shared.last_cycle_ms = elapsed;
            shared.max_cycle_ms = shared.max_cycle_ms.max(elapsed);
            shared.busy_ms_total = shared.busy_ms_total.saturating_add(elapsed);
            shared.last_cycle_at_ms = Some(system_now_us() / 1000);
            match result {
                None => {}
                Some(Ok(report)) => {
                    shared.batches += report.batches as u64;
                    shared.sources += report.sources as u64;
                    shared.outputs += report.output_files as u64;
                    shared.rows += report.rows;
                    shared.abandoned += report.abandoned as u64;
                }
                Some(Err(err)) => {
                    shared.errors += 1;
                    shared.last_error = err.to_string();
                }
            }
        }
        next = Instant::now() + interval;
    }
}

enum SealMsg {
    Rows { shard: u32, rows: Vec<CaptureEvent> },
    Finish,
}

enum SealNote {
    Sealed(Seal),
    Finished { thread: String },
    Failed(String),
}

fn serve_seal(
    rx: Receiver<SealMsg>,
    notes: std::sync::mpsc::Sender<SealNote>,
    stop: Arc<AtomicBool>,
    gate: Option<Arc<Mutex<()>>>,
    root: PathBuf,
    schema: Arc<Schema>,
    codec: Codec,
    layout: Layout,
    target: u64,
    flush_rows: usize,
    max_age: Duration,
    global_max: u64,
    accounted: Arc<AtomicU64>,
    oldest_ms: Arc<AtomicU64>,
    row_group: usize,
    shard_count: usize,
    parts: Arc<Mutex<PartCursor>>,
) {
    let mut pending = vec![Vec::new(); shard_count];
    let mut pending_bytes = vec![0u64; shard_count];
    let mut oldest: Vec<Option<Instant>> = vec![None; shard_count];
    let thread_id = format!("{:?}", thread::current().id());
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = notes.send(SealNote::Finished { thread: thread_id });
            return;
        }
        let message = if let Some(gate) = &gate {
            let _hold = gate.lock().unwrap_or_else(|err| err.into_inner());
            match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        if let Some(message) = message {
            match message {
                SealMsg::Rows { shard, rows } => {
                    let index = shard as usize;
                    if index >= pending.len() {
                        continue;
                    }
                    if oldest[index].is_none() {
                        oldest[index] = Some(Instant::now());
                    }
                    pending_bytes[index] += rows
                        .iter()
                        .map(|event| event.raw_payload.len() as u64)
                        .sum::<u64>();
                    pending[index].extend(rows);
                }
                SealMsg::Finish => {
                    for shard in 0..pending.len() {
                        if pending[shard].is_empty() {
                            continue;
                        }
                        let batch = std::mem::take(&mut pending[shard]);
                        let bytes = pending_bytes[shard];
                        pending_bytes[shard] = 0;
                        oldest[shard] = None;
                        let part_no = match lock_parts(&parts).reserve(shard as u32, 1) {
                            Ok(part_no) => part_no,
                            Err(err) => {
                                let _ = notes.send(SealNote::Failed(err.to_string()));
                                continue;
                            }
                        };
                        match seal_rows(
                            &root,
                            &schema,
                            codec,
                            layout,
                            shard as u32,
                            part_no,
                            &batch,
                            row_group,
                        ) {
                            Ok(seal) => {
                                accounted.fetch_sub(bytes, Ordering::Relaxed);
                                let _ = notes.send(SealNote::Sealed(seal));
                            }
                            Err(err) => {
                                accounted.fetch_sub(bytes, Ordering::Relaxed);
                                let _ = notes.send(SealNote::Failed(err.to_string()));
                            }
                        }
                    }
                    publish_age(&oldest, &oldest_ms);
                    let _ = notes.send(SealNote::Finished { thread: thread_id });
                    return;
                }
            }
        }
        drain_due(
            &root,
            &schema,
            codec,
            layout,
            target,
            flush_rows,
            max_age,
            global_max,
            &accounted,
            row_group,
            &parts,
            &mut pending,
            &mut pending_bytes,
            &mut oldest,
            &notes,
            false,
        );
        publish_age(&oldest, &oldest_ms);
    }
}

fn publish_age(oldest: &[Option<Instant>], published: &AtomicU64) {
    let mut age = 0u64;
    for slot in oldest {
        if let Some(started) = slot {
            age = age.max(started.elapsed().as_millis() as u64);
        }
    }
    published.store(age, Ordering::Relaxed);
}

fn drain_due(
    root: &Path,
    schema: &Schema,
    codec: Codec,
    layout: Layout,
    target: u64,
    flush_rows: usize,
    max_age: Duration,
    global_max: u64,
    accounted: &AtomicU64,
    row_group: usize,
    parts: &Mutex<PartCursor>,
    pending: &mut [Vec<CaptureEvent>],
    pending_bytes: &mut [u64],
    oldest: &mut [Option<Instant>],
    notes: &std::sync::mpsc::Sender<SealNote>,
    _force: bool,
) {
    let total: u64 = pending_bytes.iter().sum();
    for shard in 0..pending.len() {
        if pending[shard].is_empty() {
            continue;
        }
        let aged = oldest[shard]
            .map(|started| started.elapsed() >= max_age)
            .unwrap_or(false);
        let over_global = total >= global_max || accounted.load(Ordering::Relaxed) >= global_max;
        let due = pending_bytes[shard] >= target
            || pending[shard].len() >= flush_rows
            || aged
            || over_global;
        if !due {
            continue;
        }
        let batch = std::mem::take(&mut pending[shard]);
        let bytes = pending_bytes[shard];
        pending_bytes[shard] = 0;
        oldest[shard] = None;
        let part_no = match lock_parts(parts).reserve(shard as u32, 1) {
            Ok(part_no) => part_no,
            Err(err) => {
                pending[shard] = batch;
                pending_bytes[shard] = bytes;
                oldest[shard] = Some(Instant::now());
                let _ = notes.send(SealNote::Failed(err.to_string()));
                continue;
            }
        };
        match seal_rows(
            root,
            schema,
            codec,
            layout,
            shard as u32,
            part_no,
            &batch,
            row_group,
        ) {
            Ok(seal) => {
                accounted.fetch_sub(bytes, Ordering::Relaxed);
                let _ = notes.send(SealNote::Sealed(seal));
            }
            Err(_) => {
                pending[shard] = batch;
                pending_bytes[shard] = bytes;
                oldest[shard] = Some(Instant::now());
            }
        }
    }
}

pub(crate) fn seal_rows(
    root: &Path,
    schema: &Schema,
    codec: Codec,
    layout: Layout,
    shard: u32,
    part_no: u64,
    rows: &[CaptureEvent],
    row_group: usize,
) -> Result<Seal> {
    if rows.is_empty() {
        return Err(Error::Io("empty seal".into()));
    }
    let date = date_of(rows[0].timestamp_received_us);
    let dir = root
        .join("capture_v2")
        .join(format!("date={date}"))
        .join(format!("shard={shard:02}"));
    fs::create_dir_all(&dir)?;
    let final_path = dir.join(format!("part-{part_no:06}.parquet"));
    let tmp = dir.join(format!("part-{part_no:06}.parquet.tmp"));
    if final_path.exists() {
        return Err(Error::Io(format!(
            "refusing to overwrite existing part {}",
            final_path.display()
        )));
    }
    crate::catalog::crash_point("before_data_write");
    let file = File::create(&tmp)?;
    let mut writer = ArrowWriter::try_new(
        file,
        Arc::new(schema.clone()),
        Some(props(codec, row_group)),
    )
    .map_err(|err| Error::Io(err.to_string()))?;
    let batch = batch_from(schema, rows, layout);
    writer
        .write(&batch)
        .map_err(|err| Error::Io(err.to_string()))?;
    writer.flush().map_err(|err| Error::Io(err.to_string()))?;
    let meta = writer.close().map_err(|err| Error::Io(err.to_string()))?;
    crate::catalog::crash_point("during_data_write");
    if meta.num_rows as u64 != rows.len() as u64 {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Io(format!(
            "row count mismatch: counted {} footer {}",
            rows.len(),
            meta.num_rows
        )));
    }
    fsync_path(&tmp)?;
    crate::catalog::crash_point("after_data_sync");
    let (sha, bytes) = hash_file(&tmp)?;
    fs::rename(&tmp, &final_path)?;
    crate::catalog::crash_point("after_data_rename");
    fsync_dir(final_path.parent().unwrap())?;
    let (sha_final, bytes_final) = hash_file(&final_path)?;
    if sha_final != sha || bytes_final != bytes {
        return Err(Error::Io("renamed file hash mismatch".into()));
    }
    let seal = Seal {
        path: path_rel(root, &final_path),
        sha256: sha_final,
        rows: rows.len() as u64,
        bytes,
        shard,
        date,
        part_no,
        wal_seq_end: rows.last().map(|event| event.ingest_seq).unwrap_or(-1),
        codec: codec_name(codec),
        layout: layout_name(layout).into(),
        schema_version: SCHEMA_VERSION.into(),
        data_start_us: rows.first().map(|event| event.timestamp_received_us),
        data_end_us: rows.last().map(|event| event.timestamp_received_us),
    };
    crate::catalog::crash_point("before_seal_meta");
    write_seal(root, &seal)?;
    crate::catalog::crash_point("after_seal_meta_sync");
    Ok(seal)
}

struct Wal {
    path: PathBuf,
    durable_path: PathBuf,
    file: BufWriter<File>,
    next_seq: i64,
    since_sync: u32,
    last_sync_us: i64,
    durable_end: u64,
    bytes_written: u64,
    fsyncs: u64,
    timing: crate::durability::Meter,
}

impl Wal {
    fn open(root: &Path) -> Result<Self> {
        let path = root.join("ingest.wal");
        let durable_path = root.join("wal.durable");
        let next_path = root.join("wal.durable.next");
        let mut durable_end = fs::read_to_string(&durable_path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        let file_len = file.metadata()?.len();
        if let Some(next_end) = fs::read_to_string(&next_path)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
        {
            if file_len == next_end {
                durable_end = next_end;
                atomic_write(&durable_path, format!("{next_end}\n").as_bytes())?;
            }
            let _ = fs::remove_file(&next_path);
        }
        if durable_end < file_len {
            // A killed process can leave bytes past the synced prefix.
            // A later sync must not promote that tail into the durable prefix.
            file.set_len(durable_end)?;
        }
        let file = BufWriter::with_capacity(1024 * 1024, file);
        let mut wal = Self {
            path,
            durable_path,
            file,
            next_seq: 0,
            since_sync: 0,
            last_sync_us: 0,
            durable_end,
            bytes_written: 0,
            fsyncs: 0,
            timing: crate::durability::Meter::default(),
        };
        if let Ok(records) = wal.durable_records() {
            if let Some(last) = records.last() {
                wal.next_seq = last.ingest_seq + 1;
            }
        }
        Ok(wal)
    }

    fn append(&mut self, event: &CaptureEvent, now_us: i64, cfg: &Config) -> Result<bool> {
        let payload = serde_json::to_vec(event).map_err(|err| Error::Io(err.to_string()))?;
        let len = payload.len() as u32;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&payload)?;
        self.bytes_written += 4 + payload.len() as u64;
        self.since_sync += 1;
        let receive_us = now_us.saturating_sub(event.timestamp_received_us).max(0) as u64;
        self.timing
            .accepted(event.ingest_seq, receive_us, Instant::now());
        let aged = cfg.wal_sync_max_age_us > 0
            && now_us.saturating_sub(self.last_sync_us) >= cfg.wal_sync_max_age_us
            && self.last_sync_us != 0;
        if self.since_sync >= cfg.wal_sync_every || aged || cfg.wal_sync_every == 0 {
            self.sync()?;
            self.last_sync_us = now_us;
            return Ok(true);
        }
        Ok(false)
    }

    fn sync(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        let end = self.file.get_ref().metadata()?.len();
        atomic_write(&self.durable_path, format!("{end}\n").as_bytes())?;
        let _ = fs::remove_file(self.path.with_file_name("wal.durable.next"));
        self.durable_end = end;
        self.since_sync = 0;
        self.fsyncs += 1;
        self.timing.wal_synced(Instant::now());
        Ok(())
    }

    fn durable_records(&self) -> Result<Vec<CaptureEvent>> {
        if !self.path.exists() || self.durable_end == 0 {
            return Ok(Vec::new());
        }
        let mut file = File::open(&self.path)?;
        let mut all = Vec::new();
        file.read_to_end(&mut all)?;
        if (all.len() as u64) < self.durable_end {
            return Err(Error::Io("wal shorter than durable mark".into()));
        }
        decode_wal(&all[..self.durable_end as usize])
    }

    fn compact(&mut self, sealed_through: &[i64]) -> Result<()> {
        crate::catalog::crash_point("before_wal_compact");
        // Drop a WAL record only when its own shard's validated seal watermark
        // covers that ingest_seq. Another shard's seal cannot discard it.
        self.sync()?;
        let tmp = self.path.with_extension("wal.tmp");
        {
            let mut input = File::open(&self.path)?;
            let mut output = File::create(&tmp)?;
            let mut left = self.durable_end;
            while left >= 4 {
                let mut len_buf = [0u8; 4];
                input.read_exact(&mut len_buf)?;
                left -= 4;
                let len = u32::from_le_bytes(len_buf) as u64;
                if len > left {
                    break;
                }
                let mut payload = vec![0u8; len as usize];
                input.read_exact(&mut payload)?;
                left -= len;
                let (seq, key) = json_seq_shard_key(&payload)?;
                let shard = shard_of(&key, sealed_through.len() as u32);
                if seq <= sealed_through[shard as usize] {
                    continue;
                }
                output.write_all(&len_buf)?;
                output.write_all(&payload)?;
            }
            output.sync_all()?;
        }
        crate::catalog::crash_point("during_wal_compact");
        let new_len = fs::metadata(&tmp)?.len();
        let next_mark = self.path.with_file_name("wal.durable.next");
        atomic_write(&next_mark, format!("{new_len}\n").as_bytes())?;
        fs::rename(&tmp, &self.path)?;
        fsync_dir(self.path.parent().unwrap())?;
        crate::catalog::crash_point("after_wal_compact");
        self.file = BufWriter::with_capacity(
            1024 * 1024,
            OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&self.path)?,
        );
        self.sync()?;
        Ok(())
    }
}

fn json_seq_shard_key(payload: &[u8]) -> Result<(i64, String)> {
    let value: serde_json::Value =
        serde_json::from_slice(payload).map_err(|err| Error::Io(err.to_string()))?;
    let seq = value
        .get("ingest_seq")
        .and_then(|seq| seq.as_i64())
        .unwrap_or(-1);
    let token = value.get("token_id").and_then(|token| token.as_str());
    let event_id = value
        .get("event_id")
        .and_then(|event_id| event_id.as_str())
        .unwrap_or("");
    Ok((seq, shard_key(token, event_id)))
}

fn decode_wal(buf: &[u8]) -> Result<Vec<CaptureEvent>> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + 4 <= buf.len() {
        let len = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if offset + len > buf.len() {
            break;
        }
        let event: CaptureEvent = serde_json::from_slice(&buf[offset..offset + len])
            .map_err(|err| Error::Io(err.to_string()))?;
        offset += len;
        out.push(event);
    }
    Ok(out)
}

pub(crate) fn event_schema(layout: Layout) -> Arc<Schema> {
    let field = |name: &str, ty: DataType, nullable: bool| Field::new(name, ty, nullable);
    let cols = match layout {
        Layout::Raw => vec![
            field("event_id", DataType::Utf8, false),
            field("source", DataType::Utf8, false),
            field("event_type", DataType::Utf8, false),
            field("provenance", DataType::Utf8, false),
            field("token_id", DataType::Utf8, true),
            field("timestamp_received_us", DataType::Int64, false),
            field("ingest_seq", DataType::Int64, false),
            field("raw_payload", DataType::Utf8, false),
        ],
        Layout::Normalized => vec![
            field("event_id", DataType::Utf8, false),
            field("schema_version", DataType::Utf8, false),
            field("source", DataType::Utf8, false),
            field("event_type", DataType::Utf8, false),
            field("provenance", DataType::Utf8, false),
            field("market_id", DataType::Utf8, true),
            field("condition_id", DataType::Utf8, true),
            field("token_id", DataType::Utf8, true),
            field("outcome", DataType::Utf8, true),
            field("timestamp_exchange_ms", DataType::Int64, true),
            field("timestamp_received_us", DataType::Int64, false),
            field("timestamp_ingested_us", DataType::Int64, false),
            field("sequence_number", DataType::Int64, true),
            field("ingest_seq", DataType::Int64, false),
            field("side", DataType::Utf8, true),
            field("price", DataType::Utf8, true),
            field("size", DataType::Utf8, true),
            field("previous_size", DataType::Utf8, true),
            field("delta", DataType::Utf8, true),
            field("liquidity_effect", DataType::Utf8, true),
            field("trade_id", DataType::Utf8, true),
            field("transaction_hash", DataType::Utf8, true),
            field("wallet_address", DataType::Utf8, true),
            field("wallet_role", DataType::Utf8, true),
            field("book_hash", DataType::Utf8, true),
            field("tick_size", DataType::Utf8, true),
            field("min_order_size", DataType::Utf8, true),
            field("bids_json", DataType::Utf8, true),
            field("asks_json", DataType::Utf8, true),
            field("raw_payload", DataType::Utf8, false),
        ],
    };
    Arc::new(Schema::new(cols))
}

pub(crate) fn batch_from(schema: &Schema, rows: &[CaptureEvent], layout: Layout) -> RecordBatch {
    let string = |values: Vec<Option<String>>| -> ArrayRef { Arc::new(StringArray::from(values)) };
    let opt_i64 = |values: Vec<Option<i64>>| -> ArrayRef { Arc::new(Int64Array::from(values)) };
    let req = |values: Vec<String>| -> ArrayRef { Arc::new(StringArray::from(values)) };
    let req_i64 = |values: Vec<i64>| -> ArrayRef { Arc::new(Int64Array::from(values)) };
    let columns: Vec<ArrayRef> = match layout {
        Layout::Raw => vec![
            req(rows.iter().map(|r| r.event_id.clone()).collect()),
            req(rows.iter().map(|r| r.source.clone()).collect()),
            req(rows.iter().map(|r| r.event_type.clone()).collect()),
            req(rows.iter().map(|r| r.provenance.clone()).collect()),
            string(rows.iter().map(|r| r.token_id.clone()).collect()),
            req_i64(rows.iter().map(|r| r.timestamp_received_us).collect()),
            req_i64(rows.iter().map(|r| r.ingest_seq).collect()),
            req(rows.iter().map(|r| r.raw_payload.clone()).collect()),
        ],
        Layout::Normalized => vec![
            req(rows.iter().map(|r| r.event_id.clone()).collect()),
            req(rows.iter().map(|r| r.schema_version.clone()).collect()),
            req(rows.iter().map(|r| r.source.clone()).collect()),
            req(rows.iter().map(|r| r.event_type.clone()).collect()),
            req(rows.iter().map(|r| r.provenance.clone()).collect()),
            string(rows.iter().map(|r| r.market_id.clone()).collect()),
            string(rows.iter().map(|r| r.condition_id.clone()).collect()),
            string(rows.iter().map(|r| r.token_id.clone()).collect()),
            string(rows.iter().map(|r| r.outcome.clone()).collect()),
            opt_i64(rows.iter().map(|r| r.timestamp_exchange_ms).collect()),
            req_i64(rows.iter().map(|r| r.timestamp_received_us).collect()),
            req_i64(rows.iter().map(|r| r.timestamp_ingested_us).collect()),
            opt_i64(rows.iter().map(|r| r.sequence_number).collect()),
            req_i64(rows.iter().map(|r| r.ingest_seq).collect()),
            string(rows.iter().map(|r| r.side.clone()).collect()),
            string(rows.iter().map(|r| r.price.clone()).collect()),
            string(rows.iter().map(|r| r.size.clone()).collect()),
            string(rows.iter().map(|r| r.previous_size.clone()).collect()),
            string(rows.iter().map(|r| r.delta.clone()).collect()),
            string(rows.iter().map(|r| r.liquidity_effect.clone()).collect()),
            string(rows.iter().map(|r| r.trade_id.clone()).collect()),
            string(rows.iter().map(|r| r.transaction_hash.clone()).collect()),
            string(rows.iter().map(|r| r.wallet_address.clone()).collect()),
            string(rows.iter().map(|r| r.wallet_role.clone()).collect()),
            string(rows.iter().map(|r| r.book_hash.clone()).collect()),
            string(rows.iter().map(|r| r.tick_size.clone()).collect()),
            string(rows.iter().map(|r| r.min_order_size.clone()).collect()),
            string(rows.iter().map(|r| r.bids_json.clone()).collect()),
            string(rows.iter().map(|r| r.asks_json.clone()).collect()),
            req(rows.iter().map(|r| r.raw_payload.clone()).collect()),
        ],
    };
    RecordBatch::try_new(Arc::new(schema.clone()), columns).expect("schema matches columns")
}

fn props(codec: Codec, _row_group: usize) -> WriterProperties {
    let compression = match codec {
        Codec::Snappy => Compression::SNAPPY,
        Codec::Zstd(level) => {
            Compression::ZSTD(ZstdLevel::try_new(level).unwrap_or(ZstdLevel::default()))
        }
    };
    WriterProperties::builder()
        .set_compression(compression)
        .set_dictionary_enabled(true)
        .set_max_row_group_size(_row_group)
        .build()
}

fn codec_name(codec: Codec) -> String {
    match codec {
        Codec::Snappy => "snappy".into(),
        Codec::Zstd(level) => format!("zstd-{level}"),
    }
}

fn layout_name(layout: Layout) -> &'static str {
    match layout {
        Layout::Normalized => "normalized",
        Layout::Raw => "raw",
    }
}

pub(crate) fn write_seal(root: &Path, seal: &Seal) -> Result<()> {
    let final_path = root.join(&seal.path);
    let seal_path = seal_path_for(&final_path);
    let body = serde_json::to_vec_pretty(seal).map_err(|err| Error::Io(err.to_string()))?;
    if std::env::var("CAPTURE_V2_FAULT").ok().as_deref() == Some("during_seal_meta") {
        if let Some(parent) = seal_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = seal_path.with_extension("writing");
        let mut file = File::create(&tmp)?;
        let partial = body.len() / 2;
        file.write_all(&body[..partial])?;
        std::process::exit(99);
    }
    atomic_write(&seal_path, &body)
}

fn seal_path_for(parquet: &Path) -> PathBuf {
    let mut name = parquet.file_name().unwrap().to_os_string();
    name.push(".seal.json");
    parquet.with_file_name(name)
}

pub(crate) fn write_status(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("writing");
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

fn fsync_path(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn fsync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub(crate) fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn path_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn date_of(received_us: i64) -> String {
    let (y, m, d) = ymd(received_us.div_euclid(1_000_000));
    format!("{y:04}-{m:02}-{d:02}")
}

fn ymd(unix_secs: i64) -> (i32, u32, u32) {
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn system_now_us() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

fn observe_part_file(floor: &mut [u64], path: &Path) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Some(rest) = name.strip_prefix("part-") else {
        return;
    };
    let digits = rest.split('.').next().unwrap_or("");
    let Ok(number) = digits.parse::<u64>() else {
        return;
    };
    let Some(parent) = path
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
    else {
        return;
    };
    let Some(shard_text) = parent.strip_prefix("shard=") else {
        return;
    };
    let Ok(shard) = shard_text.parse::<usize>() else {
        return;
    };
    if let Some(slot) = floor.get_mut(shard) {
        *slot = (*slot).max(number.saturating_add(1));
    }
}

pub(crate) fn walk_public(root: &Path) -> Result<Vec<PathBuf>> {
    walk(root)
}

fn walk(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
fn read_event_ids(path: &Path) -> Result<Vec<String>> {
    crate::replay::event_ids(path).map_err(|err| Error::Io(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::Quality;
    use crate::event::CaptureEvent;

    fn cfg(dir: &Path) -> Config {
        let mut cfg = Config::new(dir);
        cfg.manual_clock = true;
        cfg.shards = 4;
        cfg.target_bytes = 50_000;
        cfg.max_age_us = 60_000_000;
        cfg.row_group_rows = 8;
        cfg.max_buffered_rows = 100;
        cfg.wal_sync_every = 1;
        cfg.wal_sync_max_age_us = 0;
        cfg
    }

    fn sample(id: &str, token: &str, kind: &str, us: i64) -> CaptureEvent {
        let raw = format!(r#"{{"id":"{id}","k":"{kind}"}}"#);
        let mut event = CaptureEvent::skeleton("test", kind, &raw, us);
        event.event_id = id.into();
        event.token_id = Some(token.into());
        event.condition_id = Some("cond".into());
        event
    }

    #[test]
    fn durability_samples_follow_the_wal_sync_and_catalog_publication() {
        let dir = std::env::temp_dir().join(format!("capv2-durability-{}", uuid_ish()));
        let mut config = cfg(&dir);
        config.wal_sync_every = 32;
        let mut store = Store::open(config).unwrap();
        let outcome = store.push(sample("untimed", "yes", "trade", 1)).unwrap();
        assert!(!outcome.durable);
        assert_eq!(
            store
                .stats()
                .durability_latency
                .receive_to_durable
                .samples(),
            0
        );
        store.sync_durable().unwrap();
        assert_eq!(
            store
                .stats()
                .durability_latency
                .receive_to_durable
                .samples(),
            1
        );
        assert_eq!(
            store
                .stats()
                .durability_latency
                .durable_to_parquet
                .samples(),
            0
        );
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.durability_latency.durable_to_parquet.samples(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_directory_lock_is_closed_on_exec() {
        let dir = std::env::temp_dir().join(format!("capv2-cloexec-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(cfg(&dir)).unwrap();
        assert!(
            store.lock_is_cloexec(),
            "a capture child that execs must not keep the directory lock"
        );
        store.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_before_seal_replays_the_wal_and_discards_the_temp_file() {
        let dir = std::env::temp_dir().join(format!("capv2-crash-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            let mut snap = sample("s", "yes", "book", 1_700_000_000_000_000);
            snap.bids_json = Some(r#"[{"price":"0.40","size":"5"}]"#.into());
            snap.asks_json = Some(r#"[{"price":"0.60","size":"7"}]"#.into());
            store.push(snap).unwrap();
            let mut delta = sample("d", "yes", "price_change", 1_700_000_000_100_000);
            delta.side = Some("BUY".into());
            delta.price = Some("0.40".into());
            delta.size = Some("0".into());
            store.push(delta).unwrap();
            // Drop without shutdown: temp file may exist, checkpoint does not.
        }
        let mut store = Store::open(cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_200_000);
        let stats = store.shutdown().unwrap();
        assert_eq!(
            stats.recovered_events, 2,
            "both events must survive the crash"
        );
        assert!(stats.sealed_rows >= 2);
        let book = store_books_after(&dir);
        assert_eq!(book.quality, Quality::LiveContiguous);
        assert!(book.level("BUY", "0.40").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    fn store_books_after(dir: &Path) -> crate::book::TokenBook {
        let text = fs::read_to_string(dir.join("book-checkpoint.json")).unwrap();
        let books: BookRegistry = serde_json::from_str(&text).unwrap();
        books.tokens.get("yes").unwrap().clone()
    }

    #[test]
    fn unsynced_wal_tail_is_outside_the_recovery_point() {
        let dir = std::env::temp_dir().join(format!("capv2-rpo-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.wal_sync_every = 100;
        {
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("only", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
        }
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 0);
        assert_eq!(stats.sealed_rows, 0);
        fs::write(dir.join("ingest.wal"), b"\x04\x00\x00\x00junk").unwrap();
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_and_disk_full_do_not_drop_accepted_events() {
        let dir = std::env::temp_dir().join(format!("capv2-dup-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(sample("a", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        let dup = store.push(sample("a", "yes", "gap", 1_700_000_000_000_000));
        assert!(matches!(dup, Err(Error::Duplicate(_))));
        let shard = shard_of("other", 4);
        store.fail_shard(shard);
        let refused = store.push(sample("b", "other", "gap", 1_700_000_000_000_000));
        assert!(matches!(refused, Err(Error::DiskFull(_))));
        store.clear_failures();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.duplicates, 1);
        assert_eq!(stats.sealed_rows, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn age_limit_seals_before_the_byte_target() {
        let dir = std::env::temp_dir().join(format!("capv2-age-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.target_bytes = 5_000_000;
        config.max_age_us = 1_000_000;
        config.row_group_rows = 2;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(sample("a", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        store
            .push(sample("b", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        store.advance_us(1_000_000);
        let outcome = store
            .push(sample("c", "yes", "gap", 1_700_000_001_000_000))
            .unwrap();
        assert!(outcome.sealed || store.stats().sealed_files >= 1);
        let stats = store.shutdown().unwrap();
        assert!(stats.sealed_files >= 1);
        assert!(stats.sealed_bytes < 5_000_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sealing_one_shard_does_not_drop_another_shards_wal_rows() {
        let dir = std::env::temp_dir().join(format!("capv2-shardwal-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.row_group_rows = 2;
        config.target_bytes = 1;
        let busy = "shard-a";
        let other = (0..64)
            .map(|i| format!("shard-b-{i}"))
            .find(|token| shard_of(token, 4) != shard_of(busy, 4))
            .unwrap();
        {
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("keep-me", &other, "gap", 1_700_000_000_000_000))
                .unwrap();
            store
                .push(sample("a1", busy, "gap", 1_700_000_000_000_000))
                .unwrap();
            store
                .push(sample("a2", busy, "gap", 1_700_000_000_000_000))
                .unwrap();
            assert!(store.stats().sealed_files >= 1);
        }
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        let ids = list_ids(&dir);
        assert!(
            ids.iter().any(|id| id == "keep-me"),
            "other shard event lost: {ids:?}"
        );
        assert!(ids.iter().any(|id| id == "a1"));
        assert!(stats.sealed_rows >= 3);
        let _ = fs::remove_dir_all(&dir);
    }

    fn list_ids(dir: &Path) -> Vec<String> {
        let mut ids = Vec::new();
        for path in walk(&dir.join("capture_v2")).unwrap_or_default() {
            if path.extension().and_then(|ext| ext.to_str()) == Some("parquet") {
                ids.extend(read_event_ids(&path).unwrap());
            }
        }
        ids
    }

    #[test]
    fn a_busy_shard_does_not_block_another_shard() {
        let dir = std::env::temp_dir().join(format!("capv2-fair-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let busy = shard_of("busy", 4);
        store.fail_shard(busy);
        assert!(store
            .push(sample("x", "busy", "gap", 1_700_000_000_000_000))
            .is_err());
        let other = (0..64)
            .map(|i| format!("calm-{i}"))
            .find(|token| shard_of(token, 4) != busy)
            .unwrap();
        assert_ne!(shard_of(&other, 4), busy);
        store
            .push(sample("y", &other, "gap", 1_700_000_000_000_000))
            .unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.sealed_rows, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_seal_encodes_on_another_thread_and_returns_the_same_ids() {
        let dir = std::env::temp_dir().join(format!("capv2-async-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.async_seal = true;
        config.row_group_rows = 100;
        config.target_bytes = 50_000_000;
        let mut store = Store::open(config).unwrap();
        let stamp = 1_700_000_000_000_000;
        store.set_now_us(stamp);
        let mut ids = Vec::new();
        for index in 0..6 {
            let id = format!("async-{index}");
            ids.push(id.clone());
            store.push(sample(&id, "yes", "book", stamp)).unwrap();
        }
        let stats = store.shutdown().unwrap();
        assert!(!stats.seal_thread.is_empty());
        assert_ne!(
            stats.seal_thread,
            format!("{:?}", std::thread::current().id())
        );
        assert_eq!(stats.sealed_rows, 6);
        let mut stored = list_ids(&dir);
        stored.sort();
        ids.sort();
        assert_eq!(stored, ids);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_seal_queue_rejects_new_events_without_dropping_accepted_ones() {
        let dir = std::env::temp_dir().join(format!("capv2-queue-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
        let hold = gate.lock().unwrap();
        let mut config = cfg(&dir);
        config.async_seal = true;
        config.row_group_rows = 1;
        config.max_buffered_rows = 1;
        config.seal_queue_bound = 1;
        config.target_bytes = 50_000_000;
        config.sealer_gate = Some(gate.clone());
        let mut store = Store::open(config).unwrap();
        let stamp = 1_700_000_000_000_000;
        store.set_now_us(stamp);
        store.push(sample("a", "yes", "book", stamp)).unwrap();
        store.push(sample("b", "yes", "book", stamp)).unwrap();
        let rejected = store.push(sample("c", "yes", "book", stamp));
        assert!(matches!(rejected, Err(Error::Backpressure(_, _))));
        drop(hold);
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.accepted, 2);
        assert_eq!(stats.sealed_rows, 2);
        let mut stored = list_ids(&dir);
        stored.sort();
        assert_eq!(stored, vec!["a".to_string(), "b".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_without_a_dedup_flush_recovers_once() {
        let dir = std::env::temp_dir().join(format!("capv2-wal-dedup-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.dedup_batch_max = 100;
        {
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            let outcome = store
                .push(sample("e1", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
            assert!(outcome.durable);
            assert_eq!(store.stats().dedup_fsyncs, 0);
            store
                .push(sample("e2", "yes", "gap", 1_700_000_000_100_000))
                .unwrap();
        }
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 2);
        let mut ids = sealed_ids(&dir);
        ids.sort();
        assert_eq!(ids, vec!["e1".to_string(), "e2".to_string()]);
        let again = Store::open(cfg(&dir)).unwrap();
        let second = again.shutdown().unwrap();
        assert_eq!(second.recovered_events, 0);
        let mut ids_again = sealed_ids(&dir);
        ids_again.sort();
        assert_eq!(ids_again, ids);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_dedup_frame_does_not_hide_a_wal_event() {
        let dir = std::env::temp_dir().join(format!("capv2-torn-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.dedup_batch_max = 1;
        {
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("kept", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
            store.sync_durable().unwrap();
        }
        // The generation log, not `generations.json`: directory order is arbitrary.
        let bucket = dir.join("dedup");
        let extra = std::fs::read_dir(&bucket)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().map(|ext| ext == "log").unwrap_or(false))
            .expect("a generation log");
        let mut file = OpenOptions::new().append(true).open(extra).unwrap();
        writeln!(file, "V1 1 00000000").unwrap();
        writeln!(file, "A\tnot-in-wal").unwrap();
        file.sync_all().unwrap();
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let ids = sealed_ids(&dir);
        assert_eq!(ids, vec!["kept".to_string()]);
        assert!(!ids.iter().any(|id| id == "not-in-wal"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsynced_push_is_not_a_durable_ack_and_sync_makes_it_one() {
        let dir = std::env::temp_dir().join(format!("capv2-ack-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.wal_sync_every = 50;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let outcome = store
            .push(sample("late", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        assert!(!outcome.durable);
        store.sync_durable().unwrap();
        drop(store);
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_threads_cannot_accept_the_same_id_twice() {
        let dir = std::env::temp_dir().join(format!("capv2-conc-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let store = Mutex::new(Store::open(cfg(&dir)).unwrap());
        store.lock().unwrap().set_now_us(1_700_000_000_000_000);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let store = &store;
                scope.spawn(move || {
                    for index in 0..40 {
                        let _ = store.lock().unwrap().push(sample(
                            &format!("c{index}"),
                            "yes",
                            "gap",
                            1_700_000_000_000_000,
                        ));
                    }
                });
            }
        });
        let stats = store.into_inner().unwrap().shutdown().unwrap();
        assert_eq!(stats.accepted, 40);
        assert_eq!(stats.duplicates, 40);
        let mut ids = sealed_ids(&dir);
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 40);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_seal_does_not_publish_the_parquet_and_wal_is_replayed_once() {
        let dir = std::env::temp_dir().join(format!("capv2-noseal-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("only", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
            // Crash before seal: WAL is durable, no seal json exists.
        }
        fs::write(
            dir.join("capture_v2").join("orphan.parquet"),
            b"not-a-sealed-file",
        )
        .unwrap();
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        assert_eq!(sealed_ids(&dir), vec!["only".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_checkpoint_temp_file_is_not_the_wal() {
        let dir = std::env::temp_dir().join(format!("capv2-ckpt-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("w", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
            store.shutdown().unwrap();
        }
        fs::write(dir.join("ingest.wal.tmp"), b"torn-checkpoint").unwrap();
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(sealed_ids(&dir), vec!["w".to_string()]);
        assert_eq!(stats.recovered_events, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn age_seals_a_quiet_shard_without_another_push() {
        let dir = std::env::temp_dir().join(format!("capv2-quiet-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.async_seal = true;
        config.seal_max_age_ms = 300;
        config.seal_flush_rows = 100_000;
        config.target_bytes = u64::MAX / 4;
        config.unsealed_max_bytes = u64::MAX / 4;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(sample("quiet", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        let mut sealed = 0u64;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            store.checkpoint().unwrap();
            sealed = store.stats().sealed_files;
            if sealed >= 1 {
                break;
            }
        }
        assert!(sealed >= 1, "quiet shard was still unsealed");
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.sealed_rows, 1);
        assert!(crate::catalog::catalog_path(&dir).is_file());
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsealed_byte_limit_backpressures_then_resumes() {
        let dir = std::env::temp_dir().join(format!("capv2-press-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
        let hold = gate.lock().unwrap();
        let mut config = cfg(&dir);
        config.async_seal = true;
        config.sealer_gate = Some(std::sync::Arc::clone(&gate));
        config.unsealed_max_bytes = 1;
        config.seal_max_age_ms = 60_000;
        config.seal_flush_rows = 100_000;
        config.target_bytes = u64::MAX / 4;
        config.seal_queue_bound = 8;
        config.max_buffered_rows = 100;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(sample("held", "yes", "book", 1_700_000_000_000_000))
            .unwrap();
        let rejected = store.push(sample("next", "yes", "book", 1_700_000_000_000_000));
        assert!(matches!(rejected, Err(Error::Backpressure(_, _))));
        assert_eq!(store.stats().accepted, 1);
        drop(hold);
        let mut resumed = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(50));
            store.checkpoint().unwrap();
            if store
                .push(sample("after", "yes", "book", 1_700_000_000_000_000))
                .is_ok()
            {
                resumed = true;
                break;
            }
        }
        assert!(resumed, "ingest did not resume after the seal drained");
        let stats = store.shutdown().unwrap();
        assert!(stats.sealed_rows >= 1);
        assert!(stats.backpressure_events >= 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_seal_does_not_advance_the_watermark_and_the_wal_replays() {
        let dir = std::env::temp_dir().join(format!("capv2-failseal-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.async_seal = true;
        config.seal_max_age_ms = 200;
        config.seal_flush_rows = 100_000;
        config.target_bytes = u64::MAX / 4;
        config.unsealed_max_bytes = u64::MAX / 4;
        let mut store = Store::open(config).unwrap();
        let stamp = 1_700_000_000_000_000;
        let shard = crate::event::shard_of("yes", 4);
        let blocked = dir
            .join("capture_v2")
            .join(format!("date={}", date_of(stamp)))
            .join(format!("shard={shard:02}"));
        fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        fs::write(&blocked, b"not-a-directory").unwrap();
        store.set_now_us(stamp);
        store.push(sample("kept", "yes", "gap", stamp)).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        store.checkpoint().unwrap();
        assert_eq!(store.stats().sealed_files, 0);
        drop(store);
        fs::remove_file(&blocked).unwrap();
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        assert_eq!(sealed_ids(&dir), vec!["kept".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_replay_ignores_duplicate_lines_and_unpublished_files() {
        let dir = std::env::temp_dir().join(format!("capv2-cat-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store
                .push(sample("pub", "yes", "gap", 1_700_000_000_000_000))
                .unwrap();
            store.shutdown().unwrap();
        }
        let path = crate::catalog::catalog_path(&dir);
        let first = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{first}{first}")).unwrap();
        fs::create_dir_all(dir.join("capture_v2")).unwrap();
        fs::write(dir.join("capture_v2").join("orphan.parquet"), b"nope").unwrap();
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, "pub");
        fs::remove_file(&path).unwrap();
        let added = crate::catalog::reconcile(&dir).unwrap();
        assert_eq!(added, 1);
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_child_once() {
        let Ok(root) = std::env::var("CAPTURE_V2_FAULT_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let _ = fs::remove_dir_all(&dir);
        let mut config = cfg(&dir);
        config.row_group_rows = 1;
        config.target_bytes = 1;
        // The id stays in the dedup batch: only the seal path can make it durable.
        config.dedup_batch_max = 1_000;
        config.dedup_batch_age_us = 3_600_000_000;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(sample("kept", "yes", "gap", 1_700_000_000_000_000))
            .ok();
        store.shutdown().ok();
    }

    #[test]
    fn every_crash_point_reopens_without_losing_the_event() {
        let points = [
            "before_data_write",
            "during_data_write",
            "after_data_sync",
            "after_data_rename",
            "before_seal_meta",
            "during_seal_meta",
            "after_seal_meta_sync",
            "before_watermark",
            "after_watermark",
            "before_catalog",
            "during_catalog",
            "after_catalog_write",
            "after_catalog_sync",
            "before_wal_compact",
            "during_wal_compact",
            "after_wal_compact",
        ];
        let exe = std::env::current_exe().unwrap();
        for point in points {
            let dir = std::env::temp_dir().join(format!("capv2-fault-{}-{}", point, uuid_ish()));
            let _ = fs::remove_dir_all(&dir);
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "store::tests::fault_child_once",
                    "--test-threads=1",
                ])
                .env("CAPTURE_V2_FAULT", point)
                .env("CAPTURE_V2_FAULT_ROOT", &dir)
                .output()
                .unwrap();
            assert!(
                !status.status.success(),
                "{point} did not crash: {}",
                String::from_utf8_lossy(&status.stdout)
            );
            let mut store = Store::open(cfg(&dir)).unwrap();
            // The event is stored; the same id delivered again is a duplicate.
            store.set_now_us(1_700_000_100_000_000);
            let again = store.push(sample("kept", "yes", "gap", 1_700_000_100_000_000));
            assert!(
                matches!(again, Err(Error::Duplicate(_))),
                "{point}: the id was accepted again: {again:?}"
            );
            let stats = store.shutdown().unwrap();
            assert_eq!(sealed_ids(&dir), vec!["kept".to_string()], "{point}");
            assert!(stats.sealed_rows >= 1, "{point}");
            let published = crate::catalog::load_events(&dir).unwrap();
            assert_eq!(published.len(), 1, "{point}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn the_first_event_in_an_empty_store_is_sequence_zero_and_durable() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-a-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let outcome = store
            .push(sample("only", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        assert_eq!(outcome.ingest_seq, 0);
        assert!(outcome.durable);
        store.shutdown().unwrap();
        assert_eq!(sealed_ids(&dir), vec!["only".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn several_events_before_compaction_keep_increasing_sequences() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-b-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            for (index, id) in ["a", "b", "c"].iter().enumerate() {
                let outcome = store
                    .push(sample(id, "yes", "gap", 1_700_000_000_000_000))
                    .unwrap();
                assert_eq!(outcome.ingest_seq, index as i64);
                assert!(outcome.durable);
            }
        }
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 3);
        assert_eq!(
            sealed_ids(&dir),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        let events = crate::catalog::load_events(&dir).unwrap();
        let seqs: Vec<i64> = events.iter().map(|event| event.ingest_seq).collect();
        assert_eq!(seqs, vec![0, 1, 2]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_then_reopen_assigns_a_sequence_past_the_seal_watermark() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-main-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        let first_seq;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            let outcome = store.push(sample("first", "yes", "gap", stamp)).unwrap();
            first_seq = outcome.ingest_seq;
            assert_eq!(first_seq, 0);
            assert!(outcome.durable);
            store.shutdown().unwrap();
        }
        assert_eq!(fs::metadata(dir.join("ingest.wal")).unwrap().len(), 0);
        let watermark = max_seal_seq(&dir);
        assert_eq!(watermark, first_seq);
        let second_seq;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            let outcome = store.push(sample("second", "yes", "gap", stamp)).unwrap();
            assert!(outcome.durable);
            second_seq = outcome.ingest_seq;
            assert_eq!(second_seq, watermark + 1);
            // Leave the fsynced row in the WAL. Do not shut down.
        }
        assert!(fs::metadata(dir.join("ingest.wal")).unwrap().len() > 0);
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let mut ids = sealed_ids(&dir);
        ids.sort();
        assert_eq!(ids, vec!["first".to_string(), "second".to_string()]);
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events[0].event_id, "first");
        assert_eq!(events[0].ingest_seq, first_seq);
        assert_eq!(events[1].event_id, "second");
        assert_eq!(events[1].ingest_seq, second_seq);
        assert!(events[1].ingest_seq > events[0].ingest_seq);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_restarts_keep_assigning_the_next_sequence() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-e-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        for index in 0..4 {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            let id = format!("n{index}");
            let outcome = store.push(sample(&id, "yes", "gap", stamp)).unwrap();
            assert!(outcome.durable);
            assert_eq!(outcome.ingest_seq, index);
            store.shutdown().unwrap();
            assert_eq!(max_seal_seq(&dir), index);
            assert_eq!(fs::metadata(dir.join("ingest.wal")).unwrap().len(), 0);
        }
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| event.ingest_seq)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wal_row_newer_than_the_watermark_is_replayed() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-g-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            store.push(sample("sealed", "yes", "gap", stamp)).unwrap();
            store.shutdown().unwrap();
        }
        let watermark = max_seal_seq(&dir);
        let newer;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            let outcome = store.push(sample("newer", "yes", "gap", stamp)).unwrap();
            assert_eq!(outcome.ingest_seq, watermark + 1);
            newer = outcome.ingest_seq;
            assert!(outcome.durable);
        }
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].ingest_seq, newer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_checkpoint_ahead_of_seals_and_the_wal_refuses_to_open() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-h-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            store.push(sample("kept", "yes", "gap", stamp)).unwrap();
            store.shutdown().unwrap();
        }
        fs::write(dir.join("wal.ckpt"), "50\n").unwrap();
        let opened = Store::open(cfg(&dir));
        let message = match opened {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a checkpoint ahead of seals and the wal"),
        };
        assert!(message.contains("sequence sources disagree"), "{message}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn seq_child_exit() {
        let Ok(root) = std::env::var("CAPTURE_V2_SEQ_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let mut store = Store::open(cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let outcome = store
            .push(sample("second", "yes", "gap", 1_700_000_000_000_000))
            .unwrap();
        fs::write(
            dir.join("pushed.txt"),
            format!("{} {}", outcome.ingest_seq, outcome.durable),
        )
        .unwrap();
        std::process::exit(0);
    }

    fn unsealed_days_config(dir: &Path) -> Config {
        let mut config = cfg(dir);
        config.target_bytes = 1 << 30;
        config.max_age_us = i64::MAX / 4;
        config.max_buffered_rows = 10_000;
        config
    }

    const DAY_US: i64 = 86_400_000_000;

    #[test]
    fn a_missing_or_corrupt_generation_is_rebuilt_from_the_parts_at_open() {
        let dir = std::env::temp_dir().join(format!("capv2-genrebuild-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let start = 1_700_006_400_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            for day in 0..9i64 {
                for n in 0..15i64 {
                    let at = start + day * DAY_US + n;
                    store.set_now_us(at);
                    store
                        .push(sample(
                            &format!("r{day}-{n}"),
                            &format!("t{}", n % 4),
                            "gap",
                            at,
                        ))
                        .unwrap();
                }
            }
            assert_eq!(
                store.dedup_generations().iter().filter(|gen| gen.3).count(),
                2
            );
            store.shutdown().unwrap();
        }
        let dedup = dir.join("dedup");
        let day0 = crate::dedup::day_name(crate::dedup::day_of(start));
        let day5 = crate::dedup::day_name(crate::dedup::day_of(start + 5 * DAY_US));
        fs::remove_file(dedup.join(format!("gen-{day0}.frozen"))).unwrap();
        let log = dedup.join(format!("gen-{day5}.log"));
        let text = fs::read_to_string(&log).unwrap();
        fs::write(&log, text.replacen("r5-0", "rX-0", 1)).unwrap();
        let mut store = Store::open(cfg(&dir)).unwrap();
        assert_eq!(store.stats().dedup_rebuilt_gens, 2);
        store.set_now_us(start + 9 * DAY_US);
        for day in 0..9i64 {
            for n in 0..15i64 {
                let again = store.push(sample(
                    &format!("r{day}-{n}"),
                    "yes",
                    "gap",
                    start + 9 * DAY_US,
                ));
                assert!(
                    matches!(again, Err(Error::Duplicate(_))),
                    "r{day}-{n} accepted again: {again:?}"
                );
            }
        }
        store.shutdown().unwrap();
        let reopened = Store::open(cfg(&dir)).unwrap();
        assert_eq!(
            reopened.stats().dedup_rebuilt_gens,
            0,
            "the rebuild did not stick"
        );
        reopened.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Child: 20 events that stay unsealed (WAL only), a `retention.kept_from`
    /// measured while they were unsealed (above all of them), then an abrupt exit.
    #[test]
    fn unsealed_rows_child_exit() {
        let Ok(root) = std::env::var("CAPTURE_V2_UNSEALED_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let mut store = Store::open(unsealed_days_config(&dir)).unwrap();
        for n in 0..20i64 {
            let at = 1_700_006_400_000_000 + n;
            store.set_now_us(at);
            store
                .push(sample(&format!("u-{n}"), &format!("t{}", n % 4), "gap", at))
                .unwrap();
        }
        store.sync_durable().unwrap();
        crate::catalog::write_kept_from(&dir, 1_000_000, "capture_v2/gone.parquet").unwrap();
        std::process::exit(0);
    }

    #[test]
    fn rows_sealed_by_recovery_lower_a_stale_kept_from() {
        let dir = std::env::temp_dir().join(format!("capv2-unsealed-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::unsealed_rows_child_exit",
                "--test-threads=1",
            ])
            .env("CAPTURE_V2_UNSEALED_ROOT", &dir)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        let mut store = Store::open(unsealed_days_config(&dir)).unwrap();
        // Recovery sealed the WAL rows and lowered kept_from to the oldest of them:
        // a generation holding them can no longer look retirable.
        assert_eq!(crate::catalog::kept_from(&dir), Some(0));
        assert_eq!(store.stats().recovered_events, 20);
        store.set_now_us(1_700_006_400_000_000 + 9 * DAY_US);
        for n in 0..20i64 {
            let again = store.push(sample(
                &format!("u-{n}"),
                "yes",
                "gap",
                1_700_006_400_000_000 + 9 * DAY_US,
            ));
            assert!(
                matches!(again, Err(Error::Duplicate(_))),
                "u-{n} accepted again: {again:?}"
            );
        }
        store.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_abrupt_exit_after_a_durable_ack_is_recovered_with_the_later_sequence() {
        let dir = std::env::temp_dir().join(format!("capv2-seq-kill-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            let outcome = store.push(sample("first", "yes", "gap", stamp)).unwrap();
            assert!(outcome.durable);
            store.shutdown().unwrap();
        }
        assert_eq!(fs::metadata(dir.join("ingest.wal")).unwrap().len(), 0);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::seq_child_exit",
                "--test-threads=1",
            ])
            .env("CAPTURE_V2_SEQ_ROOT", &dir)
            .status()
            .unwrap();
        assert!(status.success(), "child status {status}");
        let pushed = fs::read_to_string(dir.join("pushed.txt")).unwrap();
        let mut parts = pushed.split_whitespace();
        let seq: i64 = parts.next().unwrap().parse().unwrap();
        let durable = parts.next().unwrap();
        assert_eq!(durable, "true");
        assert_eq!(max_seal_seq(&dir), 0);
        assert_eq!(seq, 1);
        let store = Store::open(cfg(&dir)).unwrap();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let mut ids = sealed_ids(&dir);
        ids.sort();
        assert_eq!(ids, vec!["first".to_string(), "second".to_string()]);
        let events = crate::catalog::load_events(&dir).unwrap();
        assert_eq!(events[1].event_id, "second");
        assert_eq!(events[1].ingest_seq, seq);
        assert!(events[1].ingest_seq > events[0].ingest_seq);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_open_of_the_same_directory_fails_until_the_owner_drops() {
        let dir = std::env::temp_dir().join(format!("capv2-lock-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        fs::write(dir.join("capture.lock"), b"stale\n").ok();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("capture.lock"), b"stale-pid\n").unwrap();
        let owner = Store::open(cfg(&dir)).unwrap();
        let blocked = Store::open(cfg(&dir));
        let message = match blocked {
            Err(err) => err.to_string(),
            Ok(_) => panic!("second open acquired a live directory"),
        };
        assert!(message.contains("owned by another process"), "{message}");
        drop(owner);
        let reopened = Store::open(cfg(&dir)).unwrap();
        drop(reopened);
        assert!(dir.join("capture.lock").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_child_hold() {
        let Ok(root) = std::env::var("CAPTURE_V2_LOCK_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let store = Store::open(cfg(&dir)).unwrap();
        fs::write(dir.join("holding"), b"1").unwrap();
        std::thread::sleep(Duration::from_secs(30));
        drop(store);
    }

    #[test]
    fn lock_child_race() {
        let Ok(root) = std::env::var("CAPTURE_V2_LOCK_RACE") else {
            return;
        };
        let id = std::env::var("CAPTURE_V2_LOCK_ID").unwrap_or_else(|_| "0".into());
        let dir = PathBuf::from(root);
        match Store::open(cfg(&dir)) {
            Ok(store) => {
                fs::write(dir.join(format!("won-{id}")), b"1").unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !dir.join("release").exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                drop(store);
            }
            Err(err) => {
                fs::write(dir.join(format!("lost-{id}")), err.to_string()).unwrap();
            }
        }
    }

    #[test]
    fn a_killed_owner_releases_the_directory_and_one_racer_wins() {
        let dir = std::env::temp_dir().join(format!("capv2-lock-kill-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::lock_child_hold",
                "--test-threads=1",
            ])
            .env("CAPTURE_V2_LOCK_ROOT", &dir)
            .spawn()
            .unwrap();
        let mut holding = false;
        for _ in 0..100 {
            if dir.join("holding").is_file() {
                holding = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(holding, "child did not acquire the directory");
        let blocked = Store::open(cfg(&dir));
        let message = match blocked {
            Err(err) => err.to_string(),
            Ok(_) => panic!("opened a directory owned by a live child"),
        };
        assert!(message.contains("owned by another process"), "{message}");
        let _ = std::process::Command::new("kill")
            .args(["-9", &child.id().to_string()])
            .status();
        let _ = child.wait();
        let recovered = Store::open(cfg(&dir)).unwrap();
        drop(recovered);

        let race = std::env::temp_dir().join(format!("capv2-lock-race-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&race);
        fs::create_dir_all(&race).unwrap();
        let mut children = Vec::new();
        for id in 0..8 {
            children.push(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "store::tests::lock_child_race",
                        "--test-threads=1",
                    ])
                    .env("CAPTURE_V2_LOCK_RACE", &race)
                    .env("CAPTURE_V2_LOCK_ID", id.to_string())
                    .spawn()
                    .unwrap(),
            );
        }
        let mut won = 0usize;
        let mut lost = 0usize;
        for _ in 0..100 {
            won = fs::read_dir(&race)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("won-"))
                .count();
            lost = fs::read_dir(&race)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("lost-"))
                .count();
            if won + lost == 8 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        fs::write(race.join("release"), b"1").unwrap();
        for mut child in children {
            let _ = child.wait();
        }
        assert_eq!(won, 1, "winners were not exclusive");
        assert_eq!(lost, 7);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&race);
    }

    #[test]
    fn a_seal_whose_parquet_is_missing_or_corrupt_refuses_to_open() {
        let dir = std::env::temp_dir().join(format!("capv2-badseal-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            store.push(sample("kept", "yes", "gap", stamp)).unwrap();
            store.shutdown().unwrap();
        }
        let parquet = walk(&dir.join("capture_v2"))
            .unwrap()
            .into_iter()
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
            .unwrap();
        let saved = fs::read(&parquet).unwrap();
        fs::write(&parquet, b"truncated").unwrap();
        let corrupt = Store::open(cfg(&dir));
        let message = match corrupt {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a corrupt sealed parquet"),
        };
        assert!(message.contains("seal mismatch"), "{message}");
        fs::remove_file(&parquet).unwrap();
        let missing = Store::open(cfg(&dir));
        let message = match missing {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a seal with no parquet"),
        };
        assert!(message.contains("sealed parquet is missing"), "{message}");
        fs::write(&parquet, &saved).unwrap();
        let restored = Store::open(cfg(&dir)).unwrap();
        drop(restored);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_same_length_rewrite_is_still_a_seal_mismatch() {
        let dir = std::env::temp_dir().join(format!("capv2-samesize-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000;
        {
            let mut store = Store::open(cfg(&dir)).unwrap();
            store.set_now_us(stamp);
            store.push(sample("kept", "yes", "gap", stamp)).unwrap();
            store.shutdown().unwrap();
        }
        // The first open writes verified.jsonl. A later open must not trust it.
        drop(Store::open(cfg(&dir)).unwrap());
        let parquet = walk(&dir.join("capture_v2"))
            .unwrap()
            .into_iter()
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
            .unwrap();
        let saved = fs::read(&parquet).unwrap();
        assert!(saved.len() > 8, "seal was too small to rewrite");
        let mut flipped = saved.clone();
        let index = flipped.len() / 2;
        flipped[index] ^= 0xff;
        assert_eq!(flipped.len(), saved.len());
        fs::write(&parquet, &flipped).unwrap();
        let rewritten = Store::open(cfg(&dir));
        let message = match rewritten {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a same-length rewrite"),
        };
        assert!(message.contains("seal mismatch"), "{message}");
        let read = crate::catalog::read_range(&dir, &crate::catalog::Query::full());
        let message = match read {
            Err(err) => err,
            Ok(_) => panic!("read accepted a same-length rewrite"),
        };
        assert!(message.contains("seal hash mismatch"), "{message}");

        fs::write(&parquet, &saved).unwrap();
        drop(Store::open(cfg(&dir)).unwrap());
        let replacement = vec![0u8; saved.len()];
        fs::remove_file(&parquet).unwrap();
        fs::write(&parquet, &replacement).unwrap();
        let replaced = Store::open(cfg(&dir));
        let message = match replaced {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a same-length replacement"),
        };
        assert!(message.contains("seal mismatch"), "{message}");

        fs::write(&parquet, &saved).unwrap();
        drop(Store::open(cfg(&dir)).unwrap());
        fs::write(&parquet, &saved[..saved.len() - 1]).unwrap();
        let truncated = Store::open(cfg(&dir));
        let message = match truncated {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a truncated seal"),
        };
        assert!(message.contains("seal mismatch"), "{message}");

        fs::write(&parquet, &saved).unwrap();
        drop(Store::open(cfg(&dir)).unwrap());
        let mut extended = saved.clone();
        extended.push(0);
        fs::write(&parquet, &extended).unwrap();
        let extended_open = Store::open(cfg(&dir));
        let message = match extended_open {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted an extended seal"),
        };
        assert!(message.contains("seal mismatch"), "{message}");

        fs::write(&parquet, &saved).unwrap();
        let mut stale = fs::read_to_string(dir.join("verified.jsonl")).unwrap_or_default();
        stale.push_str("{\"path\":\"torn\"\n");
        fs::write(dir.join("verified.jsonl"), stale).unwrap();
        drop(Store::open(cfg(&dir)).unwrap());
        let mut seal_name = parquet.file_name().unwrap().to_os_string();
        seal_name.push(".seal.json");
        let seal_path = parquet.with_file_name(seal_name);
        let seal_text = fs::read_to_string(&seal_path).unwrap();
        fs::write(
            &seal_path,
            seal_text.replace("\"sha256\": \"", "\"sha256\": \"00"),
        )
        .unwrap();
        let bad_seal = Store::open(cfg(&dir));
        let message = match bad_seal {
            Err(err) => err.to_string(),
            Ok(_) => panic!("open accepted a seal checksum edit"),
        };
        assert!(message.contains("seal mismatch"), "{message}");
        fs::write(&seal_path, seal_text).unwrap();
        drop(Store::open(cfg(&dir)).unwrap());
        let catalog = fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap();
        let rewritten_catalog = catalog.replace("sha256\":\"", "sha256\":\"00");
        assert_ne!(rewritten_catalog, catalog);
        fs::write(crate::catalog::catalog_path(&dir), rewritten_catalog).unwrap();
        let bad_catalog = crate::catalog::read_range(&dir, &crate::catalog::Query::full());
        let message = match bad_catalog {
            Err(err) => err,
            Ok(_) => panic!("read accepted a catalog checksum edit"),
        };
        assert!(message.contains("seal hash mismatch"), "{message}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_waits_until_the_writer_has_released_the_directory() {
        let dir = std::env::temp_dir().join(format!("capv2-compact-lock-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store::open(cfg(&dir)).unwrap();
        let blocked = Store::compact_directory(&dir);
        let message = match blocked {
            Err(err) => err.to_string(),
            Ok(_) => panic!("compaction acquired a directory the writer still holds"),
        };
        assert!(message.contains("owned by another process"), "{message}");
        drop(store);
        let idle = Store::compact_directory(&dir).unwrap();
        assert_eq!(idle.batches, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_open_writer_compacts_published_seals_without_dropping_events() {
        let dir = std::env::temp_dir().join(format!("capv2-open-compact-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let stamp = 1_700_000_000_000_000i64;
        let mut config = cfg(&dir);
        config.row_group_rows = 1;
        config.target_bytes = 1;
        let mut store = Store::open(config).unwrap();
        store.set_now_us(stamp);
        for index in 0..4 {
            store
                .push(sample(&format!("e{index}"), "yes", "gap", stamp + index))
                .unwrap();
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reader_dir = dir.clone();
        let reader_stop = stop.clone();
        let reader_errors = errors.clone();
        let reader = std::thread::spawn(move || {
            while !reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
                match crate::catalog::read_range(&reader_dir, &crate::catalog::Query::full()) {
                    Ok(loaded) => {
                        let ids: Vec<_> = loaded
                            .events
                            .iter()
                            .map(|event| event.event_id.as_str())
                            .collect::<Vec<_>>();
                        if ids != ["e0", "e1", "e2", "e3"] {
                            reader_errors.lock().unwrap().push(format!("{ids:?}"));
                            break;
                        }
                    }
                    Err(err) => {
                        reader_errors.lock().unwrap().push(err);
                        break;
                    }
                }
            }
        });
        let report = store.compact_open().unwrap();
        assert!(report.batches >= 1, "{report:?}");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader.join().unwrap();
        assert!(
            errors.lock().unwrap().is_empty(),
            "{:?}",
            errors.lock().unwrap()
        );
        let ids: Vec<_> = crate::catalog::load_events(&dir)
            .unwrap()
            .into_iter()
            .map(|event| event.event_id)
            .collect();
        assert_eq!(ids, vec!["e0", "e1", "e2", "e3"]);
        let blocked = Store::open(cfg(&dir));
        let message = match blocked {
            Err(err) => err.to_string(),
            Ok(_) => panic!("second writer opened a live directory"),
        };
        assert!(message.contains("owned by another process"), "{message}");
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_an_external_capture_when_requested() {
        let Ok(root) = std::env::var("CAPTURE_V2_REOPEN_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let catalog_before =
            fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap_or_default();
        let seals_before = walk(&dir.join("capture_v2"))
            .unwrap_or_default()
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .ends_with(".seal.json")
            })
            .count();
        let watermark = max_seal_seq(&dir);
        let open_started = Instant::now();
        let mut store = Store::open({
            let mut config = Config::production(&dir);
            config.wal_sync_every = 1;
            config
        })
        .unwrap();
        let open_ms = open_started.elapsed().as_millis();
        let blocked = Store::open(Config::production(&dir));
        let blocked_message = match blocked {
            Err(err) => err.to_string(),
            Ok(_) => panic!("second open of the hour directory succeeded"),
        };
        assert!(
            blocked_message.contains("owned by another process"),
            "{blocked_message}"
        );
        let outcome = store
            .push(sample(
                "postfix-restart",
                "yes",
                "gap",
                1_700_000_000_000_000,
            ))
            .unwrap();
        assert!(outcome.durable);
        assert_eq!(outcome.ingest_seq, watermark + 1);
        let seq = outcome.ingest_seq;
        drop(store);
        let recover_started = Instant::now();
        let store = Store::open(Config::production(&dir)).unwrap();
        let recover_ms = recover_started.elapsed().as_millis();
        let stats = store.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 1);
        let catalog = fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap();
        let mut found = false;
        for line in catalog.lines() {
            if catalog_before.lines().any(|prior| prior == line) {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            let rel = value.get("path").and_then(|item| item.as_str()).unwrap();
            let ids = crate::replay::event_ids(&dir.join(rel)).unwrap();
            if ids.iter().any(|id| id == "postfix-restart") {
                found = true;
            }
        }
        assert!(found, "restart event was not in a newly published seal");
        let seals_after = walk(&dir.join("capture_v2"))
            .unwrap_or_default()
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .ends_with(".seal.json")
            })
            .count();
        assert!(seals_after >= seals_before);
        fs::write(
            dir.join("reopen-evidence.txt"),
            format!(
                "seals_before={seals_before} watermark={watermark} open_ms={open_ms} seq={seq} durable=true recover_ms={recover_ms} recovered={} seals_after={seals_after}\n",
                stats.recovered_events
            ),
        )
        .unwrap();
    }

    fn max_seal_seq(dir: &Path) -> i64 {
        let mut high = -1i64;
        for path in walk(&dir.join("capture_v2")).unwrap_or_default() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(".seal.json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            high = high.max(
                value
                    .get("wal_seq_end")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1),
            );
        }
        high
    }

    fn sealed_ids(dir: &Path) -> Vec<String> {
        let mut ids = Vec::new();
        for path in walk(&dir.join("capture_v2")).unwrap_or_default() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !name.ends_with(".seal.json") {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let rel = value["path"].as_str().unwrap();
            ids.extend(read_event_ids(&dir.join(rel)).unwrap());
        }
        ids
    }

    fn uuid_ish() -> String {
        format!("{}-{}", std::process::id(), system_now_us())
    }

    fn tiny(dir: &Path) -> Config {
        let mut cfg = cfg(dir);
        cfg.target_bytes = 1;
        cfg.row_group_rows = 1;
        cfg
    }

    fn tokenless(id: &str, us: i64) -> CaptureEvent {
        let mut event = sample(id, "", "gap", us);
        event.token_id = None;
        event
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        let mut paths = walk(&dir.join("capture_v2")).unwrap_or_default();
        paths.retain(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"));
        paths.sort();
        paths
    }

    #[test]
    fn compaction_then_more_seals_keep_every_durable_event() {
        let dir = std::env::temp_dir().join(format!("capv2-after-compact-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for n in 0..4 {
            let outcome = store
                .push(sample(
                    &format!("before-{n}"),
                    "yes",
                    "gap",
                    1_700_000_000_000_000 + n,
                ))
                .unwrap();
            assert!(outcome.durable);
        }
        let report = store.compact_open().unwrap();
        assert!(report.output_files >= 1, "compaction produced no part");
        let merged: Vec<_> = part_files(&dir)
            .into_iter()
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        for n in 0..2 {
            let outcome = store
                .push(sample(
                    &format!("after-{n}"),
                    "yes",
                    "gap",
                    1_700_000_000_000_100 + n,
                ))
                .unwrap();
            assert!(outcome.durable);
        }
        store.shutdown().unwrap();
        for (path, bytes) in &merged {
            assert_eq!(&fs::read(path).unwrap(), bytes, "{}", path.display());
        }
        let names: Vec<_> = part_files(&dir)
            .into_iter()
            .map(|path| path.file_name().unwrap().to_os_string())
            .collect();
        let unique = {
            let mut copy = names.clone();
            copy.sort();
            copy.dedup();
            copy.len() == names.len()
        };
        assert!(unique, "part names collided: {names:?}");
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let ids = sealed_ids(&dir);
        for n in 0..4 {
            assert!(ids.iter().any(|id| id == &format!("before-{n}")));
        }
        for n in 0..2 {
            assert!(ids.iter().any(|id| id == &format!("after-{n}")));
        }
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let again = store.compact_open().unwrap();
        let _ = again;
        for n in 0..2 {
            store
                .push(sample(
                    &format!("third-{n}"),
                    "yes",
                    "gap",
                    1_700_000_000_000_200 + n,
                ))
                .unwrap();
        }
        store.shutdown().unwrap();
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let ids = sealed_ids(&dir);
        assert!(ids.iter().any(|id| id == "third-0"));
        assert!(ids.iter().any(|id| id == "before-0"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_refuses_to_replace_an_existing_part_file() {
        let dir = std::env::temp_dir().join(format!("capv2-no-overwrite-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for n in 0..4 {
            store
                .push(sample(
                    &format!("keep-{n}"),
                    "yes",
                    "gap",
                    1_700_000_000_000_000 + n,
                ))
                .unwrap();
        }
        store.shutdown().unwrap();
        let files = part_files(&dir);
        let highest = files.last().unwrap();
        let number = highest
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches("part-")
            .trim_end_matches(".parquet")
            .parse::<u64>()
            .unwrap();
        let planted = highest
            .parent()
            .unwrap()
            .join(format!("part-{:06}.parquet", number + 1));
        fs::write(&planted, b"live-part").unwrap();
        let err = crate::compact::run(&dir).unwrap_err();
        assert!(err.to_string().contains("overwrite"), "{err}");
        assert_eq!(fs::read(&planted).unwrap(), b"live-part");
        for n in 0..4 {
            assert!(sealed_ids(&dir).iter().any(|id| id == &format!("keep-{n}")));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokenless_gaps_survive_compaction_and_recovery() {
        let dir = std::env::temp_dir().join(format!("capv2-tokenless-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let mut durable = Vec::new();
        for n in 0..6 {
            let id = format!("gap-{n}");
            let event = if n % 2 == 0 {
                tokenless(&id, 1_700_000_000_000_000 + n)
            } else {
                sample(&id, "token-a", "gap", 1_700_000_000_000_000 + n)
            };
            let outcome = store.push(event).unwrap();
            assert!(outcome.durable, "{id}");
            durable.push(id);
        }
        store.compact_open().unwrap();
        store.shutdown().unwrap();
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let ids = sealed_ids(&dir);
        for id in &durable {
            assert!(ids.iter().any(|found| found == id), "lost {id}");
        }
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        let replay = store.push(tokenless("gap-0", 1_700_000_000_000_000));
        assert!(matches!(replay, Err(Error::Duplicate(_))));
        let fresh = store
            .push(tokenless("gap-new", 1_700_000_000_000_500))
            .unwrap();
        assert!(fresh.durable);
        store.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_outage_gaps_survive_dedup_compaction_reopen_and_replay() {
        use crate::collector::{gap_event, outage_markers};
        let dir = std::env::temp_dir().join(format!("capv2-outages-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let base = 1_700_000_000_000_000i64;
        let tokens: std::collections::BTreeSet<String> =
            ["yes", "no"].iter().map(|t| t.to_string()).collect();
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(base);
        let mut stored = Vec::new();
        // Three outages, each hitting both tokens, with a book in between.
        for outage in 0..3i64 {
            let at = base + outage * 10_000_000;
            for token in &tokens {
                store
                    .push(sample(
                        &format!("book-{outage}-{token}"),
                        token,
                        "book",
                        at - 1,
                    ))
                    .unwrap();
            }
            for marker in outage_markers(&tokens, at, outage as u64 + 1) {
                stored.push(marker.event_id.clone());
                let outcome = store.push(marker).unwrap();
                assert!(outcome.durable);
            }
        }
        // The same marker delivered again is a duplicate, not a new outage.
        let again = store.push(gap_event("yes", base, 1));
        assert!(matches!(again, Err(Error::Duplicate(_))), "{again:?}");
        let report = store.compact_open().unwrap();
        assert!(report.batches >= 1, "nothing was compacted: {report:?}");
        store.shutdown().unwrap();

        // After compaction and a reopen, dedup still knows the old outages and
        // still accepts a new one for the same token.
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(base + 40_000_000);
        assert!(matches!(
            store.push(gap_event("no", base + 10_000_000, 2)),
            Err(Error::Duplicate(_))
        ));
        let fourth = gap_event("yes", base + 40_000_000, 4);
        stored.push(fourth.event_id.clone());
        assert!(store.push(fourth).unwrap().durable);
        store.shutdown().unwrap();

        let loaded = crate::catalog::read_range(&dir, &crate::catalog::Query::full()).unwrap();
        let gaps: Vec<&CaptureEvent> = loaded
            .events
            .iter()
            .filter(|e| e.event_type == "gap")
            .collect();
        assert_eq!(gaps.len(), 7, "every distinct outage must be kept");
        let ids: std::collections::BTreeSet<&str> =
            gaps.iter().map(|e| e.event_id.as_str()).collect();
        assert_eq!(ids.len(), 7);
        for id in &stored {
            assert!(ids.contains(id.as_str()), "lost gap {id}");
        }
        assert_eq!(
            gaps.iter()
                .filter(|e| e.token_id.as_deref() == Some("yes"))
                .count(),
            4
        );
        assert_eq!(
            gaps.iter()
                .filter(|e| e.token_id.as_deref() == Some("no"))
                .count(),
            3
        );
        // Replay order: each outage's gaps come after the books before it.
        let order: Vec<(String, Option<String>)> = loaded
            .events
            .iter()
            .map(|e| (e.event_type.clone(), e.token_id.clone()))
            .collect();
        for outage in 0..3i64 {
            let at = base + outage * 10_000_000;
            let book = loaded
                .events
                .iter()
                .position(|e| e.event_type == "book" && e.timestamp_received_us == at - 1)
                .unwrap();
            let gap = loaded
                .events
                .iter()
                .position(|e| e.event_type == "gap" && e.timestamp_received_us == at)
                .unwrap();
            assert!(book < gap, "outage {outage}: {order:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_outage_gaps_in_the_wal_survive_a_crash_and_stay_deduplicated() {
        use crate::collector::{gap_event, outage_markers};
        let dir = std::env::temp_dir().join(format!("capv2-outage-crash-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        let base = 1_700_000_000_000_000i64;
        let tokens: std::collections::BTreeSet<String> =
            ["yes", "no"].iter().map(|t| t.to_string()).collect();
        let mut big = cfg(&dir);
        big.target_bytes = u64::MAX;
        big.max_age_us = i64::MAX;
        let mut store = Store::open(big.clone()).unwrap();
        store.set_now_us(base);
        let mut ids = Vec::new();
        for outage in 0..4i64 {
            for marker in outage_markers(&tokens, base + outage * 5_000_000, outage as u64 + 1) {
                ids.push(marker.event_id.clone());
                store.push(marker).unwrap();
            }
        }
        store.sync_durable().unwrap();
        drop(store); // crash: no shutdown, rows only in the WAL
        let mut store = Store::open(big).unwrap();
        store.set_now_us(base + 30_000_000);
        assert!(matches!(
            store.push(gap_event("yes", base + 5_000_000, 2)),
            Err(Error::Duplicate(_))
        ));
        let stats = store.shutdown().unwrap();
        assert!(
            stats.recovered_events >= 8,
            "the WAL rows were not recovered: {stats:?}"
        );
        let loaded = crate::catalog::read_range(&dir, &crate::catalog::Query::full()).unwrap();
        let gaps: Vec<&CaptureEvent> = loaded
            .events
            .iter()
            .filter(|e| e.event_type == "gap")
            .collect();
        assert_eq!(gaps.len(), 8, "4 outages x 2 tokens after recovery");
        for id in &ids {
            assert!(gaps.iter().any(|e| &e.event_id == id), "lost {id}");
        }
        let times: Vec<i64> = gaps.iter().map(|e| e.timestamp_received_us).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_catalog_append_is_not_success_and_the_next_open_publishes_once() {
        let dir = std::env::temp_dir().join(format!("capv2-catalog-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(tiny(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            store.fail_next_catalog_appends(1);
            let failed = store.push(sample("hidden", "yes", "gap", 1_700_000_000_000_000));
            assert!(failed.is_err(), "catalog failure was reported as success");
        }
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let first = fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap_or_default();
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let second = fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap_or_default();
        assert_eq!(first, second, "recovery appended a duplicate catalog line");
        let ids = sealed_ids(&dir);
        assert!(ids.iter().any(|id| id == "hidden"));
        let mut torn = first.clone();
        torn.push_str("{\"path\":");
        fs::write(crate::catalog::catalog_path(&dir), torn).unwrap();
        let store = Store::open(tiny(&dir)).unwrap();
        store.shutdown().unwrap();
        let restored = fs::read_to_string(crate::catalog::catalog_path(&dir)).unwrap();
        assert!(restored.lines().any(
            |line| line.contains("hidden") || sealed_ids(&dir).iter().any(|id| id == "hidden")
        ));
        assert!(sealed_ids(&dir).iter().any(|id| id == "hidden"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_last_fifteen_sealed_ids_survive_restart() {
        let dir = std::env::temp_dir().join(format!("capv2-dedup-tail-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::open(tiny(&dir)).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            for n in 1..=15 {
                let outcome = store
                    .push(sample(
                        &format!("tail-{n}"),
                        "yes",
                        "gap",
                        1_700_000_000_000_000 + n,
                    ))
                    .unwrap();
                assert!(outcome.durable);
            }
        }
        let mut store = Store::open(tiny(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for n in 1..=15 {
            let replay = store.push(sample(
                &format!("tail-{n}"),
                "yes",
                "gap",
                1_700_000_000_000_000 + n,
            ));
            assert!(
                matches!(replay, Err(Error::Duplicate(_))),
                "tail-{n} was not durable"
            );
        }
        fs::write(dir.join("committed.ids"), "tail-1\ntrunca").unwrap();
        drop(store);
        let error = match Store::open(tiny(&dir)) {
            Ok(_) => panic!("a pre-generation store must not open"),
            Err(error) => error,
        };
        assert!(matches!(error, Error::LegacyStore(_)), "{error:?}");
        assert!(
            dir.join("committed.ids").is_file(),
            "a refused legacy store must be left untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_dedup_log_and_committed_ids_store_fails_fast_without_writes() {
        let dir = std::env::temp_dir().join(format!("capv2-legacy-{}", uuid_ish()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("dedup")).unwrap();
        fs::write(dir.join("committed.ids"), "legacy-a\nlegacy-b\n").unwrap();
        fs::write(dir.join("dedup").join("log"), "S legacy-c\n").unwrap();
        let error = match Store::open(tiny(&dir)) {
            Ok(_) => panic!("a pre-generation store must not open"),
            Err(error) => error,
        };
        let Error::LegacyStore(message) = error else {
            panic!("expected LegacyStore, got {error:?}");
        };
        assert!(message.contains("committed.ids"));
        assert!(message.contains("dedup/log"));
        assert_eq!(
            fs::read_to_string(dir.join("committed.ids")).unwrap(),
            "legacy-a\nlegacy-b\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("dedup").join("log")).unwrap(),
            "S legacy-c\n"
        );
        assert!(
            !dir.join("dedup").join("generations.json").exists(),
            "refusal must not migrate the legacy dedup"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
