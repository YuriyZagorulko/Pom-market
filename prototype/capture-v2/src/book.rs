//! Aggregate price-level book. This is not an order-level book.
//! Deltas are ignored until a snapshot exists, and after a gap, so a replay
//! cannot present a complete book across a hole.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::event::{format_decimal, parse_decimal, CaptureEvent, LiquidityEffect};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    /// First snapshot applied and no gap is open.
    LiveContiguous,
    Incomplete,
    GapDetected,
    WaitingForSnapshot,
    /// Gap is open and the next snapshot has not arrived.
    Recovering,
    Recovered,
    Unavailable,
    Unknown,
}

impl Quality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveContiguous => "LIVE_CONTIGUOUS",
            Self::Incomplete => "INCOMPLETE",
            Self::GapDetected => "GAP_DETECTED",
            Self::WaitingForSnapshot => "WAITING_FOR_SNAPSHOT",
            Self::Recovering => "RECOVERING",
            Self::Recovered => "RECOVERED",
            Self::Unavailable => "UNAVAILABLE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapSpan {
    pub token_id: String,
    pub start_us: i64,
    pub end_us: Option<i64>,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenBook {
    pub token_id: String,
    pub condition_id: Option<String>,
    pub bids: BTreeMap<String, String>,
    pub asks: BTreeMap<String, String>,
    pub quality: Quality,
    pub tick_size: Option<String>,
    pub min_order_size: Option<String>,
    pub last_book_hash: Option<String>,
    pub gap_open: bool,
    pub updates_since_snapshot: u64,
    pub levels_ignored: u64,
    pub snapshot_mismatches: u64,
    pub quote_disagreements: u64,
    pub sequence_gaps: u64,
    pub last_source_seq: Option<i64>,
    pub last_received_us: i64,
    #[serde(default)]
    pub gaps: Vec<GapSpan>,
}

impl TokenBook {
    pub fn new(token_id: &str) -> Self {
        Self {
            token_id: token_id.to_string(),
            condition_id: None,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            quality: Quality::WaitingForSnapshot,
            tick_size: None,
            min_order_size: None,
            last_book_hash: None,
            gap_open: false,
            updates_since_snapshot: 0,
            levels_ignored: 0,
            snapshot_mismatches: 0,
            quote_disagreements: 0,
            sequence_gaps: 0,
            last_source_seq: None,
            last_received_us: 0,
            gaps: Vec::new(),
        }
    }

    pub fn accepts_deltas(&self) -> bool {
        !self.gap_open
            && matches!(
                self.quality,
                Quality::LiveContiguous | Quality::Recovered | Quality::Incomplete
            )
    }

    pub fn mark_gap(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.gap_open = true;
        self.gaps.push(GapSpan {
            token_id: self.token_id.clone(),
            start_us: self.last_received_us,
            end_us: None,
            reason: "stream discontinuity".into(),
        });
        self.quality = Quality::Recovering;
    }

    pub fn mark_unavailable(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.gap_open = true;
        self.quality = Quality::Unavailable;
    }

    pub fn note_sequence(&mut self, sequence: Option<i64>) {
        let Some(sequence) = sequence else {
            return;
        };
        if let Some(prev) = self.last_source_seq {
            if sequence != prev + 1 {
                self.sequence_gaps += 1;
                self.mark_gap();
            }
        }
        self.last_source_seq = Some(sequence);
    }

