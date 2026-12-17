//! Catalog of committed Capture V2 parts, expressed as replay segments.
//!
//! The catalog is derived from `<capture>/v2/catalog.jsonl` — the only source of new
//! historical data. Each row names a committed part; the adapter additionally requires
//! the part's `<part>.parquet.seal.json` and the parquet file itself to exist, so a
//! deleted or half-published part is never offered to a replay. Compaction rewrites the
//! catalog (source rows are replaced by their merged output), so a part is listed once.
//!
//! No V1 `catalog/index.json` is read or written: the retired V1 store cannot act as a
//! fallback. Refresh is a rebuild from the published catalog, which makes it idempotent.
//!
//! Market/time attribution of each part comes from a column projection of that part
//! (`condition_id`, `token_id`, `timestamp_received_us`, `event_type`), never from a
//! store-wide scan and never from Parquet payload decoding.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Error of a replay read that finds no recorded segment for its markets and window.
pub const NO_SEGMENTS_MSG: &str =
    "no sealed parquet segments match the selected markets and time window";

use serde::{Deserialize, Serialize};

use super::replay::EventFilter;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Catalog {
    pub generated_at_ms: i64,
    pub indexed: bool,
    pub segments: BTreeMap<String, SegmentEntry>,
    pub markets: BTreeMap<String, MarketEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentEntry {
    pub path: String,
    pub provider: String,
    pub dataset: String,
    /// Seal hash from the segment manifest (never recomputed here).
    pub sha256: String,
    pub rows: u64,
    pub gaps: u64,
    pub status: String,
    pub confirmed: bool,
    pub manifest_ok: bool,
    pub schema: String,
    pub bytes: u64,
    pub modified_ms: i64,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
    pub contributions: Vec<Contribution>,
    /// Set by the integrity check once the on-disk bytes were proven to match `sha256`.
    #[serde(default)]
    pub content_verified: bool,
    #[serde(default)]
    pub verified_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Contribution {
    pub condition_id: String,
    pub token_id: String,
    pub events: u64,
    pub books: u64,
    pub trades: u64,
    pub gaps: u64,
    pub min_ts_ms: Option<i64>,
    pub max_ts_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MarketEntry {
    pub condition_id: String,
    pub events: u64,
    pub segments: u64,
    /// Gap rows that carry this market's condition id (the historical gate).
    pub gaps: u64,
    /// Every gap row sealed into segments that touch this market, including rows the
    /// capture writes without a condition id. Reported, never used to gate a launch.
    #[serde(default)]
    pub manifest_gaps: u64,
    pub min_ts_ms: Option<i64>,
    pub max_ts_ms: Option<i64>,
    pub providers: BTreeSet<String>,
    pub tokens: BTreeMap<String, TokenEntry>,
    pub manifest_ok: bool,
    pub l2_ready: bool,
    pub trades_present: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TokenEntry {
    pub token_id: String,
    pub events: u64,
    pub books: u64,
    pub trades: u64,
    pub gaps: u64,
    pub min_ts_ms: Option<i64>,
    pub max_ts_ms: Option<i64>,
}

/// Whether a catalog segment contributes events for this replay filter.
pub fn segment_entry_matches_filter(segment: &SegmentEntry, filter: &EventFilter) -> bool {
    if !segment.manifest_ok {
        return false;
    }
    // In Capture V2 the source list has already been validated by `v2_source::classify`
    // (V2_ONLY / capture_v2 only) and every V2 row comes from the CLOB socket, so a
    // provider filter would only ever drop V2 parts by name mismatch. Provider filtering
    // stays a V1 concept and is not applied to V2 segments.
    if segment.dataset != "capture_v2"
        && !filter.providers.is_empty()
        && !filter.providers.contains(&segment.provider)
    {
        return false;
    }
    let conditions: BTreeSet<String> = filter.conditions.iter().cloned().collect();
    let all_conditions = conditions.is_empty();
    if segment.contributions.is_empty() {
        // A part the projection could not attribute to any market holds either only
        // condition-less rows (V2 gap rows) or rows this build cannot read. Silently
        // dropping it would hide data from the replay (or hide a damaged file), so it
        // stays in scope under every market filter; the row-level filter still applies.
        return true;
    }
    for contrib in &segment.contributions {
        if !all_conditions && !conditions.contains(&contrib.condition_id) {
            continue;
        }
        if !segment_time_overlaps_filter(filter, contrib.min_ts_ms, contrib.max_ts_ms) {
            continue;
        }
        return true;
    }
    false
}

fn allow_full_capture_tree_walk() -> bool {
    std::env::var("GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK")
        .ok()
        .as_deref()
        == Some("1")
}

/// Sorted Parquet paths for segments that match the filter (catalog-scoped; never walks the whole tree in production replay).
pub fn list_sorted_parquet_paths_for_filter(
    root: &Path,
    filter: &EventFilter,
) -> Result<Vec<PathBuf>, String> {
    let catalog = load_catalog(root);
    if !catalog.indexed || catalog.segments.is_empty() {
        if allow_full_capture_tree_walk() {
            return Ok(crate::historical_backtest::segment_stream::list_sorted_parquet_paths(root));
        }
        return Err(
            "capture catalog is empty or not indexed — refresh the capture catalog before replay"
                .into(),
        );
    }
    let mut paths = Vec::new();
    for segment in catalog.segments.values() {
        if !segment_entry_matches_filter(segment, filter) {
            continue;
        }
        let full = root.join(&segment.path);
        if full.is_file() {
            paths.push(full);
        }
    }
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Err(NO_SEGMENTS_MSG.into());
    }
    Ok(paths)
}

/// Segment content SHAs that would be included for a replay filter (catalog metadata only).
pub fn segment_shas_for_filter(catalog: &Catalog, filter: &EventFilter) -> Vec<String> {
    let mut out = BTreeSet::new();
    for segment in catalog.segments.values() {
        if segment_entry_matches_filter(segment, filter) {
            out.insert(segment.sha256.clone());
        }
    }
    out.into_iter().collect()
}

fn segment_time_overlaps_filter(
    filter: &EventFilter,
    min_ts: Option<i64>,
    max_ts: Option<i64>,
) -> bool {
    let (Some(lo), Some(hi)) = (min_ts, max_ts) else {
        return true;
    };
    if let Some(from) = filter.from_ms {
        if hi < from {
            return false;
        }
    }
    if let Some(to) = filter.to_ms {
        if lo > to {
            return false;
        }
    }
    true
}

/// Summaries of a part's markets, cached per process.
///
/// `load_catalog` runs from many read paths (replay listing, worker, integrity views), so
/// the per-part projection is memoised by `(path, bytes, mtime, sha256)`. A rewritten or
/// compacted part has a new identity and is therefore re-read; a deleted part's entry is
/// dropped so the cache cannot resurrect it.
fn part_summaries(
    parquet: &Path,
    bytes: u64,
    modified_ms: i64,
    sha256: &str,
) -> Vec<capture_v2::replay::PartSummary> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, u64, i64, String);
    type Cache = Mutex<HashMap<Key, Vec<capture_v2::replay::PartSummary>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let key: Key = (
        parquet.to_path_buf(),
        bytes,
        modified_ms,
        sha256.to_string(),
    );
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cache) = cache.lock() {
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
    }
    let summaries = match capture_v2::replay::part_summary(parquet) {
        Ok(summaries) => summaries,
        // A part that cannot be projected is not replayable metadata; it contributes no
        // markets rather than failing the whole catalog refresh.
        Err(_) => Vec::new(),
    };
    if let Ok(mut cache) = cache.lock() {
        cache.retain(|(path, _, _, _), _| path.exists());
        if cache.len() >= 20_000 {
            // Bound the memo: a long-lived worker sees a growing archive, and a dropped
            // entry only costs one projection read on the next catalog build.
            cache.clear();
        }
        cache.insert(key, summaries.clone());
    }
    summaries
}

