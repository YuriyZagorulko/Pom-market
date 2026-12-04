use rust_decimal::Decimal;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::engine::{run_backtest, QueueModel, RunConfig, RunInput};
use super::store::{report_json, sample_coverage, sample_events_between, strategy_from_config};
use crate::db::begin_as;

pub async fn process_backtests(pool: &PgPool) -> anyhow::Result<()> {
    let mut tx = begin_as(pool, None, "worker").await?;
    let picked: Option<(Uuid, Uuid, serde_json::Value, String)> = sqlx::query_as(
        "WITH picked AS (
            SELECT id FROM backtest_runs
            WHERE status = 'queued' OR (status = 'running' AND lease_until < now())
            ORDER BY created_at
            FOR UPDATE SKIP LOCKED
            LIMIT 1
         )
         UPDATE backtest_runs r
         SET status = 'running', lease_until = now() + interval '2 minutes',
             started_at = COALESCE(started_at, now()), progress_pct = 10
         FROM picked
         WHERE r.id = picked.id
         RETURNING r.id, r.user_id, r.config, r.status",
    )
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some((id, user_id, config, _)) = picked else {
        return Ok(());
    };
    let from_ms = config.get("from_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let to_ms = config
        .get("to_ms")
        .and_then(|v| v.as_i64())
        .unwrap_or(60_000);
    let events = sample_events_between(from_ms, to_ms);
    let coverage = sample_coverage(from_ms, to_ms);
    if coverage.confidence == "insufficient" {
        let mut fail = begin_as(pool, None, "worker").await?;
        sqlx::query(
            "UPDATE backtest_runs SET status = 'failed', error = 'insufficient historical coverage', finished_at = now(), progress_pct = 100
             WHERE id = $1 AND status <> 'cancelled'",
        )
        .bind(id)
        .execute(&mut *fail)
        .await?;
        fail.commit().await?;
        return Ok(());
    }
    let queue = match config
        .get("queue_model")
        .and_then(|v| v.as_str())
        .unwrap_or("conservative")
    {
        "optimistic" => QueueModel::Optimistic,
        "probabilistic" => QueueModel::Probabilistic,
        _ => QueueModel::Conservative,
    };
    let capital = config
        .get("initial_capital")
        .and_then(|v| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(Decimal::from(10_000));
    let input = RunInput {
        config: RunConfig {
            initial_capital: capital,
            latency_ms: config
                .get("latency_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            cancel_latency_ms: 0,
            queue_model: queue,
            allow_fak_partial: false,
            fee: None,
            merge_gas_usd: Decimal::ZERO,
            neg_risk: false,
            holdout_start_ms: config.get("holdout_start_ms").and_then(|v| v.as_i64()),
        },
        strategy: strategy_from_config(&config),
        events,
    };
    let report = run_backtest(&input);
    let mut guard = begin_as(pool, None, "worker").await?;
    let status: String = sqlx::query_scalar("SELECT status FROM backtest_runs WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *guard)
        .await?;
    if status == "cancelled" {
        guard.commit().await?;
        return Ok(());
    }
    sqlx::query("DELETE FROM backtest_fills WHERE run_id = $1")
        .bind(id)
        .execute(&mut *guard)
        .await?;
    for fill in &report.fills {
        sqlx::query(
            "INSERT INTO backtest_fills (run_id, user_id, market_id, token_id, side, price, shares, notional_usd, fee_usd, fee_status, execution, queue_model, source_trade_id, ts_ms)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
        )
        .bind(id)
        .bind(user_id)
        .bind(&fill.market)
        .bind(&fill.token)
        .bind(if fill.side_buy { "buy" } else { "sell" })
        .bind(fill.price)
        .bind(fill.shares)
        .bind(fill.notional)
        .bind(fill.fee_usd)
        .bind(&fill.fee_status)
        .bind(&fill.execution)
        .bind(&fill.queue_model)
        .bind(&fill.source_trade_id)
        .bind(fill.ts_ms)
        .execute(&mut *guard)
        .await?;
    }
    sqlx::query(
        "INSERT INTO backtest_data_manifests (run_id, user_id, provider, dataset, fingerprint, coverage)
         VALUES ($1,$2,'fixture','sample',$3,$4)",
    )
    .bind(id)
    .bind(user_id)
    .bind(&report.fingerprint)
    .bind(json!({ "confidence": report.confidence, "note": coverage.note }))
    .execute(&mut *guard)
    .await?;
    sqlx::query(
        "UPDATE backtest_runs SET status = 'completed', report = $2, progress_pct = 100, finished_at = now(), error = NULL
         WHERE id = $1 AND status <> 'cancelled'",
    )
    .bind(id)
    .bind(report_json(&report))
    .execute(&mut *guard)
    .await?;
    guard.commit().await?;
    Ok(())
}
