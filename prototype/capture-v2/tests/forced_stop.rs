//! Real process termination. Distinct from the in-process crash tests.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use capture_v2::replay;
use capture_v2::store::{Config, Store};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ingestprobe")
}

fn sealed(dir: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(".seal.json") {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let rel = value["path"].as_str().unwrap();
            ids.extend(replay::event_ids(&dir.join(rel)).unwrap());
        }
    }
    ids.sort();
    ids
}

#[test]
fn process_exit_with_a_pending_dedup_batch_recovers_from_the_wal_once() {
    let dir = std::env::temp_dir().join(format!("capv2-exit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let status = Command::new(bin())
        .args(["exit-pending", dir.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    let store = Store::open(Config::new(&dir)).unwrap();
    let stats = store.shutdown().unwrap();
    assert_eq!(stats.recovered_events, 20);
    let ids = sealed(&dir);
    assert_eq!(ids.len(), 20);
    let again = Store::open(Config::new(&dir)).unwrap();
    let second = again.shutdown().unwrap();
    assert_eq!(second.recovered_events, 0);
    assert_eq!(sealed(&dir).len(), 20);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn kill_minus_nine_keeps_only_events_acked_by_sync_durable() {
    let dir = std::env::temp_dir().join(format!("capv2-kill-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut child = Command::new(bin())
        .args(["ack-loop", dir.to_str().unwrap()])
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(800));
    let killed = Command::new("kill")
        .args(["-9", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let _ = child.wait();
    let acked: u64 = fs::read_to_string(dir.join("acked.txt"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    assert!(
        acked > 0,
        "the child must sync at least one batch before the kill"
    );
    let store = Store::open(Config::new(&dir)).unwrap();
    let stats = store.shutdown().unwrap();
    assert!(stats.recovered_events + stats.sealed_rows >= acked);
    let ids = sealed(&dir);
    assert!(ids.len() as u64 >= acked);
    let unique = {
        let mut copy = ids.clone();
        copy.dedup();
        copy.len()
    };
    assert_eq!(unique, ids.len());
    let again = Store::open(Config::new(&dir)).unwrap();
    assert_eq!(again.shutdown().unwrap().recovered_events, 0);
    let _ = fs::remove_dir_all(&dir);
}
