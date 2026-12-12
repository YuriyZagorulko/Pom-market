//! Dev-only validation harness for GDSM Historical Replay over the **real** capture archive.
//!
//! It is a harness, not a simulator: books, fills, merges, PnL and risk counters all come from
//! the production pipeline (`refresh_catalog` → `MergedReplayEvents` → `run_gdsm_streaming` →
//! `gdsm::step`), exactly the path `historical-replay-worker` uses. This file only selects a
//! bounded window, prints the resulting metrics as JSON and never places a real order.
//!
//! Usage:
//! ```text
//! cargo run --release --example gdsm_archive_validation -- \
//!   <archive_dir> <hybrid|simultaneous> <from_ms> <to_ms> <capital> [max_events] [conditions_csv]
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::json;

use pommarket::gdsm::{paper_10k, QuoteMode, SimMode};
use pommarket::historical_backtest::{
    load_catalog, refresh_catalog, run_gdsm_streaming, EventFilter, FallibleMerge, MarketSpec,
    MergedReplayEvents, ReplayIntegrityMode, RunSpec, StreamBudget,
};
use pommarket::historical_replay::{apply_replay_gdsm_defaults, ReplayLimits};

fn percentile(values: &mut [i64], pct: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let index = ((values.len() - 1) as f64 * pct).round() as usize;
    values.get(index).copied()
}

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
    let mode = args.next().expect("mode");
    let from_ms: i64 = args.next().expect("from_ms").parse().expect("from_ms");
    let to_ms: i64 = args.next().expect("to_ms").parse().expect("to_ms");
    let capital = Decimal::from_str(&args.next().expect("capital")).expect("capital");
    let max_events: Option<u64> = args.next().and_then(|value| value.parse().ok());
    let conditions: Option<Vec<String>> = args.next().map(|value| {
        value
            .split(',')
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect()
    });
    // Sensitivity knobs (identical for every configuration in a comparison set). The replay
    // tape rebuilds books from sealed segments, so `jump` can exceed the live 0.08 threshold
    // and halt the regime on nearly every step; setting these to 1 relaxes only that guard.
    let event_jump: Option<Decimal> = args.next().map(|value| Decimal::from_str(&value).unwrap());
    let trend_volatility: Option<Decimal> =
        args.next().map(|value| Decimal::from_str(&value).unwrap());
    let book_stale_secs: Option<i64> = args.next().and_then(|value| value.parse().ok());

    // The worker only *loads* the catalog; rebuilding it is a one-off setup step.
    let catalog = load_or_refresh_catalog(&dir);
    let mut config = apply_replay_gdsm_defaults(paper_10k(), false, None);
    // Dev-only scenario switches (production defaults are untouched: paper_10k() is legacy).
    if std::env::var("GDSM_FIRST_LEG_PASSIVE").as_deref() == Ok("1") {
        config.first_leg_passive_entry = true;
        if let Ok(ticks) = std::env::var("GDSM_FIRST_LEG_PASSIVE_TICKS") {
            if let Ok(value) = ticks.parse::<u32>() {
                config.first_leg_passive_ticks =
                    value.min(pommarket::gdsm::MAX_FIRST_LEG_PASSIVE_TICKS);
            }
        }
    }
    if let Some(value) = event_jump {
        config.event_jump = value;
    }
    if let Some(value) = trend_volatility {
        config.trend_volatility = value;
    }
    if let Some(value) = book_stale_secs {
        config.book_stale_secs = value;
    }

    let mut markets = Vec::new();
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
        markets.push(MarketSpec {
            condition_id: condition.clone(),
            // The archive carries token ids only (no YES/NO labels). Assignment is
            // deterministic (sorted) and identical for every configuration.
            yes_token: tokens[0].clone(),
            no_token: tokens[1].clone(),
            title: condition.clone(),
            event_group: condition.clone(),
            // Only the replay window matters here; keep a realistic remaining life.
            end_ts: to_ms / 1000 + 30 * 86_400,
            tags: vec!["geopolitics".into()],
        });
    }
    assert!(!markets.is_empty(), "no markets selected from the catalog");
    let markets_total = markets.len();

    let spec = RunSpec {
        capital,
        markets,
        quote_mode: match mode.as_str() {
            "hybrid" => QuoteMode::Hybrid,
            "asymmetric" => QuoteMode::Asymmetric,
            "sequential" => QuoteMode::Sequential,
            _ => QuoteMode::Simultaneous,
        },
        sim_mode: SimMode::Conservative,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    };
    let filter = EventFilter {
        from_ms: Some(from_ms),
        to_ms: Some(to_ms),
        conditions: spec
            .markets
            .iter()
            .map(|m| m.condition_id.clone())
            .collect(),
        providers: vec!["polymarket_clob".into()],
    };
    let limits = ReplayLimits::default();
    let mut merge = MergedReplayEvents::open(
        &dir,
        &filter,
        max_events,
        StreamBudget::from_limits(&limits),
    )
    .expect("open merged tape");
    let mut fallible = FallibleMerge::new(&mut merge);
    let mut records = None;
    let mut audits = Some(Vec::new());
    let out = run_gdsm_streaming(&mut fallible, None, &spec, None, &mut records, &mut audits)
        .expect("replay");
    if let Some(err) = fallible.take_error() {
        panic!("tape error: {err}");
    }
    let state = out.state;
    let report = out.report;
    let mut second_leg = state.stats.second_leg_secs.clone();
    let second_leg_p50 = percentile(&mut second_leg, 0.5);
    let second_leg_p95 = percentile(&mut second_leg, 0.95);
    let mut pair_complete = state.stats.pair_complete_secs.clone();
    let pair_p50 = percentile(&mut pair_complete, 0.5);
    let pair_p95 = percentile(&mut pair_complete, 0.95);

    let mut decisions: BTreeMap<String, u64> = BTreeMap::new();
    let mut alternatives: BTreeMap<String, u64> = BTreeMap::new();
    let mut samples: Vec<serde_json::Value> = Vec::new();
    for envelope in audits.unwrap_or_default() {
        for decision in envelope.decisions {
            if decision.action == "REGIME_EVENT_HALT" && samples.len() < 3 {
                samples.push(json!({
                    "ts": decision.historical_ts,
                    "condition_id": decision.condition_id,
                    "reason": decision.decision_reason,
                    "checks": decision.checks.iter().map(|check| json!({
                        "name": check.name,
                        "passed": check.passed,
                        "observed": check.observed,
                        "limit": check.limit,
                    })).collect::<Vec<_>>(),
                }));
            }
            *decisions.entry(decision.action).or_insert(0) += 1;
            for alt in decision.rejected_alternatives {
                *alternatives.entry(alt).or_insert(0) += 1;
            }
        }
    }

    let mut per_market = BTreeMap::new();
    for (condition, inv) in &state.markets {
        per_market.insert(
            condition.clone(),
            json!({
                "yes_shares": inv.yes_shares.to_string(),
                "no_shares": inv.no_shares.to_string(),
                "yes_cost": inv.yes_cost.to_string(),
                "no_cost": inv.no_cost.to_string(),
                "paired": inv.paired().to_string(),
                "unpaired_cost": inv.unpaired_cost().to_string(),
                "merged_shares": inv.merged_shares.to_string(),
                "phase": format!("{:?}", inv.phase).to_lowercase(),
            }),
        );
    }

    let payload = json!({
        "mode": mode,
        "window": { "from_ms": from_ms, "to_ms": to_ms },
        "max_events": max_events,
        "markets_in_spec": markets_total,
        "report": {
            "initial_capital": report.initial_capital.to_string(),
            "final_capital": report.final_capital.to_string(),
            "net_pnl": report.net_pnl.to_string(),
            "realized_pnl": report.realized_pnl.to_string(),
            "unrealized_pnl": report.unrealized_pnl.to_string(),
            "roi": report.roi.to_string(),
            "fees": report.fees.to_string(),
            "max_drawdown": report.max_drawdown.to_string(),
            "orders": report.orders,
            "fills": report.fills,
            "partial_fills": report.partial_fills,
            "rejected": report.rejected,
            "paired_markets": report.paired_markets,
            "merges": report.merges,
            "gaps": report.gaps,
            "steps": report.next_step,
            "stopped": report.stopped,
            "integrity_gaps_seen": report.integrity_gaps_seen,
            "integrity_snapshots_after_gap": report.integrity_snapshots_after_gap,
            "open_inventory": report.open_inventory.len(),
            "book_freshness": report.book_freshness,
        },
        "order_events": report.order_events,
        "orders": state
            .orders
            .iter()
            .map(|order| serde_json::json!({
                "order_id": order.id,
                "market": order.condition_id,
                "leg": match order.leg { pommarket::gdsm::Leg::Yes => "yes", pommarket::gdsm::Leg::No => "no" },
                "side": match order.side { pommarket::gdsm::OrderSide::Buy => "buy", pommarket::gdsm::OrderSide::Sell => "sell" },
                "limit": order.limit.to_string(),
                "original": order.original_shares.to_string(),
                "filled": order.filled_shares.to_string(),
                "remaining": order.remaining().to_string(),
                "avg_fill": order.average_fill_price().to_string(),
                "status": format!("{:?}", order.status),
                "tif": format!("{:?}", order.time_in_force),
                "expiration_at": order.expiration_at,
                "placed_ts": order.placed_ts,
                "updated_at": order.updated_at,
                "last_repriced_at": order.last_repriced_at,
                "reprice_count": order.reprice_count,
                "client_reason": order.cancellation_reason,
                "queue_ahead": order.queue_ahead.map(|v| v.to_string()),
                "leg_role": format!("{:?}", order.leg_role),
                "post_only": order.post_only,
            }))
            .collect::<Vec<_>>(),
        "engine": {
            "capital": {
                "bankroll": state.capital.bankroll.to_string(),
                "available": state.capital.available.to_string(),
                "reserved": state.capital.reserved.to_string(),
                "invested": state.capital.invested.to_string(),
                "realized": state.capital.realized.to_string(),
                "identity_ok": state.capital.identity_ok(),
            },
            "stats": {
                "first_leg_fills": state.stats.first_leg_fills,
                "second_leg_fills": state.stats.second_leg_fills,
                "markets_paired": state.stats.markets_paired,
                "markets_one_sided": state.stats.markets_one_sided,
                "merge_shares": state.stats.merge_shares.to_string(),
                "merge_pnl": state.stats.merge_pnl.to_string(),
                "max_unpaired_usd": state.stats.max_unpaired_usd.to_string(),
                "unpaired_now": state.unpaired_total().to_string(),
                "second_leg_p50_secs": second_leg_p50,
                "second_leg_p95_secs": second_leg_p95,
                "pair_complete_p50_secs": pair_p50,
                "pair_complete_p95_secs": pair_p95,
                "second_leg_samples": state.stats.second_leg_secs.len(),
            },
            "refusals": state.stats.refusals,
            "decision_actions": decisions,
            "rejected_alternatives": alternatives,
            "per_market": per_market,
            "halt_samples": samples,
        }
    });
    println!("{}", serde_json::to_string_pretty(&payload).unwrap());
}