pub fn load_catalog(root: &Path) -> Catalog {
    // Capture V2 is the only source of new historical data: `<capture>/v2/catalog.jsonl`
    // names committed/sealed parts. The retired V1 `catalog/index.json` is never read.
    let root_is_v2 = capture_v2::catalog::catalog_path(root).is_file();
    let v2 = if root_is_v2 {
        root.to_path_buf()
    } else {
        root.join("v2")
    };
    let entries = match capture_v2::catalog::load(&v2) {
        Ok(entries) => entries,
        Err(_) => return Catalog::default(),
    };
    if entries.is_empty() {
        return Catalog::default();
    }
    let mut segments = BTreeMap::new();
    for entry in entries {
        let parquet = v2.join(&entry.path);
        if !parquet.is_file() {
            // Deleted (reset) or retired source: never offered to a replay.
            continue;
        }
        if !seal_path_for(&parquet).is_file() {
            // A published catalog row without its seal is not replayable.
            continue;
        }
        let meta = fs::metadata(&parquet).ok();
        let bytes = meta.as_ref().map(|meta| meta.len()).unwrap_or(entry.bytes);
        let modified_ms = meta
            .as_ref()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_millis() as i64)
            .unwrap_or(0);
        // Markets come from this part's own rows (projection read, memoised), never from a
        // store-wide scan, so a filter cannot select a part that does not hold the market.
        let summaries = part_summaries(&parquet, bytes, modified_ms, &entry.sha256);
        let contributions: Vec<Contribution> = summaries
            .into_iter()
            .map(|summary| Contribution {
                condition_id: summary.condition_id,
                token_id: summary.token_id,
                events: summary.events,
                books: summary.books,
                trades: summary.trades,
                // `gap` rows carry no condition id in V2 and are excluded above, so a
                // part cannot inflate a market's gap gate here.
                gaps: 0,
                min_ts_ms: summary.min_recv_us.map(|us| us / 1_000),
                max_ts_ms: summary.max_recv_us.map(|us| us / 1_000),
            })
            .collect();
        let data_start_ms = contributions.iter().filter_map(|c| c.min_ts_ms).min();
        let data_end_ms = contributions.iter().filter_map(|c| c.max_ts_ms).max();
        let relative = if root_is_v2 {
            entry.path.clone()
        } else {
            format!("v2/{}", entry.path)
        };
        let segment = SegmentEntry {
            path: relative.clone(),
            provider: "clob".into(),
            dataset: "capture_v2".into(),
            sha256: entry.sha256,
            rows: entry.rows,
            gaps: 0,
            status: "complete".into(),
            confirmed: true,
            manifest_ok: true,
            schema: "capture-v2".into(),
            bytes,
            modified_ms,
            data_start_ms,
            data_end_ms,
            contributions,
            content_verified: false,
            verified_at_ms: None,
        };
        // One segment per published sha/path; compaction replaces the catalog, so a source
        // is never listed next to its merged output.
        segments.insert(relative, segment);
    }
    if segments.is_empty() {
        return Catalog::default();
    }
    let markets = fold(&segments);
    Catalog {
        generated_at_ms: now_ms(),
        indexed: true,
        segments,
        markets,
    }
}

