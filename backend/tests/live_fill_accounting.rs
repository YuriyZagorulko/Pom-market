//! PostgreSQL checks for confirmed-fill accounting. pommarket_test only.
//! A scratch database on the same local server proves migration 0040/0041 backfill.

mod test_support;

use std::path::PathBuf;

use pommarket::db::{connect, migrate};
use pommarket::engine::BookableFill;
use pommarket::pipeline::{book_confirmed_fill, claim_live_post, resolve_unknown_live_post};
use rust_decimal::Decimal;
use sqlx::PgPool;
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local_5440(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

#[allow(dead_code)]
struct Seed {
    user_id: Uuid,
    account_id: Uuid,
    strategy_id: Uuid,
    event_id: Uuid,
    decision_id: Uuid,
}

async fn seed_live_order(pool: &PgPool, shares: &str, mode: &str) -> (Seed, Uuid) {
    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Fill','x','user','active',now()) RETURNING id",
    )
    .bind(format!("fill-{}@example.com", Uuid::new_v4()))
    .fetch_one(pool)
    .await
    .unwrap();
    let account_id: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, signature_type, signer_address, funder_address, operating_mode, status)
         VALUES ($1,'A','eoa','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','paper_trading','connected')
         RETURNING id",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_risk_limits (trading_account_id, user_id, max_order_usd, max_daily_loss_usd, max_exposure_usd, max_slippage_bps, max_orders_per_interval, interval_seconds, max_stale_data_seconds, paper_cash_usd)
         VALUES ($1,$2,500,1000,5000,150,20,60,120,1000)",
    )
    .bind(account_id)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    let trader: Uuid = sqlx::query_scalar(
        "INSERT INTO source_traders (user_id, wallet_address, alias, monitoring_enabled) VALUES ($1,$2,'L',true) RETURNING id",
    )
    .bind(user_id)
    .bind(format!("0x{:040x}", user_id.as_u128()))
    .fetch_one(pool)
    .await
    .unwrap();
    let strategy_id: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_strategies (user_id, trading_account_id, source_trader_id, enabled, sizing_mode, proportion, strategy_budget_usd, max_position_usd, max_exposure_usd, max_open_positions, max_slippage_bps, min_order_usd, copy_buy, copy_sell, operating_mode)
         VALUES ($1,$2,$3,false,'proportional',1,500,200,500,10,150,1,true,true,$4) RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(trader)
    .bind(mode)
    .fetch_one(pool)
    .await
    .unwrap();
    let event_id: Uuid = sqlx::query_scalar(
        "INSERT INTO source_events (dedup_key, source_wallet, token_id, side, price, size_shares, notional_usd, event_ts, origin, status, raw)
         VALUES ($1,$2,'100','buy',0.40,10,4,now(),'test','detected','{}') RETURNING id",
    )
    .bind(format!("dedup-{}", Uuid::new_v4()))
    .bind("0xabc")
    .fetch_one(pool)
    .await
    .unwrap();
    let decision_id: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_decisions (user_id, trading_account_id, source_trader_id, source_event_id, strategy_id, status, reason, operating_mode, side, strategy_snapshot, checks, detected_at)
         VALUES ($1,$2,$3,$4,$5,'approved','ok',$6,'buy','{}','{}',now()) RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(trader)
    .bind(event_id)
    .bind(strategy_id)
    .bind(mode)
    .fetch_one(pool)
    .await
    .unwrap();
    let order_id: Uuid = sqlx::query_scalar(
        "INSERT INTO orders (user_id, trading_account_id, decision_id, source_event_id, client_order_id, operating_mode, order_type, side, token_id, limit_price, size_shares, status)
         VALUES ($1,$2,$3,$4,gen_random_uuid(),$5,'FAK','buy','100',0.40,$6,'submitted') RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(decision_id)
    .bind(event_id)
    .bind(mode)
    .bind(shares.parse::<Decimal>().unwrap())
    .fetch_one(pool)
    .await
    .unwrap();
    (
        Seed {
            user_id,
            account_id,
            strategy_id,
            event_id,
            decision_id,
        },
        order_id,
    )
}

