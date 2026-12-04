//! One capture connection. The socket runs on its own thread so a slow Parquet write cannot stall reads.
//! A full queue becomes a gap and a new snapshot. End of stream is an error, so a peer close cannot spin.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{
    client::{client, uri_mode, IntoClientRequest},
    error::Error as WsError,
    protocol::WebSocket,
    stream::{MaybeTlsStream, Mode},
    Message as WsMessage,
};
use uuid::Uuid;

use super::logic::{
    apply_row, backoff_with_jitter, dynamic_subscribe, dynamic_unsubscribe, fact_key, gap_all,
    initial_subscribe, parse_frame, subscription_diff, Apply, DesiredToken, DiskDecision, Frame,
    SyncState, TokenSync,
};
use super::parquet::{directory_bytes, free_bytes, PartWriter};
use super::recovery::{advance_checkpoint, append_lifecycle, reconcile_capture, RecoveryReport};

#[derive(Clone, Debug)]
pub struct DriveOptions {
    pub url: String,
    pub cache_dir: PathBuf,
    pub heartbeat: Duration,
    pub capacity: usize,
    pub max_run: Option<Duration>,
    pub reconnect_delay: Duration,
    pub warn_bytes: u64,
    pub limit_bytes: u64,
    pub free_floor_bytes: u64,
    /// Slows the writer so tests can fill the bounded queue. Production leaves this at zero.
    pub pace: Duration,
    /// Close a Parquet segment after this many rows. Zero disables the row limit.
    pub segment_max_rows: usize,
    /// Close a Parquet segment after this age. Zero disables the age limit.
    pub segment_max_age: Duration,
    pub halt: Option<watch::Receiver<bool>>,
    pub events: Option<mpsc::UnboundedSender<DriveEvent>>,
    /// Empty means every supported event is stored. A condition present here stores only those kinds.
    pub kind_filters: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// When set, `run_drive` skips a second on-disk reconcile (supervisor/capture main already ran one).
    pub startup_recovery: Option<RecoveryReport>,
}

#[derive(Clone, Debug)]
pub enum DriveEvent {
    SessionOpen {
        id: String,
    },
    SegmentOpen {
        session_id: String,
        segment_id: String,
        condition_id: String,
        token_id: String,
        path: String,
    },
    SegmentClosed(PartRecord),
    Gap {
        session_id: String,
        reason: String,
        detail: String,
    },
    Lifecycle {
        session_id: String,
        phase: String,
        detail: String,
    },
    Progress(Progress),
    SessionClosed {
        id: String,
        status: String,
    },
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Progress {
    pub phase: String,
    pub events_received: u64,
    pub events_persisted: u64,
    pub duplicates: u64,
    pub parse_errors: u64,
    pub reconnects: u64,
    pub last_event_us: Option<i64>,
    pub disk_free_bytes: u64,
    pub active_segment: Option<String>,
    pub manifest_ok: bool,
    pub backfill: String,
    pub gap_open_ms: Option<i64>,
    pub checkpoint: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PartRecord {
    pub session_id: String,
    pub segment_id: String,
    pub condition_id: String,
    pub token_id: String,
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub status: String,
    pub rows: u64,
    pub snapshots: u64,
    pub deltas: u64,
    pub trades: u64,
    pub gaps: u64,
    pub data_start_ms: Option<i64>,
    pub data_end_ms: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct DriveReport {
    pub sessions: u64,
    pub rows: u64,
    pub gaps: u64,
    pub snapshots: u64,
    pub deltas: u64,
    pub trades: u64,
    pub bytes: u64,
    pub status: String,
    pub sha256: Option<String>,
    pub synced_tokens: u64,
    pub disk: String,
    pub pings: u64,
    pub pings_sent: u64,
    pub parts: Vec<PartRecord>,
    pub gap_reasons: Vec<String>,
    pub token_states: Vec<(String, String)>,
    pub queue_high_water: u64,
    pub rotations: u64,
    pub duplicates: u64,
    pub parse_errors: u64,
    pub last_event_us: Option<i64>,
    pub checkpoint: Option<String>,
    pub backfill: String,
    pub manifest_ok: bool,
}

enum Item {
    Frame(String),
    Stop,
}

struct End<S>(S);

impl<S: Read> Read for End<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.read(buf) {
            Ok(0) => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "closed",
            )),
            other => other,
        }
    }
}

impl<S: Write> Write for End<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

pub async fn run_drive(
    options: DriveOptions,
    mut desired: watch::Receiver<Vec<DesiredToken>>,
) -> DriveReport {
    let started = Instant::now();
    let recovery = options
        .startup_recovery
        .clone()
        .unwrap_or_else(|| reconcile_capture(&options.cache_dir));
    let mut report = DriveReport {
        status: "capturing".into(),
        disk: "ok".into(),
        backfill: "unavailable".into(),
        manifest_ok: recovery.manifest_ok,
        checkpoint: recovery
            .checkpoint
            .as_ref()
            .map(|row| row.segment_id.clone()),
        ..DriveReport::default()
    };
    for gap in &recovery.fresh_gaps {
        report.gaps += 1;
        report
            .gap_reasons
            .push(format!("{}:{}", gap.reason, gap.path));
    }
    let mut seen_facts = recovery.fact_keys;
    let mut attempt = 0u64;
    loop {
        if options.halt.as_ref().is_some_and(|halt| *halt.borrow())
            || options
                .max_run
                .is_some_and(|limit| started.elapsed() >= limit)
        {
            report.status = finish_status(&report);
            return report;
        }
        let tokens = desired.borrow().clone();
        report.sessions += 1;
        let rows_before = report.rows;
        let stop = session(
            &options,
            &tokens,
            &mut desired,
            &mut report,
            &mut seen_facts,
            started,
        )
        .await;
        if stop
            || options.halt.as_ref().is_some_and(|halt| *halt.borrow())
            || options
                .max_run
                .is_some_and(|limit| started.elapsed() >= limit)
        {
            if report.status != "insufficient_storage" && report.status != "storage_unavailable" {
                report.status = finish_status(&report);
            }
            return report;
        }
        if report.rows > rows_before {
            attempt = 0;
        } else {
            attempt = attempt.saturating_add(1);
        }
        let wait = if options.reconnect_delay < Duration::from_secs(1) {
            options.reconnect_delay
        } else {
            backoff_with_jitter(attempt.saturating_sub(1)).max(options.reconnect_delay)
        };
        let _ = append_lifecycle(
            &options.cache_dir,
            "reconnecting",
            &format!("attempt={attempt} wait_ms={}", wait.as_millis()),
        );
        emit(
            &options,
            DriveEvent::Lifecycle {
                session_id: String::new(),
                phase: "reconnecting".into(),
                detail: format!("attempt={attempt}"),
            },
        );
        tokio::time::sleep(wait).await;
    }
}

