//! Durable event-id index, split into daily generations.
//!
//! Every accepted event id is remembered so the same id is never accepted twice,
//! whichever day it arrives on. The index is a set of **generations**. A
//! generation is one UTC day of the writer clock and owns one contiguous range of
//! ingest sequences, `[first_seq, next generation's first_seq)`, recorded in
//! `dedup/generations.json`. A generation starts when the first id of a new day
//! is accepted; its range is fixed then, so the generation of any id follows from
//! its ingest sequence and no per-id sequence is stored.
//!
//! * **Hot** generations (the last [`HOT_DAYS`] days): ids are held in memory
//!   (one map per day, 128-bit key plus a sealed flag) and appended to
//!   `dedup/gen-YYYYMMDD.log` in checksummed frames (`V1 <count> <crc>`, records
//!   `A\t<id>` accepted and `S\t<id>` sealed, `.`), one write and one fsync per
//!   frame. Open cuts a torn last frame before anything is appended after it.
//! * **Frozen** generations (older): `dedup/gen-YYYYMMDD.frozen`, immutable: a
//!   header, the sorted keys and a CRC. Open verifies the CRC and keeps only a
//!   bloom filter ([`BLOOM_BITS_PER_KEY`] bits a key) and every 256th key in
//!   memory; a bloom hit reads one block of at most 256 keys with `pread`.
//!
//! `contains` checks the pending batch, every hot day and every frozen
//! generation, so an id is a duplicate whether its first copy is a minute or a
//! year old, and whatever its timestamps are.
//!
//! **Freezing** (when a day is [`HOT_DAYS`] old, on the writer thread at the day
//! change): the frozen file is written and fsynced under a temporary name and
//! renamed, the manifest marks the generation frozen, then the log is deleted. A
//! crash leaves either the log (the frozen file is discarded at open) or the
//! frozen file listed in the manifest (the log is deleted at open).
//!
//! **Retiring** is allowed only for a frozen generation all of whose sequences are
//! below `kept_from`, the lowest ingest sequence any published part still holds
//! (`compact::retain_within` writes it after retention has republished the
//! catalog). Until then an event of the generation can still be read, recovered
//! or delivered again, and its id stays. The manifest drops the generation first,
//! then the file goes; an unlisted frozen file is removed at open.
//!
//! **Damage**: a generation whose file is missing, whose frozen file fails its
//! CRC, or whose log is corrupt before its tail is reported by
//! [`IdIndex::rebuild_ranges`]; the store rebuilds it from the ids and sequences
//! in its own Parquet parts ([`IdIndex::rebuild`]).
//!
//! Before generations, ids lived in `dedup/log` and `committed.ids` and were never
//! pruned; open moves both into the newest generation once.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const HOT_LIMIT: usize = 4096;
/// Days kept in memory. A generation this many days older than the newest one
/// is frozen to disk.
pub const HOT_DAYS: u32 = 7;
/// About 0.1-0.2 % false positives with 10 hashes in a blocked filter.
pub const BLOOM_BITS_PER_KEY: usize = 14;
const BLOOM_HASHES: u64 = 10;
const FENCE_EVERY: usize = 256;
const FROZEN_MAGIC: &[u8; 8] = b"CV2DGEN1";
/// magic, day (u32), reserved (u32), first_seq, end_seq, count.
const FROZEN_HEADER: usize = 8 + 4 + 4 + 8 + 8 + 8;
const US_PER_DAY: i64 = 86_400_000_000;
const MANIFEST: &str = "generations.json";
const REWRITE_FRAME: usize = 4096;

type Key = [u8; 16];

struct Pending {
    flag: u8,
    id: String,
    day: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct GenMeta {
    day: u32,
    first_seq: i64,
    frozen: bool,
    #[serde(default)]
    keys: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    gens: Vec<GenMeta>,
}

struct Frozen {
    day: u32,
    count: u64,
    file: File,
    bloom: Vec<u64>,
    fence: Vec<Key>,
}

/// Counters for `status.json` and the benchmarks.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DedupStats {
    #[serde(default)]
    pub hot_days: u64,
    #[serde(default)]
    pub hot_ids: u64,
    #[serde(default)]
    pub frozen_gens: u64,
    #[serde(default)]
    pub frozen_ids: u64,
    /// Memory held for frozen generations (bloom bits and fence keys).
    #[serde(default)]
    pub frozen_memory_bytes: u64,
    /// Lookups that matched a frozen generation's bloom filter.
    #[serde(default)]
    pub bloom_hits: u64,
    /// Blocks read from frozen files (one per bloom hit).
    #[serde(default)]
    pub block_reads: u64,
    /// Ids found in a frozen generation.
    #[serde(default)]
    pub frozen_hits: u64,
    #[serde(default)]
    pub freezes: u64,
    #[serde(default)]
    pub last_freeze_ms: u64,
    #[serde(default)]
    pub retired_gens: u64,
    #[serde(default)]
    pub rebuilt_gens: u64,
    /// Bytes cut from logs at open (torn tails, damaged frames).
    #[serde(default)]
    pub repaired_bytes: u64,
    #[serde(default)]
    pub legacy_ids_migrated: u64,
}

pub struct IdIndex {
    dir: PathBuf,
    /// The store root: legacy `committed.ids` lives there.
    store_root: PathBuf,
    hot: HashSet<String>,
    pending: Vec<Pending>,
    days: BTreeMap<u32, HashMap<Key, bool>>,
    frozen: Vec<Frozen>,
    manifest: Manifest,
    rebuild: Vec<u32>,
    batch_max: usize,
    batch_age: Duration,
    batch_started: Option<Instant>,
    fsyncs: u64,
    max_ids: usize,
    stats: DedupStats,
    bloom_hits: Cell<u64>,
    block_reads: Cell<u64>,
    frozen_hits: Cell<u64>,
}

fn io_err(text: impl Into<String>) -> std::io::Error {
    std::io::Error::other(text.into())
}

/// Test hook, as `compact::fault`.
fn fault(stage: &str) {
    if std::env::var("CAPTURE_V2_DEDUP_FAULT").ok().as_deref() == Some(stage) {
        std::process::exit(99);
    }
}

pub fn day_of(us: i64) -> u32 {
    us.div_euclid(US_PER_DAY).clamp(0, u32::MAX as i64) as u32
}

/// `YYYYMMDD` of a day count since 1970-01-01.
pub fn day_name(day: u32) -> String {
    let z = day as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}")
}

fn fsync_dir(dir: &Path) -> Result<(), std::io::Error> {
    File::open(dir)?.sync_all()
}

impl IdIndex {
    /// `root` is the store root; the index lives in `<root>/dedup`.
    pub fn open(
        root: &Path,
        batch_max: usize,
        batch_age: Duration,
        max_ids: usize,
    ) -> Result<Self, std::io::Error> {
        let dir = root.join("dedup");
        fs::create_dir_all(&dir)?;
        let mut index = Self {
            dir,
            store_root: root.to_path_buf(),
            hot: HashSet::new(),
            pending: Vec::new(),
            days: BTreeMap::new(),
            frozen: Vec::new(),
            manifest: Manifest {
                version: 1,
                gens: Vec::new(),
            },
            rebuild: Vec::new(),
            batch_max: batch_max.max(1),
            batch_age,
            batch_started: None,
            fsyncs: 0,
            max_ids: max_ids.max(1),
            stats: DedupStats::default(),
            bloom_hits: Cell::new(0),
            block_reads: Cell::new(0),
            frozen_hits: Cell::new(0),
        };
        index.load()?;
        index.migrate_legacy()?;
        if index.hot_ids() > index.max_ids {
            return Err(io_err(format!("dedup capacity {} reached", index.max_ids)));
        }
        index.refresh_stats();
        Ok(index)
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join(MANIFEST)
    }

