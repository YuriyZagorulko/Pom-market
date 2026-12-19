//! Candidate-only probe: which archive markets would the **selection** stage admit
//! (`execution_qualified`) just before a replay window opens?
//!
//! It runs the real `gdsm::evaluate_candidate` on the visible book one hour before `from_ms`
//! (the closest the archive offers to the live snapshot a scan would see) and prints the
//! admission decision that `auto_add_eligible` consumes. Used only to define configuration C.
//!
//! ```text
//! cargo run --release --example gdsm_execution_probe -- <archive_dir> <from_ms> [conditions_csv]
//! ```

use std::path::PathBuf;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::json;

use pommarket::gdsm::{
    evaluate_candidate, paper_10k, Book, EngineState, EvaluateInput, Level, ListedMarket,
    MarketSnap,
};
use pommarket::historical_backtest::{
    list_sorted_parquet_paths_for_filter, load_catalog, load_segment_events, refresh_catalog,
    visible_book, EventFilter,
};
use pommarket::historical_replay::apply_replay_gdsm_defaults;

/// Worker parity: load the existing catalog index; only build it when absent.
fn load_or_refresh_catalog(dir: &std::path::Path) -> pommarket::historical_backtest::Catalog {
    let catalog = load_catalog(dir);
    if catalog.indexed && !catalog.segments.is_empty() {
        return catalog;
    }
    refresh_catalog(dir).expect("build capture catalog index")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("archive dir"));
    let from_ms: i64 = args.next().expect("from_ms").parse().expect("from_ms");
    let conditions: Option<Vec<String>> = args.next().map(|value| {
        value
            .split(',')
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect()
    });

    let catalog = load_or_refresh_catalog(&dir);
    let cfg = apply_replay_gdsm_defaults(paper_10k(), false, None);
    let state = EngineState::new(Decimal::from(10_000));
    let tick = Decimal::from_str("0.01").unwrap();

    let mut out = Vec::new();
    // One index-driven pass for the whole pre-window hour (the worker never walks the tree
    // once per market); `visible_book` then reads each market's tokens out of that slice.
    let window = EventFilter {
        from_ms: Some(from_ms - 3_600_000),
        to_ms: Some(from_ms),
        conditions: Vec::new(),
        providers: vec!["polymarket_clob".into()],
    };
    let paths = match list_sorted_parquet_paths_for_filter(&dir, &window) {
        Ok(paths) => paths,
        Err(err) => panic!("tape index: {err}"),
    };
    let mut events = Vec::new();
    for path in &paths {
        if let Ok(mut rows) = load_segment_events(path, &window) {
            events.append(&mut rows);
        }
    }
    eprintln!(
        "probe: {} segments selected, {} events in the hour before {}",
        paths.len(),
        events.len(),
        from_ms
    );
    for (condition, entry) in &catalog.markets {
        if let Some(list) = &conditions {
            if !list.iter().any(|item| item == condition) {
                continue;
            }
        }
        let mut tokens: Vec<&String> = entry.tokens.keys().collect();
        tokens.sort();
        if tokens.len() != 2 {
            continue;
        }
        let mut books = Vec::new();
        for token in &tokens {
            let (bids, asks) = visible_book(&events, token, from_ms);
            books.push(Book {
                bids: bids
                    .into_iter()
                    .map(|(price, size)| Level { price, size })
                    .collect(),
                asks: asks
                    .into_iter()
                    .map(|(price, size)| Level { price, size })
                    .collect(),
                tick_size: tick,
            });
        }
        let snap = MarketSnap {
            condition_id: condition.clone(),
            event_group: condition.clone(),
            title: condition.clone(),
            yes_token: tokens[0].clone(),
            no_token: tokens[1].clone(),
            liquidity_usd: books[0].bid_depth_usd() + books[1].bid_depth_usd(),
            yes: books[0].clone(),
            no: books[1].clone(),
            trades: vec![],
            data_ok: true,
            book_ts: from_ms / 1000,
            venue_confirmed_ts: 0,
            jump: Decimal::ZERO,
            volatility: tick,
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: from_ms / 1000 + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: Decimal::ZERO,
            tape_since: 0,
        };
        let listed = ListedMarket {
            condition_id: condition.clone(),
            event_group: condition.clone(),
            title: condition.clone(),
            yes_token: tokens[0].clone(),
            no_token: tokens[1].clone(),
            end_ts: snap.end_ts,
            tags: snap.tags.clone(),
            neg_risk: false,
            closed: false,
        };
        let ev = evaluate_candidate(EvaluateInput {
            market: &listed,
            snap: Some(&snap),
            snap_miss: None,
            cfg: &cfg,
            state: &state,
            universe: &[],
            now: from_ms / 1000,
        });
        out.push(json!({
            "condition_id": condition,
            "yes_bid": books[0].best_bid().map(|l| l.price.to_string()),
            "yes_ask": books[0].best_ask().map(|l| l.price.to_string()),
            "no_bid": books[1].best_bid().map(|l| l.price.to_string()),
            "no_ask": books[1].best_ask().map(|l| l.price.to_string()),
            "tier": format!("{:?}", ev.tier).to_lowercase(),
            "tape_quality": ev.tape_quality,
            "pair_ok_at_resting_bids": ev.pair_ok,
            "execution_qualified": ev.execution_qualified,
            "dual_sided": ev.dual_sided_executable,
            "first_leg_only": ev.first_leg_only_executable,
            "codes": ev.execution_codes,
            "detail": ev.execution_detail,
            "summary": ev.summary,
        }));
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "probe_from_ms": from_ms, "markets": out })).unwrap()
    );
}
