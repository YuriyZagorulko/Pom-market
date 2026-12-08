//! Durable event-id index.
//!
//! The hot set holds at most 4096 ids that are not yet in a flushed batch.
//! Flushed ids live in the checksummed log. `durable` is that log cached in
//! memory so a lookup does not reread a growing file. It is rebuilt from the
//! log on open. A bloom bit is not proof: `poison_bloom` sets bits and still
//! misses, because the cache only contains ids from complete frames.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HOT_LIMIT: usize = 4096;
const BLOOM_WORDS: usize = 16_384;
/// Initial capacity of the in-memory id cache. The log is still the durable
/// copy. The cache stores a 128-bit FNV key per id. The set grows until
/// `max_ids`; it does not stop accepting ids at this initial capacity.
/// A 128-bit FNV collision at ten million ids is negligible (about n²/2¹²⁸).
/// Event identity is the id string in the log, not this key.
const DURABLE_SLOTS: usize = 1 << 21;

struct Pending {
    flag: u8,
    id: String,
}

pub struct IdIndex {
    root: PathBuf,
    hot: HashSet<String>,
    /// 128-bit keys of ids from complete log frames. Rebuilt on open.
    durable: HashSet<[u8; 16]>,
    pending: Vec<Pending>,
    log: File,
    bloom: Box<[u64; BLOOM_WORDS]>,
    sealed_bloom: Box<[u64; BLOOM_WORDS]>,
    batch_max: usize,
    batch_age: Duration,
    batch_started: Option<Instant>,
    fsyncs: u64,
    max_ids: usize,
}

