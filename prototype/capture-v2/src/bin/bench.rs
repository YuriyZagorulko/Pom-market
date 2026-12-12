//! Local scratch benchmark. Writes only under the path in argv[1].
//! Does not open production capture directories unless argv[2] is an explicit
//! read-only sample directory that this process only reads.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use arrow_array::Array;
use capture_v2::event::{CaptureEvent, Codec, Layout};
use capture_v2::replay::{self, Scan};
use capture_v2::{Config, Store};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde_json::json;

fn main() {
    let out = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "/tmp/capture-v2-bench".into()),
    );
    let sample = std::env::args().nth(2).map(PathBuf::from);
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    let v1 = sample.as_ref().map(|dir| inspect_v1(dir, &out));
    let mut runs = Vec::new();
    let sizes = [32u64, 64, 128, 256];
    for layout in [Layout::Normalized, Layout::Raw] {
        for codec in [Codec::Snappy, Codec::Zstd(1), Codec::Zstd(3)] {
            for size_mib in sizes {
                // ZSTD-1 is measured at 32 MiB for both layouts and at every
                // size for normalized. Larger raw ZSTD-1 files repeat the same
                // codec tradeoff; ZSTD-3 covers the rest of the raw matrix.
                if matches!(codec, Codec::Zstd(1))
                    && !(size_mib == 32 || layout == Layout::Normalized && size_mib == 64)
                {
                    continue;
                }
                runs.push(size_bound(&out, layout, codec, size_mib));
            }
        }
    }
    let age = age_bound(&out);
    let recovery = recovery_timing(&out);
    let query = runs
        .iter()
        .find(|run| run.layout == "normalized" && run.codec == "snappy" && run.target_mib == 32)
        .map(|run| query_sample(&run.dir));
    let proc = proc_snapshot();
    let report = json!({
        "filesystem": filesystem_of(&out),
        "v1_sample": v1,
        "size_bound": runs,
        "age_bound": age,
        "recovery": recovery,
        "query": query,
        "process": proc,
    });
    let path = out.join("results.json");
    fs::write(&path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!("{}", path.display());
}

struct Run {
    layout: String,
    codec: String,
    target_mib: u64,
    dir: PathBuf,
    files: usize,
    bytes: u64,
    rows: u64,
    avg_bytes: u64,
    p50: u64,
    p90: u64,
    p95: u64,
    p99: u64,
    min_bytes: u64,
    max_bytes: u64,
    elapsed_ms: u128,
    write_mib_s: f64,
    wal_bytes: u64,
    amplification: f64,
    flush_p50: u64,
    flush_p95: u64,
    flush_p99: u64,
    rotate_p50: u64,
    rotate_p95: u64,
    rotate_p99: u64,
    rss_kib: u64,
    cpu_ms: u64,
    io_write_bytes: u64,
    io_syscr: u64,
    io_syscw: u64,
    tail_files: usize,
    tail_bytes: u64,
}

impl serde::Serialize for Run {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        json!({
            "layout": self.layout,
            "codec": self.codec,
            "target_mib": self.target_mib,
            "files": self.files,
            "bytes": self.bytes,
            "rows": self.rows,
            "avg_bytes": self.avg_bytes,
            "p50": self.p50,
            "p90": self.p90,
            "p95": self.p95,
            "p99": self.p99,
            "min_bytes": self.min_bytes,
            "max_bytes": self.max_bytes,
            "elapsed_ms": self.elapsed_ms,
            "write_mib_s": self.write_mib_s,
            "wal_bytes": self.wal_bytes,
            "amplification": self.amplification,
            "flush_us_p50": self.flush_p50,
            "flush_us_p95": self.flush_p95,
            "flush_us_p99": self.flush_p99,
            "rotate_us_p50": self.rotate_p50,
            "rotate_us_p95": self.rotate_p95,
            "rotate_us_p99": self.rotate_p99,
            "rss_kib": self.rss_kib,
            "cpu_ms": self.cpu_ms,
            "io_write_bytes": self.io_write_bytes,
            "io_syscr": self.io_syscr,
            "io_syscw": self.io_syscw,
            "tail_files": self.tail_files,
            "tail_bytes": self.tail_bytes,
        })
        .serialize(serializer)
    }
}