fn finish_status(report: &DriveReport) -> String {
    if report.disk == "insufficient_storage" {
        "insufficient_storage".into()
    } else if report.rows == 0 {
        "unavailable".into()
    } else if report.gaps > 0 {
        "partial".into()
    } else {
        "complete".into()
    }
}

fn note_gap(
    options: &DriveOptions,
    report: &mut DriveReport,
    reason: &str,
    session_id: &str,
    detail: &str,
) {
    report.gaps += 1;
    report.gap_reasons.push(reason.to_string());
    let _ = append_lifecycle(&options.cache_dir, "gap", &format!("{reason} {detail}"));
    emit(
        options,
        DriveEvent::Gap {
            session_id: session_id.to_string(),
            reason: reason.to_string(),
            detail: detail.to_string(),
        },
    );
}

struct OpenPart {
    writer: PartWriter,
    segment_id: String,
    opened: Instant,
}

struct Track {
    seen_books: BTreeMap<String, String>,
    staged: BTreeMap<String, BTreeSet<String>>,
    resynced: bool,
    gap_open_ms: Option<i64>,
    last_market: Option<Instant>,
    disk_used: u64,
    disk_free: u64,
    disk_checked: Instant,
}

async fn session(
    options: &DriveOptions,
    tokens: &[DesiredToken],
    desired: &mut watch::Receiver<Vec<DesiredToken>>,
    report: &mut DriveReport,
    seen_facts: &mut BTreeSet<String>,
    started: Instant,
) -> bool {
    let (tx, mut rx) = mpsc::channel::<Item>(options.capacity.max(1));
    let (overflow_tx, mut overflow_rx) = watch::channel(false);
    let _ = overflow_rx.borrow();
    let pings_sent = Arc::new(AtomicU64::new(0));
    let queue_high = Arc::new(AtomicU64::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let url = options.url.clone();
    let heartbeat = options.heartbeat;
    let max_run = options.max_run;
    let subs = desired.clone();
    let initial: Vec<String> = tokens.iter().map(|t| t.token_id.clone()).collect();
    let pings_reader = pings_sent.clone();
    let queue_reader = queue_high.clone();
    let stop_reader = stop_flag.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        pump(
            url,
            initial,
            subs,
            tx,
            overflow_tx,
            pings_reader,
            queue_reader,
            stop_reader,
            heartbeat,
            max_run,
            started,
        );
        let _ = done_tx.send(());
    });
    let session_id = Uuid::new_v4().to_string();
    let _ = append_lifecycle(&options.cache_dir, "connected", &session_id);
    emit(
        options,
        DriveEvent::SessionOpen {
            id: session_id.clone(),
        },
    );
    emit(
        options,
        DriveEvent::Lifecycle {
            session_id: session_id.clone(),
            phase: "connected".into(),
            detail: format!("tokens={}", tokens.len()),
        },
    );
    let mut active: BTreeMap<String, TokenSync> = tokens
        .iter()
        .map(|t| (t.token_id.clone(), TokenSync::default()))
        .collect();
    let mut parts: BTreeMap<String, OpenPart> = BTreeMap::new();
    let mut ordinal = 0i64;
    let mut known: BTreeMap<String, String> = tokens
        .iter()
        .map(|t| (t.token_id.clone(), t.condition_id.clone()))
        .collect();
    let mut track = Track {
        seen_books: BTreeMap::new(),
        staged: BTreeMap::new(),
        resynced: false,
        gap_open_ms: None,
        last_market: None,
        disk_used: 0,
        disk_free: 0,
        disk_checked: Instant::now() - Duration::from_secs(10),
    };
    let mut stop = false;
    let mut disconnected = false;
    let mut next_housekeeping = Instant::now();
    let rows_at_start = report.rows;
    let deadline = max_run.map(|limit| tokio::time::sleep_until((started + limit).into()));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = async { match deadline.as_mut().as_pin_mut() { Some(sleep) => sleep.await, None => std::future::pending().await } } => {
                match rx.try_recv() {
                    Err(mpsc::error::TryRecvError::Disconnected) => disconnected = true,
                    Ok(Item::Frame(text)) => {
                        store_frame(options, desired, &session_id, &mut active, &mut parts, &mut known, &mut ordinal, seen_facts, &mut track, report, &text, false);
                        disconnected = true;
                    }
                    _ => stop = true,
                }
                break;
            }
            changed = overflow_rx.changed() => {
                if changed.is_ok() && *overflow_rx.borrow() {
                    degrade(options, &mut active, &mut parts, &mut track, &mut ordinal, report, "backpressure", &session_id);
                    while let Ok(item) = rx.try_recv() {
                        if let Item::Frame(text) = item {
                            store_frame(options, desired, &session_id, &mut active, &mut parts, &mut known, &mut ordinal, seen_facts, &mut track, report, &text, false);
                        }
                    }
                    disconnected = true;
                    break;
                }
            }
            item = rx.recv() => {
                match item {
                    Some(Item::Stop) | None => {
                        stop = item.is_some();
                        disconnected = item.is_none();
                        break;
                    }
                    Some(Item::Frame(text)) => {
                        if !options.pace.is_zero() {
                            tokio::time::sleep(options.pace).await;
                        }
                        store_frame(options, desired, &session_id, &mut active, &mut parts, &mut known, &mut ordinal, seen_facts, &mut track, report, &text, true);
                        if report.status == "insufficient_storage" {
                            stop = true;
                            break;
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if options.halt.as_ref().is_some_and(|halt| *halt.borrow()) {
                    stop = true;
                    break;
                }
                if next_housekeeping.elapsed() >= Duration::from_secs(2) {
                    next_housekeeping = Instant::now();
                    track.disk_used = directory_bytes(&options.cache_dir.join("v1/provider=polymarket_clob"));
                    track.disk_free = free_bytes(&options.cache_dir);
                    track.disk_checked = Instant::now();
                    if std::env::var("CLOB_CAPTURE_MOUNT_GUARD").ok().as_deref() == Some("1") && super::mount_guard::resolve_capture_dir(Some(&options.cache_dir)).is_err() {
                        report.status = "storage_unavailable".into();
                        stop = true;
                        break;
                    }
                    emit_progress(options, report, &parts, &track);
                }
                release_unwanted(options, desired, &session_id, &mut active, &mut parts, &known, seen_facts, &mut track, report);
                rotate_aged(options, &session_id, &mut parts, &known, seen_facts, &mut track, report);
                if rx.is_closed() {
                    while let Ok(item) = rx.try_recv() {
                        if let Item::Frame(text) = item {
                            store_frame(options, desired, &session_id, &mut active, &mut parts, &mut known, &mut ordinal, seen_facts, &mut track, report, &text, true);
                        }
                    }
                    disconnected = true;
                    break;
                }
            }
        }
    }
    stop_flag.store(true, Ordering::SeqCst);
    if disconnected {
        let reason = if report.rows == rows_at_start {
            "connect"
        } else {
            "disconnect"
        };
        degrade(
            options,
            &mut active,
            &mut parts,
            &mut track,
            &mut ordinal,
            report,
            reason,
            &session_id,
        );
    }
    let requested = if report.status == "insufficient_storage" {
        "insufficient_storage"
    } else if report.status == "storage_unavailable" {
        "interrupted"
    } else if stop {
        "complete"
    } else {
        "interrupted"
    };
    let leftover: Vec<(String, OpenPart)> = parts.into_iter().collect();
    for (token, part) in leftover {
        let condition = known
            .get(&token)
            .cloned()
            .unwrap_or_else(|| "unknown".into());
        finish_part(
            options,
            part,
            &session_id,
            &condition,
            &token,
            requested,
            seen_facts,
            &mut track,
            report,
        );
    }
    report.synced_tokens = active
        .values()
        .filter(|t| t.state == SyncState::Synced)
        .count() as u64;
    report.token_states = active
        .iter()
        .map(|(id, sync)| {
            let state = match sync.state {
                SyncState::AwaitingSnapshot => "awaiting_snapshot",
                SyncState::Synced => "synced",
                SyncState::Gapped => "gapped",
            };
            (id.clone(), state.to_string())
        })
        .collect();
    let _ = done_rx.recv_timeout(Duration::from_millis(300));
    report.pings_sent += pings_sent.load(Ordering::SeqCst);
    report.queue_high_water = report
        .queue_high_water
        .max(queue_high.load(Ordering::SeqCst));
    let session_status = if disconnected {
        "interrupted"
    } else {
        "closed"
    };
    emit(
        options,
        DriveEvent::SessionClosed {
            id: session_id,
            status: session_status.to_string(),
        },
    );
    stop || report.status == "insufficient_storage" || report.status == "storage_unavailable"
}

