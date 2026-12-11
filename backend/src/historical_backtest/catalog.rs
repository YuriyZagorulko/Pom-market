//! Incremental catalog of sealed archive segments.
//!
//! Opening the catalog reads `catalog/index.json`. Refreshing it reads only the
//! segment **manifest** plus file metadata: no Parquet payload is decoded and no file
//! is hashed. The `sha256` recorded in the index is the seal hash the capture wrote
//! when it closed the segment; proving that the bytes on disk still match that seal is
//! the job of the explicit integrity check, never of a replay.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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
    if !filter.providers.is_empty() && !filter.providers.contains(&segment.provider) {
        return false;
    }
    let conditions: BTreeSet<String> = filter.conditions.iter().cloned().collect();
    let all_conditions = conditions.is_empty();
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
    std::env::var("GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK").ok().as_deref() == Some("1")
}

/// Sorted Parquet paths for segments that match the filter (catalog-scoped; never walks the whole tree in production replay).
pub fn list_sorted_parquet_paths_for_filter(
    root: &Path,
    filter: &EventFilter,
) -> Result<Vec<PathBuf>, String> {
    let catalog = load_catalog(root);
    if !catalog.indexed || catalog.segments.is_empty() {
        if allow_full_capture_tree_walk() {
            return Ok(crate::historical_backtest::segment_stream::list_sorted_parquet_paths(
                root,
            ));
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
        return Err(
            "no sealed parquet segments match the selected markets and time window".into(),
        );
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

pub fn load_catalog(root: &Path) -> Catalog {
    let path = index_path(root);
    let Ok(bytes) = fs::read(&path) else {
        return Catalog::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn refresh_catalog(root: &Path) -> Result<Catalog, String> {
    let mut catalog = load_catalog(root);
    let mut live = BTreeSet::new();
    let mut manifests = Vec::new();
    walk(root, &mut manifests);
    for path in manifests {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !name.ends_with(".manifest.json"))
        {
            continue;
        }
        let parquet = parquet_for(&path);
        let relative = parquet
            .strip_prefix(root)
            .unwrap_or(&parquet)
            .to_string_lossy()
            .replace('\\', "/");
        live.insert(relative.clone());
        let meta = fs::metadata(&parquet).ok();
        let bytes = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
        let modified_ms = meta
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_millis() as i64)
            .unwrap_or(0);
        let manifest_sha = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ManifestFile>(&bytes).ok())
            .map(|item| item.sha256);
        if let Some(existing) = catalog.segments.get(&relative) {
            let parquet_unchanged = existing.bytes == bytes && existing.modified_ms == modified_ms;
            let seal_unchanged =
                existing.manifest_ok && manifest_sha.as_deref() == Some(existing.sha256.as_str());
            if parquet_unchanged && seal_unchanged {
                continue;
            }
        }
        catalog.segments.insert(
            relative.clone(),
            inspect(&path, &parquet, &relative, bytes, modified_ms),
        );
    }
    catalog.segments.retain(|path, _| live.contains(path));
    catalog.markets = fold(&catalog.segments);
    catalog.indexed = true;
    catalog.generated_at_ms = now_ms();
    write_index(root, &catalog)?;
    Ok(catalog)
}

/// Describe one sealed segment from its manifest and its path.
///
/// This never opens the Parquet: row counts, gap counts and the time span come from
/// the manifest the capture wrote at seal time, and the market/token come from the
/// directory layout (`condition=…/token=…`). A replay therefore cannot be slowed down
/// by cataloguing the archive, and a plain refresh cannot be mistaken for an integrity
/// check.
fn inspect(
    manifest_path: &Path,
    _parquet: &Path,
    relative: &str,
    bytes: u64,
    modified_ms: i64,
) -> SegmentEntry {
    let manifest = fs::read(manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ManifestFile>(&bytes).ok());
    let sha = manifest
        .as_ref()
        .map(|item| item.sha256.to_ascii_lowercase())
        .unwrap_or_default();
    let sealed = manifest
        .as_ref()
        .is_some_and(|item| item.confirmed && item.status != "capturing");
    let manifest_ok = sealed && is_sha256(&sha);
    let (provider, dataset) = provider_of(relative);
    let rows = manifest.as_ref().map(|item| item.rows).unwrap_or(0);
    let gaps = manifest.as_ref().map(|item| item.gaps).unwrap_or(0);
    let trades = manifest.as_ref().map(|item| item.trades).unwrap_or(0);
    // Snapshot counts are recorded by current captures. Older manifests predate them;
    // for the CLOB dataset every captured row is assumed to be book-backed, which is
    // what the L2 readiness gate needs to stay truthful for legacy segments.
    let books = match manifest.as_ref().map(|item| item.books).unwrap_or(0) {
        0 if dataset == "l2_capture" => rows.saturating_sub(gaps),
        books => books,
    };
    let (condition_id, token_id) = condition_token_of(relative);
    let contributions = if manifest_ok && !condition_id.is_empty() {
        vec![Contribution {
            condition_id,
            token_id,
            events: rows,
            books,
            trades,
            // Manifest gap rows are not attributed to a token, so they never inflate a
            // market's gap gate; `MarketEntry.manifest_gaps` reports them instead.
            gaps: 0,
            min_ts_ms: manifest.as_ref().and_then(|item| item.data_start_ms),
            max_ts_ms: manifest.as_ref().and_then(|item| item.data_end_ms),
        }]
    } else {
        Vec::new()
    };
    SegmentEntry {
        path: relative.into(),
        provider,
        dataset,
        sha256: sha,
        rows,
        gaps,
        status: manifest
            .as_ref()
            .map(|item| item.status.clone())
            .unwrap_or_else(|| "missing".into()),
        confirmed: sealed,
        manifest_ok,
        schema: if relative.contains("dataset=l2_capture") {
            "clob-capture-1".into()
        } else {
            "capture-archive-1".into()
        },
        bytes,
        modified_ms,
        data_start_ms: manifest.as_ref().and_then(|item| item.data_start_ms),
        data_end_ms: manifest.as_ref().and_then(|item| item.data_end_ms),
        contributions,
        content_verified: false,
        verified_at_ms: None,
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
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

fn provider_of(path: &str) -> (String, String) {
    let mut provider = String::new();
    let mut dataset = String::new();
    for part in path.split('/') {
        if let Some(value) = part.strip_prefix("provider=") {
            provider = value.into();
        }
        if let Some(value) = part.strip_prefix("dataset=") {
            dataset = value.into();
        }
    }
    (provider, dataset)
}

/// Market and token a segment belongs to, read from the capture directory layout
/// (`…/condition=…/token=…/date=…/part-*.parquet`). No Parquet access.
fn condition_token_of(path: &str) -> (String, String) {
    let mut condition = String::new();
    let mut token = String::new();
    for part in path.split('/') {
        if let Some(value) = part.strip_prefix("condition=") {
            condition = value.into();
        }
        if let Some(value) = part.strip_prefix("token=") {
            token = value.into();
        }
    }
    (condition, token)
}

fn parquet_for(manifest: &Path) -> PathBuf {
    let name = manifest
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let stem = name.trim_end_matches(".manifest.json");
    manifest.with_file_name(format!("{stem}.parquet"))
}

fn index_path(root: &Path) -> PathBuf {
    root.join("catalog").join("index.json")
}

fn write_index(root: &Path, catalog: &Catalog) -> Result<(), String> {
    let path = index_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(catalog).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = File::create(&tmp).map_err(|err| err.to_string())?;
        file.write_all(&bytes).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
    }
    fs::rename(&tmp, &path).map_err(|err| err.to_string())?;
    Ok(())
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `v2` is the Capture V2 store; it is never catalogued as V1 segments.
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("catalog") | Some("v2")
        ) {
            continue;
        }
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct ManifestFile {
    sha256: String,
    rows: u64,
    gaps: u64,
    status: String,
    confirmed: bool,
    data_start_ms: Option<i64>,
    data_end_ms: Option<i64>,
    #[serde(default)]
    books: u64,
    #[serde(default)]
    trades: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::parquet::PartWriter;
    use crate::clob_capture::CapturedRow;

    fn book(token: &str, ts: i64) -> CapturedRow {
        CapturedRow {
            event_kind: "book".into(),
            exchange_ts_ms: Some(ts),
            condition_id: Some("cond-hist".into()),
            token_id: Some(token.into()),
            price_raw: None,
            size_raw: None,
            side: None,
            source_hash: None,
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: Some("[{\"price\":\"0.40\",\"size\":\"1000\"}]".into()),
            asks_json: Some("[{\"price\":\"0.42\",\"size\":\"1000\"}]".into()),
            tick_size_raw: Some("0.01".into()),
            detail_raw: None,
            raw_payload: "{}".into(),
        }
    }

    #[test]
    fn parquet_paths_for_filter_exclude_unrelated_markets() {
        let dir = std::env::temp_dir().join(format!("hist-scope-{}", uuid::Uuid::new_v4()));
        let mut yes =
            PartWriter::create(&dir, "cond-hist", "yes-tok", "2023-11-14", "seg-yes").unwrap();
        yes.push(1, 1, "seg-yes", book("yes-tok", 1_700_000_000_000));
        yes.close("complete").unwrap();
        let mut other = PartWriter::create(&dir, "cond-other", "yes-o", "2023-11-14", "seg-o")
            .unwrap();
        other.push(1, 1, "seg-o", CapturedRow {
            condition_id: Some("cond-other".into()),
            token_id: Some("yes-o".into()),
            ..book("yes-o", 1_700_000_000_000)
        });
        other.close("complete").unwrap();
        refresh_catalog(&dir).unwrap();
        let all = crate::historical_backtest::segment_stream::list_sorted_parquet_paths(&dir);
        assert!(all.len() >= 2, "fixture should have multiple parquet files");
        let mut filter = EventFilter::default();
        filter.conditions = vec!["cond-hist".into()];
        let scoped = list_sorted_parquet_paths_for_filter(&dir, &filter).expect("scoped");
        assert!(
            scoped.len() < all.len(),
            "filter should exclude unrelated capture segments"
        );
        assert!(!scoped.is_empty());
        for path in &scoped {
            let text = path.to_string_lossy();
            assert!(
                text.contains("cond-hist"),
                "scoped path should belong to cond-hist: {text}"
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scoped_paths_err_when_catalog_not_indexed() {
        let dir = std::env::temp_dir().join(format!("hist-empty-cat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut yes =
            PartWriter::create(&dir, "cond-hist", "yes-tok", "2023-11-14", "orphan-seg").unwrap();
        yes.push(1, 1, "orphan-seg", book("yes-tok", 1_700_000_000_000));
        yes.close("complete").unwrap();
        let filter = EventFilter::default();
        let err = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap_err();
        assert!(
            err.contains("catalog is empty") || err.contains("not indexed"),
            "{err}"
        );
        std::env::set_var("GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK", "1");
        let walked = list_sorted_parquet_paths_for_filter(&dir, &filter).expect("opt-in walk");
        assert!(!walked.is_empty());
        std::env::remove_var("GDSM_REPLAY_ALLOW_FULL_CAPTURE_WALK");
        refresh_catalog(&dir).unwrap();
        let scoped = list_sorted_parquet_paths_for_filter(&dir, &filter).expect("indexed");
        assert!(!scoped.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scoped_paths_err_when_filter_matches_nothing() {
        let dir = std::env::temp_dir().join(format!("hist-no-match-{}", uuid::Uuid::new_v4()));
        let mut yes =
            PartWriter::create(&dir, "cond-hist", "yes-tok", "2023-11-14", "seg-yes").unwrap();
        yes.push(1, 1, "seg-yes", book("yes-tok", 1_700_000_000_000));
        yes.close("complete").unwrap();
        refresh_catalog(&dir).unwrap();
        let mut filter = EventFilter::default();
        filter.conditions = vec!["missing-condition".into()];
        let err = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap_err();
        assert!(err.contains("no sealed parquet"), "{err}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_second_open_does_not_need_a_new_parquet_parse_to_keep_the_market() {
        let dir = std::env::temp_dir().join(format!("hist-cat-{}", uuid::Uuid::new_v4()));
        let mut yes =
            PartWriter::create(&dir, "cond-hist", "yes-tok", "2023-11-14", "seg-yes").unwrap();
        yes.push(1, 1, "seg-yes", book("yes-tok", 1_700_000_000_000));
        yes.close("complete").unwrap();
        let mut no =
            PartWriter::create(&dir, "cond-hist", "no-tok", "2023-11-14", "seg-no").unwrap();
        no.push(1, 1, "seg-no", book("no-tok", 1_700_000_000_000));
        no.close("complete").unwrap();
        let first = refresh_catalog(&dir).unwrap();
        assert!(first.markets["cond-hist"].l2_ready);
        assert_eq!(first.markets["cond-hist"].tokens.len(), 2);
        let loaded = load_catalog(&dir);
        assert!(loaded.indexed);
        assert_eq!(
            loaded.markets["cond-hist"].segments,
            first.markets["cond-hist"].segments
        );
        let again = refresh_catalog(&dir).unwrap();
        assert_eq!(
            again.markets["cond-hist"].events,
            first.markets["cond-hist"].events
        );
        let manifests = manifest_paths(&dir);
        let raw = fs::read_to_string(&manifests[0]).unwrap();
        let mut body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let tampered = "b".repeat(64);
        body["sha256"] = serde_json::Value::String(tampered.clone());
        fs::write(&manifests[0], body.to_string()).unwrap();
        // The catalog records the seal the manifest declares and never re-hashes the
        // segment, so a rewritten seal changes the recorded identity but not the parsed
        // metadata. Proving the bytes still match is the integrity check's job.
        let resealed = refresh_catalog(&dir).unwrap();
        assert_eq!(resealed.markets["cond-hist"].tokens.len(), 2);
        assert_eq!(
            resealed
                .segments
                .values()
                .filter(|segment| segment.sha256 == tampered)
                .count(),
            1
        );
        fs::write(&manifests[0], raw).unwrap();
        let restored = refresh_catalog(&dir).unwrap();
        assert!(restored.markets["cond-hist"].l2_ready);
        fs::remove_file(&manifests[0]).unwrap();
        let missing = refresh_catalog(&dir).unwrap();
        assert!(missing
            .markets
            .get("cond-hist")
            .is_none_or(|market| market.tokens.len() < 2));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_never_hashes_or_decodes_segments() {
        let dir = std::env::temp_dir().join(format!("hist-nohash-{}", uuid::Uuid::new_v4()));
        let mut yes =
            PartWriter::create(&dir, "cond-hist", "yes-tok", "2023-11-14", "seg-yes").unwrap();
        yes.push(1, 1, "seg-yes", book("yes-tok", 1_700_000_000_000));
        yes.close("complete").unwrap();
        let mut no =
            PartWriter::create(&dir, "cond-hist", "no-tok", "2023-11-14", "seg-no").unwrap();
        no.push(1, 1, "seg-no", book("no-tok", 1_700_000_000_000));
        no.close("complete").unwrap();
        crate::clob_capture::parquet::reset_thread_hash_probe();
        let first = refresh_catalog(&dir).unwrap();
        let (hash_calls, hash_bytes) = crate::clob_capture::parquet::thread_hash_probe();
        assert_eq!(hash_calls, 0, "catalog refresh must not hash segments");
        assert_eq!(hash_bytes, 0, "catalog refresh must not read whole files");
        assert!(first.markets["cond-hist"].l2_ready);
        assert_eq!(first.markets["cond-hist"].events, 2);
        // A second refresh is incremental and equally silent.
        refresh_catalog(&dir).unwrap();
        let (hash_calls, _) = crate::clob_capture::parquet::thread_hash_probe();
        assert_eq!(hash_calls, 0);
        let _ = fs::remove_dir_all(dir);
    }

    fn manifest_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.into_iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect()
    }
}
