use super::*;
use crate::gdsm::{
    engine::PendingReplace, fixtures::rich_snap, Aggressor, CreateGdsm, Leg, OrderStatus,
    Persisted, QuoteMode, SimMode,
};

fn market(id: &str, group: &str, now: i64) -> MarketSnap {
    let mut snap = rich_snap(now);
    snap.condition_id = id.into();
    snap.event_group = group.into();
    snap.yes_token = format!("{id}-yes");
    snap.no_token = format!("{id}-no");
    snap.jump = Decimal::ZERO;
    snap.volatility = Decimal::ZERO;
    snap.trades.clear();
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
        neg_risk: false,
        closed: false,
    }
}

fn print(id: &str, leg: Leg, ts: i64, size: u64) -> Print {
    Print {
        id: id.into(),
        leg,
        ts,
        size: Decimal::from(size),
        price: Decimal::new(30, 2),
        aggressor: Aggressor::Sell,
    }
}

async fn load(pool: &PgPool, strategy: Uuid) -> Persisted {
    sqlx::query_scalar::<_, sqlx::types::Json<Persisted>>(
        "SELECT gdsm_read_engine(id, engine_state) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy)
    .fetch_one(pool)
    .await
    .unwrap()
    .0
}

async fn apply(pool: &PgPool, id: Uuid, snaps: &[MarketSnap], overload: bool) -> AppliedEvents {
    let tapes = snaps
        .iter()
        .map(|snap| (snap.condition_id.clone(), snap.book_ts))
        .collect();
    store::apply_live_market_events(
        pool,
        id,
        snaps,
        &tapes,
        &SharedBooks::default(),
        &BTreeSet::new(),
        overload,
    )
    .await
    .unwrap()
}

use store::AppliedEvents;

#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn scoped_restart_orphan_late_fill_merge_and_sibling_cancel() {
    const DB: &str = "postgres://pommarket@127.0.0.1:5558/pommarket_test";
    crate::db::migrate(DB).await.unwrap();
    let mut pool = crate::db::connect(DB).await.unwrap();
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1, 'Event regression', 'x', 'user', 'active', now()) RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1, 'Event regression', 'paper_trading', 'paper', 'connected') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut cfg = crate::gdsm::paper_10k();
    cfg.late_print_grace_secs = 12;
    let id = store::create_strategy(
        &pool,
        owner,
        CreateGdsm {
            trading_account_id: account,
            name: "Scoped event regression".into(),
            quote_mode: QuoteMode::Sequential,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg.clone()),
        },
    )
    .await
    .unwrap();
    let now = Utc::now().timestamp();
    let [mut shock, mut sibling, mut unrelated, missing_route_candidate, mut candidate] = [
        market("shock", "event", now),
        market("sibling", "event", now),
        market("unrelated", "other", now),
        market("missing-route-candidate", "new", now),
        market("candidate", "recovered", now),
    ];
    for snap in [&shock, &sibling, &unrelated] {
        store::add_market(&pool, owner, id, listed(snap))
            .await
            .unwrap();
    }
    store::set_status(&pool, owner, id, true).await.unwrap();

    // Establish resting orders and their reserve several seconds before arrival.
    let init = [shock.clone(), sibling.clone(), unrelated.clone()].map(|mut snap| {
        snap.book_ts = now - 25;
        snap
    });
    assert_eq!(
        store::apply_snaps(&pool, None, "worker", id, &init, now - 25)
            .await
            .unwrap()
            .placed
            .len(),
        3
    );
    let initial = load(&pool, id).await;
    assert_eq!(initial.engine.obligation_routes.len(), 3);
    assert!(initial.engine.capital.identity_ok());

    // Drive the actual controller with a deterministic clock and verify the
    // worker admission transaction rejects a new market during the downshift.
    let mut capacity = Capacity::new(&EventExecutionSettings {
        websocket: "unused".into(),
        hard_markets: 30,
        certified_markets: 30,
    });
    let start = Instant::now();
    let publish = |capacity: &Capacity| {
        *ADMISSION
            .get_or_init(|| RwLock::new(AdmissionStatus::default()))
            .write()
            .unwrap() = AdmissionStatus {
            monitored: BTreeSet::from(["shock".into(), "sibling".into(), "unrelated".into()]),
            soft: capacity.soft,
            overload: capacity.reject_new_risk,
        };
    };
    publish(&capacity);
    assert_eq!(event_admission("candidate"), Some(true));
    capacity.observe(true, false, start);
    publish(&capacity);
    assert!(technical_reduce_only());
    assert!(store::add_market_worker(&pool, id, listed(&candidate))
        .await
        .unwrap_err()
        .contains("technical admission"));
    capacity.observe(true, true, start);
    capacity.observe(true, true, start + CAPACITY_PRESSURE_HOLD);
    publish(&capacity);
    assert_eq!(capacity.soft, 25);

    // First-leg partial fill, then re-open the pool and apply only the jumping
    // market. Real group membership is reconstructed from persisted metadata.
    sibling.book_ts = now - 20;
    sibling.venue_confirmed_ts = now;
    sibling.trades = vec![print("first-partial", Leg::Yes, now - 3, 10)];
    let sibling_only = [sibling.clone()];
    let (partial, removal) = tokio::join!(
        apply(&pool, id, &sibling_only, technical_reduce_only()),
        store::remove_market(&pool, owner, id, "sibling"),
    );
    assert!(removal.unwrap_err().contains("market not safe to remove"));
    assert_eq!(partial.report.new_fills.len(), 1);
    let state = load(&pool, id).await;
    assert!(state
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id == "sibling" && order.status == OrderStatus::Partial));
    pool.close().await;
    pool = crate::db::connect(DB).await.unwrap();

    shock.yes.bids[0].price = Decimal::new(51, 2);
    shock.yes.asks[0].price = Decimal::new(54, 2);
    let jump_started = Instant::now();
    apply(&pool, id, &[shock], technical_reduce_only()).await;
    eprintln!(
        "single-market jump transaction committed in {:?}",
        jump_started.elapsed()
    );
    let after_jump = load(&pool, id).await;
    let pending = after_jump
        .engine
        .orders
        .iter()
        .find(|order| order.condition_id == "sibling" && order.leg == Leg::Yes)
        .unwrap();
    assert_eq!(pending.status, OrderStatus::CancelPending);
    assert!(pending.reserved_usd > Decimal::ZERO);
    assert_eq!(after_jump.engine.capital, state.engine.capital);
    assert!(after_jump
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id == "unrelated" && order.status == OrderStatus::Open));

    // Reproduce an interrupted reprice and an out-of-band inconsistent Universe.
    // Save the original source order, reservation and replacement together.
    let cancel_effective = pending.cancel_effective_ts.unwrap();
    let pending_replace = PendingReplace {
        condition_id: "sibling".into(),
        leg: Leg::Yes,
        limit: pending.limit,
        queued_ts: now,
        target_shares: Some(pending.remaining()),
        replaces_order_id: Some(pending.id.clone()),
    };
    sqlx::query(
        "UPDATE gdsm_strategies
         SET engine_state = jsonb_set(
             jsonb_set(engine_state, '{universe}',
                 (SELECT jsonb_agg(m) FROM jsonb_array_elements(engine_state->'universe') m
                  WHERE m->>'condition_id' <> 'sibling')),
             '{engine,pending_replaces}', $2)
         WHERE id = $1",
    )
    .bind(id)
    .bind(sqlx::types::Json([pending_replace]))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    pool = crate::db::connect(DB).await.unwrap();
    let registry = routes(&pool).await.unwrap();
    assert!(registry["sibling"].strategies[&id]);
    assert_eq!(registry["sibling"].market.yes_token, sibling.yes_token);
    let before_late = load(&pool, id).await;
    assert_eq!(before_late.engine.pending_replaces.len(), 1);
    assert_eq!(
        before_late.engine.capital.reserved,
        after_jump.engine.capital.reserved
    );
    assert!(store::remove_market(&pool, owner, id, "sibling")
        .await
        .is_err());

    // The late print occurred strictly before the effective cancel, and its
    // duplicate was committed and archived before the pool was reopened.
    while Utc::now().timestamp() <= cancel_effective {
        time::sleep(Duration::from_millis(50)).await;
    }
    sibling.book_ts = Utc::now().timestamp();
    sibling
        .trades
        .push(print("late-before-cancel", Leg::Yes, now - 1, 5));
    let late = apply(&pool, id, &[sibling.clone()], false).await;
    assert_eq!(late.report.new_fills.len(), 1);
    assert_eq!(late.report.new_fills[0].shares, Decimal::from(5));
    let matched = load(&pool, id).await;
    assert_eq!(
        matched.engine.markets["sibling"].yes_shares,
        Decimal::from(15)
    );
    assert!(matched.engine.capital.reserved < before_late.engine.capital.reserved);
    assert!(matched.engine.capital.identity_ok());

    // Make the event hold old enough to resume second-leg quoting while the
    // original cancel grace still protects the remaining first-leg reservation.
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state = engine_state #- '{engine,event_group_holds,event}'
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    apply(&pool, id, &[sibling.clone()], false).await;
    let second_leg = load(&pool, id)
        .await
        .engine
        .orders
        .into_iter()
        .find(|order| order.condition_id == "sibling" && order.leg == Leg::No && order.live())
        .unwrap();
    while Utc::now().timestamp() <= second_leg.placed_ts {
        time::sleep(Duration::from_millis(50)).await;
    }
    sibling.book_ts = Utc::now().timestamp();
    sibling
        .trades
        .push(print("second-partial", Leg::No, sibling.book_ts, 5));
    let paired = apply(&pool, id, &[sibling.clone()], false).await;
    assert_eq!(paired.report.new_fills.len(), 1);
    assert_eq!(paired.report.new_merges.len(), 1);
    pool.close().await;
    pool = crate::db::connect(DB).await.unwrap();
    let duplicate = apply(&pool, id, &[sibling.clone()], false).await;
    assert!(duplicate.report.new_fills.is_empty() && duplicate.report.new_merges.is_empty());
    let merged = load(&pool, id).await;
    assert_eq!(merged.engine.fills.len(), 3);
    assert_eq!(merged.engine.merges.len(), 1);
    assert_eq!(
        merged.engine.markets["sibling"].yes_shares,
        Decimal::from(10)
    );
    assert_eq!(
        merged.engine.capital.reserved,
        merged.engine.order_reserved_total()
    );
    assert!(merged.engine.capital.identity_ok());

    // Let the complete tape reach the grace cut-off and check that the
    // source order's remaining reserve is released exactly once.
    while Utc::now().timestamp() < cancel_effective + cfg.late_print_grace_secs {
        time::sleep(Duration::from_millis(50)).await;
    }
    sibling.book_ts = Utc::now().timestamp();
    apply(&pool, id, &[sibling.clone()], true).await;
    let settled = load(&pool, id).await;
    let closed = settled
        .engine
        .orders
        .iter()
        .find(|order| order.id == pending.id)
        .unwrap();
    assert_eq!(closed.status, OrderStatus::Cancelled);
    assert_eq!(closed.reserved_usd, Decimal::ZERO);
    assert!(settled.engine.capital.identity_ok());
    assert!(settled.engine.capital.reserved < merged.engine.capital.reserved);
    apply(&pool, id, &[sibling.clone()], true).await;
    assert_eq!(load(&pool, id).await.engine.capital, settled.engine.capital);

    let quiet = start + CAPACITY_PRESSURE_HOLD + Duration::from_secs(1);
    capacity.observe(false, false, quiet);
    capacity.observe(false, false, quiet + CAPACITY_STABLE_HOLD);
    publish(&capacity);
    assert_eq!(capacity.soft, 30);
    assert!(!technical_reduce_only());
    // Restore the venue listing through its normal store entry point and,
    // after the controller recovers, admit and actually quote a new market.
    store::add_market(&pool, owner, id, listed(&sibling))
        .await
        .unwrap();
    store::add_market_worker(&pool, id, listed(&candidate))
        .await
        .unwrap();
    candidate.book_ts = Utc::now().timestamp();
    let recovered = apply(&pool, id, &[candidate], technical_reduce_only()).await;
    assert_eq!(recovered.report.placed.len(), 1);
    let recovered_state = load(&pool, id).await;
    assert!(recovered_state
        .engine
        .orders
        .iter()
        .any(|order| order.condition_id == "candidate"
            && order.status == OrderStatus::Open
            && order.leg_role == crate::gdsm::OrderLegRole::FirstLeg));

    // An older row can lack the persisted metadata. Preserve its obligation
    // and block a first-leg attempt on another, otherwise qualified market.
    store::add_market(&pool, owner, id, listed(&missing_route_candidate))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state = jsonb_set(
            engine_state #- '{engine,obligation_routes,sibling}', '{universe}',
            (SELECT jsonb_agg(m) FROM jsonb_array_elements(engine_state->'universe') m
             WHERE m->>'condition_id' <> 'sibling'))
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(!routes(&pool).await.unwrap().contains_key("sibling"));
    unrelated.book_ts = Utc::now().timestamp();
    let mut missing_route_candidate = missing_route_candidate;
    missing_route_candidate.book_ts = unrelated.book_ts;
    let blocked = apply(&pool, id, &[missing_route_candidate, unrelated], false).await;
    assert!(blocked.report.placed.is_empty());
    let missing = load(&pool, id).await;
    assert_eq!(
        missing.engine.markets["sibling"].yes_shares,
        Decimal::from(10)
    );
    assert_eq!(
        missing.engine.capital.reserved,
        recovered_state.engine.capital.reserved
    );
    assert!(missing.engine.capital.identity_ok());

    // A terminal order still carrying collateral is an inconsistent import.
    // Its cold-history row alone must keep the route required and the USD held.
    let reserved_only = market("reserve-only", "reserve-event", Utc::now().timestamp());
    let mut anomalous = closed.clone();
    anomalous.id = "reserved-terminal-order".into();
    anomalous
        .condition_id
        .clone_from(&reserved_only.condition_id);
    anomalous.reserved_usd = Decimal::from(2);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
         VALUES ($1, $2, 'order', $3, $4)",
    )
    .bind(id)
    .bind(owner)
    .bind(&anomalous.id)
    .bind(sqlx::types::Json(&anomalous))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE gdsm_strategies
         SET engine_state = jsonb_set(
             jsonb_set(engine_state, '{engine,obligation_routes,reserve-only}', $2),
             '{engine,capital}', (engine_state #> '{engine,capital}')
             || jsonb_build_object('available', (available_cash_usd - 2)::text,
                                  'reserved', (reserved_cash_usd + 2)::text)),
             available_cash_usd = available_cash_usd - 2,
             reserved_cash_usd = reserved_cash_usd + 2
         WHERE id = $1",
    )
    .bind(id)
    .bind(sqlx::types::Json(listed(&reserved_only)))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    pool.close().await;
    pool = crate::db::connect(DB).await.unwrap();
    assert!(routes(&pool).await.unwrap()["reserve-only"].strategies[&id]);
    let check = apply(&pool, id, &[reserved_only], false).await;
    assert!(check.report.placed.is_empty());
    let retained = load(&pool, id).await;
    assert_eq!(
        retained.engine.capital.reserved,
        missing.engine.capital.reserved + Decimal::from(2)
    );
    assert!(retained.engine.capital.identity_ok());

    sqlx::query("UPDATE gdsm_strategies SET status='stopped' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
}