fn pump(
    url: String,
    initial: Vec<String>,
    mut subs: watch::Receiver<Vec<DesiredToken>>,
    tx: mpsc::Sender<Item>,
    overflow: watch::Sender<bool>,
    pings: Arc<AtomicU64>,
    queue_high: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    heartbeat: Duration,
    max_run: Option<Duration>,
    started: Instant,
) {
    let mut socket = match dial(&url) {
        Ok(socket) => socket,
        Err(_) => return,
    };
    if socket
        .send(WsMessage::Text(initial_subscribe(&initial).into()))
        .is_err()
    {
        drop(tx);
        close_tcp(&mut socket);
        return;
    }
    if std::env::var("CLOB_CAPTURE_DEBUG").ok().as_deref() == Some("1") {
        eprintln!("subscribed {}", initial.len());
    }
    let mut current: BTreeSet<String> = initial.into_iter().collect();
    let mut next_ping = Instant::now() + heartbeat;
    let mut last_inbound = Instant::now();
    let stall = heartbeat.saturating_mul(3).max(Duration::from_secs(2));
    loop {
        if stop.load(Ordering::SeqCst) || max_run.is_some_and(|limit| started.elapsed() >= limit) {
            let _ = tx.try_send(Item::Stop);
            drop(tx);
            close_tcp(&mut socket);
            return;
        }
        if subs.has_changed().unwrap_or(false) {
            let next: BTreeSet<String> = subs.borrow().iter().map(|t| t.token_id.clone()).collect();
            let (add, remove) = subscription_diff(&current, &next);
            if !add.is_empty()
                && socket
                    .send(WsMessage::Text(dynamic_subscribe(&add).into()))
                    .is_err()
            {
                drop(tx);
                close_tcp(&mut socket);
                return;
            }
            if !remove.is_empty()
                && socket
                    .send(WsMessage::Text(dynamic_unsubscribe(&remove).into()))
                    .is_err()
            {
                drop(tx);
                close_tcp(&mut socket);
                return;
            }
            current = next;
        }
        match socket.read() {
            Ok(WsMessage::Text(text)) => {
                last_inbound = Instant::now();
                if std::env::var("CLOB_CAPTURE_DEBUG").ok().as_deref() == Some("1") {
                    let preview: String = text.chars().take(180).collect();
                    eprintln!("frame {preview}");
                }
                if tx.try_send(Item::Frame(text.to_string())).is_err() {
                    queue_high.fetch_max(tx.max_capacity() as u64, Ordering::SeqCst);
                    let _ = overflow.send(true);
                    drop(tx);
                    close_tcp(&mut socket);
                    return;
                }
                let used = tx.max_capacity().saturating_sub(tx.capacity()) as u64;
                queue_high.fetch_max(used, Ordering::SeqCst);
            }
            Ok(WsMessage::Ping(payload)) => {
                last_inbound = Instant::now();
                if socket.send(WsMessage::Pong(payload)).is_err() {
                    drop(tx);
                    close_tcp(&mut socket);
                    return;
                }
            }
            Ok(WsMessage::Close(_)) => {
                drop(tx);
                close_tcp(&mut socket);
                return;
            }
            Ok(WsMessage::Pong(_)) => last_inbound = Instant::now(),
            Err(WsError::Io(err))
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                if last_inbound.elapsed() >= stall {
                    drop(tx);
                    close_tcp(&mut socket);
                    return;
                }
                if Instant::now() >= next_ping {
                    if socket.send(WsMessage::Text("PING".into())).is_err() {
                        drop(tx);
                        close_tcp(&mut socket);
                        return;
                    }
                    pings.fetch_add(1, Ordering::SeqCst);
                    next_ping = Instant::now() + heartbeat;
                }
            }
            Err(_) => {
                drop(tx);
                close_tcp(&mut socket);
                return;
            }
            Ok(_) => {}
        }
    }
}

