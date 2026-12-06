//! On-disk manifest and checkpoint for CLOB capture.
//! A segment is confirmed only after its Parquet file and this manifest are both fsynced.
//! Temporary files are never renamed into confirmed segments.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::parquet::{file_sha256, load_part, sync_parent};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentManifest {
    pub segment_id: String,
    pub sha256: String,
    pub bytes: u64,
    pub status: String,
    pub rows: u64,
    pub gaps: u64,
    pub confirmed: bool,
    pub backfill: String,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
    #[serde(default)]
    pub fact_keys: Vec<String>,
    /// Per-kind row counts recorded at seal time. The capture catalog uses them to
    /// answer "does this segment contain L2 snapshots?" without decoding the Parquet,
    /// so a replay never has to read the archive just to describe it.
    #[serde(default)]
    pub books: u64,
    #[serde(default)]
    pub deltas: u64,
    #[serde(default)]
    pub trades: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureCheckpoint {
    pub segment_id: String,
    pub sha256: String,
    pub rows: u64,
    pub data_end_ms: Option<i64>,
    pub status: String,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryGap {
    pub reason: String,
    pub path: String,
    pub backfill: String,
    pub recoverable: bool,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct RecoveryReport {
    pub confirmed_segments: usize,
    pub confirmed_rows: u64,
    pub checkpoint: Option<CaptureCheckpoint>,
    pub fact_keys: BTreeSet<String>,
    pub gaps: Vec<RecoveryGap>,
    pub fresh_gaps: Vec<RecoveryGap>,
    pub manifest_ok: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct RecoveryJournal {
    #[serde(default)]
    noted: BTreeSet<String>,
}

pub fn manifest_path(parquet: &Path) -> PathBuf {
    let name = parquet
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("part");
    let stem = name.trim_end_matches(".parquet");
    parquet.with_file_name(format!("{stem}.manifest.json"))
}

pub fn seal_segment(parquet: &Path, manifest: &SegmentManifest) -> Result<(), String> {
    if load_part(parquet).is_err() {
        return Err("segment parquet is unreadable".into());
    }
    seal_verified(parquet, manifest)
}

/// Manifest for a non-CLOB dataset. The caller has already checked that the file reads back.
pub fn seal_verified(parquet: &Path, manifest: &SegmentManifest) -> Result<(), String> {
    if !manifest.confirmed
        || manifest.status == "capturing"
        || (manifest.status == "complete" && manifest.gaps > 0)
    {
        return Err("refusing to seal an unconfirmed segment".into());
    }
    if manifest.sha256.len() != 64 {
        return Err("segment checksum is missing".into());
    }
    let actual = file_sha256(parquet)?;
    if actual != manifest.sha256 {
        return Err("segment checksum does not match the file".into());
    }
    atomic_json(&manifest_path(parquet), manifest)
}

pub fn advance_checkpoint(dir: &Path, parquet: &Path) -> Result<CaptureCheckpoint, String> {
    let manifest: SegmentManifest = read_json(&manifest_path(parquet))?;
    if !manifest.confirmed || manifest.status == "capturing" {
        return Err("refusing to checkpoint an unconfirmed segment".into());
    }
    let actual = file_sha256(parquet)?;
    if actual != manifest.sha256 {
        return Err("refusing to checkpoint a checksum mismatch".into());
    }
    let checkpoint = CaptureCheckpoint {
        segment_id: manifest.segment_id,
        sha256: manifest.sha256,
        rows: manifest.rows,
        data_end_ms: manifest.data_end_ms,
        status: manifest.status,
        updated_at_ms: now_ms(),
    };
    atomic_json(&dir.join("capture-checkpoint.json"), &checkpoint)?;
    Ok(checkpoint)
}

pub fn append_lifecycle(dir: &Path, event: &str, detail: &str) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("capture directory is unavailable".into());
    }
    let path = dir.join("capture-lifecycle.jsonl");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|err| err.to_string())?;
    writeln!(
        file,
        "{{\"at_ms\":{},\"event\":{},\"detail\":{}}}",
        now_ms(),
        serde_json::to_string(event).unwrap_or_else(|_| "\"\"".into()),
        serde_json::to_string(detail).unwrap_or_else(|_| "\"\"".into())
    )
    .map_err(|err| err.to_string())?;
    file.sync_all().map_err(|err| err.to_string())?;
    Ok(())
}

/// WebSocket market data has no replay. The missed interval stays an explicit gap.
pub fn unrecoverable_outage(last_end_ms: Option<i64>, now_ms: i64) -> RecoveryGap {
    RecoveryGap {
        reason: "websocket_outage".into(),
        path: String::new(),
        backfill: "unavailable".into(),
        recoverable: false,
        started_ms: last_end_ms,
        ended_ms: Some(now_ms),
    }
}

