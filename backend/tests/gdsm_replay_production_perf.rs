//! Production-scale Historical Replay measurement against a **real** capture archive.
//!
//! Nothing here is synthetic: it reads the capture directory named by
//! `POM_REPLAY_PERF_DIR` (a copy of the dev capture volume). The test self-skips with an
//! explicit message when the directory is absent, so it can never be mistaken for a
//! synthetic benchmark.
//!
//! ```text
//! POM_REPLAY_PERF_DIR=/path/to/capture \
//!   cargo test --test gdsm_replay_production_perf -- --ignored --nocapture
//! ```

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pommarket::historical_backtest::{
    list_sorted_parquet_paths_for_filter, load_catalog, refresh_catalog, run_gdsm_streaming,
    scan_tape_metrics, tape_fingerprint, EventFilter, FallibleMerge, FanInPrepSnapshot,
    MergedReplayEvents, Resume, StreamBudget,
};
use pommarket::historical_replay::ReplayLimits;
use rust_decimal::Decimal;
use std::str::FromStr;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn rss_bytes() -> u64 {
    let Ok(raw) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    raw.split_whitespace()
        .nth(1)
        .and_then(|pages| pages.parse::<u64>().ok())
        .map(|pages| pages * 4096)
        .unwrap_or(0)
}

#[allow(dead_code)]
fn dir_bytes(dir: &std::path::Path) -> u64 {
    let Ok(read) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in read.flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => total = total.saturating_add(dir_bytes(&path)),
            Ok(meta) => total = total.saturating_add(meta.len()),
            Err(_) => {}
        }
    }
    total
}