fn dial(url: &str) -> Result<WebSocket<End<MaybeTlsStream<TcpStream>>>, String> {
    let request = url.into_client_request().map_err(|err| err.to_string())?;
    let uri = request.uri().clone();
    let mode = uri_mode(&uri).map_err(|err| err.to_string())?;
    let host = uri.host().ok_or_else(|| "missing host".to_string())?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = uri.port_u16().unwrap_or(match mode {
        Mode::Plain => 80,
        Mode::Tls => 443,
    });
    let mut tcp = TcpStream::connect_timeout(
        &((host, port)
            .to_socket_addrs()
            .map_err(|err| err.to_string())?
            .next()
            .ok_or_else(|| "unresolved host".to_string())?),
        Duration::from_secs(2),
    )
    .map_err(|err| err.to_string())?;
    tcp.set_nodelay(true).map_err(|err| err.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|err| err.to_string())?;
    let stream = match mode {
        Mode::Plain => MaybeTlsStream::Plain(tcp),
        Mode::Tls => MaybeTlsStream::Rustls(tls_stream(tcp, host)?),
    };
    let (mut socket, _) = client(request, End(stream)).map_err(|err| err.to_string())?;
    set_read_timeout(socket.get_mut(), Duration::from_millis(50))?;
    Ok(socket)
}

fn close_tcp(socket: &mut WebSocket<End<MaybeTlsStream<TcpStream>>>) {
    let tcp = match &mut socket.get_mut().0 {
        MaybeTlsStream::Plain(tcp) => tcp,
        MaybeTlsStream::Rustls(tls) => &mut tls.sock,
        _ => return,
    };
    let _ = tcp.shutdown(std::net::Shutdown::Both);
}

fn tls_stream(
    tcp: TcpStream,
    host: &str,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| "invalid host".to_string())?;
    let conn =
        rustls::ClientConnection::new(Arc::new(config), name).map_err(|err| err.to_string())?;
    Ok(rustls::StreamOwned::new(conn, tcp))
}

fn set_read_timeout(
    stream: &mut End<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
) -> Result<(), String> {
    let tcp = match &mut stream.0 {
        MaybeTlsStream::Plain(tcp) => tcp,
        MaybeTlsStream::Rustls(tls) => &mut tls.sock,
        _ => return Ok(()),
    };
    tcp.set_read_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|err| err.to_string())
}

fn degrade(
    options: &DriveOptions,
    active: &mut BTreeMap<String, TokenSync>,
    parts: &mut BTreeMap<String, OpenPart>,
    track: &mut Track,
    ordinal: &mut i64,
    report: &mut DriveReport,
    reason: &str,
    session_id: &str,
) {
    gap_all(active);
    track.seen_books.clear();
    track.resynced = false;
    let started = received_at_us() / 1000;
    track.gap_open_ms = Some(started);
    let detail =
        format!("{{\"started_ms\":{started},\"backfill\":\"unavailable\",\"recoverable\":false}}");
    note_gap(options, report, reason, session_id, &detail);
    let received = started.saturating_mul(1000);
    for part in parts.values_mut() {
        part.writer
            .mark_gap(*ordinal, received, session_id, reason, started);
        *ordinal += 1;
    }
}

fn emit_progress(
    options: &DriveOptions,
    report: &DriveReport,
    parts: &BTreeMap<String, OpenPart>,
    track: &Track,
) {
    let now = received_at_us() / 1000;
    let phase = if report.status == "insufficient_storage" {
        "insufficient_storage"
    } else if report.status == "storage_unavailable" {
        "storage_unavailable"
    } else if track.gap_open_ms.is_some() {
        "reconnecting"
    } else if track
        .last_market
        .map(|instant| instant.elapsed() >= Duration::from_secs(60))
        .unwrap_or(false)
    {
        "quiet"
    } else if track.last_market.is_none() {
        "awaiting_snapshot"
    } else {
        "live"
    };
    emit(
        options,
        DriveEvent::Progress(Progress {
            phase: phase.into(),
            events_received: report.rows.saturating_add(report.duplicates),
            events_persisted: report.parts.iter().map(|part| part.rows).sum(),
            duplicates: report.duplicates,
            parse_errors: report.parse_errors,
            reconnects: report.sessions.saturating_sub(1),
            last_event_us: report.last_event_us,
            disk_free_bytes: free_bytes(&options.cache_dir),
            active_segment: parts.values().next().map(|part| part.segment_id.clone()),
            manifest_ok: report.manifest_ok,
            backfill: if report.backfill.is_empty() {
                "unavailable".into()
            } else {
                report.backfill.clone()
            },
            gap_open_ms: track.gap_open_ms.map(|started| now.saturating_sub(started)),
            checkpoint: report.checkpoint.clone(),
        }),
    );
}

fn emit(options: &DriveOptions, event: DriveEvent) {
    if let Some(events) = &options.events {
        let _ = events.send(event);
    }
}

fn wanted_tokens(desired: &watch::Receiver<Vec<DesiredToken>>) -> BTreeSet<String> {
    desired
        .borrow()
        .iter()
        .map(|token| token.token_id.clone())
        .collect()
}

fn release_unwanted(
    options: &DriveOptions,
    desired: &watch::Receiver<Vec<DesiredToken>>,
    session_id: &str,
    active: &mut BTreeMap<String, TokenSync>,
    parts: &mut BTreeMap<String, OpenPart>,
    known: &BTreeMap<String, String>,
    seen_facts: &mut BTreeSet<String>,
    track: &mut Track,
    report: &mut DriveReport,
) {
    let wanted = wanted_tokens(desired);
    let stale: Vec<String> = parts
        .keys()
        .filter(|id| !wanted.contains(*id))
        .cloned()
        .collect();
    for token in stale {
        if let Some(part) = parts.remove(&token) {
            let condition = known
                .get(&token)
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            finish_part(
                options, part, session_id, &condition, &token, "complete", seen_facts, track,
                report,
            );
        }
        active.remove(&token);
    }
}

fn rotate_aged(
    options: &DriveOptions,
    session_id: &str,
    parts: &mut BTreeMap<String, OpenPart>,
    known: &BTreeMap<String, String>,
    seen_facts: &mut BTreeSet<String>,
    track: &mut Track,
    report: &mut DriveReport,
) {
    if options.segment_max_age.is_zero() {
        return;
    }
    let due: Vec<String> = parts
        .iter()
        .filter(|(_, part)| {
            part.writer.len() > 0 && part.opened.elapsed() >= options.segment_max_age
        })
        .map(|(token, _)| token.clone())
        .collect();
    for token in due {
        if let Some(part) = parts.remove(&token) {
            report.rotations += 1;
            let condition = known
                .get(&token)
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            finish_part(
                options, part, session_id, &condition, &token, "complete", seen_facts, track,
                report,
            );
        }
    }
}

