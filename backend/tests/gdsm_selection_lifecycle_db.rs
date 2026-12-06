//! Stage 2.2.2 — selection lock, fencing, crash, remove (pommarket_test only).
mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, add_market_worker, create_strategy, finish_selection_scan,
    insert_selection_decision, merge_listing_metadata, paper_10k, refresh_universe_metadata_worker,
    remove_market_worker, selection_run_owns_lock, set_status, try_begin_selection_scan,
    CreateGdsm, EngineState, Inventory, Leg, ListedMarket, OrderStatus, QuoteMode, RestingOrder,
    SelectionMode, SimMode, SELECTION_SCAN_STALE_SECS,
};
use rust_decimal::Decimal;
use serde_json::json;
use std::env;
use test_support::assert_all_test_database_urls;
use uuid::Uuid;

async fn cleanup_gdsm_fixtures(migration: &sqlx::PgPool) {
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM gdsm_strategies WHERE name = 'sel-db'")
        .fetch_all(migration)
        .await
        .unwrap_or_default();
    if ids.is_empty() {
        return;
    }
    sqlx::query("DELETE FROM gdsm_selection_decisions WHERE strategy_id = ANY($1)")
        .bind(&ids)
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM gdsm_selection_runs WHERE strategy_id = ANY($1)")
        .bind(&ids)
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM gdsm_journal WHERE strategy_id = ANY($1)")
        .bind(&ids)
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM gdsm_strategies WHERE id = ANY($1)")
        .bind(&ids)
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM trading_accounts WHERE user_id IN (SELECT id FROM users WHERE email LIKE 'gdsm-sel-%@example.com')")
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM users WHERE email LIKE 'gdsm-sel-%@example.com'")
        .execute(migration)
        .await
        .ok();
}

