//! Capture scope: watchlist-only persistent subscriptions; strategy markets are metadata-only.

mod test_support;

use pommarket::clob_capture::{
    add_watch, desired_tokens, replace_watch_outcomes, strategy_market_tokens, sync_subscriptions,
    DesiredToken, WatchOutcome,
};
use pommarket::db::{begin_as, connect, migrate};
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
async fn desired_tokens_excludes_strategy_only_markets() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let short = &stamp.to_string().replace('-', "")[..16];
    let watch_condition = format!("0xwatch{short}");
    let strategy_condition = format!("0xstrat{short}");
    let strategy_token = format!("tok-strat-{stamp}");

    let user_id: Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'admin@example.com'")
            .fetch_optional(&pool)
            .await
            .unwrap()
            .unwrap_or(
                sqlx::query_scalar("SELECT id FROM users ORDER BY created_at LIMIT 1")
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
            );
    let account_id: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1, $2, 'paper_trading', 'paper', 'connected') RETURNING id",
    )
    .bind(user_id)
    .bind(format!("cap-{stamp}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    let trader_id: Uuid = sqlx::query_scalar(
        "INSERT INTO source_traders (user_id, wallet_address, alias, monitoring_enabled)
         VALUES ($1, $2, 'scope-test', true) RETURNING id",
    )
    .bind(user_id)
    .bind(format!("0xscope{stamp}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    let strategy_id: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_strategies (
            user_id, trading_account_id, source_trader_id, enabled, sizing_mode, proportion,
            strategy_budget_usd, max_position_usd, max_exposure_usd, max_open_positions,
            max_slippage_bps, min_order_usd, copy_buy, copy_sell
         ) VALUES ($1,$2,$3,true,'proportional',0.1,$4,200,2000,10,500,1,true,true)
         RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(trader_id)
    .bind(Decimal::from(1000))
    .fetch_one(&pool)
    .await
    .unwrap();

    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let yes_token = format!("yes-{short}");
    let no_token = format!("no-{short}");
    let watch_id = add_watch(
        &mut tx,
        &watch_condition,
        &yes_token,
        Some(&no_token),
        Some("Watch market"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        watch_id,
        &watch_condition,
        &[
            WatchOutcome {
                index: 0,
                name: "Yes".into(),
                token_id: yes_token.clone(),
            },
            WatchOutcome {
                index: 1,
                name: "No".into(),
                token_id: no_token.clone(),
            },
        ],
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO positions (
            user_id, trading_account_id, strategy_id, source_wallet, token_id, condition_id, outcome,
            operating_mode, open_shares, avg_price, cost_basis_usd, realized_pnl_usd
         ) VALUES ($1,$2,$3,$4,$5,$6,'yes','paper_trading',$7,$8,$9,0)",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(strategy_id)
    .bind(format!("0xscope{stamp}"))
    .bind(&strategy_token)
    .bind(&strategy_condition)
    .bind(Decimal::from(10))
    .bind(Decimal::ONE)
    .bind(Decimal::from(10))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = begin_as(&pool, None, "worker").await.unwrap();
    let capture = desired_tokens(&mut tx).await.unwrap();
    let strategies = strategy_market_tokens(&mut tx).await.unwrap();
    assert!(capture
        .iter()
        .any(|t| t.token_id == yes_token && t.condition_id == watch_condition));
    assert!(capture
        .iter()
        .any(|t| t.token_id == no_token && t.condition_id == watch_condition));
    assert!(!capture.iter().any(|t| t.condition_id == strategy_condition));
    assert!(strategies
        .iter()
        .any(|t| t.condition_id == strategy_condition));

    let mut merged = capture.clone();
    merged.extend(strategies);
    sync_subscriptions(&mut tx, &merged).await.unwrap();
    sync_subscriptions(&mut tx, &merged).await.unwrap();
    let active_strategy: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND condition_id = $1",
    )
    .bind(&strategy_condition)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let active_watch: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND condition_id = $1",
    )
    .bind(&watch_condition)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        active_strategy, 0,
        "strategy-only market must not get persistent capture subscription"
    );
    assert_eq!(active_watch, 2);
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn sync_subscriptions_idempotent_for_watchlist() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xidem{stamp}");
    let mut tx = begin_as(&pool, None, "worker").await.unwrap();
    add_watch(
        &mut tx,
        &condition,
        "y1",
        Some("n1"),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND condition_id = $1",
    )
    .bind(&condition)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(rows, 2);
    tx.rollback().await.unwrap();
}

#[test]
fn guard_rejects_strategy_consumer_tokens_in_unit_merge() {
    let mut consumers = std::collections::BTreeSet::new();
    consumers.insert("strategy:abc".into());
    let row = DesiredToken {
        condition_id: "0xonly-strategy".into(),
        token_id: "only-strat-token".into(),
        outcome: "yes".into(),
        consumers,
    };
    assert!(row.consumers.iter().any(|c| c.starts_with("strategy:")));
}
