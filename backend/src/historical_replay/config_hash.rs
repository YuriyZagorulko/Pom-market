//! Stable config hash for replay submission idempotency (not tape segment identity).
//!
//! The fingerprint answers one question: *would two submissions replay the same
//! thing with the same capital and the same selected markets?* It deliberately
//! ignores cosmetic fields (titles, market ordering) and includes every field
//! that changes GDSM decisions or the capital ledger.

use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::str::FromStr;
use uuid::Uuid;
/// Fingerprint materially identical replay requests for the same user.
pub fn config_fingerprint(config: &Value) -> Result<String, String> {
    let canonical = canonical_config(config)?;
    let bytes = serde_json::to_vec(&canonical).map_err(|e| e.to_string())?;
    Ok(hex_digest(&bytes))
}

/// Normalized capital string so `1000`, `1000.0` and `1000.00` fingerprint alike.
fn canonical_capital(config: &Value) -> Result<String, String> {
    let raw = config
        .get("capital")
        .and_then(|v| v.as_str())
        .unwrap_or("1000");
    let parsed =
        Decimal::from_str(raw.trim()).map_err(|_| "capital must be a decimal".to_string())?;
    Ok(parsed.normalize().to_string())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn canonical_config(config: &Value) -> Result<Value, String> {
    let markets = config
        .get("markets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "markets required".to_string())?;
    if markets.is_empty() {
        return Err("select at least one market".into());
    }
    // Material per-market identity. A market without a condition id cannot be
    // fingerprinted unambiguously, so fail loudly instead of silently dropping it.
    let mut rows: Vec<(String, String, String, Option<i64>)> = Vec::with_capacity(markets.len());
    for market in markets {
        let cid = market
            .get("condition_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|cid| !cid.is_empty())
            .ok_or_else(|| "every market needs a condition_id".to_string())?;
        rows.push((
            cid.to_string(),
            market
                .get("yes_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            market
                .get("no_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            market.get("end_ts").and_then(|v| v.as_i64()),
        ));
    }
    // Order-insensitive identity; duplicate selections collapse so a double-click
    // that appends the same market twice still fingerprints like a single pick.
    rows.sort();
    rows.dedup_by(|a, b| a.0 == b.0);
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|(condition_id, yes_token, no_token, end_ts)| {
            json!({
                "condition_id": condition_id,
                "yes_token": yes_token,
                "no_token": no_token,
                "end_ts": end_ts,
            })
        })
        .collect();
    let mut sources: Vec<String> = config
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|value| value.trim().to_string()))
                .filter(|value| !value.is_empty())
                .collect()
        })
        .unwrap_or_default();
    sources.sort();
    sources.dedup();
    Ok(json!({
        "capital": canonical_capital(config)?,
        "fee_bps": config.get("fee_bps"),
        "slippage_bps": config.get("slippage_bps"),
        "latency_ms": config.get("latency_ms"),
        "sim_mode": config.get("sim_mode").and_then(|v| v.as_str()).unwrap_or("conservative"),
        "quote_mode": config.get("quote_mode").and_then(|v| v.as_str()).unwrap_or("simultaneous"),
        "gdsm_config": config.get("gdsm_config"),
        "markets": rows,
        "sources": sources,
        "from_ms": config.get("from_ms"),
        "to_ms": config.get("to_ms"),
        "playback_speed": config.get("playback_speed").and_then(|v| v.as_str()).unwrap_or("max"),
        "speed_factor": config.get("speed_factor"),
        "replay_integrity_mode": config
            .get("replay_integrity_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("gap_aware"),
        "batch_steps": config.get("batch_steps"),
    }))
}

#[derive(Clone, Debug)]
pub struct CreateRunOutcome {
    pub id: Uuid,
    pub status: String,
    pub existing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Value {
        json!({
            "capital": "1000",
            "markets": [
                {"condition_id": "b", "yes_token": "y1", "no_token": "n1", "end_ts": 1},
                {"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2},
            ],
            "from_ms": 0,
            "to_ms": 100,
        })
    }

    #[test]
    fn fingerprint_stable_for_market_order() {
        let mut reversed = base();
        reversed["markets"] = json!([
            {"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2},
            {"condition_id": "b", "yes_token": "y1", "no_token": "n1", "end_ts": 1},
        ]);
        assert_eq!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&reversed).unwrap()
        );
    }

    #[test]
    fn fingerprint_ignores_duplicate_market_selection() {
        let mut doubled = base();
        doubled["markets"] = json!([
            {"condition_id": "b", "yes_token": "y1", "no_token": "n1", "end_ts": 1},
            {"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2},
            {"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2},
        ]);
        assert_eq!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&doubled).unwrap()
        );
    }

    #[test]
    fn fingerprint_differs_on_capital() {
        let mut other = base();
        other["capital"] = json!("2000");
        assert_ne!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&other).unwrap()
        );
    }

    #[test]
    fn fingerprint_normalizes_equivalent_capital_decimals() {
        let mut other = base();
        other["capital"] = json!("1000.00");
        assert_eq!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&other).unwrap()
        );
    }

    #[test]
    fn fingerprint_differs_on_date_range() {
        let mut other = base();
        other["from_ms"] = json!(500);
        assert_ne!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&other).unwrap()
        );
        let mut wider = base();
        wider["to_ms"] = json!(900);
        assert_ne!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&wider).unwrap()
        );
    }

    #[test]
    fn fingerprint_differs_on_selected_markets() {
        let mut narrower = base();
        narrower["markets"] =
            json!([{"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2}]);
        assert_ne!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&narrower).unwrap()
        );
    }

    #[test]
    fn fingerprint_differs_on_execution_settings() {
        for (key, value) in [
            ("fee_bps", json!(35)),
            ("slippage_bps", json!(12)),
            ("latency_ms", json!(250)),
            ("sim_mode", json!("optimistic")),
            ("quote_mode", json!("hybrid")),
            ("replay_integrity_mode", json!("strict")),
            ("playback_speed", json!("realtime")),
        ] {
            let mut other = base();
            other[key] = value;
            assert_ne!(
                config_fingerprint(&base()).unwrap(),
                config_fingerprint(&other).unwrap(),
                "{key} must change the fingerprint"
            );
        }
    }

    #[test]
    fn fingerprint_ignores_market_titles() {
        let mut titled = base();
        titled["markets"] = json!([
            {"condition_id": "b", "yes_token": "y1", "no_token": "n1", "end_ts": 1, "title": "B?"},
            {"condition_id": "a", "yes_token": "y2", "no_token": "n2", "end_ts": 2, "title": "A?"},
        ]);
        assert_eq!(
            config_fingerprint(&base()).unwrap(),
            config_fingerprint(&titled).unwrap()
        );
    }

    #[test]
    fn fingerprint_rejects_missing_condition_id() {
        let mut bad = base();
        bad["markets"] = json!([{"yes_token": "y", "no_token": "n", "end_ts": 1}]);
        assert!(config_fingerprint(&bad)
            .unwrap_err()
            .contains("condition_id"));
    }

    #[test]
    fn fingerprint_rejects_empty_market_selection() {
        let mut bad = base();
        bad["markets"] = json!([]);
        assert!(config_fingerprint(&bad).is_err());
    }
}
