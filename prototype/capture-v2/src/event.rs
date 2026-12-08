//! Versioned capture event. Monetary values stay decimal strings.
//! `raw_payload` is the original source document and is never rewritten.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const SCHEMA_VERSION: &str = "capture-v2.2";

fn default_provenance() -> String {
    "OBSERVED".to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Snappy,
    Zstd(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Analytical columns plus the original payload.
    Normalized,
    /// Identity columns plus the original payload only.
    Raw,
}

/// What a public event actually says. A smaller displayed size is `Reduced`,
/// which is not an execution and not a confirmed cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiquidityEffect {
    New,
    Increased,
    Reduced,
    Removed,
    Executed,
    Unchanged,
    Unknown,
}

impl LiquidityEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Increased => "increased",
            Self::Reduced => "reduced",
            Self::Removed => "removed",
            Self::Executed => "executed",
            Self::Unchanged => "unchanged",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "new" => Self::New,
            "increased" => Self::Increased,
            "reduced" => Self::Reduced,
            "removed" => Self::Removed,
            "executed" => Self::Executed,
            "unchanged" => Self::Unchanged,
            _ => Self::Unknown,
        }
    }
}

/// Classify an absolute price-level size. Execution is not inferred here.
pub fn classify_level(previous: Option<Decimal>, new_size: Decimal) -> (LiquidityEffect, Decimal) {
    let prev = previous.unwrap_or(Decimal::ZERO);
    let delta = new_size - prev;
    let effect = if new_size == Decimal::ZERO && prev > Decimal::ZERO {
        LiquidityEffect::Removed
    } else if prev == Decimal::ZERO && new_size > Decimal::ZERO {
        LiquidityEffect::New
    } else if delta > Decimal::ZERO {
        LiquidityEffect::Increased
    } else if delta < Decimal::ZERO {
        LiquidityEffect::Reduced
    } else {
        LiquidityEffect::Unchanged
    };
    (effect, delta)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureEvent {
    pub event_id: String,
    pub schema_version: String,
    pub source: String,
    pub event_type: String,
    /// OBSERVED, BACKFILLED, RECONSTRUCTED, or UNAVAILABLE.
    /// Derived book state is not stored by overwriting this.
    #[serde(default = "default_provenance")]
    pub provenance: String,
    pub market_id: Option<String>,
    pub condition_id: Option<String>,
    pub token_id: Option<String>,
    pub outcome: Option<String>,
    pub timestamp_exchange_ms: Option<i64>,
    pub timestamp_received_us: i64,
    pub timestamp_ingested_us: i64,
    /// Exchange sequence, when a source actually provides one. Public CLOB
    /// market messages do not. `ingest_seq` is assigned locally and is not this.
    pub sequence_number: Option<i64>,
    pub ingest_seq: i64,
    pub side: Option<String>,
    pub price: Option<String>,
    pub size: Option<String>,
    pub previous_size: Option<String>,
    pub delta: Option<String>,
    pub liquidity_effect: Option<String>,
    pub trade_id: Option<String>,
    pub transaction_hash: Option<String>,
    pub wallet_address: Option<String>,
    /// Set only from the request that produced the row.
    /// `taker_by_query_mode` means `taker_only=true` was sent.
    /// A row from `taker_only=false` leaves this empty: the payload has no role.
    #[serde(default)]
    pub wallet_role: Option<String>,
    pub book_hash: Option<String>,
    pub tick_size: Option<String>,
    pub min_order_size: Option<String>,
    pub bids_json: Option<String>,
    pub asks_json: Option<String>,
    pub raw_payload: String,
}

impl CaptureEvent {
    pub fn skeleton(source: &str, event_type: &str, raw_payload: &str, received_us: i64) -> Self {
        Self {
            event_id: stable_id(source, event_type, raw_payload),
            schema_version: SCHEMA_VERSION.into(),
            source: source.into(),
            event_type: event_type.into(),
            provenance: default_provenance(),
            wallet_role: None,
            market_id: None,
            condition_id: None,
            token_id: None,
            outcome: None,
            timestamp_exchange_ms: None,
            timestamp_received_us: received_us,
            timestamp_ingested_us: 0,
            sequence_number: None,
            ingest_seq: 0,
            side: None,
            price: None,
            size: None,
            previous_size: None,
            delta: None,
            liquidity_effect: None,
            trade_id: None,
            transaction_hash: None,
            wallet_address: None,
            book_hash: None,
            tick_size: None,
            min_order_size: None,
            bids_json: None,
            asks_json: None,
            raw_payload: raw_payload.to_string(),
        }
    }
}

pub fn stable_id(source: &str, event_type: &str, raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.update([0]);
    hasher.update(event_type.as_bytes());
    hasher.update([0]);
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn parse_decimal(value: &str) -> Option<Decimal> {
    Decimal::from_str_exact(value.trim()).ok()
}

pub fn format_decimal(value: Decimal) -> String {
    value.normalize().to_string()
}

/// Shard identity for every capture path. A missing or blank token keeps the
/// event id, so a token-less gap stays on one shard from append through
/// compaction and recovery. An empty string is not a shard key.
pub fn shard_key(token_id: Option<&str>, event_id: &str) -> String {
    match token_id.map(str::trim).filter(|token| !token.is_empty()) {
        Some(token) => token.to_string(),
        None => event_id.to_string(),
    }
}

pub fn shard_of(key: &str, shards: u32) -> u32 {
    let shards = shards.max(1);
    let mut hash: u32 = 2166136261;
    for byte in key.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16777619);
    }
    hash % shards
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_zero_is_removal_and_a_decrease_is_not_an_execution() {
        let (effect, _) = classify_level(Some(Decimal::new(5, 0)), Decimal::ZERO);
        assert_eq!(effect, LiquidityEffect::Removed);
        let (effect, delta) = classify_level(Some(Decimal::new(5, 0)), Decimal::new(2, 0));
        assert_eq!(effect, LiquidityEffect::Reduced);
        assert_eq!(delta, Decimal::new(-3, 0));
        assert_ne!(effect, LiquidityEffect::Executed);
    }

    #[test]
    fn decimal_strings_keep_exact_values_past_the_f64_mantissa() {
        let wide = "9007199254740993";
        let parsed = parse_decimal(wide).unwrap();
        assert_eq!(parsed.to_string(), wide);
        let price = parse_decimal("0.30").unwrap();
        assert_eq!(price, parse_decimal("0.3").unwrap());
        assert_eq!(format_decimal(price), "0.3");
    }
}
