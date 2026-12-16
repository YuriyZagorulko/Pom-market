//! Dataset fingerprint without GdsmConfig (Strategy Lab fair comparison).

use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::historical_backtest::{
    v2_dataset_id, v2_root, EventFilter, MarketSpec, STRATEGY_VERSION,
};

pub const DATASET_FINGERPRINT_VERSION: &str = "strategy-lab-dataset-2-capture-v2";

/// Hash of tape identity only (markets, window, sources, segment SHAs). Excludes GdsmConfig and capital.
pub fn dataset_fingerprint(
    markets: &[MarketSpec],
    filter: &EventFilter,
    sources: &[String],
    capture_dir: &Path,
) -> Result<String, String> {
    // Capture V2 is the only source. An explicit `V2_ONLY:/path` source wins; otherwise the
    // store under the capture directory is used. A V1 source is refused.
    crate::historical_backtest::classify(sources)?;
    let root = v2_root(sources)
        .filter(|_| {
            sources
                .iter()
                .any(|source| source.starts_with("V2_ONLY:") || source.contains("capture_v2"))
        })
        .unwrap_or_else(|| capture_v2::service::v2_dir(capture_dir));
    let segments: Vec<String> = vec![v2_dataset_id(&root, filter.from_ms, filter.to_ms)?];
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