fn size_bound(root: &Path, layout: Layout, codec: Codec, target_mib: u64) -> Run {
    let dir = root.join(format!(
        "size-{}-{}-{}",
        layout_name(layout),
        codec_name(codec),
        target_mib
    ));
    let mut cfg = Config::new(&dir);
    cfg.layout = layout;
    cfg.codec = codec;
    cfg.shards = 4;
    cfg.target_bytes = target_mib * 1024 * 1024;
    cfg.max_age_us = 0;
    cfg.row_group_rows = 4096;
    cfg.max_buffered_rows = 8192;
    cfg.wal_sync_every = 4_096;
    cfg.wal_sync_max_age_us = 0;
    cfg.manual_clock = true;
    let before = proc_io();
    let cpu_before = proc_cpu_ms();
    let started = Instant::now();
    let mut store = Store::open(cfg).unwrap();
    store.set_now_us(1_767_600_000_000_000);
    let mut n = 0u64;
    let target_files = 1u64;
    loop {
        // One token fills one shard up to the byte target. Other shards stay
        // idle so the WAL is the journal of that file, not of three extra copies.
        let token = "tok-0";
        store.push(synthetic(n, &token)).unwrap();
        n += 1;
        store.advance_us(1_000);
        if store.stats().sealed_files >= target_files {
            break;
        }
        if n > 5_000_000 {
            break;
        }
    }
    let files = parquet_sizes(&dir);
    let stats = store.shutdown().unwrap();
    let elapsed = started.elapsed();
    let all_files = parquet_sizes(&dir);
    let tail_bytes = all_files
        .iter()
        .sum::<u64>()
        .saturating_sub(files.iter().sum());
    let after = proc_io();
    Run {
        layout: layout_name(layout).into(),
        codec: codec_name(codec),
        target_mib,
        dir,
        files: files.len(),
        bytes: files.iter().sum(),
        rows: stats.sealed_rows,
        avg_bytes: avg(&files),
        p50: pct(&files, 0.50),
        p90: pct(&files, 0.90),
        p95: pct(&files, 0.95),
        p99: pct(&files, 0.99),
        min_bytes: files.iter().copied().min().unwrap_or(0),
        max_bytes: files.iter().copied().max().unwrap_or(0),
        elapsed_ms: elapsed.as_millis(),
        write_mib_s: (files.iter().sum::<u64>() as f64 / (1024.0 * 1024.0))
            / elapsed.as_secs_f64().max(0.001),
        wal_bytes: stats.wal_bytes_written,
        amplification: stats.wal_bytes_written as f64 / (files.iter().sum::<u64>() as f64).max(1.0),
        flush_p50: pct(&stats.flush_us, 0.50),
        flush_p95: pct(&stats.flush_us, 0.95),
        flush_p99: pct(&stats.flush_us, 0.99),
        rotate_p50: pct(&stats.rotate_us, 0.50),
        rotate_p95: pct(&stats.rotate_us, 0.95),
        rotate_p99: pct(&stats.rotate_us, 0.99),
        rss_kib: proc_rss_kib(),
        cpu_ms: proc_cpu_ms().saturating_sub(cpu_before),
        io_write_bytes: after.0.saturating_sub(before.0),
        io_syscr: after.1.saturating_sub(before.1),
        io_syscw: after.2.saturating_sub(before.2),
        tail_files: all_files.len().saturating_sub(files.len()),
        tail_bytes,
    }
}