    fn log_of(&self, day: u32) -> PathBuf {
        self.dir.join(format!("gen-{}.log", day_name(day)))
    }

    fn frozen_of(&self, day: u32) -> PathBuf {
        self.dir.join(format!("gen-{}.frozen", day_name(day)))
    }

    fn load(&mut self) -> Result<(), std::io::Error> {
        for entry in fs::read_dir(&self.dir)?.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".tmp") {
                fs::remove_file(entry.path())?;
            }
        }
        if let Ok(text) = fs::read_to_string(self.manifest_path()) {
            self.manifest = serde_json::from_str(&text)
                .map_err(|err| io_err(format!("dedup manifest: {err}")))?;
        }
        let gens = self.manifest.gens.clone();
        let mut changed = false;
        for (position, meta) in gens.iter().enumerate() {
            let log = self.log_of(meta.day);
            if meta.frozen {
                let end = self.end_of(position);
                match Frozen::load(&self.frozen_of(meta.day), meta.day, meta.first_seq, end) {
                    Ok(frozen) => {
                        // A freeze that stopped after the manifest: finish it.
                        if log.exists() {
                            fs::remove_file(&log)?;
                            fsync_dir(&self.dir)?;
                        }
                        self.frozen.push(frozen);
                    }
                    Err(_) if log.exists() => {
                        // A damaged frozen file whose log is still here: the
                        // generation goes back to hot and freezes again later.
                        let _ = fs::remove_file(self.frozen_of(meta.day));
                        self.manifest.gens[position].frozen = false;
                        changed = true;
                        let map = self.read_log(meta.day)?;
                        self.days.insert(meta.day, map);
                    }
                    Err(_) => self.rebuild.push(meta.day),
                }
            } else {
                // A frozen file next to an active generation is an abandoned freeze.
                let _ = fs::remove_file(self.frozen_of(meta.day));
                if log.exists() {
                    let map = self.read_log(meta.day)?;
                    self.days.insert(meta.day, map);
                } else {
                    // `start_generation` creates the log before the manifest names
                    // the day: a missing log is damage.
                    self.days.insert(meta.day, HashMap::new());
                    self.rebuild.push(meta.day);
                }
            }
        }
        if changed {
            self.write_manifest()?;
        }
        // Files the manifest does not name.
        let listed: HashSet<String> = self
            .manifest
            .gens
            .iter()
            .map(|meta| day_name(meta.day))
            .collect();
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name
                .strip_prefix("gen-")
                .and_then(|rest| rest.split('.').next())
            else {
                continue;
            };
            if listed.contains(stem) {
                continue;
            }
            if name.ends_with(".frozen") {
                // A retired generation whose delete was interrupted.
                fs::remove_file(entry.path())?;
            } else if name.ends_with(".log") {
                // A day whose manifest entry was never written; its ids, if any,
                // move to the newest generation (conservative: kept longer).
                let mut ids = Vec::new();
                visit_frames(&entry.path(), |flag, id| {
                    ids.push((id.to_string(), flag == "S"))
                })?;
                for (id, sealed) in ids {
                    self.adopt(&id, sealed)?;
                }
                self.flush()?;
                fs::remove_file(entry.path())?;
                fsync_dir(&self.dir)?;
            }
        }
        self.frozen.sort_by_key(|gen| gen.day);
        Ok(())
    }

    /// Reads a hot generation's log. A torn last frame is cut off so later frames
    /// are not appended after garbage. A bad frame with valid frames after it is
    /// damage: the log is rewritten from every valid record and the day is queued
    /// for a rebuild (the bad frame's ids are gone from it).
    fn read_log(&mut self, day: u32) -> Result<HashMap<Key, bool>, std::io::Error> {
        let path = self.log_of(day);
        let mut map = HashMap::new();
        let mut records: Vec<(bool, String)> = Vec::new();
        let report = visit_frames(&path, |flag, id| {
            *map.entry(id_key(id)).or_insert(false) |= flag == "S";
            records.push((flag == "S", id.to_string()));
        })?;
        if report.damaged_before_tail {
            self.rebuild.push(day);
            let tmp = path.with_extension("log.tmp");
            {
                let mut file = File::create(&tmp)?;
                for chunk in records.chunks(REWRITE_FRAME) {
                    file.write_all(&frame(
                        chunk
                            .iter()
                            .map(|(sealed, id)| (if *sealed { b'S' } else { b'A' }, id.as_str())),
                    )?)?;
                }
                file.sync_all()?;
            }
            fs::rename(&tmp, &path)?;
            fsync_dir(&self.dir)?;
            self.stats.repaired_bytes += report.total_len.saturating_sub(report.valid_len);
        } else if report.valid_len < report.total_len {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(report.valid_len)?;
            file.sync_all()?;
            self.stats.repaired_bytes += report.total_len - report.valid_len;
        }
        Ok(map)
    }

    fn end_of(&self, position: usize) -> i64 {
        self.manifest
            .gens
            .get(position + 1)
            .map(|next| next.first_seq)
            .unwrap_or(i64::MAX)
    }

    fn write_manifest(&mut self) -> Result<(), std::io::Error> {
        let path = self.manifest_path();
        let tmp = self.dir.join(format!("{MANIFEST}.tmp"));
        {
            let mut file = File::create(&tmp)?;
            let body =
                serde_json::to_vec_pretty(&self.manifest).map_err(|err| io_err(err.to_string()))?;
            file.write_all(&body)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        fsync_dir(&self.dir)
    }

    /// `dedup/log` and `committed.ids` from before generations go into the newest
    /// generation (a new one when there is none). They are deleted only after that
    /// generation's log holds every id and is fsynced; a crash before the delete
    /// moves them again, and a repeated id is harmless.
    fn migrate_legacy(&mut self) -> Result<(), std::io::Error> {
        let legacy_log = self.dir.join("log");
        let committed = self.store_root.join("committed.ids");
        if !legacy_log.exists() && !committed.exists() {
            return Ok(());
        }
        let mut ids: Vec<(String, bool)> = Vec::new();
        if legacy_log.exists() {
            visit_frames(&legacy_log, |flag, id| {
                ids.push((id.to_string(), flag == "S"))
            })?;
        }
        if committed.exists() {
            for id in complete_lines(&committed)? {
                ids.push((id, true));
            }
        }
        for (id, sealed) in &ids {
            self.adopt(id, *sealed)?;
        }
        self.flush()?;
        fault("dedup_legacy_before_delete");
        for path in [&legacy_log, &committed] {
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        fsync_dir(&self.dir)?;
        fsync_dir(&self.store_root)?;
        self.stats.legacy_ids_migrated += ids.len() as u64;
        Ok(())
    }

    /// Remember `id` in the newest generation unless a generation has it. Its
    /// sequence is unknown, but it is older than anything still to come, so the
    /// newest generation (retired last) keeps it at least as long as its own.
    fn adopt(&mut self, id: &str, sealed: bool) -> Result<(), std::io::Error> {
        let key = id_key(id);
        if self.contains(id)? {
            if sealed {
                if let Some(day) = self.hot_day_of(&key) {
                    let map = self.days.get_mut(&day).expect("hot day");
                    if !map.get(&key).copied().unwrap_or(false) {
                        map.insert(key, true);
                        self.enqueue(b'S', id, day)?;
                    }
                }
            }
            return Ok(());
        }
        let day = match self.manifest.gens.last() {
            Some(meta) if !meta.frozen => meta.day,
            Some(_) => return Err(io_err("the newest dedup generation is frozen")),
            None => {
                let today = day_of(system_now_us());
                self.start_generation(today, i64::MIN)?;
                today
            }
        };
        self.days.entry(day).or_default().insert(key, sealed);
        self.enqueue(if sealed { b'S' } else { b'A' }, id, day)
    }

    fn start_generation(&mut self, day: u32, first_seq: i64) -> Result<(), std::io::Error> {
        self.flush()?;
        // The log exists before the manifest names the day, so a listed day with
        // no log is damage, never a crash in between.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_of(day))?
            .sync_all()?;
        fsync_dir(&self.dir)?;
        self.manifest.gens.push(GenMeta {
            day,
            first_seq,
            frozen: false,
            keys: 0,
        });
        self.write_manifest()?;
        fault("dedup_after_new_generation");
        self.days.entry(day).or_default();
        Ok(())
    }

    pub fn hot_len(&self) -> usize {
        self.hot.len()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn fsyncs(&self) -> u64 {
        self.fsyncs
    }

    /// Ids held in memory (hot generations).
    pub fn hot_ids(&self) -> usize {
        self.days.values().map(HashMap::len).sum()
    }

    pub fn stats(&self) -> DedupStats {
        let mut stats = self.stats.clone();
        stats.hot_days = self.days.len() as u64;
        stats.hot_ids = self.hot_ids() as u64;
        stats.bloom_hits = self.bloom_hits.get();
        stats.block_reads = self.block_reads.get();
        stats.frozen_hits = self.frozen_hits.get();
        stats
    }

    fn refresh_stats(&mut self) {
        self.stats.frozen_gens = self.frozen.len() as u64;
        self.stats.frozen_ids = self.frozen.iter().map(|gen| gen.count).sum();
        self.stats.frozen_memory_bytes = self
            .frozen
            .iter()
            .map(|gen| (gen.bloom.len() * 8 + gen.fence.len() * 16) as u64)
            .sum();
    }

    /// Every generation, oldest first: (day, first_seq, end_seq, frozen).
    pub fn generations(&self) -> Vec<(u32, i64, i64, bool)> {
        (0..self.manifest.gens.len())
            .map(|position| {
                let meta = &self.manifest.gens[position];
                (meta.day, meta.first_seq, self.end_of(position), meta.frozen)
            })
            .collect()
    }

    pub fn contains(&self, id: &str) -> Result<bool, std::io::Error> {
        if self.hot.contains(id) || self.pending.iter().any(|item| item.id == id) {
            return Ok(true);
        }
        let key = id_key(id);
        if self.days.values().any(|map| map.contains_key(&key)) {
            return Ok(true);
        }
        self.frozen_contains(&key)
    }

    fn frozen_contains(&self, key: &Key) -> Result<bool, std::io::Error> {
        for gen in self.frozen.iter().rev() {
            if !gen.maybe(key) {
                continue;
            }
            self.bloom_hits.set(self.bloom_hits.get() + 1);
            self.block_reads.set(self.block_reads.get() + 1);
            if gen.find(key)? {
                self.frozen_hits.set(self.frozen_hits.get() + 1);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn hot_day_of(&self, key: &Key) -> Option<u32> {
        self.days
            .iter()
            .rev()
            .find(|(_, map)| map.contains_key(key))
            .map(|(day, _)| *day)
    }

    pub fn is_sealed(&self, id: &str) -> Result<bool, std::io::Error> {
        if self
            .pending
            .iter()
            .any(|item| item.flag == b'S' && item.id == id)
        {
            return Ok(true);
        }
        let key = id_key(id);
        if self
            .days
            .values()
            .any(|map| map.get(&key).copied().unwrap_or(false))
        {
            return Ok(true);
        }
        // Frozen generations are HOT_DAYS old: their ids were sealed.
        self.frozen_contains(&key)
    }

    /// The generation an id with ingest sequence `seq` accepted at `now_us` joins.
    /// A new id always has the highest sequence: a later writer day starts a new
    /// generation at `seq` and freezes what has become `HOT_DAYS` old. A recovered
    /// id joins the hot generation whose range holds its sequence, else the newest.
    fn day_for(&mut self, seq: i64, now_us: i64) -> Result<u32, std::io::Error> {
        let today = day_of(now_us);
        let Some(last) = self.manifest.gens.last().cloned() else {
            self.start_generation(today, i64::MIN)?;
            return Ok(today);
        };
        if last.frozen {
            return Err(io_err("the newest dedup generation is frozen"));
        }
        if seq >= last.first_seq {
            if today > last.day {
                self.start_generation(today, seq)?;
                self.freeze_due(today)?;
                return Ok(today);
            }
            return Ok(last.day);
        }
        let position = self
            .manifest
            .gens
            .partition_point(|meta| meta.first_seq <= seq)
            .saturating_sub(1);
        let meta = &self.manifest.gens[position];
        Ok(if meta.frozen { last.day } else { meta.day })
    }

    /// Remember an id. The bytes hit disk only when the batch fills, ages out,
    /// or `flush` runs. Until then the WAL is the durable copy.
    pub fn insert_unsealed(
        &mut self,
        id: &str,
        seq: i64,
        now_us: i64,
    ) -> Result<(), std::io::Error> {
        if self.contains(id)? {
            return Ok(());
        }
        if self.hot_ids() >= self.max_ids {
            return Err(io_err(format!("dedup capacity {} reached", self.max_ids)));
        }
        let day = self.day_for(seq, now_us)?;
        if self.hot.len() >= HOT_LIMIT {
            self.flush()?;
            self.hot.clear();
        }
        self.days.entry(day).or_default().insert(id_key(id), false);
        self.hot.insert(id.to_string());
        self.enqueue(b'A', id, day)
    }

    /// Record a sealed id whose accept record may never have reached the index
    /// (a seal published before the id batch was flushed). Joins the generation of
    /// `seq`. Returns true when the id was new to the index.
    pub fn ensure_sealed(
        &mut self,
        id: &str,
        seq: i64,
        now_us: i64,
    ) -> Result<bool, std::io::Error> {
        if self.contains(id)? {
            return Ok(false);
        }
        // An old id never starts a generation: it joins the hot one whose range
        // holds its sequence, else the newest (kept at least as long).
        let day = match self.manifest.gens.last().cloned() {
            None => {
                let today = day_of(now_us);
                self.start_generation(today, i64::MIN)?;
                today
            }
            Some(last) if last.frozen => {
                return Err(io_err("the newest dedup generation is frozen"))
            }
            Some(last) => {
                let position = self
                    .manifest
                    .gens
                    .partition_point(|meta| meta.first_seq <= seq)
                    .saturating_sub(1);
                let meta = &self.manifest.gens[position];
                if meta.frozen {
                    last.day
                } else {
                    meta.day
                }
            }
        };
        self.days.entry(day).or_default().insert(id_key(id), true);
        self.enqueue(b'S', id, day)?;
        Ok(true)
    }

    /// Seal an id without dropping an unflushed add. The pending batch is
    /// written first when it still holds this id. A sealed marker is then
    /// queued in the generation that holds the id.
    pub fn mark_sealed(&mut self, id: &str) -> Result<(), std::io::Error> {
        if self.pending.iter().any(|item| item.id == id) {
            self.flush()?;
        }
        self.hot.remove(id);
        let key = id_key(id);
        if let Some(day) = self.hot_day_of(&key) {
            let map = self.days.get_mut(&day).expect("hot day");
            if !map.get(&key).copied().unwrap_or(false) {
                map.insert(key, true);
                self.enqueue(b'S', id, day)?;
            }
            return Ok(());
        }
        if self.frozen_contains(&key)? {
            return Ok(());
        }
        self.adopt(id, true)
    }

    /// Load sealed ids from a `committed.ids`-style file. A trailing partial line,
    /// with no newline, is ignored.
    pub fn load_committed_ids(&mut self, path: &Path) -> Result<(), std::io::Error> {
        if !path.exists() {
            return Ok(());
        }
        for id in complete_lines(path)? {
            if self.hot_ids() >= self.max_ids && !self.contains(&id)? {
                return Err(io_err(format!("dedup capacity {} reached", self.max_ids)));
            }
            self.adopt(&id, true)?;
        }
        self.flush()
    }

    pub fn flush_if_due(&mut self) -> Result<(), std::io::Error> {
        let due = self
            .batch_started
            .map(|started| started.elapsed() >= self.batch_age)
            .unwrap_or(false);
        if due {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), std::io::Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        let mut by_day: BTreeMap<u32, Vec<&Pending>> = BTreeMap::new();
        for item in &batch {
            by_day.entry(item.day).or_default().push(item);
        }
        let mut failed = None;
        for (day, items) in &by_day {
            if let Err(err) = self.write_frame(*day, items) {
                failed = Some(err);
                break;
            }
        }
        if let Some(err) = failed {
            self.pending = batch;
            return Err(err);
        }
        self.batch_started = None;
        Ok(())
    }

    /// One frame, one write, one fsync.
    fn write_frame(&mut self, day: u32, items: &[&Pending]) -> Result<(), std::io::Error> {
        let bytes = frame(items.iter().map(|item| (item.flag, item.id.as_str())))?;
        let path = self.log_of(day);
        let created = !path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if created {
            fsync_dir(&self.dir)?;
        }
        self.fsyncs += 1;
        Ok(())
    }

    /// Path of the newest generation's log (tests write torn frames into it).
    pub fn log_path(&self) -> PathBuf {
        match self.manifest.gens.last() {
            Some(meta) => self.log_of(meta.day),
            None => self.dir.join("log"),
        }
    }

    fn enqueue(&mut self, flag: u8, id: &str, day: u32) -> Result<(), std::io::Error> {
        if self.pending.is_empty() {
            self.batch_started = Some(Instant::now());
        }
        self.pending.push(Pending {
            flag,
            id: id.to_string(),
            day,
        });
        if self.pending.len() >= self.batch_max {
            self.flush()?;
        }
        Ok(())
    }

    /// Freeze every hot generation that is `HOT_DAYS` old by `today`, never the
    /// newest one.
    fn freeze_due(&mut self, today: u32) -> Result<(), std::io::Error> {
        let due: Vec<u32> = self
            .manifest
            .gens
            .iter()
            .take(self.manifest.gens.len().saturating_sub(1))
            .filter(|meta| !meta.frozen && meta.day.saturating_add(HOT_DAYS) <= today)
            .map(|meta| meta.day)
            .collect();
        for day in due {
            self.freeze(day)?;
        }
        Ok(())
    }

    fn freeze(&mut self, day: u32) -> Result<(), std::io::Error> {
        let started = Instant::now();
        self.flush()?;
        let position = self
            .manifest
            .gens
            .iter()
            .position(|meta| meta.day == day)
            .ok_or_else(|| io_err(format!("no dedup generation {day}")))?;
        let first_seq = self.manifest.gens[position].first_seq;
        let end_seq = self.end_of(position);
        let mut keys: Vec<Key> = self
            .days
            .get(&day)
            .map(|map| map.keys().copied().collect())
            .unwrap_or_default();
        keys.sort_unstable();
        let path = self.frozen_of(day);
        write_frozen(&self.dir, &path, day, first_seq, end_seq, &keys)?;
        fault("dedup_freeze_after_file");
        self.manifest.gens[position].frozen = true;
        self.manifest.gens[position].keys = keys.len() as u64;
        self.write_manifest()?;
        fault("dedup_freeze_after_manifest");
        let log = self.log_of(day);
        if log.exists() {
            fs::remove_file(&log)?;
            fsync_dir(&self.dir)?;
        }
        self.days.remove(&day);
        let file = File::open(&path)?;
        self.frozen.push(Frozen::from_keys(day, file, &keys));
        self.frozen.sort_by_key(|gen| gen.day);
        self.stats.freezes += 1;
        self.stats.last_freeze_ms = started.elapsed().as_millis() as u64;
        self.refresh_stats();
        Ok(())
    }

    /// Drop frozen generations whose every sequence is below `kept_from`, the
    /// lowest ingest sequence a published part still holds. Oldest first; stops at
    /// the first generation that must stay, and never touches a hot one.
    pub fn retire_below(&mut self, kept_from: i64) -> Result<usize, std::io::Error> {
        let mut retired = 0;
        while self.manifest.gens.len() >= 2 {
            let first = self.manifest.gens[0].clone();
            if !first.frozen || self.end_of(0) > kept_from {
                break;
            }
            self.manifest.gens.remove(0);
            self.write_manifest()?;
            fault("dedup_retire_after_manifest");
            self.frozen.retain(|gen| gen.day != first.day);
            let path = self.frozen_of(first.day);
            if path.exists() {
                fs::remove_file(&path)?;
                fsync_dir(&self.dir)?;
            }
            self.rebuild.retain(|day| *day != first.day);
            retired += 1;
        }
        self.stats.retired_gens += retired as u64;
        self.refresh_stats();
        Ok(retired)
    }

    /// Generations whose file was missing or damaged at open: (day, first_seq,
    /// end_seq). The store reads the ids of its parts in those ranges and passes
    /// them to [`IdIndex::rebuild`].
    pub fn rebuild_ranges(&self) -> Vec<(u32, i64, i64)> {
        let mut out = Vec::new();
        for day in &self.rebuild {
            if let Some(position) = self.manifest.gens.iter().position(|meta| meta.day == *day) {
                out.push((
                    *day,
                    self.manifest.gens[position].first_seq,
                    self.end_of(position),
                ));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Restore a generation from the ids of the parts that hold its sequences. A
    /// frozen generation gets a new frozen file; a hot one gets its ids back as
    /// sealed records (ids still only in the WAL were re-added by recovery).
    pub fn rebuild(&mut self, day: u32, ids: &[String]) -> Result<(), std::io::Error> {
        let Some(position) = self.manifest.gens.iter().position(|meta| meta.day == day) else {
            return Ok(());
        };
        if self.manifest.gens[position].frozen {
            let mut keys: Vec<Key> = ids.iter().map(|id| id_key(id)).collect();
            keys.sort_unstable();
            keys.dedup();
            let first_seq = self.manifest.gens[position].first_seq;
            let end_seq = self.end_of(position);
            let path = self.frozen_of(day);
            write_frozen(&self.dir, &path, day, first_seq, end_seq, &keys)?;
            self.manifest.gens[position].keys = keys.len() as u64;
            self.write_manifest()?;
            self.frozen.retain(|gen| gen.day != day);
            self.frozen
                .push(Frozen::from_keys(day, File::open(&path)?, &keys));
            self.frozen.sort_by_key(|gen| gen.day);
        } else {
            for id in ids {
                let key = id_key(id);
                let map = self.days.entry(day).or_default();
                if map.get(&key).copied() != Some(true) {
                    map.insert(key, true);
                    self.enqueue(b'S', id, day)?;
                }
            }
            self.flush()?;
        }
        self.rebuild.retain(|other| *other != day);
        self.stats.rebuilt_gens += 1;
        self.refresh_stats();
        Ok(())
    }
}

impl Frozen {
    fn load(path: &Path, day: u32, first_seq: i64, end_seq: i64) -> Result<Self, std::io::Error> {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        if bytes.len() < FROZEN_HEADER + 4 || &bytes[..8] != FROZEN_MAGIC {
            return Err(io_err(format!(
                "{}: not a frozen generation",
                path.display()
            )));
        }
        let body = &bytes[..bytes.len() - 4];
        let stored = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
        if crc32(body) != stored {
            return Err(io_err(format!("{}: checksum mismatch", path.display())));
        }
        let read_u32 = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let read_i64 = |at: usize| i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let count = read_i64(32).max(0) as usize;
        if read_u32(8) != day
            || read_i64(16) != first_seq
            || read_i64(24) != end_seq
            || body.len() != FROZEN_HEADER + count * 16
        {
            return Err(io_err(format!(
                "{}: header does not match the manifest",
                path.display()
            )));
        }
        let keys: Vec<Key> = body[FROZEN_HEADER..]
            .chunks_exact(16)
            .map(|chunk| chunk.try_into().unwrap())
            .collect();
        Ok(Self::from_keys(day, File::open(path)?, &keys))
    }

    fn from_keys(day: u32, file: File, keys: &[Key]) -> Self {
        let bits = (keys.len() * BLOOM_BITS_PER_KEY).max(BLOCK_BITS);
        let mut bloom = vec![0u64; bits.div_ceil(BLOCK_BITS) * BLOCK_WORDS];
        let blocks = (bloom.len() / BLOCK_WORDS) as u64;
        for key in keys {
            let (base, bits) = bloom_bits(key, blocks);
            for bit in bits {
                bloom[base + (bit / 64) as usize] |= 1u64 << (bit % 64);
            }
        }
        let fence = keys.iter().step_by(FENCE_EVERY).copied().collect();
        Self {
            day,
            count: keys.len() as u64,
            file,
            bloom,
            fence,
        }
    }

    fn maybe(&self, key: &Key) -> bool {
        let blocks = (self.bloom.len() / BLOCK_WORDS) as u64;
        let (base, mut bits) = bloom_bits(key, blocks);
        bits.all(|bit| self.bloom[base + (bit / 64) as usize] & (1u64 << (bit % 64)) != 0)
    }

    /// One block read: the fence names the block whose first key is the largest
    /// not above `key`.
    fn find(&self, key: &Key) -> Result<bool, std::io::Error> {
        let block = self.fence.partition_point(|first| first <= key);
        if block == 0 {
            return Ok(false);
        }
        let start = (block - 1) * FENCE_EVERY;
        let len = FENCE_EVERY.min(self.count as usize - start);
        let mut buf = vec![0u8; len * 16];
        self.file
            .read_exact_at(&mut buf, (FROZEN_HEADER + start * 16) as u64)?;
        let block: Vec<Key> = buf
            .chunks_exact(16)
            .map(|chunk| chunk.try_into().unwrap())
            .collect();
        Ok(block.binary_search(key).is_ok())
    }
}

/// Blocked bloom filter: every bit of a key lies in one 512-bit block (one cache
/// line), so a lookup costs one memory access per frozen generation.
const BLOCK_BITS: usize = 512;
const BLOCK_WORDS: usize = BLOCK_BITS / 64;

/// The first word of the key's block and its bit positions inside the block. The
/// key is already a hash: one half picks the block, the other gives double hashing.
fn bloom_bits(key: &Key, blocks: u64) -> (usize, impl Iterator<Item = u64>) {
    let h1 = u64::from_le_bytes(key[..8].try_into().unwrap());
    let h2 = u64::from_le_bytes(key[8..].try_into().unwrap());
    let base = (h1 % blocks) as usize * BLOCK_WORDS;
    let a = h2 & 0xFFFF_FFFF;
    let b = (h2 >> 32) | 1;
    (
        base,
        (0..BLOOM_HASHES).map(move |i| a.wrapping_add(i.wrapping_mul(b)) % BLOCK_BITS as u64),
    )
}

fn write_frozen(
    dir: &Path,
    path: &Path,
    day: u32,
    first_seq: i64,
    end_seq: i64,
    keys: &[Key],
) -> Result<(), std::io::Error> {
    let mut bytes = Vec::with_capacity(FROZEN_HEADER + keys.len() * 16 + 4);
    bytes.extend_from_slice(FROZEN_MAGIC);
    bytes.extend_from_slice(&day.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&first_seq.to_le_bytes());
    bytes.extend_from_slice(&end_seq.to_le_bytes());
    bytes.extend_from_slice(&(keys.len() as i64).to_le_bytes());
    for key in keys {
        bytes.extend_from_slice(key);
    }
    let crc = crc32(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    let tmp = path.with_extension("frozen.tmp");
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    fsync_dir(dir)
}

/// One `V1` frame.
fn frame<'a>(records: impl Iterator<Item = (u8, &'a str)>) -> Result<Vec<u8>, std::io::Error> {
    let mut body = Vec::new();
    let mut count = 0;
    for (flag, id) in records {
        writeln!(body, "{}\t{}", flag as char, id)?;
        count += 1;
    }
    let mut bytes = Vec::with_capacity(body.len() + 32);
    writeln!(bytes, "V1 {count} {:08x}", crc32(&body))?;
    bytes.extend_from_slice(&body);
    bytes.extend_from_slice(b".\n");
    Ok(bytes)
}

fn complete_lines(path: &Path) -> Result<Vec<String>, std::io::Error> {
    let text = fs::read_to_string(path)?;
    let body = if text.ends_with('\n') {
        text.as_str()
    } else {
        match text.rfind('\n') {
            Some(index) => &text[..=index],
            None => "",
        }
    };
    Ok(body
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect())
}

struct FrameReport {
    /// Bytes up to the end of the last valid frame.
    valid_len: u64,
    total_len: u64,
    /// A bad frame was followed by a valid one (damage, not a torn tail).
    damaged_before_tail: bool,
}

/// Visits the records of every valid `V1` frame. A bad frame (short, or a wrong
/// count, end marker or checksum) is skipped by resuming at the line after its
/// header, so one damaged frame does not hide the frames after it.
fn visit_frames(
    path: &Path,
    mut visit: impl FnMut(&str, &str),
) -> Result<FrameReport, std::io::Error> {
    let bytes = fs::read(path)?;
    let total_len = bytes.len() as u64;
    // Complete lines (ending in '\n') with their end offsets.
    let mut lines: Vec<(&[u8], usize)> = Vec::new();
    let mut start = 0;
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            lines.push((&bytes[start..at], at + 1));
            start = at + 1;
        }
    }
    let mut valid_len = 0u64;
    let mut bad_seen = false;
    let mut damaged_before_tail = false;
    let mut index = 0;
    while index < lines.len() {
        let header = String::from_utf8_lossy(lines[index].0);
        let mut parts = header.split_whitespace();
        let parsed = match (parts.next(), parts.next(), parts.next()) {
            (Some("V1"), Some(count), Some(crc)) => count
                .parse::<usize>()
                .ok()
                .map(|count| (count, crc.to_string())),
            _ => None,
        };
        let Some((count, expected)) = parsed else {
            bad_seen = true;
            index += 1;
            continue;
        };
        let end = index + 1 + count;
        let complete = end < lines.len();
        let ok = complete && lines[end].0 == b"." && {
            let mut body = Vec::new();
            for line in &lines[index + 1..end] {
                body.extend_from_slice(line.0);
                body.push(b'\n');
            }
            format!("{:08x}", crc32(&body)) == expected
        };
        if !ok {
            bad_seen = true;
            index += 1;
            continue;
        }
        for line in &lines[index + 1..end] {
            let text = String::from_utf8_lossy(line.0);
            let mut fields = text.splitn(2, '\t');
            let flag = fields.next().unwrap_or("");
            let id = fields.next().unwrap_or("");
            if !id.is_empty() {
                visit(flag, id);
            }
        }
        if bad_seen {
            damaged_before_tail = true;
        }
        valid_len = lines[end].1 as u64;
        index = end + 1;
    }
    Ok(FrameReport {
        valid_len,
        total_len,
        damaged_before_tail,
    })
}

fn system_now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros() as i64)
        .unwrap_or(0)
}

fn fnv64(id: &str, seed: u64) -> u64 {
    let mut hash = seed;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn id_key(id: &str) -> Key {
    let left = fnv64(id, 0xcbf29ce484222325);
    let right = fnv64(id, 0x84222325cbf29ce4);
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&left.to_le_bytes());
    key[8..].copy_from_slice(&right.to_le_bytes());
    key
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut crc = n as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[n] = crc;
        n += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32 (IEEE): the same values the frames have always carried.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = US_PER_DAY;
    const T0: i64 = 1_700_006_400_000_000; // 2023-11-15 00:00 UTC

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "capv2-gen-{label}-{}-{}",
            std::process::id(),
            system_now_us()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open_at(dir: &Path) -> IdIndex {
        IdIndex::open(dir, 16, Duration::from_secs(1), 32_000_000).unwrap()
    }

    /// `per_day` sealed ids a day for days `0..days`; sequence `day * 1000 + n`.
    fn fill(index: &mut IdIndex, days: i64, per_day: i64) {
        for day in 0..days {
            for n in 0..per_day {
                let id = format!("d{day}-{n}");
                index
                    .insert_unsealed(&id, day * 1000 + n, T0 + day * DAY + n)
                    .unwrap();
                index.mark_sealed(&id).unwrap();
            }
        }
        index.flush().unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir.join("dedup"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn crc_table_matches_the_frame_checksum() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn day_names_are_civil_dates() {
        assert_eq!(day_name(0), "19700101");
        assert_eq!(day_name(day_of(T0)), "20231115");
        assert_eq!(day_name(20_800), "20261213");
        assert_eq!(day_name(day_of(T0 + 46 * DAY)), "20231231");
        assert_eq!(day_name(day_of(T0 + 47 * DAY)), "20240101");
    }

    #[test]
    fn sealed_ids_leave_memory_and_still_reject_a_restart() {
        let dir = scratch("restart");
        let mut index = open_at(&dir);
        for n in 0..5000 {
            index.insert_unsealed(&format!("id-{n}"), n, T0).unwrap();
        }
        index.flush().unwrap();
        assert!(index.hot_len() <= HOT_LIMIT);
        assert!(index.fsyncs() < 5000);
        for n in 0..5000 {
            index.mark_sealed(&format!("id-{n}")).unwrap();
        }
        index.flush().unwrap();
        assert_eq!(index.hot_len(), 0);
        let fsyncs = index.fsyncs();
        drop(index);
        let again = open_at(&dir);
        assert_eq!(again.hot_len(), 0);
        assert!(again.contains("id-1").unwrap());
        assert!(
            again.is_sealed("id-1").unwrap(),
            "a sealed marker survives restart"
        );
        assert!(!again.contains("id-missing").unwrap());
        assert!(fsyncs < 700, "batched fsyncs={fsyncs}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn committed_ids_load_complete_lines_and_drop_a_torn_tail() {
        let dir = scratch("committed");
        let mut body = String::new();
        for n in 1..=15 {
            body.push_str(&format!("id-{n}\n"));
        }
        body.push_str("truncated-without-newline");
        fs::write(dir.join("other.ids"), body).unwrap();
        let mut index = open_at(&dir);
        index.load_committed_ids(&dir.join("other.ids")).unwrap();
        for n in 1..=15 {
            assert!(index.contains(&format!("id-{n}")).unwrap());
        }
        assert!(!index.contains("truncated-without-newline").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_frame_is_cut_and_frames_written_after_it_survive() {
        let dir = scratch("torn");
        let mut index = open_at(&dir);
        index.insert_unsealed("kept", 0, T0).unwrap();
        index.flush().unwrap();
        let path = index.log_path();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        // A crash in the middle of a frame.
        write!(file, "V1 2 deadbeef\nA\ttorn-id\n").unwrap();
        file.sync_all().unwrap();
        drop(file);
        drop(index);
        let mut again = open_at(&dir);
        assert!(again.contains("kept").unwrap());
        assert!(!again.contains("torn-id").unwrap());
        assert!(again.stats().repaired_bytes > 0);
        assert!(
            again.rebuild_ranges().is_empty(),
            "a torn tail is not damage"
        );
        // Before generations the torn frame stayed in the file and swallowed every
        // frame appended after it at the next open.
        again.insert_unsealed("after", 1, T0).unwrap();
        again.flush().unwrap();
        drop(again);
        let third = open_at(&dir);
        assert!(
            third.contains("after").unwrap(),
            "a frame written after a torn one was lost"
        );
        assert!(third.contains("kept").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unflushed_id_is_visible_in_process_and_absent_after_restart() {
        let dir = scratch("pend");
        let mut index = IdIndex::open(&dir, 64, Duration::from_secs(30), 32_000_000).unwrap();
        index.insert_unsealed("pending-1", 0, T0).unwrap();
        assert_eq!(index.pending_len(), 1);
        assert!(index.contains("pending-1").unwrap());
        drop(index);
        let again = IdIndex::open(&dir, 64, Duration::from_secs(30), 32_000_000).unwrap();
        assert!(!again.contains("pending-1").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_hot_tier_grows_until_the_configured_ceiling_then_errors() {
        let dir = scratch("cap");
        let mut index = IdIndex::open(&dir, 1, Duration::from_secs(30), 2).unwrap();
        index.insert_unsealed("a", 0, T0).unwrap();
        index.insert_unsealed("b", 1, T0).unwrap();
        index.insert_unsealed("a", 2, T0).unwrap();
        let err = index.insert_unsealed("c", 3, T0).unwrap_err();
        assert!(
            err.to_string().contains("dedup capacity 2 reached"),
            "{err}"
        );
        drop(index);
        let again = IdIndex::open(&dir, 1, Duration::from_secs(30), 2).unwrap();
        assert!(again.contains("a").unwrap());
        assert!(again.contains("b").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_same_id_is_a_duplicate_on_any_later_day_hot_or_frozen() {
        let dir = scratch("global");
        let mut index = open_at(&dir);
        fill(&mut index, 10, 50);
        // Ten days: 0..=2 are seven days older than day 9 and frozen; seven hot.
        let gens = index.generations();
        assert_eq!(gens.len(), 10);
        assert_eq!(gens.iter().filter(|gen| gen.3).count(), 3, "{gens:?}");
        assert_eq!(index.stats().frozen_ids, 150);
        assert_eq!(index.hot_ids(), 350);
        // Ids of the current day, an older hot day and frozen days, offered again
        // much later, with new sequences and new timestamps.
        let mut seq = 100_000;
        for id in ["d9-1", "d5-7", "d0-3", "d2-49"] {
            assert!(index.contains(id).unwrap(), "{id}");
            index.insert_unsealed(id, seq, T0 + 30 * DAY).unwrap();
            seq += 1;
        }
        // None became a new id: no generation was started for day 30.
        assert_eq!(index.hot_ids(), 350);
        assert_eq!(index.generations().len(), 10);
        assert!(!index.contains("d0-50").unwrap());
        drop(index);
        let again = open_at(&dir);
        for id in ["d9-1", "d5-7", "d0-3", "d2-49"] {
            assert!(again.contains(id).unwrap(), "{id} after restart");
            assert!(again.is_sealed(id).unwrap());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crossing_the_seven_day_boundary_moves_ids_to_disk_without_losing_one() {
        let dir = scratch("boundary");
        let mut index = open_at(&dir);
        fill(&mut index, 7, 1000);
        assert_eq!(
            index.stats().frozen_gens,
            0,
            "day 0 is six days older than day 6"
        );
        assert_eq!(index.hot_ids(), 7000);
        // The first id of day 7 freezes day 0.
        index
            .insert_unsealed("first-of-day-7", 7000, T0 + 7 * DAY)
            .unwrap();
        index.flush().unwrap();
        let stats = index.stats();
        assert_eq!(stats.frozen_gens, 1);
        assert_eq!(stats.frozen_ids, 1000);
        assert_eq!(index.hot_ids(), 6001);
        assert!(!dir
            .join("dedup")
            .join(format!("gen-{}.log", day_name(day_of(T0))))
            .exists());
        for n in 0..1000 {
            assert!(
                index.contains(&format!("d0-{n}")).unwrap(),
                "d0-{n} lost at freeze"
            );
        }
        drop(index);
        let again = open_at(&dir);
        for n in 0..1000 {
            assert!(
                again.contains(&format!("d0-{n}")).unwrap(),
                "d0-{n} lost after reopen"
            );
        }
        // Unknown ids: about 0.1 % of lookups read a block.
        let reads = again.stats().block_reads;
        for n in 0..10_000 {
            assert!(!again.contains(&format!("never-{n}")).unwrap());
        }
        let extra = again.stats().block_reads - reads;
        assert!(extra < 60, "{extra} block reads for 10,000 misses");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_generation_is_retired_only_when_every_one_of_its_events_is_gone() {
        let dir = scratch("retire");
        let mut index = open_at(&dir);
        fill(&mut index, 10, 10);
        let gens = index.generations();
        // Day 0 ends where day 1 starts: sequence 1000.
        assert_eq!(gens[0].2, 1000);
        // A published part still holds sequence 999 (the last of day 0): it stays.
        assert_eq!(index.retire_below(999).unwrap(), 0);
        assert!(index.contains("d0-9").unwrap());
        assert_eq!(index.retire_below(1000).unwrap(), 1);
        assert!(!index.contains("d0-9").unwrap());
        assert!(index.contains("d1-0").unwrap());
        // Only frozen generations go, whatever retention says.
        assert_eq!(
            index.retire_below(i64::MAX).unwrap(),
            2,
            "days 1 and 2 were frozen"
        );
        assert!(index.contains("d3-0").unwrap(), "a hot day was retired");
        assert_eq!(index.stats().frozen_gens, 0);
        drop(index);
        let again = open_at(&dir);
        assert!(!again.contains("d1-0").unwrap());
        assert!(again.contains("d3-0").unwrap());
        assert!(again.contains("d9-9").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_or_missing_frozen_generation_is_reported_and_rebuilt() {
        let dir = scratch("damaged");
        let mut index = open_at(&dir);
        fill(&mut index, 9, 20);
        drop(index);
        let frozen0 = dir
            .join("dedup")
            .join(format!("gen-{}.frozen", day_name(day_of(T0))));
        let frozen1 = dir
            .join("dedup")
            .join(format!("gen-{}.frozen", day_name(day_of(T0 + DAY))));
        // One flipped bit in a key of day 0; day 1's file is gone.
        let mut bytes = fs::read(&frozen0).unwrap();
        bytes[FROZEN_HEADER + 5] ^= 0x01;
        fs::write(&frozen0, bytes).unwrap();
        fs::remove_file(&frozen1).unwrap();
        let mut again = open_at(&dir);
        let ranges = again.rebuild_ranges();
        assert_eq!(ranges.len(), 2, "{ranges:?}");
        assert_eq!((ranges[0].0, ranges[0].2), (day_of(T0), 1000));
        assert_eq!(
            (ranges[1].0, ranges[1].1, ranges[1].2),
            (day_of(T0 + DAY), 1000, 2000)
        );
        assert!(
            !again.contains("d0-0").unwrap(),
            "a damaged file must not be trusted"
        );
        // The store rebuilds from its parts.
        again
            .rebuild(
                day_of(T0),
                &(0..20).map(|n| format!("d0-{n}")).collect::<Vec<_>>(),
            )
            .unwrap();
        again
            .rebuild(
                day_of(T0 + DAY),
                &(0..20).map(|n| format!("d1-{n}")).collect::<Vec<_>>(),
            )
            .unwrap();
        assert!(again.rebuild_ranges().is_empty());
        drop(again);
        let third = open_at(&dir);
        assert!(third.rebuild_ranges().is_empty());
        for n in 0..20 {
            assert!(third.contains(&format!("d0-{n}")).unwrap());
            assert!(third.contains(&format!("d1-{n}")).unwrap());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hot_log_damaged_in_the_middle_keeps_its_later_frames_and_is_rebuilt() {
        let dir = scratch("hotdamage");
        let mut index = open_at(&dir);
        fill(&mut index, 3, 40);
        drop(index);
        let log0 = dir
            .join("dedup")
            .join(format!("gen-{}.log", day_name(day_of(T0))));
        let log1 = dir
            .join("dedup")
            .join(format!("gen-{}.log", day_name(day_of(T0 + DAY))));
        // Damage the first frame of day 0 (its checksum no longer matches).
        let text = fs::read_to_string(&log0).unwrap();
        fs::write(&log0, text.replacen("A\td0-0\n", "A\tdX-0\n", 1)).unwrap();
        fs::remove_file(&log1).unwrap();
        let mut again = open_at(&dir);
        let days: Vec<u32> = again.rebuild_ranges().iter().map(|range| range.0).collect();
        assert_eq!(days, vec![day_of(T0), day_of(T0 + DAY)]);
        // Frames after the damaged one were kept.
        assert!(again.contains("d0-39").unwrap());
        assert!(!again.contains("d1-0").unwrap());
        again
            .rebuild(
                day_of(T0),
                &(0..40).map(|n| format!("d0-{n}")).collect::<Vec<_>>(),
            )
            .unwrap();
        again
            .rebuild(
                day_of(T0 + DAY),
                &(0..40).map(|n| format!("d1-{n}")).collect::<Vec<_>>(),
            )
            .unwrap();
        drop(again);
        let third = open_at(&dir);
        assert!(third.rebuild_ranges().is_empty());
        for n in 0..40 {
            assert!(third.contains(&format!("d0-{n}")).unwrap());
            assert!(third.contains(&format!("d1-{n}")).unwrap());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_log_and_committed_ids_move_into_a_generation_once() {
        let dir = scratch("legacy");
        fs::create_dir_all(dir.join("dedup")).unwrap();
        let legacy = frame([(b'A', "old-1"), (b'S', "old-2")].into_iter()).unwrap();
        fs::write(dir.join("dedup").join("log"), legacy).unwrap();
        fs::write(dir.join("committed.ids"), "old-2\nold-3\ntorn").unwrap();
        let index = open_at(&dir);
        for id in ["old-1", "old-2", "old-3"] {
            assert!(index.contains(id).unwrap(), "{id}");
        }
        assert!(!index.contains("torn").unwrap());
        assert!(!dir.join("dedup").join("log").exists());
        assert!(!dir.join("committed.ids").exists());
        assert_eq!(index.stats().legacy_ids_migrated, 4);
        drop(index);
        let again = open_at(&dir);
        assert!(again.contains("old-3").unwrap());
        assert!(again.is_sealed("old-2").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Child for the crash tests: inserts days `0..DAYS` (30 sealed ids a day,
    /// sequence `day * 1000 + n`; ids already present are skipped), optionally
    /// retires below `RETIRE`, and exits at the fault named in the environment.
    #[test]
    fn dedup_fault_child() {
        let Ok(root) = std::env::var("CAPTURE_V2_DEDUP_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let days: i64 = std::env::var("CAPTURE_V2_DEDUP_DAYS")
            .unwrap()
            .parse()
            .unwrap();
        let retire: Option<i64> = std::env::var("CAPTURE_V2_DEDUP_RETIRE")
            .ok()
            .map(|v| v.parse().unwrap());
        let mut index = open_at(&dir);
        for day in 0..days {
            for n in 0..30 {
                let id = format!("d{day}-{n}");
                index
                    .insert_unsealed(&id, day * 1000 + n, T0 + day * DAY + n)
                    .unwrap();
                index.mark_sealed(&id).unwrap();
            }
            index.flush().unwrap();
        }
        if let Some(kept_from) = retire {
            index.retire_below(kept_from).unwrap();
        }
        std::process::exit(0);
    }

    fn run_child(dir: &Path, days: i64, retire: Option<i64>, fault: &str) -> Option<i32> {
        let exe = std::env::current_exe().unwrap();
        let mut command = std::process::Command::new(exe);
        command
            .args([
                "--exact",
                "dedup::tests::dedup_fault_child",
                "--test-threads=1",
            ])
            .env("CAPTURE_V2_DEDUP_ROOT", dir)
            .env("CAPTURE_V2_DEDUP_DAYS", days.to_string())
            .env("CAPTURE_V2_DEDUP_FAULT", fault)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(kept_from) = retire {
            command.env("CAPTURE_V2_DEDUP_RETIRE", kept_from.to_string());
        }
        command.status().unwrap().code()
    }

    /// Every id of days `0..days` is known, nothing else is, nothing needs a rebuild.
    fn assert_days_present(dir: &Path, days: i64) {
        let index = open_at(dir);
        assert!(
            index.rebuild_ranges().is_empty(),
            "{:?}",
            index.rebuild_ranges()
        );
        for day in 0..days {
            for n in 0..30 {
                let id = format!("d{day}-{n}");
                assert!(index.contains(&id).unwrap(), "{id} lost");
            }
        }
        assert!(!index.contains("d0-30").unwrap());
        assert!(!index.contains(&format!("d{days}-0")).unwrap() || days == 0);
    }

    #[test]
    fn a_crash_at_every_rotation_step_reopens_with_every_id() {
        for stage in [
            "dedup_after_new_generation",
            "dedup_freeze_after_file",
            "dedup_freeze_after_manifest",
        ] {
            let dir = scratch(stage);
            assert_eq!(
                run_child(&dir, 9, None, stage),
                Some(99),
                "{stage}: the fault did not fire"
            );
            // The crash happened at the start of the newest day; every earlier day
            // is complete and still a duplicate.
            let gens = open_at(&dir).generations();
            let complete = gens.len() as i64 - 1;
            assert_days_present(&dir, complete.max(0));
            // The next run finishes the rotation.
            assert_eq!(
                run_child(&dir, 9, None, "none"),
                Some(0),
                "{stage}: resume failed"
            );
            assert_days_present(&dir, 9);
            let index = open_at(&dir);
            assert_eq!(index.stats().frozen_gens, 2, "{stage}");
            let names = names(&dir);
            assert!(
                !names.iter().any(|name| name.ends_with(".tmp")),
                "{stage}: {names:?}"
            );
            assert_eq!(
                names
                    .iter()
                    .filter(|name| name.ends_with(".frozen"))
                    .count(),
                2,
                "{stage}: {names:?}"
            );
            assert_eq!(
                names.iter().filter(|name| name.ends_with(".log")).count(),
                7,
                "{stage}: {names:?}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_crash_while_retiring_leaves_no_half_generation() {
        let dir = scratch("retire-crash");
        assert_eq!(run_child(&dir, 10, None, "none"), Some(0));
        // Days 0 and 1 are gone from the store (kept_from = first sequence of day 2).
        let kept_from = open_at(&dir).generations()[1].2;
        assert_eq!(kept_from, 2000);
        assert_eq!(
            run_child(&dir, 10, Some(kept_from), "dedup_retire_after_manifest"),
            Some(99)
        );
        let index = open_at(&dir);
        assert!(!index.contains("d0-0").unwrap());
        assert!(
            index.contains("d1-0").unwrap(),
            "day 1 went before its turn"
        );
        let frozen = names(&dir)
            .iter()
            .filter(|name| name.ends_with(".frozen"))
            .count();
        assert_eq!(
            frozen as u64,
            index.stats().frozen_gens,
            "an unlisted frozen file stayed"
        );
        drop(index);
        assert_eq!(run_child(&dir, 10, Some(kept_from), "none"), Some(0));
        let index = open_at(&dir);
        assert!(!index.contains("d1-0").unwrap());
        assert!(index.contains("d2-0").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crash_during_legacy_migration_moves_the_ids_again() {
        let dir = scratch("legacy-crash");
        fs::write(dir.join("committed.ids"), "keep-1\nkeep-2\n").unwrap();
        assert_eq!(
            run_child(&dir, 1, None, "dedup_legacy_before_delete"),
            Some(99)
        );
        assert!(dir.join("committed.ids").exists());
        let index = open_at(&dir);
        assert!(index.contains("keep-1").unwrap());
        assert!(index.contains("keep-2").unwrap());
        assert!(!dir.join("committed.ids").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
