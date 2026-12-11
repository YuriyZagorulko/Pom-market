//! Dev-only probe: measure replay book freshness from the real capture archive.
//!
//! Streams the same merged tape the worker uses (`MergedReplayEvents`) and, for every replay
//! second, compares two freshness models per market:
//!
//! * **snapshot-only** (current replay behaviour): `book_ts` = last full `book` snapshot per
//!   token, market value = `min(yes, no)`.
//! * **book-state**: last *successfully applied* book event per token — a full snapshot or an
//!   incremental `price_change` applied on top of a valid baseline.
//!
//! Read-only: it never writes to the archive.
//!
//! ```text
//! cargo run --release --example gdsm_freshness_probe -- <dir> <from_ms> <to_ms> [stale_secs]
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::json;

use pommarket::historical_backtest::{
    load_catalog, refresh_catalog, EventFilter, MergedReplayEvents, ReplayEvent, ReplayKind,
    StreamBudget,
};
use pommarket::historical_replay::ReplayLimits;

#[derive(Default)]
struct TokenState {
    snapshot_ms: Option<i64>,
    update_ms: Option<i64>,
    valid: bool,
    books: u64,
    deltas: u64,
    trades: u64,
    gaps: u64,
    book_intervals: Vec<i64>,
    update_intervals: Vec<i64>,
}

fn pct(values: &mut [i64], p: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[((values.len() - 1) as f64 * p).round() as usize])
}

fn apply(tokens: &mut BTreeMap<String, TokenState>, event: &ReplayEvent) {
    if event.token_id.is_empty() {
        return;
    }
    let state = tokens.entry(event.token_id.clone()).or_default();
    match &event.kind {
        ReplayKind::Book { .. } => {
            state.books += 1;
            state.valid = true;
            state.snapshot_ms = Some(event.ts_ms);
            state.update_ms = Some(event.ts_ms);
            state.book_intervals.push(event.ts_ms);
            state.update_intervals.push(event.ts_ms);
        }
        ReplayKind::Level { .. } => {
            state.deltas += 1;
            if state.valid {
                state.update_ms = Some(event.ts_ms);
                state.update_intervals.push(event.ts_ms);
            }
        }
        ReplayKind::Trade { .. } => state.trades += 1,
        // A tick change is market metadata, not book freshness.
        ReplayKind::TickSize { .. } => {}
        ReplayKind::Gap { .. } => {
            state.gaps += 1;
            state.valid = false;
            state.snapshot_ms = None;
            state.update_ms = None;
        }
    }
}

