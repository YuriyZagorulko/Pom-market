//! Idle-slot release on PostgreSQL (2026-12-12, `gdsm::slots`): an empty universe entry past
//! its idle grace is removed under the row lock; one with a live order, shares (dust included)
//! or a recent admission is kept; a second release of the same market changes nothing; the
//! engine's accounting (capital, inventory, fills, merges) is identical before and after.

mod test_support;

use std::env;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::slots::{occupies_slot, IDLE_SLOT_RELEASE_SECS};
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, paper_strategy_defaults, remove_idle_market_worker,
    set_status, CreateGdsm, Inventory, ListedMarket, Persisted, QuoteMode, SimMode,
};
use rust_decimal::Decimal;
use std::str::FromStr;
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

fn listed(cid: &str, now: i64) -> ListedMarket {
    let snap = rich_snap(now);
    ListedMarket {
        condition_id: cid.into(),
        event_group: format!("{}-{cid}", snap.event_group),
        title: format!("slot fixture {cid}"),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: false,
        closed: false,
    }
}

/// A running automatic strategy (Default profile) with three markets: `idle`, `dust`, `busy`.
async fn seed(app: &sqlx::PgPool, migration: &sqlx::PgPool, now: i64) -> (Uuid, Uuid) {
    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Slots','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-slots-{tag}@example.com"))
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
            name: format!("gdsm-slots-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            // Slot accounting is the subject: the mechanics base of the entry engine places
            // the first leg whatever this fixture's tape says about its value.
            config: Some({
                let mut cfg = paper_strategy_defaults();
                cfg.maker_quoting = pommarket::gdsm::paper_10k().maker_quoting;
                cfg
            }),
        },
    )
    .await
    .unwrap();
    for cid in ["idle", "dust", "busy"] {
        add_market(app, user, id, listed(cid, now)).await.unwrap();
    }
    set_status(app, user, id, true).await.unwrap();
    (user, id)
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

async fn store_engine(migration: &sqlx::PgPool, id: Uuid, p: &Persisted) {
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(p).unwrap())
        .execute(migration)
        .await
        .unwrap();
}

fn universe_ids(p: &Persisted) -> Vec<String> {
    p.universe.iter().map(|m| m.condition_id.clone()).collect()
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn idle_entries_are_released_once_and_positions_and_orders_are_kept() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id) = seed(&app, &migration, now).await;

    // `busy` gets a real resting first leg from the engine.
    let mut snap = rich_snap(now);
    snap.condition_id = "busy".into();
    snap.yes_token = "busy-yes".into();
    snap.no_token = "busy-no".into();
    apply_snaps(&app, Some(user), "user", id, &[snap], now)
        .await
        .unwrap();

    // `dust` holds a 0.01 YES residual after a 100-share merge.
    let mut p = load(&migration, id).await;
    let mut inv = Inventory::new("dust", "g-dust", "dust");
    inv.yes_shares = Decimal::from_str("0.01").unwrap();
    inv.yes_cost = Decimal::from_str("0.0006").unwrap();
    inv.merged_shares = Decimal::from(100);
    p.engine.markets.insert("dust".into(), inv);
    p.engine.capital.available -= Decimal::from_str("0.0006").unwrap();
    p.engine.capital.invested += Decimal::from_str("0.0006").unwrap();
    store_engine(&migration, id, &p).await;
    let before = load(&migration, id).await;
    assert!(
        occupies_slot(&before.engine, "busy"),
        "busy has a live order"
    );
    assert!(!occupies_slot(&before.engine, "dust"), "dust takes no slot");
    assert!(!occupies_slot(&before.engine, "idle"));

    let admitted = Some(now);
    let later = now + IDLE_SLOT_RELEASE_SECS;

    // Inside the grace: nothing is released.
    let err = remove_idle_market_worker(&worker, id, "idle", admitted, later - 1)
        .await
        .unwrap_err();
    assert!(err.contains("not an idle empty entry"), "{err}");
    // A live order and a dust position are never released.
    for cid in ["busy", "dust"] {
        let err = remove_idle_market_worker(&worker, id, cid, admitted, later + 10_000)
            .await
            .unwrap_err();
        assert!(err.contains("not an idle empty entry"), "{cid}: {err}");
    }
    assert_eq!(
        universe_ids(&load(&migration, id).await),
        ["idle", "dust", "busy"]
    );

    // Past the grace: the empty entry goes, exactly once.
    remove_idle_market_worker(&worker, id, "idle", admitted, later)
        .await
        .unwrap();
    let after = load(&migration, id).await;
    assert_eq!(universe_ids(&after), ["dust", "busy"]);
    let again = remove_idle_market_worker(&worker, id, "idle", admitted, later + 1)
        .await
        .unwrap_err();
    assert!(again.contains("not on this strategy"), "{again}");
    assert_eq!(universe_ids(&load(&migration, id).await), ["dust", "busy"]);

    // Accounting is untouched by the release.
    assert_eq!(after.engine.capital, before.engine.capital);
    assert_eq!(after.engine.markets, before.engine.markets);
    assert_eq!(after.engine.orders, before.engine.orders);
    assert_eq!(after.engine.fills, before.engine.fills);
    assert_eq!(after.engine.merges, before.engine.merges);
    assert!(after.engine.capital.identity_ok());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_manual_strategy_never_releases_its_markets() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id) = seed(&app, &migration, now).await;
    let mut cfg = paper_strategy_defaults();
    cfg.selection_mode = pommarket::gdsm::SelectionMode::Manual;
    sqlx::query("UPDATE gdsm_strategies SET config = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(&cfg).unwrap())
        .execute(&migration)
        .await
        .unwrap();
    let _ = user;
    let err = remove_idle_market_worker(
        &worker,
        id,
        "idle",
        Some(now),
        now + 10 * IDLE_SLOT_RELEASE_SECS,
    )
    .await
    .unwrap_err();
    assert!(err.contains("not automatic"), "{err}");
    assert_eq!(
        universe_ids(&load(&migration, id).await),
        ["idle", "dust", "busy"]
    );
}
