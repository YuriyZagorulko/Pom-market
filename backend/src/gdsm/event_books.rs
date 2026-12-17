//! In-memory market books for PAPER execution. WebSocket trades only wake
//! the authoritative REST tape. The service has no archive or recorder handle.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use capture_v2::{
    book::{BookRegistry, Quality},
    normalize::from_ws_message,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::json;
use tokio::{
    sync::{watch, Notify},
    time,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use super::{Book, Level};

pub(super) const TOKENS_PER_CONNECTION: usize = 100;
/// Feed-lag samples kept between two controller reads (2 s apart).
const FEED_LAG_SAMPLES: usize = 4096;

#[derive(Default)]
pub(super) struct EventBooks {
    books: BookRegistry,
    clocks: BTreeMap<String, (u64, i64)>,
    pub(super) dirty: BTreeSet<String>,
    pub(super) trade_hints: BTreeSet<String>,
    pub(super) gaps: u64,
    pub(super) reconnects: u64,
    /// Venue-to-process delivery delay (ms) of accepted `price_change` events, one sample
    /// per event, drained by the capacity controller. A `book` snapshot is not sampled:
    /// its timestamp is the book's last change, which on a quiet market is long before
    /// the snapshot was sent.
    feed_lags_ms: Vec<u64>,
    resnapshot: BTreeSet<String>,
}

pub(super) type SharedBooks = Arc<Mutex<EventBooks>>;

#[derive(Debug)]
pub(super) struct BookView {
    pub(super) book: Book,
    pub(super) exchange_ms: i64,
    pub(super) received_us: i64,
    pub(super) min_size: Option<Decimal>,
}

impl EventBooks {
    pub(super) fn current(&self, token: &str, now_us: i64, max_age_us: i64) -> bool {
        self.clocks
            .get(token)
            .zip(self.books.tokens.get(token))
            .is_some_and(|((_, exchange_ms), book)| {
                now_us - exchange_ms * 1000 <= max_age_us
                    && now_us - book.last_received_us <= max_age_us
                    && book.tick_size.is_some()
                    && book.accepts_deltas()
                    && !(book.bids.is_empty() && book.asks.is_empty())
            })
    }

    /// Feed-lag samples collected since the last call.
    pub(super) fn take_feed_lags(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.feed_lags_ms)
    }

    pub(super) fn view(&self, token: &str) -> Option<BookView> {
        let book = self.books.tokens.get(token)?;
        let (_, exchange_ms) = self.clocks.get(token).copied()?;
        if !matches!(book.quality, Quality::LiveContiguous | Quality::Recovered)
            || !book.accepts_deltas()
        {
            return None;
        }
        let levels = |side: &BTreeMap<String, String>| -> Option<Vec<Level>> {
            side.iter()
                .map(|(price, size)| {
                    Some(Level {
                        price: price.parse().ok()?,
                        size: size.parse().ok()?,
                    })
                })
                .collect()
        };
        Some(BookView {
            book: Book {
                bids: levels(&book.bids)?,
                asks: levels(&book.asks)?,
                tick_size: book.tick_size.as_deref()?.parse().ok()?,
            },
            exchange_ms,
            received_us: book.last_received_us,
            min_size: book.min_order_size.as_deref().and_then(|s| s.parse().ok()),
        })
    }

    pub(super) fn invalidate(&mut self, tokens: &BTreeSet<String>, generation: u64) {
        for token in tokens {
            // A late shutdown of an old connection cannot invalidate a newer book.
            if self
                .clocks
                .get(token)
                .is_some_and(|(owner, _)| *owner == generation)
            {
                self.clocks.remove(token);
                self.books.tokens.remove(token);
                self.dirty.insert(token.clone());
                self.resnapshot.insert(token.clone());
                self.gaps += 1;
            }
        }
    }

    pub(super) fn retain(&mut self, tokens: &BTreeSet<String>) {
        self.clocks.retain(|token, _| tokens.contains(token));
        self.books.tokens.retain(|token, _| tokens.contains(token));
        self.dirty.retain(|token| tokens.contains(token));
        self.trade_hints.retain(|token| tokens.contains(token));
        self.resnapshot.retain(|token| tokens.contains(token));
    }

    fn accept(&mut self, payload: &str, received: i64, generation: u64, tokens: &BTreeSet<String>) {
        let Ok(events) = from_ws_message(payload, received) else {
            self.invalidate(tokens, generation);
            return;
        };
        for mut event in events {
            let Some(token) = event
                .token_id
                .clone()
                .filter(|token| tokens.contains(token))
            else {
                continue;
            };
            if event.event_type == "last_trade_price" {
                self.trade_hints.insert(token);
                continue;
            }
            if !matches!(
                event.event_type.as_str(),
                "book" | "price_change" | "tick_size_change" | "best_bid_ask"
            ) {
                continue;
            }
            let snapshot = event.event_type == "book";
            let previous = self.clocks.get(&token).copied();
            if !snapshot && !previous.is_some_and(|(owner, _)| owner == generation) {
                continue;
            }
            let Some(timestamp) = event
                .timestamp_exchange_ms
                .filter(|ms| *ms > 0 && *ms <= received / 1000 + 10_000)
            else {
                self.invalidate(&BTreeSet::from([token]), generation);
                continue;
            };
            if previous.is_some_and(|(owner, last)| owner == generation && timestamp < last) {
                self.invalidate(&BTreeSet::from([token]), generation);
                continue;
            }
            if event.event_type == "price_change" {
                let side_ok = event.side.as_deref().is_some_and(|side| {
                    ["buy", "sell", "bid", "ask"]
                        .iter()
                        .any(|valid| side.eq_ignore_ascii_case(valid))
                });
                let price_ok = event
                    .price
                    .as_deref()
                    .and_then(|value| value.parse::<Decimal>().ok())
                    .is_some_and(|price| price > Decimal::ZERO && price < Decimal::ONE);
                let size_ok = event
                    .size
                    .as_deref()
                    .and_then(|value| value.parse::<Decimal>().ok())
                    .is_some_and(|size| size >= Decimal::ZERO);
                if !side_ok || !price_ok || !size_ok {
                    self.invalidate(&BTreeSet::from([token]), generation);
                    continue;
                }
            }
            // A same-price BBO check validates the book but cannot advance its venue watermark.
            self.books.observe(&mut event);
            if !matches!(
                self.books.tokens[&token].quality,
                Quality::LiveContiguous | Quality::Recovered
            ) {
                self.invalidate(&BTreeSet::from([token]), generation);
                continue;
            }
            if snapshot {
                self.resnapshot.remove(&token);
            }
            if event.event_type == "price_change" && self.feed_lags_ms.len() < FEED_LAG_SAMPLES {
                self.feed_lags_ms
                    .push((received / 1000).saturating_sub(timestamp).max(0) as u64);
            }
            let watermark = if event.event_type == "best_bid_ask" {
                previous.map_or(timestamp, |(_, last)| last)
            } else {
                timestamp
            };
            self.clocks.insert(token.clone(), (generation, watermark));
            if event.event_type != "best_bid_ask" {
                self.dirty.insert(token);
            }
        }
    }
}

