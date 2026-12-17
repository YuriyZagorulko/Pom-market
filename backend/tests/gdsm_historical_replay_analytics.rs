//! Analytics snapshot + API reconciliation on pommarket_test.

mod test_support;

use pommarket::db::{connect, migrate};
use pommarket::historical_backtest::HistoricalReport;
use pommarket::historical_replay::{build_analytics_report, summarize};
use rust_decimal::Decimal;
use serde_json::json;
use std::str::FromStr;
use test_support::assert_test_database_url;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn analytics_reconciliation_on_empty_report_shape() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let _pool = connect(&url).await.unwrap();
    let report = HistoricalReport {
        strategy_id: "gdsm".into(),
        strategy_version: "test".into(),
        execution_model: "".into(),
        fee_model: "".into(),
        slippage_model: "".into(),
        initial_capital: dec("10000"),
        final_capital: dec("10009.6"),
        net_pnl: dec("9.6"),
        roi: dec("0.00096"),
        max_drawdown: Decimal::ZERO,
        equity_curve: vec![],
        cumulative_pnl: vec![],
        drawdown_curve: vec![],
        daily_pnl: vec![],
        orders: 2,
        fills: 2,
        partial_fills: 0,
        rejected: 0,
        paired_markets: 0,
        merges: 1,
        fees: Decimal::ZERO,
        open_inventory: vec![],
        realized_pnl: dec("9.6"),
        unrealized_pnl: Decimal::ZERO,
        journal: vec![],
        order_events: vec![],
        segments: vec![],
        fingerprint: "fp".into(),
        assumptions: vec![],
        gaps: 0,
        book_freshness: Default::default(),
        initialization: Default::default(),
        stopped: false,
        next_step: 1,
        integrity_gaps_seen: 0,
        integrity_snapshots_after_gap: 0,
        integrity_notes: vec![],
    };
    let snap = build_analytics_report(&report, &json!({ "events_loaded": 3 }), &json!({}), &[]);
    assert_eq!(snap["reconciliation"]["matches"], true);
    assert_eq!(
        snap["version"],
        pommarket::historical_replay::ANALYTICS_VERSION
    );
    let rows = vec![(
        "1:1:MERGE".into(),
        "MERGE".into(),
        1_i64,
        json!({ "decision_reason": "ok", "execution": { "merge_pnl": "9.6" } }),
    )];
    let summary = summarize(&rows);
    assert_eq!(summary["merge_success"], 1);
}