struct RssSampler {
    peak: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RssSampler {
    fn start() -> Self {
        let peak = Arc::new(AtomicU64::new(rss_bytes()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_peak = peak.clone();
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                let current = rss_bytes();
                let mut observed = thread_peak.load(Ordering::Relaxed);
                while current > observed {
                    match thread_peak.compare_exchange_weak(
                        observed,
                        current,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(next) => observed = next,
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            peak,
            stop,
            handle: Some(handle),
        }
    }

    fn peak_mb(&self) -> f64 {
        self.peak.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0)
    }

    fn stop(&mut self) -> f64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.peak_mb()
    }
}

#[test]
#[ignore = "requires POM_REPLAY_PERF_DIR pointing at a real capture archive"]
fn production_scale_replay_measurement() {
    let Ok(dir) = std::env::var("POM_REPLAY_PERF_DIR") else {
        println!(
            "SKIPPED: POM_REPLAY_PERF_DIR is not set — no real capture archive to measure.\n\
             This is NOT a synthetic benchmark; nothing was measured."
        );
        return;
    };
    let dir = PathBuf::from(dir);
    assert!(
        dir.is_dir(),
        "POM_REPLAY_PERF_DIR is not a directory: {dir:?}"
    );
    let want_markets = env_usize("POM_REPLAY_PERF_MARKETS", 30);
    let batch_steps = env_usize("POM_REPLAY_PERF_BATCH", 120);
    let budget = Duration::from_secs(env_usize("POM_REPLAY_PERF_BUDGET_SECS", 600) as u64);

    // ---- dataset discovery + catalog build -----------------------------------------
    // Capture V2 is the only tape: the published catalog is `<capture>/v2/catalog.jsonl`.
    let catalog_present = dir.join("v2").join("catalog.jsonl").is_file();
    let started = Instant::now();
    if !catalog_present {
        refresh_catalog(&dir).expect("refresh catalog over the real archive");
    }
    let refresh_secs = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let catalog = load_catalog(&dir);
    let catalog_load_secs = started.elapsed().as_secs_f64();
    let total_segments = catalog.segments.len();
    let total_markets = catalog.markets.len();
    println!("catalog: indexed={} segments={total_segments} markets={total_markets} refresh={refresh_secs:.3}s load={catalog_load_secs:.4}s", catalog.indexed);

    let mut markets: Vec<_> = catalog.markets.values().cloned().collect();
    markets.sort_by(|a, b| {
        b.events
            .cmp(&a.events)
            .then(a.condition_id.cmp(&b.condition_id))
    });
    let selected: Vec<_> = markets.iter().take(want_markets).cloned().collect();
    let selected_events: u64 = selected.iter().map(|row| row.events).sum();
    let selected_segments: u64 = selected.iter().map(|row| row.segments).sum();
    println!(
        "selected: {} markets, catalog events={selected_events}, catalog segments={selected_segments}",
        selected.len()
    );

    // ---- discovery (path listing for the filter) -----------------------------------
    let mut filter = EventFilter::default();
    filter.conditions = selected
        .iter()
        .map(|row| row.condition_id.clone())
        .collect();
    let started = Instant::now();
    let paths = list_sorted_parquet_paths_for_filter(&dir, &filter).expect("list paths");
    let discovery_secs = started.elapsed().as_secs_f64();
    let tape_fp = tape_fingerprint(&paths, &filter);
    println!(
        "discovery: {} parquet paths in {discovery_secs:.3}s (fingerprint {}…)",
        paths.len(),
        &tape_fp[..12.min(tape_fp.len())]
    );

    let limits = ReplayLimits::default();
    let budget_stream = StreamBudget::from_limits(&limits);
    let fan_in_needed = paths.len() > budget_stream.max_merge_fan_in;
    println!(
        "merge: fan_in={} (max {}), temp disk limit {:.1} GiB",
        fan_in_needed,
        budget_stream.max_merge_fan_in,
        limits.max_merge_temp_disk_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    );

    // ---- catalog validation -------------------------------------------------------
    // The default production path never scans the tape (catalog-first). The opt-in full
    // scan is measured only when explicitly requested with POM_REPLAY_PERF_FULL_SCAN=1.
    let full_scan_enabled = std::env::var("POM_REPLAY_PERF_FULL_SCAN").ok().as_deref() == Some("1");
    let (metrics, full_scan_secs) = if full_scan_enabled {
        let started = Instant::now();
        let metrics = scan_tape_metrics(&dir, &filter, None, budget_stream.clone())
            .expect("tape metrics scan");
        let secs = started.elapsed().as_secs_f64();
        println!(
            "full tape scan (opt-in): events={} seconds={} chunks={} gaps={} in {secs:.2}s",
            metrics.events_total, metrics.seconds_total, metrics.chunks_total, metrics.gaps_seen
        );
        (metrics, Some(secs))
    } else {
        let metrics = pommarket::historical_backtest::TapeScanMetrics {
            events_total: selected_events,
            seconds_total: 0,
            chunks_total: paths.len() as u64,
            gaps_seen: 0,
        };
        println!("full tape scan: not measured (opt-in; default path is catalog-first)");
        (metrics, None)
    };

    // ---- dataset preparation (fan-in) ----------------------------------------------
    let mut sampler = RssSampler::start();
    let prep_started = Instant::now();
    let observed: Arc<std::sync::Mutex<(Option<Duration>, Option<FanInPrepSnapshot>)>> =
        Arc::new(std::sync::Mutex::new((None, None)));
    let mut merge = {
        let prep_observer = observed.clone();
        let mut listener = Some(Box::new(move |snap: FanInPrepSnapshot| {
            if let Ok(mut slot) = prep_observer.lock() {
                if slot.0.is_none() {
                    slot.0 = Some(prep_started.elapsed());
                }
                slot.1 = Some(snap);
            }
        })
            as pommarket::historical_backtest::FanInPrepListener);
        MergedReplayEvents::open_with_cursor_prep_cancel(
            &dir,
            &filter,
            Some(limits.max_events_per_job as u64),
            budget_stream.clone(),
            None,
            limits.max_merge_temp_disk_bytes,
            &mut listener,
            &|| false,
        )
        .expect("dataset preparation")
    };
    let prep_secs = prep_started.elapsed().as_secs_f64();
    let (first_snapshot_at, last_snapshot) = observed
        .lock()
        .map(|slot| (slot.0, slot.1.clone()))
        .unwrap_or((None, None));
    let peak_prep_mb = sampler.peak_mb();
    println!(
        "preparation: {prep_secs:.2}s chunks_total={} first_progress_at={:?} final={:?} peak_rss={peak_prep_mb:.0} MiB",
        merge.chunks_total(),
        first_snapshot_at,
        last_snapshot
    );

    // ---- first batch ---------------------------------------------------------------
    let mut spec =
        pommarket::historical_backtest::synthetic_spec(Decimal::from_str("10000").unwrap(), 0);
    spec.markets = selected
        .iter()
        .map(|row| pommarket::historical_backtest::MarketSpec {
            condition_id: row.condition_id.clone(),
            yes_token: row.tokens.keys().next().cloned().unwrap_or_default(),
            no_token: row
                .tokens
                .keys()
                .nth(1)
                .cloned()
                .unwrap_or_else(|| "none".into()),
            title: row.condition_id.clone(),
            event_group: row.condition_id.clone(),
            end_ts: row
                .max_ts_ms
                .map(|ms| ms / 1000 + 30 * 86_400)
                .unwrap_or(1_900_000_000),
            tags: vec![],
        })
        .collect();
    spec.max_steps = Some(batch_steps);

    let mut resume: Option<Resume> = None;
    let mut batch_times = Vec::new();
    let mut total_steps = 0usize;
    let mut total_events = 0u64;
    let mut batch_index = 0usize;
    let overall = Instant::now();
    while batch_index < 3 && overall.elapsed() < budget {
        batch_index += 1;
        let started = Instant::now();
        let output = {
            let mut fallible = FallibleMerge::new(&mut merge);
            let output = run_gdsm_streaming(
                &mut fallible,
                if metrics.seconds_total > 0 {
                    Some(metrics.seconds_total as usize)
                } else {
                    None
                },
                &spec,
                resume.clone(),
                &mut None,
                &mut None,
            )
            .expect("batch execution");
            assert!(fallible.take_error().is_none());
            output
        };
        let elapsed = started.elapsed().as_secs_f64();
        let cursor = merge.checkpoint_cursor(
            tape_fp.clone(),
            output.processed_through.as_ref(),
            output.unprocessed_event.as_ref(),
        );
        total_steps = output.report.next_step;
        total_events = cursor.events_consumed;
        batch_times.push(elapsed);
        println!(
            "batch {batch_index}: {elapsed:.2}s next_step={} stopped={} fills={} merges={} events_consumed={}",
            output.report.next_step, output.report.stopped, output.report.fills, output.report.merges, total_events
        );
        if !output.report.stopped {
            break;
        }
        let mut next = Resume::carry(&output);
        next.tape_cursor = Some(cursor);
        resume = Some(next);
        // Re-open with the cursor: this is the per-batch preparation cost in production.
        let reopen_started = Instant::now();
        let cursor_ref = resume.as_ref().and_then(|item| item.tape_cursor.clone());
        merge = MergedReplayEvents::open_with_cursor_prep_cancel(
            &dir,
            &filter,
            Some(limits.max_events_per_job as u64),
            budget_stream.clone(),
            cursor_ref.as_ref(),
            limits.max_merge_temp_disk_bytes,
            &mut None,
            &|| false,
        )
        .expect("re-preparation with cursor");
        println!(
            "  re-preparation before batch {}: {:.2}s",
            batch_index + 1,
            reopen_started.elapsed().as_secs_f64()
        );
    }
    let peak_mb = sampler.stop();
    let total_exec_secs: f64 = batch_times.iter().sum();

    // ---- cancellation latency ------------------------------------------------------
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_flag = cancel.clone();
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        cancel_flag.store(true, Ordering::Relaxed);
        Instant::now()
    });
    let started = Instant::now();
    let mut listener = None;
    let result = MergedReplayEvents::open_with_cursor_prep_cancel(
        &dir,
        &filter,
        Some(limits.max_events_per_job as u64),
        budget_stream.clone(),
        None,
        limits.max_merge_temp_disk_bytes,
        &mut listener,
        &|| cancel.load(Ordering::Relaxed),
    );
    let stop_requested_at = trigger.join().unwrap();
    let cancel_latency = stop_requested_at.saturating_duration_since(started);
    let cancel_finished = started.elapsed();
    println!(
        "cancellation: flag at 300ms, preparation returned {} after {:.2}s (latency from stop request {:.2}s)",
        if result.is_err() { "error" } else { "ok" },
        cancel_finished.as_secs_f64(),
        cancel_latency.as_secs_f64()
    );

    // ---- summary -------------------------------------------------------------------
    println!("---- summary ----");
    println!(
        "dataset: dir={dir:?} segments_indexed={total_segments} markets_indexed={total_markets}"
    );
    println!(
        "selected markets: {} (requested {want_markets}), parquet paths: {}",
        selected.len(),
        paths.len()
    );
    println!(
        "catalog events (estimate): {selected_events}; exact scan events: {} seconds: {}",
        metrics.events_total, metrics.seconds_total
    );
    println!(
        "full scan: {}; discovery+fingerprint: {discovery_secs:.3}s; preparation: {prep_secs:.2}s",
        full_scan_secs
            .map(|secs| format!("{secs:.2}s"))
            .unwrap_or_else(|| "not measured".to_string())
    );
    println!("batches executed: {} in {total_exec_secs:.2}s (steps {total_steps}, events consumed {total_events})", batch_times.len());
    println!("peak RSS (sampled): {peak_mb:.0} MiB; temp preparation dirs are removed on drop");
    println!("cancel latency: {:.2}s", cancel_latency.as_secs_f64());
}
