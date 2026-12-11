//! Capture V2 recorder. The store lives in `<capture dir>/v2`.
//!
//! V1 parquet files in the parent directory are not opened, moved, or deleted.
//! A missing HDD marker fails startup when either mount-guard variable is `1`.
//! The process does not substitute another directory.
//!
//! Reconnects are handled in bounded batches (`RECONNECT_BATCH`). A batch that
//! ends on a socket error is logged in `status.json` and the next batch starts.
//! The process stops only when `stop` is set, the mount check fails, or a
//! write fails for a reason other than a transient socket error.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::collector::{self, CollectLimit};
use crate::retention::{self, Budget, StoredFile};
use crate::store::{Config, Store};

pub const MARKER_NAME: &str = ".pommarket_hdd_mounted";
/// Socket failures inside one collector call. The outer loop starts another call.
pub const RECONNECT_BATCH: u32 = 32;

pub fn v2_dir(capture_dir: &Path) -> PathBuf {
    capture_dir.join("v2")
}

pub fn mount_guard_enabled() -> bool {
    std::env::var("CAPTURE_V2_MOUNT_GUARD").ok().as_deref() == Some("1")
        || std::env::var("CLOB_CAPTURE_MOUNT_GUARD").ok().as_deref() == Some("1")
}

/// Fail closed when the capture directory is supposed to be the HDD mount.
/// This process does not create the marker.
pub fn require_marker(capture_dir: &Path) -> Result<(), String> {
    if !mount_guard_enabled() {
        return Ok(());
    }
    let marker = capture_dir.join(MARKER_NAME);
    if marker.is_file() {
        Ok(())
    } else {
        Err(format!(
            "capture HDD marker {} is missing",
            marker.display()
        ))
    }
}

/// One reconnect batch. `max_reconnects` is finite. Backoff is capped by
/// [`crate::collector::backoff_shift`].
pub fn continuous_limit(stop: Arc<AtomicBool>) -> CollectLimit {
    CollectLimit {
        max_messages: u64::MAX,
        max_reconnects: RECONNECT_BATCH,
        ping_every: Duration::from_secs(10),
        read_timeout: Duration::from_secs(30),
        backoff_floor: Duration::from_millis(50),
        stop,
    }
}

fn transient_socket(err: &str) -> bool {
    let err = err.to_ascii_lowercase();
    err.contains("reconnect batch exhausted")
        || err.contains("connection")
        || err.contains("timed")
        || err.contains("handshake")
        || err.contains("protocol")
        || err.contains("reset")
        || err.contains("refused")
        || err.contains("unable to connect")
        || err == "eof"
}

struct StatusNote<'a> {
    phase: &'a str,
    detail: &'a str,
    subscriptions: usize,
    reconnects: u64,
    last_event_id: &'a str,
    last_message_ms: Option<i64>,
    durable_seq: i64,
    wal_outstanding_bytes: u64,
    dedup_pending: u64,
    retention_removed: u64,
}

fn status_note<'a>(
    phase: &'a str,
    detail: &'a str,
    stats: &'a crate::store::StoreStats,
    last_event_id: &'a str,
    durable_seq: i64,
    reconnects: u64,
    retention_removed: u64,
    subscriptions: usize,
    last_message_ms: Option<i64>,
) -> StatusNote<'a> {
    StatusNote {
        phase,
        detail,
        subscriptions,
        reconnects,
        last_event_id,
        last_message_ms,
        durable_seq,
        wal_outstanding_bytes: stats.wal_outstanding_bytes,
        dedup_pending: stats.dedup_pending,
        retention_removed,
    }
}