impl IdIndex {
    pub fn open(
        root: &Path,
        batch_max: usize,
        batch_age: Duration,
        max_ids: usize,
    ) -> Result<Self, std::io::Error> {
        let root = root.join("dedup");
        fs::create_dir_all(&root)?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(root.join("log"))?;
        let mut index = Self {
            root,
            hot: HashSet::new(),
            durable: HashSet::with_capacity(DURABLE_SLOTS),
            pending: Vec::new(),
            log,
            bloom: Box::new([0; BLOOM_WORDS]),
            sealed_bloom: Box::new([0; BLOOM_WORDS]),
            batch_max: batch_max.max(1),
            batch_age,
            batch_started: None,
            fsyncs: 0,
            max_ids: max_ids.max(1),
        };
        index.rebuild_bloom()?;
        if index.durable.len() > index.max_ids {
            return Err(std::io::Error::other(format!(
                "dedup capacity {} reached",
                index.max_ids
            )));
        }
        Ok(index)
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

    pub fn bloom_bytes(&self) -> u64 {
        (BLOOM_WORDS * 8 * 2) as u64
    }

    pub fn contains(&self, id: &str) -> Result<bool, std::io::Error> {
        if self.hot.contains(id) || self.pending.iter().any(|item| item.id == id) {
            return Ok(true);
        }
        Ok(self.durable.contains(&id_key(id)))
    }

    pub fn is_sealed(&self, id: &str) -> Result<bool, std::io::Error> {
        if self
            .pending
            .iter()
            .any(|item| item.flag == b'S' && item.id == id)
        {
            return Ok(true);
        }
        if !self.sealed_bloom_maybe(id) {
            return Ok(false);
        }
        self.scan(id, true)
    }

    /// Remember an id. The bytes hit disk only when the batch fills, ages out,
    /// or `flush` runs. Until then the WAL is the durable copy.
    pub fn insert_unsealed(&mut self, id: &str) -> Result<(), std::io::Error> {
        if self.contains(id)? {
            return Ok(());
        }
        if self.hot.len() >= HOT_LIMIT {
            self.flush()?;
            self.hot.clear();
        }
        self.hot.insert(id.to_string());
        self.enqueue(b'A', id)
    }

    /// Seal an id without dropping an unflushed add. The pending batch is
    /// written first when it still holds this id. A sealed marker is then
    /// queued. `committed.ids` is loaded separately and is also sufficient
    /// for a restart to reject the id.
    pub fn mark_sealed(&mut self, id: &str) -> Result<(), std::io::Error> {
        if self.pending.iter().any(|item| item.id == id) {
            self.flush()?;
        }
        self.hot.remove(id);
        self.pending.retain(|item| item.id != id);
        if !self.is_sealed(id)? {
            self.enqueue(b'S', id)?;
        }
        Ok(())
    }

    /// Load sealed ids from `committed.ids`. A trailing partial line, with no
    /// newline, is ignored. Complete lines become durable sealed ids.
    pub fn load_committed_ids(&mut self, path: &Path) -> Result<(), std::io::Error> {
        if !path.exists() {
            return Ok(());
        }
        let text = fs::read_to_string(path)?;
        let body = if text.ends_with('\n') {
            text.as_str()
        } else {
            match text.rfind('\n') {
                Some(index) => &text[..=index],
                None => "",
            }
        };
        for line in body.lines() {
            let id = line.trim();
            if id.is_empty() {
                continue;
            }
            if self.durable.len() >= self.max_ids && !self.durable.contains(&id_key(id)) {
                return Err(std::io::Error::other(format!(
                    "dedup capacity {} reached",
                    self.max_ids
                )));
            }
            self.durable.insert(id_key(id));
            self.bloom_insert(id, false);
            self.bloom_insert(id, true);
        }
        Ok(())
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
        let fresh = batch
            .iter()
            .filter(|item| !self.durable.contains(&id_key(&item.id)))
            .count();
        if self.durable.len() + fresh > self.max_ids {
            self.pending = batch;
            return Err(std::io::Error::other(format!(
                "dedup capacity {} reached",
                self.max_ids
            )));
        }
        let refs: Vec<&Pending> = batch.iter().collect();
        if let Err(err) = self.write_frame(&refs) {
            self.pending = batch;
            return Err(err);
        }
        for item in &batch {
            self.durable.insert(id_key(&item.id));
            self.bloom_insert(&item.id, false);
            if item.flag == b'S' {
                self.bloom_insert(&item.id, true);
            }
        }
        self.batch_started = None;
        Ok(())
    }

    fn write_frame(&mut self, items: &[&Pending]) -> Result<(), std::io::Error> {
        let mut body = Vec::new();
        for item in items {
            writeln!(body, "{}\t{}", item.flag as char, item.id)?;
        }
        let crc = crc32(&body);
        writeln!(self.log, "V1 {} {crc:08x}", items.len())?;
        self.log.write_all(&body)?;
        writeln!(self.log, ".")?;
        self.log.sync_all()?;
        self.fsyncs += 1;
        Ok(())
    }

    /// Test hook. Sets bloom bits without writing a batch.
    pub fn poison_bloom(&mut self, id: &str) {
        self.bloom_insert(id, false);
    }

    pub fn log_path(&self) -> PathBuf {
        self.root.join("log")
    }

    fn enqueue(&mut self, flag: u8, id: &str) -> Result<(), std::io::Error> {
        if self.pending.is_empty() {
            self.batch_started = Some(Instant::now());
        }
        self.pending.push(Pending {
            flag,
            id: id.to_string(),
        });
        if self.pending.len() >= self.batch_max {
            self.flush()?;
        }
        Ok(())
    }

    fn scan(&self, id: &str, sealed_only: bool) -> Result<bool, std::io::Error> {
        let path = self.log_path();
        if !path.exists() {
            return Ok(false);
        }
        let mut found = false;
        visit_durable(&path, |flag, found_id| {
            if found_id == id && (!sealed_only || flag == "S") {
                found = true;
            }
        })?;
        Ok(found)
    }

    fn bloom_insert(&mut self, id: &str, sealed: bool) {
        let target = if sealed {
            &mut self.sealed_bloom
        } else {
            &mut self.bloom
        };
        for slot in bloom_slots(id) {
            let word = slot / 64;
            let bit = slot % 64;
            target[word] |= 1u64 << bit;
        }
    }

    fn sealed_bloom_maybe(&self, id: &str) -> bool {
        bits_set(&self.sealed_bloom, id)
    }

    fn rebuild_bloom(&mut self) -> Result<(), std::io::Error> {
        let path = self.log_path();
        if !path.exists() {
            return Ok(());
        }
        visit_durable(&path, |flag, id| {
            self.durable.insert(id_key(id));
            self.bloom_insert(id, false);
            if flag == "S" {
                self.bloom_insert(id, true);
            }
        })?;
        Ok(())
    }
}

/// Reads only complete `V1` frames. A short or bad-checksum tail is ignored.
fn visit_durable(path: &Path, mut visit: impl FnMut(&str, &str)) -> Result<(), std::io::Error> {
    let file = File::open(path)?;
    let mut lines = BufReader::new(file).lines();
    while let Some(header) = lines.next() {
        let header = header?;
        let mut parts = header.split_whitespace();
        if parts.next() != Some("V1") {
            continue;
        }
        let Some(count) = parts.next().and_then(|value| value.parse::<usize>().ok()) else {
            break;
        };
        let Some(expected) = parts.next() else {
            break;
        };
        let mut body = Vec::new();
        let mut records = Vec::new();
        let mut torn = false;
        for _ in 0..count {
            match lines.next() {
                Some(Ok(line)) => {
                    body.extend_from_slice(line.as_bytes());
                    body.push(b'\n');
                    records.push(line);
                }
                _ => {
                    torn = true;
                    break;
                }
            }
        }
        if torn {
            break;
        }
        match lines.next() {
            Some(Ok(end)) if end == "." && format!("{:08x}", crc32(&body)) == expected => {
                for line in records {
                    let mut fields = line.splitn(2, '\t');
                    let flag = fields.next().unwrap_or("");
                    let id = fields.next().unwrap_or("");
                    if !id.is_empty() {
                        visit(flag, id);
                    }
                }
            }
            _ => break,
        }
    }
    Ok(())
}

fn bits_set(words: &[u64; BLOOM_WORDS], id: &str) -> bool {
    bloom_slots(id).into_iter().all(|slot| {
        let word = slot / 64;
        let bit = slot % 64;
        words[word] & (1u64 << bit) != 0
    })
}

fn fnv64(id: &str, seed: u64) -> u64 {
    let mut hash = seed;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn id_key(id: &str) -> [u8; 16] {
    let left = fnv64(id, 0xcbf29ce484222325);
    let right = fnv64(id, 0x84222325cbf29ce4);
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&left.to_le_bytes());
    key[8..].copy_from_slice(&right.to_le_bytes());
    key
}

fn fnv(id: &str) -> u32 {
    let mut hash: u32 = 2166136261;
    for byte in id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16777619);
    }
    hash
}

