//! Dataset fingerprint without GdsmConfig (Strategy Lab fair comparison).

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::historical_backtest::{load_events, EventFilter, MarketSpec, STRATEGY_VERSION};

pub const DATASET_FINGERPRINT_VERSION: &str = "strategy-lab-dataset-1";

/// Hash of tape identity only (markets, window, sources, segment SHAs). Excludes GdsmConfig and capital.
pub fn dataset_fingerprint(
    markets: &[MarketSpec],
    filter: &EventFilter,
    sources: &[String],
    capture_dir: &Path,
) -> Result<String, String> {
    let events = load_events(capture_dir, filter)?;
    let mut shas: BTreeSet<String> = BTreeSet::new();
    for event in &events {
        if !event.segment_sha.is_empty() {
            shas.insert(event.segment_sha.clone());
        }
    }
    let segments: Vec<String> = shas.into_iter().collect();
    let market_json: Vec<_> = markets
        .iter()
        .map(|m| {
            json!({
                "condition_id": m.condition_id,
                "yes_token": m.yes_token,
                "no_token": m.no_token,
                "end_ts": m.end_ts,
            })
        })
        .collect();
    let body = json!({
        "version": DATASET_FINGERPRINT_VERSION,
        "engine": STRATEGY_VERSION,
        "conditions": filter.conditions,
        "from_ms": filter.from_ms,
        "to_ms": filter.to_ms,
        "providers": filter.providers,
        "sources": sources,
        "markets": market_json,
        "segments": segments,
    });
    Ok(hex::encode(Sha256::digest(body.to_string().as_bytes())))
}

pub fn config_hash(canonical_config: &serde_json::Value) -> String {
    let body = serde_json::to_string(canonical_config).unwrap_or_default();
    hex::encode(Sha256::digest(body.as_bytes()))
}
