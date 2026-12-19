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
use std::time::{Duration, Instant};

use crate::collector::{self, CollectLimit};
use crate::status::{Phase, RecorderStatus, HEARTBEAT_EVERY_MS};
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

/// Owns `status.json` for one recorder process. Every write is a full atomic replace.
///
/// The storage size needs a directory walk (tens of thousands of sealed parts on the HDD),
/// so it is refreshed at most every [`STORAGE_REFRESH`] and never on the stop path.
struct StatusWriter {
    root: PathBuf,
    status: RecorderStatus,
    last_write: Option<Instant>,
    storage_checked: Option<Instant>,
}

const STORAGE_REFRESH: Duration = Duration::from_secs(60);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn utc_day(ms: i64) -> String {
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm), no clock crate.
    let days = ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

impl StatusWriter {
    fn new(root: &Path, subscriptions: usize, batch: u32) -> Self {
        let started = now_ms();
        Self {
            root: root.to_path_buf(),
            status: RecorderStatus::new(std::process::id(), started, subscriptions, batch),
            last_write: None,
            storage_checked: None,
        }
    }

    fn sync_store(&mut self, stats: &crate::store::StoreStats) {
        self.status.wal_outstanding_bytes = stats.wal_outstanding_bytes;
        self.status
            .durability_latency
            .clone_from(&stats.durability_latency);
        self.status.dedup_pending = stats.dedup_pending;
    }

    /// Compaction and retention counters from the store's maintenance thread.
    fn sync_maintenance(&mut self, stats: crate::compact::Stats, dedup: crate::dedup::DedupStats) {
        self.status.retention_removed = stats.retention_retired_parts;
        self.status.compaction = stats;
        self.status.dedup = dedup;
    }

    fn record_event(&mut self, received_ms: i64, event_id: String) {
        let day = utc_day(received_ms);
        if self.status.events_day != day {
            self.status.events_day = day;
            self.status.events_today = 0;
        }
        self.status.events_today = self.status.events_today.saturating_add(1);
        self.status.events_total = self.status.events_total.saturating_add(1);
        self.status.last_event_id = event_id;
    }

    /// Write now, with the given phase.
    fn set(&mut self, phase: Phase, detail: impl Into<String>) {
        self.status.phase = phase;
        self.status.detail = detail.into();
        self.write(false);
    }

    fn heartbeat_due(&self) -> bool {
        self.last_write
            .map(|at| at.elapsed() >= Duration::from_millis(HEARTBEAT_EVERY_MS as u64))
            .unwrap_or(true)
    }

    /// Write if the heartbeat interval has passed.
    fn heartbeat(&mut self) {
        if self.heartbeat_due() {
            self.write(false);
        }
    }

