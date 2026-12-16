//! Retention of the GDSM selection decision journal (2026-12-12), on a disposable
//! `pommarket_test` database only. Run with `--test-threads=1`: pruning is table-wide.
//!
//! Covers: the 7-day window, deletion of old detail rows, rows inside the window and
//! lifecycle rows kept, small batches and bounded passes, concurrent pruners and selection
//! inserts, an interrupted batch and a pruner that yields to it, no blocking of the paper strategy row or the selection run,
//! the selection status API after pruning, and the scan's version-keyed context cache.
mod test_support;

use std::time::Duration;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::selection_retention::{
    prune_batch, prune_once, RetentionConfig, PRUNABLE_ACTIONS, PRUNE_LOCK_KEY,
};
use pommarket::gdsm::{
    create_strategy, get_selection_status, insert_selection_decision, paper_10k,
    try_begin_selection_scan, CreateGdsm, QuoteMode, SelectionContextCache, SelectionMode, SimMode,
    SELECTION_SCAN_STALE_SECS,
};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::PgPool;
use std::env;
use test_support::assert_all_test_database_urls;
use uuid::Uuid;

const NAME: &str = "sel-retention";

struct Db {
    migration: PgPool,
    worker: PgPool,
    app: PgPool,
}

async fn boot() -> Db {
    assert_all_test_database_urls();
    let migration_url = env::var("MIGRATION_DATABASE_URL").unwrap();
    migrate(&migration_url).await.unwrap();
    let migration = connect(&migration_url).await.unwrap();
    pommarket::ensure_login_roles(
        &migration,
        &env::var("APP_DB_PASSWORD").unwrap(),
        &env::var("WORKER_DB_PASSWORD").unwrap(),
    )
    .await
    .unwrap();
    let cfg = pommarket::config::Config::from_env().unwrap();
    let worker = connect(&cfg.worker_database_url).await.unwrap();
    let app = connect(&env::var("APP_DATABASE_URL").unwrap())
        .await
        .unwrap();
    // Start from a table with nothing past the window (single-threaded run).
    sqlx::query(
        "DELETE FROM gdsm_selection_decisions WHERE created_at < now() - interval '7 days'",
    )
    .execute(&migration)
    .await
    .unwrap();
    Db {
        migration,
        worker,
        app,
    }
}

async fn cleanup(migration: &PgPool) {
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM gdsm_strategies WHERE name = $1")
        .bind(NAME)
        .fetch_all(migration)
        .await
        .unwrap_or_default();
    for sql in [
        "DELETE FROM gdsm_selection_decisions WHERE strategy_id = ANY($1)",
        "DELETE FROM gdsm_selection_runs WHERE strategy_id = ANY($1)",
        "DELETE FROM gdsm_journal WHERE strategy_id = ANY($1)",
        "DELETE FROM gdsm_strategies WHERE id = ANY($1)",
    ] {
        sqlx::query(sql).bind(&ids).execute(migration).await.ok();
    }
    sqlx::query("DELETE FROM trading_accounts WHERE user_id IN (SELECT id FROM users WHERE email LIKE 'gdsm-ret-%@example.com')")
        .execute(migration)
        .await
        .ok();
    sqlx::query("DELETE FROM users WHERE email LIKE 'gdsm-ret-%@example.com'")
        .execute(migration)
        .await
        .ok();
}

/// A running automatic paper strategy with one finished selection run.
async fn seed(db: &Db) -> (Uuid, Uuid, Uuid) {
    cleanup(&db.migration).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'GdsmRet','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-ret-{}@example.com", Uuid::new_v4()))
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
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Automatic;
    let id = create_strategy(
        &db.app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: NAME.into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE gdsm_strategies SET status = 'running' WHERE id = $1")
        .bind(id)
        .execute(&db.migration)
        .await
        .unwrap();
    let run: Uuid = sqlx::query_scalar(
        "INSERT INTO gdsm_selection_runs (strategy_id, started_at, finished_at, status)
         VALUES ($1, now() - interval '30 days', now() - interval '30 days', 'completed') RETURNING id",
    )
    .bind(id)
    .fetch_one(&db.migration)
    .await
    .unwrap();
    (user, id, run)
}

/// Inserts `n` rows of `action` created `age` ago.
async fn rows(db: &Db, strategy: Uuid, run: Uuid, action: &str, age: &str, n: usize) {
    for _ in 0..n {
        sqlx::query(
            "INSERT INTO gdsm_selection_decisions (run_id, strategy_id, condition_id, action, idempotency_key, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, '{\"rejection_reason\":\"stale_book\"}'::jsonb, now() - $6::interval)",
        )
        .bind(run)
        .bind(strategy)
        .bind(format!("0x{}", Uuid::new_v4().simple()))
        .bind(action)
        .bind(format!("test-ret:{}", Uuid::new_v4()))
        .bind(age)
        .execute(&db.migration)
        .await
        .unwrap();
    }
}

async fn count(db: &Db, strategy: Uuid, filter: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT COUNT(*)::bigint FROM gdsm_selection_decisions WHERE strategy_id = $1 AND {filter}"
    ))
    .bind(strategy)
    .fetch_one(&db.migration)
    .await
    .unwrap()
}

