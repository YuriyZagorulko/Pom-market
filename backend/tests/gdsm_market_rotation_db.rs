//! Market rotation (F3) store paths on PostgreSQL: drain, guarded removal, position guard,
//! and persistence of the rotation state next to the other lifecycle fields.

mod test_support;

use std::env;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::rotation::{MarketRotationConfig, RotationEvent};
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, load_rotation_state, paper_10k,
    remove_rotated_market_worker, save_rotation_state, set_rotation_drain_worker, set_status,
    CreateGdsm, ListedMarket, OrderSide, Persisted, QuoteMode, SimMode,
};
use rust_decimal::Decimal;
use test_support::assert_all_test_database_urls;
use uuid::Uuid;

async fn boot() -> (sqlx::PgPool, sqlx::PgPool, sqlx::PgPool) {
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
    let worker = connect(&env::var("WORKER_DATABASE_URL").unwrap())
        .await
        .unwrap();
    (migration, app, worker)
}

async fn seed(app: &sqlx::PgPool, migration: &sqlx::PgPool, now: i64) -> (Uuid, Uuid, String) {
    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Rot','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-rot-{tag}@example.com"))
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
    let mut cfg = paper_10k();
    cfg.fee_bps = 0;
    cfg.market_rotation = MarketRotationConfig::recommended();
    let id = create_strategy(
        app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("gdsm-rot-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    let snap = rich_snap(now);
    add_market(
        app,
        user,
        id,
        ListedMarket {
            condition_id: snap.condition_id.clone(),
            event_group: snap.event_group.clone(),
            title: snap.title.clone(),
            yes_token: snap.yes_token.clone(),
            no_token: snap.no_token.clone(),
            end_ts: snap.end_ts,
            tags: snap.tags.clone(),
            neg_risk: snap.neg_risk,
            closed: snap.closed,
        },
    )
    .await
    .unwrap();
    set_status(app, user, id, true).await.unwrap();
    (user, id, snap.condition_id)
}

async fn load(migration: &sqlx::PgPool, id: Uuid) -> Persisted {
    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(migration)
            .await
            .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn tick(app: &sqlx::PgPool, user: Uuid, id: Uuid, at: i64) {
    apply_snaps(app, Some(user), "user", id, &[rich_snap(at)], at)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_drained_market_is_removed_only_after_its_bid_is_cancelled_through_the_grace() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, cid) = seed(&app, &migration, now).await;
    tick(&app, user, id, now).await;
    let p = load(&migration, id).await;
    assert!(
        p.engine
            .orders
            .iter()
            .any(|o| o.live() && o.side == OrderSide::Buy),
        "fixture places a first leg"
    );

    set_rotation_drain_worker(&worker, id, &cid, Some(now))
        .await
        .unwrap();
    let err = remove_rotated_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(err.contains("order_live"), "{err}");

    // Next tick: the drain schedules the cancel; inside delay + late-print grace it stays live.
    tick(&app, user, id, now + 5).await;
    tick(&app, user, id, now + 60).await;
    let p = load(&migration, id).await;
    assert!(
        p.engine.orders.iter().any(|o| o.live()),
        "still in its grace"
    );
    assert!(remove_rotated_market_worker(&worker, id, &cid)
        .await
        .is_err());

    // After the grace the order is final, no new first leg was placed, and removal succeeds.
    let after = now + 5 + 2 + paper_10k().late_print_grace_secs + 5;
    tick(&app, user, id, after).await;
    let p = load(&migration, id).await;
    assert!(!p.engine.orders.iter().any(|o| o.live()), "drained");
    assert!(p.engine.capital.identity_ok());
    assert_eq!(p.engine.capital.reserved, Decimal::ZERO);
    remove_rotated_market_worker(&worker, id, &cid)
        .await
        .unwrap();
    let p = load(&migration, id).await;
    assert!(p.universe.is_empty());
    assert!(p.engine.rotation_draining.is_empty());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_market_with_a_position_cannot_be_drained_and_a_draining_one_is_not_removed() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (_user, id, cid) = seed(&app, &migration, now).await;
    // Give the market a held YES leg (an unpaired position), keeping the cash identity.
    let mut p = load(&migration, id).await;
    let mut inv = pommarket::gdsm::Inventory::new(&cid, "g", "t");
    inv.yes_shares = Decimal::from(10);
    inv.yes_cost = Decimal::from(4);
    p.engine.markets.insert(cid.clone(), inv);
    p.engine.capital.available -= Decimal::from(4);
    p.engine.capital.invested += Decimal::from(4);
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(&p).unwrap())
        .execute(&migration)
        .await
        .unwrap();
    let err = set_rotation_drain_worker(&worker, id, &cid, Some(now))
        .await
        .unwrap_err();
    assert!(err.contains("position"), "{err}");

    // Even if a drain flag were present, removal refuses while the position exists.
    p.engine.rotation_draining.insert(cid.clone(), now);
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(&p).unwrap())
        .execute(&migration)
        .await
        .unwrap();
    let err = remove_rotated_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(err.contains("position_open"), "{err}");
    assert_eq!(
        load(&migration, id).await.universe.len(),
        1,
        "position stays tracked"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn rotation_state_survives_a_restart_and_keeps_other_lifecycle_fields() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (_user, id, cid) = seed(&app, &migration, now).await;
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = selection_lifecycle || '{\"initial_three_complete\": true}'::jsonb WHERE id = $1",
    )
    .bind(id)
    .execute(&migration)
    .await
    .unwrap();
    let mut state = load_rotation_state(&worker, id).await.unwrap();
    state.note_admitted(&cid, now);
    state.cooldown_until.insert("old".into(), now + 3600);
    state.push_event(RotationEvent {
        at: now,
        condition_id: cid.clone(),
        action: "refused".into(),
        reason: "tenure_below_min".into(),
        old_metrics: None,
        candidate: None,
        candidate_metrics: None,
    });
    save_rotation_state(&worker, id, &state).await.unwrap();
    // A fresh connection (a restarted worker) reads the same state back.
    let fresh = connect(&env::var("WORKER_DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert_eq!(load_rotation_state(&fresh, id).await.unwrap(), state);
    let three: bool = sqlx::query_scalar(
        "SELECT (selection_lifecycle->>'initial_three_complete')::boolean FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert!(three, "other lifecycle fields untouched");
}
