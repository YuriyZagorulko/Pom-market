//! Real subprocess SIGKILL of a replay worker while it holds a Capture V2 replay (local
//! PostgreSQL only). A second worker reclaims the expired lease and the finished run matches an
//! uninterrupted baseline: same fingerprint, same decision stream, no duplicate rows.

mod test_support;

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::time::Duration;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::write_synthetic_v2_tape;
use pommarket::historical_replay::{create_run, get_run, list_decisions, set_user_status};
use serde_json::json;
use test_support::{local_pommarket_test_urls, LocalTestDatabaseUrls};

fn worker_binary() -> std::path::PathBuf {
    // Cargo sets this at compile time for integration tests; a runtime value overrides it
    // when the test binary runs somewhere else (e.g. an isolated container).
    std::env::var("POM_HISTORICAL_REPLAY_WORKER_BIN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_BIN_EXE_pom-historical-replay-worker"))
        })
}

fn worker_env(
    urls: &LocalTestDatabaseUrls,
    worker_id: &str,
    capture_dir: &std::path::Path,
) -> Vec<(String, String)> {
    vec![
        ("MIGRATION_DATABASE_URL".into(), urls.migration.clone()),
        ("APP_DATABASE_URL".into(), urls.app.clone()),
        ("WORKER_DATABASE_URL".into(), urls.worker.clone()),
        ("DATABASE_URL".into(), urls.worker.clone()),
        (
            "WORKER_DB_PASSWORD".into(),
            std::env::var("WORKER_DB_PASSWORD").unwrap_or_else(|_| "worker_dev_password".into()),
        ),
        (
            "APP_DB_PASSWORD".into(),
            std::env::var("APP_DB_PASSWORD").unwrap_or_else(|_| "app_dev_password".into()),
        ),
        (
            "POSTGRES_PASSWORD".into(),
            std::env::var("POSTGRES_PASSWORD").unwrap_or_else(|_| "pommarket_dev_password".into()),
        ),
        (
            "JWT_SECRET".into(),
            std::env::var("JWT_SECRET")
                .unwrap_or_else(|_| "integration-test-jwt-secret-0123456789abcdef".into()),
        ),
        (
            "ENCRYPTION_MASTER_KEY".into(),
            std::env::var("ENCRYPTION_MASTER_KEY")
                .unwrap_or_else(|_| "integration-test-master-key-32-chars-min".into()),
        ),
        (
            "ENCRYPTION_KEY_ID".into(),
            std::env::var("ENCRYPTION_KEY_ID").unwrap_or_else(|_| "k1".into()),
        ),
        ("GDSM_REPLAY_POLL_MS".into(), "500".into()),
        ("GDSM_REPLAY_LOCK_STALE_SECS".into(), "3".into()),
        ("GDSM_REPLAY_WORKER_ID".into(), worker_id.into()),
        ("ENVIRONMENT".into(), "test".into()),
        ("CONFIRM_LIVE_TRADING".into(), "false".into()),
        ("POM_SKIP_STARTUP_MIGRATION".into(), "true".into()),
        (
            "CLOB_CAPTURE_DATA_DIR".into(),
            capture_dir.to_string_lossy().into_owned(),
        ),
    ]
}

fn spawn_worker(env: &[(String, String)]) -> std::process::Child {
    let health = {
        let mut cmd = Command::new(worker_binary());
        cmd.arg("--health-check");
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.output().expect("replay worker health-check output")
    };
    assert!(
        health.status.success(),
        "replay worker health-check failed: {}",
        String::from_utf8_lossy(&health.stderr)
    );
    let mut cmd = Command::new(worker_binary());
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.spawn().expect("spawn replay worker")
}

async fn clear_all_replay_runs(pool: &sqlx::PgPool) {
    for stmt in [
        "DELETE FROM gdsm_replay_decisions",
        "DELETE FROM gdsm_replay_journal",
        "DELETE FROM gdsm_replay_runs",
    ] {
        sqlx::query(stmt).execute(pool).await.ok();
    }
}

async fn clear_user_replay_runs(pool: &sqlx::PgPool, user: uuid::Uuid) {
    sqlx::query(
        "DELETE FROM gdsm_replay_decisions WHERE run_id IN (SELECT id FROM gdsm_replay_runs WHERE user_id = $1)",
    )
    .bind(user)
    .execute(pool)
    .await
    .ok();
    sqlx::query(
        "DELETE FROM gdsm_replay_journal WHERE run_id IN (SELECT id FROM gdsm_replay_runs WHERE user_id = $1)",
    )
    .bind(user)
    .execute(pool)
    .await
    .ok();
    sqlx::query("DELETE FROM gdsm_replay_runs WHERE user_id = $1")
        .bind(user)
        .execute(pool)
        .await
        .ok();
}