pub fn refresh_catalog(root: &Path) -> Result<Catalog, String> {
    // The V2 catalog is authoritative and idempotent: build from `v2/catalog.jsonl` on every
    // refresh. No V1 index is read or written, so a deleted V1 store cannot be a fallback.
    Ok(load_catalog(root))
}

fn seal_path_for(parquet: &Path) -> PathBuf {
    let mut name = parquet
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_default();
    name.push(".seal.json");
    parquet.with_file_name(name)
}

fn fold(segments: &BTreeMap<String, SegmentEntry>) -> BTreeMap<String, MarketEntry> {
    let mut markets: BTreeMap<String, MarketEntry> = BTreeMap::new();
    for segment in segments.values().filter(|segment| segment.manifest_ok) {
        for item in &segment.contributions {
            if item.condition_id.is_empty() {
                continue;
            }
            let first_for_segment = !markets.contains_key(&item.condition_id);
            let market = markets
                .entry(item.condition_id.clone())
                .or_insert_with(|| MarketEntry {
                    condition_id: item.condition_id.clone(),
                    manifest_ok: true,
                    ..MarketEntry::default()
                });
            if first_for_segment {
                market.segments += 1;
                market.manifest_gaps = market.manifest_gaps.saturating_add(segment.gaps);
            }
            market.events += item.events;
            market.gaps += item.gaps;
            market.providers.insert(segment.provider.clone());
            market.min_ts_ms = min_opt(market.min_ts_ms, item.min_ts_ms);
            market.max_ts_ms = max_opt(market.max_ts_ms, item.max_ts_ms);
            let token = market.tokens.entry(item.token_id.clone()).or_default();
            token.token_id = item.token_id.clone();
            token.events += item.events;
            token.books += item.books;
            token.trades += item.trades;
            token.gaps += item.gaps;
            token.min_ts_ms = min_opt(token.min_ts_ms, item.min_ts_ms);
            token.max_ts_ms = max_opt(token.max_ts_ms, item.max_ts_ms);
        }
    }
    for market in markets.values_mut() {
        let with_books = market
            .tokens
            .values()
            .filter(|token| token.books > 0 && !token.token_id.is_empty())
            .count();
        market.l2_ready = with_books >= 2 && market.gaps == 0;
        market.trades_present = market.tokens.values().any(|token| token.trades > 0);
        market.manifest_ok = true;
    }
    markets
}

