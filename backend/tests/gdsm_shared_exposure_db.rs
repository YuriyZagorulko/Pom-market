//! Owner-wide GDSM exposure (`store::load_shared_exposure`) against `pommarket_test` only.
//!
//! Every test refuses any database other than `pommarket_test` on 127.0.0.1:5440 (see
//! `test_support::local_pommarket_test_urls`). Run these only where that address is a
//! disposable server, never on a host whose 5440 is a running worker's database.

mod test_support;

use std::time::Duration;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, load_shared_exposure, set_status, CreateGdsm,
    GdsmConfig, Inventory, Leg, ListedMarket, MarketSnap, OrderLegRole, OrderSide, OrderStatus,
    Persisted, QuoteMode, RestingOrder, SimMode,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use test_support::{ensure_local_test_login_roles, local_pommarket_test_urls};
use uuid::Uuid;

const GROUP: &str = "eg-shared";

struct Db {
    migration: PgPool,
    app: PgPool,
}

async fn db() -> Db {
    let urls = local_pommarket_test_urls();
    assert!(urls.migration.contains("/pommarket_test"));
    assert!(!urls.migration.contains("pommarket_freshness"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    ensure_local_test_login_roles(&migration).await;
    let app = connect(&urls.app).await.unwrap();
    Db { migration, app }
}

async fn owner(db: &Db, label: &str) -> (Uuid, Uuid) {
    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Shared','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-shared-{label}-{tag}@example.com"))
    .fetch_one(&db.migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(&db.migration)
    .await
    .unwrap();
    (user, account)
}

fn snap_for(condition: &str, now: i64) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = condition.into();
    snap.event_group = GROUP.into();
    snap.yes_token = format!("{condition}-yes");
    snap.no_token = format!("{condition}-no");
    snap
}

fn listed(snap: &MarketSnap) -> ListedMarket {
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
    }
}

async fn strategy(
    db: &Db,
    (user, account): (Uuid, Uuid),
    name: &str,
    cfg: GdsmConfig,
    markets: &[&MarketSnap],
    running: bool,
) -> Uuid {
    let id = create_strategy(
        &db.app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("{name}-{}", Uuid::new_v4()),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    for snap in markets {
        add_market(&db.app, user, id, listed(snap)).await.unwrap();
    }
    if running {
        set_status(&db.app, user, id, true).await.unwrap();
    }
    id
}

async fn edit_state(db: &Db, id: Uuid, edit: impl FnOnce(&mut Persisted)) {
    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&db.migration)
            .await
            .unwrap();
    let mut persisted: Persisted = serde_json::from_value(raw).unwrap();
    edit(&mut persisted);
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::to_value(&persisted).unwrap())
        .execute(&db.migration)
        .await
        .unwrap();
}

fn unpaired(condition: &str, leg: Leg, shares: i64, cost: i64) -> Inventory {
    let mut inv = Inventory::new(condition, GROUP, condition);
    match leg {
        Leg::Yes => {
            inv.yes_shares = Decimal::from(shares);
            inv.yes_cost = Decimal::from(cost);
        }
        Leg::No => {
            inv.no_shares = Decimal::from(shares);
            inv.no_cost = Decimal::from(cost);
        }
    }
    inv
}

fn bid(id: &str, condition: &str, role: OrderLegRole, reserved: i64) -> RestingOrder {
    RestingOrder {
        id: id.into(),
        condition_id: condition.into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: Decimal::new(40, 2),
        original_shares: Decimal::from(reserved) / Decimal::new(40, 2),
        reserved_usd: Decimal::from(reserved),
        status: OrderStatus::Open,
        leg_role: role,
        post_only: true,
        ..Default::default()
    }
}

async fn exposure_seen_by(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
) -> pommarket::gdsm::exposure::SharedExposure {
    let mut tx = pool.begin().await.unwrap();
    let seen = load_shared_exposure(&mut tx, owner, id).await.unwrap();
    tx.commit().await.unwrap();
    seen
}

