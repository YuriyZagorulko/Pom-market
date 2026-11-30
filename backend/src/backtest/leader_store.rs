use sqlx::PgPool;

use super::leader_archive::ArchiveOutcome;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ArchiveRow {
    pub wallet: String,
    pub status: String,
    pub row_count: i64,
    pub content_sha256: Option<String>,
    pub next_cursor: Option<String>,
    pub timestamp_unit: Option<String>,
    pub error: Option<String>,
}

pub async fn assert_manifest_database(pool: &PgPool) -> anyhow::Result<()> {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await?;
    if name != "pommarket_test" {
        anyhow::bail!("refusing leader archive manifest write on database {name}");
    }
    Ok(())
}

pub async fn upsert_archive(
    pool: &PgPool,
    wallet: &str,
    start_s: i64,
    end_s: i64,
    lag_ms: i64,
    outcome: &ArchiveOutcome,
) -> anyhow::Result<()> {
    assert_manifest_database(pool).await?;
    let files = serde_json::to_value(&outcome.files)?;
    sqlx::query(
        "INSERT INTO leader_trade_archives
            (wallet, period_start_s, period_end_s, detection_lag_ms, status, row_count, fetched_count,
             transaction_count, market_count, byte_size, content_sha256, next_cursor, timestamp_unit,
             trade_id_field, error, files, updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,now())
         ON CONFLICT (wallet, period_start_s, period_end_s, detection_lag_ms)
         DO UPDATE SET status = EXCLUDED.status, row_count = EXCLUDED.row_count,
             fetched_count = EXCLUDED.fetched_count, transaction_count = EXCLUDED.transaction_count,
             market_count = EXCLUDED.market_count, byte_size = EXCLUDED.byte_size,
             content_sha256 = EXCLUDED.content_sha256, next_cursor = EXCLUDED.next_cursor,
             timestamp_unit = EXCLUDED.timestamp_unit, trade_id_field = EXCLUDED.trade_id_field,
             error = EXCLUDED.error, files = EXCLUDED.files, updated_at = now()",
    )
    .bind(wallet)
    .bind(start_s)
    .bind(end_s)
    .bind(lag_ms)
    .bind(&outcome.status)
    .bind(outcome.rows as i64)
    .bind(outcome.fetched as i64)
    .bind(outcome.transactions as i64)
    .bind(outcome.markets as i64)
    .bind(outcome.bytes as i64)
    .bind(&outcome.content_sha256)
    .bind(&outcome.next_cursor)
    .bind(&outcome.timestamp_unit)
    .bind(&outcome.trade_id_field)
    .bind(&outcome.error)
    .bind(files)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_archive(
    pool: &PgPool,
    wallet: &str,
    start_s: i64,
    end_s: i64,
    lag_ms: i64,
) -> anyhow::Result<Option<ArchiveRow>> {
    assert_manifest_database(pool).await?;
    let row = sqlx::query_as(
        "SELECT wallet, status, row_count, content_sha256, next_cursor, timestamp_unit, error
         FROM leader_trade_archives
         WHERE wallet = $1 AND period_start_s = $2 AND period_end_s = $3 AND detection_lag_ms = $4",
    )
    .bind(wallet)
    .bind(start_s)
    .bind(end_s)
    .bind(lag_ms)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}