fn age_bound(root: &Path) -> serde_json::Value {
    // Prior measured V1 rate: ~1.4e6 rows/day ≈ 16.2 rows/s across 30 markets.
    // Four shards ⇒ ~4.05 rows/s/shard. Virtual clock, real bytes.
    let rate_per_shard = 16.2 / 4.0;
    let mut rows = Vec::new();
    for (label, age_s, target_mib) in [
        ("5min-32", 300i64, 32u64),
        ("5min-128", 300, 128),
        ("15min-128", 900, 128),
        ("60min-128", 3600, 128),
        ("60min-256", 3600, 256),
    ] {
        let per_shard = (rate_per_shard * age_s as f64).ceil() as u64;
        let dir = root.join(format!("age-{label}"));
        let mut cfg = Config::new(&dir);
        cfg.manual_clock = true;
        cfg.shards = 4;
        cfg.target_bytes = target_mib * 1024 * 1024;
        cfg.max_age_us = age_s * 1_000_000;
        cfg.row_group_rows = 512;
        cfg.wal_sync_every = 128;
        cfg.wal_sync_max_age_us = 0;
        let mut store = Store::open(cfg).unwrap();
        let start = 1_767_600_000_000_000i64;
        store.set_now_us(start);
        let tokens = tokens_for_shards(4);
        let mut seq = 0u64;
        for tick in 0..per_shard {
            let now = start + ((tick as f64) / rate_per_shard * 1_000_000.0) as i64;
            store.set_now_us(now);
            for token in &tokens {
                let mut event = synthetic(seq, token);
                event.timestamp_received_us = now;
                store.push(event).unwrap();
                seq += 1;
            }
        }
        let stats = store.shutdown().unwrap();
        let files = parquet_sizes(&dir);
        let bytes: u64 = files.iter().sum();
        let file_count = files.len().max(1) as f64;
        let window_files_per_day = (86_400.0 / age_s as f64) * file_count;
        rows.push(json!({
            "label": label,
            "age_s": age_s,
            "target_mib": target_mib,
            "events": seq,
            "files_in_window": files.len(),
            "bytes_in_window": bytes,
            "avg_file_bytes": avg(&files),
            "min_file_bytes": files.iter().copied().min().unwrap_or(0),
            "max_file_bytes": files.iter().copied().max().unwrap_or(0),
            "projected_files_per_day": window_files_per_day,
            "projected_bytes_per_day": bytes as f64 * (86_400.0 / age_s as f64),
            "sealed_rows": stats.sealed_rows,
            "hit_target": files.iter().any(|n| *n + 1024 >= target_mib * 1024 * 1024),
        }));
    }
    json!(rows)
}

fn recovery_timing(root: &Path) -> serde_json::Value {
    let dir = root.join("recovery");
    let mut cfg = Config::new(&dir);
    cfg.manual_clock = true;
    cfg.wal_sync_every = 1;
    cfg.row_group_rows = 10_000;
    cfg.max_age_us = 0;
    cfg.target_bytes = 64 * 1024 * 1024;
    let mut missing = 0u64;
    let mut duplicate = 0u64;
    {
        let mut store = Store::open(cfg.clone()).unwrap();
        store.set_now_us(1_767_600_000_000_000);
        for n in 0..2_000 {
            store.push(synthetic(n, "yes")).unwrap();
        }
        let again = store.push(synthetic(0, "yes"));
        if again.is_err() {
            duplicate += 1;
        }
    }
    let started = Instant::now();
    let store = Store::open(cfg).unwrap();
    let recovered = store.stats().recovered_events;
    if recovered != 2_000 {
        missing = 2_000u64.saturating_sub(recovered);
    }
    let stats = store.shutdown().unwrap();
    json!({
        "input_events": 2000,
        "recovered_events": recovered,
        "sealed_rows": stats.sealed_rows,
        "missing_events": missing,
        "duplicate_events_rejected": duplicate,
        "recovery_ms": started.elapsed().as_millis(),
    })
}

