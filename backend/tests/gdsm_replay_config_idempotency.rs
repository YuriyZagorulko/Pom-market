//! Historical Replay submission idempotency, lease fencing and stall detection.
//!
//! Unit tests run everywhere. The `#[ignore]`d tests need the local
//! `pommarket_test` database on 127.0.0.1:5440 (they run the real migrations,
//! including `0068_gdsm_replay_config_idempotency.sql`):
//!
//! ```text
//! cargo test --test gdsm_replay_config_idempotency -- --ignored
//! ```

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_replay::{
    assess_run_health, claim_run, config_fingerprint, create_or_get_active_run, create_run,
    get_run, patch_run, queue_replay_from_config, run_status_worker, set_user_status, touch_lock,
    CreateRunOptions, RunHealth, RunHealthInput, DEFAULT_LOCK_STALE_SECS,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

fn config_with(capital: &str, from_ms: i64, to_ms: i64, markets: &[&str]) -> Value {
    json!({
        "capital": capital,
        "markets": markets
            .iter()
            .enumerate()
            .map(|(index, condition_id)| json!({
                "condition_id": condition_id,
                "yes_token": format!("yes-{index}"),
                "no_token": format!("no-{index}"),
                "title": condition_id,
                "end_ts": 1_900_000_000_i64 + index as i64,
            }))
            .collect::<Vec<_>>(),
        "from_ms": from_ms,
        "to_ms": to_ms,
        "sources": ["polymarket_clob/l2_capture"],
        "playback_speed": "max",
        "replay_integrity_mode": "gap_aware",
    })
}

fn base_config() -> Value {
    config_with(
        "1000",
        1_700_000_000_000,
        1_700_000_100_000,
        &["c-a", "c-b"],
    )
}

async fn boot() -> (PgPool, String) {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let pool = connect(&urls.migration)
        .await
        .expect("connect pommarket_test");
    (pool, urls.migration)
}

async fn new_user(pool: &PgPool) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.expect("admin tx");
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'replay-idem', 'active') RETURNING id",
    )
    .bind(format!("replay-idem-{}@test.local", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .expect("insert user");
    tx.commit().await.expect("commit user");
    id
}

async fn active_runs(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_runs
         WHERE user_id = $1 AND status IN ('draft', 'ready', 'running', 'paused')",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .expect("count active runs")
}

async fn all_runs(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gdsm_replay_runs WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("count runs")
}

async fn set_status(pool: &PgPool, user: Uuid, run_id: Uuid, status: &str) {
    sqlx::query("UPDATE gdsm_replay_runs SET status = $2 WHERE id = $1 AND user_id = $3")
        .bind(run_id)
        .bind(status)
        .bind(user)
        .execute(pool)
        .await
        .expect("force status");
}

/// Delete runs created by this test file so the shared `pommarket_test` database does
/// not leave claimable rows that break other replay suites (which use the global
/// `claim_run` picker).
async fn cleanup_test_runs(pool: &PgPool) {
    sqlx::query(
        "DELETE FROM gdsm_replay_runs
          WHERE user_id IN (SELECT id FROM users
                             WHERE email LIKE 'replay-idem-%@test.local'
                                OR email LIKE 'replay-catalog-%@test.local')",
    )
    .execute(pool)
    .await
    .expect("cleanup test runs");
}
#[test]
fn identical_configs_share_fingerprint() {
    let a = base_config();
    let b = base_config();
    assert_eq!(
        config_fingerprint(&a).unwrap(),
        config_fingerprint(&b).unwrap()
    );
}

#[test]
fn materially_different_configs_have_different_fingerprints() {
    let base = config_fingerprint(&base_config()).unwrap();
    for other in [
        config_with(
            "2000",
            1_700_000_000_000,
            1_700_000_100_000,
            &["c-a", "c-b"],
        ),
        config_with(
            "1000",
            1_600_000_000_000,
            1_700_000_100_000,
            &["c-a", "c-b"],
        ),
        config_with(
            "1000",
            1_700_000_000_000,
            1_700_000_900_000,
            &["c-a", "c-b"],
        ),
        config_with("1000", 1_700_000_000_000, 1_700_000_100_000, &["c-a"]),
        config_with(
            "1000",
            1_700_000_000_000,
            1_700_000_100_000,
            &["c-a", "c-c"],
        ),
    ] {
        assert_ne!(base, config_fingerprint(&other).unwrap());
    }
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn concurrent_identical_launches_return_one_run() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let pool = pool.clone();
        let config = config.clone();
        handles.push(tokio::spawn(async move {
            queue_replay_from_config(&pool, user, &config).await
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.expect("join").expect("launch"));
    }
    assert_eq!(
        ids[0], ids[1],
        "concurrent identical launches must converge"
    );
    assert_eq!(active_runs(&pool, user).await, 1);
    assert_eq!(all_runs(&pool, user).await, 1);
    let row = get_run(&pool, user, ids[0]).await.unwrap().expect("row");
    assert_eq!(row.status, "ready");
    assert!(row.config_fingerprint.is_some());
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn many_concurrent_identical_launches_return_one_run() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let mut handles = Vec::new();
    for _ in 0..12 {
        let pool = pool.clone();
        let config = config.clone();
        handles.push(tokio::spawn(async move {
            queue_replay_from_config(&pool, user, &config).await
        }));
    }
    let mut ids = std::collections::BTreeSet::new();
    for handle in handles {
        ids.insert(handle.await.expect("join").expect("launch"));
    }
    assert_eq!(
        ids.len(),
        1,
        "every concurrent launch must return the same run"
    );
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn identical_configs_from_different_users_are_separate() {
    let (pool, _) = boot().await;
    let first = new_user(&pool).await;
    let second = new_user(&pool).await;
    let config = base_config();
    let a = queue_replay_from_config(&pool, first, &config)
        .await
        .unwrap();
    let b = queue_replay_from_config(&pool, second, &config)
        .await
        .unwrap();
    assert_ne!(a, b);
    assert_eq!(active_runs(&pool, first).await, 1);
    assert_eq!(active_runs(&pool, second).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn different_capital_creates_separate_runs() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let first = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    let second = queue_replay_from_config(
        &pool,
        user,
        &config_with(
            "2000",
            1_700_000_000_000,
            1_700_000_100_000,
            &["c-a", "c-b"],
        ),
    )
    .await
    .unwrap();
    assert_ne!(first, second);
    assert_eq!(active_runs(&pool, user).await, 2);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn different_date_range_creates_separate_runs() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let first = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    let second = queue_replay_from_config(
        &pool,
        user,
        &config_with(
            "1000",
            1_600_000_000_000,
            1_700_000_100_000,
            &["c-a", "c-b"],
        ),
    )
    .await
    .unwrap();
    assert_ne!(first, second);
    assert_eq!(active_runs(&pool, user).await, 2);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn different_market_sets_create_separate_runs() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let first = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    let second = queue_replay_from_config(
        &pool,
        user,
        &config_with("1000", 1_700_000_000_000, 1_700_000_100_000, &["c-a"]),
    )
    .await
    .unwrap();
    assert_ne!(first, second);
    assert_eq!(active_runs(&pool, user).await, 2);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn existing_active_run_is_reused_by_duplicate_launch() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let run_id = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    let outcome = create_or_get_active_run(
        &pool,
        user,
        &config,
        CreateRunOptions {
            queue_now: true,
            tape_fingerprint: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.id, run_id);
    assert!(outcome.existing);
    assert_eq!(outcome.status, "ready");
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn completed_run_allows_new_launch() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let first = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    set_status(&pool, user, first, "completed").await;
    let second = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    assert_ne!(
        first, second,
        "a completed run must not block a new submission"
    );
    assert_eq!(active_runs(&pool, user).await, 1);
    assert_eq!(all_runs(&pool, user).await, 2);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn failed_run_allows_new_launch() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let first = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    set_status(&pool, user, first, "failed").await;
    let second = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn paused_run_blocks_new_launch_and_is_not_auto_resumed() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let run_id = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    set_status(&pool, user, run_id, "running").await;
    assert!(set_user_status(&pool, user, run_id, &["running"], "paused")
        .await
        .unwrap());
    let duplicate = create_or_get_active_run(
        &pool,
        user,
        &config,
        CreateRunOptions {
            queue_now: true,
            tape_fingerprint: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(duplicate.id, run_id);
    assert!(duplicate.existing);
    assert_eq!(
        duplicate.status, "paused",
        "duplicate launch must not resume"
    );
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn stopped_run_allows_new_launch() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let first = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    set_status(&pool, user, first, "running").await;
    assert!(set_user_status(&pool, user, first, &["running"], "stopped")
        .await
        .unwrap());
    let second = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    assert_ne!(first, second);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn draft_is_promoted_by_launch_in_one_step() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let draft = create_or_get_active_run(&pool, user, &config, CreateRunOptions::default())
        .await
        .unwrap();
    assert!(!draft.existing);
    assert_eq!(draft.status, "draft");
    let launched = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    assert_eq!(launched, draft.id);
    let row = get_run(&pool, user, draft.id).await.unwrap().expect("row");
    assert_eq!(row.status, "ready");
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn unique_index_blocks_a_second_active_row() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let run_id = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    let row = get_run(&pool, user, run_id).await.unwrap().expect("row");
    let fingerprint = row.config_fingerprint.expect("fingerprint");
    // Bypass the application helper entirely: the database itself must refuse.
    let err = sqlx::query(
        "INSERT INTO gdsm_replay_runs (user_id, status, config, config_fingerprint, progress)
         VALUES ($1, 'ready', $2, $3, '{}'::jsonb)",
    )
    .bind(user)
    .bind(&config)
    .bind(&fingerprint)
    .execute(&pool)
    .await
    .expect_err("duplicate active fingerprint must violate the unique index");
    let code = err
        .as_database_error()
        .and_then(|db| db.code())
        .map(|c| c.to_string());
    assert_eq!(
        code.as_deref(),
        Some("23505"),
        "expected unique violation, got {err}"
    );
    assert_eq!(active_runs(&pool, user).await, 1);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn terminal_run_with_same_fingerprint_does_not_block_the_index() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let config = base_config();
    let first = queue_replay_from_config(&pool, user, &config)
        .await
        .unwrap();
    let fingerprint = get_run(&pool, user, first)
        .await
        .unwrap()
        .unwrap()
        .config_fingerprint
        .expect("fingerprint");
    set_status(&pool, user, first, "completed").await;
    // Same fingerprint, terminal status: allowed by the partial index.
    sqlx::query(
        "INSERT INTO gdsm_replay_runs (user_id, status, config, config_fingerprint, progress)
         VALUES ($1, 'ready', $2, $3, '{}'::jsonb)",
    )
    .bind(user)
    .bind(&config)
    .bind(&fingerprint)
    .execute(&pool)
    .await
    .expect("terminal run must not block a new active run");
    assert_eq!(active_runs(&pool, user).await, 1);
    assert_eq!(all_runs(&pool, user).await, 2);
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn editing_a_draft_moves_its_fingerprint() {
    let (pool, _) = boot().await;
    let user = new_user(&pool).await;
    let draft = create_run(&pool, user, &base_config()).await.unwrap();
    let original = get_run(&pool, user, draft)
        .await
        .unwrap()
        .unwrap()
        .config_fingerprint
        .expect("fingerprint");
    let edited = config_with("5000", 1_700_000_000_000, 1_700_000_100_000, &["c-a"]);
    assert!(patch_run(&pool, user, draft, None, Some(&edited), None)
        .await
        .unwrap());
    let moved = get_run(&pool, user, draft)
        .await
        .unwrap()
        .unwrap()
        .config_fingerprint
        .expect("fingerprint");
    assert_ne!(original, moved);
    // A launch of the edited config reuses the same draft instead of inserting a twin.
    let launched = queue_replay_from_config(&pool, user, &edited)
        .await
        .unwrap();
    assert_eq!(launched, draft);
    assert_eq!(active_runs(&pool, user).await, 1);
}

/// Park (claim) every claimable run so `claim_run` targeting is deterministic.
/// Restore with [`unpark`].
async fn park_claimable_runs(pool: &PgPool) -> Vec<Uuid> {
    let mut parked = Vec::new();
    for _ in 0..512 {
        match claim_run(pool, "test-parker", DEFAULT_LOCK_STALE_SECS, usize::MAX)
            .await
            .unwrap()
        {
            Some(claim) => parked.push(claim.id),
            None => break,
        }
    }
    parked
}

async fn unpark(pool: &PgPool, parked: &[Uuid]) {
    for id in parked {
        sqlx::query(
            "UPDATE gdsm_replay_runs
                SET status = 'ready', worker_id = NULL, locked_at = NULL
              WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// Simulate a worker holding the lease without relying on the global picker.
async fn force_claim(pool: &PgPool, user: Uuid, run_id: Uuid, worker: &str) {
    sqlx::query(
        "UPDATE gdsm_replay_runs
            SET status = 'running', worker_id = $2, locked_at = now(),
                started_at = COALESCE(started_at, now())
          WHERE id = $1 AND user_id = $3",
    )
    .bind(run_id)
    .bind(worker)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn claim_does_not_steal_a_run_whose_lease_is_fresh() {
    let (pool, _) = boot().await;
    let parked = park_claimable_runs(&pool).await;
    let user = new_user(&pool).await;
    let run_id = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    let claim = claim_run(&pool, "worker-a", DEFAULT_LOCK_STALE_SECS, usize::MAX)
        .await
        .unwrap()
        .expect("worker-a claims the queued run");
    assert_eq!(claim.id, run_id);
    assert!(
        claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, usize::MAX)
            .await
            .unwrap()
            .is_none(),
        "a fresh lease must not be stolen"
    );
    // Heartbeats keep it that way.
    touch_lock(&pool, run_id, "worker-a").await.unwrap();
    assert!(
        claim_run(&pool, "worker-b", DEFAULT_LOCK_STALE_SECS, usize::MAX)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        run_status_worker(&pool, run_id).await.unwrap().as_deref(),
        Some("running")
    );
    let owner: Option<String> =
        sqlx::query_scalar("SELECT worker_id FROM gdsm_replay_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner.as_deref(), Some("worker-a"));
    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn claim_reclaims_a_run_whose_lease_expired() {
    let (pool, _) = boot().await;
    let parked = park_claimable_runs(&pool).await;
    let user = new_user(&pool).await;
    let run_id = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    force_claim(&pool, user, run_id, "worker-crashed").await;
    // Simulate a dead worker: status running, lease far in the past.
    sqlx::query(
        "UPDATE gdsm_replay_runs SET locked_at = now() - interval '30 minutes' WHERE id = $1",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    let reclaimed = claim_run(
        &pool,
        "worker-recovery",
        DEFAULT_LOCK_STALE_SECS,
        usize::MAX,
    )
    .await
    .unwrap()
    .expect("a stale lease must be reclaimable");
    assert_eq!(reclaimed.id, run_id);
    let owner: Option<String> =
        sqlx::query_scalar("SELECT worker_id FROM gdsm_replay_runs WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(owner.as_deref(), Some("worker-recovery"));
    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn health_of_a_heartbeating_run_is_not_stalled() {
    let (pool, _) = boot().await;
    let parked = park_claimable_runs(&pool).await;
    let user = new_user(&pool).await;
    let run_id = queue_replay_from_config(&pool, user, &base_config())
        .await
        .unwrap();
    force_claim(&pool, user, run_id, "worker-health").await;
    // Long preparation: progress counter frozen for 10 minutes, lease renewed now.
    sqlx::query(
        "UPDATE gdsm_replay_runs
            SET progress = jsonb_set(progress, '{last_progress_at}',
                                     to_jsonb((now() - interval '10 minutes')::text))
          WHERE id = $1",
    )
    .bind(run_id)
    .execute(&pool)
    .await
    .unwrap();
    touch_lock(&pool, run_id, "worker-health").await.unwrap();
    let row = get_run(&pool, user, run_id).await.unwrap().expect("row");
    assert_eq!(row.status, "running");
    let last_progress_at = row
        .progress
        .get("last_progress_at")
        .and_then(|value| value.as_str())
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|ts| ts.with_timezone(&chrono::Utc));
    let report = assess_run_health(RunHealthInput {
        status: &row.status,
        locked_at: row.locked_at,
        last_progress_at,
        now: chrono::Utc::now(),
        stale_secs: DEFAULT_LOCK_STALE_SECS,
    });
    assert!(
        !report.stalled,
        "live lease must not be reported as stalled"
    );
    assert!(report.worker_active);
    assert_eq!(report.health, RunHealth::SlowButHealthy);
    unpark(&pool, &parked).await;
    cleanup_test_runs(&pool).await;
}
