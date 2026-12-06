//! Archive integrity check: full scan, lease fencing, reuse of unchanged files, cancel.
//!
//! ```text
//! cargo test --test historical_integrity_check -- --ignored
//! ```
//!
//! Single test in its own binary because it sets `CLOB_CAPTURE_DATA_DIR`.

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::{refresh_catalog, write_synthetic_tape};
use pommarket::historical_data::integrity::{
    cancel_integrity_check, claim_integrity_run, integrity_run_status, request_integrity_check,
    tick_integrity_runs, STATUS_CANCELLED, STATUS_COMPLETED, STATUS_COMPLETED_WITH_ERRORS,
    STATUS_QUEUED, STATUS_RUNNING,
};
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;

async fn create_user(pool: &PgPool) -> Uuid {
    let mut tx = begin_as(pool, None, "admin").await.unwrap();
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'integrity-check', 'active') RETURNING id",
    )
    .bind(format!("integrity-{}@test.local", Uuid::new_v4()))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

/// `(files_total, files_checked, files_reused, files_new, files_changed, bytes_checked)`.
async fn run_counters(pool: &PgPool, id: Uuid) -> (i64, i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT files_total, files_checked, files_reused, files_new, files_changed, bytes_checked
           FROM historical_integrity_runs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn wait_terminal(pool: &PgPool, id: Uuid) -> String {
    for _ in 0..120 {
        match integrity_run_status(pool, id).await.unwrap() {
            Some(status) if status == STATUS_QUEUED || status == STATUS_RUNNING => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Some(status) => return status,
            None => panic!("integrity run disappeared"),
        }
    }
    panic!("integrity run did not finish");
}

async fn integrity_summary_json(pool: &PgPool, user: Uuid) -> serde_json::Value {
    let dir = std::env::var("CLOB_CAPTURE_DATA_DIR").unwrap();
    let catalog = pommarket::historical_backtest::load_catalog(std::path::Path::new(&dir));
    pommarket::historical_data::integrity::integrity_summary(pool, Some(user), "user", &catalog)
        .await
        .unwrap()
}

fn first_segment(dir: &std::path::Path) -> std::path::PathBuf {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|name| name.to_str()) == Some("catalog") {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("parquet") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, &mut files);
    files.sort();
    files.into_iter().next().expect("fixture segment")
}

fn relative(root: &std::path::Path, path: &std::path::Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn full_check_fences_the_lease_reuses_unchanged_files_and_reports_corruption() {
    let dir = std::env::temp_dir().join(format!("integrity-e2e-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    write_synthetic_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", dir.to_string_lossy().to_string());

    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = create_user(&pool).await;

    // Fencing: a claimed run cannot be claimed by a second worker while the lease is fresh.
    let fenced = request_integrity_check(&pool, Some(user), "user")
        .await
        .unwrap();
    let claimed = claim_integrity_run(&pool, "integrity-e2e", 120)
        .await
        .unwrap();
    assert_eq!(claimed, Some(fenced), "a queued run must be claimable");
    let stolen = claim_integrity_run(&pool, "other-worker", 120)
        .await
        .unwrap();
    assert_eq!(stolen, None, "a fresh lease must not be stolen");
    assert!(cancel_integrity_check(&pool, Some(user), "user", fenced)
        .await
        .unwrap());

    // The worker tick runs the queued check to completion.
    let run_id = request_integrity_check(&pool, Some(user), "user")
        .await
        .unwrap();
    tick_integrity_runs(&pool).await.unwrap();
    let status = wait_terminal(&pool, run_id).await;
    assert_eq!(status, STATUS_COMPLETED);
    let summary = integrity_summary_json(&pool, user).await;
    let files_total = summary["files_total"].as_i64().unwrap();
    assert!(files_total >= 2, "fixture should have several segments");
    assert_eq!(summary["files_checked"].as_i64().unwrap(), files_total);
    assert_eq!(summary["files_corrupt"].as_i64().unwrap(), 0);
    assert!(summary["last_successful_full_check_at"].is_string());
    assert_eq!(summary["pending"]["files"].as_i64().unwrap(), 0);

    // A second check reuses every unchanged file without reading it again.
    let second = request_integrity_check(&pool, Some(user), "user")
        .await
        .unwrap();
    assert_ne!(second, run_id);
    tick_integrity_runs(&pool).await.unwrap();
    assert_eq!(wait_terminal(&pool, second).await, STATUS_COMPLETED);
    let (total, checked, reused, _new, _changed, bytes) = run_counters(&pool, second).await;
    assert_eq!(checked, total);
    assert_eq!(reused, total, "unchanged files must be reused");
    assert_eq!(bytes, 0, "reused files must not be hashed again");

    // A corrupted segment is found and reported.
    let victim = first_segment(&dir);
    std::fs::write(&victim, b"corrupted segment").unwrap();
    let third = request_integrity_check(&pool, Some(user), "user")
        .await
        .unwrap();
    tick_integrity_runs(&pool).await.unwrap();
    assert_eq!(
        wait_terminal(&pool, third).await,
        STATUS_COMPLETED_WITH_ERRORS
    );
    let summary = integrity_summary_json(&pool, user).await;
    assert!(
        summary["files_corrupt"].as_i64().unwrap() + summary["files_unreadable"].as_i64().unwrap()
            >= 1
    );
    let victim_path = relative(&dir, &victim);
    assert!(summary["problems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["path"].as_str().unwrap_or_default() == victim_path));

    // Cancellation is honoured and a cancelled run is never picked up.
    let fourth = request_integrity_check(&pool, Some(user), "user")
        .await
        .unwrap();
    assert!(cancel_integrity_check(&pool, Some(user), "user", fourth)
        .await
        .unwrap());
    assert_eq!(
        integrity_run_status(&pool, fourth).await.unwrap().unwrap(),
        STATUS_CANCELLED
    );
    tick_integrity_runs(&pool).await.unwrap();
    assert_eq!(
        integrity_run_status(&pool, fourth).await.unwrap().unwrap(),
        STATUS_CANCELLED,
        "a cancelled run must never be picked up again"
    );

    std::fs::remove_dir_all(dir).ok();
}