fn min_opt(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn max_opt(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture_v2::event::CaptureEvent;
    use capture_v2::store::{Config, Store};

    fn store_cfg(dir: &Path) -> Config {
        let mut cfg = Config::new(dir.join("v2"));
        cfg.shards = 1;
        cfg.target_bytes = 1;
        cfg.row_group_rows = 1;
        cfg.max_age_us = 1;
        cfg
    }

    fn event(id: &str, condition: &str, token: &str, ts_us: i64) -> CaptureEvent {
        let raw = format!(r#"{{"id":"{id}"}}"#);
        let mut event = CaptureEvent::skeleton("test", "book", &raw, ts_us);
        event.event_id = id.into();
        event.condition_id = Some(condition.into());
        event.token_id = Some(token.into());
        event
    }

    fn write_store(root: &Path, events: &[CaptureEvent]) {
        let mut store = Store::open(store_cfg(root)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for event in events {
            store.push(event.clone()).unwrap();
        }
        store.shutdown().unwrap();
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hist-v2-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_v2_session_is_discovered_by_replay() {
        let dir = temp_dir("discover");
        write_store(
            &dir,
            &[
                event("e1", "cond-a", "yes", 1_700_000_000_000_000),
                event("e2", "cond-a", "no", 1_700_000_000_000_001),
            ],
        );
        let catalog = load_catalog(&dir);
        assert!(catalog.indexed);
        assert!(!catalog.segments.is_empty());
        assert!(catalog.markets.contains_key("cond-a"));
        let paths = list_sorted_parquet_paths_for_filter(&dir, &EventFilter::default()).unwrap();
        assert!(!paths.is_empty());
        assert!(paths.iter().all(|path| path.is_file()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_parquet_appears_after_refresh() {
        let dir = temp_dir("new-part");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        let first = refresh_catalog(&dir).unwrap();
        let before = first.segments.len();
        write_store(&dir, &[event("e2", "cond-a", "yes", 1_700_000_000_000_100)]);
        let second = refresh_catalog(&dir).unwrap();
        assert!(
            second.segments.len() > before,
            "a new sealed part must be discovered"
        );
        assert!(second.segments.values().any(|segment| segment.rows > 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsealed_part_is_not_available() {
        let dir = temp_dir("unsealed");
        let mut cfg = store_cfg(&dir);
        cfg.target_bytes = u64::MAX;
        cfg.max_age_us = i64::MAX;
        let mut store = Store::open(cfg).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        store
            .push(event("e1", "cond-a", "yes", 1_700_000_000_000_000))
            .unwrap();
        // No shutdown: the row is buffered/WAL only and not in catalog.jsonl.
        let catalog = load_catalog(&dir);
        assert!(catalog.segments.is_empty());
        assert!(catalog.markets.is_empty());
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compacted_parts_are_not_duplicated() {
        let dir = temp_dir("compact");
        let mut store = Store::open(store_cfg(&dir)).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for n in 0..8 {
            store
                .push(event(
                    &format!("e{n}"),
                    "cond-a",
                    "yes",
                    1_700_000_000_000_000 + n,
                ))
                .unwrap();
        }
        store.shutdown().unwrap();
        let first = refresh_catalog(&dir).unwrap();
        let shas: BTreeSet<String> = first.segments.values().map(|s| s.sha256.clone()).collect();
        assert_eq!(
            shas.len(),
            first.segments.len(),
            "segments must be unique by sha"
        );
        let again = refresh_catalog(&dir).unwrap();
        assert_eq!(
            again.segments.len(),
            first.segments.len(),
            "refresh must not duplicate"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_published_row_without_its_seal_is_not_available() {
        let dir = temp_dir("seal-gone");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        let before = load_catalog(&dir);
        assert!(!before.segments.is_empty());
        for segment in before.segments.values() {
            let parquet = dir.join(&segment.path);
            fs::remove_file(seal_path_for(&parquet)).unwrap();
        }
        let catalog = load_catalog(&dir);
        assert!(
            catalog.segments.is_empty(),
            "a part whose seal is missing must not be replayable"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_market_filter_selects_only_parts_that_hold_the_market() {
        let dir = temp_dir("filter");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        write_store(&dir, &[event("e2", "cond-b", "no", 1_700_000_000_000_100)]);
        let catalog = refresh_catalog(&dir).unwrap();
        // A V2 run may carry a source list; `classify` already refused anything but V2, so
        // the provider filter must not drop V2 parts.
        let paths = list_sorted_parquet_paths_for_filter(
            &dir,
            &EventFilter {
                conditions: vec!["cond-b".into()],
                providers: vec!["V2_ONLY".into()],
                ..EventFilter::default()
            },
        )
        .unwrap();
        assert_eq!(paths.len(), 1, "only the cond-b part may be selected");
        let selected = paths[0]
            .strip_prefix(&dir)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let segment = catalog.segments.get(&selected).expect("selected segment");
        assert_eq!(segment.contributions.len(), 1);
        assert_eq!(segment.contributions[0].condition_id, "cond-b");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_rewrites_the_catalog_without_duplicating_segments() {
        let dir = temp_dir("compact-real");
        let mut cfg = store_cfg(&dir);
        cfg.target_bytes = 1;
        cfg.row_group_rows = 1;
        cfg.max_age_us = 1;
        let base = 1_700_000_000_000_000i64; // a closed window: not near "now"
        let mut store = Store::open(cfg).unwrap();
        store.set_now_us(base);
        for n in 0..6 {
            store
                .push(event(&format!("e{n}"), "cond-a", "yes", base + n))
                .unwrap();
        }
        store.shutdown().unwrap();
        let before = load_catalog(&dir);
        assert!(before.segments.len() >= 4, "need parts to merge");
        let mut store = Store::open(store_cfg(&dir)).unwrap();
        store.set_now_us(base + 10_000_000);
        let report = store.compact_open().unwrap();
        assert!(
            report.output_files >= 1,
            "compaction produced no part: {report:?}"
        );
        store.shutdown().unwrap();

        let after = load_catalog(&dir);
        assert!(!after.segments.is_empty());
        let shas: BTreeSet<String> = after.segments.values().map(|s| s.sha256.clone()).collect();
        assert_eq!(
            shas.len(),
            after.segments.len(),
            "no duplicate segments by sha"
        );
        let mut paths = BTreeSet::new();
        for segment in after.segments.values() {
            assert!(
                dir.join(&segment.path).is_file(),
                "catalog names a missing part: {}",
                segment.path
            );
            assert!(
                paths.insert(segment.path.clone()),
                "duplicate path in catalog"
            );
        }
        // The merged output replaced its sources: none of the pre-compaction rows survive.
        let survived = before
            .segments
            .keys()
            .filter(|path| after.segments.contains_key(*path))
            .count();
        assert_eq!(
            survived, 0,
            "compaction sources must be replaced, not listed twice"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_part_without_market_attribution_stays_in_scope() {
        let dir = temp_dir("unattributed");
        let cfg = store_cfg(&dir);
        let base = 1_700_000_000_000_000i64;
        let mut store = Store::open(cfg).unwrap();
        store.set_now_us(base);
        // A V2 `gap` row carries no condition id, so its part has no market attribution.
        // It must still be selected: dropping the file would hide the gap from replay.
        let mut gap = event("g1", "", "", base);
        gap.event_type = "gap".into();
        gap.condition_id = None;
        gap.token_id = None;
        store.push(gap).unwrap();
        store
            .push(event("e1", "cond-a", "yes", base + 1_000))
            .unwrap();
        store.shutdown().unwrap();

        let paths = list_sorted_parquet_paths_for_filter(
            &dir,
            &EventFilter {
                conditions: vec!["cond-a".into()],
                ..EventFilter::default()
            },
        )
        .unwrap();
        assert_eq!(paths.len(), 2, "both parts must stay in scope");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_is_idempotent() {
        let dir = temp_dir("idempotent");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        let a = refresh_catalog(&dir).unwrap();
        let b = refresh_catalog(&dir).unwrap();
        assert_eq!(a.segments.len(), b.segments.len());
        assert_eq!(a.markets.len(), b.markets.len());
        let keys_a: BTreeSet<&String> = a.segments.keys().collect();
        let keys_b: BTreeSet<&String> = b.segments.keys().collect();
        assert_eq!(keys_a, keys_b);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleted_parts_are_not_offered() {
        let dir = temp_dir("deleted");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        let catalog = refresh_catalog(&dir).unwrap();
        let segment = catalog.segments.values().next().unwrap();
        let parquet = dir.join(&segment.path);
        fs::remove_file(&parquet).unwrap();
        let after = load_catalog(&dir);
        assert!(
            after.segments.is_empty(),
            "a deleted part must not be offered"
        );
        assert!(after.markets.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_catalog_line_does_not_break_discovery() {
        let dir = temp_dir("corrupt");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        let path = dir.join("v2").join("catalog.jsonl");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"broken\":\n");
        fs::write(&path, text).unwrap();
        let catalog = load_catalog(&dir);
        assert!(catalog.indexed);
        assert!(!catalog.segments.is_empty());
        assert!(catalog.markets.contains_key("cond-a"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_v2_sessions_merge() {
        let dir = temp_dir("sessions");
        write_store(&dir, &[event("e1", "cond-a", "yes", 1_700_000_000_000_000)]);
        write_store(&dir, &[event("e2", "cond-b", "no", 1_700_000_000_000_100)]);
        let catalog = refresh_catalog(&dir).unwrap();
        assert!(catalog.markets.contains_key("cond-a"));
        assert!(catalog.markets.contains_key("cond-b"));
        assert!(catalog.segments.len() >= 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