fn write_status(root: &Path, note: &StatusNote<'_>) {
    let free = crate::compact::live_free_bytes(root).unwrap_or(0);
    let used = directory_bytes(root);
    let replay = replay_in_progress(root);
    let body = format!(
        "{{\"phase\":{phase:?},\"detail\":{detail:?},\"batch\":{batch},\"backoff_shift_cap\":5,\"subscriptions\":{subs},\"reconnects\":{reconnects},\"last_event_id\":{last:?},\"last_message_ms\":{last_ms},\"last_durable_seq\":{seq},\"wal_outstanding_bytes\":{wal},\"dedup_pending\":{dedup},\"free_bytes\":{free},\"storage_bytes\":{used},\"retention_removed\":{removed},\"replay_active\":{replay}}}\n",
        phase = note.phase,
        detail = note.detail,
        batch = RECONNECT_BATCH,
        subs = note.subscriptions,
        reconnects = note.reconnects,
        last = note.last_event_id,
        last_ms = note
            .last_message_ms
            .map(|value| value.to_string())
            .unwrap_or_else(|| "null".into()),
        seq = note.durable_seq,
        wal = note.wal_outstanding_bytes,
        dedup = note.dedup_pending,
        removed = note.retention_removed,
        replay = replay,
    );
    let _ = crate::store::write_status(&root.join("status.json"), body.as_bytes());
}

fn directory_bytes(root: &Path) -> u64 {
    crate::store::walk_public(root)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .sum()
}

pub fn run_socket(
    capture_dir: &Path,
    url: &str,
    tokens: &[String],
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    run_socket_with(capture_dir, url, tokens, stop, RECONNECT_BATCH, Duration::from_millis(50))
}

