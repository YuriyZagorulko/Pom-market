//! Historical data access. The engine is not tied to Marketlens.
//! Missing coverage is reported. Nothing is invented.

use serde::Serialize;

use super::engine::{Event, EventKind, Level};

#[derive(Clone, Debug, Serialize)]
pub struct Coverage {
    pub provider: String,
    pub dataset: String,
    pub coverage_pct: u8,
    pub book_snapshots: u64,
    pub trade_prints: u64,
    pub leader_trades: u64,
    pub resolutions: u64,
    pub confidence: String,
    pub note: String,
}

pub fn sample_dataset() -> Vec<Event> {
    vec![
        Event {
            seq: 0,
            ts_ms: 0,
            kind: EventKind::Snapshot {
                token: "yes".into(),
                bids: vec![Level {
                    price: rust_decimal::Decimal::new(39, 2),
                    size: rust_decimal::Decimal::from(80),
                }],
                asks: vec![Level {
                    price: rust_decimal::Decimal::new(40, 2),
                    size: rust_decimal::Decimal::from(80),
                }],
            },
        },
        Event {
            seq: 1,
            ts_ms: 1_000,
            kind: EventKind::Leader {
                leader_trade_id: "sample-leader-1".into(),
                market: "sample-market".into(),
                token: "yes".into(),
                complement: Some("no".into()),
                side_buy: true,
                price: rust_decimal::Decimal::new(40, 2),
                size: rust_decimal::Decimal::from(20),
                notional: rust_decimal::Decimal::new(8, 0),
            },
        },
        Event {
            seq: 2,
            ts_ms: 2_000,
            kind: EventKind::TradePrint {
                trade_id: "sample-print-1".into(),
                token: "yes".into(),
                mirror_id: Some("sample-print-1-no".into()),
                price: rust_decimal::Decimal::new(40, 2),
                size: rust_decimal::Decimal::from(5),
            },
        },
        Event {
            seq: 3,
            ts_ms: 30_000,
            kind: EventKind::Resolved {
                market: "sample-market".into(),
                winner_token: "yes".into(),
            },
        },
    ]
}

pub fn coverage_for(dataset: &str, events: &[Event]) -> Coverage {
    let book_snapshots = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Snapshot { .. }))
        .count() as u64;
    let trade_prints = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::TradePrint { .. }))
        .count() as u64;
    let leader_trades = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Leader { .. }))
        .count() as u64;
    let resolutions = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Resolved { .. }))
        .count() as u64;
    let confidence = if leader_trades == 0 || book_snapshots == 0 {
        "insufficient"
    } else if resolutions == 0 {
        "medium"
    } else {
        "high"
    };
    Coverage {
        provider: "fixture".into(),
        dataset: dataset.into(),
        coverage_pct: if confidence == "insufficient" { 0 } else { 100 },
        book_snapshots,
        trade_prints,
        leader_trades,
        resolutions,
        confidence: confidence.into(),
        note: "Public sample uses a synthetic clock in milliseconds, not a wall-clock archive."
            .into(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MarketlensPlan {
    pub requests: Vec<String>,
    pub note: String,
}

/// Day windows for a future download. No request is sent.
pub fn marketlens_plan(market: &str, from_ms: i64, to_ms: i64) -> MarketlensPlan {
    let mut requests = Vec::new();
    let day = 86_400_000;
    let mut cursor = from_ms;
    while cursor < to_ms && requests.len() < 31 {
        let end = (cursor + day).min(to_ms);
        requests.push(format!("/orderbook/{market}?from={cursor}&to={end}"));
        cursor = end;
    }
    MarketlensPlan {
        requests,
        note: "Plan only. The archive is not downloaded.".into(),
    }
}

pub fn marketlens_preflight(key_present: bool) -> Result<Coverage, String> {
    if !key_present {
        return Err("marketlens api key is not configured".into());
    }
    Err(
        "marketlens archive is not downloaded in this build; select the public sample dataset"
            .into(),
    )
}

pub fn error_contains_key(message: &str, key: &str) -> bool {
    !key.is_empty() && message.contains(key)
}