async fn seed_gdsm_automatic_empty(app: &sqlx::PgPool, migration: &sqlx::PgPool) -> (Uuid, Uuid) {
    cleanup_gdsm_fixtures(migration).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'GdsmSel','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-sel-{}@example.com", Uuid::new_v4()))
    .fetch_one(migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected')
         RETURNING id",
    )
    .bind(user)
    .fetch_one(migration)
    .await
    .unwrap();
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Automatic;
    cfg.selection_scan_interval_secs = 900;
    let id = create_strategy(
        app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: "sel-db".into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    (user, id)
}

async fn seed_gdsm_running(worker: &sqlx::PgPool, migration: &sqlx::PgPool) -> (Uuid, Uuid) {
    cleanup_gdsm_fixtures(migration).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'GdsmSel','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-sel-{}@example.com", Uuid::new_v4()))
    .fetch_one(migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected')
         RETURNING id",
    )
    .bind(user)
    .fetch_one(migration)
    .await
    .unwrap();
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Automatic;
    cfg.selection_scan_interval_secs = 60;
    let app = connect(&env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: "sel-db".into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();

    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    let market = ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    };
    add_market(&app, user, id, market).await.unwrap();
    set_status(&app, user, id, true).await.unwrap();
    let _ = worker;
    (user, id)
}

async fn boot() -> (sqlx::PgPool, sqlx::PgPool, String) {
    assert_all_test_database_urls();
    let migration_url = env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&migration_url).await.unwrap();
    let migration = connect(&migration_url).await.unwrap();
    pommarket::ensure_login_roles(
        &migration,
        &env::var("APP_DB_PASSWORD").unwrap(),
        &env::var("WORKER_DB_PASSWORD").unwrap(),
    )
    .await
    .unwrap();
    let cfg = pommarket::config::Config::from_env().unwrap();
    let worker = connect(&cfg.worker_database_url).await.unwrap();
    (migration, worker, migration_url)
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn concurrent_begin_only_one_scan_lock() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;

    let w = worker.clone();
    let sid = strategy_id;
    let (a, b) = tokio::join!(
        try_begin_selection_scan(&w, sid, 60, SELECTION_SCAN_STALE_SECS),
        try_begin_selection_scan(&w, sid, 60, SELECTION_SCAN_STALE_SECS),
    );
    let got = [a.unwrap(), b.unwrap()]
        .into_iter()
        .filter(Option::is_some)
        .count();
    assert_eq!(
        got, 1,
        "exactly one worker should acquire the selection lock"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn stale_scan_cannot_release_superseding_lock() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;

    let run_a = try_begin_selection_scan(&worker, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .expect("run_a");
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = jsonb_set(
            jsonb_set(selection_lifecycle, '{scan_started_at}', to_jsonb(now() - interval '31 minutes')),
            '{scan_in_progress}', 'true'::jsonb
         ) WHERE id = $1",
    )
    .bind(strategy_id)
    .execute(&_m)
    .await
    .unwrap();

    let run_b = try_begin_selection_scan(&worker, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .expect("stale recovery run_b");
    assert_ne!(run_a, run_b);
    assert!(!selection_run_owns_lock(&worker, strategy_id, run_a)
        .await
        .unwrap());
    assert!(selection_run_owns_lock(&worker, strategy_id, run_b)
        .await
        .unwrap());

    finish_selection_scan(
        &worker,
        strategy_id,
        run_a,
        "completed",
        json!({}),
        None,
        false,
    )
    .await
    .unwrap();
    assert!(
        selection_run_owns_lock(&worker, strategy_id, run_b)
            .await
            .unwrap(),
        "stale run must not release the superseding lock"
    );
    finish_selection_scan(
        &worker,
        strategy_id,
        run_b,
        "completed",
        json!({}),
        None,
        false,
    )
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn selection_decision_idempotency_key_unique() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;

    let run_id = try_begin_selection_scan(&worker, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .unwrap();
    let key = format!("gdsm-sel:{strategy_id}:{run_id}:auto_add:c1");
    insert_selection_decision(
        &worker,
        run_id,
        strategy_id,
        "c1",
        "auto_add",
        Some("excellent"),
        Some(85),
        Some("dual_confirmed"),
        &[],
        json!({}),
        &key,
    )
    .await
    .unwrap();
    insert_selection_decision(
        &worker,
        run_id,
        strategy_id,
        "c1",
        "auto_add",
        Some("excellent"),
        Some(85),
        Some("dual_confirmed"),
        &[],
        json!({}),
        &key,
    )
    .await
    .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM gdsm_selection_decisions WHERE idempotency_key = $1",
    )
    .bind(&key)
    .fetch_one(&_m)
    .await
    .unwrap();
    assert_eq!(count, 1);

    let dup = sqlx::query(
        "INSERT INTO gdsm_selection_decisions (run_id, strategy_id, condition_id, action, idempotency_key)
         VALUES ($1,$2,'c1','auto_add',$3)",
    )
    .bind(run_id)
    .bind(strategy_id)
    .bind(&key)
    .execute(&_m)
    .await;
    assert!(dup.is_err());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn crash_duplicate_add_is_rejected() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;
    let run_id = try_begin_selection_scan(&worker, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .unwrap();
    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    let market = ListedMarket {
        condition_id: "new-market-1".into(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: "yes2".into(),
        no_token: "no2".into(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: false,
        closed: false,
    };
    add_market_worker(&worker, strategy_id, market.clone())
        .await
        .unwrap();
    let err = add_market_worker(&worker, strategy_id, market)
        .await
        .unwrap_err();
    assert!(err.contains("already added"));
    finish_selection_scan(
        &worker,
        strategy_id,
        run_id,
        "completed",
        json!({}),
        None,
        false,
    )
    .await
    .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT jsonb_array_length(engine_state->'universe')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy_id)
    .fetch_one(&_m)
    .await
    .unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn remove_market_worker_rejects_open_orders() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;
    let mut engine = EngineState::new(Decimal::from(10_000));
    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    engine.orders.push(RestingOrder {
        id: "o1".into(),
        condition_id: snap.condition_id.clone(),
        leg: Leg::Yes,
        side: pommarket::gdsm::OrderSide::Buy,
        limit: Decimal::ONE,
        original_shares: Decimal::ONE,
        filled_shares: Decimal::ZERO,
        reserved_usd: Decimal::ONE,
        status: OrderStatus::Open,
        placed_ts: 0,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
                                        ..Default::default()
                                    });
    let persisted = pommarket::gdsm::Persisted {
        engine,
        universe: vec![ListedMarket {
            condition_id: snap.condition_id.clone(),
            event_group: snap.event_group.clone(),
            title: snap.title.clone(),
            yes_token: snap.yes_token.clone(),
            no_token: snap.no_token.clone(),
            end_ts: snap.end_ts,
            tags: snap.tags.clone(),
            neg_risk: snap.neg_risk,
            closed: true,
        }],
    };
    let raw = serde_json::to_value(&persisted).unwrap();
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(strategy_id)
        .bind(raw)
        .execute(&_m)
        .await
        .unwrap();
    let err = remove_market_worker(&worker, strategy_id, &snap.condition_id)
        .await
        .unwrap_err();
    assert!(err.contains("not safe"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn refresh_universe_metadata_updates_end_ts() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;
    let run_id = try_begin_selection_scan(&worker, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .unwrap();
    let before: i64 = sqlx::query_scalar(
        "SELECT (engine_state->'universe'->0->>'end_ts')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy_id)
    .fetch_one(&_m)
    .await
    .unwrap();
    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    let mut fresh = ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: before + 86_400,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    };
    merge_listing_metadata(
        &mut ListedMarket {
            condition_id: fresh.condition_id.clone(),
            event_group: fresh.event_group.clone(),
            title: fresh.title.clone(),
            yes_token: fresh.yes_token.clone(),
            no_token: fresh.no_token.clone(),
            end_ts: before,
            tags: fresh.tags.clone(),
            neg_risk: fresh.neg_risk,
            closed: fresh.closed,
        },
        &fresh,
    );
    let updates = refresh_universe_metadata_worker(&worker, strategy_id, run_id, &[fresh])
        .await
        .unwrap();
    assert_eq!(updates, 1);
    let after: i64 = sqlx::query_scalar(
        "SELECT (engine_state->'universe'->0->>'end_ts')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy_id)
    .fetch_one(&_m)
    .await
    .unwrap();
    assert_eq!(after, before + 86_400);
    finish_selection_scan(
        &worker,
        strategy_id,
        run_id,
        "completed",
        json!({}),
        None,
        false,
    )
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn finish_owner_conditional_after_interval_allows_next_scan() {
    let (_m, worker, _) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;
    let run_a = try_begin_selection_scan(&worker, strategy_id, 1, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .unwrap();
    finish_selection_scan(
        &worker,
        strategy_id,
        run_a,
        "completed",
        json!({}),
        None,
        false,
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let run_b = try_begin_selection_scan(&worker, strategy_id, 1, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap();
    assert!(run_b.is_some());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn automatic_start_empty_universe_and_immediate_scan() {
    let (_m, worker, _) = boot().await;
    let app = connect(&std::env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let (user, strategy_id) = seed_gdsm_automatic_empty(&app, &_m).await;

    let len_before: i64 = sqlx::query_scalar(
        "SELECT jsonb_array_length(engine_state->'universe')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy_id)
    .fetch_one(&_m)
    .await
    .unwrap();
    assert_eq!(len_before, 0);

    let status = set_status(&app, user, strategy_id, true).await.unwrap();
    assert_eq!(status, "running");

    let lifecycle: serde_json::Value =
        sqlx::query_scalar("SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_one(&_m)
            .await
            .unwrap();
    assert_eq!(lifecycle["last_scan_at"], serde_json::Value::Null);
    assert_eq!(lifecycle["scan_in_progress"], false);

    let run = try_begin_selection_scan(&worker, strategy_id, 900, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap();
    assert!(
        run.is_some(),
        "first scan should begin without waiting interval"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn manual_start_rejects_empty_universe() {
    let (_m, _worker, _) = boot().await;
    let app = connect(&std::env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let (user, strategy_id) = seed_gdsm_automatic_empty(&app, &_m).await;
    sqlx::query(
        "UPDATE gdsm_strategies SET config = jsonb_set(config, '{selection_mode}', '\"manual\"'::jsonb) WHERE id = $1",
    )
    .bind(strategy_id)
    .execute(&_m)
    .await
    .unwrap();
    let err = set_status(&app, user, strategy_id, true).await.unwrap_err();
    assert!(err.contains("No markets selected"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn lifecycle_survives_worker_pool_reconnect() {
    let (_m, worker, worker_url) = boot().await;
    let (_, strategy_id) = seed_gdsm_running(&worker, &_m).await;
    let lifecycle: serde_json::Value =
        sqlx::query_scalar("SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_one(&_m)
            .await
            .unwrap();
    drop(worker);
    let worker2 = connect(&worker_url).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(strategy_id)
        .fetch_one(&_m)
        .await
        .unwrap();
    assert_eq!(status, "running");
    let lifecycle2: serde_json::Value =
        sqlx::query_scalar("SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_one(&_m)
            .await
            .unwrap();
    assert_eq!(lifecycle, lifecycle2);
    let _ = try_begin_selection_scan(&worker2, strategy_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn automatic_scan_does_not_touch_manual_strategy() {
    let (_m, worker, _) = boot().await;
    let app = connect(&std::env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let (user_auto, auto_id) = seed_gdsm_automatic_empty(&app, &_m).await;
    set_status(&app, user_auto, auto_id, true).await.unwrap();

    let user_manual: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'GdsmSelMan','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-sel-man-{}@example.com", Uuid::new_v4()))
    .fetch_one(&_m)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user_manual)
    .fetch_one(&_m)
    .await
    .unwrap();
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Manual;
    let manual_id = create_strategy(
        &app,
        user_manual,
        CreateGdsm {
            trading_account_id: account,
            name: "sel-db-manual".into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    let market = ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    };
    add_market(&app, user_manual, manual_id, market)
        .await
        .unwrap();
    set_status(&app, user_manual, manual_id, true)
        .await
        .unwrap();
    let manual_universe_before: i64 = sqlx::query_scalar(
        "SELECT jsonb_array_length(engine_state->'universe')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(manual_id)
    .fetch_one(&_m)
    .await
    .unwrap();

    let run = try_begin_selection_scan(&worker, auto_id, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .expect("auto strategy scan");
    finish_selection_scan(&worker, auto_id, run, "completed", json!({}), None, false)
        .await
        .unwrap();

    let manual_universe_after: i64 = sqlx::query_scalar(
        "SELECT jsonb_array_length(engine_state->'universe')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(manual_id)
    .fetch_one(&_m)
    .await
    .unwrap();
    assert_eq!(manual_universe_before, manual_universe_after);
    assert!(
        try_begin_selection_scan(&worker, manual_id, 60, SELECTION_SCAN_STALE_SECS)
            .await
            .unwrap()
            .is_none()
    );
}
