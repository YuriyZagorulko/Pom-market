//! Backtest rows stay off the live and paper ledgers. pommarket_test only.

mod test_support;

use pommarket::backtest::{create_run, process_backtests, CreateRun};
use pommarket::db::{connect, migrate};
use rust_decimal::Decimal;
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn backtest_run_does_not_touch_live_fills() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let version: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 42 AND success")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, 1);

    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'B','x','user','active',now()) RETURNING id",
    )
    .bind(format!("bt-{}@example.com", Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, signature_type, signer_address, funder_address, operating_mode, status)
         VALUES ($1,'A','eoa','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','paper_trading','connected') RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_risk_limits (trading_account_id, user_id, max_order_usd, max_daily_loss_usd, max_exposure_usd, max_slippage_bps, max_orders_per_interval, interval_seconds, max_stale_data_seconds, paper_cash_usd)
         VALUES ($1,$2,500,1000,5000,150,20,60,120,1000)",
    )
    .bind(account)
    .bind(user_id)
    .execute(&pool)
    .await
    .unwrap();
    let trader: Uuid = sqlx::query_scalar(
        "INSERT INTO source_traders (user_id, wallet_address, alias, monitoring_enabled) VALUES ($1,$2,'L',true) RETURNING id",
    )
    .bind(user_id)
    .bind(format!("0x{:040x}", Uuid::new_v4().as_u128()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let strategy: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_strategies (user_id, trading_account_id, source_trader_id, enabled, sizing_mode, fixed_amount_usd, strategy_budget_usd, max_position_usd, max_exposure_usd, max_open_positions, max_slippage_bps, min_order_usd, copy_buy, copy_sell)
         VALUES ($1,$2,$3,false,'fixed_amount',4,10000,200,500,10,0,1,true,true) RETURNING id",
    )
    .bind(user_id)
    .bind(account)
    .bind(trader)
    .fetch_one(&pool)
    .await
    .unwrap();

    let live_fills_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fills WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let id = create_run(
        &pool,
        user_id,
        CreateRun {
            strategy_id: strategy,
            dataset: "sample".into(),
            from_ms: 0,
            to_ms: 60_000,
            initial_capital: Decimal::from(10_000),
            latency_ms: 0,
            queue_model: "conservative".into(),
            holdout_start_ms: Some(1_500),
        },
    )
    .await
    .unwrap();
    process_backtests(&pool).await.unwrap();
    process_backtests(&pool).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM backtest_runs WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "completed");
    let fills: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backtest_fills WHERE run_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(fills >= 1);
    let again: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backtest_fills WHERE run_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fills, again);
    let live_fills_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(live_fills_before, live_fills_after);

    let other = create_run(
        &pool,
        user_id,
        CreateRun {
            strategy_id: strategy,
            dataset: "sample".into(),
            from_ms: 0,
            to_ms: 60_000,
            initial_capital: Decimal::from(10_000),
            latency_ms: 0,
            queue_model: "conservative".into(),
            holdout_start_ms: None,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE backtest_runs SET status = 'cancelled' WHERE id = $1")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    process_backtests(&pool).await.unwrap();
    let cancelled: String = sqlx::query_scalar("SELECT status FROM backtest_runs WHERE id = $1")
        .bind(other)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cancelled, "cancelled");
    let cancelled_fills: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM backtest_fills WHERE run_id = $1")
            .bind(other)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cancelled_fills, 0);

    sqlx::query("UPDATE backtest_runs SET status = 'running', lease_until = now() - interval '1 minute' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    process_backtests(&pool).await.unwrap();
    let recovered: String = sqlx::query_scalar("SELECT status FROM backtest_runs WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(recovered, "completed");
    let recovered_fills: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM backtest_fills WHERE run_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recovered_fills, fills);
}
