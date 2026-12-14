//! Replay-scoped catalog validation.
//!
//! This is the *fast* check that runs on every replay and only touches the segments the
//! run actually needs. It answers: is the archive mounted, is the index usable, does the
//! selected market/token/window exist, and can every scoped file be opened as Parquet
//! with the columns a replay needs?
//!
//! It deliberately does **not** hash segments, decode row data, walk the rest of the
//! archive, or load events. Proving that the bytes still match their seal is the
//! separate, explicit integrity check (`historical_data::integrity`).

use std::fs::File;
use std::path::{Path, PathBuf};
use std::cell::Cell;
use std::time::Instant;

use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

use super::catalog::{segment_entry_matches_filter, Catalog, SegmentEntry};
use super::execute::MarketSpec;
use super::replay::{parquet_segment_format, EventFilter, ParquetSegmentFormat};
use crate::historical_data::integrity::ScopedFileMeta;

// The probe counters are **per thread**. `validate_for_replay` runs entirely on the calling
// thread, and a unit test must be able to assert "this validation opened exactly N
// footers" while other tests validate in parallel. Process-global counters made that
// assertion racy (parallel validations inflated the count and the scope test failed
// intermittently). Same pattern as the merge reader/heap counters (82aa900).
thread_local! {
    static FOOTER_OPENS: Cell<u64> = const { Cell::new(0) };
    static VALIDATIONS: Cell<u64> = const { Cell::new(0) };
}

fn bump(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    counter.with(|n| n.set(n.get() + 1));
}

/// `(scoped parquet footers opened, validations run)` on the current thread.
pub fn catalog_validation_probe() -> (u64, u64) {
    (FOOTER_OPENS.with(Cell::get), VALIDATIONS.with(Cell::get))
}

/// Reset the current thread's probe counters.
pub fn reset_catalog_validation_probe() {
    FOOTER_OPENS.with(|n| n.set(0));
    VALIDATIONS.with(|n| n.set(0));
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogIssue {
    pub path: String,
    pub market: String,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub problem: String,
    pub fatal: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CatalogValidation {
    pub ready: bool,
    pub directory: String,
    pub hdd_available: bool,
    pub catalog_indexed: bool,
    pub catalog_generated_at_ms: i64,
    pub markets_requested: u64,
    pub markets_present: u64,
    pub markets_missing: Vec<String>,
    pub tokens_missing: Vec<String>,
    pub scoped_files: u64,
    pub checked_files: u64,
    pub scoped_bytes: u64,
    pub manifest_gaps: u64,
    pub issues: Vec<CatalogIssue>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
    pub paths: Vec<PathBuf>,
    /// Relative path + observed size/mtime for every scoped segment (used by the
    /// integrity gate; a stat, never a content read).
    pub scoped_meta: Vec<ScopedFileMeta>,
}

impl CatalogValidation {
    pub fn failure_summary(&self) -> String {
        let fatal: Vec<String> = self
            .issues
            .iter()
            .filter(|issue| issue.fatal)
            .map(|issue| issue.problem.clone())
            .collect();
        if fatal.is_empty() {
            return "catalog validation failed".into();
        }
        let shown: Vec<String> = fatal.iter().take(5).cloned().collect();
        if fatal.len() > shown.len() {
            format!("{} (+{} more)", shown.join("; "), fatal.len() - shown.len())
        } else {
            shown.join("; ")
        }
    }

    pub fn warning_count(&self) -> u64 {
        self.warnings.len() as u64 + self.issues.iter().filter(|issue| !issue.fatal).count() as u64
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ready": self.ready,
            "directory": self.directory,
            "hdd_available": self.hdd_available,
            "catalog_indexed": self.catalog_indexed,
            "catalog_generated_at_ms": self.catalog_generated_at_ms,
            "markets_requested": self.markets_requested,
            "markets_present": self.markets_present,
            "markets_missing": self.markets_missing,
            "tokens_missing": self.tokens_missing,
            "scoped_files": self.scoped_files,
            "checked_files": self.checked_files,
            "scoped_bytes": self.scoped_bytes,
            "manifest_gaps": self.manifest_gaps,
            "elapsed_ms": self.elapsed_ms,
            "warnings": self.warnings,
            "issues": self
                .issues
                .iter()
                .map(|issue| serde_json::json!({
                    "path": issue.path,
                    "market": issue.market,
                    "from_ms": issue.from_ms,
                    "to_ms": issue.to_ms,
                    "problem": issue.problem,
                    "fatal": issue.fatal,
                }))
                .collect::<Vec<_>>(),
        })
    }
}