    fn write(&mut self, measure_storage: bool) {
        let refresh = measure_storage
            || self
                .storage_checked
                .map(|at| at.elapsed() >= STORAGE_REFRESH)
                .unwrap_or(true);
        if refresh && !matches!(self.status.phase, Phase::Stopping) {
            self.status.storage_bytes = directory_bytes(&self.root);
            self.status.free_bytes = crate::compact::live_free_bytes(&self.root).unwrap_or(0);
            self.storage_checked = Some(Instant::now());
        }
        self.status.replay_active = replay_in_progress(&self.root);
        self.status.updated_ms = Some(now_ms());
        let _ = crate::store::write_status(
            &self.root.join("status.json"),
            self.status.to_json().as_bytes(),
        );
        self.last_write = Some(Instant::now());
    }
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
    run_socket_with(
        capture_dir,
        url,
        tokens,
        stop,
        RECONNECT_BATCH,
        Duration::from_millis(50),
    )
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
    let mut status = StatusWriter::new(&root, tokens.len(), batch);
    // `starting` is written before the store opens: opening verifies every seal and can
    // take a while on a large store. A stale `running` from an earlier process is replaced.
    status.set(Phase::Starting, "opening store");
    let mut config = Config::production(&root).with_compaction_env();
    // Retention runs on the store's maintenance thread, connected or not: a part
    // leaves the catalog before its files are deleted (`compact::retain_within`).
    config.retention_max_bytes = retention_budget();
    let mut store = match Store::open(config) {
        Ok(store) => store,
        Err(err) => {
            let err = err.to_string();
            status.set(Phase::Failed, format!("store open failed: {err}"));
            return Err(err);
        }
    };
    status.sync_store(store.stats());
    status.sync_maintenance(store.compaction_stats(), store.dedup_stats());
    status.set(Phase::Starting, "connecting");
    let mut last_seq = -1i64;
    let mut durable_seq = -1i64;
    let mut reconnects = 0u64;
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let mut limit = continuous_limit(Arc::clone(&stop));
        limit.max_reconnects = batch;
        limit.backoff_floor = backoff_floor;
        let stop_flag = Arc::clone(&limit.stop);
        // Both callbacks need the store and the status writer; they never run at the same
        // time (the collector is single-threaded), so a RefCell is enough.
        let state = std::cell::RefCell::new((&mut store, &mut status));
        let collected = collector::run_with_tick(
            url,
            tokens,
            &limit,
            |event| {
                let mut guard = state.borrow_mut();
                let (store, status) = &mut *guard;
                let id = event.event_id.clone();
                let received_ms = event.timestamp_received_us / 1000;
                status.status.last_message_ms = Some(received_ms);
                match store.push(event) {
                    Ok(outcome) => {
                        status.record_event(received_ms, id);
                        last_seq = outcome.ingest_seq;
                        if outcome.durable {
                            durable_seq = outcome.ingest_seq;
                            status.status.last_durable_seq = durable_seq;
                        }
                        if matches!(status.status.phase, Phase::IngestError) {
                            status.status.phase = Phase::Running;
                            status.status.detail.clear();
                        }
                    }
                    Err(crate::store::Error::Duplicate(_)) => {}
                    Err(err @ crate::store::Error::DiskFull(_))
                    | Err(err @ crate::store::Error::InsufficientSpace(_)) => {
                        status.sync_store(store.stats());
                        status.set(Phase::DiskFull, err.to_string());
                        stop_flag.store(true, Ordering::Relaxed);
                    }
                    Err(err) => {
                        status.sync_store(store.stats());
                        status.set(Phase::IngestError, err.to_string());
                    }
                }
            },
            |health| {
                let mut guard = state.borrow_mut();
                let (store, status) = &mut *guard;
                status.sync_store(store.stats());
                if status.heartbeat_due() {
                    status.sync_maintenance(store.compaction_stats(), store.dedup_stats());
                }
                status.status.reconnects = reconnects.saturating_add(health.reconnects);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let receiving = health.connected && health.messages > 0;
                match status.status.phase {
                    Phase::Starting | Phase::Reconnecting if receiving => {
                        // Ready: store open, socket subscribed, market frames arriving.
                        status.status.ready_ms = Some(now_ms());
                        status.set(Phase::Running, "");
                    }
                    Phase::Running if !health.connected => {
                        status.set(Phase::Reconnecting, "socket dropped");
                    }
                    _ => status.heartbeat(),
                }
            },
        );
        drop(state);
        match collected {
            Ok(health) => {
                reconnects = reconnects.saturating_add(health.reconnects);
                if stop.load(Ordering::Relaxed) {
                    break Ok(());
                }
                status.status.reconnects = reconnects;
                status.set(Phase::Reconnecting, "collector returned before stop");
            }
            Err(err) => match socket_error_outcome(&err, stop.load(Ordering::Relaxed)) {
                SocketErrorOutcome::Retry => {
                    reconnects = reconnects.saturating_add(reconnects_recorded(&err));
                    status.status.reconnects = reconnects;
                    status.sync_store(store.stats());
                    status.sync_maintenance(store.compaction_stats(), store.dedup_stats());
                    status.set(Phase::Reconnecting, err.to_string());
                }
                SocketErrorOutcome::Stopped => {
                    reconnects = reconnects.saturating_add(reconnects_recorded(&err));
                    break Ok(());
                }
                SocketErrorOutcome::Fail => break Err(err),
            },
        }
    };
    // Stop path. No new frame is read after this point; everything already accepted is
    // sealed, fsynced and checkpointed before the final state is written.
    let stop_started = Instant::now();
    status.status.stop_requested_ms = Some(now_ms());
    status.status.reconnects = reconnects;
    status.sync_store(store.stats());
    status.set(
        Phase::Stopping,
        match &result {
            Ok(()) => "stop requested: sealing accepted events".to_string(),
            Err(err) => format!("{err}; sealing accepted events"),
        },
    );
    let synced = store.sync_durable();
    if synced.is_ok() && last_seq >= 0 {
        durable_seq = last_seq;
    }
    status.sync_maintenance(store.compaction_stats(), store.dedup_stats());
    let shutdown = store.shutdown();
    let flush_ms = stop_started.elapsed().as_millis() as i64;
    status.status.shutdown_flush_ms = Some(flush_ms);
    status.status.last_durable_seq = durable_seq;
    status.status.stopped_ms = Some(now_ms());
    let result = match (result, synced, shutdown) {
        (Ok(()), Ok(()), Ok(stats)) => {
            status.sync_store(&stats);
            status.status.phase = Phase::Stopped;
            status.status.detail = format!("stopped cleanly; flush {flush_ms} ms");
            Ok(())
        }
        (Err(err), _, _) => {
            status.status.phase = Phase::Failed;
            status.status.detail = err.clone();
            Err(err)
        }
        (Ok(()), Err(err), _) | (Ok(()), Ok(()), Err(err)) => {
            let err = format!("shutdown flush failed: {err}");
            status.status.phase = Phase::Failed;
            status.status.detail = err.clone();
            Err(err)
        }
    };
    status.write(true);
    result
}

