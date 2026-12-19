//! Closed / resolved market handling on PostgreSQL (2026-12-12): marking a market the venue
//! confirmed closed, withdrawing its resting order through delay + late-print grace, guarded
//! removal that frees the universe slot, and refusal when a position remains.

mod test_support;

use std::env;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::rotation::MarketRotationConfig;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, mark_market_closed_worker, paper_10k,
    record_market_resolution_worker, remove_closed_market_worker, set_status, CreateGdsm,
    Inventory, ListedMarket, OrderSide, OrderStatus, Persisted, QuoteMode, SimMode,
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
         VALUES ($1,'Closed','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-closed-{tag}@example.com"))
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
            name: format!("gdsm-closed-{tag}"),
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

/// A tick after the venue removed the book: no snapshot for the market.
async fn tick_without_book(app: &sqlx::PgPool, user: Uuid, id: Uuid, at: i64) {
    apply_snaps(app, Some(user), "user", id, &[], at)
        .await
        .unwrap();
}

async fn store_engine(migration: &sqlx::PgPool, id: Uuid, p: &Persisted) {
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(p).unwrap())
        .execute(migration)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_resolved_market_withdraws_its_bid_then_leaves_the_universe() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, cid) = seed(&app, &migration, now).await;
    tick(&app, user, id, now).await;
    let p = load(&migration, id).await;
    assert!(p
        .engine
        .orders
        .iter()
        .any(|o| o.live() && o.side == OrderSide::Buy));

    assert!(mark_market_closed_worker(&worker, id, &cid, now)
        .await
        .unwrap());
    assert!(
        !mark_market_closed_worker(&worker, id, &cid, now + 50)
            .await
            .unwrap(),
        "marking twice is a no-op"
    );
    let p = load(&migration, id).await;
    assert!(
        p.universe
            .iter()
            .find(|m| m.condition_id == cid)
            .unwrap()
            .closed
    );
    assert_eq!(p.engine.closed_markets.get(&cid), Some(&now));

    let err = remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(err.contains("order_live"), "{err}");

    // The book now 404s: the worker ticks with no snapshot; the engine schedules the cancel.
    tick_without_book(&app, user, id, now + 1).await;
    let p = load(&migration, id).await;
    assert!(p
        .engine
        .orders
        .iter()
        .all(|o| !o.live() || o.status == OrderStatus::CancelPending));
    assert!(
        remove_closed_market_worker(&worker, id, &cid)
            .await
            .is_err(),
        "grace still running"
    );

    let after = now + 1 + paper_10k().cancel_delay_secs + paper_10k().late_print_grace_secs + 5;
    tick_without_book(&app, user, id, after).await;
    let p = load(&migration, id).await;
    assert!(p.engine.orders.iter().all(|o| !o.live()));
    assert_eq!(p.engine.capital.reserved, Decimal::ZERO);
    assert!(p.engine.capital.identity_ok());
    let fills_before = p.engine.fills.len();

    remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap();
    let p = load(&migration, id).await;
    assert!(
        p.universe.iter().all(|m| m.condition_id != cid),
        "slot freed"
    );
    assert!(
        p.engine.closed_markets.contains_key(&cid),
        "closure record kept"
    );
    assert_eq!(p.engine.fills.len(), fills_before, "history kept");
    assert!(
        p.engine.orders.iter().any(|o| o.condition_id == cid),
        "order history kept"
    );
    let journal: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gdsm_journal WHERE strategy_id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert!(journal > 0, "journal kept");

    let again = remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(
        again.contains("not on this strategy"),
        "repeat removal is harmless: {again}"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_closed_market_with_a_position_is_kept_and_its_inventory_untouched() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, cid) = seed(&app, &migration, now).await;
    let mut p = load(&migration, id).await;
    let mut inv = Inventory::new(&cid, "g", "closed with position");
    inv.yes_shares = Decimal::from(120);
    inv.yes_cost = Decimal::from(30);
    p.engine.markets.insert(cid.clone(), inv);
    p.engine.capital.available -= Decimal::from(30);
    p.engine.capital.invested += Decimal::from(30);
    store_engine(&migration, id, &p).await;

    mark_market_closed_worker(&worker, id, &cid, now)
        .await
        .unwrap();
    tick_without_book(&app, user, id, now + 1).await;
    let err = remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(err.contains("position_open"), "{err}");
    let p = load(&migration, id).await;
    assert!(p.universe.iter().any(|m| m.condition_id == cid));
    let inv = &p.engine.markets[&cid];
    assert_eq!(inv.yes_shares, Decimal::from(120));
    assert_eq!(inv.yes_cost, Decimal::from(30));
    assert_eq!(p.engine.capital.invested, Decimal::from(30));
    assert!(p.engine.capital.identity_ok());
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn an_open_market_is_never_removed_by_the_closed_path() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (_user, id, cid) = seed(&app, &migration, now).await;
    let err = remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap_err();
    assert!(err.contains("not confirmed closed"), "{err}");
    let p = load(&migration, id).await;
    assert!(p.universe.iter().any(|m| m.condition_id == cid));
    let unknown = mark_market_closed_worker(&worker, id, "0xnot-in-universe", now).await;
    assert!(unknown.is_err(), "only universe markets are marked");
}

