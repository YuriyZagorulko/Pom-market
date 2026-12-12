//! Archive scanner: where do **cheap dual-sided pairs** actually exist?
//!
//! GDSM can only quote a first leg when the opposite leg is later acquirable inside
//! `max_pair_cost - min_net_edge`. This streams the merged tape once and reports, per market, the
//! best-ask pair sum (`ask_yes + ask_no`) over time so market selection uses recorded books.
//!
//! ```text
//! cargo run --release --example gdsm_pair_scan -- <archive_dir> <from_ms> <to_ms> [conditions_csv]
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use rust_decimal::Decimal;

use pommarket::historical_backtest::{
    load_catalog, refresh_catalog, EventFilter, MergedReplayEvents, ReplayKind, StreamBudget,
};
use pommarket::historical_replay::ReplayLimits;

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap_or(Decimal::ZERO)
}

#[derive(Default)]
struct Stats {
    samples: u64,
    samples_le_cap: u64,
    samples_le_cap_edge: u64,
    min_sum: Option<Decimal>,
    first_cheap_ts: Option<i64>,
    last_cheap_ts: Option<i64>,
    best_depth_usd: Option<Decimal>,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("archive dir"));
    let from_ms: i64 = args.next().expect("from_ms").parse().expect("from_ms");
    let to_ms: i64 = args.next().expect("to_ms").parse().expect("to_ms");
    let conditions: Vec<String> = args
        .next()
        .map(|value| value.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();

    let catalog = if load_catalog(&dir).indexed {
        load_catalog(&dir)
    } else {
        refresh_catalog(&dir).expect("catalog")
    };
    let mut tokens: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (condition, entry) in &catalog.markets {
        let mut list: Vec<String> = entry.tokens.keys().cloned().collect();
        list.sort();
        tokens.insert(condition.clone(), list);
    }
    let selected: Vec<String> = if conditions.is_empty() {
        tokens.keys().cloned().collect()
    } else {
        conditions.clone()
    };

    let filter = EventFilter {
        from_ms: Some(from_ms),
        to_ms: Some(to_ms),
        conditions: selected.clone(),
        providers: vec!["polymarket_clob".into()],
    };
    let limits = ReplayLimits::default();
    let mut merge = MergedReplayEvents::open(
        &dir,
        &filter,
        Some(5_000_000),
        StreamBudget::from_limits(&limits),
    )
    .expect("open merged tape");

    let mut books: BTreeMap<String, (BTreeMap<Decimal, Decimal>, BTreeMap<Decimal, Decimal>)> =
        BTreeMap::new();
    let mut stats: BTreeMap<String, Stats> = BTreeMap::new();
    let mut last_bucket: BTreeMap<String, i64> = BTreeMap::new();
    let cap = dec("0.98");
    let cap_edge = dec("0.97");

    for item in merge.by_ref() {
        let event = match item {
            Ok(event) => event,
            Err(err) => {
                eprintln!("tape error: {err}");
                break;
            }
        };
        let entry = books
            .entry(event.token_id.clone())
            .or_insert_with(|| (BTreeMap::new(), BTreeMap::new()));
        match &event.kind {
            ReplayKind::Book { bids, asks, .. } => {
                entry.0 = bids.iter().copied().collect();
                entry.1 = asks.iter().copied().collect();
            }
            ReplayKind::Level { bid, price, size } => {
                let levels = if *bid { &mut entry.0 } else { &mut entry.1 };
                if size.is_zero() {
                    levels.remove(price);
                } else {
                    levels.insert(*price, *size);
                }
            }
            _ => continue,
        }
        let bucket = event.ts_ms / 60_000;
        if last_bucket.get(&event.condition_id) == Some(&bucket) {
            continue;
        }
        last_bucket.insert(event.condition_id.clone(), bucket);
        let Some(market_tokens) = tokens.get(&event.condition_id) else {
            continue;
        };
        if market_tokens.len() < 2 {
            continue;
        }
        let ask = |token: &String| {
            books
                .get(token)
                .and_then(|(_, asks)| asks.iter().next().map(|(price, size)| (*price, *size)))
        };
        let (Some((yes_ask, yes_sz)), Some((no_ask, no_sz))) =
            (ask(&market_tokens[0]), ask(&market_tokens[1]))
        else {
            continue;
        };
        if yes_ask <= Decimal::ZERO || no_ask <= Decimal::ZERO {
            continue;
        }
        let sum = yes_ask + no_ask;
        let depth = yes_ask * yes_sz + no_ask * no_sz;
        let row = stats.entry(event.condition_id.clone()).or_default();
        row.samples += 1;
        row.min_sum = Some(row.min_sum.map_or(sum, |m| m.min(sum)));
        if sum <= cap {
            row.samples_le_cap += 1;
            row.first_cheap_ts.get_or_insert(event.ts_ms);
            row.last_cheap_ts = Some(event.ts_ms);
        }
        if sum <= cap_edge {
            row.samples_le_cap_edge += 1;
        }
        row.best_depth_usd = Some(row.best_depth_usd.map_or(depth, |m| m.max(depth)));
    }

    let mut out: Vec<serde_json::Value> = Vec::new();
    for (condition, row) in &stats {
        out.push(serde_json::json!({
            "market": condition,
            "samples": row.samples,
            "samples_pair_le_0_98": row.samples_le_cap,
            "samples_pair_le_0_97": row.samples_le_cap_edge,
            "min_pair_sum": row.min_sum.map(|v| v.to_string()),
            "first_cheap_ts": row.first_cheap_ts,
            "last_cheap_ts": row.last_cheap_ts,
            "best_depth_usd": row.best_depth_usd.map(|v| v.to_string()),
        }));
    }
    out.sort_by(|a, b| {
        let left = a["samples_pair_le_0_98"].as_u64().unwrap_or(0);
        let right = b["samples_pair_le_0_98"].as_u64().unwrap_or(0);
        right.cmp(&left)
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "window": { "from_ms": from_ms, "to_ms": to_ms },
            "markets": out,
        }))
        .unwrap()
    );
}
