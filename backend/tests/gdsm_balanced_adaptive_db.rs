//! The strategy profile through the real store on `pommarket_test` only:
//! profile config -> stored row -> reload; first purchase -> partial fill ->
//! second leg for the whole remainder -> restart with redelivered prints -> stop (cancel) ->
//! late print -> start again. After every step the reservation equals the live orders'
//! reserves, so nothing is reserved twice and nothing stays reserved after a cancel.

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::maker_quote::MakerQuotingConfig;
use pommarket::gdsm::profiles::adaptive_maker_inventory_config;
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
    snap_with_no(cid, now, trades, book("0.50", "0.53"))
}

/// NO two ticks higher: the best bids sum to 0.99, above the pair ceiling, so one leg is
/// bid (YES, the cheaper one) and not a pair.
fn opening(cid: &str, now: i64) -> MarketSnap {
    snap_with_no(cid, now, vec![], book("0.52", "0.55"))
}

fn snap_with_no(cid: &str, now: i64, trades: Vec<Print>, no: Book) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: format!("g-{cid}"),
        title: "Strategy profile store fixture".into(),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        yes: book("0.47", "0.50"),
        no,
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
        tape_since: 0,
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
async fn the_profile_persists_and_keeps_its_reservations_through_the_store() {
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
         VALUES ($1,'StrategyProfile','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-profile-{tag}@example.com"))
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
    let mut profile = adaptive_maker_inventory_config(bankroll);
    profile.late_print_grace_secs = 0;
    // Order and reservation mechanics on a book without trade history: the entry valuation
    // and the SELL exit have their own suites.
    profile.maker_quoting = MakerQuotingConfig {
        waiting_max_markets: profile.maker_quoting.waiting_max_markets,
        ..MakerQuotingConfig::mechanics()
    };
    profile.hybrid_exit.allow_sell = false;
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("profile-{tag}"),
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
    assert_eq!(raw, serde_json::to_value(&cfg).unwrap());
    assert!(raw["maker_quoting"].is_object());
    assert!(raw["hybrid_exit"].is_object());
    // Settings of the removed merge-first rules are not stored.
    for gone in [
        "first_leg_selection",
        "first_leg_quote",
        "second_leg_full_remainder",
        "completion_reserve_pct",
        "pair_sizing",
    ] {
        assert!(raw.get(gone).is_none(), "{gone} is still stored");
    }
    assert_eq!(cfg.max_pair_cost, d("0.98"));
    assert_eq!(cfg.max_deployed_usd, d("7000"));
    assert_eq!(cfg.max_unpaired_per_market_usd, d("500"));
    assert_eq!(cfg.max_unpaired_total_usd, d("2100"));
    assert_eq!(cfg.max_concurrent_markets, profile.max_concurrent_markets);
    assert_eq!(cfg.max_open_orders, profile.max_open_orders);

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

    // 2. One first purchase at its best bid: one order of $50 at 0.47 is 106 shares.
    let r = apply_snaps(&app, Some(user), "user", id, &[opening(&cid, t0)], t0)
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
    assert_eq!(first.original_shares, d("106"));
    assert!(first.post_only);
    assert_eq!(st.capital.reserved, first.reserved_usd);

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