#[derive(Debug, PartialEq, Eq)]
enum SocketErrorOutcome {
    /// A socket failure while recording: start a new reconnect batch.
    Retry,
    /// A socket failure that ended a batch after a stop was requested: the collector does
    /// not look at the stop flag before it reports an exhausted batch, so this is the
    /// requested stop and not a recorder failure.
    Stopped,
    /// Anything else stops the recorder with an error.
    Fail,
}

fn socket_error_outcome(err: &str, stopping: bool) -> SocketErrorOutcome {
    match (transient_socket(err), stopping) {
        (true, false) => SocketErrorOutcome::Retry,
        (true, true) => SocketErrorOutcome::Stopped,
        (false, _) => SocketErrorOutcome::Fail,
    }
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

/// `CAPTURE_V2_MAX_BYTES`, when it is a positive byte count. The production HDD
/// refuses to record without one (`mount_guard::capture_v2_budget` in the backend).
fn retention_budget() -> Option<u64> {
    std::env::var("CAPTURE_V2_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|bytes| *bytes > 0)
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
        std::fs::write(&path, format!("{}\n", std::process::id()))
            .map_err(|err| err.to_string())?;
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
    fn a_socket_batch_that_ends_after_a_stop_request_is_a_clean_stop() {
        let exhausted = "reconnect batch exhausted after 9 failures: URL error: Unable to connect to ws://127.0.0.1:1/";
        assert_eq!(
            socket_error_outcome(exhausted, false),
            SocketErrorOutcome::Retry
        );
        assert_eq!(
            socket_error_outcome(exhausted, true),
            SocketErrorOutcome::Stopped
        );
        assert_eq!(
            socket_error_outcome("connection refused", true),
            SocketErrorOutcome::Stopped
        );
        assert_eq!(
            socket_error_outcome("store open failed: disk", false),
            SocketErrorOutcome::Fail
        );
        assert_eq!(
            socket_error_outcome("store open failed: disk", true),
            SocketErrorOutcome::Fail
        );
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
                let payload = if step == 0 {
                    first.clone()
                } else {
                    second.clone()
                };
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
        // Both drops must be processed before the stop: the collector counts a drop,
        // hands its gap markers to the store and only then writes the status, so
        // `reconnects >= 2` in the file means the second outage marker was accepted.
        // (The status already reads `reconnecting` after the first drop.)
        let mut status = String::new();
        for _ in 0..250 {
            status = fs::read_to_string(v2_dir(&dir).join("status.json")).unwrap_or_default();
            let parsed: Option<crate::status::RecorderStatus> = serde_json::from_str(&status).ok();
            if parsed
                .is_some_and(|s| s.phase == crate::status::Phase::Reconnecting && s.reconnects >= 2)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(status.contains("\"phase\":\"reconnecting\""), "{status}");
        assert!(status.contains("\"subscriptions\":1"), "{status}");
        assert!(status.contains("\"backoff_shift_cap\":5"), "{status}");
        assert!(!status.contains("\"reconnects\":0,"), "{status}");
        assert!(!status.contains("\"reconnects\":1,"), "{status}");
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
        let gaps: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "gap")
            .collect();
        assert_eq!(gaps.len(), 2, "one gap per outage: {events:?}");
        assert_ne!(gaps[0].event_id, gaps[1].event_id);
        assert!(
            gaps[0].ingest_seq > books[0].ingest_seq && gaps[0].ingest_seq < books[1].ingest_seq
        );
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

    /// One connection: answers the subscription with `frames`, then stays open and quiet
    /// (only answering PING) until the client goes away.
    fn quiet_server(frames: Vec<String>) -> u16 {
        let (open, gate) = std::sync::mpsc::channel();
        open.send(()).unwrap();
        gated_server(frames, gate)
    }

    /// As `quiet_server`, but the handshake is answered only after `gate` fires, so
    /// a test can observe the recorder before it can possibly be running.
    fn gated_server(frames: Vec<String>, gate: std::sync::mpsc::Receiver<()>) -> u16 {
        use std::net::TcpListener;
        use tungstenite::{accept, Message};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if gate.recv().is_err() {
                return;
            }
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let Ok(mut socket) = accept(stream) else {
                return;
            };
            let _ = socket.read();
            for frame in frames {
                if socket.send(Message::Text(frame.into())).is_err() {
                    return;
                }
            }
            loop {
                match socket.read() {
                    Ok(Message::Text(text)) if text.as_str() == "PING" => {
                        let _ = socket.send(Message::Text("PONG".into()));
                    }
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        });
        port
    }

    fn read_status(dir: &Path) -> Option<crate::status::RecorderStatus> {
        crate::status::read(&v2_dir(dir).join("status.json")).ok()
    }

    fn wait_for(
        dir: &Path,
        what: impl Fn(&crate::status::RecorderStatus) -> bool,
    ) -> crate::status::RecorderStatus {
        for _ in 0..500 {
            if let Some(status) = read_status(dir) {
                if what(&status) {
                    return status;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "status never reached the expected state: {:?}",
            read_status(dir)
        );
    }

    #[test]
    fn lifecycle_starting_running_heartbeat_stopping_stopped_without_losing_unsealed_events() {
        use crate::status::{assess, Phase, RecordingState};
        let book = r#"{"event_type":"book","asset_id":"tok-a","market":"0xabc","hash":"h1","bids":[{"price":"0.41","size":"5"}],"asks":[{"price":"0.45","size":"3"}]}"#;
        let change = r#"{"event_type":"price_change","asset_id":"tok-a","market":"0xabc","price":"0.42","size":"7","side":"BUY"}"#;
        let (open, gate) = std::sync::mpsc::channel();
        let port = gated_server(vec![book.into(), change.into()], gate);
        let dir = scratch("lifecycle");
        fs::create_dir_all(&dir).unwrap();
        // A previous recorder that died while running left this behind.
        let mut stale = crate::status::RecorderStatus::new(1, 1, 1, 32);
        stale.phase = Phase::Running;
        fs::create_dir_all(v2_dir(&dir)).unwrap();
        fs::write(v2_dir(&dir).join("status.json"), stale.to_json()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let capture = dir.clone();
        let handle = std::thread::spawn(move || {
            run_socket_with(
                &capture,
                &format!("ws://127.0.0.1:{port}"),
                &["tok-a".into()],
                stop_flag,
                4,
                Duration::ZERO,
            )
        });
        let first = wait_for(&dir, |s| s.pid == std::process::id());
        assert_ne!(
            first.phase,
            Phase::Running,
            "a new process must not inherit running"
        );
        // Only now can the socket deliver anything.
        open.send(()).unwrap();
        let running = wait_for(&dir, |s| s.phase == Phase::Running);
        assert!(running.ready_ms.is_some());
        assert_eq!(running.schema, crate::status::STATUS_SCHEMA);
        let ready = wait_for(&dir, |s| s.events_total >= 2);
        assert_eq!(ready.events_today, ready.events_total);
        assert_eq!(
            assess(Some(&ready), now_ms(), Some(true), None).state,
            RecordingState::Running
        );
        // The socket is now quiet; the heartbeat must keep moving.
        let beat = ready.updated_ms.unwrap();
        let later = wait_for(&dir, |s| s.updated_ms.unwrap_or(0) > beat);
        assert_eq!(later.phase, Phase::Running);
        // Stop while the last rows are still unsealed (async seal, 5 s age).
        let asked = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();
        let took = asked.elapsed();
        assert!(result.is_ok(), "{result:?}");
        assert!(
            took < Duration::from_secs(5),
            "stop took {took:?} on a quiet socket"
        );
        let done = read_status(&dir).unwrap();
        assert_eq!(done.phase, Phase::Stopped, "{done:?}");
        assert!(done.stop_requested_ms.is_some() && done.stopped_ms.is_some());
        assert!(done.shutdown_flush_ms.is_some());
        assert!(done.last_durable_seq >= 1, "{done:?}");
        assert_eq!(
            assess(Some(&done), now_ms(), Some(false), None).state,
            RecordingState::Stopped
        );
        let events = crate::catalog::load_events(&v2_dir(&dir)).unwrap();
        let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
        assert!(
            kinds.contains(&"book") && kinds.contains(&"price_change"),
            "{kinds:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_that_cannot_open_reports_failed_not_starting() {
        use crate::status::Phase;
        let dir = scratch("openfail");
        let root = v2_dir(&dir);
        fs::create_dir_all(&root).unwrap();
        {
            let mut config = Config::new(&root);
            config.wal_sync_every = 1;
            config.target_bytes = 1;
            config.manual_clock = true;
            let mut store = Store::open(config).unwrap();
            store.set_now_us(1_700_000_000_000_000);
            let mut event =
                CaptureEvent::skeleton("test", "gap", r#"{"id":"x"}"#, 1_700_000_000_000_000);
            event.event_id = "x".into();
            store.push(event).unwrap();
            store.shutdown().unwrap();
        }
        // Damage the only sealed part: same length, different bytes.
        let part = crate::store::walk_public(&root)
            .unwrap()
            .into_iter()
            .find(|path| path.extension().and_then(|e| e.to_str()) == Some("parquet"))
            .expect("a sealed part");
        let mut bytes = fs::read(&part).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        fs::write(&part, bytes).unwrap();
        let result = run_socket(
            &dir,
            "ws://127.0.0.1:1",
            &["t".into()],
            Arc::new(AtomicBool::new(false)),
        );
        assert!(result.is_err(), "a corrupt seal was accepted");
        let status = read_status(&dir).unwrap();
        assert_eq!(status.phase, Phase::Failed, "{status:?}");
        assert!(status.detail.contains("store open failed"), "{status:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_day_is_the_civil_date() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(1_797_121_260_369), "2026-12-13");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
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
        // Retention itself is tested in `compact::background_tests` (it runs on the
        // store's maintenance thread and retires parts through the catalog).
        let dir = scratch("dead-replay");
        fs::create_dir_all(dir.join("replay.active")).unwrap();
        fs::write(dir.join("replay.active").join("stale"), "999999\n").unwrap();
        assert!(!replay_in_progress(&dir));
        let guard = ReplayGuard::acquire(&dir).unwrap();
        assert!(replay_in_progress(&dir));
        drop(guard);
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
            let mut event =
                CaptureEvent::skeleton("test", "gap", r#"{"id":"life"}"#, 1_700_000_000_000_000);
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
