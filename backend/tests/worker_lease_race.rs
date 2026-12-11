//! Takeover race: a trading transaction that passed the lease check holds the lease row
//! until it ends, so a takeover by another worker waits for it, and the old holder's next
//! check fails (`pommarket_test` only). Separate binary: it installs a process-wide worker
//! identity.

mod test_support;

use pommarket::db::{connect, migrate};
use pommarket::worker_lease::{self, WorkerIdentity, TRADING_LEASE};
use std::time::Duration;
use test_support::local_pommarket_test_urls;

#[tokio::test]
async fn a_takeover_waits_for_the_old_holders_open_trading_transaction() {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let migration = connect(&urls.migration).await.unwrap();
    test_support::ensure_local_test_login_roles(&migration).await;
    let worker = connect(&urls.worker).await.unwrap();
    sqlx::query("DELETE FROM worker_leases WHERE lease_name = $1")
        .bind(TRADING_LEASE)
        .execute(&migration)
        .await
        .unwrap();

    let old = worker_lease::install(WorkerIdentity::generate("test-old"));
    worker_lease::acquire_blocking(&worker, old).await;
    // The old holder stalls: its lease is about to expire.
    sqlx::query("UPDATE worker_leases SET expires_at = clock_timestamp() + interval '2 seconds' WHERE lease_name = $1")
        .bind(TRADING_LEASE)
        .execute(&migration)
        .await
        .unwrap();

    // A trading transaction passes the lease check while the lease is still valid.
    let mut tx = worker.begin().await.unwrap();
    worker_lease::ensure_held(&mut tx)
        .await
        .expect("lease still valid");

    // The lease expires while that transaction is still open, and a new worker tries to
    // take over. The takeover must wait for the open transaction, not commit around it.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    let new = WorkerIdentity::generate("test-new");
    let pool = worker.clone();
    let takeover =
        tokio::spawn(
            async move { worker_lease::try_acquire(&pool, &new, TRADING_LEASE, 30).await },
        );
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(
        !takeover.is_finished(),
        "a takeover committed while the old holder's trading transaction was open"
    );

    tx.commit().await.unwrap();
    let acquired = tokio::time::timeout(Duration::from_secs(10), takeover)
        .await
        .expect("takeover finished after the old transaction ended")
        .unwrap()
        .unwrap();
    assert!(
        acquired,
        "the new worker holds the lease once the old transaction ended"
    );

    // The old holder's next trading transaction is refused.
    let mut tx = worker.begin().await.unwrap();
    let err = worker_lease::ensure_held(&mut tx).await.unwrap_err();
    assert!(err.contains("does not hold the trading lease"), "{err}");
    tx.rollback().await.unwrap();
    assert!(!worker_lease::held());

    sqlx::query("DELETE FROM worker_leases WHERE lease_name = $1")
        .bind(TRADING_LEASE)
        .execute(&migration)
        .await
        .unwrap();
}