fn intervals(points: &[i64]) -> Vec<i64> {
    points.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("archive dir"));
    let from_ms: i64 = args.next().expect("from_ms").parse().expect("from_ms");
    let to_ms: i64 = args.next().expect("to_ms").parse().expect("to_ms");
    let stale_secs: i64 = args
        .next()
        .map(|value| value.parse().expect("stale_secs"))
        .unwrap_or(15);

    let catalog = load_catalog(&dir);
    let catalog = if catalog.indexed && !catalog.segments.is_empty() {
        catalog
    } else {
        refresh_catalog(&dir).expect("build catalog")
    };
    let mut market_tokens: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut token_market: BTreeMap<String, String> = BTreeMap::new();
    for (condition, entry) in &catalog.markets {
        for token in entry.tokens.keys() {
            token_market.insert(token.clone(), condition.clone());
            market_tokens
                .entry(condition.clone())
                .or_default()
                .push(token.clone());
        }
    }
    for tokens in market_tokens.values_mut() {
        tokens.sort();
    }

    let filter = EventFilter {
        from_ms: Some(from_ms),
        to_ms: Some(to_ms),
        conditions: Vec::new(),
        providers: vec!["polymarket_clob".into()],
    };
    let mut merge = MergedReplayEvents::open(
        &dir,
        &filter,
        None,
        StreamBudget::from_limits(&ReplayLimits::default()),
    )
    .expect("open merged tape");

    // Group events by whole second exactly like `group_seconds` does.
    let mut batch: Vec<ReplayEvent> = Vec::new();
    let mut current_second: Option<i64> = None;
    let mut tokens: BTreeMap<String, TokenState> = BTreeMap::new();
    let mut steps = 0u64;
    let mut events_total = 0u64;
    let mut stale_snapshot = 0u64;
    let mut stale_update = 0u64;
    let mut market_steps = 0u64;
    let mut invalid_steps = 0u64;

    let mut evaluate = |tokens: &BTreeMap<String, TokenState>,
                        market_tokens: &BTreeMap<String, Vec<String>>,
                        second: i64,
                        steps: &mut u64,
                        market_steps: &mut u64,
                        invalid_steps: &mut u64,
                        stale_snapshot: &mut u64,
                        stale_update: &mut u64| {
        *steps += 1;
        for market_tokens in market_tokens.values() {
            *market_steps += 1;
            let mut all_valid = true;
            let mut worst_snapshot: Option<i64> = None;
            let mut worst_update: Option<i64> = None;
            for token in market_tokens {
                let Some(state) = tokens.get(token) else {
                    all_valid = false;
                    continue;
                };
                if !state.valid || state.snapshot_ms.is_none() {
                    all_valid = false;
                }
                worst_snapshot = match (worst_snapshot, state.snapshot_ms) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, other) => other,
                };
                worst_update = match (worst_update, state.update_ms) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, other) => other,
                };
            }
            if !all_valid {
                *invalid_steps += 1;
            }
            if worst_snapshot
                .map(|ts| second - ts.div_euclid(1000) > stale_secs)
                .unwrap_or(true)
            {
                *stale_snapshot += 1;
            }
            if worst_update
                .map(|ts| second - ts.div_euclid(1000) > stale_secs)
                .unwrap_or(true)
            {
                *stale_update += 1;
            }
        }
    };

    while let Some(next) = merge.next() {
        let event = match next {
            Ok(event) => event,
            Err(err) => panic!("tape error: {err}"),
        };
        events_total += 1;
        let second = event.ts_ms.div_euclid(1000);
        if current_second.is_some_and(|value| value != second) {
            let sec = current_second.unwrap();
            evaluate(
                &tokens,
                &market_tokens,
                sec,
                &mut steps,
                &mut market_steps,
                &mut invalid_steps,
                &mut stale_snapshot,
                &mut stale_update,
            );
            for pending in batch.drain(..) {
                apply(&mut tokens, &pending);
            }
        }
        current_second = Some(second);
        batch.push(event);
    }
    if let Some(sec) = current_second {
        evaluate(
            &tokens,
            &market_tokens,
            sec,
            &mut steps,
            &mut market_steps,
            &mut invalid_steps,
            &mut stale_snapshot,
            &mut stale_update,
        );
        for pending in batch.drain(..) {
            apply(&mut tokens, &pending);
        }
    }

    let mut book_intervals: Vec<i64> = Vec::new();
    let mut update_intervals: Vec<i64> = Vec::new();
    let mut per_token = serde_json::Map::new();
    for (token, state) in tokens.iter_mut() {
        book_intervals.extend(intervals(&state.book_intervals));
        update_intervals.extend(intervals(&state.update_intervals));
        per_token.insert(
            token.clone(),
            json!({
                "market": token_market.get(token),
                "books": state.books,
                "price_changes": state.deltas,
                "trades": state.trades,
                "gaps": state.gaps,
            }),
        );
    }

    let pct_of = |value: u64| {
        if market_steps > 0 {
            (value as f64) * 100.0 / market_steps as f64
        } else {
            0.0
        }
    };
    let out = json!({
        "window": { "from_ms": from_ms, "to_ms": to_ms },
        "stale_secs": stale_secs,
        "steps": steps,
        "events": events_total,
        "market_steps": market_steps,
        "invalid_market_steps": invalid_steps,
        "pct_invalid": pct_of(invalid_steps),
        "stale_snapshot_only": stale_snapshot,
        "pct_stale_snapshot_only": pct_of(stale_snapshot),
        "stale_book_state": stale_update,
        "pct_stale_book_state": pct_of(stale_update),
        "book_interval_p50_ms": pct(&mut book_intervals, 0.5),
        "book_interval_p95_ms": pct(&mut book_intervals, 0.95),
        "book_interval_p99_ms": pct(&mut book_intervals, 0.99),
        "book_interval_max_ms": book_intervals.last().copied(),
        "update_interval_p50_ms": pct(&mut update_intervals, 0.5),
        "update_interval_p95_ms": pct(&mut update_intervals, 0.95),
        "update_interval_p99_ms": pct(&mut update_intervals, 0.99),
        "update_interval_max_ms": update_intervals.last().copied(),
        "tokens": per_token,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