    pub fn apply_snapshot(
        &mut self,
        bids: &[(String, String)],
        asks: &[(String, String)],
        hash: Option<String>,
        tick: Option<String>,
        min_size: Option<String>,
    ) {
        let next_bids = level_map(bids);
        let next_asks = level_map(asks);
        let diverged = self.accepts_deltas() && (self.bids != next_bids || self.asks != next_asks);
        if diverged {
            self.snapshot_mismatches += 1;
        }
        let first = matches!(self.quality, Quality::WaitingForSnapshot | Quality::Unknown)
            && !self.gap_open;
        let had_problem = self.gap_open
            || diverged
            || matches!(
                self.quality,
                Quality::GapDetected | Quality::Recovering | Quality::Unavailable
            );
        self.bids = next_bids;
        self.asks = next_asks;
        self.last_book_hash = hash;
        if tick.is_some() {
            self.tick_size = tick;
        }
        if min_size.is_some() {
            self.min_order_size = min_size;
        }
        self.updates_since_snapshot = 0;
        if self.gap_open {
            if let Some(gap) = self.gaps.last_mut() {
                if gap.end_us.is_none() {
                    gap.end_us = Some(self.last_received_us);
                }
            }
        }
        self.gap_open = false;
        self.quality = if first && !diverged {
            Quality::LiveContiguous
        } else if had_problem {
            Quality::Recovered
        } else {
            Quality::LiveContiguous
        };
    }

    /// Apply an absolute aggregate size. Returns false when the book cannot
    /// accept the delta (no snapshot, or an open gap).
    pub fn apply_level(&mut self, side: &str, price: &str, size: &str) -> bool {
        if !self.accepts_deltas() {
            self.levels_ignored += 1;
            return false;
        }
        let Some(price_key) = canonical(price) else {
            self.levels_ignored += 1;
            return false;
        };
        let Some(size_dec) = parse_decimal(size) else {
            self.levels_ignored += 1;
            return false;
        };
        let book = if side.eq_ignore_ascii_case("buy") || side.eq_ignore_ascii_case("bid") {
            &mut self.bids
        } else {
            &mut self.asks
        };
        if size_dec == Decimal::ZERO {
            book.remove(&price_key);
        } else {
            book.insert(price_key, format_decimal(size_dec));
        }
        self.updates_since_snapshot += 1;
        true
    }

    pub fn level(&self, side: &str, price: &str) -> Option<Decimal> {
        let key = canonical(price)?;
        let book = if side.eq_ignore_ascii_case("buy") || side.eq_ignore_ascii_case("bid") {
            &self.bids
        } else {
            &self.asks
        };
        book.get(&key).and_then(|value| parse_decimal(value))
    }

    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.keys().filter_map(|k| parse_decimal(k)).max()
    }

    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.keys().filter_map(|k| parse_decimal(k)).min()
    }

    pub fn check_quote(&mut self, best_bid: Option<&str>, best_ask: Option<&str>) {
        if !self.accepts_deltas() {
            return;
        }
        let mut disagree = false;
        if let Some(price) = best_bid.and_then(parse_decimal) {
            if self.best_bid() != Some(price) {
                disagree = true;
            }
        }
        if let Some(price) = best_ask.and_then(parse_decimal) {
            if self.best_ask() != Some(price) {
                disagree = true;
            }
        }
        if disagree {
            self.quote_disagreements += 1;
            self.quality = Quality::Incomplete;
        }
    }
}

fn canonical(price: &str) -> Option<String> {
    parse_decimal(price).map(format_decimal)
}

