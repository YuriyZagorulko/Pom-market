//! Offline measurement support for `examples/gdsm_step_bench.rs`: what the event writer
//! would persist after one step, without a database.
//!
//! It follows the writer's rules: a transaction only for a durable change
//! (`step_cache::durable_change`), and in it only the per-market rows whose content
//! changed (`state_parts::split` + `delta`), plus the core and one journal row per new fill
//! or merge. As the archive function does, completed orders, fills and merges are not part
//! of the hot rows. Byte counts are the JSON payloads written, a proxy for WAL volume (the
//! real WAL adds tuple headers, index entries and full-page images).

use std::collections::BTreeMap;

use serde_json::Value;

use super::engine::EngineState;

/// Rows the writer would store for `engine`: part key -> payload, and the core's size.
/// What the archive function keeps out of the hot rows is left out here too: completed
/// orders, fills, merges, the durable decision keys, the equity series, the residual and
/// hold-first logs, and cancel details of orders that are no longer live
/// (`store::save_locked_state`, migrations 0076 and 0080).
fn rows(engine: &EngineState) -> (BTreeMap<String, String>, usize) {
    let live: std::collections::BTreeSet<&str> = engine
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.id.as_str())
        .collect();
    let mut value = serde_json::to_value(engine).unwrap_or(Value::Null);
    if let Some(e) = value.as_object_mut() {
        if let Some(Value::Array(orders)) = e.get_mut("orders") {
            orders.retain(|o| {
                o.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| live.contains(id))
            });
        }
        for key in [
            "fills",
            "merges",
            "fill_keys",
            "merge_keys",
            "settle_keys",
            "equity",
            "residual_log",
        ] {
            e.remove(key);
        }
        if let Some(Value::Object(h)) = e.get_mut("hold_first") {
            h.remove("log");
        }
        if let Some(Value::Object(meta)) = e.get_mut("cancel_meta") {
            meta.retain(|id, _| live.contains(id.as_str()));
        }
    }
    let mut doc = serde_json::json!({ "engine": value, "universe": [] });
    let maps = super::state_parts::take_market_maps(&mut doc);
    match super::state_parts::split(doc, maps) {
        Ok(split) => {
            let core = serde_json::to_string(&split.core).map_or(0, |s| s.len());
            (split.parts, core)
        }
        Err(_) => (BTreeMap::new(), 0),
    }
}

/// Persistence of one step, as the event writer would do it.
#[derive(Clone, Debug, Default)]
pub struct StepWrite {
    /// The step opens a transaction (a trading decision or another durable change).
    pub transaction: bool,
    /// Why, as `step_cache` reports it.
    pub reason: Option<&'static str>,
}

/// Whether the step from `before` to `after` opens a transaction.
pub fn step_write(before: &EngineState, after: &EngineState) -> StepWrite {
    let reason = super::step_cache::durable_change(before, after);
    StepWrite {
        transaction: reason.is_some(),
        reason,
    }
}

/// A save of `engine` against the rows in `stored` (updated in place): bytes of the part
/// rows that changed, how many they are, and the size of the core row.
pub fn save_bytes(
    engine: &EngineState,
    stored: &mut BTreeMap<String, String>,
) -> (usize, usize, usize) {
    let (next, core) = rows(engine);
    let delta = super::state_parts::delta(stored, &next);
    let bytes: usize = delta.upserts.iter().map(|(k, v)| k.len() + v.len()).sum();
    let rewritten = delta.upserts.len();
    *stored = next;
    (bytes, rewritten, core)
}

/// Size of every market's observed row (`o:<condition id>`) of `engine`: (rows, bytes).
pub fn observed_rows(engine: &EngineState) -> (usize, usize) {
    let (parts, _) = rows(engine);
    parts
        .iter()
        .filter(|(k, _)| k.starts_with("o:"))
        .fold((0, 0), |(n, b), (_, v)| (n + 1, b + v.len()))
}
