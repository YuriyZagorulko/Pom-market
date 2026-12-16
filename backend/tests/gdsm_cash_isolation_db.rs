//! Cash identity and per-market order isolation on a disposable database.
//!
//! Refuses every URL except `pommarket_disp` on 127.0.0.1:5541. That database
//! is created empty for this test. The release chain is applied; the unused Capture V2
//! schema (0071) must not be.

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::ensure_login_roles;
use pommarket::gdsm::fixtures::{book, rich_snap};
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, load_engine_order_page, remove_market,
    remove_market_worker, set_status, Aggressor, CreateGdsm, ListedMarket, OrderStatus, Persisted,
    Print, QuoteMode, SimMode,
};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgPool;
use std::env;
use uuid::Uuid;

fn disposable_urls() -> (String, String, String) {
    let port = env::var("DISPOSABLE_PG_PORT").unwrap_or_else(|_| "5541".into());
    let password =
        env::var("DISPOSABLE_PG_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into());
    let app_password =
        env::var("DISPOSABLE_APP_PASSWORD").unwrap_or_else(|_| "app_dev_password".into());
    let worker_password =
        env::var("DISPOSABLE_WORKER_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into());
    let name = "pommarket_disp";
    let migration = format!("postgres://pommarket:{password}@127.0.0.1:{port}/{name}");
    let app = format!("postgres://pommarket_app:{app_password}@127.0.0.1:{port}/{name}");
    let worker = format!("postgres://pommarket_worker:{worker_password}@127.0.0.1:{port}/{name}");
    for url in [&migration, &app, &worker] {
        assert!(url.contains("127.0.0.1:"), "{url}");
        assert!(url.ends_with("/pommarket_disp"), "{url}");
        assert!(!url.contains("pommarket_test"), "{url}");
    }
    (migration, app, worker)
}

async fn assert_cash(pool: &PgPool, id: Uuid) {
    let row: (Decimal, Decimal, Decimal, Decimal, Decimal, Value) = sqlx::query_as(
        "SELECT bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd, realized_pnl_usd, engine_state
         FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let (bankroll, available, reserved, invested, realized, state) = row;
    let persisted: Persisted = serde_json::from_value(state).unwrap();
    let capital = &persisted.engine.capital;
    assert_eq!(capital.bankroll, bankroll);
    assert_eq!(capital.available, available);
    assert_eq!(capital.reserved, reserved);
    assert_eq!(capital.invested, invested);
    assert_eq!(capital.realized, realized);
    assert!(
        capital.identity_ok(),
        "bankroll {bankroll} + realized {realized} != available {available} + reserved {reserved} + invested {invested}"
    );
    assert!(available >= Decimal::ZERO);
    assert!(reserved >= Decimal::ZERO);
    assert!(invested >= Decimal::ZERO);
    let reserved_orders: Decimal = persisted
        .engine
        .orders
        .iter()
        .filter(|order| order.live())
        .map(|order| order.reserved_usd)
        .sum();
    assert_eq!(
        reserved, reserved_orders,
        "reserved cash does not match live orders"
    );
}

fn market_from(snap: &pommarket::gdsm::MarketSnap) -> ListedMarket {
    ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: false,
    }
}

fn three_snaps(now: i64) -> Vec<pommarket::gdsm::MarketSnap> {
    let mut snaps = Vec::new();
    for (index, condition) in ["mkt-a", "mkt-b", "mkt-c"].iter().enumerate() {
        let mut snap = rich_snap(now);
        snap.condition_id = (*condition).into();
        snap.yes_token = format!("yes-{condition}");
        snap.no_token = format!("no-{condition}");
        snap.title = format!("Market {condition}");
        snap.event_group = format!("group-{index}");
        snap.yes = book("0.40", "800", "0.42", "800");
        snap.no = book("0.50", "800", "0.52", "800");
        snap.book_ts = now;
        snap.data_ok = true;
        snap.end_ts = now + 30 * 86_400;
        snaps.push(snap);
    }
    snaps
}

async fn load_state(pool: &PgPool, id: Uuid) -> Persisted {
    let loaded: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    serde_json::from_value(loaded).unwrap()
}

async fn fill_count(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM gdsm_journal WHERE strategy_id = $1 AND kind = 'fill'")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn crossing_print(
    id: &str,
    order: &pommarket::gdsm::RestingOrder,
    size: Decimal,
    ts: i64,
) -> Print {
    Print {
        id: id.into(),
        leg: order.leg,
        price: order.limit - Decimal::new(1, 2),
        size,
        ts,
        aggressor: Aggressor::Sell,
    }
}

async fn seed_user(migration: &PgPool, label: &str) -> (Uuid, Uuid) {
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Cash','x','user','active',now()) RETURNING id",
    )
    .bind(format!("{label}-{}@example.com", Uuid::new_v4()))
    .fetch_one(migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(migration)
    .await
    .unwrap();
    (user, account)
}

#[tokio::test]
async fn cash_identity_holds_across_orders_fills_removal_and_stop() {
    let (migration_url, app_url, worker_url) = disposable_urls();
    migrate(&migration_url)
        .await
        .expect("migrate disposable database");
    migrate(&migration_url)
        .await
        .expect("second migrate is idempotent");
    let migration = connect(&migration_url).await.unwrap();
    let app_password =
        env::var("DISPOSABLE_APP_PASSWORD").unwrap_or_else(|_| "app_dev_password".into());
    let worker_password =
        env::var("DISPOSABLE_WORKER_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into());
    ensure_login_roles(&migration, &app_password, &worker_password)
        .await
        .unwrap();
    let sessions: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.capture_v2_sessions')::text")
            .fetch_one(&migration)
            .await
            .unwrap();
    let v1_segments: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.clob_capture_segments')::text")
            .fetch_one(&migration)
            .await
            .unwrap();
    // The unused Capture V2 catalog schema (0071) is outside the release chain: never created here.
    assert_eq!(sessions, None);
    assert_eq!(v1_segments.as_deref(), Some("clob_capture_segments"));
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(
        versions,
        pommarket::db::MIGRATOR.iter().count() as i64,
        "applied migrations: {versions}"
    );

    let app = connect(&app_url).await.unwrap();
    let worker = connect(&worker_url).await.unwrap();
    let now = Utc::now().timestamp();
    let (user_a, account_a) = seed_user(&migration, "cash-a").await;
    let (user_b, account_b) = seed_user(&migration, "cash-b").await;
    let cfg = pommarket::gdsm::paper_10k();
    assert_eq!(cfg.max_pair_cost, Decimal::new(98, 2));
    assert_eq!(cfg.min_net_edge, Decimal::new(1, 2));
    assert_eq!(cfg.book_stale_secs, 15);
    assert_eq!(cfg.min_depth_usd, Decimal::from(50));
    let id_a = create_strategy(
        &app,
        user_a,
        CreateGdsm {
            trading_account_id: account_a,
            name: "cash-a".into(),
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg.clone()),
        },
    )
    .await
    .unwrap();
    let id_b = create_strategy(
        &app,
        user_b,
        CreateGdsm {
            trading_account_id: account_b,
            name: "cash-b".into(),
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    let snaps = three_snaps(now);
    for snap in &snaps {
        add_market(&app, user_a, id_a, market_from(snap))
            .await
            .unwrap();
    }
    add_market(&app, user_b, id_b, market_from(&snaps[0]))
        .await
        .unwrap();
    set_status(&app, user_a, id_a, true).await.unwrap();
    set_status(&app, user_b, id_b, true).await.unwrap();
    assert_cash(&migration, id_a).await;
    assert_cash(&migration, id_b).await;

    let report = apply_snaps(&worker, None, "worker", id_a, &snaps, now)
        .await
        .unwrap();
    assert!(
        !report.placed.is_empty(),
        "expected first-leg orders, notes {:?}",
        report.notes
    );
    let (page_engine, _, total_orders) = load_engine_order_page(&app, user_a, id_a, 0, 1)
        .await
        .unwrap();
    assert_eq!(page_engine.orders.len(), 1);
    assert!(total_orders >= report.placed.len());
    let (past_end, _, same_total) = load_engine_order_page(&app, user_a, id_a, total_orders, 1)
        .await
        .unwrap();
    assert!(past_end.orders.is_empty());
    assert_eq!(same_total, total_orders);
    assert_cash(&migration, id_a).await;
    let again = apply_snaps(&worker, None, "worker", id_a, &snaps, now + 1)
        .await
        .unwrap();
    assert!(
        again.placed.is_empty(),
        "a second tick duplicated orders: {:?}",
        again.placed
    );
    assert_cash(&migration, id_a).await;

    let other = apply_snaps(&worker, None, "worker", id_b, &snaps[0..1], now)
        .await
        .unwrap();
    assert!(!other.placed.is_empty(), "{:?}", other.notes);
    assert_cash(&migration, id_b).await;

    let (left, right) = tokio::join!(
        apply_snaps(&worker, None, "worker", id_a, &snaps, now + 2),
        apply_snaps(&worker, None, "worker", id_b, &snaps[0..1], now + 2),
    );
    left.unwrap();
    right.unwrap();
    assert_cash(&migration, id_a).await;
    assert_cash(&migration, id_b).await;

    let before_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_strategies WHERE id = $1 AND status = 'running'",
    )
    .bind(id_b)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(before_b, 1);

    let placed = load_state(&migration, id_a).await;
    let target = placed
        .engine
        .orders
        .iter()
        .find(|order| order.live() && order.condition_id == "mkt-a")
        .expect("strategy A has a live order on mkt-a")
        .clone();
    let mut partials = three_snaps(now + 20);
    for snap in &mut partials {
        snap.book_ts = now + 20;
        snap.trades.clear();
    }
    partials[0].trades.push(crossing_print(
        "print-partial-1",
        &target,
        Decimal::ONE,
        now + 19,
    ));
    let first_fill = apply_snaps(&worker, None, "worker", id_a, &partials, now + 20)
        .await
        .unwrap();
    assert_eq!(first_fill.new_fills.len(), 1, "{:?}", first_fill.notes);
    assert_cash(&migration, id_a).await;
    let after_one = load_state(&migration, id_a).await;
    let partial = after_one
        .engine
        .orders
        .iter()
        .find(|order| order.id == target.id)
        .unwrap();
    assert_eq!(partial.status, OrderStatus::Partial);
    assert_eq!(partial.filled_shares, Decimal::ONE);

    let mut second = partials.clone();
    for snap in &mut second {
        snap.book_ts = now + 22;
    }
    second[0].trades = vec![crossing_print(
        "print-partial-2",
        &target,
        Decimal::ONE,
        now + 21,
    )];
    let second_fill = apply_snaps(&worker, None, "worker", id_a, &second, now + 22)
        .await
        .unwrap();
    assert_eq!(second_fill.new_fills.len(), 1, "{:?}", second_fill.notes);
    assert_cash(&migration, id_a).await;
    assert_eq!(fill_count(&migration, id_a).await, 2);
    let duplicate = apply_snaps(&worker, None, "worker", id_a, &second, now + 23)
        .await
        .unwrap();
    assert!(
        duplicate.new_fills.is_empty(),
        "duplicate print created fills: {:?}",
        duplicate.new_fills
    );
    assert_eq!(fill_count(&migration, id_a).await, 2);
    assert_cash(&migration, id_a).await;

    let resting = load_state(&migration, id_a).await;
    let open = resting
        .engine
        .orders
        .iter()
        .find(|order| order.id == target.id)
        .unwrap()
        .clone();
    let mut finishing = second.clone();
    for snap in &mut finishing {
        snap.book_ts = now + 24;
    }
    finishing[0].trades = vec![crossing_print(
        "print-full",
        &open,
        open.remaining() + Decimal::from(10),
        now + 24,
    )];
    let full = apply_snaps(&worker, None, "worker", id_a, &finishing, now + 24)
        .await
        .unwrap();
    assert_eq!(full.new_fills.len(), 1, "{:?}", full.notes);
    assert_cash(&migration, id_a).await;
    let filled = load_state(&migration, id_a).await;
    assert_eq!(
        filled
            .engine
            .orders
            .iter()
            .find(|order| order.id == target.id)
            .unwrap()
            .status,
        OrderStatus::Filled
    );
    assert_eq!(fill_count(&migration, id_a).await, 3);
    let replayed = apply_snaps(&worker, None, "worker", id_a, &finishing, now + 25)
        .await
        .unwrap();
    assert!(replayed.new_fills.is_empty());
    assert_eq!(fill_count(&migration, id_a).await, 3);
    assert_cash(&migration, id_a).await;

    let restarted = connect(&migration_url).await.unwrap();
    assert_cash(&restarted, id_a).await;
    assert_cash(&restarted, id_b).await;
    drop(restarted);

    let blocked = remove_market_worker(&worker, id_a, "mkt-b")
        .await
        .expect_err("closed-market auto-remove must refuse live orders");
    assert!(blocked.contains("not safe"), "{blocked}");
    let api_blocked = remove_market(&app, user_a, id_a, "mkt-b")
        .await
        .expect_err("API removal must refuse live orders");
    assert!(api_blocked.contains("not safe"), "{api_blocked}");
    let mut empty_market = market_from(&snaps[0]);
    empty_market.condition_id = "mkt-empty".into();
    add_market(&app, user_a, id_a, empty_market).await.unwrap();
    remove_market(&app, user_a, id_a, "mkt-empty")
        .await
        .unwrap();
    assert_cash(&migration, id_a).await;
    assert_cash(&migration, id_b).await;
    let persisted = load_state(&migration, id_a).await;
    assert!(persisted
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id == "mkt-b" && order.live()));
    assert!(persisted
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id != "mkt-b" && order.live()));
    let b_live: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id_b)
            .fetch_one(&migration)
            .await
            .unwrap();
    let strategy_b: Persisted = serde_json::from_value(b_live).unwrap();
    assert!(strategy_b.engine.orders.iter().any(|order| order.live()));

    sqlx::query(
        "UPDATE gdsm_strategies
         SET reserved_cash_usd = 0,
             engine_state = jsonb_set(engine_state, '{engine,capital,reserved}', '\"0\"')
         WHERE id = $1",
    )
    .bind(id_a)
    .execute(&migration)
    .await
    .unwrap();
    let failed = remove_market(&app, user_a, id_a, "mkt-c").await;
    let message = failed.expect_err("market with live obligations was accepted");
    assert!(
        message.contains("not safe"),
        "unexpected removal error: {message}"
    );
    let still: Value = sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
        .bind(id_a)
        .fetch_one(&migration)
        .await
        .unwrap();
    let after_fail: Persisted = serde_json::from_value(still).unwrap();
    assert!(after_fail
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id == "mkt-c" && order.live()));

    set_status(&app, user_b, id_b, false).await.unwrap();
    assert_cash(&migration, id_b).await;
    let stopped: String = sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(id_b)
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(stopped, "stopped");
    let b_after: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id_b)
            .fetch_one(&migration)
            .await
            .unwrap();
    let stopped_b: Persisted = serde_json::from_value(b_after).unwrap();
    assert!(stopped_b.engine.orders.iter().all(|order| !order.live()));
    let a_status: String = sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(id_a)
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(a_status, "running");

    let reconnected = connect(&migration_url).await.unwrap();
    let _ = reconnected;

    sqlx::query("DELETE FROM users WHERE id = $1 OR id = $2")
        .bind(user_a)
        .bind(user_b)
        .execute(&migration)
        .await
        .unwrap();
}