fn run_socket_with(
    capture_dir: &Path,
    url: &str,
    tokens: &[String],
    stop: Arc<AtomicBool>,
    batch: u32,
    backoff_floor: Duration,
) -> Result<(), String> {
    require_marker(capture_dir)?;
    let root = v2_dir(capture_dir);
    std::fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let mut store = Store::open(Config::production(&root)).map_err(|err| err.to_string())?;
    let mut last_event = String::new();
    let mut last_message_ms: Option<i64> = None;
    let mut last_seq = -1i64;
    let mut durable_seq = -1i64;
    let mut reconnects = 0u64;
    let mut retention_removed = 0u64;
    let subscriptions = tokens.len();
    write_status(
        &root,
        &status_note(
            "starting",
            "",
            store.stats(),
            &last_event,
            durable_seq,
            0,
            0,
            subscriptions,
            last_message_ms,
        ),
    );
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            write_status(
                &root,
                &status_note(
                    "stopped",
                    "stop requested",
                    store.stats(),
                    &last_event,
                    durable_seq,
                    reconnects,
                    retention_removed,
                    subscriptions,
                    last_message_ms,
                ),
            );
            break Ok(());
        }
        let mut limit = continuous_limit(Arc::clone(&stop));
        limit.max_reconnects = batch;
        limit.backoff_floor = backoff_floor;
        let stop_flag = Arc::clone(&limit.stop);
        match collector::run(url, tokens, &limit, |event| {
            let id = event.event_id.clone();
            last_message_ms = Some(event.timestamp_received_us / 1000);
            match store.push(event) {
                Ok(outcome) => {
                    last_event = id;
                    last_seq = outcome.ingest_seq;
                    if outcome.durable {
                        durable_seq = outcome.ingest_seq;
                    }
                }
                Err(crate::store::Error::Duplicate(_)) => {}
                Err(err @ crate::store::Error::DiskFull(_))
                | Err(err @ crate::store::Error::InsufficientSpace(_)) => {
                    write_status(
                        store.root(),
                        &status_note(
                            "disk_full",
                            &err.to_string(),
                            store.stats(),
                            &last_event,
                            durable_seq,
                            reconnects,
                            retention_removed,
                            subscriptions,
                            last_message_ms,
                        ),
                    );
                    stop_flag.store(true, Ordering::Relaxed);
                }
                Err(err) => write_status(
                    store.root(),
                    &status_note(
                        "ingest_error",
                        &err.to_string(),
                        store.stats(),
                        &last_event,
                        durable_seq,
                        reconnects,
                        retention_removed,
                        subscriptions,
                        last_message_ms,
                    ),
                ),
            }
        }) {
            Ok(health) => {
                reconnects = reconnects.saturating_add(health.reconnects);
                if stop.load(Ordering::Relaxed) {
                    write_status(
                        &root,
                        &status_note(
                            "stopped",
                            "stop requested",
                            store.stats(),
                            &last_event,
                            durable_seq,
                            reconnects,
                            retention_removed,
                            subscriptions,
                            last_message_ms,
                        ),
                    );
                    break Ok(());
                }
                write_status(
                    &root,
                    &status_note(
                        "reconnecting",
                        "collector returned before stop",
                        store.stats(),
                        &last_event,
                        durable_seq,
                        reconnects,
                        retention_removed,
                        subscriptions,
                        last_message_ms,
                    ),
                );
            }
            Err(err) if transient_socket(&err) && !stop.load(Ordering::Relaxed) => {
                reconnects = reconnects.saturating_add(reconnects_recorded(&err));
                let (removed, retention) = match run_retention(&root, &retention_budget(), u64::MAX) {
                    Ok(removed) => {
                        retention_removed = retention_removed.saturating_add(removed as u64);
                        (retention_removed, format!("retention_removed={removed}"))
                    }
                    Err(failure) => (retention_removed, format!("retention_failed={failure}")),
                };
                write_status(
                    &root,
                    &status_note(
                        "reconnecting",
                        &format!("{err}; {retention}"),
                        store.stats(),
                        &last_event,
                        durable_seq,
                        reconnects,
                        removed,
                        subscriptions,
                        last_message_ms,
                    ),
                );
            }
            Err(err) => {
                write_status(
                    &root,
                    &status_note(
                        "failed",
                        &err,
                        store.stats(),
                        &last_event,
                        durable_seq,
                        reconnects,
                        retention_removed,
                        subscriptions,
                        last_message_ms,
                    ),
                );
                break Err(err);
            }
        }
    };
    if store.sync_durable().is_ok() && last_seq >= 0 {
        durable_seq = last_seq;
    }
    let (phase, detail) = match &result {
        Ok(()) => ("stopped", "stop requested".to_string()),
        Err(err) => ("failed", err.clone()),
    };
    write_status(
        &root,
        &status_note(
            phase,
            &detail,
            store.stats(),
            &last_event,
            durable_seq,
            reconnects,
            retention_removed,
            subscriptions,
            last_message_ms,
        ),
    );
    let _ = store.shutdown();
    result
}

fn reconnects_recorded(err: &str) -> u64 {
    let Some(start) = err.find("after ") else {
        return 1;
    };
    let rest = &err[start + "after ".len()..];
    let Some(end) = rest.find(" failures") else {
        return 1;
    };
    rest[..end].parse().unwrap_or(1)
}

fn retention_budget() -> Budget {
    let max_bytes = std::env::var("CAPTURE_V2_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(u64::MAX);
    Budget {
        max_bytes,
        min_free_bytes: 0,
    }
}

/// Holds one file under `<root>/replay.active` for the duration of a replay.
/// Retention treats every sealed part as protected while any guard remains.
pub struct ReplayGuard {
    path: PathBuf,
}

impl ReplayGuard {
    pub fn acquire(root: &Path) -> Result<Self, String> {
        let dir = root.join("replay.active");
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let path = dir.join(format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, format!("{}\n", std::process::id())).map_err(|err| err.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn replay_in_progress(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root.join("replay.active")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            return false;
        };
        text.trim()
            .parse::<u32>()
            .map(process_alive)
            .unwrap_or(false)
    })
}

fn process_alive(pid: u32) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).is_dir()
}