pub fn reconcile_capture(dir: &Path) -> RecoveryReport {
    if !dir.exists() {
        return RecoveryReport {
            manifest_ok: false,
            ..RecoveryReport::default()
        };
    }
    let mut files = Vec::new();
    walk(dir, &mut files);
    let mut gaps = Vec::new();
    let mut confirmed: Vec<(PathBuf, SegmentManifest)> = Vec::new();
    let mut manifest_ok = true;
    for path in &files {
        if !is_clob_dataset(path) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if name.ends_with(".parquet.tmp")
            || name.ends_with(".writing")
            || name.ends_with(".json.tmp")
            || name.ends_with(".manifest.tmp")
        {
            gaps.push(gap(
                "unfinished_segment",
                &path.display().to_string(),
                None,
                None,
            ));
            manifest_ok = false;
            continue;
        }
        if name.ends_with(".manifest.json") {
            let parquet = parquet_for_manifest(path);
            if !parquet.is_file() {
                gaps.push(gap(
                    "manifest_without_data",
                    &path.display().to_string(),
                    None,
                    None,
                ));
                manifest_ok = false;
            }
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("parquet") {
            continue;
        }
        match classify_parquet(path) {
            Ok(manifest) => confirmed.push((path.clone(), manifest)),
            Err(reason) => {
                gaps.push(gap(&reason, &path.display().to_string(), None, None));
                manifest_ok = false;
            }
        }
    }
    let fact_keys = confirmed
        .iter()
        .flat_map(|(_, manifest)| manifest.fact_keys.iter().cloned())
        .collect();
    let checkpoint = repair_checkpoint(dir, &confirmed, &mut gaps, &mut manifest_ok);
    let journal_path = dir.join("capture-recovery.json");
    let mut journal: RecoveryJournal = read_json(&journal_path).unwrap_or_default();
    let mut fresh = Vec::new();
    for item in &gaps {
        let key = format!("{}|{}", item.reason, item.path);
        if journal.noted.insert(key) {
            fresh.push(item.clone());
        }
    }
    if !fresh.is_empty() {
        if atomic_json(&journal_path, &journal).is_err() {
            manifest_ok = false;
        }
    }
    let confirmed_rows = confirmed.iter().map(|(_, manifest)| manifest.rows).sum();
    RecoveryReport {
        confirmed_segments: confirmed.len(),
        confirmed_rows,
        checkpoint,
        fact_keys,
        gaps,
        fresh_gaps: fresh,
        manifest_ok,
    }
}

fn classify_parquet(path: &Path) -> Result<SegmentManifest, String> {
    let manifest_file = manifest_path(path);
    if !manifest_file.is_file() {
        return Err(if load_part(path).is_err() {
            "corrupt_segment".into()
        } else {
            "unconfirmed_segment".into()
        });
    }
    let manifest: SegmentManifest =
        read_json(&manifest_file).map_err(|_| "corrupt_segment".to_string())?;
    if !manifest.confirmed
        || manifest.status == "capturing"
        || (manifest.status == "complete" && manifest.gaps > 0)
    {
        return Err("unconfirmed_segment".into());
    }
    let actual = file_sha256(path).map_err(|_| "corrupt_segment".to_string())?;
    if actual != manifest.sha256 {
        return Err("checksum_mismatch".into());
    }
    if std::env::var("CLOB_CAPTURE_RECONCILE_DECODE")
        .ok()
        .as_deref()
        == Some("1")
        && load_part(path).is_err()
    {
        return Err("corrupt_segment".into());
    }
    Ok(manifest)
}

fn repair_checkpoint(
    dir: &Path,
    confirmed: &[(PathBuf, SegmentManifest)],
    gaps: &mut Vec<RecoveryGap>,
    manifest_ok: &mut bool,
) -> Option<CaptureCheckpoint> {
    let best = confirmed.iter().max_by(|left, right| {
        left.1
            .data_end_ms
            .unwrap_or(0)
            .cmp(&right.1.data_end_ms.unwrap_or(0))
            .then(left.1.segment_id.cmp(&right.1.segment_id))
    });
    let current: Option<CaptureCheckpoint> = read_json(&dir.join("capture-checkpoint.json")).ok();
    let current_ok = current.as_ref().is_some_and(|checkpoint| {
        confirmed.iter().any(|(_, manifest)| {
            manifest.segment_id == checkpoint.segment_id && manifest.sha256 == checkpoint.sha256
        })
    });
    if let Some(checkpoint) = current.as_ref() {
        if !current_ok {
            gaps.push(gap(
                "checkpoint_not_durable",
                &checkpoint.segment_id,
                checkpoint.data_end_ms,
                None,
            ));
            *manifest_ok = false;
        }
    }
    let Some((_, manifest)) = best else {
        return current.filter(|_| current_ok);
    };
    let candidate = CaptureCheckpoint {
        segment_id: manifest.segment_id.clone(),
        sha256: manifest.sha256.clone(),
        rows: manifest.rows,
        data_end_ms: manifest.data_end_ms,
        status: manifest.status.clone(),
        updated_at_ms: now_ms(),
    };
    let should_write = match current.as_ref() {
        Some(checkpoint)
            if current_ok
                && checkpoint.segment_id == candidate.segment_id
                && checkpoint.sha256 == candidate.sha256 =>
        {
            false
        }
        Some(checkpoint)
            if current_ok
                && checkpoint.data_end_ms.unwrap_or(0) > candidate.data_end_ms.unwrap_or(0) =>
        {
            false
        }
        _ => true,
    };
    if should_write {
        if atomic_json(&dir.join("capture-checkpoint.json"), &candidate).is_err() {
            *manifest_ok = false;
            return current.filter(|_| current_ok);
        }
    }
    Some(candidate)
}

fn is_clob_dataset(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "provider=polymarket_clob")
}

