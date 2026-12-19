//! Offline GDSM step benchmark: synthetic books and prints, no network, no PostgreSQL.
//!
//! `cargo run --release --example gdsm_step_bench -- <markets> <ticks> [event|tick] [probe]`
//!
//! * `event` (default): every tick steps each market on its own, as event execution does
//!   (one decision per market event). `tick`: one step over every market, as the legacy
//!   paper tick does.
//! * Reports decision latency per step (p50/p95/p99/max), thread CPU time per step, the
//!   serialized engine state and observed-row sizes, and peak RSS.
//! * `probe` adds what the event writer would persist (`gdsm::bench_probe`): steps that open
//!   a transaction, part rows rewritten and the bytes written (a WAL proxy). The probe
//!   clones the state around every step; that work is outside the timed section, but it
//!   raises RSS, so latency runs are made without it.
//!
//! `-- profile` prints the recommended $10,000 profile as JSON.

use std::collections::BTreeMap;
use std::time::Instant;

use pommarket::gdsm::{profiles, step, EngineState, MarketSnap, QuoteMode, SimMode, StepInput};
use rust_decimal::Decimal;
use serde_json::json;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 33) as f64) / ((1u64 << 31) as f64)
}

fn px(v: f64) -> String {
    format!("{:.2}", v.clamp(0.02, 0.98))
}

fn snap(i: usize, now: i64, mid: f64, seed: &mut u64, k: usize) -> MarketSnap {
    let yes_bid = (mid * 100.0).floor() / 100.0;
    let yes_ask = yes_bid + 0.02;
    let no_bid = ((1.0 - yes_ask) * 100.0).round() / 100.0;
    let no_ask = no_bid + 0.02;
    let book = |bid: f64, ask: f64| {
        json!({
            "bids": [{"price": px(bid), "size": "600"}, {"price": px(bid - 0.01), "size": "900"}],
            "asks": [{"price": px(ask), "size": "600"}, {"price": px(ask + 0.01), "size": "900"}],
            "tick_size": "0.01"
        })
    };
    let mut trades = vec![];
    for j in 0..3 {
        let r = lcg(seed);
        let (leg, side, price) = match (r * 4.0) as u32 {
            0 => ("yes", "sell", yes_bid),
            1 => ("yes", "buy", yes_ask),
            2 => ("no", "sell", no_bid),
            _ => ("no", "buy", no_ask),
        };
        trades.push(json!({
            "id": format!("0x{i:04x}{k:06x}{j}:{leg}:{}:40:{}", px(price), now - 1),
            "leg": leg, "price": px(price), "size": format!("{}", 10 + (lcg(seed) * 80.0) as u32),
            "ts": now - 1, "aggressor": side
        }));
    }
    serde_json::from_value(json!({
        "condition_id": format!("cond-{i}"),
        "event_group": format!("group-{}", i / 3),
        "title": format!("bench market {i}"),
        "yes_token": format!("y{i}"), "no_token": format!("n{i}"),
        "yes": book(yes_bid, yes_ask), "no": book(no_bid, no_ask),
        "trades": trades, "data_ok": true, "book_ts": now, "venue_confirmed_ts": now,
        "jump": "0", "volatility": "0.01", "liquidity_usd": "20000",
        "neg_risk": i % 5 == 0, "closed": false, "resolved": false,
        "end_ts": now + 40 * 86_400, "tags": ["geopolitics"], "binary": true, "signed_flow": "0"
    }))
    .expect("snapshot")
}

