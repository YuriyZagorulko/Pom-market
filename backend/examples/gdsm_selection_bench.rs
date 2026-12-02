//! Read-only selection scan timing (Gamma + CLOB). Does not touch DB or universe.
//! Usage: `cargo run --example gdsm_selection_bench -- 25`

use std::env;
use std::time::Instant;

use pommarket::gdsm::{
    normalize_scan_limits, paper_10k, run_strategy_selection_scan, EngineState, SelectionContext,
};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;

#[tokio::main]
async fn main() {
    let max: usize = env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);
    let gamma = env::var("GAMMA_HOST").unwrap_or_else(|_| "https://gamma-api.polymarket.com".into());
    let data_api =
        env::var("DATA_API_HOST").unwrap_or_else(|_| "https://data-api.polymarket.com".into());
    let clob = env::var("CLOB_HOST").unwrap_or_else(|_| "https://clob.polymarket.com".into());

    let client = PublicClient::new(data_api.clone(), clob, gamma.clone());
    let ctx = SelectionContext {
        config: paper_10k(),
        engine: EngineState::new(Decimal::from(10_000)),
        universe: vec![],
    };
    let limits = normalize_scan_limits(Some(max));
    let started = Instant::now();
    let report = run_strategy_selection_scan(&gamma, &data_api, &client, &ctx, limits).await;
    let elapsed = started.elapsed();

    println!("elapsed_ms={}", elapsed.as_millis());
    println!(
        "gamma_seen={} listed={} gamma_error={:?}",
        report.gamma.seen,
        report.gamma.listed,
        report.gamma.error
    );
    println!(
        "clob requested={} ok={} misses={}",
        report.clob.requested,
        report.clob.snaps_ok,
        report.clob.misses.len()
    );
    println!(
        "stats analyzed={} excellent={} good={} moderate={} rejected={}",
        report.stats.analyzed,
        report.stats.excellent,
        report.stats.good,
        report.stats.moderate,
        report.stats.rejected
    );
    let mut no_tape = 0usize;
    let mut can_add = 0usize;
    for c in &report.candidates {
        if c.reason_codes.iter().any(|r| r == "data_tape_missing") {
            no_tape += 1;
        }
        if c.universe_add.can_add {
            can_add += 1;
        }
    }
    println!("candidates_no_tape={no_tape} universe_add_ok={can_add}");
}