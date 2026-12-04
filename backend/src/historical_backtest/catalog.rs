//! Incremental catalog of sealed archive segments.
//! Opening the catalog reads `catalog/index.json`. Parquet is hashed again when
//! its size or modification time changes, or when the manifest SHA256 no longer
//! matches the indexed seal. Checkpoints are not written.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use super::replay::{load_events, EventFilter, ReplayKind};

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
    pub gaps: u64,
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

fn inspect(
    manifest_path: &Path,
    parquet: &Path,
    relative: &str,
    bytes: u64,
    modified_ms: i64,
) -> SegmentEntry {
    let manifest = fs::read(manifest_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ManifestFile>(&bytes).ok());
    let sha = crate::clob_capture::parquet::file_sha256(parquet).unwrap_or_default();
    let (provider, dataset) = provider_of(relative);
    let confirmed = manifest
        .as_ref()
        .is_some_and(|item| item.confirmed && item.status != "capturing");
    let manifest_ok = manifest
        .as_ref()
        .is_some_and(|item| item.sha256 == sha && confirmed);
    let events = if manifest_ok {
        load_events(parquet.parent().unwrap_or(parquet), &EventFilter::default())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut grouped: BTreeMap<(String, String), Contribution> = BTreeMap::new();
    for event in &events {
        if !event.segment_sha.is_empty() && event.segment_sha != sha {
            continue;
        }
        let entry = grouped
            .entry((event.condition_id.clone(), event.token_id.clone()))
            .or_insert(Contribution {
                condition_id: event.condition_id.clone(),
                token_id: event.token_id.clone(),
                events: 0,
                books: 0,
                trades: 0,
                gaps: 0,
                min_ts_ms: None,
                max_ts_ms: None,
            });
        entry.events += 1;
        match &event.kind {
            ReplayKind::Book { .. } | ReplayKind::Level { .. } => entry.books += 1,
            ReplayKind::Trade { .. } => entry.trades += 1,
            ReplayKind::Gap { .. } => entry.gaps += 1,
        }
        entry.min_ts_ms = Some(
            entry
                .min_ts_ms
                .map(|ts| ts.min(event.ts_ms))
                .unwrap_or(event.ts_ms),
        );
        entry.max_ts_ms = Some(
            entry
                .max_ts_ms
                .map(|ts| ts.max(event.ts_ms))
                .unwrap_or(event.ts_ms),
        );
    }
    SegmentEntry {
        path: relative.into(),
        provider,
        dataset,
        sha256: sha,
        rows: manifest
            .as_ref()
            .map(|item| item.rows)
            .unwrap_or(events.len() as u64),
        gaps: manifest.as_ref().map(|item| item.gaps).unwrap_or(0),
        status: manifest
            .as_ref()
            .map(|item| item.status.clone())
            .unwrap_or_else(|| "missing".into()),
        confirmed,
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
        contributions: grouped.into_values().collect(),
    }
}

fn fold(segments: &BTreeMap<String, SegmentEntry>) -> BTreeMap<String, MarketEntry> {
    let mut markets: BTreeMap<String, MarketEntry> = BTreeMap::new();
    for segment in segments.values().filter(|segment| segment.manifest_ok) {
        let mut seen = BTreeSet::new();
        for item in &segment.contributions {
            if item.condition_id.is_empty() {
                continue;
            }
            let market = markets
                .entry(item.condition_id.clone())
                .or_insert_with(|| MarketEntry {
                    condition_id: item.condition_id.clone(),
                    manifest_ok: true,
                    ..MarketEntry::default()
                });
            if seen.insert(item.condition_id.clone()) {
                market.segments += 1;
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
        if path.file_name().and_then(|name| name.to_str()) == Some("catalog") {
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
        body["sha256"] = serde_json::Value::String("b".repeat(64));
        fs::write(&manifests[0], body.to_string()).unwrap();
        let broken = refresh_catalog(&dir).unwrap();
        assert!(broken
            .markets
            .get("cond-hist")
            .is_none_or(|market| !market.l2_ready));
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

    fn manifest_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.into_iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect()
    }
}