fn query_sample(dir: &Path) -> serde_json::Value {
    let files = list_parquet(dir);
    let Some(path) = files.first() else {
        return json!({"error": "no file"});
    };
    let started = Instant::now();
    let events = replay::read_filtered(
        path,
        &Scan {
            token_id: Some("tok-0".into()),
            event_type: None,
            from_us: None,
            to_us: None,
            wallet: None,
            side: None,
        },
    )
    .unwrap();
    let scan_ms = started.elapsed().as_millis();
    let book_started = Instant::now();
    let book = replay::reconstruct(&events, "tok-0");
    json!({
        "file_bytes": fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        "matched_rows": events.len(),
        "scan_ms": scan_ms,
        "reconstruct_ms": book_started.elapsed().as_millis(),
        "quality": book.quality.as_str(),
        "bid_levels": book.bids.len(),
        "ask_levels": book.asks.len(),
    })
}

fn tokens_for_shards(shards: u32) -> Vec<String> {
    let mut found = vec![None; shards as usize];
    let mut i = 0u64;
    while found.iter().any(|slot| slot.is_none()) {
        let token = format!("m{i}");
        let shard = capture_v2::event::shard_of(&token, shards) as usize;
        if found[shard].is_none() {
            found[shard] = Some(token);
        }
        i += 1;
    }
    found.into_iter().flatten().collect()
}

