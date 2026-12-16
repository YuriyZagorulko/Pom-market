//! Local ingestion probe. Synthetic events only.
//!
//! bench <root> <count> <dedup-batch>
//! hour <root> <seconds> <dedup-batch>
//! exit-pending <root>
//! ack-loop <root>

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::process::exit;
use std::time::{Duration, Instant};

use capture_v2::event::CaptureEvent;
use capture_v2::store::{Config, Store};
use serde::Deserialize;
use sha2::{Digest, Sha256};

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| usage());
    match cmd.as_str() {
        "bench" => {
            let root = args.next().unwrap_or_else(|| usage());
            let count: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(20_000);
            let batch: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(16);
            bench(Path::new(&root), count, batch);
        }
        "hour" => {
            let root = args.next().unwrap_or_else(|| usage());
            let seconds: u64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(3600);
            let batch: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(16);
            hour(Path::new(&root), seconds, batch);
        }
        "trace" => {
            let root = args.next().unwrap_or_else(|| usage());
            let trace = args.next().unwrap_or_else(|| usage());
            let factor: f64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
            trace_ingest(Path::new(&root), Path::new(&trace), factor);
        }
        "exit-pending" => {
            let root = args.next().unwrap_or_else(|| usage());
            exit_pending(Path::new(&root));
        }
        "ack-loop" => {
            let root = args.next().unwrap_or_else(|| usage());
            ack_loop(Path::new(&root));
        }
        "lowrate" => {
            let root = args.next().unwrap_or_else(|| usage());
            lowrate(Path::new(&root));
        }
        "pressure" => {
            let root = args.next().unwrap_or_else(|| usage());
            pressure(Path::new(&root));
        }
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: ingestprobe bench|hour|trace|lowrate|pressure|exit-pending|ack-loop <root> ..."
    );
    exit(2);
}

/// Tape origin. Adding elapsed microseconds makes a wall-clock hour a
/// one-hour GDSM tape. `1_700_000_000_000_000` µs is 2023-11-14 22:13:20 UTC.
const TAPE_ORIGIN_US: i64 = 1_700_000_000_000_000;

fn cents(value: i64) -> String {
    format!("{}.{:02}", value / 100, (value % 100).abs())
}