fn finish_part(
    options: &DriveOptions,
    part: OpenPart,
    session_id: &str,
    condition: &str,
    token: &str,
    requested: &str,
    seen_facts: &mut BTreeSet<String>,
    track: &mut Track,
    report: &mut DriveReport,
) {
    let segment_id = part.segment_id.clone();
    let closed = match part.writer.close(requested) {
        Ok(closed) => closed,
        Err(_) => {
            track.staged.remove(token);
            note_gap(
                options,
                report,
                "segment_flush_failed",
                session_id,
                "{\"backfill\":\"unavailable\",\"recoverable\":false}",
            );
            return;
        }
    };
    if closed.bytes == 0 || !closed.path.is_file() {
        track.staged.remove(token);
        return;
    }
    if let Some(keys) = track.staged.remove(token) {
        seen_facts.extend(keys);
    }
    match advance_checkpoint(&options.cache_dir, &closed.path) {
        Ok(checkpoint) => report.checkpoint = Some(checkpoint.segment_id),
        Err(_) => note_gap(
            options,
            report,
            "checkpoint_failed",
            session_id,
            "{\"backfill\":\"unavailable\",\"recoverable\":false}",
        ),
    }
    let record = PartRecord {
        session_id: session_id.to_string(),
        segment_id,
        condition_id: condition.to_string(),
        token_id: token.to_string(),
        path: closed.path.display().to_string(),
        sha256: closed.sha256.clone(),
        bytes: closed.bytes,
        status: closed.status.clone(),
        rows: closed.rows,
        snapshots: closed.snapshots,
        deltas: closed.deltas,
        trades: closed.trades,
        gaps: closed.gaps,
        data_start_ms: closed.data_start_ms,
        data_end_ms: closed.data_end_ms,
    };
    report.snapshots += closed.snapshots;
    report.deltas += closed.deltas;
    report.trades += closed.trades;
    report.bytes += closed.bytes;
    report.sha256 = Some(closed.sha256);
    if !matches!(
        report.status.as_str(),
        "insufficient_storage" | "storage_unavailable"
    ) {
        report.status = closed.status;
    }
    emit(options, DriveEvent::SegmentClosed(record.clone()));
    report.parts.push(record);
}

fn store_frame(
    options: &DriveOptions,
    desired: &watch::Receiver<Vec<DesiredToken>>,
    session_id: &str,
    active: &mut BTreeMap<String, TokenSync>,
    parts: &mut BTreeMap<String, OpenPart>,
    known: &mut BTreeMap<String, String>,
    ordinal: &mut i64,
    seen_facts: &mut BTreeSet<String>,
    track: &mut Track,
    report: &mut DriveReport,
    text: &str,
    apply: bool,
) {
    let received = received_at_us();
    let wanted = wanted_tokens(desired);
    match parse_frame(text) {
        Err(_) => {
            report.parse_errors += 1;
            note_gap(
                options,
                report,
                "invalid_payload",
                session_id,
                "{\"backfill\":\"unavailable\",\"recoverable\":false}",
            );
            for part in parts.values_mut() {
                part.writer.mark_gap(
                    *ordinal,
                    received,
                    session_id,
                    "invalid_payload",
                    received / 1000,
                );
                *ordinal += 1;
            }
        }
        Ok(Frame::Heartbeat) => report.pings += 1,
        Ok(Frame::Events(rows)) => {
            for row in rows {
                let Some(token) = row.token_id.clone() else {
                    continue;
                };
                if !wanted.is_empty() && !wanted.contains(&token) {
                    continue;
                }
                if duplicate_row(&token, &row, active, seen_facts, track) {
                    report.duplicates += 1;
                    continue;
                }
                let condition = row
                    .condition_id
                    .clone()
                    .or_else(|| known.get(&token).cloned())
                    .unwrap_or_else(|| "unknown".into());
                if !crate::clob_capture::market_data::kind_allowed(
                    &options.kind_filters,
                    &condition,
                    &row.event_kind,
                ) {
                    continue;
                }
                known
                    .entry(token.clone())
                    .or_insert_with(|| condition.clone());
                active.entry(token.clone()).or_default();
                let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
                let mut rotate = false;
                {
                    let part = match parts.entry(token.clone()) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            let segment_id = Uuid::new_v4().to_string();
                            match PartWriter::create(
                                &options.cache_dir,
                                &condition,
                                &token,
                                &date,
                                &segment_id,
                            ) {
                                Ok(writer) => {
                                    emit(
                                        options,
                                        DriveEvent::SegmentOpen {
                                            session_id: session_id.to_string(),
                                            segment_id: segment_id.clone(),
                                            condition_id: condition.clone(),
                                            token_id: token.clone(),
                                            path: writer.final_path().display().to_string(),
                                        },
                                    );
                                    slot.insert(OpenPart {
                                        writer,
                                        segment_id,
                                        opened: Instant::now(),
                                    })
                                }
                                Err(_) => {
                                    note_gap(
                                        options,
                                        report,
                                        "parquet_create",
                                        session_id,
                                        "{\"backfill\":\"unavailable\",\"recoverable\":false}",
                                    );
                                    continue;
                                }
                            }
                        }
                        std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                    };
                    if apply {
                        let outcome = apply_row(active.get_mut(&token).unwrap(), &row);
                        if row.event_kind == "book" && outcome == Apply::Synced && !track.resynced {
                            track.resynced = true;
                            let started = track.gap_open_ms.take();
                            let detail = format!("snapshot started_ms={}", started.unwrap_or(0));
                            let _ = append_lifecycle(&options.cache_dir, "resubscribed", &detail);
                            emit(
                                options,
                                DriveEvent::Lifecycle {
                                    session_id: session_id.to_string(),
                                    phase: "resubscribed".into(),
                                    detail,
                                },
                            );
                        }
                    }
                    if let Some(key) = fact_key(&row) {
                        track.staged.entry(token.clone()).or_default().insert(key);
                    }
                    if row.event_kind == "book" {
                        if let Some(hash) = row.source_hash.clone() {
                            track.seen_books.insert(token.clone(), hash);
                        }
                    }
                    track.last_market = Some(Instant::now());
                    report.last_event_us = Some(received);
                    part.writer.push(*ordinal, received, session_id, row);
                    *ordinal += 1;
                    report.rows += 1;
                    rotate = options.segment_max_rows > 0
                        && part.writer.len() >= options.segment_max_rows;
                }
                if rotate {
                    report.rotations += 1;
                    if let Some(done) = parts.remove(&token) {
                        finish_part(
                            options, done, session_id, &condition, &token, "complete", seen_facts,
                            track, report,
                        );
                    }
                }
            }
            let (used, free) = if track.disk_checked.elapsed() <= Duration::from_secs(3) {
                (track.disk_used, track.disk_free)
            } else {
                let used = directory_bytes(&options.cache_dir.join("v1/provider=polymarket_clob"));
                let free = free_bytes(&options.cache_dir);
                track.disk_used = used;
                track.disk_free = free;
                track.disk_checked = Instant::now();
                (used, free)
            };
            match super::logic::disk_decision(
                used,
                free,
                options.warn_bytes,
                options.limit_bytes,
                options.free_floor_bytes,
            ) {
                DiskDecision::Stop => {
                    report.disk = "insufficient_storage".into();
                    report.status = "insufficient_storage".into();
                }
                DiskDecision::Warn => report.disk = "warn".into(),
                DiskDecision::Ok => {}
            }
        }
    }
}

