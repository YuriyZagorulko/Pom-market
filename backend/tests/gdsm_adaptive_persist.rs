//! The exit decision of a held position persisted through `apply_snaps` / `save_locked`, on
//! `pommarket_test` only. (The file keeps its name; the adaptive-unpaired mode it used to
//! cover was removed with the merge-first strategy.)

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, set_status, CreateGdsm, Inventory, InventoryPhase,
    ListedMarket, MarketSnap, Persisted, QuoteMode, SimMode,
};
use rust_decimal::Decimal;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

use pommarket::gdsm::fixtures::{book, rich_snap};

fn hold_snap(now: i64, template: &MarketSnap) -> MarketSnap {
    let mut snap = template.clone();
    snap.yes = book("0.55", "200", "0.61", "200");
    snap.no = book("0.64", "200", "0.70", "200");
    snap.trades.clear();
    snap.book_ts = now;
    snap.data_ok = true;
    snap.jump = Decimal::ZERO;
    snap.volatility = Decimal::new(1, 2);
    snap.end_ts = now + 60 * 86_400;
    snap.liquidity_usd = Decimal::from(5000);
    snap
}

#[tokio::test]
async fn the_exit_decision_round_trips_through_save_locked() {
    let urls = local_pommarket_test_urls();
    assert!(
        urls.migration.contains("/pommarket_test"),
        "refusing persistence test outside pommarket_test"
    );
    assert!(!urls.migration.contains("pommarket_freshness"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    let app = connect(&urls.app).await.unwrap();

    let tag = Uuid::new_v4();
    let email = format!("gdsm-adapt-{tag}@example.com");
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Adapt','x','user','active',now()) RETURNING id",
    )
    .bind(&email)
    .fetch_one(&migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(&migration)
    .await
    .unwrap();
    let cfg = pommarket::gdsm::paper_10k();
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("adapt-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();

    let now = Utc::now().timestamp();
    let snap = hold_snap(now, &rich_snap(now));
    add_market(
        &app,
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
    set_status(&app, user, id, true).await.unwrap();

    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    let mut persisted: Persisted = serde_json::from_value(raw).unwrap();
    let mut inv = Inventory::new(&snap.condition_id, &snap.event_group, &snap.title);
    inv.yes_shares = Decimal::from(100);
    inv.yes_cost = Decimal::from(50);
    inv.first_fill_ts = Some(now - 86_400);
    inv.unpaired_since = Some(now - 86_400);
    inv.last_fill_ts = Some(now - 86_400);
    inv.phase = InventoryPhase::SecondLegCompletion;
    persisted
        .engine
        .markets
        .insert(snap.condition_id.clone(), inv);
    persisted.engine.capital.invested = Decimal::from(50);
    persisted.engine.capital.available = Decimal::from(9950);
    let seeded = serde_json::to_value(&persisted).unwrap();
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(&seeded)
        .execute(&migration)
        .await
        .unwrap();

    let report = apply_snaps(&app, Some(user), "user", id, &[snap.clone()], now)
        .await
        .unwrap();
    // 100 YES at 0.50: the ask (0.61) clears the profit floor and the second leg (NO bid
    // 0.64) is far above its cap, so the decision is SELL and one post-only ask is placed.
    assert_eq!(report.placed.len(), 1, "{:?}", report.placed);

    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    let loaded: Persisted = serde_json::from_value(stored).unwrap();
    let action = |p: &Persisted| {
        p.engine.markets[&snap.condition_id]
            .hybrid
            .as_ref()
            .and_then(|h| h.decision.as_ref())
            .map(|d| d.action.as_str())
    };
    let live_asks = |p: &Persisted| {
        p.engine
            .orders
            .iter()
            .filter(|o| o.live())
            .map(|o| (o.side, o.leg, o.limit, o.remaining()))
            .collect::<Vec<_>>()
    };
    assert_eq!(action(&loaded), Some("sell"));
    assert_eq!(
        live_asks(&loaded),
        vec![(
            pommarket::gdsm::OrderSide::Sell,
            pommarket::gdsm::Leg::Yes,
            Decimal::new(61, 2),
            Decimal::from(100)
        )]
    );
    assert_eq!(
        loaded.engine.markets[&snap.condition_id].yes_shares,
        Decimal::from(100)
    );
    assert_eq!(loaded.engine.capital.available, Decimal::from(9950));
    assert_eq!(loaded.engine.capital.reserved, Decimal::ZERO);
    assert_eq!(loaded.engine.capital.invested, Decimal::from(50));
    assert!(loaded.engine.capital.identity_ok());

    let again = hold_snap(now + 30, &snap);
    let second = apply_snaps(&app, Some(user), "user", id, &[again], now + 30)
        .await
        .unwrap();
    assert!(second.placed.is_empty(), "{:?}", second.placed);
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    let loaded: Persisted = serde_json::from_value(stored).unwrap();
    // The same book again: the decision and its ask are kept, nothing is placed twice.
    assert_eq!(action(&loaded), Some("sell"));
    assert_eq!(live_asks(&loaded).len(), 1);
    assert_eq!(loaded.engine.capital.reserved, Decimal::ZERO);
    assert!(loaded.engine.capital.identity_ok());

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&migration)
        .await
        .unwrap();
}