/// Apply the retention plan to sealed V2 parts. Protected files and anything
/// that is not a sealed parquet part are refused. An active replay protects
/// every sealed part.
pub fn run_retention(root: &Path, budget: &Budget, free_bytes: u64) -> Result<usize, String> {
    let protected = replay_in_progress(root);
    let mut files = Vec::new();
    if let Ok(entries) = crate::store::walk_public(root) {
        for path in entries {
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
            if !name.ends_with(".parquet") || name.ends_with(".tmp") {
                continue;
            }
            let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            files.push(StoredFile {
                path,
                bytes,
                protected,
                sealed: true,
            });
        }
    }
    let pressure = retention::plan(&files, budget, free_bytes);
    retention::apply(&files, &pressure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CaptureEvent;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("capv2-svc-{label}-{nanos}"))
    }

    #[test]
    fn a_missing_hdd_marker_refuses_startup() {
        let dir = scratch("mount");
        fs::create_dir_all(&dir).unwrap();
        std::env::set_var("CAPTURE_V2_MOUNT_GUARD", "1");
        let missing = require_marker(&dir);
        fs::write(dir.join(MARKER_NAME), "mounted\n").unwrap();
        let present = require_marker(&dir);
        std::env::remove_var("CAPTURE_V2_MOUNT_GUARD");
        assert!(missing.is_err(), "{missing:?}");
        assert!(present.is_ok(), "{present:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnect_batches_are_bounded_and_the_backoff_cannot_grow_forever() {
        let limit = continuous_limit(Arc::new(AtomicBool::new(false)));
        assert_eq!(limit.max_reconnects, RECONNECT_BATCH);
        assert!(RECONNECT_BATCH < u32::MAX);
        assert_eq!(crate::collector::backoff_shift(0), 0);
        assert_eq!(crate::collector::backoff_shift(100), 5);
    }

    #[test]
    fn a_refused_socket_is_recorded_and_stop_ends_the_recorder() {
        let dir = scratch("sock");
        fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let capture = dir.clone();
        let handle = std::thread::spawn(move || {
            run_socket_with(
                &capture,
                "ws://127.0.0.1:1",
                &["yes".into()],
                stop_flag,
                1,
                Duration::ZERO,
            )
        });
        let status = v2_dir(&dir).join("status.json");
        for _ in 0..100 {
            if status.is_file() {
                let text = fs::read_to_string(&status).unwrap_or_default();
                if text.contains("reconnecting") {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
        let text = fs::read_to_string(&status).unwrap();
        assert!(
            text.contains("stopped") || text.contains("reconnecting"),
            "{text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dropped_socket_reconnects_and_both_books_survive_restart() {
        use std::net::TcpListener;
        use tungstenite::{accept, Message};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let book_one = r#"{"event_type":"book","asset_id":"yes-token","market":"0xaaa","hash":"h1","bids":[{"price":"0.41","size":"5"}],"asks":[]}"#;
        let book_two = r#"{"event_type":"book","asset_id":"yes-token","market":"0xaaa","hash":"h2","bids":[{"price":"0.42","size":"6"}],"asks":[]}"#;
        let id_one = crate::event::stable_id("clob_ws", "book", book_one);
        let id_two = crate::event::stable_id("clob_ws", "book", book_two);
        let progress = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let progress_server = Arc::clone(&progress);
        let first = book_one.to_string();
        let second = book_two.to_string();
        std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let Ok(mut socket) = accept(stream) else {
                    continue;
                };
                let Ok(message) = socket.read() else {
                    continue;
                };
                let text = message.to_text().unwrap_or("");
                if !text.contains("yes-token") || !text.contains("\"type\":\"market\"") {
                    continue;
                }
                let step = progress_server.load(std::sync::atomic::Ordering::SeqCst);
                let payload = if step == 0 { first.clone() } else { second.clone() };
                if socket.send(Message::Text(payload.into())).is_err() {
                    continue;
                }
                if step == 1 {
                    let _ = socket.send(Message::Text(first.clone().into()));
                }
                progress_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(socket);
                if step >= 1 {
                    break;
                }
            }
        });
        let dir = scratch("rejoin");
        fs::create_dir_all(&dir).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let capture = dir.clone();
        let handle = std::thread::spawn(move || {
            run_socket_with(
                &capture,
                &format!("ws://127.0.0.1:{port}"),
                &["yes-token".into()],
                stop_flag,
                8,
                Duration::ZERO,
            )
        });
        for _ in 0..200 {
            if progress.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            progress.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "the recorder did not subscribe again after the drop"
        );
        let mut status = String::new();
        for _ in 0..100 {
            status = fs::read_to_string(v2_dir(&dir).join("status.json")).unwrap_or_default();
            if status.contains("\"phase\":\"reconnecting\"") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(status.contains("\"phase\":\"reconnecting\""), "{status}");
        assert!(status.contains("\"subscriptions\":1"), "{status}");
        assert!(status.contains("\"backoff_shift_cap\":5"), "{status}");
        assert!(
            status.contains("reconnect batch exhausted"),
            "{status}"
        );
        assert!(!status.contains("\"reconnects\":0"), "{status}");
        stop.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
        let stopped = fs::read_to_string(v2_dir(&dir).join("status.json")).unwrap();
        assert!(stopped.contains("\"phase\":\"stopped\""), "{stopped}");
        assert!(stopped.contains("\"last_durable_seq\":"), "{stopped}");
        assert!(!stopped.contains("\"last_durable_seq\":-1"), "{stopped}");
        assert!(stopped.contains("\"last_message_ms\":"), "{stopped}");
        assert!(!stopped.contains("\"last_message_ms\":null"), "{stopped}");
        assert!(stopped.contains("\"wal_outstanding_bytes\":"), "{stopped}");
        assert!(stopped.contains("\"dedup_pending\":"), "{stopped}");
        assert!(stopped.contains("\"free_bytes\":"), "{stopped}");
        assert!(stopped.contains("\"storage_bytes\":"), "{stopped}");
        assert!(stopped.contains("\"retention_removed\":"), "{stopped}");
        assert!(stopped.contains("\"replay_active\":false"), "{stopped}");
        assert!(stopped.contains("\"reconnects\":"), "{stopped}");
        let root = v2_dir(&dir);
        let events = crate::catalog::load_events(&root).unwrap();
        let books: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "book")
            .collect();
        assert_eq!(books.len(), 2, "durable books: {events:?}");
        assert_eq!(books[0].event_id, id_one);
        assert_eq!(books[1].event_id, id_two);
        assert!(books[1].ingest_seq > books[0].ingest_seq);
        // Each drop after a book is its own outage: two gap markers with distinct ids,
        // each after the book of its connection. The second outage is the last durable
        // event (before the gap-id fix it was rejected as a duplicate of the first).
        let gaps: Vec<_> = events.iter().filter(|event| event.event_type == "gap").collect();
        assert_eq!(gaps.len(), 2, "one gap per outage: {events:?}");
        assert_ne!(gaps[0].event_id, gaps[1].event_id);
        assert!(gaps[0].ingest_seq > books[0].ingest_seq && gaps[0].ingest_seq < books[1].ingest_seq);
        assert!(gaps[1].ingest_seq > books[1].ingest_seq);
        assert!(
            stopped.contains(&format!("\"last_event_id\":\"{}\"", gaps[1].event_id)),
            "{stopped}"
        );
        let again = crate::catalog::load_events(&root).unwrap();
        assert_eq!(again.len(), events.len());
        let reopened = Store::open(Config::new(&root)).unwrap();
        let stats = reopened.shutdown().unwrap();
        assert_eq!(stats.recovered_events, 0, "restart duplicated wal rows");
        let after = crate::catalog::load_events(&root).unwrap();
        assert_eq!(
            after
                .iter()
                .filter(|event| event.event_type == "book")
                .map(|event| event.event_id.as_str())
                .collect::<Vec<_>>(),
            vec![id_one.as_str(), id_two.as_str()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_guard_releases_after_success_and_after_an_error() {
        let dir = scratch("guard-drop");
        let guard = ReplayGuard::acquire(&dir).unwrap();
        assert!(replay_in_progress(&dir));
        drop(guard);
        assert!(!replay_in_progress(&dir));
        let result = std::panic::catch_unwind(|| {
            let _guard = ReplayGuard::acquire(&dir).unwrap();
            assert!(replay_in_progress(&dir));
            panic!("replay failed");
        });
        assert!(result.is_err());
        assert!(!replay_in_progress(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_replay_pid_does_not_keep_retention_blocked() {
        let dir = scratch("dead-replay");
        fs::create_dir_all(dir.join("replay.active")).unwrap();
        fs::write(dir.join("replay.active").join("stale"), "999999\n").unwrap();
        fs::write(dir.join("part-000009.parquet"), vec![7u8; 32]).unwrap();
        let budget = Budget {
            max_bytes: 1,
            min_free_bytes: 0,
        };
        let removed = run_retention(&dir, &budget, u64::MAX).unwrap();
        assert_eq!(removed, 1);
        assert!(!replay_in_progress(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_only_capture_directory_fails_and_a_missing_marker_creates_no_store() {
        let missing = scratch("nomount");
        fs::create_dir_all(&missing).unwrap();
        std::env::set_var("CAPTURE_V2_MOUNT_GUARD", "1");
        let err = run_socket(
            &missing,
            "ws://127.0.0.1:1",
            &["yes".into()],
            Arc::new(AtomicBool::new(false)),
        );
        std::env::remove_var("CAPTURE_V2_MOUNT_GUARD");
        assert!(err.is_err(), "{err:?}");
        assert!(!v2_dir(&missing).exists());
        let dir = scratch("ro");
        fs::create_dir_all(&dir).unwrap();
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&dir, perms).unwrap();
        let opened = Store::open(Config::new(&dir));
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&dir, perms).unwrap();
        assert!(opened.is_err(), "a read-only directory was accepted");
        let _ = fs::remove_dir_all(&missing);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_keeps_sealed_parts_while_a_replay_is_active() {
        let dir = scratch("retain");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("part-000001.parquet"), vec![1u8; 64]).unwrap();
        let budget = Budget {
            max_bytes: 1,
            min_free_bytes: 0,
        };
        let guard = ReplayGuard::acquire(&dir).unwrap();
        let kept = run_retention(&dir, &budget, u64::MAX).unwrap();
        assert_eq!(kept, 0);
        assert!(dir.join("part-000001.parquet").is_file());
        drop(guard);
        let removed = run_retention(&dir, &budget, u64::MAX).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.join("part-000001.parquet").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorder_storage_recovers_and_replays_without_touching_v1() {
        let dir = scratch("life");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("l2_capture-legacy.parquet"), b"v1-bytes").unwrap();
        let root = v2_dir(&dir);
        fs::create_dir_all(&root).unwrap();
        let mut config = Config::new(&root);
        config.wal_sync_every = 1;
        config.target_bytes = 1;
        config.row_group_rows = 1;
        config.manual_clock = true;
        {
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            let mut event = CaptureEvent::skeleton("test", "gap", r#"{"id":"life"}"#, 1_700_000_000_000_000);
            event.event_id = "life".into();
            event.token_id = None;
            assert!(store.push(event).unwrap().durable);
            store.shutdown().unwrap();
        }
        let reopened = Store::open(Config::new(&root)).unwrap();
        reopened.shutdown().unwrap();
        let events = crate::catalog::load_events(&root).unwrap();
        assert!(events.iter().any(|event| event.event_id == "life"));
        assert_eq!(
            fs::read(dir.join("l2_capture-legacy.parquet")).unwrap(),
            b"v1-bytes"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