fn buy(id: &str, shares: &str) -> BookableFill {
    BookableFill {
        trade_id: id.into(),
        side_buy: true,
        shares: shares.parse().unwrap(),
        price: Decimal::new(40, 2),
        notional: Decimal::new(4, 0),
        fee_usd: None,
        fee_status: "unknown",
        fee_rate_bps: Decimal::new(25, 0),
        transaction_hash: Some("0xabc".into()),
    }
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn confirmed_fills_are_atomic_and_idempotent_on_postgres() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local_5440(&url);
    migrate(&url).await.expect("migrate");
    migrate(&url).await.expect("migrate again");
    let pool = connect(&url).await.unwrap();
    let versions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM _sqlx_migrations WHERE version IN (40, 41) AND success",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(versions, 2);

    let (seed, order_id) = seed_live_order(&pool, "10", "live_trading").await;
    let fill = buy("trade-a", "4");
    assert!(book_confirmed_fill(&pool, order_id, &fill).await.unwrap());
    assert!(!book_confirmed_fill(&pool, order_id, &fill).await.unwrap());
    let shares: Decimal = sqlx::query_scalar(
        "SELECT open_shares FROM positions WHERE strategy_id = $1 AND token_id = '100'",
    )
    .bind(seed.strategy_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(shares, Decimal::new(4, 0));
    let state: String = sqlx::query_scalar("SELECT accounting_state FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "partially_confirmed");
    let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "submitted");

    let rest = buy("trade-b", "6");
    assert!(book_confirmed_fill(&pool, order_id, &rest).await.unwrap());
    let state: String = sqlx::query_scalar("SELECT accounting_state FROM orders WHERE id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "fully_confirmed");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills WHERE order_id = $1")
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);

    let (seed2, order2) = seed_live_order(&pool, "10", "live_trading").await;
    let same = buy("trade-race", "10");
    let pool_b = pool.clone();
    let (first, second) = tokio::join!(
        book_confirmed_fill(&pool, order2, &same),
        book_confirmed_fill(&pool_b, order2, &same),
    );
    let inserted = first.unwrap() as u8 + second.unwrap() as u8;
    assert_eq!(inserted, 1);
    let shares: Decimal = sqlx::query_scalar(
        "SELECT open_shares FROM positions WHERE strategy_id = $1 AND token_id = '100'",
    )
    .bind(seed2.strategy_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(shares, Decimal::new(10, 0));

    let (_seed3, order3) = seed_live_order(&pool, "10", "live_trading").await;
    let sell = BookableFill {
        side_buy: false,
        trade_id: "trade-sell-missing".into(),
        ..buy("unused", "1")
    };
    assert!(book_confirmed_fill(&pool, order3, &sell).await.is_err());
    let leftover: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills WHERE order_id = $1")
        .bind(order3)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(leftover, 0);

    let (_seed4, order4) = seed_live_order(&pool, "12.34", "live_trading").await;
    let legacy_user: Uuid = sqlx::query_scalar("SELECT user_id FROM orders WHERE id = $1")
        .bind(order4)
        .fetch_one(&pool)
        .await
        .unwrap();
    let legacy_account: Uuid =
        sqlx::query_scalar("SELECT trading_account_id FROM orders WHERE id = $1")
            .bind(order4)
            .fetch_one(&pool)
            .await
            .unwrap();
    let legacy_strategy: Uuid = sqlx::query_scalar(
        "SELECT strategy_id FROM copy_decisions WHERE id = (SELECT decision_id FROM orders WHERE id = $1)",
    )
    .bind(order4)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO positions (user_id, trading_account_id, strategy_id, source_wallet, token_id, operating_mode, open_shares, avg_price, cost_basis_usd, realized_pnl_usd, quantity_reliability)
         VALUES ($1,$2,$3,'0xabc','100','live_trading',12.34,0.42,5.1828,1.25,'legacy_walk_book')",
    )
    .bind(legacy_user)
    .bind(legacy_account)
    .bind(legacy_strategy)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        !book_confirmed_fill(&pool, order4, &buy("trade-legacy", "1"))
            .await
            .unwrap()
    );
    let kept: Decimal =
        sqlx::query_scalar("SELECT open_shares FROM positions WHERE strategy_id = $1")
            .bind(legacy_strategy)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, Decimal::new(1234, 2));
    let realized: Decimal =
        sqlx::query_scalar("SELECT realized_pnl_usd FROM positions WHERE strategy_id = $1")
            .bind(legacy_strategy)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(realized, Decimal::new(125, 2));

    let (_seed5, order5) = seed_live_order(&pool, "10", "live_trading").await;
    sqlx::query(
        "UPDATE orders SET operating_mode = 'live_trading', status = 'submitting' WHERE id = $1",
    )
    .bind(order5)
    .execute(&pool)
    .await
    .unwrap();
    assert!(claim_live_post(&pool, order5).await.unwrap());
    assert!(!claim_live_post(&pool, order5).await.unwrap());
    let unknown: String = sqlx::query_scalar("SELECT accounting_state FROM orders WHERE id = $1")
        .bind(order5)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(unknown, "unknown");
    let resolved = resolve_unknown_live_post(
        &pool,
        sqlx::query_scalar("SELECT user_id FROM orders WHERE id = $1")
            .bind(order5)
            .fetch_one(&pool)
            .await
            .unwrap(),
        order5,
        "deemed_not_sent",
        None,
    )
    .await
    .unwrap();
    assert_eq!(resolved, "not_confirmed");
    assert!(!claim_live_post(&pool, order5).await.unwrap());

    let _ = seed;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL on port 5440; uses scratch database only"]
