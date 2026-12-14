//! Performance of the replay fast path vs the explicit integrity check.
//!
//! This measures a **synthetic** archive built in a temp directory: no production HDD
//! archive is required, and the numbers must be labelled as synthetic when reported.
//!
//! The comparison is **retired with the V1 archive**: it needs a V1 tape with
//! `<part>.manifest.json` seals, because the integrity walk skips `v2/` and the V1 writer
//! no longer feeds a replay catalog (Capture V2 is the only tape). The test still compiles
//! and documents the measurement; run it only against a legacy V1 copy if one is ever
//! needed for forensic comparison.
//!
//! ```text
//! cargo test --test historical_replay_catalog_perf -- --nocapture --ignored
//! POM_PERF_MARKETS=200 cargo test --test historical_replay_catalog_perf -- --nocapture --ignored
//! ```

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use pommarket::historical_backtest::{
    archive_hash_probe, catalog_validation_probe, load_catalog, refresh_catalog,
    reset_archive_hash_probe, reset_catalog_validation_probe, tape_fingerprint,
    validate_for_replay, write_multi_market_tape, EventFilter, MergedReplayEvents, StreamBudget,
};
use pommarket::historical_data::integrity::{
    scan_archive, IntegrityFileResult, IntegrityProgress, StoredFile,
};
use pommarket::historical_replay::ReplayLimits;

fn markets_count() -> usize {
    std::env::var("POM_PERF_MARKETS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60)
}

fn rss_high_water_bytes() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: u64 = rest
                .trim()
                .trim_end_matches(" kB")
                .trim()
                .parse()
                .unwrap_or(0);
            return kb * 1024;
        }
    }
    0
}

#[test]
#[ignore = "V1 archive comparison retired: the integrity walk skips v2/ and the V1 catalog is gone"]
fn replay_fast_path_is_cheaper_than_a_full_integrity_check() {
    let dir = std::env::temp_dir().join(format!("replay-perf-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let markets = write_multi_market_tape(&dir, markets_count()).unwrap();
    let mut filter = EventFilter::default();
    filter.conditions = markets.iter().map(|m| m.condition_id.clone()).collect();

    let started = Instant::now();
    let catalog = refresh_catalog(&dir).unwrap();
    let index_ms = started.elapsed().as_millis();
    let segment_count = catalog.segments.len() as u64;
    let archive_bytes: u64 = catalog.segments.values().map(|s| s.bytes).sum();

    let started = Instant::now();
    refresh_catalog(&dir).unwrap();
    let incremental_refresh_ms = started.elapsed().as_millis();

    let started = Instant::now();
    let loaded = load_catalog(&dir);
    let index_open_ms = started.elapsed().as_millis();

    reset_archive_hash_probe();
    reset_catalog_validation_probe();
    let started = Instant::now();
    let validation = validate_for_replay(&dir, &loaded, &filter, &markets);
    let validation_ms = started.elapsed().as_millis();
    let (hashes, hashed_bytes) = archive_hash_probe();
    let (footers, _) = catalog_validation_probe();
    assert!(validation.ready, "issues: {:?}", validation.issues);
    assert_eq!(hashes, 0, "catalog validation must not hash the archive");
    assert_eq!(hashed_bytes, 0);
    assert_eq!(footers, validation.scoped_files);

    let paths = validation.paths.clone();
    // Reference cost of the old behaviour: read every scoped segment in full (the old
    // catalog and tape path hashed the file and then decoded it again).
    let started = Instant::now();
    let mut full_read_bytes = 0u64;
    for path in &paths {
        full_read_bytes += std::fs::read(path)
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0);
    }
    let full_read_ms = started.elapsed().as_millis();

    let started = Instant::now();
    let _fingerprint = tape_fingerprint(&paths, &filter);
    let mut merge = MergedReplayEvents::open(
        &dir,
        &filter,
        None,
        StreamBudget::from_limits(&ReplayLimits::default()),
    )
    .unwrap();
    let first_event_after_ms = started.elapsed().as_millis();
    assert!(merge.next().is_some(), "first event must be available");

    let started = Instant::now();
    let mut batches: Vec<IntegrityFileResult> = Vec::new();
    let outcome = scan_archive(
        &dir,
        &HashMap::new(),
        &BTreeSet::new(),
        &|| false,
        &mut |_progress: IntegrityProgress| {},
        &mut |batch: Vec<IntegrityFileResult>| batches.extend(batch),
    );
    let integrity_ms = started.elapsed().as_millis();
    assert_eq!(outcome.progress.files_checked, segment_count);
    assert_eq!(outcome.files_ok, segment_count);

    let stored: HashMap<String, StoredFile> = batches
        .into_iter()
        .map(|row| {
            (
                row.path,
                StoredFile {
                    bytes: row.bytes,
                    modified_ms: row.modified_ms,
                    status: row.status,
                    sha256: row.sha256,
                },
            )
        })
        .collect();
    let started = Instant::now();
    let rescan = scan_archive(
        &dir,
        &stored,
        &BTreeSet::new(),
        &|| false,
        &mut |_progress: IntegrityProgress| {},
        &mut |_batch: Vec<IntegrityFileResult>| {},
    );
    let integrity_rescan_ms = started.elapsed().as_millis();
    assert_eq!(rescan.progress.files_reused, segment_count);
    assert_eq!(rescan.progress.bytes_checked, 0);

    println!(
        "synthetic archive: {segment_count} segments, {archive_bytes} bytes\n\
         refresh_catalog (first index): {index_ms} ms\n\
         refresh_catalog (incremental): {incremental_refresh_ms} ms\n\
         load_catalog (index open): {index_open_ms} ms\n\
         catalog validation: {validation_ms} ms, {} files, {} bytes, 0 hashed\n\
         reference (old path: read every scoped segment in full): {full_read_ms} ms for {full_read_bytes} bytes\n\
         replay prep to first event: {first_event_after_ms} ms\n\
         integrity check (all files hashed): {integrity_ms} ms\n\
         integrity check (unchanged, reused): {integrity_rescan_ms} ms\n\
         peak RSS: {} MiB",
        validation.scoped_files,
        validation.scoped_bytes,
        rss_high_water_bytes() / (1024 * 1024),
    );

    let _ = std::fs::remove_dir_all(dir);
}