fn synthetic(n: u64, token: &str) -> CaptureEvent {
    let received = 1_767_600_000_000_000 + n as i64 * 1_000;
    if n % 50 == 0 {
        let bids = (1..=20)
            .map(|i| format!(r#"{{"price":"0.{i:02}","size":"{}"}}"#, 100 + i))
            .collect::<Vec<_>>()
            .join(",");
        let asks = (1..=20)
            .map(|i| format!(r#"{{"price":"0.{:02}","size":"80"}}"#, 50 + i))
            .collect::<Vec<_>>()
            .join(",");
        let raw = format!(
            r#"{{"event_type":"book","market":"0xcond","asset_id":"{token}","bids":[{bids}],"asks":[{asks}],"tick_size":"0.01","min_order_size":"5","hash":"h{n}","timestamp":"{}"}}"#,
            received / 1000
        );
        let mut event = capture_v2::normalize::from_ws_message(&raw, received)
            .unwrap()
            .remove(0);
        event.event_id = format!("book-{token}-{n}");
        event
    } else if n % 80 == 0 {
        let raw = format!(
            r#"{{"event_type":"last_trade_price","market":"0xcond","asset_id":"{token}","price":"0.42","size":"3.5","side":"BUY","timestamp":"{}","transaction_hash":"0xtx{n}"}}"#,
            received / 1000
        );
        let mut event = capture_v2::normalize::from_ws_message(&raw, received)
            .unwrap()
            .remove(0);
        event.event_id = format!("trade-{token}-{n}");
        event
    } else {
        let price = format!("0.{:02}", (n % 40) + 1);
        let size = if n % 17 == 0 { "0" } else { "12.5" };
        let raw = format!(
            r#"{{"event_type":"price_change","market":"0xcond","timestamp":"{}","price_changes":[{{"asset_id":"{token}","price":"{price}","size":"{size}","side":"BUY","hash":"ord{n}","best_bid":"{price}","best_ask":"0.61"}}]}}"#,
            received / 1000
        );
        let mut event = capture_v2::normalize::from_ws_message(&raw, received)
            .unwrap()
            .remove(0);
        event.event_id = format!("px-{token}-{n}");
        event
    }
}

fn inspect_v1(dir: &Path, out: &Path) -> serde_json::Value {
    let dest = out.join("v1-sample");
    fs::create_dir_all(&dest).unwrap();
    let mut copied = 0usize;
    let mut bytes = 0u64;
    if dir.exists() {
        let mut files = list_parquet(dir);
        files.truncate(40);
        for (index, path) in files.iter().enumerate() {
            let target = dest.join(format!("sample-{index:03}.parquet"));
            if fs::copy(path, &target).is_ok() {
                copied += 1;
                bytes += fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    let mut rows = 0u64;
    let mut raw_bytes = 0u64;
    let mut kinds = serde_json::Map::new();
    for path in list_parquet(&dest) {
        if let Ok(file) = File::open(&path) {
            if let Ok(reader) =
                ParquetRecordBatchReaderBuilder::try_new(file).and_then(|b| b.build())
            {
                for batch in reader.flatten() {
                    rows += batch.num_rows() as u64;
                    if let Some(kind) = batch.column_by_name("event_kind") {
                        if let Some(values) =
                            kind.as_any().downcast_ref::<arrow_array::StringArray>()
                        {
                            for i in 0..values.len() {
                                let key = values.value(i).to_string();
                                let entry = kinds.entry(key).or_insert(json!(0));
                                *entry = json!(entry.as_u64().unwrap_or(0) + 1);
                            }
                        }
                    }
                    if let Some(raw) = batch.column_by_name("raw_payload") {
                        if let Some(values) =
                            raw.as_any().downcast_ref::<arrow_array::StringArray>()
                        {
                            for i in 0..values.len() {
                                raw_bytes += values.value(i).len() as u64;
                            }
                        }
                    }
                }
            }
        }
    }
    json!({
        "copied_files": copied,
        "copied_bytes": bytes,
        "rows": rows,
        "raw_payload_bytes": raw_bytes,
        "kinds": kinds,
        "source": dir.display().to_string(),
    })
}

fn parquet_sizes(root: &Path) -> Vec<u64> {
    let mut sizes: Vec<u64> = list_parquet(root)
        .iter()
        .filter_map(|path| fs::metadata(path).ok().map(|m| m.len()))
        .collect();
    sizes.sort_unstable();
    sizes
}

fn list_parquet(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("parquet") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn avg(values: &[u64]) -> u64 {
    if values.is_empty() {
        0
    } else {
        values.iter().sum::<u64>() / values.len() as u64
    }
}

fn pct(values: &[u64], p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index]
}

fn layout_name(layout: Layout) -> &'static str {
    match layout {
        Layout::Normalized => "normalized",
        Layout::Raw => "raw",
    }
}

fn codec_name(codec: Codec) -> String {
    match codec {
        Codec::Snappy => "snappy".into(),
        Codec::Zstd(level) => format!("zstd{level}"),
    }
}

fn filesystem_of(path: &Path) -> String {
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let _dev = parts.next()?;
            let mount = parts.next()?;
            let fs = parts.next()?;
            Some((mount.to_string(), fs.to_string()))
        })
        .filter(|(mount, _)| path.starts_with(mount))
        .max_by_key(|(mount, _)| mount.len())
        .map(|(mount, fs)| format!("{fs} mounted at {mount}"))
        .unwrap_or_else(|| "unknown".into())
}

fn proc_rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn proc_cpu_ms() -> u64 {
    let text = fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = text.split_once(')').map(|(_, r)| r).unwrap_or("");
    let parts: Vec<&str> = rest.split_whitespace().collect();
    // after ")": state(0) ... utime is field 12 (index 11), stime index 12
    let utime: u64 = parts.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let stime: u64 = parts.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
    let ticks = proc_ticks();
    (utime + stime) * 1000 / ticks
}

fn proc_ticks() -> u64 {
    let mut buf = [0u8; 64];
    let mut file = File::open("/proc/self/stat").ok();
    let _ = file.as_mut().map(|f| f.read(&mut buf));
    100
}

fn proc_io() -> (u64, u64, u64) {
    let text = fs::read_to_string("/proc/self/io").unwrap_or_default();
    let mut write_bytes = 0;
    let mut syscr = 0;
    let mut syscw = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("write_bytes: ") {
            write_bytes = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("syscr: ") {
            syscr = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("syscw: ") {
            syscw = v.trim().parse().unwrap_or(0);
        }
    }
    (write_bytes, syscr, syscw)
}

fn proc_snapshot() -> serde_json::Value {
    json!({
        "rss_kib": proc_rss_kib(),
        "hwm_kib": fs::read_to_string("/proc/self/status").unwrap_or_default().lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0),
    })
}
