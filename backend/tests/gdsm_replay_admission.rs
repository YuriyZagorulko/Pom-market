//! Global replay admission and queue semantics.
//!
//! `GDSM_REPLAY_MAX_CONCURRENT_JOBS` limits **actively running** jobs only. Queued `ready` jobs
//! never consume a slot, admission and claiming are atomic (one transaction: advisory lock +
//! capacity check + `FOR UPDATE SKIP LOCKED` claim), expired leases are reclaimable, and a
//! fenced worker can neither renew the lease nor write progress of a run another worker
//! reclaimed.
//!
//! These tests need the local `pommarket_test` database on 127.0.0.1:5440:
//!
//! ```text
//! cargo test --test gdsm_replay_admission -- --ignored --test-threads=1
//! ```

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_replay::{
    claim_run, count_active_replay_jobs, get_run_worker, queue_replay_from_config, touch_lock,
    update_running_progress, DEFAULT_LOCK_STALE_SECS,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

fn config_with(from_ms: i64) -> Value {
    json!({
        "capital": "1000",
        "markets": [{
            "condition_id": "c-admission",
            "yes_token": "yes-0",
            "no_token": "no-0",
            "title": "c-admission",
            "end_ts": 1_900_000_000_i64,
        }],
        "from_ms": from_ms,
        "to_ms": from_ms + 100_000,
        "sources": ["polymarket_clob/l2_capture"],
        "playback_speed": "max",
        "replay_integrity_mode": "gap_aware",
    })
}

async fn boot() -> PgPool {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    connect(&urls.migration)
        .await
        .expect("connect pommarket_test")
}

async fn new_user(pool: &PgPool) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.expect("admin tx");
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'replay-admission', 'active') RETURNING id",
    )
    .bind(format!("replay-admission-{}@test.local", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .expect("insert user");
    tx.commit().await.expect("commit user");
    id
}

/// Queue one replay job for a **fresh** user: submission keeps at most one active run per user,
/// so a queue of N jobs needs N users (this is how a real queue is built).
async fn queue(pool: &PgPool) -> Uuid {
    let user = new_user(pool).await;
    queue_replay_from_config(pool, user, &config_with(1_700_000_000_000))
        .await
        .expect("queue replay")
}

async fn set_created_at(pool: &PgPool, run_id: Uuid, seconds_ago: i64) {
    sqlx::query(
        "UPDATE gdsm_replay_runs SET created_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(run_id)
    .bind(seconds_ago as f64)
    .execute(pool)
    .await
    .expect("set created_at");
}

const MY_RUNS: &str = "user_id IN (SELECT id FROM users \
                       WHERE email LIKE 'replay-admission-%@test.local')";

async fn counts(pool: &PgPool) -> (i64, i64) {
    let mut out = [0i64; 2];
    for (index, status) in ["ready", "running"].iter().enumerate() {
        out[index] = sqlx::query_scalar::<_, i64>(&format!(
            "SELECT COUNT(*) FROM gdsm_replay_runs WHERE status = $1 AND {MY_RUNS}"
        ))
        .bind(status)
        .fetch_one(pool)
        .await
        .expect("count runs");
    }
    (out[0], out[1])
}

async fn finish(pool: &PgPool, run_id: Uuid, worker: &str) {
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET status = 'completed', worker_id = NULL, locked_at = NULL
          WHERE id = $1 AND worker_id = $2",
    )
    .bind(run_id)
    .bind(worker)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1, "fenced completion");
}