pub(super) async fn connection(
    url: String,
    shard: u32,
    mut desired: watch::Receiver<BTreeSet<String>>,
    books: SharedBooks,
    safety_wake: Arc<Notify>,
) {
    let mut epoch = 0u32;
    let mut retry = Duration::from_millis(250);
    loop {
        let mut tokens = desired.borrow_and_update().clone();
        if tokens.is_empty() {
            if desired.changed().await.is_err() {
                return;
            }
            continue;
        }
        epoch = epoch.wrapping_add(1);
        let generation = (u64::from(shard) << 32) | u64::from(epoch);
        if let Ok(Ok((mut ws, _))) =
            time::timeout(Duration::from_secs(5), connect_async(&url)).await
        {
            let subscribed = json!({"type":"market", "assets_ids":tokens, "initial_dump":true, "custom_feature_enabled":true});
            if ws
                .send(Message::Text(subscribed.to_string().into()))
                .await
                .is_ok()
            {
                let mut heartbeat = time::interval(Duration::from_secs(5));
                let mut last_frame = time::Instant::now();
                loop {
                    tokio::select! {
                        signal = desired.changed() => {
                            if signal.is_err() { return; }
                            let next = desired.borrow_and_update().clone();
                            let remove = tokens.difference(&next).cloned().collect::<BTreeSet<_>>();
                            let add = next.difference(&tokens).cloned().collect::<BTreeSet<_>>();
                            if !remove.is_empty() {
                                books.lock().unwrap().invalidate(&remove, generation);
                            }
                            let mut ok = true;
                            for (op, ids) in [("unsubscribe", remove), ("subscribe", add)] {
                                if !ids.is_empty() && ws.send(Message::Text(json!({"operation":op,"assets_ids":ids,"custom_feature_enabled":true}).to_string().into())).await.is_err() {
                                    ok = false;
                                    break;
                                }
                            }
                            if !ok || next.is_empty() { break; }
                            tokens = next;
                        }
                        _ = heartbeat.tick() => {
                            if last_frame.elapsed() >= Duration::from_secs(15)
                                || ws.send(Message::Text("PING".into())).await.is_err() { break; }
                            let refresh: Vec<_> = {
                                let cache = books.lock().unwrap();
                                cache.resnapshot.intersection(&tokens).cloned().collect()
                            };
                            if !refresh.is_empty() {
                                let mut ok = true;
                                for operation in ["unsubscribe","subscribe"] {
                                    if ws.send(Message::Text(json!({"operation":operation,"assets_ids":refresh,"custom_feature_enabled":true}).to_string().into())).await.is_err() {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok { break; }
                            }
                        }
                        frame = ws.next() => {
                            let Some(Ok(frame)) = frame else { break };
                            last_frame = time::Instant::now();
                            retry = Duration::from_millis(250);
                            match frame {
                                Message::Text(payload) if payload.as_str() != "PONG" && payload.as_str() != "pong" => {
                                    let mut cache = books.lock().unwrap();
                                    let previous_gaps = cache.gaps;
                                    cache.accept(payload.as_str(), Utc::now().timestamp_micros(), generation, &tokens);
                                    if cache.gaps != previous_gaps {
                                        safety_wake.notify_one();
                                    }
                                }
                                Message::Ping(payload) => {
                                    if ws.send(Message::Pong(payload)).await.is_err() { break; }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        {
            let mut cache = books.lock().unwrap();
            cache.invalidate(&tokens, generation);
            cache.reconnects += 1;
            safety_wake.notify_one();
        }
        time::sleep(retry).await;
        retry = (2 * retry).min(Duration::from_secs(15));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: &str, ts: i64) -> String {
        match kind {
            "book" => json!({
                "event_type":"book", "asset_id":"yes", "market":"condition", "timestamp":ts.to_string(),
                "bids":[{"price":"0.40","size":"200"}],"asks":[{"price":"0.43","size":"200"}],
                "tick_size":"0.01","min_order_size":"5"
            }),
            "delta" => json!({
                "event_type":"price_change","market":"condition", "timestamp":ts.to_string(),
                "price_changes":[{"asset_id":"yes","price":"0.41","size":"10","side":"BUY"}]
            }),
            _ => json!({"event_type":"last_trade_price", "asset_id":"yes","market":"condition",
                "timestamp":ts.to_string(),"price":"0.30","size":"10","side":"SELL"}),
        }.to_string()
    }

    /// PAPER run 2026-12-16/17: a quiet market's book is old, and the snapshot sent on
    /// subscription carries the time of its last change. Neither is delivery delay.
    #[test]
    fn feed_lag_is_sampled_once_per_price_change_and_never_from_a_snapshot() {
        let ts = 1_800_000_000_000;
        let tokens = BTreeSet::from(["yes".into()]);
        let mut state = EventBooks::default();
        // Snapshot of a book that last changed 9 s before it was delivered.
        state.accept(&frame("book", ts), (ts + 9_000) * 1000, 1, &tokens);
        assert!(state.take_feed_lags().is_empty());
        // A delta delivered 80 ms after the venue stamped it, then one delivered 3 s late.
        state.accept(&frame("delta", ts + 9_500), (ts + 9_580) * 1000, 1, &tokens);
        state.accept(
            &frame("delta", ts + 10_000),
            (ts + 13_000) * 1000,
            1,
            &tokens,
        );
        // A trade print and a local clock behind the venue add nothing negative.
        state.accept(
            &frame("trade", ts + 13_001),
            (ts + 13_002) * 1000,
            1,
            &tokens,
        );
        state.accept(
            &frame("delta", ts + 13_050),
            (ts + 13_010) * 1000,
            1,
            &tokens,
        );
        assert_eq!(state.take_feed_lags(), vec![80, 3_000, 0]);
        assert!(state.take_feed_lags().is_empty(), "drained once");
    }

    #[test]
    fn delta_needs_a_snapshot_from_this_generation_and_trade_never_moves_book() {
        let ts = 1_800_000_000_000;
        let tokens = BTreeSet::from(["yes".into()]);
        let mut state = EventBooks::default();
        state.accept(&frame("delta", ts), ts * 1000, 1, &tokens);
        assert!(state.view("yes").is_none());
        state.accept(&frame("book", ts), ts * 1000, 1, &tokens);
        state.accept(&frame("trade", ts + 1), (ts + 1) * 1000, 1, &tokens);
        assert!(state.trade_hints.contains("yes"));
        assert_eq!(state.view("yes").unwrap().exchange_ms, ts);
        state.accept(&frame("delta", ts + 1), (ts + 1) * 1000, 1, &tokens);
        assert_eq!(
            state.view("yes").unwrap().book.best_bid().unwrap().price,
            Decimal::new(41, 2)
        );
        state.invalidate(&tokens, 1);
        state.accept(&frame("delta", ts + 2), (ts + 2) * 1000, 2, &tokens);
        assert!(state.view("yes").is_none());
        state.accept(&frame("book", ts + 3), (ts + 3) * 1000, 2, &tokens);
        state.invalidate(&tokens, 1);
        assert!(state.view("yes").is_some());
        state.accept(&frame("delta", ts + 2), (ts + 4) * 1000, 2, &tokens);
        assert!(state.view("yes").is_none());
        assert_eq!(state.gaps, 2);
    }

    #[test]
    fn invalid_delta_requires_a_new_snapshot_without_marking_the_book_fresh() {
        let ts = 1_800_000_000_000;
        let tokens = BTreeSet::from(["yes".into()]);
        let mut state = EventBooks::default();
        state.accept(&frame("book", ts), ts * 1000, 1, &tokens);
        assert!(state.current("yes", ts * 1000, 2_000_000));
        let invalid = frame("delta", ts + 1).replace("BUY", "unknown");
        state.accept(&invalid, (ts + 1) * 1000, 1, &tokens);
        assert!(!state.current("yes", (ts + 1) * 1000, 2_000_000));
        state.accept(&frame("book", ts + 2), (ts + 2) * 1000, 1, &tokens);
        assert!(state.current("yes", (ts + 2) * 1000, 2_000_000));
    }
}