async fn migration_backfill_keeps_historical_shares() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local_5440(&url);
    let admin = url.replace("/pommarket_test", "/postgres");
    let admin_pool = connect(&admin).await.unwrap();
    let scratch = "pommarket_fill_accounting_scratch";
    sqlx::query(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{scratch}' AND pid <> pg_backend_pid()"
    ))
    .execute(&admin_pool)
    .await
    .unwrap();
    sqlx::query(&format!("DROP DATABASE IF EXISTS {scratch}"))
        .execute(&admin_pool)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE DATABASE {scratch}"))
        .execute(&admin_pool)
        .await
        .unwrap();
    drop(admin_pool);

    let scratch_url = url.replace("/pommarket_test", &format!("/{scratch}"));
    let scratch_pool = connect(&scratch_url).await.unwrap();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy();
        if name.as_ref() >= "0040" {
            continue;
        }
        let sql = std::fs::read_to_string(path).unwrap();
        sqlx::raw_sql(&sql).execute(&scratch_pool).await.unwrap();
    }

    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ('hist@example.com','H','x','user','active',now()) RETURNING id",
    )
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    let account_id: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, signature_type, signer_address, funder_address, operating_mode, status)
         VALUES ($1,'A','eoa','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','0x9965507D1a55bcC2695C58ba16Fa3C528af0BbFc','live_trading','connected')
         RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO account_risk_limits (trading_account_id, user_id, max_order_usd, max_daily_loss_usd, max_exposure_usd, max_slippage_bps, max_orders_per_interval, interval_seconds, max_stale_data_seconds, paper_cash_usd)
         VALUES ($1,$2,500,1000,5000,150,20,60,120,1000)",
    )
    .bind(account_id)
    .bind(user_id)
    .execute(&scratch_pool)
    .await
    .unwrap();
    let trader: Uuid = sqlx::query_scalar(
        "INSERT INTO source_traders (user_id, wallet_address, alias, monitoring_enabled) VALUES ($1,'0x1111111111111111111111111111111111111111','L',true) RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    let strategy_id: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_strategies (user_id, trading_account_id, source_trader_id, enabled, sizing_mode, proportion, strategy_budget_usd, max_position_usd, max_exposure_usd, max_open_positions, max_slippage_bps, min_order_usd, copy_buy, copy_sell, operating_mode)
         VALUES ($1,$2,$3,false,'proportional',1,500,200,500,10,150,1,true,true,'live_trading') RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(trader)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    let event_id: Uuid = sqlx::query_scalar(
        "INSERT INTO source_events (dedup_key, source_wallet, token_id, side, price, size_shares, notional_usd, event_ts, origin, status, raw)
         VALUES ('hist','0xabc','100','buy',0.42,12.34,5.1828,now(),'test','detected','{}') RETURNING id",
    )
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    let decision_id: Uuid = sqlx::query_scalar(
        "INSERT INTO copy_decisions (user_id, trading_account_id, source_trader_id, source_event_id, strategy_id, status, reason, operating_mode, side, strategy_snapshot, checks, detected_at)
         VALUES ($1,$2,$3,$4,$5,'approved','ok','live_trading','buy','{}','{}',now()) RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(trader)
    .bind(event_id)
    .bind(strategy_id)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    let order_id: Uuid = sqlx::query_scalar(
        "INSERT INTO orders (user_id, trading_account_id, decision_id, source_event_id, client_order_id, exchange_order_id, operating_mode, order_type, side, token_id, limit_price, size_shares, status)
         VALUES ($1,$2,$3,$4,gen_random_uuid(),'ex-hist','live_trading','FAK','buy','100',0.42,12.34,'filled') RETURNING id",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(decision_id)
    .bind(event_id)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO fills (user_id, trading_account_id, order_id, price, shares, notional_usd, fee_status)
         VALUES ($1,$2,$3,0.42,12.34,5.1828,'estimated')",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(order_id)
    .execute(&scratch_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO positions (user_id, trading_account_id, strategy_id, source_wallet, token_id, operating_mode, open_shares, avg_price, cost_basis_usd, realized_pnl_usd)
         VALUES ($1,$2,$3,'0xabc','100','live_trading',12.34,0.42,5.1828,1.25)",
    )
    .bind(user_id)
    .bind(account_id)
    .bind(strategy_id)
    .execute(&scratch_pool)
    .await
    .unwrap();

    for name in [
        "0040_live_fill_accounting.sql",
        "0041_live_accounting_state.sql",
    ] {
        let sql = std::fs::read_to_string(dir.join(name)).unwrap();
        sqlx::raw_sql(&sql).execute(&scratch_pool).await.unwrap();
    }

    let (shares, price, basis): (Decimal, Decimal, String) =
        sqlx::query_as("SELECT shares, price, ledger_basis FROM fills WHERE order_id = $1")
            .bind(order_id)
            .fetch_one(&scratch_pool)
            .await
            .unwrap();
    assert_eq!(shares, Decimal::new(1234, 2));
    assert_eq!(price, Decimal::new(42, 2));
    assert_eq!(basis, "legacy_walk_book");
    let (open, realized, reliability): (Decimal, Decimal, String) = sqlx::query_as(
        "SELECT open_shares, realized_pnl_usd, quantity_reliability FROM positions WHERE strategy_id = $1",
    )
    .bind(strategy_id)
    .fetch_one(&scratch_pool)
    .await
    .unwrap();
    assert_eq!(open, Decimal::new(1234, 2));
    assert_eq!(realized, Decimal::new(125, 2));
    assert_eq!(reliability, "legacy_walk_book");
    let accounting: String =
        sqlx::query_scalar("SELECT accounting_state FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(&scratch_pool)
            .await
            .unwrap();
    assert_eq!(accounting, "awaiting_confirmation");
    drop(scratch_pool);

    let admin_pool = connect(&admin).await.unwrap();
    sqlx::query(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{scratch}' AND pid <> pg_backend_pid()"
    ))
    .execute(&admin_pool)
    .await
    .unwrap();
    sqlx::query(&format!("DROP DATABASE IF EXISTS {scratch}"))
        .execute(&admin_pool)
        .await
        .unwrap();
}
