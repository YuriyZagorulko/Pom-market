//! Persistence for GDSM historical replay runs (isolated ledger).

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct ReplayRunRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub status: String,
    pub fingerprint: Option<String>,
    pub config: Value,
    pub progress: Value,
    pub resume: Option<Value>,
    pub report: Option<Value>,
    pub error: Option<String>,
    pub worker_id: Option<String>,
    pub locked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub audit_summary: Option<Value>,
    pub analytics_report: Option<Value>,
}

pub struct WorkerClaim {
    pub id: Uuid,
    pub user_id: Uuid,
    pub config: Value,
    pub resume: Option<Value>,
    pub progress: Value,
}

pub async fn create_run(pool: &PgPool, user_id: Uuid, config: &Value) -> Result<Uuid, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_replay_runs (user_id, status, config)
         VALUES ($1, 'draft', $2)
         RETURNING id",
    )
    .bind(user_id)
    .bind(config)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(id)
}

pub async fn get_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Option<ReplayRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let row = sqlx::query_as::<_, ReplayRunRow>(
        "SELECT id, user_id, status, fingerprint, config, progress, resume, report, error,
                worker_id, locked_at, created_at, started_at, finished_at, audit_summary, analytics_report
         FROM gdsm_replay_runs WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(row)
}

pub async fn get_run_worker(pool: &PgPool, id: Uuid) -> Result<Option<ReplayRunRow>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let row = sqlx::query_as::<_, ReplayRunRow>(
        "SELECT id, user_id, status, fingerprint, config, progress, resume, report, error,
                worker_id, locked_at, created_at, started_at, finished_at, audit_summary, analytics_report
         FROM gdsm_replay_runs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(row)
}

pub async fn list_runs(pool: &PgPool, user_id: Uuid) -> Result<Vec<ReplayRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query_as::<_, ReplayRunRow>(
        "SELECT id, user_id, status, fingerprint, config, progress, resume, report, error,
                worker_id, locked_at, created_at, started_at, finished_at, audit_summary, analytics_report
         FROM gdsm_replay_runs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}

pub async fn patch_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    status: Option<&str>,
    config: Option<&Value>,
    fingerprint: Option<&str>,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET
            status = COALESCE($3, status),
            config = COALESCE($4, config),
            fingerprint = COALESCE($5, fingerprint)
         WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .bind(status)
    .bind(config)
    .bind(fingerprint)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(updated.rows_affected() > 0)
}

pub async fn set_user_status(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    from: &[&str],
    to: &str,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let from_list: Vec<String> = from.iter().map(|s| (*s).to_string()).collect();
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET status = $4, worker_id = NULL, locked_at = NULL
         WHERE id = $1 AND user_id = $2 AND status = ANY($3)",
    )
    .bind(id)
    .bind(user_id)
    .bind(&from_list)
    .bind(to)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(updated.rows_affected() > 0)
}

pub async fn claim_run(
    pool: &PgPool,
    worker_id: &str,
    stale_secs: i64,
) -> Result<Option<WorkerClaim>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let row = sqlx::query_as::<_, (Uuid, Uuid, Value, Option<Value>, Value)>(
        "UPDATE gdsm_replay_runs SET worker_id = $1, locked_at = now(),
            status = 'running',
            started_at = COALESCE(started_at, now())
         WHERE id = (
            SELECT id FROM gdsm_replay_runs
            WHERE status IN ('ready', 'running')
              AND (worker_id IS NULL OR locked_at < now() - make_interval(secs => $2))
            ORDER BY created_at
            FOR UPDATE SKIP LOCKED
            LIMIT 1
         )
         RETURNING id, user_id, config, resume, progress",
    )
    .bind(worker_id)
    .bind(stale_secs)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(
        row.map(|(id, user_id, config, resume, progress)| WorkerClaim {
            id,
            user_id,
            config,
            resume,
            progress,
        }),
    )
}

