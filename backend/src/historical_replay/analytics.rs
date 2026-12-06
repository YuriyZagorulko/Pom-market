//! Aggregate decision audit into replay summary sections.

use std::collections::BTreeMap;

use serde_json::{json, Value};

/// Incremental decision summary: feed one decision at a time so finalization never has to hold
/// every persisted decision payload in memory.
#[derive(Default)]
pub struct SummaryBuilder {
    by_action: BTreeMap<String, u64>,
    reject_reasons: BTreeMap<String, u64>,
    merge_ok: u64,
    merge_reject: u64,
    place: u64,
    hold: u64,
    cycles: u64,
}

impl SummaryBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, action: &str, payload: &Value) {
        self.cycles += 1;
        *self.by_action.entry(action.to_string()).or_insert(0) += 1;
        match action {
            "MERGE" => self.merge_ok += 1,
            "MERGE_REJECT" => self.merge_reject += 1,
            "PLACE_BID_YES" | "PLACE_BID_NO" => self.place += 1,
            "HOLD" => self.hold += 1,
            "REJECT" => {
                if let Some(reason) = payload.get("decision_reason").and_then(|v| v.as_str()) {
                    *self.reject_reasons.entry(reason.to_string()).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }

    pub fn finish(&self) -> Value {
        if self.cycles == 0 {
            return json!({ "decision_cycles": 0, "audit_version": crate::gdsm::AUDIT_VERSION });
        }
        json!({
            "decision_cycles": self.cycles,
            "by_action": self.by_action,
            "merge_success": self.merge_ok,
            "merge_rejected": self.merge_reject,
            "place_bids": self.place,
            "holds": self.hold,
            "top_reject_reasons": self.reject_reasons,
            "audit_version": crate::gdsm::AUDIT_VERSION,
        })
    }
}

pub fn summarize(rows: &[(String, String, i64, Value)]) -> Value {
    let mut builder = SummaryBuilder::new();
    for (_id, action, _ts, payload) in rows {
        builder.push(action, payload);
    }
    builder.finish()
}
