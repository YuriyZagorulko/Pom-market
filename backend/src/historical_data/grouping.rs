//! Event-grouped catalog rows for Historical Data (gamma_event_id).

use std::collections::BTreeMap;

use serde_json::{json, Value};

pub fn group_market_items(items: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let mut buckets: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut standalone = Vec::new();
    for item in items {
        let gid = item
            .get("gamma_event_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(id) = gid {
            buckets.entry(id.to_string()).or_default().push(item);
        } else {
            standalone.push(item);
        }
    }
    let mut groups = Vec::new();
    for (gamma_event_id, markets) in buckets {
        groups.push(event_group_json(&gamma_event_id, markets));
    }
    sort_groups(&mut groups);
    sort_markets(&mut standalone);
    (groups, standalone)
}

pub fn paginate_catalog_rows(mut rows: Vec<Value>, offset: usize, limit: usize) -> Vec<Value> {
    rows.sort_by(|a, b| row_sort_key(a).cmp(&row_sort_key(b)));
    rows.into_iter().skip(offset).take(limit).collect()
}

pub fn catalog_row_count(groups: &[Value], standalone: &[Value]) -> usize {
    groups.len() + standalone.len()
}

fn event_group_json(gamma_event_id: &str, mut markets: Vec<Value>) -> Value {
    sort_markets(&mut markets);
    let title = markets
        .iter()
        .find_map(|m| m.get("gamma_event_title").and_then(|v| v.as_str()))
        .or_else(|| {
            markets
                .first()
                .and_then(|m| m.get("event_slug").and_then(|v| v.as_str()))
        })
        .unwrap_or(gamma_event_id);
    let event_slug = markets
        .first()
        .and_then(|m| m.get("event_slug").and_then(|v| v.as_str()));
    let icon_url = markets.iter().find_map(|m| {
        m.get("icon_url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    });
    let mut recording = 0i64;
    let mut subscribed = 0i64;
    let mut events = 0i64;
    let mut segments = 0i64;
    let mut gaps = 0i64;
    let mut outcomes = 0i64;
    for row in &markets {
        if row.get("record_enabled").and_then(|v| v.as_bool()) == Some(true) {
            recording += 1;
        }
        if row.get("subscription_active").and_then(|v| v.as_bool()) == Some(true) {
            subscribed += 1;
        }
        events += row.get("events").and_then(|v| v.as_i64()).unwrap_or(0);
        segments += row.get("segments").and_then(|v| v.as_i64()).unwrap_or(0);
        gaps += row.get("gaps").and_then(|v| v.as_i64()).unwrap_or(0);
        outcomes += row
            .get("outcome_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
    }
    let actively_recording = markets
        .iter()
        .filter(|row| {
            row.get("flags")
                .and_then(|f| f.get("recording_active"))
                .and_then(|v| v.as_bool())
                == Some(true)
        })
        .count() as i64;
    json!({
        "kind": "event_group",
        "gamma_event_id": gamma_event_id,
        "gamma_event_title": title,
        "event_slug": event_slug,
        "icon_url": icon_url,
        "market_count": markets.len(),
        "outcome_count": outcomes,
        "recording_markets": recording,
        "actively_recording_markets": actively_recording,
        "subscribed_markets": subscribed,
        "events": events,
        "segments": segments,
        "gaps": gaps,
        "markets": markets,
    })
}

fn row_sort_key(row: &Value) -> String {
    if row.get("kind").and_then(|v| v.as_str()) == Some("event_group") {
        return row
            .get("gamma_event_title")
            .or_else(|| row.get("event_slug"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
    }
    row.get("question")
        .or_else(|| row.get("market_slug"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase()
}

fn sort_groups(groups: &mut [Value]) {
    groups.sort_by(|a, b| {
        a.get("gamma_event_title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase()
            .cmp(
                &b.get("gamma_event_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase(),
            )
    });
}

fn sort_markets(markets: &mut [Value]) {
    markets.sort_by(|a, b| {
        a.get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase()
            .cmp(
                &b.get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase(),
            )
    });
}

pub fn group_matches_query(group: &Value, needle: &str) -> bool {
    if group
        .get("gamma_event_title")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.to_lowercase().contains(needle))
    {
        return true;
    }
    if group
        .get("gamma_event_id")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.to_lowercase().contains(needle))
    {
        return true;
    }
    group
        .get("event_slug")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.to_lowercase().contains(needle))
        || group
            .get("markets")
            .and_then(|v| v.as_array())
            .is_some_and(|rows| rows.iter().any(|row| market_matches_query(row, needle)))
}

pub fn market_matches_query(row: &Value, needle: &str) -> bool {
    row.get("condition_id")
        .and_then(|v| v.as_str())
        .is_some_and(|c| c.to_lowercase().contains(needle))
        || row
            .get("question")
            .and_then(|v| v.as_str())
            .is_some_and(|q| q.to_lowercase().contains(needle))
        || row
            .get("market_slug")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.to_lowercase().contains(needle))
        || row
            .get("event_slug")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.to_lowercase().contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_market(
        condition: &str,
        question: &str,
        gamma: Option<&str>,
        title: Option<&str>,
    ) -> Value {
        json!({
            "kind": "market",
            "condition_id": condition,
            "question": question,
            "gamma_event_id": gamma,
            "gamma_event_title": title,
            "event_slug": "ceasefire",
            "record_enabled": false,
            "subscription_active": false,
            "events": 1,
            "segments": 0,
            "gaps": 0,
            "outcome_count": 2,
            "flags": { "recording_active": false },
        })
    }

    #[test]
    fn eighteen_markets_form_one_group() {
        let items: Vec<Value> = (0..18)
            .map(|i| {
                sample_market(
                    &format!("0x{i:02}"),
                    &format!("Date {i}"),
                    Some("gamma-1"),
                    Some("Russia x Ukraine ceasefire agreement"),
                )
            })
            .collect();
        let (groups, standalone) = group_market_items(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(standalone.len(), 0);
        assert_eq!(groups[0]["market_count"], 18);
        assert_eq!(groups[0]["markets"].as_array().unwrap().len(), 18);
    }

    #[test]
    fn orphan_market_stays_standalone() {
        let items = vec![
            sample_market("0xa", "Solo", None, None),
            sample_market("0xb", "Child", Some("g1"), Some("Event")),
        ];
        let (groups, standalone) = group_market_items(items);
        assert_eq!(groups.len(), 1);
        assert_eq!(standalone.len(), 1);
    }

    #[test]
    fn no_duplicate_flat_entries_after_grouping() {
        let items: Vec<Value> = (0..3)
            .map(|i| sample_market(&format!("0x{i}"), "Q", Some("same"), Some("E")))
            .collect();
        let (groups, standalone) = group_market_items(items);
        assert!(standalone.is_empty());
        let flat: Vec<_> = groups
            .iter()
            .flat_map(|g| g["markets"].as_array().unwrap().iter().cloned())
            .collect();
        assert_eq!(flat.len(), 3);
    }
}
