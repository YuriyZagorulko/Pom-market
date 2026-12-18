//! Balanced Adaptive through the real store on `pommarket_test` only:
//! profile config -> stored row -> reload; pair-sized first leg -> partial fill ->
//! full-remainder second leg -> restart with redelivered prints -> stop (cancel) ->
//! late print -> start again. After every step the reservation equals the live orders'
//! reserves, so nothing is reserved twice and nothing stays reserved after a cancel.

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::pair_entry::{completion_need, FirstLegQuote, FirstLegSelection};
use pommarket::gdsm::profiles::{profile_config, Profile};
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, set_status, Aggressor, Book, CreateGdsm, EngineState,
    GdsmConfig, Leg, Level, ListedMarket, MarketSnap, OrderSide, Persisted, Print, QuoteMode,
    SimMode,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn book(bid: &str, ask: &str) -> Book {
    Book {
        bids: vec![Level {
            price: d(bid),
            size: d("2000"),
        }],
        asks: vec![Level {
            price: d(ask),
            size: d("2000"),
        }],
        tick_size: d("0.01"),
    }
}

/// Best bids sum to 0.97 (inside the 0.98 ceiling); asks sum to 1.03 (no taker pair).
fn snap(cid: &str, now: i64, trades: Vec<Print>) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: format!("g-{cid}"),
        title: "Balanced Adaptive store fixture".into(),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        yes: book("0.47", "0.50"),
        no: book("0.50", "0.53"),
        trades,
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: Decimal::ZERO,
        volatility: d("0.01"),
        liquidity_usd: d("50000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: now + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: Decimal::ZERO,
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

async fn stored_config(pool: &PgPool, id: Uuid) -> (serde_json::Value, GdsmConfig) {
    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    let cfg = serde_json::from_value(raw.clone()).unwrap();
    (raw, cfg)
}

/// Cash identity, non-negative cash, and the reservation equal to the live orders' reserves.
fn check(st: &EngineState, cfg: &GdsmConfig, at: &str) {
    assert!(st.capital.identity_ok(), "{at}: cash identity");
    assert!(st.capital.available >= Decimal::ZERO, "{at}: negative cash");
    let live: Decimal = st
        .orders
        .iter()
        .filter(|o| o.live())
        .map(|o| o.reserved_usd)
        .sum();
    assert_eq!(st.capital.reserved, live, "{at}: reserve != live orders");
    assert!(
        st.capital.deployed() <= cfg.max_deployed_usd,
        "{at}: deployed above the limit"
    );
    for leg in [Leg::Yes, Leg::No] {
        let n = st
            .orders
            .iter()
            .filter(|o| o.live() && o.side == OrderSide::Buy && o.leg == leg)
            .count();
        assert!(n <= 1, "{at}: {n} live buys on one leg");
    }
}

#[tokio::test]
async fn balanced_adaptive_persists_and_keeps_its_reservations_through_the_store() {
    let urls = local_pommarket_test_urls();
    assert!(urls.migration.contains("/pommarket_test"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    test_support::ensure_local_test_login_roles(&migration).await;
    let app = connect(&urls.app).await.unwrap();

    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'BalancedAdaptive','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-balanced-{tag}@example.com"))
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

    let bankroll = Decimal::from(10_000);
    let mut profile = profile_config(Profile::BalancedAdaptive, bankroll);
    profile.late_print_grace_secs = 0;
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("balanced-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: bankroll,
            config: Some(profile.clone()),
        },
    )
    .await
    .unwrap();

    // 1. The stored row carries the profile, field for field.
    let (raw, cfg) = stored_config(&migration, id).await;
    assert_eq!(raw["first_leg_selection"], "economics");
    assert_eq!(raw["first_leg_quote"], "best_bid");
    assert_eq!(raw["second_leg_full_remainder"], true);
    assert_eq!(raw["completion_reserve_pct"], "50");
    assert!(raw["pair_sizing"].is_object());
    assert_eq!(cfg.first_leg_selection, FirstLegSelection::Economics);
    assert_eq!(cfg.first_leg_quote, FirstLegQuote::BestBid);
    assert_eq!(cfg.pair_sizing, profile.pair_sizing);
    assert_eq!(cfg.first_leg_preferred, profile.first_leg_preferred);
    assert_eq!(cfg.max_pair_cost, d("0.98"));
    assert_eq!(cfg.max_deployed_usd, d("7000"));
    assert_eq!(cfg.max_unpaired_per_market_usd, d("500"));
    assert_eq!(cfg.max_unpaired_total_usd, d("2100"));
    assert_eq!(cfg.max_concurrent_markets, profile.max_concurrent_markets);
    assert_eq!(cfg.max_open_orders, profile.max_open_orders);
    assert!(cfg.hold_first && cfg.first_leg_passive_entry);

    let t0 = Utc::now().timestamp();
    let cid = format!("ba-{tag}");
    let template = snap(&cid, t0, vec![]);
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

    // 2. One pair-sized first leg at its best bid: $80 pair budget / 0.98 = 81 shares.
    let r = apply_snaps(&app, Some(user), "user", id, &[template.clone()], t0)
        .await
        .unwrap();
    assert_eq!(r.placed.len(), 1, "one first leg, not two: {:?}", r.notes);
    let st = load(&migration, id).await.engine;
    check(&st, &cfg, "placement");
    let first = st.orders.iter().find(|o| o.live()).unwrap().clone();
    let touch = if first.leg == Leg::Yes {
        d("0.47")
    } else {
        d("0.50")
    };
    assert_eq!(first.limit, touch, "best bid, not below the touch");
    assert_eq!(first.original_shares, d("81"));
    assert!(first.post_only);
    assert_eq!(st.capital.reserved, first.reserved_usd);
    let need = completion_need(&st, &cfg, None);
    assert!(need > Decimal::ZERO, "a live first leg needs a completion");
    assert!(st.capital.available >= need, "completion cash is free");

    // 3. Partial fill of 30: the second leg is sized to the whole unpaired 30.
    let through = Print {
        id: format!("ba-through-{tag}"),
        leg: first.leg,
        price: first.limit - d("0.01"),
        size: d("30"),
        ts: t0 + 1,
        aggressor: Aggressor::Sell,
    };
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[snap(&cid, t0 + 3, vec![through.clone()])],
        t0 + 3,
    )
    .await
    .unwrap();
    let filled: Decimal = r
        .new_fills
        .iter()
        .filter(|f| f.order_id == first.id)
        .map(|f| f.shares)
        .sum();
    assert_eq!(filled, d("30"));
    let st = load(&migration, id).await.engine;
    check(&st, &cfg, "partial fill");
    let inv = &st.markets[&cid];
    assert_eq!(inv.yes_shares + inv.no_shares, d("30"));
    let other = if first.leg == Leg::Yes {
        Leg::No
    } else {
        Leg::Yes
    };
    let second = st
        .orders
        .iter()
        .find(|o| o.live() && o.leg == other)
        .expect("a second leg rests")
        .clone();
    assert_eq!(second.original_shares, d("30"), "the whole remainder");
    assert!(
        first.limit + second.limit <= cfg.max_pair_cost,
        "pair inside the ceiling"
    );
    let before_restart = serde_json::to_value(&st).unwrap();

    // 4. Restart: a fresh pool, the stored config again, every print redelivered.
    drop(app);
    let app = connect(&urls.app).await.unwrap();
    let (raw_again, cfg_again) = stored_config(&migration, id).await;
    assert_eq!(raw_again, raw, "the stored config did not change");
    assert_eq!(cfg_again.pair_sizing, cfg.pair_sizing);
    assert_eq!(
        serde_json::to_value(load(&migration, id).await.engine).unwrap(),
        before_restart,
        "reload returns the same engine state"
    );
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[snap(&cid, t0 + 6, vec![through.clone()])],
        t0 + 6,
    )
    .await
    .unwrap();
    assert!(r.new_fills.is_empty(), "no refill after restart");
    let st = load(&migration, id).await.engine;
    check(&st, &cfg, "restart");
    let inv = &st.markets[&cid];
    assert_eq!(inv.yes_shares + inv.no_shares, d("30"));
    let second_now = st
        .orders
        .iter()
        .find(|o| o.live() && o.leg == other)
        .expect("the second leg still rests");
    assert_eq!(second_now.id, second.id, "not replaced by a duplicate");
    assert_eq!(second_now.reserved_usd, second.reserved_usd);

    // 5. Stop cancels everything: nothing stays reserved, the inventory stays.
    set_status(&app, user, id, false).await.unwrap();
    let st = load(&migration, id).await.engine;
    check(&st, &cfg, "stopped");
    assert_eq!(st.capital.reserved, Decimal::ZERO);
    assert!(st.orders.iter().all(|o| !o.live()));
    let invested = st.capital.invested;
    assert!(invested > Decimal::ZERO);

    // 6. Start again. A late print for the cancelled first leg fills nothing; the new
    //    orders reserve once.
    set_status(&app, user, id, true).await.unwrap();
    let late = Print {
        id: format!("ba-late-{tag}"),
        leg: first.leg,
        price: first.limit - d("0.01"),
        size: d("500"),
        ts: t0 + 5,
        aggressor: Aggressor::Sell,
    };
    let r = apply_snaps(
        &app,
        Some(user),
        "user",
        id,
        &[snap(&cid, t0 + 9, vec![through, late])],
        t0 + 9,
    )
    .await
    .unwrap();
    assert!(
        r.new_fills.iter().all(|f| f.order_id != first.id),
        "a cancelled order does not fill late"
    );
    let st = load(&migration, id).await.engine;
    check(&st, &cfg, "restarted");
    let inv = &st.markets[&cid];
    assert_eq!(inv.yes_shares + inv.no_shares, d("30"));
    assert_eq!(st.capital.invested, invested);
    let completing = st
        .orders
        .iter()
        .find(|o| o.live() && o.leg == other)
        .expect("the second leg is quoted again");
    assert_eq!(completing.original_shares, d("30"));

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&migration)
        .await
        .unwrap();
}
