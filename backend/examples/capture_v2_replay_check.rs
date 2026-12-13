//! Replay a recorded Capture V2 store through the worker's replay path (`run_gdsm_v2` →
//! `run_gdsm_with_records` → `gdsm::step`) and print what it read. Read-only: it opens no
//! socket, writes nothing and needs no database. For checking a store recorded locally.
//!
//!   cargo run --example capture_v2_replay_check -- <v2 store dir> <condition> <yes token> <no token>

use std::path::PathBuf;
use std::str::FromStr;

use pommarket::gdsm::{paper_10k, QuoteMode, SimMode};
use pommarket::historical_backtest::{run_gdsm_v2, MarketSpec, ReplayIntegrityMode, RunSpec};
use rust_decimal::Decimal;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [root, condition, yes, no] = args.as_slice() else {
        return Err("usage: capture_v2_replay_check <v2 store dir> <condition> <yes token> <no token>".into());
    };
    let spec = RunSpec {
        capital: Decimal::from_str("10000").map_err(|e| e.to_string())?,
        markets: vec![MarketSpec {
            condition_id: condition.clone(),
            yes_token: yes.clone(),
            no_token: no.clone(),
            title: condition.clone(),
            event_group: condition.clone(),
            end_ts: 4_000_000_000,
            tags: vec![],
        }],
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: SimMode::Conservative,
        config: paper_10k(),
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    };
    let root = PathBuf::from(root);
    let first = run_gdsm_v2(&root, &spec, None, None)?;
    let second = run_gdsm_v2(&root, &spec, None, None)?;
    let loaded = capture_v2::catalog::read_range(
        &root,
        &capture_v2::catalog::Query {
            from_us: None,
            to_us: None,
            condition_id: None,
            token_id: None,
            contiguous: true,
        },
    )?;
    let unique: std::collections::BTreeSet<&str> =
        loaded.events.iter().map(|event| event.event_id.as_str()).collect();
    let mut by_type = std::collections::BTreeMap::<&str, usize>::new();
    for event in &loaded.events {
        *by_type.entry(event.event_type.as_str()).or_default() += 1;
    }
    println!(
        "{}",
        serde_json::json!({
            "source": first.source,
            "events_loaded": first.events_loaded,
            "seals_read": first.seals_read,
            "steps": first.records.len(),
            "skipped_events": first.skipped_events,
            "event_types": by_type,
            "duplicate_event_ids": loaded.events.len() - unique.len(),
            "orders": first.output.state.orders.len(),
            "fills": first.output.state.fills.len(),
            "dataset_id": first.dataset_id,
            "fingerprint": first.output.report.fingerprint,
            "deterministic": first.output.report.fingerprint == second.output.report.fingerprint
                && first.dataset_id == second.dataset_id,
        })
    );
    Ok(())
}
