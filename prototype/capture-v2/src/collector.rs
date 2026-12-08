//! Blocking CLOB market-channel client.
//!
//! Deltas are applied only after a `book` for that token on this connection.
//! A dropped socket records a gap and does not pretend the next connection
//! continues the previous book.
//!
//! A frame accepted here is not a durable capture. Durability starts at
//! `Store::sync_durable`: WAL fsync first, then the dedup batch. `PushOutcome::durable`
//! is the WAL bit only.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};

use crate::event::CaptureEvent;
use crate::normalize::from_ws_message;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub tokens: BTreeSet<String>,
    pub books_this_connection: BTreeSet<String>,
    pub stale_deltas: u64,
    pub malformed: u64,
}

impl Session {
    pub fn new(tokens: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            tokens: tokens.into_iter().map(Into::into).collect(),
            books_this_connection: BTreeSet::new(),
            stale_deltas: 0,
            malformed: 0,
        }
    }

    pub fn reset_connection(&mut self) {
        self.books_this_connection.clear();
    }
}

pub fn subscribe_message(tokens: &BTreeSet<String>) -> String {
    let ids: Vec<&str> = tokens.iter().map(String::as_str).collect();
    serde_json::json!({
        "assets_ids": ids,
        "type": "market",
        "initial_dump": true,
        "custom_feature_enabled": true
    })
    .to_string()
}

/// Normalize one text frame. Price changes that arrive before this connection's
/// book for that token are counted and dropped.
pub fn accept_frame(session: &mut Session, text: &str, received_us: i64) -> Vec<CaptureEvent> {
    if text == "PONG" || text == "pong" {
        return Vec::new();
    }
    let rows = match from_ws_message(text, received_us) {
        Ok(rows) => rows,
        Err(_) => {
            session.malformed += 1;
            return Vec::new();
        }
    };
    let mut kept = Vec::new();
    for row in rows {
        let token = row.token_id.clone().unwrap_or_default();
        if row.event_type == "book" && !token.is_empty() {
            session.books_this_connection.insert(token);
            kept.push(row);
            continue;
        }
        if matches!(
            row.event_type.as_str(),
            "price_change" | "best_bid_ask" | "tick_size_change" | "last_trade_price"
        ) && (token.is_empty() || !session.books_this_connection.contains(&token))
        {
            session.stale_deltas += 1;
            continue;
        }
        kept.push(row);
    }
    kept
}

pub fn gap_event(token: &str, received_us: i64) -> CaptureEvent {
    let raw =
        format!(r#"{{"event_type":"gap","asset_id":"{token}","reason":"websocket_disconnected"}}"#);
    let mut event = CaptureEvent::skeleton("clob_ws", "gap", &raw, received_us);
    event.token_id = Some(token.to_string());
    event.provenance = "OBSERVED".into();
    event
}

#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub connected: bool,
    pub subscribed_tokens: usize,
    pub books_this_connection: usize,
    pub reconnects: u64,
    pub gaps: u64,
    pub recoveries: u64,
    pub messages: u64,
    pub accepted: u64,
    pub stale_deltas: u64,
    pub malformed: u64,
    pub last_message_ms: Option<u128>,
}

pub struct CollectLimit {
    pub max_messages: u64,
    /// Failures inside one call. The recorder starts another call after this
    /// batch, so a temporary outage does not exit the process.
    pub max_reconnects: u32,
    pub ping_every: Duration,
    pub read_timeout: Duration,
    /// Added to the capped exponential delay. Tests use zero.
    pub backoff_floor: Duration,
    pub stop: Arc<AtomicBool>,
}

/// Backoff step. The shift never exceeds 5, so the delay stays bounded.
pub fn backoff_shift(attempt: u32) -> u32 {
    attempt.min(5)
}