fn parquet_for_manifest(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let stem = name.trim_end_matches(".manifest.json");
    path.with_file_name(format!("{stem}.parquet"))
}

fn gap(reason: &str, path: &str, started_ms: Option<i64>, ended_ms: Option<i64>) -> RecoveryGap {
    RecoveryGap {
        reason: reason.to_string(),
        path: path.to_string(),
        backfill: "unavailable".into(),
        recoverable: false,
        started_ms,
        ended_ms,
    }
}

fn walk(path: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, found);
        } else {
            found.push(path);
        }
    }
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("capture directory is unavailable".into());
    };
    if !parent.is_dir() {
        return Err("capture directory is unavailable".into());
    }
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec_pretty(value).map_err(|err| err.to_string())?;
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        file.write_all(&bytes).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|err| err.to_string())?;
    sync_parent(path)?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    serde_json::from_slice(&bytes).map_err(|err| err.to_string())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::logic::{fact_key, CapturedRow};
    use crate::clob_capture::parquet::PartWriter;
    use std::os::unix::fs::PermissionsExt;

    fn sample(kind: &str, hash: &str) -> CapturedRow {
        CapturedRow {
            event_kind: kind.into(),
            exchange_ts_ms: Some(1_780_697_557_998),
            condition_id: Some("0xabc".into()),
            token_id: Some("yes-token".into()),
            price_raw: Some("0.42".into()),
            size_raw: Some("1".into()),
            side: Some("BUY".into()),
            source_hash: Some(hash.into()),
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: Some(r#"[{"price":"0.42","size":"10"}]"#.into()),
            asks_json: Some("[]".into()),
            tick_size_raw: None,
            detail_raw: None,
            raw_payload: "{}".into(),
        }
    }

    fn seal_one(dir: &Path, id: &str, hash: &str) -> PathBuf {
        let mut writer = PartWriter::create(dir, "0xabc", "yes-token", "2026-11-29", id).unwrap();
        writer.push(0, 1, "session", sample("book", "book-hash"));
        writer.push(1, 2, "session", sample("last_trade_price", hash));
        let closed = writer.close("complete").unwrap();
        assert_eq!(closed.status, "complete");
        assert!(manifest_path(&closed.path).is_file());
        closed.path
    }

    #[test]
    fn crash_tmp_is_not_promoted_and_a_restart_keeps_the_confirmed_segment() {
        let dir = std::env::temp_dir().join(format!("clob-recover-{}", uuid::Uuid::new_v4()));
        let confirmed = seal_one(&dir, "segment-a", "trade-a");
        let before = fs::read(&confirmed).unwrap();
        let mut crashed =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-29", "segment-open").unwrap();
        crashed.push(2, 3, "session", sample("last_trade_price", "trade-b"));
        drop(crashed);
        let first = reconcile_capture(&dir);
        assert_eq!(first.confirmed_segments, 1);
        assert_eq!(first.confirmed_rows, 2);
        assert_eq!(first.checkpoint.as_ref().unwrap().segment_id, "segment-a");
        assert!(first
            .fresh_gaps
            .iter()
            .any(|gap| gap.reason == "unfinished_segment"
                && gap.backfill == "unavailable"
                && !gap.recoverable));
        assert!(fs::read_dir(confirmed.parent().unwrap())
            .unwrap()
            .flatten()
            .all(
                |entry| entry.path().extension().and_then(|ext| ext.to_str()) != Some("parquet")
                    || entry.path() == confirmed
                    || entry.path().extension().is_some()
            ));
        let tmp_count = walk_count(&dir, |name| name.ends_with(".parquet.tmp"));
        let parquet_count = walk_count(&dir, |name| {
            name.ends_with(".parquet") && !name.ends_with(".parquet.tmp")
        });
        assert_eq!(tmp_count, 1);
        assert_eq!(parquet_count, 1);
        let second = reconcile_capture(&dir);
        assert!(
            second.fresh_gaps.is_empty(),
            "restart inserted the same gap again"
        );
        assert_eq!(fs::read(&confirmed).unwrap(), before);
        assert_eq!(
            second.checkpoint.as_ref().unwrap().sha256,
            first.checkpoint.unwrap().sha256
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sigkill_before_flush_confirms_nothing_and_forget_does_not_create_a_segment() {
        let dir = std::env::temp_dir().join(format!("clob-kill-{}", uuid::Uuid::new_v4()));
        let mut writer =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-29", "segment-kill").unwrap();
        writer.push(0, 1, "session", sample("book", "book-hash"));
        std::mem::forget(writer);
        let report = reconcile_capture(&dir);
        assert_eq!(report.confirmed_segments, 0);
        assert!(report.checkpoint.is_none());
        assert_eq!(
            walk_count(&dir, |name| name.ends_with(".parquet")
                && !name.contains(".tmp")),
            0
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_tail_does_not_move_the_checkpoint_or_get_deleted() {
        let dir = std::env::temp_dir().join(format!("clob-corrupt-{}", uuid::Uuid::new_v4()));
        let confirmed = seal_one(&dir, "segment-a", "trade-a");
        let good = reconcile_capture(&dir);
        let sha = good.checkpoint.unwrap().sha256;
        let broken = confirmed
            .parent()
            .unwrap()
            .join("part-segment-broken.parquet");
        fs::write(&broken, b"not parquet").unwrap();
        let report = reconcile_capture(&dir);
        assert!(broken.is_file(), "corrupt segment was deleted");
        assert!(report
            .gaps
            .iter()
            .any(|gap| gap.reason == "corrupt_segment"));
        assert_eq!(report.checkpoint.unwrap().sha256, sha);
        assert_eq!(report.confirmed_segments, 1);
        assert!(!report.manifest_ok);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn checksum_mismatch_is_not_a_checkpoint() {
        let dir = std::env::temp_dir().join(format!("clob-mismatch-{}", uuid::Uuid::new_v4()));
        let path = seal_one(&dir, "segment-a", "trade-a");
        let mut manifest: SegmentManifest = read_json(&manifest_path(&path)).unwrap();
        manifest.sha256 = "a".repeat(64);
        fs::write(manifest_path(&path), serde_json::to_vec(&manifest).unwrap()).unwrap();
        let _ = fs::remove_file(dir.join("capture-checkpoint.json"));
        let report = reconcile_capture(&dir);
        assert!(
            report.checkpoint.is_none() || report.checkpoint.unwrap().sha256 != manifest.sha256
        );
        assert!(report
            .gaps
            .iter()
            .any(|gap| gap.reason == "checksum_mismatch"));
        assert_eq!(report.confirmed_segments, 0);
        let err = advance_checkpoint(&dir, &path).unwrap_err();
        assert!(err.contains("checksum"));
        assert!(!dir.join("capture-checkpoint.json").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_gapped_segment_is_durable_and_not_complete() {
        let dir = std::env::temp_dir().join(format!("clob-gap-seal-{}", uuid::Uuid::new_v4()));
        let mut writer =
            PartWriter::create(&dir, "0xabc", "yes-token", "2026-11-29", "segment-gap").unwrap();
        writer.push(0, 1, "session", sample("book", "book-hash"));
        writer.mark_gap(1, 2, "session", "disconnect", 1_780_697_558_000);
        let closed = writer.close("complete").unwrap();
        assert_eq!(closed.status, "partial");
        assert!(closed.gaps >= 1);
        let manifest: SegmentManifest = read_json(&manifest_path(&closed.path)).unwrap();
        assert_eq!(manifest.status, "partial");
        assert!(manifest.confirmed);
        let loaded = load_part(&closed.path).unwrap();
        assert!(loaded.iter().any(|row| row.row.event_kind == "gap"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn flush_failure_leaves_no_manifest_and_keeps_the_previous_segment() {
        let dir = std::env::temp_dir().join(format!("clob-flush-{}", uuid::Uuid::new_v4()));
        let confirmed = seal_one(&dir, "segment-a", "trade-a");
        let before = fs::read(&confirmed).unwrap();
        let nested = dir.join("readonly");
        let mut writer =
            PartWriter::create(&nested, "0xabc", "yes-token", "2026-11-29", "segment-b").unwrap();
        writer.push(0, 1, "session", sample("book", "book-hash"));
        let parent = writer.final_path().parent().unwrap().to_path_buf();
        if unsafe { libc::geteuid() } == 0 {
            drop(writer);
            let _ = fs::remove_dir_all(dir);
            return;
        }
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
        let err = writer.close("complete").unwrap_err();
        assert!(!err.is_empty());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            walk_count(&nested, |name| name.ends_with(".manifest.json")),
            0
        );
        assert_eq!(fs::read(&confirmed).unwrap(), before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn repeated_fact_and_timestamp_alone_do_not_define_identity() {
        let trade = sample("last_trade_price", "trade-a");
        assert_eq!(fact_key(&trade), fact_key(&trade));
        let mut other = trade.clone();
        other.source_hash = Some("trade-b".into());
        assert_ne!(fact_key(&trade), fact_key(&other));
        let book = sample("book", "same-hash");
        assert!(fact_key(&book).is_none());
        let mut bare = sample("last_trade_price", "");
        bare.source_hash = None;
        let key = fact_key(&bare).unwrap();
        assert!(key.contains("0.42"));
        assert!(key.contains("yes-token"));
        let mut shifted = bare.clone();
        shifted.price_raw = Some("0.43".into());
        assert_ne!(fact_key(&bare), fact_key(&shifted));
    }

    #[test]
    fn five_minute_and_one_hour_outages_stay_unrecoverable() {
        let start = 1_700_000_000_000;
        let five = unrecoverable_outage(Some(start), start + 5 * 60 * 1000);
        let hour = unrecoverable_outage(Some(start), start + 60 * 60 * 1000);
        assert!(!five.recoverable && five.backfill == "unavailable");
        assert_eq!(five.ended_ms.unwrap() - five.started_ms.unwrap(), 300_000);
        assert_eq!(hour.ended_ms.unwrap() - hour.started_ms.unwrap(), 3_600_000);
        assert_eq!(five.reason, "websocket_outage");
    }

    #[test]
    fn missing_directory_is_not_created() {
        let missing = std::env::temp_dir().join(format!("clob-absent-{}", uuid::Uuid::new_v4()));
        let report = reconcile_capture(&missing);
        assert!(!missing.exists());
        assert!(!report.manifest_ok);
        assert!(report.checkpoint.is_none());
        assert!(report.confirmed_segments == 0);
    }

    #[test]
    fn checkpoint_does_not_advance_for_a_parquet_without_a_manifest() {
        let dir = std::env::temp_dir().join(format!("clob-nomanifest-{}", uuid::Uuid::new_v4()));
        let path = seal_one(&dir, "segment-a", "trade-a");
        fs::remove_file(manifest_path(&path)).unwrap();
        let _ = fs::remove_file(dir.join("capture-checkpoint.json"));
        let report = reconcile_capture(&dir);
        assert!(report.checkpoint.is_none());
        assert!(report
            .gaps
            .iter()
            .any(|gap| gap.reason == "unconfirmed_segment"));
        assert_eq!(report.confirmed_rows, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn other_providers_do_not_disturb_the_clob_checkpoint() {
        let dir = std::env::temp_dir().join(format!("clob-scope-{}", uuid::Uuid::new_v4()));
        let confirmed = seal_one(&dir, "segment-a", "trade-a");
        let alien = dir.join("v1/provider=polymarket_rtds/dataset=trades");
        fs::create_dir_all(&alien).unwrap();
        fs::write(alien.join("part-alien.parquet"), b"not parquet").unwrap();
        let report = reconcile_capture(&dir);
        assert!(report.manifest_ok, "{:?}", report.gaps);
        assert_eq!(report.confirmed_segments, 1);
        assert!(report
            .gaps
            .iter()
            .all(|gap| !gap.path.contains("polymarket_rtds")));
        assert_eq!(
            report.checkpoint.unwrap().sha256,
            file_sha256(&confirmed).unwrap()
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn walk_count(dir: &Path, pred: impl Fn(&str) -> bool) -> usize {
        let mut files = Vec::new();
        walk(dir, &mut files);
        files
            .iter()
            .filter(|path| {
                pred(
                    path.file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or(""),
                )
            })
            .count()
    }
}