fn shared_rejects(report: &pommarket::gdsm::StepReport) -> usize {
    report
        .audits
        .iter()
        .filter(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE")
        .count()
}

fn first_leg_reserved(persisted: &Persisted) -> Decimal {
    persisted
        .engine
        .orders
        .iter()
        .filter(|o| o.live() && o.side == OrderSide::Buy && o.leg_role == OrderLegRole::FirstLeg)
        .map(|o| o.reserved_usd)
        .sum()
}

async fn load(db: &Db, id: Uuid) -> Persisted {
    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&db.migration)
            .await
            .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn drop_owner(db: &Db, user: Uuid) {
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user)
        .execute(&db.migration)
        .await
        .unwrap();
}

#[tokio::test]
async fn four_running_strategies_aggregate_and_others_are_excluded() {
    let db = db().await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-x", now);
    let y = snap_for("cond-shared-y", now);
    let me = owner(&db, "agg").await;
    let other_owner = owner(&db, "agg-other").await;
    let cfg = pommarket::gdsm::paper_10k();

    let tight = {
        let mut c = cfg.clone();
        // Fixed owner-wide cap under test: dynamic limits would derive it from the bankroll.
        c.exposure_limits_pct = None;
        c.shared_event_exposure_usd = Some(Decimal::from(161));
        c
    };
    let a_tight = strategy(&db, me, "a-tight", tight, &[&x], true).await;
    let a_loose = strategy(&db, me, "a-loose", cfg.clone(), &[&x], true).await;
    let b = strategy(&db, me, "b", cfg.clone(), &[&x], true).await;
    let c = strategy(&db, me, "c", cfg.clone(), &[&y], true).await;
    let d = strategy(&db, me, "d", cfg.clone(), &[&x], true).await;
    let stopped = strategy(&db, me, "stopped", cfg.clone(), &[&x], false).await;
    let deleted = strategy(&db, me, "deleted", cfg.clone(), &[&x], true).await;
    let foreign = strategy(&db, other_owner, "foreign", cfg.clone(), &[&x], true).await;

    edit_state(&db, b, |p| {
        p.engine.markets.insert(
            x.condition_id.clone(),
            unpaired(&x.condition_id, Leg::Yes, 100, 50),
        );
    })
    .await;
    edit_state(&db, c, |p| {
        p.engine.markets.insert(
            y.condition_id.clone(),
            unpaired(&y.condition_id, Leg::No, 200, 80),
        );
    })
    .await;
    edit_state(&db, d, |p| {
        // A live first-leg bid on a market without inventory (group from the universe),
        // a hedged pair and a second-leg bid: only the first-leg bid counts.
        p.engine
            .orders
            .push(bid("d-first", &x.condition_id, OrderLegRole::FirstLeg, 30));
        p.engine.orders.push(bid(
            "d-second",
            "cond-shared-z",
            OrderLegRole::SecondLeg,
            20,
        ));
        let mut paired = unpaired("cond-shared-z", Leg::Yes, 50, 20);
        paired.no_shares = Decimal::from(50);
        paired.no_cost = Decimal::from(25);
        p.engine.markets.insert("cond-shared-z".into(), paired);
        let mut done = bid("d-cancelled", &x.condition_id, OrderLegRole::FirstLeg, 999);
        done.status = OrderStatus::Cancelled;
        p.engine.orders.push(done);
    })
    .await;
    for excluded in [stopped, deleted, foreign] {
        edit_state(&db, excluded, |p| {
            p.engine.markets.insert(
                x.condition_id.clone(),
                unpaired(&x.condition_id, Leg::Yes, 1000, 999),
            );
        })
        .await;
    }
    sqlx::query("UPDATE gdsm_strategies SET deleted_at = now() WHERE id = $1")
        .bind(deleted)
        .execute(&db.migration)
        .await
        .unwrap();

    let seen = exposure_seen_by(&db.migration, me.0, a_tight).await;
    assert_eq!(seen.strategies, 4, "{seen:?}"); // a-loose, b, c, d
    assert_eq!(seen.unreadable, 0);
    assert_eq!(seen.event(GROUP), Decimal::from(160), "{seen:?}");
    assert_eq!(seen.outcome(&x.condition_id, Leg::Yes), Decimal::from(80));
    assert_eq!(seen.outcome(&y.condition_id, Leg::No), Decimal::from(80));
    assert_eq!(seen.outcome("cond-shared-z", Leg::Yes), Decimal::ZERO);

    // 160 elsewhere + any first-leg entry > $1 breaks the tight $161 owner-wide event cap.
    let report = apply_snaps(&db.app, Some(me.0), "user", a_tight, &[x.clone()], now)
        .await
        .unwrap();
    assert!(
        shared_rejects(&report) > 0,
        "{:?}",
        report.audits.iter().map(|a| &a.action).collect::<Vec<_>>()
    );
    assert_eq!(first_leg_reserved(&load(&db, a_tight).await), Decimal::ZERO);

    // The same market under the default caps ($3,000 event / $2,000 outcome) is entered.
    let report = apply_snaps(&db.app, Some(me.0), "user", a_loose, &[x.clone()], now)
        .await
        .unwrap();
    assert_eq!(shared_rejects(&report), 0);
    let loose_reserved = first_leg_reserved(&load(&db, a_loose).await);
    assert!(
        loose_reserved > Decimal::ZERO,
        "control strategy placed nothing: {:?}",
        report.notes
    );

    // A committed step is visible to the next reader.
    let after = exposure_seen_by(&db.migration, me.0, a_tight).await;
    assert_eq!(after.event(GROUP), Decimal::from(160) + loose_reserved);

    for user in [me.0, other_owner.0] {
        drop_owner(&db, user).await;
    }
}