/// Worker admission on an event strategy must not pay for its cold history:
/// the row lock it holds is the one the event writer needs for every fill.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn worker_admission_leaves_cold_history_out_of_the_row_lock() {
    const DB: &str = "postgres://pommarket@127.0.0.1:5558/pommarket_test";
    crate::db::migrate(DB).await.unwrap();
    let pool = crate::db::connect(DB).await.unwrap();
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1, 'Admission regression', 'x', 'user', 'active', now()) RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1, 'Admission regression', 'paper_trading', 'paper', 'connected') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    let create = |name: &'static str| {
        store::create_strategy(
            &pool,
            owner,
            CreateGdsm {
                trading_account_id: account,
                name: name.into(),
                quote_mode: QuoteMode::Sequential,
                sim_mode: SimMode::Conservative,
                bankroll_usd: Decimal::from(10_000),
                config: Some(crate::gdsm::paper_10k()),
            },
        )
    };
    let id = create("Admission with cold history").await.unwrap();
    let now = Utc::now().timestamp();
    let mut held = market("admission-held", "admission-held", now);
    store::add_market(&pool, owner, id, listed(&held))
        .await
        .unwrap();
    store::set_status(&pool, owner, id, true).await.unwrap();
    held.book_ts = now - 25;
    store::apply_snaps(&pool, None, "worker", id, &[held.clone()], now - 25)
        .await
        .unwrap();
    // The first event step splits the strategy and records one real fill.
    held.book_ts = now;
    held.trades = vec![print("admission-fill", Leg::Yes, now - 3, 5)];
    assert_eq!(
        apply(&pool, id, &[held], false)
            .await
            .report
            .new_fills
            .len(),
        1
    );
    let cancelled = crate::gdsm::RestingOrder {
        condition_id: "admission-held".into(),
        status: OrderStatus::Cancelled,
        ..Default::default()
    };
    sqlx::query(
        "WITH fill AS (SELECT payload FROM gdsm_journal WHERE strategy_id = $1 AND kind = 'fill' LIMIT 1),
         journal AS (
            INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload, engine_history_seq)
            SELECT $2, $1, 'fill', $1::text || ':cold-' || i,
                   fill.payload || jsonb_build_object('id', 'cold-' || i), nextval('gdsm_history_seq')
            FROM fill, generate_series(1, 40000) i),
         keys AS (
            INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
            SELECT $1, $2, 'fill_keys', 'cold-key-' || i, 'null'::jsonb FROM generate_series(1, 80000) i)
         INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
         SELECT $1, $2, 'order', 'cold-order-' || i,
                $3::jsonb || jsonb_build_object('id', 'cold-order-' || i, 'placed_ts', 1700000000 + i)
         FROM generate_series(1, 10000) i",
    )
    .bind(id)
    .bind(owner)
    .bind(sqlx::types::Json(&cancelled))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE gdsm_journal")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ANALYZE gdsm_engine_history")
        .execute(&pool)
        .await
        .unwrap();
    let cold_rows = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM gdsm_engine_history WHERE strategy_id = $1),
                    (SELECT count(*) FROM gdsm_journal WHERE strategy_id = $1)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let before = load(&pool, id).await;
    let rows_before = cold_rows().await;
    assert_eq!(before.engine.fills.len(), 40_001);

    let worker_started = Instant::now();
    store::add_market_worker(
        &pool,
        id,
        listed(&market("admission-worker", "worker", now)),
    )
    .await
    .unwrap();
    let worker = worker_started.elapsed();
    // The owner's manual path still hydrates the archive; it is the yardstick.
    let manual_started = Instant::now();
    store::add_market(
        &pool,
        owner,
        id,
        listed(&market("admission-manual", "manual", now)),
    )
    .await
    .unwrap();
    let manual = manual_started.elapsed();
    eprintln!("worker admission {worker:?}, fully hydrated admission {manual:?}");
    assert!(
        worker * 3 < manual,
        "worker admission scaled with cold history: {worker:?} against {manual:?}"
    );

    let after = load(&pool, id).await;
    assert_eq!(cold_rows().await, rows_before);
    assert_eq!(after.universe.len(), 3);
    assert_eq!(after.engine.fills.len(), before.engine.fills.len());
    assert_eq!(after.engine.fill_keys, before.engine.fill_keys);
    assert_eq!(after.engine.orders.len(), before.engine.orders.len());
    assert_eq!(
        after.engine.markets["admission-held"].yes_shares,
        Decimal::from(5)
    );
    assert_eq!(after.engine.capital, before.engine.capital);
    assert!(after.engine.capital.identity_ok());
    assert_eq!(after.engine.obligation_routes.len(), 1);
    let split: bool = sqlx::query_scalar(
        "SELECT engine_state ? 'history_version' FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(split);

    // A strategy the event path never touched is admitted as before, unsplit.
    let legacy = create("Admission without event history").await.unwrap();
    store::add_market(
        &pool,
        owner,
        legacy,
        listed(&market("legacy-first", "legacy", now)),
    )
    .await
    .unwrap();
    store::set_status(&pool, owner, legacy, true).await.unwrap();
    store::add_market_worker(
        &pool,
        legacy,
        listed(&market("legacy-worker", "legacy-worker", now)),
    )
    .await
    .unwrap();
    let (unsplit, listed_markets): (bool, i32) = sqlx::query_as(
        "SELECT NOT (engine_state ? 'history_version'), jsonb_array_length(engine_state->'universe')
         FROM gdsm_strategies WHERE id = $1",
    )
    .bind(legacy)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(unsplit);
    assert_eq!(listed_markets, 2);
    sqlx::query("UPDATE gdsm_strategies SET status = 'stopped' WHERE id = ANY($1)")
        .bind([id, legacy])
        .execute(&pool)
        .await
        .unwrap();
}
