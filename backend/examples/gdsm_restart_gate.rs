//! Seed and inspect one paper strategy on `pommarket_gdsm_restart` only.
//! The isolated worker process is what ticks this row. This binary does not tick.

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::{
    add_market, create_strategy, set_status, CreateGdsm, Inventory, InventoryPhase, Leg,
    ListedMarket, OrderSide, OrderStatus, Persisted, QuoteMode, RestingOrder, SimMode,
};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::Value;
use std::env;
use uuid::Uuid;

const DB_NAME: &str = "pommarket_gdsm_closure";
const EMAIL: &str = "gdsm-restart-gate@example.com";
const CONDITION: &str = "cond-restart-gate";

#[derive(Serialize)]
struct OrderView {
    id: String,
    side: String,
    leg: String,
    limit: String,
    original: String,
    filled: String,
    status: String,
    reserved: String,
    live: bool,
}

#[derive(Serialize)]
struct Dump {
    strategy_id: Uuid,
    status: String,
    decision: Option<String>,
    reason: Option<String>,
    pair_cost: Option<String>,
    pair_profit: Option<String>,
    phase: String,
    yes_shares: String,
    no_shares: String,
    bankroll: String,
    available: String,
    reserved: String,
    invested: String,
    realized: String,
    identity_ok: bool,
    live_orders: usize,
    orders: Vec<OrderView>,
    seq: u64,
    regime: String,
    last_yes_mid: Option<String>,
}

#[tokio::main]
async fn main() {
    let cmd = env::args().nth(1).unwrap_or_else(|| "dump".into());
    let migration_url = env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    let app_url = env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL");
    refuse_unless_isolated(&migration_url);
    refuse_unless_isolated(&app_url);
    migrate(&migration_url)
        .await
        .expect("migrate disposable database");
    let migration = connect(&migration_url).await.unwrap();
    let app = connect(&app_url).await.unwrap();
    let current: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(current, DB_NAME, "connected to {current}");

    match cmd.as_str() {
        "init" => {
            reset_user(&migration).await;
            let id = insert_strategy(&migration, &app).await;
            println!("{id}");
        }
        "dump" => {
            let id = strategy_id(&migration).await;
            println!(
                "{}",
                serde_json::to_string(&dump(&migration, id).await).unwrap()
            );
        }
        "clear-mid" => {
            let id = strategy_id(&migration).await;
            let mut persisted = load(&migration, id).await;
            persisted.engine.last_yes_mid.clear();
            save(&migration, id, &persisted).await;
        }
        "reset-hold" => {
            let id = strategy_id(&migration).await;
            let mut persisted = load(&migration, id).await;
            install_base(&mut persisted);
            save(&migration, id, &persisted).await;
        }
        "seed-bid" => {
            let id = strategy_id(&migration).await;
            let mut persisted = load(&migration, id).await;
            install_base(&mut persisted);
            persisted.engine.orders.push(RestingOrder {
                id: "bid-kept".into(),
                condition_id: CONDITION.into(),
                leg: Leg::No,
                side: OrderSide::Buy,
                limit: dec("0.40"),
                original_shares: dec("10"),
                reserved_usd: dec("4"),
                status: OrderStatus::Open,
                placed_ts: Utc::now().timestamp() - 30,
                post_only: true,
                ..Default::default()
            });
            persisted.engine.capital.reserved = dec("4");
            persisted.engine.capital.available = dec("9946");
            save(&migration, id, &persisted).await;
        }
        "seed-partial" => {
            let id = strategy_id(&migration).await;
            let mut persisted = load(&migration, id).await;
            install_base(&mut persisted);
            let now = Utc::now().timestamp();
            persisted.engine.orders.push(RestingOrder {
                id: "sell-partial".into(),
                condition_id: CONDITION.into(),
                leg: Leg::Yes,
                side: OrderSide::Sell,
                limit: dec("0.71"),
                original_shares: dec("100"),
                filled_shares: dec("40"),
                reserved_usd: Decimal::ZERO,
                status: OrderStatus::Partial,
                placed_ts: now - 30,
                post_only: true,
                filled_notional: dec("28.8"),
                ..Default::default()
            });
            let inv = persisted.engine.markets.get_mut(CONDITION).unwrap();
            inv.yes_shares = dec("60");
            inv.yes_cost = dec("30");
            persisted.engine.capital.available = dec("9978.80");
            persisted.engine.capital.invested = dec("30");
            persisted.engine.capital.realized = dec("8.80");
            persisted.engine.capital.reserved = Decimal::ZERO;
            save(&migration, id, &persisted).await;
        }
        other => panic!("unknown command {other}"),
    }
}

fn refuse_unless_isolated(url: &str) {
    assert!(
        url.contains(&format!("/{DB_NAME}")) && !url.contains("pommarket_freshness"),
        "refusing database url that is not {DB_NAME}"
    );
}

fn dec(raw: &str) -> Decimal {
    Decimal::from_str_exact(raw).unwrap()
}

async fn reset_user(migration: &sqlx::PgPool) {
    sqlx::query("DELETE FROM users WHERE email = $1")
        .bind(EMAIL)
        .execute(migration)
        .await
        .unwrap();
}