fn rss_peak_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// CPU time of the calling thread, nanoseconds.
fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    unsafe {
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
    }
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("profile") {
        let cfg = profiles::adaptive_maker_inventory_config(Decimal::from(10_000));
        println!("{}", serde_json::to_string_pretty(&cfg).expect("config"));
        return;
    }
    let markets: usize = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(30);
    let ticks: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(360);
    let event_mode = args.get(3).map(String::as_str) != Some("tick");
    let probe = args.iter().any(|a| a == "probe");
    let mut cfg = profiles::adaptive_maker_inventory_config(Decimal::from(10_000));
    cfg.all_binary = true;
    // `GDSM_BENCH_FIXED_SIZE=1`: the base order instead of adaptive size (cost analysis).
    if std::env::var("GDSM_BENCH_FIXED_SIZE").is_ok() {
        cfg.maker_quoting.adaptive_size = false;
    }
    let mut state = EngineState::new(Decimal::from(10_000));
    let mut seed = 42u64;
    let mut mids: Vec<f64> = (0..markets)
        .map(|i| 0.2 + 0.6 * (i as f64 / markets as f64))
        .collect();
    let t0 = 1_800_000_000i64;
    let mut times = Vec::with_capacity(ticks * markets);
    let mut cpu_ns: u64 = 0;
    let mut fills = 0usize;
    let mut placed = 0usize;
    let mut transactions = 0usize;
    let mut reasons: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut part_bytes = 0usize;
    let mut core_bytes = 0usize;
    let mut journal_bytes = 0usize;
    let mut rows_rewritten = 0usize;
    let mut stored = BTreeMap::new();
    let dump = std::env::var("GDSM_BENCH_DUMP").is_ok();
    let mut trace: Vec<serde_json::Value> = vec![];
    let wall = Instant::now();
    for k in 0..ticks {
        let now = t0 + k as i64 * 10;
        for m in mids.iter_mut() {
            *m = (*m + (lcg(&mut seed) - 0.5) * 0.01).clamp(0.05, 0.93);
        }
        let snaps: Vec<MarketSnap> = (0..markets)
            .map(|i| snap(i, now, mids[i], &mut seed, k))
            .collect();
        let batches: Vec<&[MarketSnap]> = if event_mode {
            snaps.chunks(1).collect()
        } else {
            vec![&snaps[..]]
        };
        let mut tick_tx = 0usize;
        let mut tick_core = 0usize;
        for batch in batches {
            let before = probe.then(|| state.clone());
            let cpu = thread_cpu_ns();
            let started = Instant::now();
            let report = step(
                &mut state,
                StepInput {
                    now,
                    mode: QuoteMode::Hybrid,
                    sim: SimMode::Conservative,
                    config: &cfg,
                    snaps: batch,
                },
            );
            times.push(started.elapsed().as_secs_f64() * 1000.0);
            if dump {
                let mut codes: BTreeMap<String, usize> = BTreeMap::new();
                for a in &report.audits {
                    *codes.entry(a.action.clone()).or_default() += 1;
                }
                trace.push(json!({
                    "placed": report.placed.len(), "cancelled": report.cancelled.len(),
                    "fills": report.new_fills.len(), "audits": codes,
                }));
            }
            cpu_ns += thread_cpu_ns() - cpu;
            fills += report.new_fills.len();
            placed += report.placed.len();
            if let Some(before) = before {
                let write = pommarket::gdsm::bench_probe::step_write(&before, &state);
                if write.transaction {
                    transactions += 1;
                    tick_tx += 1;
                    *reasons.entry(write.reason.unwrap_or("?")).or_default() += 1;
                    journal_bytes += report
                        .new_fills
                        .iter()
                        .map(|f| serde_json::to_string(f).map_or(0, |s| s.len()))
                        .sum::<usize>()
                        + report
                            .new_merges
                            .iter()
                            .map(|m| serde_json::to_string(m).map_or(0, |s| s.len()))
                            .sum::<usize>();
                }
            }
        }
        if probe {
            // Observations wait at most `GDSM_STATE_FLUSH_SECS` (5 s) and a tick is 10 s:
            // every changed row is written once a tick; the core with every transaction.
            let (bytes, rewritten, core) =
                pommarket::gdsm::bench_probe::save_bytes(&state, &mut stored);
            part_bytes += bytes;
            rows_rewritten += rewritten;
            tick_core = core * tick_tx.max(usize::from(bytes > 0));
        }
        core_bytes += tick_core;
    }
    let wall_ms = wall.elapsed().as_secs_f64() * 1000.0;
    // `GDSM_BENCH_DUMP=<dir>`: every step's latency and the final maker state, for analysis.
    if let Ok(dir) = std::env::var("GDSM_BENCH_DUMP") {
        let times_text: Vec<String> = times.iter().map(|t| format!("{t:.4}")).collect();
        let _ = std::fs::write(format!("{dir}/times.txt"), times_text.join("\n"));
        let _ = std::fs::write(
            format!("{dir}/trace.json"),
            serde_json::to_vec(&trace).unwrap_or_default(),
        );
        let _ = std::fs::write(
            format!("{dir}/maker_markets.json"),
            serde_json::to_vec(&state.maker_markets).unwrap_or_default(),
        );
    }
    let mut sorted = times.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| sorted[((sorted.len() as f64 - 1.0) * p) as usize];
    let steps = times.len();
    let mean = times.iter().sum::<f64>() / steps as f64;
    let state_bytes = serde_json::to_vec(&state).map(|v| v.len()).unwrap_or(0);
    let maker_bytes = serde_json::to_vec(&state.maker_markets)
        .map(|v| v.len())
        .unwrap_or(0);
    let (o_rows, o_bytes) = pommarket::gdsm::bench_probe::observed_rows(&state);
    let events = ticks * markets;
    let written = part_bytes + core_bytes + journal_bytes;
    println!(
        "{}",
        json!({
            "mode": if event_mode { "event" } else { "tick" },
            "markets": markets, "ticks": ticks, "steps": steps, "events": events,
            "step_ms_mean": mean,
            "step_ms_p50": q(0.5), "step_ms_p95": q(0.95), "step_ms_p99": q(0.99), "step_ms_max": q(1.0),
            "us_per_market_mean": times.iter().sum::<f64>() * 1000.0 / events as f64,
            "cpu_us_per_market": cpu_ns as f64 / 1000.0 / events as f64,
            "cpu_s_total": cpu_ns as f64 / 1e9,
            "wall_ms": wall_ms,
            "placed": placed, "fills": fills,
            "state_json_bytes": state_bytes,
            "maker_markets_json_bytes": maker_bytes,
            "observed_rows": o_rows,
            "observed_row_bytes_mean": if o_rows > 0 { o_bytes / o_rows } else { 0 },
            "rss_peak_kb": rss_peak_kb(),
            "probe": probe.then(|| json!({
                "transactions": transactions,
                "transactions_per_event": transactions as f64 / events as f64,
                "reasons": reasons,
                "part_rows_rewritten": rows_rewritten,
                "bytes_parts": part_bytes, "bytes_core": core_bytes, "bytes_journal": journal_bytes,
                "bytes_written_per_event": written as f64 / events as f64,
            })),
        })
    );
}
