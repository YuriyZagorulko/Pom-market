//! Aggregate decision audit into replay summary sections.

use std::collections::BTreeMap;

use serde_json::{json, Value};

pub fn summarize(rows: &[(String, String, i64, Value)]) -> Value {
    if rows.is_empty() {
        return json!({ "decision_cycles": 0, "audit_version": crate::gdsm::AUDIT_VERSION });
    }
    let mut by_action: BTreeMap<String, u64> = BTreeMap::new();
    let mut reject_reasons: BTreeMap<String, u64> = BTreeMap::new();
    let mut merge_ok = 0u64;
    let mut merge_reject = 0u64;
    let mut place = 0u64;
    let mut hold = 0u64;
    for (_id, action, _ts, payload) in rows {
        *by_action.entry(action.clone()).or_insert(0) += 1;
        match action.as_str() {
            "MERGE" => merge_ok += 1,
            "MERGE_REJECT" => merge_reject += 1,
            "PLACE_BID_YES" | "PLACE_BID_NO" => place += 1,
            "HOLD" => hold += 1,
            "REJECT" => {
                if let Some(reason) = payload.get("decision_reason").and_then(|v| v.as_str()) {
                    *reject_reasons.entry(reason.to_string()).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }
    json!({
        "decision_cycles": rows.len(),
        "by_action": by_action,
        "merge_success": merge_ok,
        "merge_rejected": merge_reject,
        "place_bids": place,
        "holds": hold,
        "top_reject_reasons": reject_reasons,
        "audit_version": crate::gdsm::AUDIT_VERSION,
    })
}
