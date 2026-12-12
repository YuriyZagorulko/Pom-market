//! Historical Replay deletion, bulk deletion and pagination (PostgreSQL).
//!
//! These tests need the local `pommarket_test` database on 127.0.0.1:5440 (they run the real
//! migrations, including `0070_historical_replay_pagination.sql`):
//!
//! ```text
//! cargo test --test historical_replay_delete -- --ignored
//! ```

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_replay::{delete_run, list_runs_page, DeleteOutcome, DEFAULT_PAGE_SIZE};
use serde_json::json;
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

async fn boot() -> PgPool {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    connect(&urls.migration)
        .await
        .expect("connect pommarket_test")
}

async fn new_user(pool: &PgPool, label: &str) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.expect("admin tx");
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'replay-del', 'active') RETURNING id",
    )
    .bind(format!("replay-del-{label}-{}@test.local", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .expect("insert user");
    tx.commit().await.expect("commit user");
    id
}

async fn seed_run(pool: &PgPool, user: Uuid, status: &str, created_at: &str) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.expect("admin tx");
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_replay_runs (user_id, status, config, created_at)
         VALUES ($1, $2, $3, $4::timestamptz) RETURNING id",
    )
    .bind(user)
    .bind(status)
    .bind(json!({
        "capital": "1000",
        "markets": [{
            "condition_id": "cond-del",
            "yes_token": "yes-del",
            "no_token": "no-del",
            "end_ts": 1_900_000_000_i64,
        }],
        "from_ms": 1_700_000_000_000_i64,
        "to_ms": 1_700_000_100_000_i64,
        // A shared capture path: deletion must never treat this as a run-owned artifact.
        "archive_path": "/var/lib/pom-market/historical/parquet/clob",
    }))
    .bind(created_at)
    .fetch_one(&mut *tx)
    .await
    .expect("insert run");
    tx.commit().await.expect("commit run");
    id
}

async fn seed_children(pool: &PgPool, run: Uuid) {
    let mut tx = begin_as(pool, None, "admin").await.expect("admin tx");
    sqlx::query(
        "INSERT INTO gdsm_replay_journal (run_id, step_index, event_ts, payload)
         VALUES ($1, 1, 1700000000000, '{}'::jsonb)",
    )
    .bind(run)
    .execute(&mut *tx)
    .await
    .expect("insert journal");
    sqlx::query(
        "INSERT INTO gdsm_replay_decisions
            (run_id, decision_id, step_index, historical_ts, action, payload)
         VALUES ($1, 'd1', 1, 1700000000000, 'PLACE_BID_YES', '{}'::jsonb)",
    )
    .bind(run)
    .execute(&mut *tx)
    .await
    .expect("insert decision");
    tx.commit().await.expect("commit children");
}

async fn run_exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gdsm_replay_runs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("count run")
        > 0
}

async fn child_counts(pool: &PgPool, run: Uuid) -> (i64, i64) {
    let journal =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gdsm_replay_journal WHERE run_id = $1")
            .bind(run)
            .fetch_one(pool)
            .await
            .expect("count journal");
    let decisions = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_decisions WHERE run_id = $1",
    )
    .bind(run)
    .fetch_one(pool)
    .await
    .expect("count decisions");
    (journal, decisions)
}

