//! Short ingest probe. Prints peak RSS for one process, not the old matrix.

use std::fs;
use std::time::Instant;

use capture_v2::event::CaptureEvent;
use capture_v2::store::{Config, Store};

fn main() {
    let root = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/capture-v2-rss".into());
    let count: usize = std::env::args()
        .nth(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(20_000);
    let _ = fs::remove_dir_all(&root);
    let mut cfg = Config::production(&root);
    cfg.wal_sync_every = 64;
    cfg.row_group_rows = 2_048;
    cfg.target_bytes = 8 * 1024 * 1024;
    cfg.max_age_us = 6 * 60 * 60 * 1_000_000;
    let started = Instant::now();
    let mut store = Store::open(cfg).expect("open");
    for index in 0..count {
        let raw = format!(
            r#"{{"event_type":"price_change","market":"0xcond","asset_id":"tok-{}","price":"0.42","size":"15.5","side":"BUY","hash":"abc","timestamp":"1757908892351"}}"#,
            index % 30
        );
        let mut event = CaptureEvent::skeleton(
            "clob_ws",
            "price_change",
            &raw,
            1_700_000_000_000_000 + index as i64,
        );
        event.event_id = format!("probe-{index}");
        event.token_id = Some(format!("tok-{}", index % 30));
        event.price = Some("0.42".into());
        event.size = Some("15.5".into());
        event.side = Some("BUY".into());
        store.push(event).expect("push");
    }
    let stats = store.shutdown().expect("shutdown");
    let hwm = vm_hwm_kib();
    println!(
        "events={} sealed_rows={} sealed_files={} elapsed_ms={} vm_hwm_kib={} seal_thread_set={}",
        count,
        stats.sealed_rows,
        stats.sealed_files,
        started.elapsed().as_millis(),
        hwm,
        !stats.seal_thread.is_empty()
    );
}

fn vm_hwm_kib() -> u64 {
    let text = fs::read_to_string("/proc/self/status").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}