fn required_columns(format: ParquetSegmentFormat) -> &'static [&'static str] {
    match format {
        ParquetSegmentFormat::Clob => &[
            "receive_ordinal",
            "exchange_ts_ms",
            "received_at_us",
            "event_kind",
            "condition_id",
            "token_id",
            "schema_version",
        ],
        ParquetSegmentFormat::Archive => &[
            "receive_ordinal",
            "source_ts_ms",
            "event_kind",
            "condition_id",
            "token_id",
            "normalized_json",
            "schema_version",
        ],
        // A Capture V2 part must carry the ingest sequence, the market and the payload the
        // replay decoder converts; anything less is not replayable.
        ParquetSegmentFormat::CaptureV2 => &[
            "event_id",
            "event_type",
            "condition_id",
            "token_id",
            "timestamp_received_us",
            "ingest_seq",
            "raw_payload",
        ],
    }
}

/// Validate the catalog scope of one replay. `filter` selects the segments; `markets`
/// are the markets the run asked for (used to report missing markets and tokens).
pub fn validate_for_replay(
    root: &Path,
    catalog: &Catalog,
    filter: &EventFilter,
    markets: &[MarketSpec],
) -> CatalogValidation {
    validate_for_replay_with_progress(root, catalog, filter, markets, &|_, _| {}, &|| false, true)
}

/// Scope-only validation for a resumed batch: mounts, index, markets and file
/// existence are checked again, but Parquet headers are not re-read on every tick.
pub fn validate_scope_paths(
    root: &Path,
    catalog: &Catalog,
    filter: &EventFilter,
    markets: &[MarketSpec],
) -> CatalogValidation {
    validate_for_replay_with_progress(root, catalog, filter, markets, &|_, _| {}, &|| false, false)
}

