//! Separate ledger for historical archive runs. Paper and live tables are not used.

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct HistoricalRunRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub strategy_key: String,
    pub strategy_version: String,
    pub status: String,
    pub fingerprint: String,
    pub config: Value,
    pub segments: Value,
    pub report: Option<Value>,
    pub error: Option<String>,
}

pub async fn find_by_fingerprint(
    pool: &PgPool,
    user_id: Uuid,
    fingerprint: &str,
) -> Result<Option<HistoricalRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let row = sqlx::query_as::<_, HistoricalRunRow>(
        "SELECT id, user_id, strategy_key, strategy_version, status, fingerprint, config, segments, report, error
         FROM historical_backtest_runs WHERE user_id = $1 AND fingerprint = $2",
    )
    .bind(user_id)
    .bind(fingerprint)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(row)
}

pub async fn start_run(
    pool: &PgPool,
    user_id: Uuid,
    fingerprint: &str,
    config: &Value,
    segments: &Value,
) -> Result<Uuid, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO historical_backtest_runs (user_id, strategy_key, strategy_version, status, fingerprint, config, segments)
         VALUES ($1, 'gdsm', 'gdsm-step-1', 'running', $2, $3, $4)
         ON CONFLICT (user_id, fingerprint) DO UPDATE SET status = 'running', error = NULL
         RETURNING id",
    )
    .bind(user_id)
    .bind(fingerprint)
    .bind(config)
    .bind(segments)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(id)
}

pub async fn finish_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    status: &str,
    report: Option<&Value>,
    error: Option<&str>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "UPDATE historical_backtest_runs SET status = $3, report = $4, error = $5, finished_at = now()
         WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .bind(status)
    .bind(report)
    .bind(error)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn get_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Option<HistoricalRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let row = sqlx::query_as::<_, HistoricalRunRow>(
        "SELECT id, user_id, strategy_key, strategy_version, status, fingerprint, config, segments, report, error
         FROM historical_backtest_runs WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(row)
}

pub async fn list_runs(pool: &PgPool, user_id: Uuid) -> Result<Vec<HistoricalRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query_as::<_, HistoricalRunRow>(
        "SELECT id, user_id, strategy_key, strategy_version, status, fingerprint, config, segments, report, error
         FROM historical_backtest_runs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}