/// One binary market. `yes` and `no` both get two-sided books. Levels are
/// JSON pairs, which is the shape `to_replay` parses. Prices move on a fixed
/// schedule so the tape is reproducible. Nothing here asserts a fill.
fn event(index: u64, kind: &str, received_us: i64) -> CaptureEvent {
    let yes = index % 2 == 0;
    let token = if yes { "yes" } else { "no" };
    let yes_bid = 35 + ((index / 80) % 25) as i64;
    let yes_ask = yes_bid + 2;
    let (bid, ask) = if yes {
        (yes_bid, yes_ask)
    } else {
        (100 - yes_ask, 100 - yes_bid)
    };
    let bid_px = cents(bid);
    let ask_px = cents(ask);
    let bid2 = cents(bid - 1);
    let ask2 = cents(ask + 1);
    let price = if kind == "trade" {
        ask_px.clone()
    } else {
        bid_px.clone()
    };
    let side = if index % 2 == 0 { "BUY" } else { "SELL" };
    let raw = format!(
        r#"{{"event_type":"{kind}","market":"0xcond","asset_id":"{token}","price":"{price}","size":"10","side":"{side}"}}"#
    );
    let mut event = CaptureEvent::skeleton("clob_ws", kind, &raw, received_us);
    event.event_id = format!("ev-{index}");
    event.condition_id = Some("0xcond".into());
    event.token_id = Some(token.into());
    event.price = Some(price);
    event.size = Some("10".into());
    event.side = Some(if kind == "price_change" && index % 3 == 0 {
        "ask".into()
    } else {
        side.into()
    });
    event.tick_size = Some("0.01".into());
    event.timestamp_exchange_ms = Some(received_us / 1000);
    if kind == "book" {
        event.bids_json = Some(format!(r#"[["{bid_px}","100"],["{bid2}","80"]]"#));
        event.asks_json = Some(format!(r#"[["{ask_px}","90"],["{ask2}","70"]]"#));
    }
    event
}

fn production(root: &Path, batch: usize) -> Config {
    let mut cfg = Config::production(root);
    cfg.dedup_batch_max = batch;
    cfg.dedup_batch_age_us = 1_000_000;
    cfg.wal_sync_every = 16;
    cfg.row_group_rows = 2048;
    cfg.seal_flush_rows = 2048;
    cfg.seal_max_age_ms = 5_000;
    cfg.unsealed_max_bytes = 16 * 1024 * 1024;
    cfg.wal_max_bytes = 32 * 1024 * 1024;
    cfg
}

struct Hist {
    buckets: [u64; 64],
    max_us: u128,
}

#[derive(Deserialize)]
struct TraceHeader {
    kind: String,
    schema_version: u32,
    first_received_us: i64,
}

#[derive(Deserialize)]
struct TraceRow {
    at_us: i64,
    event_type: String,
    market: u32,
    token: u8,
    outcome: Option<String>,
}

#[derive(Deserialize)]
struct SealMeta {
    sha256: String,
    bytes: u64,
}

fn verify_sealed_part(path: &Path, expected_sha: &str, expected_bytes: u64) {
    let mut seal_name = path.as_os_str().to_os_string();
    seal_name.push(".seal.json");
    let seal_path = std::path::PathBuf::from(seal_name);
    let seal: SealMeta =
        serde_json::from_slice(&fs::read(&seal_path).expect("read seal")).expect("parse seal");
    assert_eq!(seal.sha256, expected_sha, "catalog and seal SHA-256 differ");
    assert_eq!(
        seal.bytes, expected_bytes,
        "catalog and seal byte count differ"
    );
    let mut file = File::open(path).expect("open sealed part");
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).expect("read sealed part");
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        bytes = bytes.saturating_add(count as u64);
    }
    assert_eq!(
        hex::encode(hash.finalize()),
        expected_sha,
        "sealed part checksum failed"
    );
    assert_eq!(bytes, expected_bytes, "sealed part size failed");
}

fn trace_ingest(root: &Path, trace_path: &Path, factor: f64) {
    assert!(
        factor.is_finite() && factor > 0.0,
        "trace speed must be positive"
    );
    let contents = fs::read_to_string(trace_path).expect("read normalized Capture V2 trace");
    let mut lines = contents.lines();
    let header: TraceHeader =
        serde_json::from_str(lines.next().expect("trace header")).expect("parse trace header");
    assert_eq!(header.kind, "gdsm_capture_v2_trace");
    assert_eq!(header.schema_version, 2);
    let rows = lines
        .map(|line| serde_json::from_str::<TraceRow>(line).expect("parse trace event"))
        .collect::<Vec<_>>();
    assert!(!rows.is_empty(), "trace contains no rows");
    assert!(
        !root.exists(),
        "Capture V2 trace output already exists; preserve it and use a new run project"
    );
    fs::create_dir_all(root).expect("create isolated Capture V2 trace store");
    let mut store = Store::open(production(root, 16)).expect("open Capture V2 Store");
    let started = Instant::now();
    let mut hist = Hist {
        buckets: [0; 64],
        max_us: 0,
    };
    let mut backpressure = 0u64;
    let mut accepted = 0u64;
    for (index, row) in rows.iter().enumerate() {
        let due = Duration::from_secs_f64((row.at_us.max(0) as f64 / factor) / 1_000_000.0);
        if let Some(delay) = due.checked_sub(started.elapsed()) {
            std::thread::sleep(delay);
        }
        let received_us = header.first_received_us.saturating_add(row.at_us);
        let mut captured = if row.event_type == "gap" {
            CaptureEvent::skeleton("clob_ws", "gap", "{\"event_type\":\"gap\"}", received_us)
        } else {
            event(index as u64, &row.event_type, received_us)
        };
        captured.event_id = format!("capture-trace-{index:012}");
        captured.condition_id =
            (row.event_type != "gap").then(|| format!("capture-profile-{:04}", row.market));
        captured.market_id = captured.condition_id.clone();
        captured.token_id = (row.event_type != "gap")
            .then(|| format!("capture-profile-{:04}-{}", row.market, row.token));
        captured.outcome = row.outcome.clone();
        captured.source = "clob_ws".into();
        captured.timestamp_exchange_ms = Some(received_us / 1_000);
        let one = Instant::now();
        loop {
            match store.push(captured.clone()) {
                Ok(_) => {
                    accepted += 1;
                    hist.add(one.elapsed().as_micros());
                    break;
                }
                Err(capture_v2::Error::Backpressure(_, _)) => {
                    backpressure += 1;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(capture_v2::Error::Duplicate(_)) => panic!("unexpected duplicate trace row"),
                Err(error) => panic!("Capture V2 trace ingestion failed: {error}"),
            }
        }
    }
    let stats = store.shutdown().expect("seal Capture V2 trace store");
    let entries = capture_v2::catalog::load(root).expect("read published V2 catalog");
    let mut persisted = 0u64;
    let mut ids = HashSet::new();
    for entry in &entries {
        let part = root.join(&entry.path);
        verify_sealed_part(&part, &entry.sha256, entry.bytes);
        let events = capture_v2::replay::read_events(&part).expect("read back sealed V2 part");
        for event in events {
            persisted += 1;
            ids.insert(event.event_id);
        }
    }
    let loss = accepted.saturating_sub(persisted);
    println!(
        "trace_factor={factor} input_rows={} accepted={} persisted={} unique_ids={} loss={} duplicates={} backpressure={} sealed_files={} sealed_rows={} write_p50_p95_p99_max_us={:?} elapsed_s={:.3}",
        rows.len(),
        accepted,
        persisted,
        ids.len(),
        loss,
        stats.duplicates,
        backpressure,
        stats.sealed_files,
        stats.sealed_rows,
        [
            hist.percentile(0.50),
            hist.percentile(0.95),
            hist.percentile(0.99),
            hist.max_us
        ],
        started.elapsed().as_secs_f64()
    );
    assert_eq!(accepted, rows.len() as u64);
    assert_eq!(
        persisted, accepted,
        "sealed Capture V2 rows must match accepted count"
    );
    assert_eq!(
        ids.len() as u64,
        accepted,
        "persisted event IDs must be unique"
    );
    assert_eq!(loss, 0);
}

impl Hist {
    fn add(&mut self, micros: u128) {
        self.max_us = self.max_us.max(micros);
        let mut slot = 0usize;
        let mut value = micros.max(1);
        while value > 1 && slot < 63 {
            value >>= 1;
            slot += 1;
        }
        self.buckets[slot] += 1;
    }

    fn percentile(&self, p: f64) -> u128 {
        let total: u64 = self.buckets.iter().sum();
        if total == 0 {
            return 0;
        }
        let need = ((total as f64) * p).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (slot, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen >= need {
                return 1u128 << slot;
            }
        }
        0
    }
}

fn bench(root: &Path, count: usize, batch: usize) {
    let _ = fs::remove_dir_all(root);
    let started = Instant::now();
    let mut store = Store::open(production(root, batch)).expect("open");
    let mut hist = Hist {
        buckets: [0; 64],
        max_us: 0,
    };
    let mut dup = 0u64;
    let mut backpressure_us = 0u128;
    for index in 0..count {
        let kind = match index % 50 {
            0 => "book",
            1 => "trade",
            _ => "price_change",
        };
        let mut ev = event(index as u64, kind, TAPE_ORIGIN_US + index as i64);
        if index % 50 == 7 && index > 0 {
            ev.event_id = format!("ev-{}", index - 1);
        }
        let one = Instant::now();
        match store.push(ev) {
            Ok(_) => hist.add(one.elapsed().as_micros()),
            Err(capture_v2::Error::Duplicate(_)) => {
                dup += 1;
                hist.add(one.elapsed().as_micros());
            }
            Err(capture_v2::Error::Backpressure(_, _)) => {
                backpressure_us += one.elapsed().as_micros();
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) => panic!("{err}"),
        }
    }
    let stats = store.shutdown().expect("shutdown");
    let elapsed = started.elapsed();
    println!(
        "batch={batch} events={count} duplicates={dup} accepted={} sealed_rows={} sealed_files={} elapsed_ms={} vm_hwm_kib={} wal_fsyncs={} dedup_fsyncs={} wal_bytes={} dedup_bytes={} p50_us={} p95_us={} p99_us={} max_us={} backpressure_us={}",
        stats.accepted,
        stats.sealed_rows,
        stats.sealed_files,
        elapsed.as_millis(),
        vm_hwm_kib(),
        stats.wal_fsyncs,
        stats.dedup_fsyncs,
        file_len(&root.join("ingest.wal")),
        dir_len(&root.join("dedup")),
        hist.percentile(0.50),
        hist.percentile(0.95),
        hist.percentile(0.99),
        hist.max_us,
        backpressure_us
    );
}

fn hour(root: &Path, seconds: u64, batch: usize) {
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root).expect("root");
    let metrics_path = root.join("metrics.jsonl");
    let mut metrics = File::create(&metrics_path).expect("metrics");
    let mut store = Store::open(production(root, batch)).expect("open");
    let started = Instant::now();
    let mut next_sample = started + Duration::from_secs(60);
    let mut index = 0u64;
    let mut duplicates = 0u64;
    let mut backpressure = 0u64;
    let mut backpressure_us = 0u128;
    let mut hist = Hist {
        buckets: [0; 64],
        max_us: 0,
    };
    let mut last_cpu = cpu_ticks();
    let compact_every: u64 = std::env::var("CAPTURE_V2_COMPACT_EVERY_S")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut next_compact_s = compact_every;
    let mut compact_ms = 0u128;
    let mut compact_batches = 0usize;
    let deadline = started + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        let burst = index % 120_000 < 5_000;
        let kind = match index % 40 {
            0 => "book",
            1 => "trade",
            _ => "price_change",
        };
        let received = TAPE_ORIGIN_US + started.elapsed().as_micros() as i64;
        let mut ev = event(index, kind, received);
        if index % 100 == 0 && index > 0 {
            ev.event_id = format!("ev-{}", index - 1);
        }
        let one = Instant::now();
        match store.push(ev) {
            Ok(_) => {
                hist.add(one.elapsed().as_micros());
                index += 1;
            }
            Err(capture_v2::Error::Duplicate(_)) => {
                duplicates += 1;
                index += 1;
            }
            Err(capture_v2::Error::Backpressure(_, _)) => {
                backpressure += 1;
                backpressure_us += one.elapsed().as_micros().max(1_000);
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => panic!("{err}"),
        }
        if !burst {
            // About 2_000 unique events/s outside the burst window.
            if index % 200 == 0 {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        if compact_every > 0 && started.elapsed().as_secs() >= next_compact_s {
            let compact_started = Instant::now();
            let report = store.compact_open().expect("compact_open");
            compact_ms += compact_started.elapsed().as_millis();
            compact_batches += report.batches;
            next_compact_s += compact_every;
        }
        if Instant::now() >= next_sample {
            let _ = store.checkpoint().expect("checkpoint");
            let cpu = cpu_ticks();
            let line = format!(
                "{{\"t_s\":{},\"vm_rss_kib\":{},\"vm_hwm_kib\":{},\"cpu_ticks\":{},\"wal_bytes\":{},\"dedup_bytes\":{},\"bloom_bytes\":262144,\"accepted\":{},\"duplicates\":{},\"backpressure\":{},\"backpressure_us\":{},\"wal_fsyncs\":{},\"dedup_fsyncs\":{},\"sealed_rows\":{},\"sealed_files\":{},\"unsealed_bytes\":{},\"oldest_unsealed_ms\":{},\"p50_us\":{},\"p95_us\":{},\"p99_us\":{},\"max_us\":{},\"compact_ms\":{},\"compact_batches\":{}}}\n",
                started.elapsed().as_secs(),
                vm_rss_kib(),
                vm_hwm_kib(),
                cpu.saturating_sub(last_cpu),
                file_len(&root.join("ingest.wal")),
                dir_len(&root.join("dedup")),
                store.stats().accepted,
                duplicates,
                backpressure,
                backpressure_us,
                store.stats().wal_fsyncs,
                store.stats().dedup_fsyncs,
                store.stats().sealed_rows,
                store.stats().sealed_files,
                store.stats().unsealed_bytes,
                store.stats().oldest_unsealed_ms,
                hist.percentile(0.50),
                hist.percentile(0.95),
                hist.percentile(0.99),
                hist.max_us,
                compact_ms,
                compact_batches
            );
            metrics.write_all(line.as_bytes()).expect("metrics");
            metrics.sync_all().expect("metrics sync");
            last_cpu = cpu;
            next_sample += Duration::from_secs(60);
        }
    }
    let stats = store.shutdown().expect("shutdown");
    println!(
        "hour_s={seconds} generated={index} duplicates={duplicates} accepted={} sealed_rows={} sealed_files={} rejected_backpressure={backpressure} backpressure_us={backpressure_us} wal_fsyncs={} dedup_fsyncs={} wal_bytes={} dedup_bytes={} vm_hwm_kib={} p50_us={} p95_us={} p99_us={} max_us={} compact_ms={compact_ms} compact_batches={compact_batches} elapsed_ms={} metrics={}",
        stats.accepted,
        stats.sealed_rows,
        stats.sealed_files,
        stats.wal_fsyncs,
        stats.dedup_fsyncs,
        file_len(&root.join("ingest.wal")),
        dir_len(&root.join("dedup")),
        vm_hwm_kib(),
        hist.percentile(0.50),
        hist.percentile(0.95),
        hist.percentile(0.99),
        hist.max_us,
        started.elapsed().as_millis(),
        metrics_path.display()
    );
}

fn lowrate(root: &Path) {
    let _ = fs::remove_dir_all(root);
    let mut cfg = production(root, 16);
    cfg.seal_max_age_ms = 500;
    cfg.seal_flush_rows = 100_000;
    cfg.target_bytes = u64::MAX / 4;
    let mut store = Store::open(cfg).expect("open");
    for index in 0..12 {
        let mut ev = event(index, "price_change", TAPE_ORIGIN_US + index as i64);
        ev.token_id = Some(format!("quiet-{index}"));
        store.push(ev).expect("push");
    }
    let started = Instant::now();
    let mut sealed_rows = 0u64;
    while started.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(100));
        store.checkpoint().expect("checkpoint");
        sealed_rows = store.stats().sealed_rows;
        if sealed_rows == 12 {
            break;
        }
    }
    let age_ms = started.elapsed().as_millis();
    let files = store.stats().sealed_files;
    let stats = store.shutdown().expect("shutdown");
    println!(
        "lowrate sealed_during_run={sealed_rows} sealed_files={files} sealed_rows={} elapsed_ms={age_ms} wal_bytes={}",
        stats.sealed_rows,
        file_len(&root.join("ingest.wal"))
    );
    if sealed_rows != 12 || age_ms > 2_000 {
        exit(1);
    }
}

fn pressure(root: &Path) {
    let _ = fs::remove_dir_all(root);
    let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
    let hold = gate.lock().expect("gate");
    let mut cfg = production(root, 16);
    cfg.sealer_gate = Some(std::sync::Arc::clone(&gate));
    cfg.unsealed_max_bytes = 800;
    cfg.seal_max_age_ms = 60_000;
    cfg.seal_flush_rows = 1_000_000;
    cfg.target_bytes = u64::MAX / 4;
    cfg.seal_queue_bound = 4;
    let mut store = Store::open(cfg).expect("open");
    let mut accepted = 0u64;
    let mut blocked = 0u64;
    for index in 0..40 {
        match store.push(event(index, "price_change", TAPE_ORIGIN_US + index as i64)) {
            Ok(_) => accepted += 1,
            Err(capture_v2::Error::Backpressure(_, _)) => blocked += 1,
            Err(err) => panic!("{err}"),
        }
    }
    drop(hold);
    let mut resumed = 0u64;
    for index in 1_000..1_020 {
        for _ in 0..40 {
            match store.push(event(index, "price_change", TAPE_ORIGIN_US + index as i64)) {
                Ok(_) => {
                    resumed += 1;
                    break;
                }
                Err(capture_v2::Error::Backpressure(_, _)) => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => panic!("{err}"),
            }
        }
    }
    let stats = store.shutdown().expect("shutdown");
    println!(
        "pressure accepted_before={accepted} blocked={blocked} resumed={resumed} sealed_rows={} backpressure_events={}",
        stats.sealed_rows, stats.backpressure_events
    );
    if blocked == 0 || resumed == 0 || stats.sealed_rows < accepted {
        exit(1);
    }
}

fn exit_pending(root: &Path) {
    let _ = fs::remove_dir_all(root);
    let mut cfg = production(root, 10_000);
    cfg.wal_sync_every = 1;
    let mut store = Store::open(cfg).expect("open");
    for index in 0..20 {
        store
            .push(event(index, "price_change", TAPE_ORIGIN_US + index as i64))
            .expect("push");
    }
    // Skip Drop flush. WAL is synced. The dedup batch is still pending.
    exit(0);
}

fn ack_loop(root: &Path) {
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root).ok();
    let mut cfg = production(root, 10_000);
    cfg.wal_sync_every = 1_000_000;
    cfg.wal_sync_max_age_us = 0;
    let mut store = Store::open(cfg).expect("open");
    let mut acked = 0u64;
    for index in 0.. {
        store
            .push(event(index, "price_change", TAPE_ORIGIN_US + index as i64))
            .expect("push");
        if index % 8 == 7 {
            store.sync_durable().expect("sync");
            acked = index + 1;
            let path = root.join("acked.txt");
            let tmp = root.join("acked.txt.tmp");
            fs::write(&tmp, format!("{acked}\n")).expect("ack");
            fs::rename(&tmp, &path).expect("rename");
        }
    }
}

fn vm_field(name: &str) -> u64 {
    let text = fs::read_to_string("/proc/self/status").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn vm_hwm_kib() -> u64 {
    vm_field("VmHWM:")
}

fn vm_rss_kib() -> u64 {
    vm_field("VmRSS:")
}

fn cpu_ticks() -> u64 {
    let text = fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = text.split_once(')').map(|(_, rest)| rest).unwrap_or("");
    let mut fields = rest.split_whitespace();
    let utime: u64 = fields.nth(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    utime + stime
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn book_rows_carry_pair_levels_for_yes_and_no() {
        let yes = event(0, "book", TAPE_ORIGIN_US);
        assert_eq!(yes.condition_id.as_deref(), Some("0xcond"));
        assert_eq!(yes.token_id.as_deref(), Some("yes"));
        let bids: Vec<(String, String)> =
            serde_json::from_str(yes.bids_json.as_deref().unwrap()).unwrap();
        let asks: Vec<(String, String)> =
            serde_json::from_str(yes.asks_json.as_deref().unwrap()).unwrap();
        assert!(!bids.is_empty() && !asks.is_empty());
        assert!(bids[0].0.contains('.') && asks[0].0.contains('.'));
        let no = event(1, "book", TAPE_ORIGIN_US + 3_600_000_000);
        assert_eq!(no.token_id.as_deref(), Some("no"));
        let parsed: Vec<(String, String)> =
            serde_json::from_str(no.asks_json.as_deref().unwrap()).unwrap();
        assert!(!parsed.is_empty());
        let trade = event(3, "trade", TAPE_ORIGIN_US);
        assert!(trade.bids_json.is_none());
        assert!(trade.price.is_some() && trade.size.is_some());
    }
}

fn dir_len(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            total += file_len(&path);
        }
    }
    total
}
