//! Rebuild analytics_report from stored report + decisions (no replay).

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::historical_backtest::HistoricalReport;
use crate::historical_replay::report::{build_analytics_report, ANALYTICS_VERSION};
use crate::historical_replay::{set_analytics_report, summarize};

/// Worker/admin backfill for completed runs missing `analytics_report`.
pub async fn rebuild_analytics_for_run(pool: &PgPool, run_id: Uuid) -> Result<Value, String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let row: (Option<Value>, Option<Value>, Value) = sqlx::query_as(
        "SELECT report, audit_summary, progress FROM gdsm_replay_runs WHERE id = $1 AND status = 'completed'",
    )
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "run not found or not completed".to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let (report_json, audit_summary, progress) = row;
    let report_val = report_json.ok_or_else(|| "run has no HistoricalReport".to_string())?;
    let historical: HistoricalReport =
        serde_json::from_value(report_val).map_err(|e| format!("report decode: {e}"))?;
    let decisions = super::store::list_all_decisions_worker(pool, run_id).await?;
    let decision_rows: Vec<(String, String, i64, Value)> = decisions
        .into_iter()
        .map(|(id, action, ts, payload)| (id, action, ts, payload))
        .collect();
    let summary = audit_summary.unwrap_or_else(|| {
        summarize(
            &decision_rows
                .iter()
                .map(|(id, a, t, p)| (id.clone(), a.clone(), *t, p.clone()))
                .collect::<Vec<_>>(),
        )
    });
    let snapshot = build_analytics_report(&historical, &progress, &summary, &decision_rows);
    if snapshot.get("version").and_then(|v| v.as_str()) != Some(ANALYTICS_VERSION) {
        return Err("unexpected analytics version".into());
    }
    set_analytics_report(pool, run_id, &snapshot).await?;
    Ok(snapshot)
}

/// Read-only count for planning backfill (pommarket / pommarket_test).
pub async fn count_runs_needing_backfill(pool: &PgPool) -> Result<i64, String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_runs
         WHERE status = 'completed' AND report IS NOT NULL AND analytics_report IS NULL",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::historical_backtest::HistoricalReport;
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn rebuild_uses_report_only_shape() {
        let report = HistoricalReport {
            strategy_id: "gdsm".into(),
            strategy_version: "test".into(),
            execution_model: "".into(),
            fee_model: "".into(),
            slippage_model: "".into(),
            initial_capital: dec("10000"),
            final_capital: dec("10000"),
            net_pnl: Decimal::ZERO,
            roi: Decimal::ZERO,
            max_drawdown: Decimal::ZERO,
            equity_curve: vec![],
            cumulative_pnl: vec![],
            drawdown_curve: vec![],
            daily_pnl: vec![],
            orders: 0,
            fills: 0,
            partial_fills: 0,
            rejected: 0,
            paired_markets: 0,
            merges: 0,
            fees: Decimal::ZERO,
            open_inventory: vec![],
            realized_pnl: Decimal::ZERO,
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
            next_step: 0,
            integrity_gaps_seen: 0,
            integrity_snapshots_after_gap: 0,
            integrity_notes: vec![],
        };
        let snap = build_analytics_report(&report, &json!({}), &json!({}), &[]);
        assert_eq!(snap["version"], ANALYTICS_VERSION);
    }
}
