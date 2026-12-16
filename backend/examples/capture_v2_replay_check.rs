//! Replay a recorded Capture V2 store through the worker's replay path (`run_gdsm_v2` →
//! `run_gdsm_with_records` → `gdsm::step`) and print what it read. Read-only: it opens no
//! socket, writes nothing and needs no database. For checking a store recorded locally.
//!
//!   cargo run --example capture_v2_replay_check -- <v2 store dir> <condition> <yes token> <no token>

use std::path::PathBuf;
use std::str::FromStr;

use pommarket::gdsm::{paper_10k, QuoteMode, SimMode};
use pommarket::historical_backtest::{run_gdsm_v2, MarketSpec, ReplayIntegrityMode, RunSpec};
use rust_decimal::Decimal;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let profile = args.get(4).map(String::as_str) == Some("--memory-profile");
    let [root, condition, yes, no] = args.get(..4).unwrap_or(&[]) else {
        return Err(
            "usage: capture_v2_replay_check <v2 store dir> <condition> <yes token> <no token> [--memory-profile]"
                .into(),
        );
    };
    let spec = RunSpec {
        capital: Decimal::from_str("10000").map_err(|e| e.to_string())?,
        markets: vec![MarketSpec {
            condition_id: condition.clone(),
            yes_token: yes.clone(),
            no_token: no.clone(),
            title: condition.clone(),
            event_group: condition.clone(),
            end_ts: 4_000_000_000,
            tags: vec![],
        }],
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: SimMode::Conservative,
        config: paper_10k(),
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    };
    let root = PathBuf::from(root);
    if profile {
        return profile_memory(&root, &spec);
    }
    let first = run_gdsm_v2(&root, &spec, None, None)?;
    let second = run_gdsm_v2(&root, &spec, None, None)?;
    let loaded = capture_v2::catalog::read_range(
        &root,
        &capture_v2::catalog::Query {
            from_us: None,
            to_us: None,
            condition_id: None,
            token_id: None,
            contiguous: true,
        },
    )?;
    let unique: std::collections::BTreeSet<&str> = loaded
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    let mut by_type = std::collections::BTreeMap::<&str, usize>::new();
    for event in &loaded.events {
        *by_type.entry(event.event_type.as_str()).or_default() += 1;
    }
    println!(
        "{}",
        serde_json::json!({
            "source": first.source,
            "events_loaded": first.events_loaded,
            "seals_read": first.seals_read,
            "steps": first.records.len(),
            "skipped_events": first.skipped_events,
            "event_types": by_type,
            "duplicate_event_ids": loaded.events.len() - unique.len(),
            "orders": first.output.state.orders.len(),
            "fills": first.output.state.fills.len(),
            "dataset_id": first.dataset_id,
            "fingerprint": first.output.report.fingerprint,
            "deterministic": first.output.report.fingerprint == second.output.report.fingerprint
                && first.dataset_id == second.dataset_id,
        })
    );
    Ok(())
}

/// Profile only the streaming executor, with the standard worker limits.
/// The stress fixture has one event per millisecond from this timestamp.
fn profile_memory(root: &std::path::Path, spec: &RunSpec) -> Result<(), String> {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    let cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
        })
        .map(|path| PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')));
    let sample = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let kib = |key| {
            status
                .lines()
                .find_map(|line| {
                    line.strip_prefix(key)?
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()
                })
                .unwrap_or(0)
        };
        let cgroup_bytes = cgroup
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path.join("memory.current")).ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        [kib("VmRSS:") * 1024, kib("RssAnon:") * 1024, cgroup_bytes]
    };
    let cgroup_max = cgroup
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path.join("memory.max")).ok())
        .map(|value| value.trim().to_owned());
    const START: i64 = 1_700_000_000_000;
    for rows in [100_000, 500_000, 1_000_000, 1_000_000] {
        let baseline = sample();
        let started = Instant::now();
        let (stop, stopped) = mpsc::channel();
        let (replay, peak) = std::thread::scope(|scope| {
            let sample_ref = &sample;
            let sampler = scope.spawn(move || {
                let mut peak = baseline;
                loop {
                    for (max, reading) in peak.iter_mut().zip(sample_ref()) {
                        *max = (*max).max(reading);
                    }
                    if stopped.recv_timeout(Duration::from_millis(10)).is_ok() {
                        return peak;
                    }
                }
            });
            let replay = run_gdsm_v2(root, spec, Some(START), Some(START + rows - 1));
            let _ = stop.send(());
            (replay, sampler.join().expect("memory sampler"))
        });
        let elapsed = started.elapsed().as_secs_f64();
        let replay = replay?;
        let processed = replay.events_loaded;
        let arrow = replay.peak_arrow_batch_bytes;
        let buffers = replay.peak_stream_buffer_bytes;
        let job_buffers = replay.peak_accounted_job_bytes;
        let records = replay.records.len();
        let audits = replay.audit.len();
        drop(replay);
        println!(
            "{}",
            serde_json::json!({
                "requested_events": rows, "processed_events": processed, "elapsed_s": elapsed,
                "events_per_s": processed as f64 / elapsed,
                "rss_anon_cgroup_baseline_bytes": baseline,
                "rss_anon_cgroup_peak_bytes": peak,
                "rss_anon_cgroup_after_drop_bytes": sample(),
                "incremental_peak_rss_bytes": peak[0].saturating_sub(baseline[0]),
                "cgroup_max": cgroup_max, "peak_arrow_batch_bytes": arrow,
                "peak_stream_buffers_bytes": buffers, "peak_accounted_job_bytes": job_buffers, "journal_records": records, "audit_envelopes": audits,
            })
        );
        if processed != rows as usize {
            return Err(format!("expected {rows} processed events, got {processed}"));
        }
    }
    Ok(())
}