#[tokio::test]
async fn an_unreadable_sibling_blocks_new_first_legs_only() {
    let db = db().await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-bad", now);
    let me = owner(&db, "bad").await;
    let cfg = pommarket::gdsm::paper_10k();
    let a = strategy(&db, me, "a", cfg.clone(), &[&x], true).await;
    let broken = strategy(&db, me, "broken", cfg, &[&x], true).await;
    sqlx::query(
        "UPDATE gdsm_strategies
         SET engine_state = jsonb_set(engine_state, '{engine,markets}', '{\"cond\": 5}'::jsonb)
         WHERE id = $1",
    )
    .bind(broken)
    .execute(&db.migration)
    .await
    .unwrap();
    let seen = exposure_seen_by(&db.migration, me.0, a).await;
    assert_eq!(seen.unreadable, 1);
    let report = apply_snaps(&db.app, Some(me.0), "user", a, &[x.clone()], now)
        .await
        .unwrap();
    assert!(shared_rejects(&report) > 0);
    assert_eq!(first_leg_reserved(&load(&db, a).await), Decimal::ZERO);
    drop_owner(&db, me.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_lock_serialises_readers_and_is_released_on_rollback() {
    let db = db().await;
    let me = owner(&db, "lock").await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-lock", now);
    let cfg = pommarket::gdsm::paper_10k();
    let a = strategy(&db, me, "a", cfg.clone(), &[&x], true).await;
    let b = strategy(&db, me, "b", cfg, &[&x], true).await;

    // Holder commits: the waiter only proceeds afterwards.
    let mut holder = db.migration.begin().await.unwrap();
    load_shared_exposure(&mut holder, me.0, a).await.unwrap();
    let pool = db.migration.clone();
    let owner_id = me.0;
    let waiter = tokio::spawn(async move { exposure_seen_by(&pool, owner_id, b).await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !waiter.is_finished(),
        "second reader did not wait for the owner lock"
    );
    holder.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter released after commit")
        .unwrap();

    // Holder rolls back: the lock is transaction-scoped and goes with it.
    let mut holder = db.migration.begin().await.unwrap();
    load_shared_exposure(&mut holder, me.0, a).await.unwrap();
    holder.rollback().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        exposure_seen_by(&db.migration, me.0, b),
    )
    .await
    .expect("lock released by rollback");

    // A different owner is never blocked by this owner's lock.
    let them = owner(&db, "lock-other").await;
    let c = strategy(&db, them, "c", pommarket::gdsm::paper_10k(), &[&x], true).await;
    let mut holder = db.migration.begin().await.unwrap();
    load_shared_exposure(&mut holder, me.0, a).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        exposure_seen_by(&db.migration, them.0, c),
    )
    .await
    .expect("another owner is independent");
    holder.rollback().await.unwrap();

    // Uncommitted sibling state is never counted.
    let mut writer = db.migration.begin().await.unwrap();
    let mut persisted = load(&db, b).await;
    persisted.engine.markets.insert(
        x.condition_id.clone(),
        unpaired(&x.condition_id, Leg::Yes, 1000, 500),
    );
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(b)
        .bind(serde_json::to_value(&persisted).unwrap())
        .execute(&mut *writer)
        .await
        .unwrap();
    let seen = exposure_seen_by(&db.migration, me.0, a).await;
    assert_eq!(
        seen.event(GROUP),
        Decimal::ZERO,
        "read uncommitted sibling state: {seen:?}"
    );
    writer.rollback().await.unwrap();

    for user in [me.0, them.0] {
        drop_owner(&db, user).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_steps_of_one_owner_never_exceed_the_shared_cap() {
    let db = db().await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-race", now);

    // What one step enters on this market when nothing else is held.
    let probe_owner = owner(&db, "race-probe").await;
    let probe = strategy(
        &db,
        probe_owner,
        "probe",
        pommarket::gdsm::paper_10k(),
        &[&x],
        true,
    )
    .await;
    apply_snaps(
        &db.app,
        Some(probe_owner.0),
        "user",
        probe,
        &[x.clone()],
        now,
    )
    .await
    .unwrap();
    let one_step = first_leg_reserved(&load(&db, probe).await);
    assert!(one_step > Decimal::ZERO, "probe placed nothing");

    // Room for one step's entry, not two. Run several rounds to give a race every chance.
    for round in 0..5 {
        let me = owner(&db, &format!("race-{round}")).await;
        let mut cfg = pommarket::gdsm::paper_10k();
        cfg.exposure_limits_pct = None;
        cfg.shared_event_exposure_usd = Some(one_step + one_step / Decimal::from(2));
        let cap = cfg.shared_event_exposure_usd.unwrap();
        let p = strategy(&db, me, "p", cfg.clone(), &[&x], true).await;
        let q = strategy(&db, me, "q", cfg, &[&x], true).await;
        let (left, right) = tokio::join!(
            apply_snaps(
                &db.app,
                Some(me.0),
                "user",
                p,
                std::slice::from_ref(&x),
                now
            ),
            apply_snaps(
                &db.app,
                Some(me.0),
                "user",
                q,
                std::slice::from_ref(&x),
                now
            ),
        );
        left.unwrap();
        right.unwrap();
        let total =
            first_leg_reserved(&load(&db, p).await) + first_leg_reserved(&load(&db, q).await);
        assert!(total > Decimal::ZERO, "round {round}: nobody entered");
        assert!(
            total <= cap,
            "round {round}: owner exposure {total} above cap {cap}"
        );
        drop_owner(&db, me.0).await;
    }
    drop_owner(&db, probe_owner.0).await;
}

#[tokio::test]
async fn a_failed_step_changes_nothing() {
    let db = db().await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-fail", now);
    let me = owner(&db, "fail").await;
    let a = strategy(&db, me, "a", pommarket::gdsm::paper_10k(), &[&x], false).await;
    let before: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(a)
            .fetch_one(&db.migration)
            .await
            .unwrap();
    let err = apply_snaps(&db.app, Some(me.0), "user", a, &[x], now)
        .await
        .unwrap_err();
    assert!(err.contains("not running"), "{err}");
    let after: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(a)
            .fetch_one(&db.migration)
            .await
            .unwrap();
    assert_eq!(before, after);
    drop_owner(&db, me.0).await;
}

#[tokio::test]
async fn migrations_apply_once_and_a_rerun_is_a_no_op() {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let (applied, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT success) FROM _sqlx_migrations",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    migrate(&urls.migration).await.unwrap();
    let (again, _): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT success) FROM _sqlx_migrations",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(applied > 0);
    assert_eq!(failed, 0);
    assert_eq!(applied, again, "a second migrate applied something");
}

async fn strategy_with_bankroll(
    db: &Db,
    (user, account): (Uuid, Uuid),
    name: &str,
    bankroll: Decimal,
    markets: &[&MarketSnap],
) -> Result<Uuid, String> {
    let id = create_strategy(
        &db.app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("{name}-{}", Uuid::new_v4()),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: bankroll,
            config: None,
        },
    )
    .await?;
    for snap in markets {
        add_market(&db.app, user, id, listed(snap)).await.unwrap();
    }
    set_status(&db.app, user, id, true).await?;
    Ok(id)
}

/// Dynamic exposure limits (the profile: market 5 %, event group 7.5 %, owner-wide event
/// 7.5 %, total 21 % of the configured bankroll), end to end: the stored config carries the
/// derived dollars, a non-positive bankroll is refused, and two concurrent steps of one
/// owner never exceed an owner-wide event cap given as a percentage.
#[tokio::test]
async fn dynamic_limits_are_stored_derived_and_hold_under_concurrent_steps() {
    let db = db().await;
    let now = Utc::now().timestamp();
    let x = snap_for("cond-shared-dynamic", now);

    let me = owner(&db, "dyn-store").await;
    let id = strategy_with_bankroll(&db, me, "dyn", Decimal::from(2_500), &[&x])
        .await
        .unwrap();
    let cfg: serde_json::Value =
        sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(&db.migration)
            .await
            .unwrap();
    let cfg: GdsmConfig = serde_json::from_value(cfg).unwrap();
    assert!(cfg.exposure_limits_pct.is_some());
    assert_eq!(cfg.max_unpaired_per_market_usd, Decimal::from(125));
    assert_eq!(cfg.max_event_group_unpaired_usd, Decimal::new(18750, 2));
    assert_eq!(cfg.shared_event_exposure_usd, Some(Decimal::new(18750, 2)));
    assert_eq!(cfg.max_unpaired_total_usd, Decimal::from(525));
    for bad in [Decimal::ZERO, Decimal::from(-100)] {
        assert!(strategy_with_bankroll(&db, me, "bad", bad, &[])
            .await
            .is_err());
    }
    drop_owner(&db, me.0).await;

    // What one step enters on this market. The engine's mechanics base, so the entry is a
    // single first leg whatever the tape says.
    let base = pommarket::gdsm::paper_10k();
    assert!(base.exposure_limits_pct.is_some());
    let probe_owner = owner(&db, "dyn-probe").await;
    let probe = strategy(&db, probe_owner, "probe", base.clone(), &[&x], true).await;
    apply_snaps(
        &db.app,
        Some(probe_owner.0),
        "user",
        probe,
        &[x.clone()],
        now,
    )
    .await
    .unwrap();
    let one_step = first_leg_reserved(&load(&db, probe).await);
    assert!(one_step > Decimal::ZERO, "probe placed nothing");
    drop_owner(&db, probe_owner.0).await;

    // An owner-wide event percentage worth 1.5 steps: one strategy's entry fits, two do not.
    let bankroll = Decimal::from(10_000);
    let cap = (one_step * Decimal::new(15, 1)).round_dp(2);
    let mut cfg = base;
    cfg.exposure_limits_pct
        .as_mut()
        .unwrap()
        .shared_event_exposure_pct = cap / bankroll * Decimal::from(100);
    for round in 0..5 {
        let me = owner(&db, &format!("dyn-race-{round}")).await;
        let p = strategy(&db, me, "p", cfg.clone(), &[&x], true).await;
        let q = strategy(&db, me, "q", cfg.clone(), &[&x], true).await;
        let (left, right) = tokio::join!(
            apply_snaps(
                &db.app,
                Some(me.0),
                "user",
                p,
                std::slice::from_ref(&x),
                now
            ),
            apply_snaps(
                &db.app,
                Some(me.0),
                "user",
                q,
                std::slice::from_ref(&x),
                now
            ),
        );
        left.unwrap();
        right.unwrap();
        let total =
            first_leg_reserved(&load(&db, p).await) + first_leg_reserved(&load(&db, q).await);
        assert!(total > Decimal::ZERO, "round {round}: nobody entered");
        assert!(
            total <= cap,
            "round {round}: owner exposure {total} above the percentage cap {cap}"
        );
        drop_owner(&db, me.0).await;
    }
}