async fn wait_status(
    pool: &sqlx::PgPool,
    user: uuid::Uuid,
    run_id: uuid::Uuid,
    want: &str,
    attempts: usize,
) -> bool {
    for _ in 0..attempts {
        if let Ok(Some(row)) = get_run(pool, user, run_id).await {
            if row.status == want {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

async fn assert_no_duplicate_journal_steps(pool: &sqlx::PgPool, run_id: uuid::Uuid) {
    let dup: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (
            SELECT step_index FROM gdsm_replay_journal WHERE run_id = $1
            GROUP BY step_index HAVING COUNT(*) > 1
         ) d",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .expect("dup journal check");
    assert_eq!(dup, 0, "duplicate journal step_index rows");
}

fn decision_signature(rows: &[(String, String, i64, i64, serde_json::Value)]) -> BTreeSet<String> {
    rows.iter()
        .map(|row| format!("{}:{}:{}:{}", row.0, row.1, row.2, row.3))
        .collect()
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440; run scripts/test-gdsm-historical-replay-sigkill.sh"]
async fn replay_worker_recovers_after_sigkill() {
    let urls = local_pommarket_test_urls();
    std::env::set_var("MIGRATION_DATABASE_URL", &urls.migration);
    std::env::set_var("APP_DATABASE_URL", &urls.app);
    std::env::set_var("WORKER_DATABASE_URL", &urls.worker);
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    clear_all_replay_runs(&pool).await;
    // The replay worker subprocess logs in as the worker role.
    test_support::ensure_local_test_login_roles(&pool).await;
    let temp = std::env::temp_dir().join(format!("gdsm-replay-sigkill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    write_synthetic_v2_tape(&temp).unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay-sigkill', 'active') RETURNING id",
        )
        .bind(format!(
            "replay-sigkill-{}@test.local",
            uuid::Uuid::new_v4()
        ))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    clear_user_replay_runs(&pool, user).await;
    let config = json!({
        "capital": "10000",
        "fee_bps": 0,
        "markets": [{
            "condition_id": "cond-hist",
            "yes_token": "yes-tok",
            "no_token": "no-tok",
            "title": "Synthetic",
            "end_ts": 1_700_000_000 + 30 * 86_400
        }],
        "sources": [],
        "playback_speed": "max",
        "batch_steps": 2
    });
    let baseline_run = create_run(&pool, user, &config).await.unwrap();
    set_user_status(&pool, user, baseline_run, &["draft"], "ready")
        .await
        .unwrap();
    let mut baseline_worker = spawn_worker(&worker_env(
        &urls,
        &format!("sigkill-base-{}", uuid::Uuid::new_v4()),
        &temp,
    ));
    assert!(
        wait_status(&pool, user, baseline_run, "completed", 400).await,
        "baseline run did not complete: {:?}",
        get_run(&pool, user, baseline_run).await.ok().flatten()
    );
    let baseline = get_run(&pool, user, baseline_run)
        .await
        .unwrap()
        .expect("baseline row");
    let baseline_fp = baseline.fingerprint.clone().unwrap_or_default();
    let baseline_decisions =
        list_decisions(&pool, user, baseline_run, None, None, None, -1, 50_000)
            .await
            .unwrap();
    let _ = baseline_worker.kill();

    let run_id = create_run(&pool, user, &config).await.unwrap();
    set_user_status(&pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    let mut worker_a = spawn_worker(&worker_env(
        &urls,
        &format!("sigkill-a-{}", uuid::Uuid::new_v4()),
        &temp,
    ));
    // Kill the first worker as soon as it owns the run. The synthetic tape is short, so the
    // run may already be finished; either way the result must equal the baseline.
    for _ in 0..200 {
        let owned: Option<String> =
            sqlx::query_scalar("SELECT worker_id FROM gdsm_replay_runs WHERE id = $1")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let status = get_run(&pool, user, run_id)
            .await
            .unwrap()
            .map(|row| row.status);
        if owned.is_some() || status.as_deref() == Some("completed") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = worker_a.kill();
    tokio::time::sleep(Duration::from_secs(4)).await;

    let mut worker_b = spawn_worker(&worker_env(
        &urls,
        &format!("sigkill-b-{}", uuid::Uuid::new_v4()),
        &temp,
    ));
    assert!(
        wait_status(&pool, user, run_id, "completed", 400).await,
        "killed run did not recover to completed"
    );
    let _ = worker_b.kill();
    let recovered = get_run(&pool, user, run_id).await.unwrap().expect("row");
    assert_eq!(recovered.status, "completed");
    assert!(recovered.worker_id.is_none());
    assert_eq!(
        recovered.fingerprint.as_deref().unwrap_or(""),
        baseline_fp.as_str()
    );
    assert_no_duplicate_journal_steps(&pool, run_id).await;
    let recovered_decisions = list_decisions(&pool, user, run_id, None, None, None, -1, 50_000)
        .await
        .unwrap();
    assert_eq!(
        decision_signature(&baseline_decisions),
        decision_signature(&recovered_decisions),
        "decision audit stream must match uninterrupted baseline"
    );
    let merges = recovered_decisions
        .iter()
        .filter(|row| row.1 == "MERGE")
        .count();
    assert!(merges >= 1, "expected at least one MERGE in recovered run");
    let _ = std::fs::remove_dir_all(temp);
}
