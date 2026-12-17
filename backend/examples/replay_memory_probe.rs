//! Memory probe for Historical Replay V2: several replays in one process.
//!
//! Writes a synthetic Capture V2 recording to a temporary directory, then runs the same
//! replay several times in a row on the blocking pool, as the replay worker does. After
//! each run it prints the process RSS and what the allocator reports: bytes in use
//! (growth here would be a leak) and free bytes it still holds (retention).
//!
//! ```text
//! cargo run --release --example replay_memory_probe -- [markets] [seconds] [runs] [trim|keep] [disk|memory]
//! ```
//! `trim` is `trim` to release retained memory after each run the way the worker does, or
//! `keep` to show the allocator's behaviour without it. `disk` keeps the decision audit in a
//! temporary file as the worker does; `memory` keeps it in the heap.

use std::path::Path;

use capture_v2::event::CaptureEvent;
use pommarket::historical_backtest::{
    run_gdsm_v2_with_limits, synthetic_spec, AuditStore, MarketSpec,
};
use pommarket::historical_replay::{release_retained_memory, HeapUsage, ReplayLimits};

const BASE_MS: i64 = 1_700_000_000_000;

fn event(kind: &str, market: usize, token: &str, ts: i64, n: u64) -> CaptureEvent {
    let raw = format!(r#"{{"probe":"{kind}","token":"{token}","ts":{ts},"n":{n}}}"#);
    let mut event = CaptureEvent::skeleton("polymarket_clob_ws", kind, &raw, ts * 1000);
    event.condition_id = Some(format!("cond-{market:03}"));
    event.token_id = Some(token.into());
    event.timestamp_exchange_ms = Some(ts);
    event
}

fn write_tape(dir: &Path, markets: usize, seconds: i64) -> (std::path::PathBuf, Vec<MarketSpec>) {
    let root = capture_v2::service::v2_dir(dir);
    std::fs::create_dir_all(&root).unwrap();
    let mut config = capture_v2::Config::new(&root);
    config.wal_sync_every = 4_096;
    let mut store = capture_v2::Store::open(config).unwrap();
    let mut n = 0u64;
    let mut specs = Vec::new();
    for market in 0..markets {
        let (yes, no) = (format!("yes-{market:03}"), format!("no-{market:03}"));
        for (token, bid, ask) in [(&yes, "0.40", "0.42"), (&no, "0.50", "0.52")] {
            n += 1;
            let mut book = event("book", market, token, BASE_MS, n);
            book.bids_json = Some(format!(r#"[["{bid}","1000"],["0.30","5000"]]"#));
            book.asks_json = Some(format!(r#"[["{ask}","1000"],["0.70","5000"]]"#));
            book.tick_size = Some("0.01".into());
            store.push(book).unwrap();
        }
        specs.push(MarketSpec {
            condition_id: format!("cond-{market:03}"),
            yes_token: yes,
            no_token: no,
            title: format!("Probe market {market:03}"),
            event_group: format!("group-{market:03}"),
            end_ts: BASE_MS / 1000 + 30 * 86_400,
            tags: vec![],
        });
    }
    // Every second a third of the markets changes both books; every tenth second one of
    // them prints through the bid.
    for second in 1..seconds {
        let ts = BASE_MS + second * 1000;
        for market in (0..markets).filter(|market| (*market as i64 + second) % 3 == 0) {
            let size = 900 + (second % 7) * 10;
            for (token, side, price) in [
                (format!("yes-{market:03}"), "buy", "0.40"),
                (format!("no-{market:03}"), "buy", "0.50"),
            ] {
                n += 1;
                let mut level = event("price_change", market, &token, ts, n);
                level.side = Some(side.into());
                level.price = Some(price.into());
                level.size = Some(size.to_string());
                store.push(level).unwrap();
            }
            if second % 10 == 0 {
                n += 1;
                let token = format!("yes-{market:03}");
                let mut print = event("trade", market, &token, ts, n);
                print.trade_id = Some(format!("print-{n}"));
                print.price = Some("0.39".into());
                print.size = Some("50".into());
                print.side = Some("sell".into());
                store.push(print).unwrap();
            }
        }
    }
    store.shutdown().unwrap();
    println!("recording: {markets} markets, {seconds} s, {n} events");
    (root, specs)
}

/// Peak resident set since the last [`reset_peak`], from `/proc/self/status`.
fn peak_rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .map_or(0, |kb| kb * 1024)
}

fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn line(label: &str) {
    let heap = HeapUsage::read();
    println!(
        "{label:<28} rss {:>8.1} MiB | heap in use {:>8.1} MiB | held free {:>8.1} MiB | mmapped {:>7.1} MiB",
        mib(heap.rss_bytes),
        mib(heap.in_use_bytes),
        mib(heap.free_bytes),
        mib(heap.mmapped_bytes),
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let markets: usize = args.first().and_then(|v| v.parse().ok()).unwrap_or(30);
    let seconds: i64 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(3_600);
    let runs: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(4);
    let trim = args.get(3).map(String::as_str) != Some("keep");
    let dir = std::env::temp_dir().join(format!("replay-memory-probe-{}", std::process::id()));
    let (root, specs) = write_tape(&dir, markets, seconds);
    let mut spec = synthetic_spec(rust_decimal::Decimal::new(10_000, 0), 0);
    spec.markets = specs;
    let limits = ReplayLimits {
        memory_budget_bytes: 8 * 1024 * 1024 * 1024,
        ..ReplayLimits::default()
    };
    let store = if args.get(4).map(String::as_str) == Some("memory") {
        AuditStore::Memory
    } else {
        AuditStore::Disk
    };
    println!("audit store: {store:?}; release after each run: {trim}");
    line("start");
    for run in 1..=runs {
        reset_peak();
        let (root, spec, limits) = (root.clone(), spec.clone(), limits.clone());
        let replay = tokio::task::spawn_blocking(move || {
            run_gdsm_v2_with_limits(
                &root,
                &spec,
                Some(BASE_MS + 600_000),
                Some(BASE_MS + seconds * 1000),
                &limits,
                store,
            )
        })
        .await
        .unwrap()
        .unwrap();
        // What the worker does with the audit: one decision payload at a time.
        let mut decisions = 0usize;
        let mut payload_bytes = 0usize;
        let mut count = |step: &pommarket::historical_backtest::StepAuditEnvelope| {
            for decision in &step.decisions {
                let payload = serde_json::to_value(decision).unwrap();
                payload_bytes += payload.to_string().len();
                decisions += 1;
            }
        };
        match replay.audit_spool.as_ref() {
            Some(spool) => spool.read().unwrap().for_each(|step| count(&step.unwrap())),
            None => replay.audit.iter().for_each(&mut count),
        }
        let report = serde_json::to_value(&replay.output.report).unwrap();
        line(&format!("run {run}: result held"));
        println!(
            "    steps {} decisions {decisions} ({:.1} MiB as JSON, spool {:.1} MiB) orders {} fills {} coverage {} warm-up events {} | peak rss {:.1} MiB",
            replay.records.len(),
            mib(payload_bytes as u64),
            mib(replay.audit_spool.as_ref().map_or(0, |spool| spool.bytes())),
            replay.output.report.orders,
            replay.output.report.fills,
            replay.output.report.initialization.effective_coverage(),
            replay.output.report.initialization.warmup_events,
            mib(peak_rss()),
        );
        drop((report, replay));
        line(&format!("run {run}: result dropped"));
        if trim {
            release_retained_memory();
            line(&format!("run {run}: after release"));
        }
    }
    // The API's replay preflight for the same window: catalog metadata only, no events.
    reset_peak();
    let before = HeapUsage::read();
    let catalog = pommarket::historical_backtest::load_catalog(&root);
    let check = pommarket::historical_backtest::preflight(
        &catalog,
        &spec.markets,
        &[format!("V2_ONLY:{}", root.display())],
        &pommarket::historical_backtest::Coverage {
            from_ms: Some(BASE_MS + 600_000),
            to_ms: Some(BASE_MS + seconds * 1000),
        },
    );
    println!(
        "preflight: ready {} reasons {:?} | catalog segments {} | rss before {:.1} MiB, peak {:.1} MiB",
        check.ready,
        check.reasons.iter().take(2).collect::<Vec<_>>(),
        catalog.segments.len(),
        mib(before.rss_bytes),
        mib(peak_rss()),
    );
    drop((catalog, check));
    // Jobs that end badly must give their memory and their temporary files back too.
    let tiny = ReplayLimits {
        memory_budget_bytes: 16 * 1024 * 1024,
        ..ReplayLimits::default()
    };
    let far = BASE_MS + 400 * 86_400_000;
    for (label, limits, from, to) in [
        (
            "stopped by the memory guard",
            tiny,
            BASE_MS + 600_000,
            BASE_MS + seconds * 1000,
        ),
        ("window without data", limits.clone(), far, far + 3_600_000),
    ] {
        let (root, spec) = (root.clone(), spec.clone());
        let outcome = tokio::task::spawn_blocking(move || {
            run_gdsm_v2_with_limits(&root, &spec, Some(from), Some(to), &limits, store)
                .map(|run| run.events_loaded)
        })
        .await
        .unwrap();
        let text = match outcome {
            Ok(events) => format!("unexpectedly completed with {events} events"),
            Err(err) => err.chars().take(90).collect(),
        };
        println!("failed job ({label}): {text}");
        if trim {
            release_retained_memory();
        }
        line("after the failed job");
    }
    let (root_again, spec_again, limits_again) = (root.clone(), spec.clone(), limits.clone());
    let again = tokio::task::spawn_blocking(move || {
        run_gdsm_v2_with_limits(
            &root_again,
            &spec_again,
            Some(BASE_MS + 600_000),
            Some(BASE_MS + seconds * 1000),
            &limits_again,
            store,
        )
    })
    .await
    .unwrap()
    .unwrap();
    println!(
        "run after the failed jobs: steps {} fills {}",
        again.records.len(),
        again.output.report.fills
    );
    drop(again);
    if trim {
        release_retained_memory();
    }
    line("end");
    let leftovers = std::fs::read_dir(std::env::temp_dir())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("replay-audit-")
                })
                .count()
        })
        .unwrap_or(0);
    println!("audit spool files left in the temp directory: {leftovers}");
    let _ = std::fs::remove_dir_all(&dir);
}
