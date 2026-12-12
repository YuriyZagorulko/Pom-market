//! Atomic journal + completion persistence (pommarket_test only).

mod test_support;

use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_replay::{
    checkpoint_in_batch, claim_run, create_run, finish_run_with_journal, get_run, list_journal,
    set_user_status,
};
use serde_json::json;
use test_support::local_pommarket_test_urls;

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn finish_run_with_journal_is_atomic() {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay-finalize', 'active') RETURNING id",
        )
        .bind(format!("replay-fin-{}@test.local", uuid::Uuid::new_v4()))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    let config = json!({
        "capital": "1000",
        "markets": [{
            "condition_id": "c",
            "yes_token": "y",
            "no_token": "n",
            "title": "t",
            "end_ts": 1
        }],
    });
    let run_id = create_run(&pool, user, &config).await.unwrap();
    set_user_status(&pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    let worker_id = "finalize-test-worker";
    let claimed = claim_run(&pool, worker_id, 60, usize::MAX)
        .await
        .unwrap()
        .expect("claim");
    assert_eq!(claimed.id, run_id);
    let progress = json!({"status": "running", "current_stage": "finalization"});
    let report = json!({"merges": 1});
    let journal_rows = vec![
        (0i64, 1_700_000_000_000i64, json!({"step": 0})),
        (1i64, 1_700_000_001_000i64, json!({"step": 1})),
    ];
    finish_run_with_journal(
        &pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some("fp-test"),
        Some(&journal_rows),
    )
    .await
    .unwrap();
    let row = get_run(&pool, user, run_id).await.unwrap().expect("row");
    assert_eq!(row.status, "completed");
    assert!(row.worker_id.is_none());
    assert_eq!(row.fingerprint.as_deref(), Some("fp-test"));
    let journal = list_journal(&pool, user, run_id, -1, 100).await.unwrap();
    assert_eq!(journal.len(), 2);
    finish_run_with_journal(
        &pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some("fp-test"),
        Some(&journal_rows),
    )
    .await
    .expect_err("second finish without claim must fail");
}

#[tokio::test]
#[ignore = "requires pommarket_test on 127.0.0.1:5440"]
async fn in_batch_checkpoint_keeps_lease_for_terminal_finish() {
    let urls = local_pommarket_test_urls();
    migrate(&urls.migration).await.unwrap();
    let pool = connect(&urls.migration).await.unwrap();
    let user = {
        let mut tx = begin_as(&pool, None, "admin").await.unwrap();
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'replay-chkpt', 'active') RETURNING id",
        )
        .bind(format!("replay-chk-{}@test.local", uuid::Uuid::new_v4()))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    let config = json!({
        "capital": "1000",
        "markets": [{
            "condition_id": "c",
            "yes_token": "y",
            "no_token": "n",
            "title": "t",
            "end_ts": 1
        }],
    });
    let run_id = create_run(&pool, user, &config).await.unwrap();
    set_user_status(&pool, user, run_id, &["draft"], "ready")
        .await
        .unwrap();
    let worker_id = "checkpoint-lease-worker";
    claim_run(&pool, worker_id, 60, usize::MAX)
        .await
        .unwrap()
        .expect("claim");
    let progress = json!({"status": "running", "current_stage": "dataset_preparation"});
    checkpoint_in_batch(&pool, run_id, worker_id, &progress, None)
        .await
        .unwrap();
    let mid = get_run(&pool, user, run_id).await.unwrap().expect("row");
    assert_eq!(mid.worker_id.as_deref(), Some(worker_id));
    assert_eq!(mid.status, "running");
    finish_run_with_journal(
        &pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        None,
        None,
        Some("fp-after-checkpoint"),
        None,
    )
    .await
    .unwrap();
    let done = get_run(&pool, user, run_id).await.unwrap().expect("row");
    assert_eq!(done.status, "completed");
    assert_eq!(done.fingerprint.as_deref(), Some("fp-after-checkpoint"));
}