async fn finish_any(pool: &PgPool, run_id: Uuid) {
    sqlx::query(
        "UPDATE gdsm_replay_runs SET status = 'completed', worker_id = NULL, locked_at = NULL
          WHERE id = $1",
    )
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn expire_lease(pool: &PgPool, run_id: Uuid) {
    sqlx::query(
        "UPDATE gdsm_replay_runs SET locked_at = now() - interval '30 minutes' WHERE id = $1",
    )
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Clear this suite's leftovers from an earlier failed run: a leftover `running` row with a fresh
/// lease would hold a global execution slot and poison every later capacity assertion.
async fn reset_my_runs(pool: &PgPool) {
    sqlx::query(&format!(
        "UPDATE gdsm_replay_runs SET status = 'completed', worker_id = NULL, locked_at = NULL
          WHERE status IN ('ready', 'running') AND {MY_RUNS}"
    ))
    .execute(pool)
    .await
    .expect("reset admission runs");
}

/// Quarantine pre-existing claimable rows from other suites so they neither consume a global
/// execution slot nor compete with this test's queue. Restored by [`unpark`].
async fn park_claimable_runs(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "UPDATE gdsm_replay_runs SET status = 'paused', worker_id = NULL, locked_at = NULL
          WHERE status IN ('ready', 'running')
            AND user_id NOT IN (SELECT id FROM users
                                 WHERE email LIKE 'replay-admission-%@test.local')
          RETURNING id",
    )
    .fetch_all(pool)
    .await
    .expect("park claimable runs")
}

async fn unpark(pool: &PgPool, parked: &[Uuid]) {
    for id in parked {
        sqlx::query(
            "UPDATE gdsm_replay_runs SET status = 'ready' WHERE id = $1 AND status = 'paused'",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Clean, fully idle global state: no leftover rows of this suite, no foreign claimable rows and
/// — asserted — zero executing jobs, so the capacity assertions below are meaningful.
async fn prepare(pool: &PgPool) -> Vec<Uuid> {
    reset_my_runs(pool).await;
    let parked = park_claimable_runs(pool).await;
    let running = count_active_replay_jobs(pool, DEFAULT_LOCK_STALE_SECS)
        .await
        .expect("count active replay jobs");
    assert_eq!(
        running, 0,
        "global execution slots must be free before the test starts"
    );
    parked
}

async fn seed_queue(pool: &PgPool, count: usize) -> Vec<Uuid> {
    let mut queued = Vec::new();
    for index in 0..count {
        let run_id = queue(pool).await;
        set_created_at(pool, run_id, 300 - index as i64).await;
        queued.push(run_id);
    }
    queued
}

async fn reset_queue(pool: &PgPool) {
    sqlx::query(&format!(
        "UPDATE gdsm_replay_runs SET status = 'completed', worker_id = NULL, locked_at = NULL
          WHERE status IN ('ready', 'running') AND {MY_RUNS}"
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// Claim in a loop until the global limit rejects; returns the ids actually claimed.
///
/// A worker re-claiming its **own** live run is a batch continuation, not a second claim: it
/// returns the same id and the loop stops.
async fn run_claims(pool: PgPool, worker: &'static str, capacity: usize) -> Vec<Uuid> {
    let mut claimed: Vec<Uuid> = Vec::new();
    for _ in 0..8 {
        match claim_run(&pool, worker, DEFAULT_LOCK_STALE_SECS, capacity)
            .await
            .unwrap()
        {
            Some(claim) if claimed.contains(&claim.id) => break,
            Some(claim) => claimed.push(claim.id),
            None => break,
        }
    }
    claimed
}

async fn cleanup_test_runs(pool: &PgPool) {
    sqlx::query(&format!("DELETE FROM gdsm_replay_runs WHERE {MY_RUNS}"))
        .execute(pool)
        .await
        .expect("cleanup admission runs");
}

/// One worker, one job: the queued job is claimed once and never twice.
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn one_worker_claims_one_queued_job() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    let run_id = queue(&pool).await;

    let claim = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("queued job is claimable");
    assert_eq!(claim.id, run_id);
    // The owner may re-claim its own run (batch continuation); another worker may not.
    let resumed = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("the owning worker may resume its own run");
    assert_eq!(resumed.id, run_id);
    assert!(
        claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, 1)
            .await
            .unwrap()
            .is_none(),
        "a fresh lease must not be stolen and capacity one keeps one execution"
    );
    finish(&pool, run_id, "worker-a").await;
    assert_eq!(counts(&pool).await, (0, 0));

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// One worker, five queued jobs, capacity one: admitted one at a time in FIFO order, each start
/// happening only after the previous job reached a terminal state.
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn five_queued_jobs_run_sequentially_at_capacity_one() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    let queued = seed_queue(&pool, 5).await;
    assert_eq!(counts(&pool).await, (5, 0), "all five wait in the queue");

    for (step, expected) in queued.iter().enumerate() {
        let claim = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("job {step} must be admitted after the previous finished"));
        assert_eq!(counts(&pool).await.1, 1, "never more than one running job");
        assert_eq!(&claim.id, expected, "FIFO order is preserved");
        finish(&pool, claim.id, "worker-a").await;
        assert_eq!(
            counts(&pool).await.1,
            0,
            "the slot is released when the job finishes"
        );
    }
    assert_eq!(counts(&pool).await, (0, 0));
    assert!(
        claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
            .await
            .unwrap()
            .is_none(),
        "an empty queue admits nothing"
    );

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// Ten ready jobs with capacity one: exactly one becomes `running`, nine stay queued, and the
/// queue does not hold the slot (regression for the old `ready`-counting gate).
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn queued_jobs_do_not_consume_the_concurrency_slot() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    seed_queue(&pool, 10).await;
    assert_eq!(counts(&pool).await, (10, 0));
    assert_eq!(
        count_active_replay_jobs(&pool, DEFAULT_LOCK_STALE_SECS)
            .await
            .unwrap(),
        0,
        "queued jobs are not executing, so occupancy is zero"
    );

    let claim = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("a deep queue must still admit one job");
    assert_eq!(counts(&pool).await, (9, 1));
    assert_eq!(
        count_active_replay_jobs(&pool, DEFAULT_LOCK_STALE_SECS)
            .await
            .unwrap(),
        1,
        "only the executing job is counted"
    );
    assert!(
        claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, 1)
            .await
            .unwrap()
            .is_none(),
        "capacity one rejects a second worker while the first is running"
    );

    finish(&pool, claim.id, "worker-a").await;
    let next = claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("the next queued job starts automatically");
    assert_ne!(next.id, claim.id);

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// Capacity two admits two concurrent jobs (and only two).
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn capacity_two_admits_two_workers() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    seed_queue(&pool, 5).await;
    let first = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 2)
        .await
        .unwrap()
        .expect("first slot");
    let second = claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, 2)
        .await
        .unwrap()
        .expect("second slot");
    assert_ne!(first.id, second.id, "no duplicate claim");
    assert!(
        claim_run(&pool, "worker-c", DEFAULT_LOCK_STALE_SECS, 2)
            .await
            .unwrap()
            .is_none(),
        "a third job exceeds the global limit of two"
    );
    assert_eq!(counts(&pool).await, (3, 2));

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// A crashed worker's expired lease frees its slot, and the abandoned run stays reclaimable.
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn expired_lease_frees_the_slot() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    let crashed = queue(&pool).await;
    let claimed = claim_run(&pool, "worker-crashed", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("first job");
    assert_eq!(claimed.id, crashed);
    expire_lease(&pool, crashed).await;
    assert_eq!(
        count_active_replay_jobs(&pool, DEFAULT_LOCK_STALE_SECS)
            .await
            .unwrap(),
        0,
        "a stale lease no longer occupies a slot"
    );
    // The stale run itself is reclaimed (recovery), not skipped.
    let recovered = claim_run(&pool, "worker-recovery", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("expired lease is reclaimable");
    assert_eq!(recovered.id, crashed);

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// A fenced worker cannot renew the lease nor write progress of a run another worker reclaimed.
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn stale_worker_cannot_update_a_reclaimed_run() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    let run_id = queue(&pool).await;
    claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("worker-a claims");
    expire_lease(&pool, run_id).await;
    let reclaimed = claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, 1)
        .await
        .unwrap()
        .expect("worker-b reclaims the expired lease");
    assert_eq!(reclaimed.id, run_id);

    let stale_touch = sqlx::query(
        "UPDATE gdsm_replay_runs SET locked_at = now() WHERE id = $1 AND worker_id = $2",
    )
    .bind(run_id)
    .bind("worker-a")
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(stale_touch.rows_affected(), 0, "stale heartbeat is fenced");
    assert!(
        touch_lock(&pool, run_id, "worker-a").await.is_err(),
        "a fenced worker must be told it lost the lease"
    );
    assert!(
        update_running_progress(&pool, run_id, "worker-a", &json!({"status": "running"}))
            .await
            .is_err(),
        "stale worker cannot write progress into a reclaimed run"
    );
    // The current owner still works.
    touch_lock(&pool, run_id, "worker-b").await.unwrap();
    assert_eq!(
        get_run_worker(&pool, run_id)
            .await
            .unwrap()
            .expect("run exists")
            .status,
        "running"
    );
    let owner: Option<String> =
        sqlx::query_scalar("SELECT worker_id FROM gdsm_replay_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner.as_deref(), Some("worker-b"));

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

/// Two independent worker processes (separate DB sessions) racing for the queue never
/// oversubscribe and never claim the same row twice.
#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn concurrent_workers_never_oversubscribe_or_double_claim() {
    let pool = boot().await;
    let parked = prepare(&pool).await;
    let urls = local_pommarket_test_urls();

    for capacity in [1usize, 2usize] {
        let queued = seed_queue(&pool, 6).await;
        // Two independent sessions simulate two worker processes: the advisory lock is
        // database-global, so it serializes admission across both of them.
        let pool_a = connect(&urls.migration).await.expect("worker pool a");
        let pool_b = connect(&urls.migration).await.expect("worker pool b");
        let a = tokio::spawn(run_claims(pool_a, "worker-a", capacity));
        let b = tokio::spawn(run_claims(pool_b, "worker-b", capacity));
        let mut claimed = a.await.unwrap();
        claimed.extend(b.await.unwrap());

        let unique: std::collections::HashSet<Uuid> = claimed.iter().copied().collect();
        assert_eq!(unique.len(), claimed.len(), "no duplicate claim");
        assert_eq!(
            claimed.len(),
            capacity,
            "capacity {capacity}: exactly {capacity} jobs may execute concurrently"
        );
        let (ready, running) = counts(&pool).await;
        assert_eq!(running, capacity as i64, "the limit is fully used");
        assert_eq!(ready, 6 - capacity as i64, "the rest stays queued");
        for id in &claimed {
            assert!(queued.contains(id), "only queued rows can be claimed");
            finish_any(&pool, *id).await;
        }
        assert_eq!(counts(&pool).await.1, 0, "slots are released");
        reset_queue(&pool).await;
    }

    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}