async fn insert_strategy(migration: &sqlx::PgPool, app: &sqlx::PgPool) -> Uuid {
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Restart gate','x','user','active',now()) RETURNING id",
    )
    .bind(EMAIL)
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
    let mut cfg = pommarket::gdsm::paper_10k();
    cfg.adaptive_unpaired = true;
    let id = create_strategy(
        app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: "gdsm-restart-gate".into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    let now = Utc::now().timestamp();
    add_market(
        app,
        user,
        id,
        ListedMarket {
            condition_id: CONDITION.into(),
            event_group: "restart-gate".into(),
            title: "Restart gate fixture".into(),
            yes_token: "yes-restart-gate".into(),
            no_token: "no-restart-gate".into(),
            end_ts: now + 10 * 86_400,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        },
    )
    .await
    .unwrap();
    let mut persisted = load(migration, id).await;
    install_base(&mut persisted);
    save(migration, id, &persisted).await;
    set_status(app, user, id, true).await.unwrap();
    id
}

fn install_base(persisted: &mut Persisted) {
    let now = Utc::now().timestamp();
    let mut inv = Inventory::new(CONDITION, "restart-gate", "Restart gate fixture");
    inv.yes_shares = Decimal::from(100);
    inv.yes_cost = Decimal::from(50);
    inv.first_fill_ts = Some(now - 20 * 86_400);
    inv.unpaired_since = Some(now - 20 * 86_400);
    inv.last_fill_ts = Some(now - 20 * 86_400);
    inv.phase = InventoryPhase::SecondLegCompletion;
    persisted.engine.markets.insert(CONDITION.into(), inv);
    persisted.engine.orders.clear();
    persisted.engine.fills.clear();
    persisted.engine.fill_keys.clear();
    persisted.engine.last_yes_mid.clear();
    persisted.engine.capital.bankroll = Decimal::from(10_000);
    persisted.engine.capital.available = dec("9950");
    persisted.engine.capital.reserved = Decimal::ZERO;
    persisted.engine.capital.invested = Decimal::from(50);
    persisted.engine.capital.realized = Decimal::ZERO;
    assert!(persisted.engine.capital.identity_ok());
}

async fn strategy_id(migration: &sqlx::PgPool) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM gdsm_strategies WHERE name = 'gdsm-restart-gate' AND deleted_at IS NULL",
    )
    .fetch_one(migration)
    .await
    .unwrap()
}

async fn load(migration: &sqlx::PgPool, id: Uuid) -> Persisted {
    let raw: Value = sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(migration)
        .await
        .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn save(migration: &sqlx::PgPool, id: Uuid, persisted: &Persisted) {
    let cap = &persisted.engine.capital;
    assert!(cap.identity_ok());
    let state = serde_json::to_value(persisted).unwrap();
    sqlx::query(
        "UPDATE gdsm_strategies SET
            available_cash_usd = $2,
            reserved_cash_usd = $3,
            invested_capital_usd = $4,
            realized_pnl_usd = $5,
            engine_state = $6,
            updated_at = now()
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(cap.available)
    .bind(cap.reserved)
    .bind(cap.invested)
    .bind(cap.realized)
    .bind(state)
    .execute(migration)
    .await
    .unwrap();
}

async fn dump(migration: &sqlx::PgPool, id: Uuid) -> Dump {
    let status: String = sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(migration)
        .await
        .unwrap();
    let persisted = load(migration, id).await;
    let inv = &persisted.engine.markets[CONDITION];
    let orders = persisted
        .engine
        .orders
        .iter()
        .map(|o| OrderView {
            id: o.id.clone(),
            side: format!("{:?}", o.side),
            leg: format!("{:?}", o.leg),
            limit: o.limit.normalize().to_string(),
            original: o.original_shares.normalize().to_string(),
            filled: o.filled_shares.normalize().to_string(),
            status: format!("{:?}", o.status),
            reserved: o.reserved_usd.normalize().to_string(),
            live: o.live(),
        })
        .collect::<Vec<_>>();
    Dump {
        strategy_id: id,
        status,
        decision: inv.last_residual.as_ref().map(|e| e.decision.clone()),
        reason: inv
            .last_residual
            .as_ref()
            .map(|e| e.rejection_reason.clone()),
        pair_cost: inv
            .last_residual
            .as_ref()
            .and_then(|e| e.estimated_pair_cost)
            .map(|v| v.normalize().to_string()),
        pair_profit: inv
            .last_residual
            .as_ref()
            .and_then(|e| e.expected_pair_profit)
            .map(|v| v.normalize().to_string()),
        phase: format!("{:?}", inv.phase),
        yes_shares: inv.yes_shares.normalize().to_string(),
        no_shares: inv.no_shares.normalize().to_string(),
        bankroll: persisted.engine.capital.bankroll.normalize().to_string(),
        available: persisted.engine.capital.available.normalize().to_string(),
        reserved: persisted.engine.capital.reserved.normalize().to_string(),
        invested: persisted.engine.capital.invested.normalize().to_string(),
        realized: persisted.engine.capital.realized.normalize().to_string(),
        identity_ok: persisted.engine.capital.identity_ok(),
        live_orders: orders.iter().filter(|o| o.live).count(),
        orders,
        seq: persisted.engine.seq,
        regime: format!("{:?}", persisted.engine.regime),
        last_yes_mid: persisted
            .engine
            .last_yes_mid
            .get(CONDITION)
            .map(|v| v.normalize().to_string()),
    }
}
