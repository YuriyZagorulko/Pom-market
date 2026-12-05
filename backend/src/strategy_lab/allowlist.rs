//! Strategy Lab GdsmConfig allowlist (see docs/strategy-lab/GDSM_CONFIG_ALLOWLIST.md).

use serde_json::{Map, Value};

use crate::gdsm::GdsmConfig;

const VARIANT_KEYS: &[&str] = &[
    "reserve_ratio",
    "max_deployed_usd",
    "min_clip_usd",
    "max_clip_usd",
    "max_pair_cost",
    "min_net_edge",
    "fee_bps",
    "capital_cost_bps",
    "merge_fee_per_share",
    "max_unpaired_per_market_usd",
    "max_unpaired_total_usd",
    "max_event_group_unpaired_usd",
    "horizon_min_days",
    "horizon_max_days",
    "min_liquidity_usd",
    "min_depth_usd",
    "max_spread",
    "max_volatility",
    "second_leg_timeout_secs",
    "book_stale_secs",
    "cancel_delay_secs",
    "event_jump",
    "trend_volatility",
    "max_open_orders",
    "max_concurrent_markets",
    "max_daily_loss_usd",
    "residual_policy",
    "min_meaningful_improve_ticks",
    "reprice_hysteresis_ticks",
    "unwind_max_fraction",
    "unwind_enabled",
    "unwind_max_loss_usd",
];

const UNSUPPORTED_KEYS: &[&str] = &[
    "include_elections",
    "allowlist",
    "blocklist",
    "categories",
    "all_binary",
];

/// Keys users may pass in `gdsm_diff` / variant overrides.
pub fn variant_allowlist() -> &'static [&'static str] {
    VARIANT_KEYS
}

pub fn validate_variant_overrides(overrides: &Value) -> Result<GdsmConfig, String> {
    let map = overrides
        .as_object()
        .ok_or_else(|| "gdsm_overrides must be a JSON object".to_string())?;
    for key in map.keys() {
        if UNSUPPORTED_KEYS.contains(&key.as_str()) {
            return Err(format!("unsupported gdsm key for Strategy Lab: {key}"));
        }
        if !VARIANT_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown or experiment-level gdsm key: {key}"));
        }
    }
    let mut base = crate::gdsm::paper_10k();
    let merged = merge_gdsm_json(&base, map)?;
    base = serde_json::from_value(merged).map_err(|e| format!("invalid gdsm override: {e}"))?;
    Ok(base)
}

pub fn merge_baseline_with_overrides(
    baseline: &GdsmConfig,
    overrides: &Value,
) -> Result<GdsmConfig, String> {
    let map = overrides
        .as_object()
        .ok_or_else(|| "gdsm_overrides must be a JSON object".to_string())?;
    for key in map.keys() {
        if UNSUPPORTED_KEYS.contains(&key.as_str()) {
            return Err(format!("unsupported gdsm key for Strategy Lab: {key}"));
        }
        if !VARIANT_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown or experiment-level gdsm key: {key}"));
        }
    }
    let merged = merge_gdsm_json(baseline, map)?;
    serde_json::from_value(merged).map_err(|e| format!("invalid gdsm override: {e}"))
}

fn merge_gdsm_json(baseline: &GdsmConfig, overrides: &Map<String, Value>) -> Result<Value, String> {
    let mut base: Value = serde_json::to_value(baseline).map_err(|e| e.to_string())?;
    let obj = base
        .as_object_mut()
        .ok_or_else(|| "baseline not object".to_string())?;
    for (key, value) in overrides {
        obj.insert(key.clone(), value.clone());
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::str::FromStr;

    #[test]
    fn rejects_unsupported_key() {
        let err = validate_variant_overrides(&json!({ "allowlist": ["x"] })).unwrap_err();
        assert!(err.contains("unsupported"));
    }

    #[test]
    fn merges_max_pair_cost() {
        let cfg = merge_baseline_with_overrides(
            &crate::gdsm::paper_10k(),
            &json!({ "max_pair_cost": "0.97" }),
        )
        .unwrap();
        assert_eq!(cfg.max_pair_cost, Decimal::from_str("0.97").unwrap());
    }
}