fn small(batch: i64, max_batches: u32) -> RetentionConfig {
    RetentionConfig {
        batch_rows: batch,
        max_batches,
        pause: Duration::ZERO,
        ..RetentionConfig::default()
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn seven_day_window_deletes_old_detail_and_keeps_the_rest() {
    let db = boot().await;
    let (_, sid, run) = seed(&db).await;
    for action in PRUNABLE_ACTIONS {
        rows(&db, sid, run, action, "8 days", 4).await;
    }
    // Inside the window, including just inside the boundary.
    rows(&db, sid, run, "candidate_evaluated", "6 days 23 hours", 5).await;
    rows(&db, sid, run, "candidate_evaluated", "1 hour", 5).await;
    // Lifecycle rows are kept whatever their age.
    for action in [
        "auto_add",
        "auto_remove",
        "rotation_executed",
        "market_closed_detected",
    ] {
        rows(&db, sid, run, action, "60 days", 1).await;
    }

    let summary = prune_once(&db.worker, &small(5, 100), Utc::now())
        .await
        .unwrap();
    assert_eq!(summary.deleted, 24, "{summary:?}");
    assert!(summary.caught_up);
    assert_eq!(summary.batches, 5, "4 full batches of 5 and a short one");

    assert_eq!(count(&db, sid, "created_at < now() - interval '7 days' AND action = ANY(ARRAY['candidate_evaluated','candidate_not_evaluated','auto_add_skipped','auto_add_revalidate_skipped','auto_remove_skipped','rotation_candidate'])").await, 0);
    assert_eq!(count(&db, sid, "action = 'candidate_evaluated'").await, 10);
    assert_eq!(
        count(
            &db,
            sid,
            "action IN ('auto_add','auto_remove','rotation_executed','market_closed_detected')"
        )
        .await,
        4
    );
    let runs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM gdsm_selection_runs WHERE strategy_id = $1",
    )
    .bind(sid)
    .fetch_one(&db.migration)
    .await
    .unwrap();
    assert_eq!(runs, 1, "selection runs are never pruned");

    // A second pass finds nothing: the same rows are never deleted twice.
    let again = prune_once(&db.worker, &small(5, 100), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        (again.deleted, again.batches, again.caught_up),
        (0, 1, true)
    );

    // Turned off: nothing is touched.
    rows(&db, sid, run, "candidate_evaluated", "9 days", 3).await;
    let off = RetentionConfig {
        retention_days: 0,
        ..small(5, 100)
    };
    assert_eq!(
        prune_once(&db.worker, &off, Utc::now())
            .await
            .unwrap()
            .deleted,
        0
    );
    assert_eq!(
        count(
            &db,
            sid,
            "created_at < now() - interval '7 days' AND action = 'candidate_evaluated'"
        )
        .await,
        3
    );
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn a_pass_is_bounded_and_the_next_pass_continues() {
    let db = boot().await;
    let (_, sid, run) = seed(&db).await;
    rows(&db, sid, run, "candidate_evaluated", "10 days", 25).await;
    let first = prune_once(&db.worker, &small(10, 2), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        (first.deleted, first.batches, first.caught_up),
        (20, 2, false)
    );
    let second = prune_once(&db.worker, &small(10, 2), Utc::now())
        .await
        .unwrap();
    assert_eq!((second.deleted, second.caught_up), (5, true));
    assert_eq!(count(&db, sid, "true").await, 0);
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn an_interrupted_batch_rolls_back_and_a_second_pruner_yields_without_waiting() {
    let db = boot().await;
    let (_, sid, run) = seed(&db).await;
    rows(&db, sid, run, "candidate_evaluated", "10 days", 12).await;

    // Interrupted cleanup: a batch took the pruning lock, deleted rows and never committed.
    let mut crashed = db.migration.begin().await.unwrap();
    let locked: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(PRUNE_LOCK_KEY)
            .fetch_one(&mut *crashed)
            .await
            .unwrap();
    assert!(locked);
    sqlx::query(
        "DELETE FROM gdsm_selection_decisions WHERE id IN (
           SELECT id FROM gdsm_selection_decisions WHERE strategy_id = $1 ORDER BY created_at LIMIT 4)",
    )
    .bind(sid)
    .execute(&mut *crashed)
    .await
    .unwrap();
    // While it is still open, another pruner yields at once instead of waiting.
    let cutoff = RetentionConfig::default().cutoff(Utc::now());
    let busy = tokio::time::timeout(Duration::from_secs(5), prune_batch(&db.worker, cutoff, 100))
        .await
        .expect("a held batch lock never blocks the pruner")
        .unwrap();
    assert_eq!(busy, None);
    let pass = prune_once(&db.worker, &small(100, 10), Utc::now())
        .await
        .unwrap();
    assert!(pass.yielded && pass.deleted == 0, "{pass:?}");
    crashed.rollback().await.unwrap();
    assert_eq!(
        count(&db, sid, "true").await,
        12,
        "the rolled-back rows are all still there"
    );

    // Restart: the next pass picks up where the interrupted one left off.
    let resumed = prune_once(&db.worker, &small(100, 10), Utc::now())
        .await
        .unwrap();
    assert_eq!(
        (resumed.deleted, resumed.caught_up, resumed.yielded),
        (12, true, false)
    );
    assert_eq!(count(&db, sid, "true").await, 0);
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn concurrent_pruners_and_selection_inserts_do_not_conflict() {
    let db = boot().await;
    let (_, sid, run) = seed(&db).await;
    rows(&db, sid, run, "candidate_evaluated", "10 days", 300).await;
    let live_run = try_begin_selection_scan(&db.worker, sid, 60, SELECTION_SCAN_STALE_SECS)
        .await
        .unwrap()
        .expect("scan lock");

    let cfg = small(25, 1_000);
    let inserts = async {
        for i in 0..60 {
            insert_selection_decision(
                &db.worker,
                live_run,
                sid,
                &format!("0xlive{i}"),
                "candidate_evaluated",
                None,
                None,
                None,
                &["stale_book".to_string()],
                json!({}),
                &format!("gdsm-sel:{sid}:{live_run}:candidate_evaluated:0xlive{i}"),
            )
            .await
            .unwrap();
        }
    };
    let (a, b, _) = tokio::join!(
        prune_once(&db.worker, &cfg, Utc::now()),
        prune_once(&db.worker, &cfg, Utc::now()),
        inserts
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    // Two pruners interleave batch by batch or one yields; a final pass finishes the rest.
    // The deletions add up to exactly the old rows: none is deleted twice.
    let rest = prune_once(&db.worker, &cfg, Utc::now()).await.unwrap();
    assert!(rest.caught_up && !rest.yielded, "{rest:?}");
    assert_eq!(
        a.deleted + b.deleted + rest.deleted,
        300,
        "every old row deleted exactly once: {a:?} {b:?} {rest:?}"
    );
    assert_eq!(
        count(&db, sid, "created_at < now() - interval '7 days'").await,
        0
    );
    assert_eq!(count(&db, sid, "run_id = (SELECT id FROM gdsm_selection_runs WHERE status = 'running' AND strategy_id = $1 LIMIT 1)").await, 60);
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn pruning_never_waits_on_the_paper_strategy_row_or_the_selection_run() {
    let db = boot().await;
    let (_, sid, run) = seed(&db).await;
    rows(&db, sid, run, "candidate_evaluated", "10 days", 50).await;

    // The paper tick holds the strategy row FOR UPDATE while it saves; a selection scan holds
    // its run row. Pruning touches neither (deleting a referencing row does not lock the parent).
    let mut paper = db.migration.begin().await.unwrap();
    sqlx::query("SELECT id FROM gdsm_strategies WHERE id = $1 FOR UPDATE")
        .bind(sid)
        .execute(&mut *paper)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM gdsm_selection_runs WHERE id = $1 FOR UPDATE")
        .bind(run)
        .execute(&mut *paper)
        .await
        .unwrap();
    let summary = tokio::time::timeout(
        Duration::from_secs(10),
        prune_once(&db.worker, &small(10, 100), Utc::now()),
    )
    .await
    .expect("pruning does not wait on the strategy or run row")
    .unwrap();
    assert_eq!(summary.deleted, 50);
    paper.rollback().await.unwrap();

    // And the reverse: while a pruning batch holds decision rows, the paper save goes through.
    rows(&db, sid, run, "candidate_evaluated", "10 days", 5).await;
    let mut pruning = db.migration.begin().await.unwrap();
    sqlx::query("SELECT id FROM gdsm_selection_decisions WHERE strategy_id = $1 FOR UPDATE")
        .bind(sid)
        .execute(&mut *pruning)
        .await
        .unwrap();
    let mut save = db.migration.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *save)
        .await
        .unwrap();
    sqlx::query("UPDATE gdsm_strategies SET updated_at = now() WHERE id = $1")
        .bind(sid)
        .execute(&mut *save)
        .await
        .expect("paper save is not blocked by decision row locks");
    sqlx::query("UPDATE gdsm_selection_runs SET stats = stats WHERE id = $1")
        .bind(run)
        .execute(&mut *save)
        .await
        .expect("selection run finish is not blocked by decision row locks");
    save.commit().await.unwrap();
    pruning.rollback().await.unwrap();
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn selection_status_api_after_pruning() {
    let db = boot().await;
    let (user, sid, run) = seed(&db).await;
    rows(&db, sid, run, "auto_add", "30 days", 1).await;
    rows(&db, sid, run, "auto_add_skipped", "30 days", 7).await;
    rows(&db, sid, run, "candidate_evaluated", "30 days", 7).await;
    rows(&db, sid, run, "auto_add_skipped", "2 hours", 3).await;
    rows(&db, sid, run, "candidate_evaluated", "2 days", 4).await;
    rows(&db, sid, run, "candidate_evaluated", "5 minutes", 2).await;

    prune_once(&db.worker, &small(100, 10), Utc::now())
        .await
        .unwrap();
    // An older archive order is outside the selection projection. Its sparse
    // payload must not force rehydration or validation of the archived ledger.
    sqlx::query(
        r#"INSERT INTO gdsm_engine_history (strategy_id,user_id,kind,key,payload)
         VALUES ($1,$2,'order','archive-selection-fixture','{"id":"archive-selection-fixture","placed_ts":1}')"#,
    )
    .bind(sid)
    .bind(user)
    .execute(&db.migration)
    .await
    .unwrap();
    sqlx::query(
        r#"UPDATE gdsm_strategies SET engine_state = jsonb_set(
             (engine_state || '{"history_version":1}') || jsonb_build_object('universe', $2::jsonb),
             '{engine,rotation_draining}', '{"selection-projection":10}') WHERE id=$1"#,
    )
    .bind(sid)
    .bind(json!([{"condition_id":"selection-projection","event_group":"fixture","title":"Fixture",
        "yes_token":"yes","no_token":"no","end_ts":2000000000,"tags":[],"neg_risk":false,"closed":false}]))
    .execute(&db.migration)
    .await
    .unwrap();
    let status = get_selection_status(&db.app, user, sid).await.unwrap();
    assert_eq!(status["active_markets"], json!(1));
    assert_eq!(status["market_rotation"]["universe"][0]["draining_since"], json!(10));
    let counts = &status["counts"];
    assert_eq!(counts["admitted"], json!(1), "auto_add is kept, all time");
    assert_eq!(counts["rejected_or_skipped"], json!(3), "last 24 h");
    assert_eq!(counts["decision_rows"], json!(5), "last 24 h");
    assert_eq!(counts["window_hours"], json!(24));
    let recent = status["recent_decisions"].as_array().unwrap();
    assert_eq!(recent.len(), 10, "everything left: 1 + 3 + 4 + 2");
    assert!(status["last_run"].is_object(), "runs stay readable");

    // Another user still sees nothing (RLS unchanged).
    let other = get_selection_status(&db.app, Uuid::new_v4(), sid).await;
    assert!(other.is_err() || other.unwrap()["counts"]["decision_rows"] == json!(0));
    cleanup(&db.migration).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pointed at pommarket_test"]
async fn the_scan_context_cache_reuses_only_an_unchanged_row() {
    let db = boot().await;
    let (_, sid, _) = seed(&db).await;
    let cache = SelectionContextCache::default();
    let a = cache.load(&db.worker, sid).await.unwrap();
    let b = cache.load(&db.worker, sid).await.unwrap();
    assert_eq!(cache.counts(), (1, 1));
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    assert_eq!(a.0.selection_auto_max_adds_per_scan, 3);

    // Any write is a new row version: the next call reads the new state.
    sqlx::query(
        "UPDATE gdsm_strategies SET config = jsonb_set(config, '{selection_auto_max_adds_per_scan}', '7') WHERE id = $1",
    )
    .bind(sid)
    .execute(&db.migration)
    .await
    .unwrap();
    let c = cache.load(&db.worker, sid).await.unwrap();
    assert_eq!(cache.counts(), (2, 1));
    assert_eq!(c.0.selection_auto_max_adds_per_scan, 7);

    // A write that changes nothing visible still invalidates (conservative).
    sqlx::query("UPDATE gdsm_strategies SET name = name WHERE id = $1")
        .bind(sid)
        .execute(&db.migration)
        .await
        .unwrap();
    cache.load(&db.worker, sid).await.unwrap();
    assert_eq!(cache.counts(), (3, 1));

    // A stopped strategy is refused even with a cached context.
    sqlx::query("UPDATE gdsm_strategies SET status = 'stopped' WHERE id = $1")
        .bind(sid)
        .execute(&db.migration)
        .await
        .unwrap();
    assert!(cache.load(&db.worker, sid).await.is_err());
    cleanup(&db.migration).await;
}