impl CollectLimit {
    pub fn once(max_messages: u64) -> Self {
        Self {
            max_messages,
            max_reconnects: 2,
            ping_every: Duration::from_secs(10),
            read_timeout: Duration::from_secs(5),
            backoff_floor: Duration::from_millis(50),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub fn run<F>(
    url: &str,
    tokens: &[String],
    limit: &CollectLimit,
    mut on_event: F,
) -> Result<Health, String>
where
    F: FnMut(CaptureEvent),
{
    if tokens.is_empty() {
        return Err("no tokens to subscribe".into());
    }
    let mut session = Session::new(tokens.iter().cloned());
    let mut health = Health {
        connected: false,
        subscribed_tokens: session.tokens.len(),
        books_this_connection: 0,
        reconnects: 0,
        gaps: 0,
        recoveries: 0,
        messages: 0,
        accepted: 0,
        stale_deltas: 0,
        malformed: 0,
        last_message_ms: None,
    };
    let mut attempt = 0u32;
    while !limit.stop.load(Ordering::Relaxed) && health.messages < limit.max_messages {
        match connect_and_read(url, &mut session, limit, &mut health, &mut on_event) {
            Ok(done) if done => break,
            Ok(_) => {
                attempt = 0;
            }
            Err(err) if socket_failure(&err) => {
                health.connected = false;
                health.reconnects = health.reconnects.saturating_add(1);
                for token in session.books_this_connection.clone() {
                    health.gaps += 1;
                    on_event(gap_event(&token, now_us()));
                }
                session.reset_connection();
                health.books_this_connection = 0;
                if health.reconnects > u64::from(limit.max_reconnects) {
                    return Err(format!(
                        "reconnect batch exhausted after {} failures: {err}",
                        health.reconnects
                    ));
                }
                let shift = backoff_shift(attempt);
                attempt = attempt.saturating_add(1);
                let backoff = limit
                    .backoff_floor
                    .saturating_mul(1u32 << shift);
                if !backoff.is_zero() {
                    thread::sleep(backoff);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(health)
}

fn socket_failure(err: &str) -> bool {
    let err = err.to_ascii_lowercase();
    err == "eof"
        || err.contains("connection")
        || err.contains("timed")
        || err.contains("handshake")
        || err.contains("protocol")
        || err.contains("reset")
        || err.contains("refused")
        || err.contains("broken pipe")
        || err.contains("unable to connect")
        || err.contains("url error")
}

fn connect_and_read<F>(
    url: &str,
    session: &mut Session,
    limit: &CollectLimit,
    health: &mut Health,
    on_event: &mut F,
) -> Result<bool, String>
where
    F: FnMut(CaptureEvent),
{
    let (mut socket, _) = connect(url).map_err(|err| err.to_string())?;
    health.connected = true;
    set_timeout(&mut socket, limit.read_timeout)?;
    socket
        .send(Message::Text(subscribe_message(&session.tokens).into()))
        .map_err(|err| err.to_string())?;
    let mut last_ping = Instant::now();
    let had_books = !session.books_this_connection.is_empty();
    loop {
        if limit.stop.load(Ordering::Relaxed) || health.messages >= limit.max_messages {
            return Ok(true);
        }
        if last_ping.elapsed() >= limit.ping_every {
            socket
                .send(Message::Text("PING".into()))
                .map_err(|err| err.to_string())?;
            last_ping = Instant::now();
        }
        let message = match socket.read() {
            Ok(message) => message,
            Err(tungstenite::Error::Io(err))
                if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut =>
            {
                return Err("timed out".into());
            }
            Err(err) => return Err(format!("connection closed: {err}")),
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .map_err(|err| err.to_string())?;
                continue;
            }
            Message::Close(_) => return Err("connection closed: close".into()),
            _ => continue,
        };
        health.messages += 1;
        health.last_message_ms = Some(now_ms());
        let before = session.books_this_connection.len();
        let rows = accept_frame(session, &text, now_us());
        if session.books_this_connection.len() > before && had_books {
            health.recoveries += 1;
        }
        health.books_this_connection = session.books_this_connection.len();
        health.stale_deltas = session.stale_deltas;
        health.malformed = session.malformed;
        health.accepted += rows.len() as u64;
        for row in rows {
            on_event(row);
        }
    }
}

fn set_timeout(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    timeout: Duration,
) -> Result<(), String> {
    let stream = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream,
        MaybeTlsStream::Rustls(stream) => stream.get_mut(),
        _ => return Ok(()),
    };
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_micros() as i64)
        .unwrap_or(0)
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::accept;

    #[test]
    fn a_delta_before_this_connections_book_is_not_applied() {
        let mut session = Session::new(["yes".to_string()]);
        let early = r#"{"event_type":"price_change","asset_id":"yes","price":"0.4","size":"1","side":"BUY"}"#;
        assert!(accept_frame(&mut session, early, 1).is_empty());
        assert_eq!(session.stale_deltas, 1);
        let book = r#"{"event_type":"book","asset_id":"yes","bids":[{"price":"0.4","size":"2"}],"asks":[]}"#;
        assert_eq!(accept_frame(&mut session, book, 2).len(), 1);
        let later = r#"{"event_type":"price_change","asset_id":"yes","price":"0.4","size":"0","side":"BUY"}"#;
        let rows = accept_frame(&mut session, later, 3);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size.as_deref(), Some("0"));
        assert!(rows[0].wallet_address.is_none());
    }

    #[test]
    fn the_client_subscribes_over_a_real_socket_and_keeps_yes_and_no_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = accept(stream).unwrap();
            let sub = socket.read().unwrap();
            let text = sub.to_text().unwrap();
            assert!(text.contains("custom_feature_enabled"));
            assert!(text.contains("yes"));
            assert!(text.contains("no"));
            socket
                .send(Message::Text(
                    r#"{"event_type":"book","asset_id":"yes","market":"0x1","bids":[{"price":"0.40","size":"3"}],"asks":[]}"#
                        .into(),
                ))
                .unwrap();
            socket
                .send(Message::Text(
                    r#"{"event_type":"book","asset_id":"no","market":"0x1","bids":[{"price":"0.60","size":"4"}],"asks":[]}"#
                        .into(),
                ))
                .unwrap();
            socket
                .send(Message::Text(
                    r#"{"event_type":"price_change","asset_id":"yes","price":"0.40","size":"9","side":"BUY"}"#.into(),
                ))
                .unwrap();
        });
        let mut rows = Vec::new();
        let health = run(
            &format!("ws://127.0.0.1:{port}"),
            &["yes".into(), "no".into()],
            &CollectLimit::once(3),
            |event| rows.push(event),
        )
        .unwrap();
        assert_eq!(health.accepted, 3);
        assert_eq!(health.stale_deltas, 0);
        assert!(rows
            .iter()
            .any(|row| row.token_id.as_deref() == Some("yes") && row.event_type == "book"));
        assert!(rows.iter().any(|row| row.token_id.as_deref() == Some("no")
            && row.size.as_deref() == Some("9")
            || row.event_type == "price_change" && row.token_id.as_deref() == Some("yes")));
        let yes_change = rows
            .iter()
            .find(|row| row.event_type == "price_change")
            .unwrap();
        assert_eq!(yes_change.token_id.as_deref(), Some("yes"));
        assert_ne!(yes_change.token_id.as_deref(), Some("no"));
    }

    #[test]
    fn an_abrupt_close_and_a_refused_port_exhaust_one_bounded_batch() {
        assert_eq!(backoff_shift(99), 5);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for _ in 0..6 {
                if let Ok((stream, _)) = listener.accept() {
                    drop(stream);
                }
            }
        });
        let limit = CollectLimit {
            max_messages: 10,
            max_reconnects: 2,
            ping_every: Duration::from_secs(30),
            read_timeout: Duration::from_millis(200),
            backoff_floor: Duration::ZERO,
            stop: Arc::new(AtomicBool::new(false)),
        };
        let closed = run(
            &format!("ws://127.0.0.1:{port}"),
            &["yes".into()],
            &limit,
            |_| {},
        )
        .unwrap_err();
        assert!(
            closed.contains("reconnect batch exhausted"),
            "{closed}"
        );
        let refused = run("ws://127.0.0.1:1", &["yes".into()], &limit, |_| {}).unwrap_err();
        assert!(
            refused.contains("reconnect batch exhausted"),
            "{refused}"
        );
    }
}
