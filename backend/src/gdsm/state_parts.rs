//! Per-market storage of the hot strategy state (migration 0081).
//!
//! The state document (`store::Persisted` as JSON) is stored as a small core in
//! `gdsm_strategies.engine_state` and one row per market in `gdsm_strategy_state_parts`.
//! A save rewrites only the rows whose content changed, so a change in one market does
//! not rewrite the other markets. `gdsm_state_doc` (SQL) is the only place that puts the
//! document back together; this module is the only place that takes it apart.
//!
//! What moves into a market's part:
//! - every entry of the engine maps listed in [`MARKET_MAPS`], [`LEG_MAPS`] and
//!   [`ORDER_MAPS`] that belongs to that market;
//! - the market's hot orders and its universe listing. The core keeps the order of both
//!   arrays (`order_ids`, `universe_ids`).
//!
//! Everything else stays in the core: capital, counters, timers that are not per market,
//! queued replacements, and any entry whose market cannot be told from its key.
//!
//! The split never drops anything it cannot place: an entry without a market stays in the
//! core, and an array whose rows have no unique id stays whole in the core.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Format marker of a split row (`engine_state.parts_version`).
pub(super) const PARTS_VERSION: u64 = 1;

/// Engine maps keyed by condition id.
const MARKET_MAPS: &[&[&str]] = &[
    &["markets"],
    &["marks"],
    &["last_yes_mid"],
    &["last_book_ts"],
    &["quote_blocks"],
    &["unpaired_report"],
    &["maker_markets"],
    &["obligation_routes"],
    &["rotation_draining"],
    &["closed_markets"],
    &["resolved_markets"],
    &["hold_first", "records"],
];

/// Engine maps keyed by `"{condition_id}:yes"` / `"{condition_id}:no"`.
const LEG_MAPS: &[&[&str]] = &[
    &["reprice_trackers"],
    &["replacement_candidates"],
    &["venue_min_order"],
];

/// Engine maps keyed by the id of a hot order; an entry follows its order's market.
const ORDER_MAPS: &[&[&str]] = &[&["cancel_meta"], &["no_target_since"]];

/// The engine map that the core of a split row does not carry at all. A binary from
/// before migration 0081 requires it, so it cannot read a split row as an empty state.
const REQUIRED_BY_OLD_BINARIES: &str = "markets";

/// Maps of [`MARKET_MAPS`] that change with nearly every book of a market: what the
/// engine observed of it. A market's entries of these maps are stored in a row of their
/// own ([`observed_key`]), a few hundred bytes, so that the book clock of a market does
/// not rewrite the market's orders, inventory and timers, which change far less often.
/// They are saved in the same transactions as everything else.
const OBSERVED_MAPS: &[&str] = &[
    "marks",
    "last_yes_mid",
    "last_book_ts",
    "quote_blocks",
    "unpaired_report",
    "maker_markets",
];

/// Key of the part that holds a market's [`OBSERVED_MAPS`] entries.
pub(super) fn observed_key(condition_id: &str) -> String {
    format!("o:{condition_id}")
}

pub(super) fn part_key(condition_id: &str) -> String {
    format!("m:{condition_id}")
}

/// Map entries taken out of the document before the archive function sees it. The
/// archive function reads and changes none of these maps.
#[derive(Default)]
pub(super) struct MarketMaps {
    /// condition id -> path (joined with '/') -> key -> value
    by_market: BTreeMap<String, BTreeMap<String, Map<String, Value>>>,
}

fn object_at<'a>(engine: &'a mut Value, path: &[&str]) -> Option<&'a mut Map<String, Value>> {
    let mut node = engine;
    for name in path {
        node = node.as_object_mut()?.get_mut(*name)?;
    }
    node.as_object_mut()
}

fn leg_market(key: &str) -> Option<&str> {
    let (market, leg) = key.rsplit_once(':')?;
    (matches!(leg, "yes" | "no") && !market.is_empty()).then_some(market)
}