pub fn validate_for_replay_with_progress(
    root: &Path,
    catalog: &Catalog,
    filter: &EventFilter,
    markets: &[MarketSpec],
    on_progress: &dyn Fn(u64, u64),
    cancelled: &dyn Fn() -> bool,
    check_parquet_headers: bool,
) -> CatalogValidation {
    let started = Instant::now();
    let mut out = CatalogValidation {
        directory: root.display().to_string(),
        catalog_indexed: catalog.indexed,
        catalog_generated_at_ms: catalog.generated_at_ms,
        markets_requested: markets.len() as u64,
        ..CatalogValidation::default()
    };
    bump(&VALIDATIONS);

    // 1. Archive directory / HDD mount.
    if let Err(err) = std::fs::read_dir(root) {
        out.issues.push(CatalogIssue {
            problem: format!(
                "capture archive directory {} is not readable ({err}) — the HDD may not be mounted",
                root.display()
            ),
            fatal: true,
            ..CatalogIssue::default()
        });
        out.elapsed_ms = started.elapsed().as_millis() as u64;
        return out;
    }
    out.hdd_available = true;

    // 2. Index presence and metadata.
    if !catalog.indexed || catalog.segments.is_empty() {
        out.issues.push(CatalogIssue {
            problem:
                "capture catalog is empty or not indexed — refresh the capture catalog before replay"
                    .into(),
            fatal: true,
            ..CatalogIssue::default()
        });
        out.elapsed_ms = started.elapsed().as_millis() as u64;
        return out;
    }
    if catalog.generated_at_ms <= 0 {
        out.warnings
            .push("catalog index has no generation timestamp".into());
    }

    // 3. Requested markets and tokens.
    for market in markets {
        let Some(entry) = catalog.markets.get(&market.condition_id) else {
            out.markets_missing.push(market.condition_id.clone());
            continue;
        };
        out.markets_present += 1;
        for token in [&market.yes_token, &market.no_token] {
            if entry.tokens.get(token).is_none() {
                out.tokens_missing
                    .push(format!("{}:{}", market.condition_id, token));
            }
        }
    }
    for market in &out.markets_missing {
        out.issues.push(CatalogIssue {
            market: market.clone(),
            from_ms: filter.from_ms,
            to_ms: filter.to_ms,
            problem: format!("{market} is not in the catalog"),
            fatal: true,
            ..CatalogIssue::default()
        });
    }

    // 4. Scoped files: existence, Parquet readability, schema, time range.
    let mut scoped: Vec<(PathBuf, &SegmentEntry)> = Vec::new();
    for segment in catalog.segments.values() {
        if !segment_entry_matches_filter(segment, filter) {
            continue;
        }
        let full = root.join(&segment.path);
        if !full.is_file() {
            out.issues.push(CatalogIssue {
                path: segment.path.clone(),
                market: segment
                    .contributions
                    .first()
                    .map(|contribution| contribution.condition_id.clone())
                    .unwrap_or_default(),
                from_ms: segment.data_start_ms,
                to_ms: segment.data_end_ms,
                problem: format!("catalogued segment {} is missing on disk", segment.path),
                fatal: true,
            });
            continue;
        }
        scoped.push((full, segment));
    }
    out.scoped_files = scoped.len() as u64;
    let total = out.scoped_files;
    if scoped.is_empty() {
        out.issues.push(CatalogIssue {
            path: String::new(),
            market: markets
                .first()
                .map(|market| market.condition_id.clone())
                .unwrap_or_default(),
            from_ms: filter.from_ms,
            to_ms: filter.to_ms,
            problem: "no sealed parquet segments match the selected markets and time window".into(),
            fatal: true,
        });
        out.elapsed_ms = started.elapsed().as_millis() as u64;
        return out;
    }

    let mut reported_time_range = false;
    for (full, segment) in &scoped {
        if cancelled() {
            out.issues.push(CatalogIssue {
                path: segment.path.clone(),
                market: segment
                    .contributions
                    .first()
                    .map(|contribution| contribution.condition_id.clone())
                    .unwrap_or_default(),
                from_ms: filter.from_ms,
                to_ms: filter.to_ms,
                problem: "catalog validation cancelled".into(),
                fatal: true,
            });
            out.elapsed_ms = started.elapsed().as_millis() as u64;
            return out;
        }
        out.scoped_bytes = out.scoped_bytes.saturating_add(segment.bytes);
        out.manifest_gaps = out.manifest_gaps.saturating_add(segment.gaps);
        let market = segment
            .contributions
            .first()
            .map(|contribution| contribution.condition_id.clone())
            .unwrap_or_default();
        let issue = |problem: String, fatal: bool| CatalogIssue {
            path: segment.path.clone(),
            market: market.clone(),
            from_ms: segment.data_start_ms,
            to_ms: segment.data_end_ms,
            problem,
            fatal,
        };

        if let (Some(min), Some(max)) = (segment.data_start_ms, segment.data_end_ms) {
            if min > max && !reported_time_range {
                reported_time_range = true;
                out.issues.push(issue(
                    format!(
                        "segment {} has an inverted time range ({min} > {max})",
                        segment.path
                    ),
                    true,
                ));
            }
        }
        if !segment.manifest_ok {
            out.issues.push(issue(
                format!(
                    "segment {} has no sealed manifest (status {})",
                    segment.path, segment.status
                ),
                false,
            ));
        }
        if let Ok(meta) = std::fs::metadata(full) {
            let bytes = meta.len();
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|time| time.as_millis() as i64)
                .unwrap_or(0);
            out.scoped_meta.push(ScopedFileMeta {
                path: segment.path.clone(),
                bytes,
                modified_ms,
            });
            if bytes != segment.bytes || modified_ms != segment.modified_ms {
                out.issues.push(issue(
                    format!(
                        "segment {} changed since the catalog index (size {bytes} vs {}, mtime {modified_ms} vs {}); replay does not re-hash it — run Check data integrity",
                        segment.path, segment.bytes, segment.modified_ms
                    ),
                    false,
                ));
            }
        } else {
            out.scoped_meta.push(ScopedFileMeta {
                path: segment.path.clone(),
                bytes: segment.bytes,
                modified_ms: segment.modified_ms,
            });
        }

        if !check_parquet_headers {
            out.checked_files += 1;
            on_progress(out.checked_files, total);
            continue;
        }
        let Ok(file) = File::open(full) else {
            out.issues
                .push(issue(format!("cannot open segment {}", segment.path), true));
            out.checked_files += 1;
            on_progress(out.checked_files, total);
            continue;
        };
        match ParquetRecordBatchReaderBuilder::try_new(file) {
            Ok(builder) => {
                bump(&FOOTER_OPENS);
                let schema = builder.schema().clone();
                let format = parquet_segment_format(schema.as_ref());
                let missing: Vec<&str> = required_columns(format)
                    .iter()
                    .copied()
                    .filter(|name| schema.field_with_name(name).is_err())
                    .collect();
                if !missing.is_empty() {
                    out.issues.push(issue(
                        format!(
                            "segment {} schema is not replayable (missing {})",
                            segment.path,
                            missing.join(", ")
                        ),
                        true,
                    ));
                }
                let rows = builder.metadata().file_metadata().num_rows();
                if segment.rows > 0 && rows as u64 != segment.rows {
                    out.issues.push(issue(
                        format!(
                            "segment {} row count {rows} differs from its manifest ({})",
                            segment.path, segment.rows
                        ),
                        false,
                    ));
                }
            }
            Err(err) => {
                out.issues.push(issue(
                    format!("segment {} is not readable as parquet: {err}", segment.path),
                    true,
                ));
            }
        }
        out.checked_files += 1;
        on_progress(out.checked_files, total);
    }

    let mut paths: Vec<PathBuf> = scoped.iter().map(|(full, _)| full.clone()).collect();
    paths.sort();
    paths.dedup();
    out.paths = paths;
    out.ready = out.issues.iter().all(|issue| !issue.fatal);
    out.elapsed_ms = started.elapsed().as_millis() as u64;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::parquet::{reset_thread_hash_probe, thread_hash_probe};
    use crate::historical_backtest::{refresh_catalog, write_synthetic_v2_tape};

    fn market() -> MarketSpec {
        MarketSpec {
            condition_id: "cond-hist".into(),
            yes_token: "yes-tok".into(),
            no_token: "no-tok".into(),
            title: "synthetic".into(),
            event_group: "cond-hist".into(),
            end_ts: 1_900_000_000,
            tags: vec![],
        }
    }

    fn filter() -> EventFilter {
        let mut filter = EventFilter::default();
        filter.conditions = vec!["cond-hist".into()];
        filter
    }

    #[test]
    fn validation_passes_on_a_scoped_catalog_and_never_hashes() {
        let dir = std::env::temp_dir().join(format!("catval-ok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_v2_tape(&dir).unwrap();
        let catalog = refresh_catalog(&dir).unwrap();
        reset_thread_hash_probe();
        let report = validate_for_replay(&dir, &catalog, &filter(), &[market()]);
        let (hash_calls, hash_bytes) = thread_hash_probe();
        assert_eq!(hash_calls, 0, "catalog validation must not hash segments");
        assert_eq!(
            hash_bytes, 0,
            "catalog validation must not read whole files"
        );
        assert!(report.ready, "issues: {:?}", report.issues);
        assert_eq!(report.checked_files, report.scoped_files);
        assert!(report.scoped_files >= 2);
        assert!(report.markets_missing.is_empty());
        assert!(report.tokens_missing.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn validation_ignores_segments_outside_the_requested_market() {
        let dir = std::env::temp_dir().join(format!("catval-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::historical_backtest::write_synthetic_v2_tape(&dir).unwrap();
        // A second market in the same store: its parts must never be opened for a
        // replay scoped to `cond-hist`.
        let root = capture_v2::service::v2_dir(&dir);
        let mut store = capture_v2::Store::open(capture_v2::Config::new(&root)).unwrap();
        store.set_now_us(1_700_000_001_000_000);
        let mut other = capture_v2::event::CaptureEvent::skeleton(
            "test",
            "book",
            r#"{"i":"other"}"#,
            1_700_000_001_000_000,
        );
        other.event_id = "other-1".into();
        other.condition_id = Some("cond-other".into());
        other.token_id = Some("other-tok".into());
        other.bids_json = Some(r#"[{"price":"0.40","size":"1000"}]"#.into());
        other.asks_json = Some(r#"[{"price":"0.42","size":"1000"}]"#.into());
        other.tick_size = Some("0.01".into());
        store.push(other).unwrap();
        store.shutdown().unwrap();

        let catalog = refresh_catalog(&dir).unwrap();
        assert!(
            catalog.markets.contains_key("cond-other"),
            "fixture must hold the unrelated market"
        );
        reset_catalog_validation_probe();
        let report = validate_for_replay(&dir, &catalog, &filter(), &[market()]);
        let (opens, _) = catalog_validation_probe();
        assert_eq!(
            opens, report.scoped_files,
            "only scoped segments may be opened"
        );
        assert!(report.ready, "issues: {:?}", report.issues);
        assert!(
            report.scoped_files < catalog.segments.len() as u64,
            "the unrelated market's parts must stay out of scope ({} of {})",
            report.scoped_files,
            catalog.segments.len()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_segment_is_fatal_with_market_and_window() {
        let dir = std::env::temp_dir().join(format!("catval-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_v2_tape(&dir).unwrap();
        let catalog = refresh_catalog(&dir).unwrap();
        let victim = catalog.segments.keys().next().cloned().unwrap();
        std::fs::remove_file(dir.join(&victim)).unwrap();
        let report = validate_for_replay(&dir, &catalog, &filter(), &[market()]);
        assert!(!report.ready);
        let fatal: Vec<&CatalogIssue> = report.issues.iter().filter(|i| i.fatal).collect();
        assert!(
            fatal
                .iter()
                .any(|issue| issue.problem.contains("missing on disk")),
            "issues: {:?}",
            report.issues
        );
        assert!(fatal.iter().any(|issue| issue.market == "cond-hist"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_segment_is_reported_as_fatal() {
        let dir = std::env::temp_dir().join(format!("catval-corrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_v2_tape(&dir).unwrap();
        let catalog = refresh_catalog(&dir).unwrap();
        let victim = catalog.segments.keys().next().cloned().unwrap();
        std::fs::write(dir.join(&victim), b"not a parquet file").unwrap();
        let report = validate_for_replay(&dir, &catalog, &filter(), &[market()]);
        assert!(!report.ready);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.problem.contains("not readable as parquet")),
            "issues: {:?}",
            report.issues
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unavailable_directory_is_reported() {
        let dir = std::env::temp_dir().join(format!("catval-gone-{}", uuid::Uuid::new_v4()));
        let report = validate_for_replay(&dir, &Catalog::default(), &filter(), &[market()]);
        assert!(!report.ready);
        assert!(!report.hdd_available);
        assert!(report.failure_summary().contains("not readable"));
    }

    #[test]
    fn missing_market_is_reported() {
        let dir = std::env::temp_dir().join(format!("catval-nomarket-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_v2_tape(&dir).unwrap();
        let catalog = refresh_catalog(&dir).unwrap();
        let mut market = market();
        market.condition_id = "cond-absent".into();
        let report = validate_for_replay(&dir, &catalog, &filter(), &[market]);
        assert!(!report.ready);
        assert_eq!(report.markets_missing, vec!["cond-absent".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
