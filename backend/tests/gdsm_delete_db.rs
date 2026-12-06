//! GDSM paper strategy soft-delete (PostgreSQL).

mod test_support;

use std::env;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, delete_strategy, get_archived_strategy,
    list_archived_strategies, list_strategies, set_status, CreateGdsm, EngineState, Inventory,
    Leg, ListedMarket, OrderStatus, Persisted, QuoteMode, RestingOrder, SimMode,
};
use rust_decimal::Decimal;
use test_support::assert_all_test_database_urls;
use uuid::Uuid;

async fn cleanup_strategy(migration: &sqlx::PgPool, strategy_id: Uuid) {
    sqlx::query("DELETE FROM gdsm_journal WHERE strategy_id = $1")
        .bind(strategy_id)
        .execute(migration)
        .await
        .ok();
    let row: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT user_id, trading_account_id FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_optional(migration)
            .await
            .ok()
            .flatten();
    sqlx::query("DELETE FROM gdsm_strategies WHERE id = $1")
        .bind(strategy_id)
        .execute(migration)
        .await
        .ok();
    if let Some((user, account)) = row {
        sqlx::query("DELETE FROM trading_accounts WHERE id = $1")
            .bind(account)
            .execute(migration)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(migration)
            .await
            .ok();
    }
}

async fn seed_paper(
    app: &sqlx::PgPool,
    migration: &sqlx::PgPool,
    running: bool,
) -> (Uuid, Uuid, String) {
    let tag = Uuid::new_v4();
    let email = format!("gdsm-del-{tag}@example.com");
    let name = format!("gdsm-del-{tag}");
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Del','x','user','active',now()) RETURNING id",
    )
    .bind(&email)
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
    let id = create_strategy(
        app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: name.clone(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: None,
        },
    )
    .await
    .unwrap();
    if running {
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
        add_market(app, user, id, market).await.unwrap();
        set_status(app, user, id, true).await.unwrap();
    }
    (user, id, name)
}