fn take_entries(
    engine: &mut Value,
    path: &[&str],
    maps: &mut MarketMaps,
    market_of: impl Fn(&str) -> Option<String>,
) {
    let Some(map) = object_at(engine, path) else {
        return;
    };
    let joined = path.join("/");
    let keys: Vec<String> = map.keys().cloned().collect();
    for key in keys {
        let Some(market) = market_of(&key).filter(|market| !market.is_empty()) else {
            continue;
        };
        if let Some(value) = map.remove(&key) {
            maps.by_market
                .entry(market)
                .or_default()
                .entry(joined.clone())
                .or_default()
                .insert(key, value);
        }
    }
}

/// Stage one: take the per-market map entries out of `doc` (a serialized `Persisted`).
/// What is left is what the archive function works on.
pub(super) fn take_market_maps(doc: &mut Value) -> MarketMaps {
    let mut maps = MarketMaps::default();
    let Some(engine) = doc.get_mut("engine") else {
        return maps;
    };
    for path in MARKET_MAPS {
        take_entries(engine, path, &mut maps, |key| Some(key.to_string()));
    }
    for path in LEG_MAPS {
        take_entries(engine, path, &mut maps, |key| {
            leg_market(key).map(str::to_string)
        });
    }
    maps
}

/// The document `doc` would be with the entries of `maps` in place: the hot state as a
/// later read returns it.
pub(super) fn with_market_maps(doc: &Value, maps: &MarketMaps) -> Value {
    let mut whole = doc.clone();
    let Some(engine) = whole.get_mut("engine") else {
        return whole;
    };
    for paths in maps.by_market.values() {
        for (joined, entries) in paths {
            let path: Vec<&str> = joined.split('/').collect();
            let Some((last, parents)) = path.split_last() else {
                continue;
            };
            // Field names hold neither '/' nor '~', so they are JSON pointer tokens as is.
            let parent = if parents.is_empty() {
                Some(&mut *engine)
            } else {
                engine.pointer_mut(&format!("/{}", parents.join("/")))
            };
            if let Some(parent) = parent.and_then(Value::as_object_mut) {
                let target = parent
                    .entry(last.to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(target) = target.as_object_mut() {
                    for (key, value) in entries {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
    }
    whole
}

/// A split state: the core for `gdsm_strategies.engine_state` and the part rows.
pub(super) struct SplitState {
    pub(super) core: Value,
    /// part key -> payload as stored (compact JSON text, keys sorted).
    pub(super) parts: BTreeMap<String, String>,
}

/// Rows of `array` grouped by `market_of`, with their ids in array order. `None` when a
/// row has no id or market, or an id repeats: the array then stays whole in the core.
fn group_rows(
    array: &[Value],
    id_of: impl Fn(&Value) -> Option<&str>,
    market_of: impl Fn(&Value) -> Option<&str>,
) -> Option<(Vec<String>, Vec<(String, Value)>)> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::with_capacity(array.len());
    let mut rows = Vec::with_capacity(array.len());
    for row in array {
        let id = id_of(row).filter(|id| !id.is_empty())?;
        let market = market_of(row).filter(|market| !market.is_empty())?;
        if !seen.insert(id.to_string()) {
            return None;
        }
        ids.push(id.to_string());
        rows.push((market.to_string(), row.clone()));
    }
    Some((ids, rows))
}

/// Stage two: split the archived hot document (`archived`, without the entries of
/// `maps`) into the core and the part rows.
pub(super) fn split(mut archived: Value, mut maps: MarketMaps) -> Result<SplitState, String> {
    let text = |value: &Value| serde_json::to_string(value).map_err(|err| err.to_string());
    let mut payloads: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut order_ids = None;
    let mut universe_ids = None;
    {
        let root = archived
            .as_object_mut()
            .ok_or("gdsm state document is not an object")?;
        let engine = root
            .get_mut("engine")
            .ok_or("gdsm state document has no engine")?;

        // Hot orders, and the maps that follow an order.
        let mut order_market = BTreeMap::<String, String>::new();
        let orders = engine
            .get("orders")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some((ids, rows)) = group_rows(
            &orders,
            |row| row.get("id").and_then(Value::as_str),
            |row| row.get("condition_id").and_then(Value::as_str),
        ) {
            for (id, (market, row)) in ids.iter().zip(rows) {
                order_market.insert(id.clone(), market.clone());
                let payload = payloads.entry(market).or_default();
                match payload
                    .entry("orders")
                    .or_insert_with(|| Value::Array(Vec::new()))
                {
                    Value::Array(list) => list.push(row),
                    _ => unreachable!("orders of a part is an array"),
                }
            }
            engine["orders"] = Value::Array(Vec::new());
            order_ids = Some(ids);
        }
        for path in ORDER_MAPS {
            take_entries(engine, path, &mut maps, |key| {
                order_market.get(key).cloned()
            });
        }
        if let Some(object) = engine.as_object_mut() {
            // Entries were taken out in stage one; whatever could not be placed stays.
            if object
                .get(REQUIRED_BY_OLD_BINARIES)
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
            {
                object.remove(REQUIRED_BY_OLD_BINARIES);
            }
        }

        // Universe listings.
        let universe = root
            .get("universe")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        fn listing_id(row: &Value) -> Option<&str> {
            row.get("condition_id").and_then(Value::as_str)
        }
        if let Some((ids, rows)) = group_rows(&universe, listing_id, listing_id) {
            for (market, row) in rows {
                payloads
                    .entry(market)
                    .or_default()
                    .insert("universe".into(), row);
            }
            root.insert("universe".into(), Value::Array(Vec::new()));
            universe_ids = Some(ids);
        }
    }
    let mut observed: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (market, paths) in maps.by_market {
        let mut own: Map<String, Value> = Map::new();
        let mut seen: Map<String, Value> = Map::new();
        for (path, entries) in paths {
            if OBSERVED_MAPS.contains(&path.as_str()) {
                seen.insert(path, Value::Object(entries));
            } else {
                own.insert(path, Value::Object(entries));
            }
        }
        if !seen.is_empty() {
            observed.insert(market.clone(), seen);
        }
        if !own.is_empty() {
            payloads
                .entry(market)
                .or_default()
                .insert("e".into(), Value::Object(own));
        }
    }
    let root = archived
        .as_object_mut()
        .ok_or("gdsm state document is not an object")?;
    root.insert("parts_version".into(), PARTS_VERSION.into());
    if let Some(ids) = order_ids {
        root.insert("order_ids".into(), ids.into());
    }
    if let Some(ids) = universe_ids {
        root.insert("universe_ids".into(), ids.into());
    }
    let mut parts = BTreeMap::new();
    for (market, payload) in payloads {
        parts.insert(part_key(&market), text(&Value::Object(payload))?);
    }
    for (market, seen) in observed {
        let mut payload = Map::new();
        payload.insert("e".into(), Value::Object(seen));
        parts.insert(observed_key(&market), text(&Value::Object(payload))?);
    }
    Ok(SplitState {
        core: archived,
        parts,
    })
}

/// What a save has to write, given the part rows already stored.
pub(super) struct PartsDelta {
    /// part key -> payload, for the rows to insert or update.
    pub(super) upserts: BTreeMap<String, String>,
    pub(super) removed: Vec<String>,
    pub(super) unchanged: usize,
}

pub(super) fn delta(
    stored: &BTreeMap<String, String>,
    next: &BTreeMap<String, String>,
) -> PartsDelta {
    let mut upserts = BTreeMap::new();
    let mut unchanged = 0;
    for (key, payload) in next {
        if stored.get(key) == Some(payload) {
            unchanged += 1;
        } else {
            upserts.insert(key.clone(), payload.clone());
        }
    }
    let removed = stored
        .keys()
        .filter(|key| !next.contains_key(*key))
        .cloned()
        .collect();
    PartsDelta {
        upserts,
        removed,
        unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The inverse of `split`, as `gdsm_state_doc` does it in SQL. The database tests
    /// check the SQL function against the same documents.
    fn compose(split: &SplitState) -> Value {
        let mut doc = split.core.clone();
        let parts: Vec<Value> = split
            .parts
            .values()
            .map(|payload| serde_json::from_str(payload).unwrap())
            .collect();
        let order_ids = doc.get("order_ids").cloned();
        let universe_ids = doc.get("universe_ids").cloned();
        {
            let engine = doc.get_mut("engine").unwrap().as_object_mut().unwrap();
            engine
                .entry("markets")
                .or_insert_with(|| Value::Object(Map::new()));
        }
        for part in &parts {
            let Some(maps) = part.get("e").and_then(Value::as_object) else {
                continue;
            };
            for (joined, entries) in maps {
                let path: Vec<&str> = joined.split('/').collect();
                let (last, parents) = path.split_last().unwrap();
                let mut node = doc.get_mut("engine").unwrap();
                for name in parents {
                    node = node.get_mut(*name).unwrap();
                }
                let target = node
                    .as_object_mut()
                    .unwrap()
                    .entry(last.to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                for (key, value) in entries.as_object().unwrap() {
                    target
                        .as_object_mut()
                        .unwrap()
                        .insert(key.clone(), value.clone());
                }
            }
        }
        if let Some(ids) = order_ids {
            let orders: Vec<Value> = ids
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    parts
                        .iter()
                        .flat_map(|part| part.get("orders").and_then(Value::as_array).into_iter())
                        .flatten()
                        .find(|order| order.get("id") == Some(id))
                        .cloned()
                        .unwrap()
                })
                .collect();
            doc["engine"]["orders"] = Value::Array(orders);
        }
        if let Some(ids) = universe_ids {
            let universe: Vec<Value> = ids
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    parts
                        .iter()
                        .filter_map(|part| part.get("universe"))
                        .find(|listing| listing.get("condition_id") == Some(id))
                        .cloned()
                        .unwrap()
                })
                .collect();
            doc["universe"] = Value::Array(universe);
        }
        let root = doc.as_object_mut().unwrap();
        root.remove("parts_version");
        root.remove("order_ids");
        root.remove("universe_ids");
        doc
    }

    fn sample() -> Value {
        json!({
            "history_version": 1,
            "universe": [
                {"condition_id": "0xb", "yes_token": "b-y", "no_token": "b-n"},
                {"condition_id": "0xa", "yes_token": "a-y", "no_token": "a-n"}
            ],
            "engine": {
                "capital": {"bankroll": "100"},
                "seq": 7,
                "markets": {"0xa": {"yes_shares": "1"}, "0xb": {"yes_shares": "2"}, "0xgone": {"yes_shares": "0"}},
                "marks": {"0xa": {"ts": 1}},
                "last_yes_mid": {},
                "last_book_ts": {"0xb": 5},
                "reprice_trackers": {"0xa:yes": {"last_reprice_ts": 3}, "odd-key": {"last_reprice_ts": 4}},
                "venue_min_order": {"0xb:no": "5"},
                "hold_first": {"records": {"0xa": {"ts": 9}}, "log": [], "stats": {"holds": 2}},
                "orders": [
                    {"id": "ord-3", "condition_id": "0xb", "status": "open"},
                    {"id": "ord-1", "condition_id": "0xa", "status": "open"},
                    {"id": "ord-2", "condition_id": "0xb", "status": "cancel_pending"}
                ],
                "cancel_meta": {"ord-2": {"reason": "x"}, "ord-archived": {"reason": "y"}},
                "no_target_since": {"ord-1": 11},
                "pending_replaces": [{"condition_id": "0xa", "leg": "yes"}]
            }
        })
    }

    fn split_whole(doc: &Value) -> SplitState {
        let mut doc = doc.clone();
        let maps = take_market_maps(&mut doc);
        split(doc, maps).unwrap()
    }

    #[test]
    fn split_and_compose_return_the_same_document() {
        let doc = sample();
        let state = split_whole(&doc);
        assert_eq!(compose(&state), doc);
        assert_eq!(
            state.parts.keys().cloned().collect::<Vec<_>>(),
            vec!["m:0xa", "m:0xb", "m:0xgone", "o:0xa", "o:0xb"]
        );
        // The core holds no market map entry, no order and no listing.
        let core = &state.core;
        assert_eq!(core["parts_version"], json!(1));
        assert!(core["engine"].get("markets").is_none());
        assert_eq!(core["engine"]["orders"], json!([]));
        assert_eq!(core["universe"], json!([]));
        assert_eq!(core["order_ids"], json!(["ord-3", "ord-1", "ord-2"]));
        assert_eq!(core["universe_ids"], json!(["0xb", "0xa"]));
        // What has no market stays in the core.
        assert_eq!(
            core["engine"]["reprice_trackers"],
            json!({"odd-key": {"last_reprice_ts": 4}})
        );
        assert_eq!(
            core["engine"]["cancel_meta"],
            json!({"ord-archived": {"reason": "y"}})
        );
        assert_eq!(
            core["engine"]["pending_replaces"],
            doc["engine"]["pending_replaces"]
        );
        assert_eq!(
            core["engine"]["hold_first"],
            json!({"records": {}, "log": [], "stats": {"holds": 2}})
        );
    }

    #[test]
    fn a_change_in_one_market_changes_one_part() {
        let before = split_whole(&sample());
        let mut doc = sample();
        doc["engine"]["orders"][1]["status"] = json!("partial");
        let after = split_whole(&doc);
        let change = delta(&before.parts, &after.parts);
        assert_eq!(change.upserts.keys().collect::<Vec<_>>(), vec!["m:0xa"]);
        assert!(change.removed.is_empty());
        assert_eq!(change.unchanged, 4);
        assert_eq!(before.core, after.core);
    }

    #[test]
    fn maker_observations_live_in_the_small_observed_row_of_their_market() {
        let mut doc = sample();
        doc["engine"]["maker_stats"] = json!({"buy_standard": 3});
        let before = split_whole(&doc);
        assert_eq!(compose(&before), doc);
        // The strategy counters stay in the core.
        assert_eq!(
            before.core["engine"]["maker_stats"]["buy_standard"],
            json!(3)
        );
        // The flow and the last decision of one market change only its observed row.
        doc["engine"]["maker_markets"] = json!({
            "0xb": {"yes": {"sell_n": 4.0, "ts": 100}, "mid_yes": 0.41, "mid_ts": 100}
        });
        let after = split_whole(&doc);
        assert_eq!(compose(&after), doc);
        let change = delta(&before.parts, &after.parts);
        assert_eq!(change.upserts.keys().collect::<Vec<_>>(), vec!["o:0xb"]);
        // The plan of the first purchase and the waiting flag are inventory: the market row.
        let mut held = doc.clone();
        held["engine"]["markets"]["0xb"]["entry"] =
            json!({"leg": "yes", "shares": "100", "limit": "0.40", "ts": 5});
        held["engine"]["markets"]["0xb"]["waiting"] = json!({"hold_since": 5, "since": 9});
        let change = delta(&after.parts, &split_whole(&held).parts);
        assert_eq!(change.upserts.keys().collect::<Vec<_>>(), vec!["m:0xb"]);
        assert_eq!(compose(&split_whole(&held)), held);
    }

    #[test]
    fn a_hybrid_exit_decision_is_stored_with_its_market_and_the_budget_in_the_core() {
        let mut doc = sample();
        doc["engine"]["hybrid"] = json!({"loss_spent_usd": "4", "stats": {"asks_placed": 1}});
        let before = split_whole(&doc);
        assert_eq!(compose(&before), doc);
        assert_eq!(
            before.core["engine"]["hybrid"]["loss_spent_usd"],
            json!("4")
        );
        // The decision, the last exit and a loss grant live on the market's inventory.
        doc["engine"]["markets"]["0xb"]["hybrid"] = json!({
            "decision": {"action": "sell", "mode": "profit"},
            "last_exit": {"ts": 5, "leg": "yes", "price": "0.46"}
        });
        let after = split_whole(&doc);
        assert_eq!(compose(&after), doc);
        let change = delta(&before.parts, &after.parts);
        assert_eq!(change.upserts.keys().collect::<Vec<_>>(), vec!["m:0xb"]);
        assert_eq!(before.core, after.core);
    }

    #[test]
    fn a_book_clock_rewrites_only_the_small_observed_row_of_its_market() {
        let before = split_whole(&sample());
        assert_eq!(
            serde_json::from_str::<Value>(&before.parts["o:0xa"]).unwrap(),
            json!({"e": {"marks": {"0xa": {"ts": 1}}}})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&before.parts["o:0xb"]).unwrap(),
            json!({"e": {"last_book_ts": {"0xb": 5}}})
        );
        // No market part carries an observation.
        for (key, payload) in &before.parts {
            if key.starts_with("m:") {
                assert!(!payload.contains("marks") && !payload.contains("last_book_ts"));
            }
        }
        let mut doc = sample();
        doc["engine"]["marks"]["0xa"]["ts"] = json!(2);
        doc["engine"]["last_book_ts"]["0xb"] = json!(6);
        let after = split_whole(&doc);
        assert_eq!(compose(&after), doc);
        let change = delta(&before.parts, &after.parts);
        assert_eq!(
            change.upserts.keys().collect::<Vec<_>>(),
            vec!["o:0xa", "o:0xb"]
        );
        assert!(change.removed.is_empty());
    }

    #[test]
    fn a_removed_market_removes_its_part() {
        let before = split_whole(&sample());
        let mut doc = sample();
        doc["engine"]["markets"]
            .as_object_mut()
            .unwrap()
            .remove("0xgone");
        let after = split_whole(&doc);
        let change = delta(&before.parts, &after.parts);
        assert!(change.upserts.is_empty());
        assert_eq!(change.removed, vec!["m:0xgone".to_string()]);
        assert_eq!(compose(&after), doc);
    }

    #[test]
    fn rows_without_a_unique_id_stay_in_the_core() {
        let mut doc = sample();
        doc["engine"]["orders"][2]["id"] = json!("ord-3");
        doc["universe"][1]
            .as_object_mut()
            .unwrap()
            .remove("condition_id");
        let state = split_whole(&doc);
        assert!(state.core.get("order_ids").is_none());
        assert!(state.core.get("universe_ids").is_none());
        assert_eq!(state.core["engine"]["orders"], doc["engine"]["orders"]);
        assert_eq!(state.core["universe"], doc["universe"]);
        // An order map entry cannot follow an order that stayed in the core.
        assert_eq!(
            state.core["engine"]["cancel_meta"],
            doc["engine"]["cancel_meta"]
        );
        assert_eq!(compose(&state), doc);
    }

    #[test]
    fn an_empty_state_keeps_a_readable_document() {
        let doc = json!({"universe": [], "engine": {"markets": {}, "orders": [], "hold_first": {"records": {}}}});
        let state = split_whole(&doc);
        assert!(state.parts.is_empty());
        assert_eq!(compose(&state), doc);
    }

    #[test]
    fn maps_put_back_give_the_hot_document() {
        let doc = sample();
        let mut rest = doc.clone();
        let maps = take_market_maps(&mut rest);
        assert_eq!(rest["engine"]["markets"], json!({}));
        assert_eq!(with_market_maps(&rest, &maps), doc);
    }
}
