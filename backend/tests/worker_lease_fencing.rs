//! Fencing: a worker that lost the trading lease cannot commit another trading change,
//! even mid-tick (`pommarket_test` only). Separate binary: it installs a process-wide
//! worker identity.

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, set_status, CreateGdsm, ListedMarket, QuoteMode,
    SimMode,
};
use pommarket::worker_lease::{self, WorkerIdentity, TRADING_LEASE};
use rust_decimal::Decimal;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

#[tokio::test]
async fn old_worker_cannot_trade_after_losing_the_lease() {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let migration = connect(&urls.migration).await.unwrap();
    test_support::ensure_local_test_login_roles(&migration).await;
    let worker = connect(&urls.worker).await.unwrap();
    // Clear a lease left by an earlier failed run of this test (test DB only).
    sqlx::query("DELETE FROM worker_leases WHERE lease_name = $1")
        .bind(TRADING_LEASE)
        .execute(&migration)
        .await
        .unwrap();

    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Lease','x','user','active',now()) RETURNING id",
    )
    .bind(format!("lease-{}@example.com", Uuid::new_v4()))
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
    let app = connect(&urls.app).await.unwrap();
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("lease-{}", Uuid::new_v4()),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(pommarket::gdsm::paper_10k()),
        },
    )
    .await
    .unwrap();
    let t0 = Utc::now().timestamp();
    let snap = rich_snap(t0);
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
            neg_risk: false,
            closed: false,
        },
    )
    .await
    .unwrap();
    set_status(&app, user, id, true).await.unwrap();

    let me = worker_lease::install(WorkerIdentity::generate("test-old"));
    worker_lease::acquire_blocking(&worker, me).await;
    assert!(worker_lease::held());
    let r = apply_snaps(&worker, None, "worker", id, std::slice::from_ref(&snap), t0)
        .await
        .unwrap();
    assert!(!r.placed.is_empty(), "the lease holder trades");

    // Another instance takes over (our lease expired while we were stalled).
    sqlx::query(
        "UPDATE worker_leases SET instance_id = 'new-instance', version = 'test-new', acquired_at = now(),
            heartbeat_at = now(), expires_at = now() + interval '30 seconds', released_at = NULL
         WHERE lease_name = $1",
    )
    .bind(TRADING_LEASE)
    .execute(&migration)
    .await
    .unwrap();
    let seq_before: Option<i64> = sqlx::query_scalar(
        "SELECT (engine_state->'engine'->>'seq')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    let err = apply_snaps(
        &worker,
        None,
        "worker",
        id,
        std::slice::from_ref(&snap),
        t0 + 5,
    )
    .await
    .unwrap_err();
    assert!(err.contains("does not hold the trading lease"), "{err}");
    assert!(!worker_lease::held(), "trading paused locally");
    let seq_after: Option<i64> = sqlx::query_scalar(
        "SELECT (engine_state->'engine'->>'seq')::bigint FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(
        seq_before, seq_after,
        "nothing was committed by the old worker"
    );
    // Renewal fails too: the old instance cannot extend the new holder's lease.
    assert!(!worker_lease::renew(&worker, me, TRADING_LEASE, 30)
        .await
        .unwrap());
    // And it cannot release the new holder's lease.
    assert!(!worker_lease::release(&worker, me, TRADING_LEASE)
        .await
        .unwrap());
    let holder = worker_lease::current_holder(&worker, TRADING_LEASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(holder.instance_id, "new-instance");
    sqlx::query("DELETE FROM worker_leases WHERE lease_name = $1")
        .bind(TRADING_LEASE)
        .execute(&migration)
        .await
        .unwrap();
}
