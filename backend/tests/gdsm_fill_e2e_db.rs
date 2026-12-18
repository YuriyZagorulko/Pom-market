//! End-to-end paper fill through the real store on `pommarket_test` only:
//! placement -> queue position -> a print that correctly does not fill -> an eligible
//! print -> fill -> journal + persisted state -> reload (restart) -> redelivery is a no-op.

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, capital_summary, create_strategy, load_engine_view, order_rows,
    set_status, Aggressor, CreateGdsm, Leg, ListedMarket, MarketSnap, Persisted, Print, QuoteMode,
    SimMode,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

fn frame(template: &MarketSnap, now: i64, trades: Vec<Print>) -> MarketSnap {
    let mut snap = template.clone();
    snap.trades = trades;
    snap.book_ts = now;
    snap.data_ok = true;
    snap.jump = Decimal::ZERO;
    snap
}

fn print(id: &str, price: Decimal, size: Decimal, ts: i64, aggressor: Aggressor) -> Print {
    Print {
        id: id.into(),
        leg: Leg::Yes,
        price,
        size,
        ts,
        aggressor,
    }
}

async fn load(pool: &PgPool, id: Uuid) -> Persisted {
    let raw: serde_json::Value = sqlx::query_scalar(
        "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn journal_fills(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM gdsm_journal WHERE strategy_id = $1 AND kind = 'fill'")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn placement_queue_fill_persist_and_recover_through_the_store() {
    let urls = local_pommarket_test_urls();
    assert!(urls.migration.contains("/pommarket_test"));
    assert!(!urls.migration.contains("pommarket_freshness"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    test_support::ensure_local_test_login_roles(&migration).await;
    let app = connect(&urls.app).await.unwrap();

    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'FillE2E','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-fill-e2e-{tag}@example.com"))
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
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("fill-e2e-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(pommarket::gdsm::paper_10k()),
        },
    )
    .await
    .unwrap();

    let t0 = Utc::now().timestamp();
    let template = frame(&rich_snap(t0), t0, vec![]);
    add_market(
        &app,
        user,
        id,
        ListedMarket {
            condition_id: template.condition_id.clone(),
            event_group: template.event_group.clone(),
            title: template.title.clone(),
            yes_token: template.yes_token.clone(),
            no_token: template.no_token.clone(),
            end_ts: template.end_ts,
            tags: template.tags.clone(),
            neg_risk: template.neg_risk,
            closed: template.closed,
        },
    )
    .await
    .unwrap();
    set_status(&app, user, id, true).await.unwrap();

    // 1. Placement. The bid joins behind the displayed best-bid size.
    let placed = apply_snaps(&app, Some(user), "user", id, &[template.clone()], t0)
        .await
        .unwrap();
    assert!(!placed.placed.is_empty(), "the active book is quoted");
    let state = load(&migration, id).await;
    let bid = state
        .engine
        .orders
        .iter()
        .find(|o| o.leg == Leg::Yes && o.live())
        .expect("a YES bid rests")
        .clone();
    let displayed = template.yes.best_bid().unwrap().size;
    assert_eq!(bid.placed_ts, t0);
    assert_eq!(bid.queue_ahead, Some(displayed));

    // 2. Prints that must not fill: same-second, buy-aggressor, and at our price but
    //    smaller than the queue ahead of us.
    let same_second = print(
        "e2e-same",
        bid.limit - Decimal::new(5, 2),
        Decimal::from(50),
        t0,
        Aggressor::Sell,
    );
    let lift = print(
        "e2e-lift",
        bid.limit,
        Decimal::from(5000),
        t0 + 1,
        Aggressor::Buy,
    );
    let small = print(
        "e2e-small",
        bid.limit,
        Decimal::from(300),
        t0 + 2,
        Aggressor::Sell,
    );
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[frame(
            &template,
            t0 + 3,
            vec![same_second.clone(), lift.clone(), small.clone()],
        )],
        t0 + 3,
    )
    .await
    .unwrap();
    assert!(
        r.new_fills.iter().all(|f| f.order_id != bid.id),
        "{:?}",
        r.new_fills
    );
    let state = load(&migration, id).await;
    let o = state.engine.orders.iter().find(|o| o.id == bid.id).unwrap();
    assert_eq!(o.filled_shares, Decimal::ZERO);
    assert_eq!(
        o.queue_ahead,
        Some((displayed - Decimal::from(300)).max(Decimal::ZERO))
    );
    assert_eq!(journal_fills(&migration, id).await, 0);

    // 3. An eligible print: clears the rest of the queue plus 7 shares.
    let rest = o.queue_ahead.unwrap();
    let eligible = print(
        "e2e-clear",
        bid.limit,
        rest + Decimal::from(7),
        t0 + 4,
        Aggressor::Sell,
    );
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[frame(
            &template,
            t0 + 5,
            vec![small.clone(), eligible.clone()],
        )],
        t0 + 5,
    )
    .await
    .unwrap();
    let fill = r
        .new_fills
        .iter()
        .find(|f| f.order_id == bid.id)
        .expect("the excess over the queue fills");
    let expected = Decimal::from(7).min(bid.original_shares);
    assert_eq!(fill.shares, expected);
    assert_eq!(fill.ts, t0 + 4);

    // 4. Persisted: order, inventory, journal, capital identity.
    let state = load(&migration, id).await;
    let o = state.engine.orders.iter().find(|o| o.id == bid.id).unwrap();
    assert_eq!(o.filled_shares, expected);
    assert_eq!(
        state.engine.markets[&template.condition_id].yes_shares,
        expected
    );
    assert!(state.engine.capital.identity_ok());
    let fills_after = journal_fills(&migration, id).await;
    assert!(fills_after >= 1);

    let (order_view, universe) = load_engine_view(&app, user, id).await.unwrap();
    assert_eq!(capital_summary(&order_view), capital_summary(&state.engine));
    assert_eq!(
        order_rows(&order_view, &universe, t0 + 5, &Default::default()),
        order_rows(&state.engine, &state.universe, t0 + 5, &Default::default())
    );
    assert!(order_view.fills.is_empty());
    assert!(load_engine_view(&app, Uuid::new_v4(), id).await.is_err());

    // The first event transaction converts the old row before matching. Exercise
    // that conversion here with an already partially filled resting bid.
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state=gdsm_archive_engine(id,user_id,engine_state,false)
         WHERE id=$1",
    )
    .bind(id)
    .execute(&migration)
    .await
    .unwrap();
    let hot: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id=$1")
            .bind(id)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert!(hot["engine"]["fills"].is_null());
    assert_eq!(hot["engine"]["fill_keys"], serde_json::json!([]));
    let cold_keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_engine_history WHERE strategy_id=$1 AND kind='fill_keys'",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(cold_keys as usize, state.engine.fill_keys.len());
    let restored = load(&migration, id).await;
    assert_eq!(restored.engine.fills, state.engine.fills);
    assert_eq!(restored.engine.fill_keys, state.engine.fill_keys);
    assert_eq!(restored.engine.stats, state.engine.stats);
    let (restored_orders, markets) = load_engine_view(&app, user, id).await.unwrap();
    assert_eq!(
        capital_summary(&restored_orders),
        capital_summary(&order_view)
    );
    assert_eq!(
        order_rows(&restored_orders, &markets, t0 + 5, &Default::default()),
        order_rows(&order_view, &universe, t0 + 5, &Default::default())
    );

    // 5. Restart: a fresh pool reloads the row; the venue redelivers every print.
    drop(app);
    let app = connect(&urls.app).await.unwrap();
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[frame(
            &template,
            t0 + 8,
            vec![same_second, lift, small, eligible],
        )],
        t0 + 8,
    )
    .await
    .unwrap();
    assert!(
        r.new_fills.iter().all(|f| f.order_id != bid.id),
        "no refill after restart"
    );
    let state = load(&migration, id).await;
    let o = state.engine.orders.iter().find(|o| o.id == bid.id).unwrap();
    assert_eq!(o.filled_shares, expected);
    assert_eq!(journal_fills(&migration, id).await, fills_after);
    assert!(state.engine.capital.identity_ok());

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&migration)
        .await
        .unwrap();
}