async fn boot() -> (sqlx::PgPool, sqlx::PgPool) {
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
    let app = connect(&env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    (app, migration)
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_stopped_paper_strategy() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, false).await;
    delete_strategy(&app, user, id).await.unwrap();
    let rows = list_strategies(&app, user).await.unwrap();
    assert!(!rows.iter().any(|r| r.id == id));
    let deleted_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert!(deleted_at.is_some());
    delete_strategy(&app, user, id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_running_releases_reserved_capital() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, true).await;
    let mut engine = EngineState::new(Decimal::from(10_000));
    let now = Utc::now().timestamp();
    let snap = rich_snap(now);
    engine.orders.push(RestingOrder {
        id: "ord-y".into(),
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
    engine.capital.reserved = Decimal::ONE;
    engine.capital.available = Decimal::from(9_999);
    let persisted = Persisted {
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
            closed: snap.closed,
        }],
    };
    let raw = serde_json::to_value(&persisted).unwrap();
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2, reserved_cash_usd = 1, available_cash_usd = 9999 WHERE id = $1")
        .bind(id)
        .bind(raw)
        .execute(&migration)
        .await
        .unwrap();

    delete_strategy(&app, user, id).await.unwrap();
    let (status, reserved, available): (String, Decimal, Decimal) = sqlx::query_as(
        "SELECT status, reserved_cash_usd, available_cash_usd FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(status, "stopped");
    assert_eq!(reserved, Decimal::ZERO);
    assert_eq!(available, Decimal::from(10_000));
    let journal: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM gdsm_journal WHERE strategy_id = $1 AND kind = 'deleted'",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(journal, 1);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_forbidden_for_wallet_account() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, false).await;
    let wallet: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (
            user_id, name, signature_type, signer_address, funder_address,
            operating_mode, account_type, status)
         VALUES ($1,'Live','eoa','0x0000000000000000000000000000000000000001',
                 '0x0000000000000000000000000000000000000001','live_trading','wallet','connected')
         RETURNING id",
    )
    .bind(user)
    .fetch_one(&migration)
    .await
    .unwrap();
    sqlx::query("UPDATE gdsm_strategies SET trading_account_id = $2 WHERE id = $1")
        .bind(id)
        .bind(wallet)
        .execute(&migration)
        .await
        .unwrap();
    let err = delete_strategy(&app, user, id).await.unwrap_err();
    assert!(err.contains("only paper"));
    cleanup_strategy(&migration, id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_other_user_not_found() {
    let (app, migration) = boot().await;
    let (_user, id, _name) = seed_paper(&app, &migration, false).await;
    let other_email = format!("gdsm-del-other2-{}@example.com", Uuid::new_v4());
    let other: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'O','x','user','active',now()) RETURNING id",
    )
    .bind(&other_email)
    .fetch_one(&migration)
    .await
    .unwrap();
    let err = delete_strategy(&app, other, id).await.unwrap_err();
    assert!(err.contains("not found"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn no_tick_after_delete() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, true).await;
    delete_strategy(&app, user, id).await.unwrap();
    let snap = rich_snap(Utc::now().timestamp());
    let ts = snap.book_ts;
    let err = apply_snaps(&app, Some(user), "user", id, &[snap], ts)
        .await
        .unwrap_err();
    assert!(err.contains("not found") || err.contains("not running"));
    let running: Vec<Uuid> = sqlx::query_scalar(pommarket::gdsm::running_ids_sql())
        .fetch_all(&migration)
        .await
        .unwrap();
    assert!(!running.contains(&id));
}

fn engine_with_yes_inventory() -> Persisted {
    let mut engine = EngineState::new(Decimal::from(10_000));
    engine.capital.invested = Decimal::from(5);
    engine.capital.available = Decimal::from(9_995);
    engine
        .markets
        .insert("c-inv".into(), Inventory::new("c-inv", "eg", "inv"));
    engine.markets.get_mut("c-inv").unwrap().yes_shares = Decimal::from(10);
    engine.markets.get_mut("c-inv").unwrap().yes_cost = Decimal::from(5);
    Persisted {
        engine,
        universe: vec![],
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_preserves_invested_and_inventory() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, false).await;
    let persisted = engine_with_yes_inventory();
    let invested = persisted.engine.capital.invested;
    let yes_shares = persisted.engine.markets.get("c-inv").unwrap().yes_shares;
    let raw = serde_json::to_value(&persisted).unwrap();
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state = $2, invested_capital_usd = 5, available_cash_usd = 9995 WHERE id = $1",
    )
    .bind(id)
    .bind(raw)
    .execute(&migration)
    .await
    .unwrap();
    delete_strategy(&app, user, id).await.unwrap();
    let deleted_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert!(deleted_at.is_some());
    let (invested_db, engine_raw): (Decimal, serde_json::Value) = sqlx::query_as(
        "SELECT invested_capital_usd, engine_state FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(invested_db, invested);
    let loaded: Persisted = serde_json::from_value(engine_raw).unwrap();
    assert_eq!(
        loaded.engine.markets.get("c-inv").unwrap().yes_shares,
        yes_shares
    );
    let archived = list_archived_strategies(&app, user).await.unwrap();
    assert!(archived.iter().any(|r| r.id == id));
    let detail = get_archived_strategy(&app, user, id).await.unwrap();
    assert_eq!(detail.get("archived").and_then(|v| v.as_bool()), Some(true));
    cleanup_strategy(&migration, id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_allowed_with_only_open_orders_no_inventory() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, true).await;
    delete_strategy(&app, user, id).await.unwrap();
    let reserved: Decimal =
        sqlx::query_scalar("SELECT reserved_cash_usd FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert_eq!(reserved, Decimal::ZERO);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_races_apply_snaps() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, true).await;
    let snap = rich_snap(Utc::now().timestamp());
    let ts = snap.book_ts;
    let app2 = app.clone();
    let (del, tick) = tokio::join!(
        delete_strategy(&app, user, id),
        apply_snaps(&app2, None, "worker", id, std::slice::from_ref(&snap), ts),
    );
    let _ = tick;
    del.unwrap();
    let row: (String, Option<chrono::DateTime<Utc>>, Decimal) = sqlx::query_as(
        "SELECT status, deleted_at, reserved_cash_usd FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert!(row.1.is_some());
    assert_eq!(row.0, "stopped");
    assert_eq!(row.2, Decimal::ZERO);
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM gdsm_strategies g,
         jsonb_array_elements(g.engine_state->'engine'->'orders') o
         WHERE g.id = $1 AND o->>'status' IN ('open','partial','cancel_pending')",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(live, 0);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn delete_preserves_paired_and_no_only_inventory() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, false).await;
    let mut engine = EngineState::new(Decimal::from(10_000));
    engine.capital.invested = Decimal::from(12);
    engine.capital.available = Decimal::from(9_988);
    engine
        .markets
        .insert("c-pair".into(), Inventory::new("c-pair", "eg", "pair"));
    let m = engine.markets.get_mut("c-pair").unwrap();
    m.yes_shares = Decimal::from(5);
    m.no_shares = Decimal::from(5);
    m.yes_cost = Decimal::from(3);
    m.no_cost = Decimal::from(2);
    engine
        .markets
        .insert("c-no".into(), Inventory::new("c-no", "eg", "no leg"));
    engine.markets.get_mut("c-no").unwrap().no_shares = Decimal::from(7);
    engine.markets.get_mut("c-no").unwrap().no_cost = Decimal::from(7);
    let raw = serde_json::to_value(Persisted {
        engine,
        universe: vec![],
    })
    .unwrap();
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state = $2, invested_capital_usd = 12, available_cash_usd = 9988 WHERE id = $1",
    )
    .bind(id)
    .bind(raw)
    .execute(&migration)
    .await
    .unwrap();
    delete_strategy(&app, user, id).await.unwrap();
    let engine_raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    let loaded: Persisted = serde_json::from_value(engine_raw).unwrap();
    assert_eq!(loaded.engine.capital.invested, Decimal::from(12));
    assert_eq!(
        loaded.engine.markets.get("c-pair").unwrap().yes_shares,
        Decimal::from(5)
    );
    assert_eq!(
        loaded.engine.markets.get("c-no").unwrap().no_shares,
        Decimal::from(7)
    );
    cleanup_strategy(&migration, id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn archived_strategy_cannot_start() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, true).await;
    delete_strategy(&app, user, id).await.unwrap();
    let err = set_status(&app, user, id, true).await.unwrap_err();
    assert!(err.contains("not found"));
    cleanup_strategy(&migration, id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn concurrent_double_delete_is_idempotent() {
    let (app, migration) = boot().await;
    let (user, id, _name) = seed_paper(&app, &migration, false).await;
    let app2 = app.clone();
    let (a, b) = tokio::join!(
        delete_strategy(&app, user, id),
        delete_strategy(&app2, user, id),
    );
    match (&a, &b) {
        (Ok(_), Ok(_)) => {}
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => {
            assert!(e.contains("already in progress"));
        }
        (Err(e1), Err(e2)) => {
            assert!(e1.contains("already in progress") || e2.contains("already in progress"));
        }
    }
    let deleted_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert!(deleted_at.is_some());
}