async fn ledger_columns(
    migration: &sqlx::PgPool,
    id: Uuid,
) -> (Decimal, Decimal, Decimal, Decimal) {
    sqlx::query_as(
        "SELECT available_cash_usd, reserved_cash_usd, invested_capital_usd, realized_pnl_usd FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(migration)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_resolved_losing_position_is_valued_at_zero_once_without_moving_cash() {
    use pommarket::gdsm::Leg;
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, cid) = seed(&app, &migration, now).await;
    let mut p = load(&migration, id).await;
    let mut inv = Inventory::new(&cid, "g", "resolved with a losing position");
    inv.yes_shares = Decimal::from(120);
    inv.yes_cost = Decimal::from(30);
    inv.merged_shares = Decimal::from(40);
    p.engine.markets.insert(cid.clone(), inv);
    p.engine.capital.available -= Decimal::from(30);
    p.engine.capital.invested += Decimal::from(30);
    store_engine(&migration, id, &p).await;

    let refused = record_market_resolution_worker(&worker, id, &cid, Leg::No, "test", now).await;
    assert!(
        refused.unwrap_err().contains("not confirmed closed"),
        "a resolution needs a confirmed close"
    );

    mark_market_closed_worker(&worker, id, &cid, now)
        .await
        .unwrap();
    tick_without_book(&app, user, id, now + 1).await;
    let ledger_before = ledger_columns(&migration, id).await;
    let capital_before = load(&migration, id).await.engine.capital;

    let rec = record_market_resolution_worker(&worker, id, &cid, Leg::No, "test", now + 2)
        .await
        .unwrap()
        .expect("first recognition is recorded");
    assert_eq!(rec.recognised.valuation_pnl, Decimal::from(-30));
    assert_eq!(rec.recognised.redemption_value, Decimal::ZERO);
    for i in 0..3 {
        let again =
            record_market_resolution_worker(&worker, id, &cid, Leg::Yes, "again", now + 3 + i)
                .await
                .unwrap();
        assert!(again.is_none(), "idempotent: no second recognition");
        tick_without_book(&app, user, id, now + 10 + i).await;
    }

    let p = load(&migration, id).await;
    assert_eq!(p.engine.resolved_markets[&cid].winner, Leg::No);
    assert_eq!(p.engine.resolved_markets[&cid].recognised_at, now + 2);
    let mark = &p.engine.marks[&cid];
    assert!(!mark.unavailable);
    assert_eq!(mark.mid_value, Some(Decimal::ZERO));
    assert_eq!(
        p.engine.capital, capital_before,
        "no cash moved, nothing realized"
    );
    assert!(p.engine.capital.identity_ok());
    assert_eq!(
        ledger_columns(&migration, id).await,
        ledger_before,
        "ledger columns unchanged"
    );
    let inv = &p.engine.markets[&cid];
    assert_eq!(inv.yes_shares, Decimal::from(120), "position kept");
    assert_eq!(inv.yes_cost, Decimal::from(30), "acquisition cost kept");
    assert_eq!(inv.merged_shares, Decimal::from(40), "merge history kept");
    assert!(
        p.universe.iter().any(|m| m.condition_id == cid),
        "kept in the universe while held"
    );
    let s = pommarket::gdsm::resolution::summary(&p.engine);
    assert_eq!(s.valuation_pnl, Decimal::from(-30), "recognised once");
    assert_eq!(
        pommarket::gdsm::resolution::valued_equity(&p.engine),
        p.engine.capital.equity() - Decimal::from(30)
    );
    assert!(remove_closed_market_worker(&worker, id, &cid)
        .await
        .unwrap_err()
        .contains("position_open"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn api_remove_racing_a_confirmed_fill_keeps_the_market_and_obligation() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, cid) = seed(&app, &migration, now).await;
    tick(&app, user, id, now).await;
    tick(&app, user, id, now + 1).await;
    let before = load(&migration, id).await;
    let order = before
        .engine
        .orders
        .iter()
        .find(|order| {
            order.condition_id == cid
                && order.status == OrderStatus::Open
                && order.side == OrderSide::Buy
        })
        .expect("resting buy before the removal race");
    let mut snap = rich_snap(now + 2);
    snap.trades = vec![pommarket::gdsm::Print {
        id: format!("remove-race-{id}"),
        leg: order.leg,
        price: order.limit - Decimal::new(1, 2),
        size: Decimal::ONE,
        ts: now + 2,
        aggressor: pommarket::gdsm::Aggressor::Sell,
    }];
    let snapshots = [snap];
    let (remove, fill) = tokio::join!(
        pommarket::gdsm::remove_market(&app, user, id, &cid),
        apply_snaps(&worker, None, "worker", id, &snapshots, now + 2),
    );
    assert!(
        remove.is_err(),
        "removal discarded a live order or filled inventory"
    );
    fill.expect("the competing fill must commit");
    let after = load(&migration, id).await;
    assert!(after
        .universe
        .iter()
        .any(|market| market.condition_id == cid));
    assert!(after.engine.capital.identity_ok());
    let fills: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_journal WHERE strategy_id=$1 AND kind='fill'",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(fills, 1);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn legacy_manual_and_worker_admission_share_the_200_market_cap() {
    let (migration, app, worker) = boot().await;
    let now = Utc::now().timestamp();
    let (user, id, _) = seed(&app, &migration, now).await;
    sqlx::query("UPDATE gdsm_strategies SET config=jsonb_set(config, '{max_concurrent_markets}', '0') WHERE id=$1")
        .bind(id)
        .execute(&migration)
        .await
        .unwrap();
    let template = load(&migration, id).await.universe.pop().unwrap();
    let market = |n: usize| ListedMarket {
        condition_id: format!("cap-fixture-{n}"),
        yes_token: format!("cap-yes-{n}"),
        no_token: format!("cap-no-{n}"),
        ..template.clone()
    };
    for n in 2..=200 {
        if n % 2 == 0 {
            add_market(&app, user, id, market(n)).await.unwrap();
        } else {
            pommarket::gdsm::add_market_worker(&worker, id, market(n), None)
                .await
                .unwrap();
        }
        if [100, 150, 200].contains(&n) {
            let state = load(&migration, id).await;
            assert_eq!(state.universe.len(), n);
            assert!(state.engine.capital.identity_ok());
        }
    }
    let api = add_market(&app, user, id, market(201)).await.unwrap_err();
    let worker = pommarket::gdsm::add_market_worker(&worker, id, market(201), None)
        .await
        .unwrap_err();
    assert!(api.contains("technical market cap"));
    assert!(worker.contains("technical market cap"));
    assert_eq!(load(&migration, id).await.universe.len(), 200);
}
