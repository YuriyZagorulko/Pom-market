use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

use super::engine::{RunReport, StrategySnap};
use super::provider::{coverage_for, sample_dataset};

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct RunRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub strategy_id: Uuid,
    pub status: String,
    pub dataset: String,
    pub config: Value,
    pub report: Option<Value>,
    pub error: Option<String>,
    pub progress_pct: i32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateRun {
    pub strategy_id: Uuid,
    pub dataset: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub initial_capital: Decimal,
    pub latency_ms: i64,
    pub queue_model: String,
    pub holdout_start_ms: Option<i64>,
}

pub async fn create_run(pool: &PgPool, user_id: Uuid, body: CreateRun) -> anyhow::Result<Uuid> {
    if body.dataset != "sample" {
        anyhow::bail!("dataset is not available; public sample is the only loaded set");
    }
    if body.initial_capital <= Decimal::ZERO {
        anyhow::bail!("initial capital must be positive");
    }
    let mut tx = begin_as(pool, Some(user_id), "user").await?;
    let snap: Option<(String, Option<Decimal>, Option<Decimal>, Option<Decimal>, Decimal, i32, bool, Option<Decimal>)> = sqlx::query_as(
        "SELECT sizing_mode, fixed_amount_usd, proportion, multiplier, strategy_budget_usd, max_slippage_bps, copy_small_buys_1to1, small_buy_threshold_usd
         FROM copy_strategies WHERE id = $1 AND user_id = $2",
    )
    .bind(body.strategy_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(snap) = snap else {
        anyhow::bail!("strategy not found");
    };
    let config = json!({
        "engine_version": super::ENGINE_VERSION,
        "strategy_id": body.strategy_id,
        "sizing_mode": snap.0,
        "fixed_amount_usd": snap.1,
        "proportion": snap.2,
        "multiplier": snap.3,
        "allocated_capital_usd": snap.4,
        "max_slippage_bps": snap.5,
        "copy_small_buys_1to1": snap.6,
        "small_buy_threshold_usd": snap.7,
        "from_ms": body.from_ms,
        "to_ms": body.to_ms,
        "initial_capital": body.initial_capital,
        "latency_ms": body.latency_ms,
        "queue_model": body.queue_model,
        "holdout_start_ms": body.holdout_start_ms,
        "dataset": body.dataset,
    });
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO backtest_runs (user_id, strategy_id, status, dataset, config)
         VALUES ($1,$2,'queued',$3,$4) RETURNING id",
    )
    .bind(user_id)
    .bind(body.strategy_id)
    .bind(&body.dataset)
    .bind(&config)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn list_runs(pool: &PgPool, user_id: Uuid) -> anyhow::Result<Vec<RunRow>> {
    let mut tx = begin_as(pool, Some(user_id), "user").await?;
    let rows = sqlx::query_as(
        "SELECT id, user_id, strategy_id, status, dataset, config, report, error, progress_pct
         FROM backtest_runs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows)
}

pub async fn get_run(pool: &PgPool, user_id: Uuid, id: Uuid) -> anyhow::Result<Option<RunRow>> {
    let mut tx = begin_as(pool, Some(user_id), "user").await?;
    let row = sqlx::query_as(
        "SELECT id, user_id, strategy_id, status, dataset, config, report, error, progress_pct
         FROM backtest_runs WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

pub async fn cancel_run(pool: &PgPool, user_id: Uuid, id: Uuid) -> anyhow::Result<bool> {
    let mut tx = begin_as(pool, Some(user_id), "user").await?;
    let updated = sqlx::query(
        "UPDATE backtest_runs SET status = 'cancelled', finished_at = now()
         WHERE id = $1 AND user_id = $2 AND status IN ('queued', 'running', 'loading_data')",
    )
    .bind(id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(updated.rows_affected() > 0)
}

pub fn strategy_from_config(config: &Value) -> StrategySnap {
    StrategySnap {
        strategy_id: config
            .get("strategy_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        sizing_mode: json_str(config, "sizing_mode"),
        fixed_amount_usd: json_dec(config, "fixed_amount_usd"),
        proportion: json_dec(config, "proportion"),
        multiplier: json_dec(config, "multiplier"),
        allocated_capital_usd: json_dec(config, "allocated_capital_usd").unwrap_or(Decimal::ZERO),
        max_slippage_bps: config
            .get("max_slippage_bps")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32,
        copy_small_buys_1to1: config
            .get("copy_small_buys_1to1")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        small_buy_threshold_usd: json_dec(config, "small_buy_threshold_usd"),
        source_trader_equity_usd: None,
        source_open_positions_value_usd: None,
    }
}

pub fn sample_events_between(from_ms: i64, to_ms: i64) -> Vec<super::engine::Event> {
    sample_dataset()
        .into_iter()
        .filter(|e| e.ts_ms >= from_ms && e.ts_ms <= to_ms)
        .collect()
}

pub fn sample_coverage(from_ms: i64, to_ms: i64) -> super::provider::Coverage {
    let events = sample_events_between(from_ms, to_ms);
    coverage_for("sample", &events)
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn json_dec(v: &Value, key: &str) -> Option<Decimal> {
    v.get(key).and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| x.as_f64().and_then(|n| Decimal::from_f64_retain(n)))
    })
}

pub fn report_json(report: &RunReport) -> Value {
    serde_json::to_value(report).unwrap_or(json!({}))
}