fn bloom_slots(id: &str) -> [usize; 2] {
    let bits = BLOOM_WORDS * 64;
    let first = fnv(id) as usize % bits;
    let second = fnv(&format!("b:{id}")) as usize % bits;
    [first, second]
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_at(dir: &Path) -> IdIndex {
        IdIndex::open(dir, 16, Duration::from_secs(1), 32_000_000).unwrap()
    }

    #[test]
    fn sealed_ids_leave_memory_and_still_reject_a_restart() {
        let dir = std::env::temp_dir().join(format!("capv2-ids-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut index = open_at(&dir);
        for n in 0..5000 {
            index.insert_unsealed(&format!("id-{n}")).unwrap();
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
        let dir = std::env::temp_dir().join(format!("capv2-committed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut body = String::new();
        for n in 1..=15 {
            body.push_str(&format!("id-{n}\n"));
        }
        body.push_str("truncated-without-newline");
        fs::write(dir.join("committed.ids"), body).unwrap();
        let mut index = open_at(&dir);
        index
            .load_committed_ids(&dir.join("committed.ids"))
            .unwrap();
        for n in 1..=15 {
            assert!(index.contains(&format!("id-{n}")).unwrap());
        }
        assert!(!index.contains("truncated-without-newline").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_batch_is_ignored_and_a_bloom_hit_is_not_proof() {
        let dir = std::env::temp_dir().join(format!("capv2-ids-torn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut index = open_at(&dir);
        index.insert_unsealed("kept").unwrap();
        index.flush().unwrap();
        let path = index.log_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "V1 1 deadbeef").unwrap();
        writeln!(file, "A\ttorn-id").unwrap();
        file.sync_all().unwrap();
        drop(file);
        drop(index);
        let mut again = open_at(&dir);
        assert!(again.contains("kept").unwrap());
        assert!(!again.contains("torn-id").unwrap());
        again.poison_bloom("ghost");
        assert!(!again.contains("ghost").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unflushed_id_is_visible_in_process_and_absent_after_restart() {
        let dir = std::env::temp_dir().join(format!("capv2-ids-pend-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut index = IdIndex::open(&dir, 64, Duration::from_secs(30), 32_000_000).unwrap();
        index.insert_unsealed("pending-1").unwrap();
        assert_eq!(index.pending_len(), 1);
        assert!(index.contains("pending-1").unwrap());
        assert_eq!(index.fsyncs(), 0);
        drop(index);
        let again = IdIndex::open(&dir, 64, Duration::from_secs(30), 32_000_000).unwrap();
        assert!(!again.contains("pending-1").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_id_table_grows_until_the_configured_ceiling_then_errors() {
        let dir = std::env::temp_dir().join(format!("capv2-ids-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut index = IdIndex::open(&dir, 1, Duration::from_secs(30), 2).unwrap();
        index.insert_unsealed("a").unwrap();
        index.insert_unsealed("b").unwrap();
        index.insert_unsealed("a").unwrap();
        let err = index.insert_unsealed("c").unwrap_err();
        assert!(
            err.to_string().contains("dedup capacity 2 reached"),
            "{err}"
        );
        drop(index);
        let again = IdIndex::open(&dir, 1, Duration::from_secs(30), 2).unwrap();
        assert!(again.contains("a").unwrap());
        assert!(again.contains("b").unwrap());
        let grown = IdIndex::open(&dir, 1, Duration::from_secs(30), 3).unwrap();
        assert!(grown.contains("b").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