fn level_map(levels: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (price, size) in levels {
        if let (Some(price), Some(size)) = (canonical(price), parse_decimal(size)) {
            if size > Decimal::ZERO {
                out.insert(price, format_decimal(size));
            }
        }
    }
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BookRegistry {
    pub tokens: BTreeMap<String, TokenBook>,
}

impl BookRegistry {
    pub fn token_mut(&mut self, token_id: &str) -> &mut TokenBook {
        self.tokens
            .entry(token_id.to_string())
            .or_insert_with(|| TokenBook::new(token_id))
    }

    /// Annotate derived size fields, then apply the event. Raw payload is untouched.
    pub fn observe(&mut self, event: &mut CaptureEvent) {
        let Some(token) = event.token_id.clone() else {
            if event.event_type == "gap" {
                for book in self.tokens.values_mut() {
                    book.mark_gap();
                }
            }
            return;
        };
        let book = self.token_mut(&token);
        if let Some(condition) = &event.condition_id {
            book.condition_id = Some(condition.clone());
        }
        book.last_received_us = event.timestamp_received_us;
        book.note_sequence(event.sequence_number);
        match event.event_type.as_str() {
            "book" => {
                let bids = decode_levels(event.bids_json.as_deref());
                let asks = decode_levels(event.asks_json.as_deref());
                book.apply_snapshot(
                    &bids,
                    &asks,
                    event.book_hash.clone(),
                    event.tick_size.clone(),
                    event.min_order_size.clone(),
                );
            }
            "price_change" => {
                let side = event.side.clone().unwrap_or_default();
                let price = event.price.clone().unwrap_or_default();
                let size = event.size.clone().unwrap_or_default();
                let previous = book.level(&side, &price);
                if book.apply_level(&side, &price, &size) {
                    if let Some(new_size) = parse_decimal(&size) {
                        let (effect, delta) = crate::event::classify_level(previous, new_size);
                        event.previous_size =
                            Some(format_decimal(previous.unwrap_or(Decimal::ZERO)));
                        event.delta = Some(format_decimal(delta));
                        event.liquidity_effect = Some(effect.as_str().into());
                    }
                } else {
                    event.liquidity_effect = Some(LiquidityEffect::Unknown.as_str().into());
                }
            }
            "best_bid_ask" => {
                book.check_quote(event.price.as_deref(), event.size.as_deref());
            }
            "tick_size_change" => {
                if let Some(tick) = &event.tick_size {
                    book.tick_size = Some(tick.clone());
                }
            }
            "last_trade_price" | "trade" => {
                event.liquidity_effect = Some(LiquidityEffect::Executed.as_str().into());
            }
            "gap" => book.mark_gap(),
            _ => {
                if book.quality == Quality::WaitingForSnapshot {
                    book.quality = Quality::Unknown;
                }
            }
        }
    }
}

pub fn decode_levels(json: Option<&str>) -> Vec<(String, String)> {
    let Some(json) = json else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let price = item.get("price").map(json_numberish)?;
            let size = item.get("size").map(json_numberish)?;
            Some((price, size))
        })
        .collect()
}