pub async fn update_running_progress(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "UPDATE gdsm_replay_runs SET progress = $3, locked_at = now()
         WHERE id = $1 AND worker_id = $2 AND status = 'running'",
    )
    .bind(id)
    .bind(worker_id)
    .bind(progress)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn touch_lock(pool: &PgPool, id: Uuid, worker_id: &str) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("UPDATE gdsm_replay_runs SET locked_at = now() WHERE id = $1 AND worker_id = $2")
        .bind(id)
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn save_checkpoint(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
    resume: &Value,
    status: &str,
) -> Result<(), String> {
    persist_progress_and_release(
        pool,
        id,
        worker_id,
        progress,
        Some(resume),
        status,
        None,
    )
    .await
}

/// Progress (and optional resume) while this worker still owns the batch — keeps the lease for finalization.
pub async fn checkpoint_in_batch(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
    resume: Option<&Value>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows = match resume {
        Some(resume) => {
            sqlx::query(
                "UPDATE gdsm_replay_runs SET progress = $3, resume = $4, locked_at = now()
                 WHERE id = $1 AND worker_id = $2 AND status = 'running'",
            )
            .bind(id)
            .bind(worker_id)
            .bind(progress)
            .bind(resume)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?
            .rows_affected()
        }
        None => {
            sqlx::query(
                "UPDATE gdsm_replay_runs SET progress = $3, locked_at = now()
                 WHERE id = $1 AND worker_id = $2 AND status = 'running'",
            )
            .bind(id)
            .bind(worker_id)
            .bind(progress)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?
            .rows_affected()
        }
    };
    if rows == 0 {
        return Err("checkpoint_in_batch: run not owned by worker".into());
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

/// Atomically append journal rows and checkpoint (progress + resume + status), then release the worker lease.
pub async fn persist_replay_batch(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
    resume: &Value,
    status: &str,
    journal_rows: &[(i64, i64, Value)],
) -> Result<(), String> {
    persist_progress_and_release(
        pool,
        id,
        worker_id,
        progress,
        Some(resume),
        status,
        Some(journal_rows),
    )
    .await
}

async fn persist_progress_and_release(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
    resume: Option<&Value>,
    status: &str,
    journal_rows: Option<&[(i64, i64, Value)]>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    if let Some(rows) = journal_rows {
        for (step_index, event_ts, payload) in rows {
            sqlx::query(
                "INSERT INTO gdsm_replay_journal (run_id, step_index, event_ts, payload)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (run_id, step_index) DO UPDATE SET payload = EXCLUDED.payload",
            )
            .bind(id)
            .bind(step_index)
            .bind(event_ts)
            .bind(payload)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
        }
    }
    match resume {
        Some(resume) => {
            sqlx::query(
                "UPDATE gdsm_replay_runs SET progress = $3, resume = $4, status = $5,
                    worker_id = NULL, locked_at = NULL
                 WHERE id = $1 AND worker_id = $2",
            )
            .bind(id)
            .bind(worker_id)
            .bind(progress)
            .bind(resume)
            .bind(status)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
        }
        None => {
            sqlx::query(
                "UPDATE gdsm_replay_runs SET progress = $3, status = $4,
                    worker_id = NULL, locked_at = NULL
                 WHERE id = $1 AND worker_id = $2",
            )
            .bind(id)
            .bind(worker_id)
            .bind(progress)
            .bind(status)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
        }
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn release_claim_to_ready(pool: &PgPool, id: Uuid, worker_id: &str) -> Result<bool, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET status = 'ready', worker_id = NULL, locked_at = NULL
         WHERE id = $1 AND worker_id = $2 AND status = 'running'",
    )
    .bind(id)
    .bind(worker_id)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(updated.rows_affected() > 0)
}

pub async fn finish_run(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    status: &str,
    progress: &Value,
    report: Option<&Value>,
    error: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<(), String> {
    finish_run_with_journal(
        pool,
        id,
        worker_id,
        status,
        progress,
        report,
        error,
        fingerprint,
        None,
    )
    .await
}

/// Atomically persist final journal rows and mark the run completed (or failed).
pub async fn finish_run_with_journal(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    status: &str,
    progress: &Value,
    report: Option<&Value>,
    error: Option<&str>,
    fingerprint: Option<&str>,
    journal_rows: Option<&[(i64, i64, Value)]>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    if let Some(rows) = journal_rows {
        for (step_index, event_ts, payload) in rows {
            sqlx::query(
                "INSERT INTO gdsm_replay_journal (run_id, step_index, event_ts, payload)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (run_id, step_index) DO UPDATE SET payload = EXCLUDED.payload",
            )
            .bind(id)
            .bind(step_index)
            .bind(event_ts)
            .bind(payload)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
        }
    }
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET status = $3, progress = $4, report = $5, error = $6,
            fingerprint = COALESCE($7, fingerprint), finished_at = now(),
            worker_id = NULL, locked_at = NULL, resume = NULL
         WHERE id = $1 AND worker_id = $2",
    )
    .bind(id)
    .bind(worker_id)
    .bind(status)
    .bind(progress)
    .bind(report)
    .bind(error)
    .bind(fingerprint)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?
    .rows_affected();
    if updated == 0 {
        return Err("finish_run_with_journal: run not owned by worker".into());
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn append_decisions(
    pool: &PgPool,
    run_id: Uuid,
    rows: &[(String, i64, i64, String, String, Value)],
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for (decision_id, step_index, historical_ts, condition_id, action, payload) in rows {
        sqlx::query(
            "INSERT INTO gdsm_replay_decisions (run_id, decision_id, step_index, historical_ts, condition_id, action, payload)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (run_id, decision_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(decision_id)
        .bind(step_index)
        .bind(historical_ts)
        .bind(condition_id)
        .bind(action)
        .bind(payload)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn count_decisions(pool: &PgPool, user_id: Uuid, run_id: Uuid) -> Result<i64, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_decisions d
         JOIN gdsm_replay_runs r ON r.id = d.run_id
         WHERE d.run_id = $1 AND r.user_id = $2",
    )
    .bind(run_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(count)
}

pub async fn list_decisions(
    pool: &PgPool,
    user_id: Uuid,
    run_id: Uuid,
    action: Option<&str>,
    action_prefix: Option<&str>,
    q: Option<&str>,
    after: i64,
    limit: i64,
) -> Result<Vec<(String, String, i64, i64, Value)>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let like = q.map(|text| format!("%{text}%"));
    let prefix = action_prefix.map(|p| format!("{p}%"));
    let rows = if let Some(action) = action {
        sqlx::query_as::<_, (String, String, i64, i64, Value)>(
            "SELECT d.decision_id, d.action, d.step_index, d.historical_ts, d.payload
             FROM gdsm_replay_decisions d
             JOIN gdsm_replay_runs r ON r.id = d.run_id
             WHERE d.run_id = $1 AND r.user_id = $2 AND d.action = $3 AND d.step_index > $4
             ORDER BY d.step_index, d.decision_id LIMIT $5",
        )
        .bind(run_id)
        .bind(user_id)
        .bind(action)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
    } else if like.is_some() || prefix.is_some() {
        let pattern = like.unwrap_or_else(|| "%".into());
        let act_like = prefix.unwrap_or_else(|| "%".into());
        sqlx::query_as::<_, (String, String, i64, i64, Value)>(
            "SELECT d.decision_id, d.action, d.step_index, d.historical_ts, d.payload
             FROM gdsm_replay_decisions d
             JOIN gdsm_replay_runs r ON r.id = d.run_id
             WHERE d.run_id = $1 AND r.user_id = $2 AND d.step_index > $3
               AND d.action LIKE $4
               AND (
                 d.decision_id ILIKE $5
                 OR d.payload->>'decision_reason' ILIKE $5
                 OR d.payload->>'condition_id' ILIKE $5
                 OR d.payload->>'related_order_id' ILIKE $5
                 OR d.payload->'execution'->>'order_id' ILIKE $5
               )
             ORDER BY d.step_index, d.decision_id LIMIT $6",
        )
        .bind(run_id)
        .bind(user_id)
        .bind(after)
        .bind(act_like)
        .bind(pattern)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
    } else if let Some(act_like) = prefix {
        sqlx::query_as::<_, (String, String, i64, i64, Value)>(
            "SELECT d.decision_id, d.action, d.step_index, d.historical_ts, d.payload
             FROM gdsm_replay_decisions d
             JOIN gdsm_replay_runs r ON r.id = d.run_id
             WHERE d.run_id = $1 AND r.user_id = $2 AND d.step_index > $3 AND d.action LIKE $4
             ORDER BY d.step_index, d.decision_id LIMIT $5",
        )
        .bind(run_id)
        .bind(user_id)
        .bind(after)
        .bind(act_like)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
    } else if let Some(pattern) = like {
        sqlx::query_as::<_, (String, String, i64, i64, Value)>(
            "SELECT d.decision_id, d.action, d.step_index, d.historical_ts, d.payload
             FROM gdsm_replay_decisions d
             JOIN gdsm_replay_runs r ON r.id = d.run_id
             WHERE d.run_id = $1 AND r.user_id = $2 AND d.step_index > $3
               AND (
                 d.decision_id ILIKE $4
                 OR d.payload->>'decision_reason' ILIKE $4
                 OR d.payload->>'condition_id' ILIKE $4
                 OR d.payload->>'related_order_id' ILIKE $4
                 OR d.payload->'execution'->>'order_id' ILIKE $4
               )
             ORDER BY d.step_index, d.decision_id LIMIT $5",
        )
        .bind(run_id)
        .bind(user_id)
        .bind(after)
        .bind(pattern)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
    } else {
        sqlx::query_as::<_, (String, String, i64, i64, Value)>(
            "SELECT d.decision_id, d.action, d.step_index, d.historical_ts, d.payload
             FROM gdsm_replay_decisions d
             JOIN gdsm_replay_runs r ON r.id = d.run_id
             WHERE d.run_id = $1 AND r.user_id = $2 AND d.step_index > $3
             ORDER BY d.step_index, d.decision_id LIMIT $4",
        )
        .bind(run_id)
        .bind(user_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
    };
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}

pub async fn list_all_decisions_worker(
    pool: &PgPool,
    run_id: Uuid,
) -> Result<Vec<(String, String, i64, Value)>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query_as::<_, (String, String, i64, Value)>(
        "SELECT decision_id, action, historical_ts, payload FROM gdsm_replay_decisions
         WHERE run_id = $1 ORDER BY step_index, decision_id",
    )
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}

pub async fn set_analytics_report(
    pool: &PgPool,
    run_id: Uuid,
    report: &Value,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("UPDATE gdsm_replay_runs SET analytics_report = $2 WHERE id = $1")
        .bind(run_id)
        .bind(report)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn set_audit_summary(pool: &PgPool, run_id: Uuid, summary: &Value) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("UPDATE gdsm_replay_runs SET audit_summary = $2 WHERE id = $1")
        .bind(run_id)
        .bind(summary)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn append_journal(
    pool: &PgPool,
    run_id: Uuid,
    _start_index: i64,
    rows: &[(i64, i64, Value)],
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for (step_index, event_ts, payload) in rows {
        sqlx::query(
            "INSERT INTO gdsm_replay_journal (run_id, step_index, event_ts, payload)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (run_id, step_index) DO UPDATE SET payload = EXCLUDED.payload",
        )
        .bind(run_id)
        .bind(step_index)
        .bind(event_ts)
        .bind(payload)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn list_journal(
    pool: &PgPool,
    user_id: Uuid,
    run_id: Uuid,
    after: i64,
    limit: i64,
) -> Result<Vec<(i64, i64, Value)>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query_as::<_, (i64, i64, Value)>(
        "SELECT j.step_index, j.event_ts, j.payload
         FROM gdsm_replay_journal j
         JOIN gdsm_replay_runs r ON r.id = j.run_id
         WHERE j.run_id = $1 AND r.user_id = $2 AND j.step_index > $3
         ORDER BY j.step_index ASC LIMIT $4",
    )
    .bind(run_id)
    .bind(user_id)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}
