//! Strategy Lab P1 — allowlist and fingerprints. DB tests added in P2.

mod test_support;

use pommarket::strategy_lab::{config_hash, validate_variant_overrides, variant_allowlist};
use serde_json::json;

#[test]
fn allowlist_includes_max_pair_cost() {
    assert!(variant_allowlist().contains(&"max_pair_cost"));
}

#[test]
fn validate_accepts_pair_cost_override() {
    let cfg = validate_variant_overrides(&json!({ "max_pair_cost": "0.97" })).unwrap();
    assert_eq!(cfg.max_pair_cost.to_string(), "0.97");
}

#[test]
fn config_hash_stable() {
    let a = config_hash(&json!({ "capital": "10000", "gdsm_config": { "max_pair_cost": "0.98" } }));
    let b = config_hash(&json!({ "capital": "10000", "gdsm_config": { "max_pair_cost": "0.98" } }));
    assert_eq!(a, b);
}