fn duplicate_row(
    token: &str,
    row: &super::logic::CapturedRow,
    active: &BTreeMap<String, TokenSync>,
    seen_facts: &BTreeSet<String>,
    track: &Track,
) -> bool {
    if row.event_kind == "book"
        && active
            .get(token)
            .is_some_and(|sync| sync.state == SyncState::Synced)
    {
        if let Some(hash) = row.source_hash.as_deref() {
            if track.seen_books.get(token).map(String::as_str) == Some(hash) {
                return true;
            }
        }
    }
    match fact_key(row) {
        Some(key) => {
            seen_facts.contains(&key)
                || track
                    .staged
                    .get(token)
                    .is_some_and(|keys| keys.contains(&key))
        }
        None => false,
    }
}

fn received_at_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn token(id: &str) -> DesiredToken {
        DesiredToken {
            condition_id: "0xabc".into(),
            token_id: id.into(),
            outcome: "yes".into(),
            consumers: Default::default(),
        }
    }

    fn options(addr: std::net::SocketAddr, dir: PathBuf, max_run: Duration) -> DriveOptions {
        DriveOptions {
            url: format!("ws://{addr}"),
            cache_dir: dir,
            heartbeat: Duration::from_millis(20),
            capacity: 8,
            max_run: Some(max_run),
            reconnect_delay: Duration::from_millis(20),
            warn_bytes: u64::MAX / 4,
            limit_bytes: u64::MAX / 2,
            free_floor_bytes: 0,
            pace: Duration::ZERO,
            segment_max_rows: 0,
            segment_max_age: Duration::ZERO,
            halt: None,
            events: None,
            kind_filters: std::collections::BTreeMap::new(),
            startup_recovery: None,
        }
    }

    #[tokio::test]
    async fn peer_reset_unblocks_the_blocking_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_millis(500), socket.next()).await;
            let _ = socket.send(Message::Text("hi".into())).await;
            let _ = socket.get_mut().set_linger(Some(Duration::ZERO));
            drop(socket);
        });
        let url = format!("ws://{addr}");
        let started = Instant::now();
        let (first_ok, second_err, elapsed) = tokio::task::spawn_blocking(move || {
            let mut socket = super::dial(&url).unwrap();
            socket.send(super::WsMessage::Text("hello".into())).unwrap();
            let first = socket.read();
            let second = socket.read();
            (first.is_ok(), second.is_err(), started.elapsed())
        })
        .await
        .unwrap();
        assert!(
            first_ok && second_err,
            "first_ok={first_ok} second_err={second_err} elapsed={elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(800), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn mock_socket_snapshots_reconnects_and_keeps_a_gap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for round in 0..2 {
                let Ok(accepted) =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
                else {
                    break;
                };
                let (stream, _) = accepted.unwrap();
                let Ok(mut socket) = accept_async(stream).await else {
                    continue;
                };
                let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
                let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"h","bids":[{"price":"0.42","size":"10"}],"asks":[{"price":"0.44","size":"8"}]}"#;
                if socket.send(Message::Text(book.into())).await.is_err() {
                    continue;
                }
                if round == 0 {
                    let delta = r#"{"event_type":"price_change","market":"0xabc","timestamp":"1780697558000","price_changes":[{"asset_id":"yes-token","price":"0.42","size":"0","side":"BUY","hash":"d"}]}"#;
                    let _ = socket.send(Message::Text(delta.into())).await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                } else {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                let _ = socket.get_mut().set_linger(Some(Duration::ZERO));
                drop(socket);
            }
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-cap-{}", Uuid::new_v4()));
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            run_drive(options(addr, dir.clone(), Duration::from_millis(2500)), rx),
        )
        .await
        .expect("reconnect drive");
        assert!(
            report.sessions >= 2,
            "sessions {} gaps {} status {:?}",
            report.sessions,
            report.gaps,
            report.status
        );
        assert!(report.snapshots >= 2, "snapshots {}", report.snapshots);
        assert!(report.gaps >= 1, "gaps {}", report.gaps);
        assert_ne!(report.status, "complete");
        assert!(report.bytes > 0);
        assert_eq!(report.sha256.unwrap().len(), 64);
        assert!(report.parts.len() >= 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn heartbeat_dynamic_subscribe_and_clean_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (saw_tx, saw_rx) = watch::channel((false, false, false));
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel(2);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let mut ping = false;
            let mut sub = false;
            let mut unsub = false;
            while let Some(Ok(msg)) = socket.next().await {
                let Message::Text(text) = msg else { continue };
                let s = text.to_string();
                if s == "PING" {
                    ping = true;
                }
                if s.contains("\"operation\":\"subscribe\"") && s.contains("no-token") {
                    sub = true;
                    let book = r#"{"event_type":"book","asset_id":"no-token","market":"0xabc","timestamp":"1780697558100","bids":[{"price":"0.50","size":"1"}],"asks":[]}"#;
                    let _ = socket.send(Message::Text(book.into())).await;
                    let _ = step_tx.send(1).await;
                }
                if s.contains("\"operation\":\"unsubscribe\"") && s.contains("yes-token") {
                    unsub = true;
                    let _ = step_tx.send(2).await;
                }
                let _ = saw_tx.send((ping, sub, unsub));
            }
        });
        let (tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-cap-{}", Uuid::new_v4()));
        let mut opts = options(addr, dir.clone(), Duration::from_millis(1200));
        opts.heartbeat = Duration::from_millis(30);
        let drive = tokio::spawn(run_drive(opts, rx));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut no = token("no-token");
        no.outcome = "no".into();
        tx.send(vec![token("yes-token"), no.clone()]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), step_rx.recv())
                .await
                .ok()
                .flatten(),
            Some(1)
        );
        tx.send(vec![no]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), step_rx.recv())
                .await
                .ok()
                .flatten(),
            Some(2)
        );
        let report = tokio::time::timeout(Duration::from_secs(2), drive)
            .await
            .expect("heartbeat drive")
            .unwrap();
        let (ping, sub, unsub) = *saw_rx.borrow();
        assert!(ping, "heartbeat missing");
        assert!(sub, "dynamic subscribe missing");
        assert!(unsub, "dynamic unsubscribe missing");
        assert!(report.pings_sent >= 1, "sent {}", report.pings_sent);
        assert_eq!(report.gaps, 0, "shutdown recorded a gap");
        assert_eq!(report.status, "complete");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn backpressure_records_a_gap_and_drops_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = socket.next().await;
            for n in 0..40 {
                let book = format!(
                    r#"{{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697558{n:03}","bids":[{{"price":"0.42","size":"10"}}],"asks":[]}}"#
                );
                if socket.send(Message::Text(book.into())).await.is_err() {
                    break;
                }
            }
            let _ = socket.next().await;
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-cap-{}", Uuid::new_v4()));
        let mut opts = options(addr, dir.clone(), Duration::from_millis(500));
        opts.capacity = 1;
        opts.pace = Duration::from_millis(30);
        let report = tokio::time::timeout(Duration::from_secs(3), run_drive(opts, rx))
            .await
            .expect("backpressure drive");
        assert!(
            report.gap_reasons.iter().any(|r| r == "backpressure"),
            "{:?}",
            report.gap_reasons
        );
        assert_ne!(report.status, "complete");
        assert!(report.rows > 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn file_rotation_keeps_the_socket_the_book_and_every_row() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicU64::new(0));
        let seen = accepts.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            let mut socket = accept_async(stream).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
            let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"h","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
            socket.send(Message::Text(book.into())).await.unwrap();
            for n in 1..=5 {
                let delta = format!(
                    r#"{{"event_type":"price_change","market":"0xabc","timestamp":"178069755800{n}","price_changes":[{{"asset_id":"yes-token","price":"0.42","size":"{n}","side":"BUY","hash":"d{n}"}}]}}"#
                );
                socket.send(Message::Text(delta.into())).await.unwrap();
            }
            while socket.next().await.is_some() {}
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-cap-{}", Uuid::new_v4()));
        let mut opts = options(addr, dir.clone(), Duration::from_millis(700));
        opts.segment_max_rows = 2;
        let report = tokio::time::timeout(Duration::from_secs(3), run_drive(opts, rx))
            .await
            .expect("rotation drive");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "rotation reconnected the socket"
        );
        assert_eq!(report.sessions, 1, "sessions {}", report.sessions);
        assert_eq!(report.gaps, 0, "gaps {:?}", report.gap_reasons);
        assert!(report.rotations >= 1, "rotations {}", report.rotations);
        assert!(report.parts.len() >= 2, "parts {}", report.parts.len());
        assert_eq!(
            report.parts.iter().map(|part| part.rows).sum::<u64>(),
            report.rows
        );
        assert_eq!(report.rows, 6, "rows {}", report.rows);
        assert!(report
            .token_states
            .iter()
            .any(|(id, state)| id == "yes-token" && state == "synced"));
        let session = report.parts[0].session_id.clone();
        assert!(report.parts.iter().all(|part| part.session_id == session));
        assert!(report
            .parts
            .iter()
            .all(|part| part.gaps == 0 && part.status == "complete"));
        let mut ordinals = Vec::new();
        for part in &report.parts {
            let bytes = std::fs::read(&part.path).unwrap();
            use sha2::Digest;
            let digest = sha2::Sha256::digest(&bytes);
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(hex, part.sha256);
            ordinals.extend(read_ordinals(&part.path));
        }
        ordinals.sort();
        assert_eq!(ordinals, (0..6).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unsubscribe_drops_later_events_and_keeps_the_other_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (step_tx, mut step_rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = socket.next().await {
                let Message::Text(text) = msg else { continue };
                let s = text.to_string();
                if s.contains("\"type\":\"market\"") && s.contains("yes-token") {
                    let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"y","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
                    let _ = socket.send(Message::Text(book.into())).await;
                    let _ = step_tx.send("yes-book").await;
                }
                if s.contains("\"operation\":\"subscribe\"") && s.contains("no-token") {
                    let book = r#"{"event_type":"book","asset_id":"no-token","market":"0xabc","timestamp":"1780697558100","hash":"n","bids":[{"price":"0.50","size":"3"}],"asks":[]}"#;
                    let _ = socket.send(Message::Text(book.into())).await;
                    let _ = step_tx.send("no-book").await;
                }
                if s.contains("\"operation\":\"unsubscribe\"") && s.contains("yes-token") {
                    let late = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697558200","hash":"late","bids":[{"price":"0.10","size":"1"}],"asks":[]}"#;
                    let _ = socket.send(Message::Text(late.into())).await;
                    let _ = step_tx.send("unsub").await;
                }
            }
        });
        let (tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-cap-{}", Uuid::new_v4()));
        let opts = options(addr, dir.clone(), Duration::from_millis(1500));
        let drive = tokio::spawn(run_drive(opts, rx));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), step_rx.recv())
                .await
                .ok()
                .flatten(),
            Some("yes-book")
        );
        let mut no = token("no-token");
        no.outcome = "no".into();
        tx.send(vec![token("yes-token"), no.clone()]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), step_rx.recv())
                .await
                .ok()
                .flatten(),
            Some("no-book")
        );
        tx.send(vec![no]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), step_rx.recv())
                .await
                .ok()
                .flatten(),
            Some("unsub")
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        let report = tokio::time::timeout(Duration::from_secs(3), drive)
            .await
            .expect("subscription drive")
            .unwrap();
        assert_eq!(report.sessions, 1);
        assert_eq!(report.gaps, 0, "{:?}", report.gap_reasons);
        assert!(
            report
                .token_states
                .iter()
                .any(|(id, state)| id == "no-token" && state == "synced"),
            "{:?}",
            report.token_states
        );
        assert!(
            report.token_states.iter().all(|(id, _)| id != "yes-token"),
            "removed token stayed active: {:?}",
            report.token_states
        );
        let yes_rows: u64 = report
            .parts
            .iter()
            .filter(|part| part.token_id == "yes-token")
            .map(|part| part.rows)
            .sum();
        assert_eq!(yes_rows, 1, "late book was stored");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn read_ordinals(path: &str) -> Vec<i64> {
        use arrow_array::{Array, Int64Array};
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        let file = std::fs::File::open(path).unwrap();
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap();
        let mut ordinals = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            let values = batch
                .column_by_name("receive_ordinal")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            let raw = batch
                .column_by_name("raw_payload")
                .unwrap()
                .as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .unwrap();
            for i in 0..batch.num_rows() {
                assert!(!raw.value(i).is_empty());
                ordinals.push(values.value(i));
            }
        }
        ordinals
    }

    #[tokio::test]
    async fn halt_flushes_a_durable_segment_with_a_manifest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
            let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"h","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
            let _ = socket.send(Message::Text(book.into())).await;
            while socket.next().await.is_some() {}
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let (halt_tx, halt_rx) = watch::channel(false);
        let dir = std::env::temp_dir().join(format!("clob-halt-{}", Uuid::new_v4()));
        let mut opts = options(addr, dir.clone(), Duration::from_secs(3));
        opts.halt = Some(halt_rx);
        let drive = tokio::spawn(run_drive(opts, rx));
        tokio::time::sleep(Duration::from_millis(200)).await;
        halt_tx.send(true).unwrap();
        let report = tokio::time::timeout(Duration::from_secs(3), drive)
            .await
            .expect("halt")
            .unwrap();
        assert!(report.rows >= 1, "rows {}", report.rows);
        assert!(report.checkpoint.is_some(), "checkpoint missing");
        assert!(report
            .parts
            .iter()
            .all(|part| part.status == "complete" && std::path::Path::new(&part.path).is_file()));
        assert!(report.parts.iter().all(|part| {
            let manifest =
                crate::clob_capture::recovery::manifest_path(std::path::Path::new(&part.path));
            manifest.is_file()
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_repeated_trade_is_stored_once_and_a_bad_frame_is_a_gap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
            let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"book-1","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
            let trade = r#"{"event_type":"last_trade_price","asset_id":"yes-token","market":"0xabc","timestamp":"1780697558010","price":"0.42","size":"1","side":"BUY","hash":"trade-1"}"#;
            let _ = socket.send(Message::Text(book.into())).await;
            let _ = socket.send(Message::Text(trade.into())).await;
            let _ = socket.send(Message::Text(trade.into())).await;
            let _ = socket.send(Message::Text("not-json".into())).await;
            while socket.next().await.is_some() {}
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-dedup-{}", Uuid::new_v4()));
        let report = tokio::time::timeout(
            Duration::from_secs(3),
            run_drive(options(addr, dir.clone(), Duration::from_millis(800)), rx),
        )
        .await
        .expect("dedup");
        assert_eq!(report.duplicates, 1, "duplicates {}", report.duplicates);
        assert!(report.parse_errors >= 1, "parse {}", report.parse_errors);
        assert!(
            report
                .gap_reasons
                .iter()
                .any(|reason| reason == "invalid_payload"),
            "{:?}",
            report.gap_reasons
        );
        assert_eq!(report.trades, 1, "trades {}", report.trades);
        assert_ne!(report.status, "complete");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_same_trade_is_not_written_again_after_a_restart() {
        let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"book-1","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
        let trade = r#"{"event_type":"last_trade_price","asset_id":"yes-token","market":"0xabc","timestamp":"1780697558010","price":"0.42","size":"1","side":"BUY","hash":"trade-restart"}"#;
        let dir = std::env::temp_dir().join(format!("clob-restart-{}", Uuid::new_v4()));
        for round in 0..2 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let payload_book = book.to_string();
            let payload_trade = trade.to_string();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
                let _ = socket.send(Message::Text(payload_book.into())).await;
                let _ = socket.send(Message::Text(payload_trade.into())).await;
                while socket.next().await.is_some() {}
            });
            let (_tx, rx) = watch::channel(vec![token("yes-token")]);
            let report = tokio::time::timeout(
                Duration::from_secs(3),
                run_drive(options(addr, dir.clone(), Duration::from_millis(700)), rx),
            )
            .await
            .expect("restart");
            if round == 0 {
                assert_eq!(report.trades, 1, "first trades {}", report.trades);
                assert!(report.checkpoint.is_some());
            } else {
                assert_eq!(
                    report.duplicates, 1,
                    "second duplicates {} reasons {:?}",
                    report.duplicates, report.gap_reasons
                );
                assert_eq!(report.trades, 0, "second run stored the trade again");
            }
        }
        let recovered = crate::clob_capture::reconcile_capture(&dir);
        assert_eq!(
            recovered
                .fact_keys
                .iter()
                .filter(|key| key.contains("trade-restart"))
                .count(),
            1
        );
        assert!(
            recovered.confirmed_segments >= 1,
            "segments {}",
            recovered.confirmed_segments
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn low_free_space_stops_after_a_durable_segment() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
            let book = r#"{"event_type":"book","asset_id":"yes-token","market":"0xabc","timestamp":"1780697557998","hash":"h","bids":[{"price":"0.42","size":"10"}],"asks":[]}"#;
            let _ = socket.send(Message::Text(book.into())).await;
            while socket.next().await.is_some() {}
        });
        let (_tx, rx) = watch::channel(vec![token("yes-token")]);
        let dir = std::env::temp_dir().join(format!("clob-full-{}", Uuid::new_v4()));
        let mut opts = options(addr, dir.clone(), Duration::from_millis(800));
        opts.free_floor_bytes = u64::MAX;
        let report = tokio::time::timeout(Duration::from_secs(3), run_drive(opts, rx))
            .await
            .expect("disk");
        assert_eq!(report.status, "insufficient_storage");
        assert!(report.rows >= 1);
        assert!(report
            .parts
            .iter()
            .any(|part| part.status == "insufficient_storage"
                && std::path::Path::new(&part.path).is_file()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