fn json_numberish(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CaptureEvent;

    fn ev(kind: &str, token: &str) -> CaptureEvent {
        let mut event = CaptureEvent::skeleton("test", kind, kind, 1);
        event.token_id = Some(token.into());
        event
    }

    #[test]
    fn full_depth_snapshot_then_removal_and_gap() {
        let mut books = BookRegistry::default();
        let mut snap = ev("book", "yes");
        let bids = (1..=40)
            .map(|i| format!(r#"{{"price":"0.{i:02}","size":"10"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        snap.bids_json = Some(format!("[{bids}]"));
        snap.asks_json = Some(r#"[{"price":"0.90","size":"4"}]"#.into());
        snap.tick_size = Some("0.01".into());
        books.observe(&mut snap);
        let book = books.tokens.get("yes").unwrap();
        assert_eq!(book.bids.len(), 40);
        assert_eq!(book.quality, Quality::LiveContiguous);

        let mut up = ev("price_change", "yes");
        up.side = Some("BUY".into());
        up.price = Some("0.40".into());
        up.size = Some("15".into());
        books.observe(&mut up);
        assert_eq!(up.liquidity_effect.as_deref(), Some("increased"));

        let mut gone = ev("price_change", "yes");
        gone.side = Some("BUY".into());
        gone.price = Some("0.40".into());
        gone.size = Some("0".into());
        books.observe(&mut gone);
        assert_eq!(gone.liquidity_effect.as_deref(), Some("removed"));
        assert!(books.tokens["yes"].level("BUY", "0.40").is_none());

        let mut shrink = ev("price_change", "yes");
        shrink.side = Some("SELL".into());
        shrink.price = Some("0.90".into());
        shrink.size = Some("1".into());
        books.observe(&mut shrink);
        assert_eq!(shrink.liquidity_effect.as_deref(), Some("reduced"));
        assert_ne!(shrink.liquidity_effect.as_deref(), Some("executed"));

        let mut gap = ev("gap", "yes");
        books.observe(&mut gap);
        assert_eq!(books.tokens["yes"].quality, Quality::Recovering);
        let mut late = ev("price_change", "yes");
        late.side = Some("BUY".into());
        late.price = Some("0.10".into());
        late.size = Some("3".into());
        books.observe(&mut late);
        assert_eq!(late.liquidity_effect.as_deref(), Some("unknown"));
        assert!(books.tokens["yes"].bids.is_empty());
        assert_ne!(books.tokens["yes"].quality, Quality::LiveContiguous);
    }

    #[test]
    fn snapshot_mismatch_is_recovered_not_silently_complete() {
        let mut books = BookRegistry::default();
        let mut snap = ev("book", "yes");
        snap.bids_json = Some(r#"[{"price":"0.40","size":"5"}]"#.into());
        snap.asks_json = Some("[]".into());
        books.observe(&mut snap);
        let mut snap2 = ev("book", "yes");
        snap2.bids_json = Some(r#"[{"price":"0.10","size":"1"}]"#.into());
        snap2.asks_json = Some("[]".into());
        books.observe(&mut snap2);
        let book = &books.tokens["yes"];
        assert_eq!(book.snapshot_mismatches, 1);
        assert_eq!(book.quality, Quality::Recovered);
        assert_eq!(book.level("BUY", "0.10").unwrap().to_string(), "1");
    }

    #[test]
    fn sequence_hole_opens_a_gap() {
        let mut books = BookRegistry::default();
        let mut snap = ev("book", "yes");
        snap.sequence_number = Some(1);
        snap.bids_json = Some(r#"[{"price":"0.4","size":"1"}]"#.into());
        snap.asks_json = Some("[]".into());
        books.observe(&mut snap);
        let mut delta = ev("price_change", "yes");
        delta.sequence_number = Some(4);
        delta.side = Some("BUY".into());
        delta.price = Some("0.4".into());
        delta.size = Some("2".into());
        books.observe(&mut delta);
        assert_eq!(books.tokens["yes"].sequence_gaps, 1);
        assert_eq!(books.tokens["yes"].quality, Quality::Recovering);
        assert_eq!(delta.liquidity_effect.as_deref(), Some("unknown"));
    }

    #[test]
    fn yes_and_no_books_stay_separate_and_a_gap_closes_only_after_a_snapshot() {
        let mut books = BookRegistry::default();
        let mut yes = ev("book", "yes");
        yes.bids_json = Some(r#"[{"price":"0.40","size":"5"}]"#.into());
        yes.asks_json = Some("[]".into());
        yes.timestamp_received_us = 10;
        books.observe(&mut yes);
        let mut no = ev("book", "no");
        no.bids_json = Some(r#"[{"price":"0.60","size":"5"}]"#.into());
        no.asks_json = Some("[]".into());
        books.observe(&mut no);
        assert_eq!(
            books.tokens["yes"]
                .level("BUY", "0.40")
                .unwrap()
                .to_string(),
            "5"
        );
        assert!(books.tokens["no"].level("BUY", "0.40").is_none());
        let mut gap = ev("gap", "yes");
        gap.timestamp_received_us = 20;
        books.observe(&mut gap);
        assert_eq!(books.tokens["yes"].quality, Quality::Recovering);
        assert!(books.tokens["yes"].gaps[0].end_us.is_none());
        assert_eq!(books.tokens["no"].quality, Quality::LiveContiguous);
        let mut back = ev("book", "yes");
        back.timestamp_received_us = 30;
        back.bids_json = Some(r#"[{"price":"0.41","size":"2"}]"#.into());
        back.asks_json = Some("[]".into());
        books.observe(&mut back);
        assert_eq!(books.tokens["yes"].quality, Quality::Recovered);
        assert_eq!(books.tokens["yes"].gaps[0].end_us, Some(30));
        assert_eq!(books.tokens["yes"].level("BUY", "0.40"), None);
    }
}
