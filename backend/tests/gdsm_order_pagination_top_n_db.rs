//! Regression for bounded GDSM active+cold order pagination.

use serde_json::{json, Value};
use uuid::Uuid;

async fn page(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    strategy: Uuid,
    state: Value,
    offset: i64,
    limit: i32,
) -> Value {
    sqlx::query_scalar("SELECT gdsm_read_order_page($1, $2, $3, $4)")
        .bind(strategy)
        .bind(sqlx::types::Json(state))
        .bind(offset)
        .bind(limit)
        .fetch_one(&mut **tx)
        .await
        .expect("read page")
}

#[tokio::test]
async fn top_n_pages_merge_active_and_cold_orders_with_exact_totals() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    pommarket::db::migrate(&url).await.expect("migrate test database");
    let pool = pommarket::db::connect(&url).await.expect("connect test database");
    let mut tx = pool.begin().await.expect("begin fixture transaction");
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status)
         VALUES ($1, 'Pagination Fixture', 'x', 'user', 'active') RETURNING id",
    )
    .bind(format!("pagination-{}@example.invalid", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1, 'Pagination Fixture', 'paper_trading', 'paper', 'connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let strategy: Uuid = sqlx::query_scalar(
        "INSERT INTO gdsm_strategies (user_id, trading_account_id, name, quote_mode, sim_mode,
             config, bankroll_usd, available_cash_usd, peak_equity_usd, engine_state)
         VALUES ($1, $2, 'pagination-fixture', 'simultaneous', 'conservative', '{}',
             10000, 10000, 10000, '{\"engine\":{\"orders\":[]}}') RETURNING id",
    )
    .bind(user)
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload, seq)
         SELECT $1, $2, 'order', 'cold-' || n,
                jsonb_build_object('id', 'cold-' || n, 'placed_ts', n), n
         FROM generate_series(1, 1000) AS n",
    )
    .bind(strategy)
    .bind(user)
    .execute(&mut *tx)
    .await
    .unwrap();

    let state = json!({
        "history_version": 1,
        "engine": {"orders": [
            {"id": "active-only", "placed_ts": 2000},
            {"id": "cold-500", "placed_ts": 2000}
        ]}
    });
    let first = page(&mut tx, strategy, state.clone(), 0, 2).await;
    assert_eq!(first["total"], 1001);
    assert_eq!(first["orders"][0]["id"], "cold-500");
    assert_eq!(first["orders"][1]["id"], "active-only");

    let deep = page(&mut tx, strategy, state.clone(), 950, 50).await;
    assert_eq!(deep["total"], 1001);
    assert_eq!(deep["orders"].as_array().unwrap().len(), 50);
    let ids: std::collections::BTreeSet<&str> = deep["orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|order| order["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 50);
    assert!(page(&mut tx, strategy, state.clone(), 1001, 50).await["orders"]
        .as_array()
        .unwrap()
        .is_empty());

    // NULL active IDs must not poison the hashed exclusion of cold IDs.
    let missing_id = json!({"history_version": 1, "engine": {"orders":[{"placed_ts":0}]}});
    let null_safe = page(&mut tx, strategy, missing_id, 0, 2).await;
    assert_eq!(null_safe["total"], 1001);
    assert_eq!(null_safe["orders"][0]["id"], "cold-1000");
    assert_eq!(null_safe["orders"][1]["id"], "cold-999");

    let legacy = json!({"engine": {"orders": [{"id":"legacy-a","placed_ts":2}]}});
    let legacy_page = page(&mut tx, strategy, legacy, 0, 10).await;
    assert_eq!(legacy_page["total"], 1);
    assert_eq!(legacy_page["orders"].as_array().unwrap().len(), 1);

    tx.rollback().await.expect("rollback synthetic fixture");
}