/// Removes only the rows this test created (label-scoped) so parallel suites stay isolated.
async fn cleanup(pool: &PgPool, label: &str) {
    let pattern = format!("replay-del-{label}-%@test.local");
    sqlx::query(
        "DELETE FROM gdsm_replay_runs
          WHERE user_id IN (SELECT id FROM users WHERE email LIKE $1)",
    )
    .bind(&pattern)
    .execute(pool)
    .await
    .expect("cleanup runs");
    // Strategy-lab rows reference experiments with ON DELETE RESTRICT, so they go first.
    sqlx::query(
        "DELETE FROM gdsm_strategy_experiment_variants
          WHERE experiment_id IN (
              SELECT id FROM gdsm_strategy_experiments
               WHERE user_id IN (SELECT id FROM users WHERE email LIKE $1)
          )",
    )
    .bind(&pattern)
    .execute(pool)
    .await
    .expect("cleanup variants");
    sqlx::query(
        "DELETE FROM gdsm_strategy_experiments
          WHERE user_id IN (SELECT id FROM users WHERE email LIKE $1)",
    )
    .bind(&pattern)
    .execute(pool)
    .await
    .expect("cleanup experiments");
    sqlx::query("DELETE FROM users WHERE email LIKE $1")
        .bind(&pattern)
        .execute(pool)
        .await
        .expect("cleanup users");
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn finished_runs_are_deleted_with_their_children() {
    let pool = boot().await;
    cleanup(&pool, "finished").await;
    let user = new_user(&pool, "finished").await;

    for status in ["completed", "failed", "draft", "stopped"] {
        let run = seed_run(&pool, user, status, "2026-01-01T00:00:00Z").await;
        seed_children(&pool, run).await;
        assert_eq!(child_counts(&pool, run).await, (1, 1));
        let outcome = delete_run(&pool, user, run).await.expect("delete");
        assert_eq!(
            outcome,
            DeleteOutcome::Deleted {
                status: status.into()
            },
            "{status} must be deletable"
        );
        assert!(!run_exists(&pool, run).await, "{status} row must be gone");
        assert_eq!(
            child_counts(&pool, run).await,
            (0, 0),
            "{status} children must cascade"
        );
    }
    cleanup(&pool, "finished").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn active_runs_are_refused_and_left_untouched() {
    let pool = boot().await;
    cleanup(&pool, "active").await;
    let user = new_user(&pool, "active").await;

    for status in ["ready", "running", "paused"] {
        let run = seed_run(&pool, user, status, "2026-01-02T00:00:00Z").await;
        seed_children(&pool, run).await;
        let outcome = delete_run(&pool, user, run).await.expect("delete attempt");
        assert_eq!(
            outcome,
            DeleteOutcome::Active {
                status: status.into()
            },
            "{status} must be protected"
        );
        assert!(run_exists(&pool, run).await, "{status} row must survive");
        assert_eq!(child_counts(&pool, run).await, (1, 1));
    }
    cleanup(&pool, "active").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn missing_or_foreign_runs_report_not_found() {
    let pool = boot().await;
    cleanup(&pool, "owner").await;
    cleanup(&pool, "other").await;
    let owner = new_user(&pool, "owner").await;
    let other = new_user(&pool, "other").await;

    let run = seed_run(&pool, owner, "completed", "2026-01-03T00:00:00Z").await;
    assert_eq!(
        delete_run(&pool, owner, Uuid::new_v4())
            .await
            .expect("missing"),
        DeleteOutcome::NotFound
    );
    // A different user must not be able to delete (or even see) the run.
    assert_eq!(
        delete_run(&pool, other, run).await.expect("foreign"),
        DeleteOutcome::NotFound
    );
    assert!(
        run_exists(&pool, run).await,
        "foreign delete must be a no-op"
    );
    cleanup(&pool, "other").await;
    cleanup(&pool, "owner").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn shared_capture_and_integrity_rows_survive_deletion() {
    let pool = boot().await;
    cleanup(&pool, "shared").await;
    let user = new_user(&pool, "shared").await;

    let path = format!("/tmp/pom-del-{}/segment.parquet", Uuid::new_v4());
    sqlx::query(
        "INSERT INTO historical_integrity_files (path, bytes, modified_ms, status)
         VALUES ($1, 1024, 1700000000000, 'ok')
         ON CONFLICT (path) DO NOTHING",
    )
    .bind(&path)
    .execute(&pool)
    .await
    .expect("insert integrity row");

    let run = seed_run(&pool, user, "completed", "2026-01-04T00:00:00Z").await;
    delete_run(&pool, user, run).await.expect("delete run");

    let still_there: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM historical_integrity_files WHERE path = $1")
            .bind(&path)
            .fetch_one(&pool)
            .await
            .expect("count integrity rows");
    assert_eq!(still_there, 1, "integrity rows are not replay-owned");

    sqlx::query("DELETE FROM historical_integrity_files WHERE path = $1")
        .bind(&path)
        .execute(&pool)
        .await
        .expect("cleanup integrity row");
    cleanup(&pool, "shared").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn strategy_lab_variant_survives_with_a_null_replay_link() {
    let pool = boot().await;
    cleanup(&pool, "lab").await;
    let user = new_user(&pool, "lab").await;

    let run = seed_run(&pool, user, "completed", "2026-01-05T00:00:00Z").await;
    let mut tx = begin_as(&pool, None, "admin").await.expect("admin tx");
    let experiment: Uuid = sqlx::query_scalar(
        "INSERT INTO gdsm_strategy_experiments (user_id, name) VALUES ($1, 'del-lab')
         RETURNING id",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await
    .expect("insert experiment");
    let variant: Uuid = sqlx::query_scalar(
        "INSERT INTO gdsm_strategy_experiment_variants (experiment_id, replay_run_id)
         VALUES ($1, $2) RETURNING id",
    )
    .bind(experiment)
    .bind(run)
    .fetch_one(&mut *tx)
    .await
    .expect("insert variant");
    tx.commit().await.expect("commit lab rows");

    delete_run(&pool, user, run).await.expect("delete run");

    let link: Option<Uuid> = sqlx::query_scalar(
        "SELECT replay_run_id FROM gdsm_strategy_experiment_variants WHERE id = $1",
    )
    .bind(variant)
    .fetch_one(&pool)
    .await
    .expect("variant must survive");
    assert!(link.is_none(), "variant link must be nulled, not cascaded");

    // Variants reference experiments with ON DELETE RESTRICT, so they are removed before the
    // test user (whose deletion cascades experiments) can be dropped.
    sqlx::query("DELETE FROM gdsm_strategy_experiment_variants WHERE id = $1")
        .bind(variant)
        .execute(&pool)
        .await
        .expect("cleanup variant");
    sqlx::query("DELETE FROM gdsm_strategy_experiments WHERE id = $1")
        .bind(experiment)
        .execute(&pool)
        .await
        .expect("cleanup experiment");
    cleanup(&pool, "lab").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn pagination_is_stable_and_reports_accurate_totals() {
    let pool = boot().await;
    cleanup(&pool, "page").await;
    let user = new_user(&pool, "page").await;
    let other = new_user(&pool, "page-other").await;

    // 12 runs, newest first, two of them sharing a timestamp to prove the id tie-break.
    let mut expected = Vec::new();
    for index in 0..12 {
        let created = if index < 2 {
            "2026-02-10T00:00:00Z".to_string()
        } else {
            format!("2026-02-{:02}T00:00:00Z", 10 + index)
        };
        expected.push(seed_run(&pool, user, "completed", &created).await);
    }
    // A foreign run must never leak into this user's page or total.
    let _foreign = seed_run(&pool, other, "completed", "2026-03-01T00:00:00Z").await;

    let first = list_runs_page(&pool, user, 1, 10).await.expect("page 1");
    assert_eq!(first.total, 12, "total must count only this user's runs");
    assert_eq!(first.rows.len(), 10);
    let newest_first = list_runs_page(&pool, user, 1, 10)
        .await
        .expect("page 1 repeat")
        .rows
        .iter()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    assert_eq!(
        first.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        newest_first,
        "ordering must be deterministic across identical calls"
    );
    for window in first.rows.windows(2) {
        assert!(
            (window[0].created_at, window[0].id) >= (window[1].created_at, window[1].id),
            "rows must be ordered by created_at DESC, id DESC"
        );
    }

    let second = list_runs_page(&pool, user, 2, 10).await.expect("page 2");
    assert_eq!(second.total, 12);
    assert_eq!(second.rows.len(), 2);
    let mut seen: Vec<Uuid> = first.rows.iter().map(|row| row.id).collect();
    seen.extend(second.rows.iter().map(|row| row.id));
    seen.sort();
    let mut all = expected.clone();
    all.sort();
    assert_eq!(seen, all, "every run must appear exactly once across pages");

    let past_end = list_runs_page(&pool, user, 5, 10).await.expect("page 5");
    assert!(past_end.rows.is_empty(), "page past the end is empty");
    assert_eq!(past_end.total, 12, "total stays accurate past the end");

    let default_sized = list_runs_page(&pool, user, 1, DEFAULT_PAGE_SIZE)
        .await
        .expect("default page size");
    assert_eq!(default_sized.rows.len(), 12.min(DEFAULT_PAGE_SIZE as usize));

    let other_page = list_runs_page(&pool, other, 1, 10)
        .await
        .expect("other user");
    assert_eq!(other_page.total, 1, "totals are per user");
    assert_eq!(other_page.rows.len(), 1);

    cleanup(&pool, "page").await;
}

#[tokio::test]
#[ignore = "needs local pommarket_test on 127.0.0.1:5440"]
async fn deleting_the_newest_row_shortens_the_total() {
    let pool = boot().await;
    cleanup(&pool, "last-page").await;
    let user = new_user(&pool, "last-page").await;

    let mut ids = Vec::new();
    for index in 0..3 {
        ids.push(
            seed_run(
                &pool,
                user,
                "completed",
                &format!("2026-04-0{}T00:00:00Z", index + 1),
            )
            .await,
        );
    }
    let page = list_runs_page(&pool, user, 2, 10)
        .await
        .expect("page before");
    assert_eq!(page.total, 3);
    assert!(
        page.rows.is_empty(),
        "page 2 holds nothing with 3 runs at size 10"
    );

    delete_run(&pool, user, ids[2])
        .await
        .expect("delete newest");
    let after = list_runs_page(&pool, user, 1, 10)
        .await
        .expect("page after");
    assert_eq!(after.total, 2, "total must shrink after deletion");
    assert_eq!(after.rows.len(), 2);

    cleanup(&pool, "last-page").await;
}
