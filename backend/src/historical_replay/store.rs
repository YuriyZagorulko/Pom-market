//! Persistence for GDSM historical replay runs (isolated ledger).

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

use super::config_hash::{config_fingerprint, CreateRunOutcome};
use super::progress::{build_progress, ProgressInput, STAGE_QUEUED};

/// Returned by fenced writes (`touch_lock`, `update_running_progress`) when the run is no longer
/// owned by the calling worker — i.e. another worker reclaimed an expired lease. The heartbeat
/// turns this into "lease lost" so a fenced worker stops instead of believing it still owns the
/// run (and so it can never overwrite the new owner's state).
pub const LEASE_LOST_ERROR: &str = "replay run is not owned by worker (lease lost)";

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct ReplayRunRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub status: String,
    pub fingerprint: Option<String>,
    pub config_fingerprint: Option<String>,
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

/// Statuses that block a second identical submission.
pub const ACTIVE_REPLAY_STATUSES: [&str; 4] = ["draft", "ready", "running", "paused"];

const RUN_COLUMNS: &str = "id, user_id, status, fingerprint, config_fingerprint, config, progress, resume, report, error,
            worker_id, locked_at, created_at, started_at, finished_at, audit_summary, analytics_report";

/// How [`create_or_get_active_run`] should treat a newly inserted row.
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateRunOptions<'a> {
    /// Insert as `ready` (queue for the worker) instead of an editable `draft`,
    /// and promote an existing draft of the same config inside the same transaction.
    pub queue_now: bool,
    /// Catalog-derived tape identity stored on the row when queueing.
    pub tape_fingerprint: Option<&'a str>,
}

pub async fn create_run(pool: &PgPool, user_id: Uuid, config: &Value) -> Result<Uuid, String> {
    Ok(
        create_or_get_active_run(pool, user_id, config, CreateRunOptions::default())
            .await?
            .id,
    )
}

/// Insert a run (draft or ready) or return the existing active run with the same config fingerprint.
///
/// Concurrency: submissions for one user are serialized with a transaction-scoped
/// advisory lock, so the read-then-insert below cannot race itself. The partial unique
/// index `gdsm_replay_runs_active_config_fingerprint` is the database backstop; if it
/// still rejects the insert (a writer outside this lock won), the winning row is
/// re-read and returned instead of failing the caller.
pub async fn create_or_get_active_run(
    pool: &PgPool,
    user_id: Uuid,
    config: &Value,
    options: CreateRunOptions<'_>,
) -> Result<CreateRunOutcome, String> {
    let fp = config_fingerprint(config)?;
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('gdsm-replay-create'), hashtext($1::text))")
        .bind(user_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    if let Some((id, status)) = select_active_run(&mut *tx, user_id, &fp).await? {
        let mut status = status;
        if options.queue_now && status == "draft" {
            if let Some(next) =
                promote_draft(&mut *tx, user_id, id, options.tape_fingerprint).await?
            {
                status = next;
            }
        }
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(CreateRunOutcome {
            id,
            status,
            existing: true,
        });
    }
    let initial_status = if options.queue_now { "ready" } else { "draft" };
    let queued_progress = build_progress(&ProgressInput {
        status: initial_status.into(),
        current_stage: STAGE_QUEUED.into(),
        ..ProgressInput::default()
    });
    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_replay_runs
            (user_id, status, config, config_fingerprint, fingerprint, progress)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id",
    )
    .bind(user_id)
    .bind(initial_status)
    .bind(config)
    .bind(&fp)
    .bind(options.tape_fingerprint)
    .bind(&queued_progress)
    .fetch_one(&mut *tx)
    .await;
    match inserted {
        Ok(id) => {
            tx.commit().await.map_err(|err| err.to_string())?;
            Ok(CreateRunOutcome {
                id,
                status: initial_status.into(),
                existing: false,
            })
        }
        Err(err) => {
            drop(tx);
            if !is_unique_violation(&err) {
                return Err(err.to_string());
            }
            let existing = select_active_run(pool, user_id, &fp)
                .await?
                .ok_or_else(|| {
                    "replay submission conflicted with a concurrent launch; retry shortly"
                        .to_string()
                })?;
            Ok(CreateRunOutcome {
                id: existing.0,
                status: existing.1,
                existing: true,
            })
        }
    }
}

async fn select_active_run<'c, E>(
    executor: E,
    user_id: Uuid,
    fp: &str,
) -> Result<Option<(Uuid, String)>, String>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, status FROM gdsm_replay_runs
         WHERE user_id = $1 AND config_fingerprint = $2
           AND status IN ('draft', 'ready', 'running', 'paused')
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(user_id)
    .bind(fp)
    .fetch_optional(executor)
    .await
    .map_err(|err| err.to_string())
}

async fn promote_draft<'c, E>(
    executor: E,
    user_id: Uuid,
    id: Uuid,
    tape_fingerprint: Option<&str>,
) -> Result<Option<String>, String>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    sqlx::query_scalar::<_, String>(
        "UPDATE gdsm_replay_runs
         SET status = 'ready', fingerprint = COALESCE($3, fingerprint), worker_id = NULL, locked_at = NULL
         WHERE id = $1 AND user_id = $2 AND status = 'draft'
         RETURNING status",
    )
    .bind(id)
    .bind(user_id)
    .bind(tape_fingerprint)
    .fetch_optional(executor)
    .await
    .map_err(|err| err.to_string())
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|db| db.code())
        .map(|code| code == "23505")
        .unwrap_or(false)
}

pub async fn get_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Option<ReplayRunRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let sql = format!("SELECT {RUN_COLUMNS} FROM gdsm_replay_runs WHERE id = $1 AND user_id = $2");
    let row = sqlx::query_as::<_, ReplayRunRow>(&sql)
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
    let sql = format!("SELECT {RUN_COLUMNS} FROM gdsm_replay_runs WHERE id = $1");
    let row = sqlx::query_as::<_, ReplayRunRow>(&sql)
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
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM gdsm_replay_runs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50"
    );
    let rows = sqlx::query_as::<_, ReplayRunRow>(&sql)
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows)
}

/// One page of runs plus the total row count for that user.
pub struct ReplayPage {
    pub rows: Vec<ReplayRunRow>,
    pub total: i64,
}

/// Server-side page of replay runs, newest first with a deterministic tie-break.
///
/// Only `page_size` rows leave PostgreSQL; the total is a separate `COUNT(*)` executed in the
/// same transaction (user-scoped by RLS), so the client always sees a consistent pair of
/// values. `page` beyond the last page returns an empty `rows` with an accurate `total`.
pub async fn list_runs_page(
    pool: &PgPool,
    user_id: Uuid,
    page: i64,
    page_size: i64,
) -> Result<ReplayPage, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM gdsm_replay_runs WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    let sql = format!(
        "SELECT {RUN_COLUMNS} FROM gdsm_replay_runs WHERE user_id = $1 \
         ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
    );
    let rows = sqlx::query_as::<_, ReplayRunRow>(&sql)
        .bind(user_id)
        .bind(page_size)
        .bind((page - 1).max(0) * page_size)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(ReplayPage { rows, total })
}

/// Delete one run and its exclusively owned rows (`gdsm_replay_journal`, `gdsm_replay_decisions`
/// cascade). Shared Historical Capture data, Parquet segments and integrity records are never
/// touched — no replay run owns any of them.
///
/// The row is locked `FOR UPDATE` before the status check so a worker that is claiming the run
/// either finishes first (we then see the new status) or waits behind us and finds no row.
/// Active runs (`ready`, `running`, `paused`) are refused, never cancelled implicitly.
pub async fn delete_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<super::deletion::DeleteOutcome, String> {
    use super::deletion::{is_active, DeleteOutcome};

    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM gdsm_replay_runs WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let Some(status) = status else {
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(DeleteOutcome::NotFound);
    };
    if is_active(&status) {
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(DeleteOutcome::Active { status });
    }
    sqlx::query("DELETE FROM gdsm_replay_runs WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(DeleteOutcome::Deleted { status })
}

pub async fn patch_run(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    status: Option<&str>,
    config: Option<&Value>,
    fingerprint: Option<&str>,
) -> Result<bool, String> {
    // The idempotency fingerprint must move with the config, otherwise an edited
    // active run would no longer dedupe against an identical resubmission.
    let config_fp = match config {
        Some(cfg) => Some(config_fingerprint(cfg)?),
        None => None,
    };
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET
            status = COALESCE($3, status),
            config = COALESCE($4, config),
            fingerprint = COALESCE($5, fingerprint),
            config_fingerprint = COALESCE($6, config_fingerprint)
         WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .bind(status)
    .bind(config)
    .bind(fingerprint)
    .bind(config_fp.as_deref())
    .execute(&mut *tx)
    .await
    .map_err(|err| {
        if is_unique_violation(&err) {
            "another active replay already uses this configuration; stop or wait for it first"
                .to_string()
        } else {
            err.to_string()
        }
    })?;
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

/// Claim the next eligible replay job **atomically with global admission**.
///
/// Admission and claiming are one transaction guarded by a transaction-scoped advisory
/// lock, so any number of worker processes/containers share one global execution limit:
///
/// * `pg_advisory_xact_lock` serializes every claim attempt (no count-then-claim race).
/// * Only **live** `running` rows (a lease refreshed within `stale_secs`) consume capacity.
///   A crashed worker's lease ages out, so its slot is reclaimable and never leaks.
/// * Queued `ready` rows never consume a slot: 1 running + N ready is admitted one at a time.
/// * Ordering stays FIFO (`created_at, id`), and the row is locked `FOR UPDATE SKIP LOCKED`
///   so two workers can never claim the same row.
///
/// `max_running` is the global execution limit (`GDSM_REPLAY_MAX_CONCURRENT_JOBS`).
pub async fn claim_run(
    pool: &PgPool,
    worker_id: &str,
    stale_secs: i64,
    max_running: usize,
) -> Result<Option<WorkerClaim>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    // Global admission mutex: held until this transaction ends, so capacity is evaluated
    // and consumed atomically with respect to every other worker process.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('gdsm-replay-admission'))")
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    // Capacity counts *other* workers' live jobs: a run this worker already owns (a batch
    // continuation) must not block its own next claim.
    let running = count_foreign_running_jobs(&mut *tx, stale_secs, worker_id).await?;
    // `usize::MAX` (tests / "unlimited") must not overflow into a negative limit.
    let limit = i64::try_from(max_running).unwrap_or(i64::MAX);
    if running >= limit {
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(None);
    }
    let row = sqlx::query_as::<_, (Uuid, Uuid, Value, Option<Value>, Value)>(
        "UPDATE gdsm_replay_runs SET worker_id = $1, locked_at = now(),
            status = 'running',
            started_at = COALESCE(started_at, now())
         WHERE id = (
            SELECT id FROM gdsm_replay_runs
            WHERE status = 'ready'
               OR (status = 'running'
                   AND (worker_id = $1
                        OR worker_id IS NULL
                        OR locked_at IS NULL
                        OR locked_at < now() - make_interval(secs => $2)))
            ORDER BY created_at, id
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

/// Jobs that are actively executing: `running` with a lease refreshed within `stale_secs`.
///
/// Rows whose lease has expired are reclaimable, so they must not hold a concurrency slot.
async fn count_live_running_jobs<'c, E>(executor: E, stale_secs: i64) -> Result<i64, String>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_runs
          WHERE status = 'running'
            AND locked_at IS NOT NULL
            AND locked_at >= now() - make_interval(secs => $1)",
    )
    .bind(stale_secs)
    .fetch_one(executor)
    .await
    .map_err(|err| err.to_string())
}

/// Live `running` jobs owned by someone else: what a claim attempt must fit within.
async fn count_foreign_running_jobs<'c, E>(
    executor: E,
    stale_secs: i64,
    worker_id: &str,
) -> Result<i64, String>
where
    E: sqlx::Executor<'c, Database = sqlx::Postgres>,
{
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_runs
          WHERE status = 'running'
            AND locked_at IS NOT NULL
            AND locked_at >= now() - make_interval(secs => $1)
            AND worker_id IS DISTINCT FROM $2",
    )
    .bind(stale_secs)
    .bind(worker_id)
    .fetch_one(executor)
    .await
    .map_err(|err| err.to_string())
}

/// Global execution occupancy for diagnostics (live `running` jobs only).
pub async fn count_active_replay_jobs(pool: &PgPool, stale_secs: i64) -> Result<i64, String> {
    count_live_running_jobs(pool, stale_secs).await
}

/// Execution occupancy that counts against this worker (`max_concurrent_jobs` fast path).
pub async fn count_foreign_active_replay_jobs(
    pool: &PgPool,
    stale_secs: i64,
    worker_id: &str,
) -> Result<i64, String> {
    count_foreign_running_jobs(pool, stale_secs, worker_id).await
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
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET progress = $3, locked_at = now()
         WHERE id = $1 AND worker_id = $2 AND status = 'running'",
    )
    .bind(id)
    .bind(worker_id)
    .bind(progress)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if updated.rows_affected() == 0 {
        return Err(LEASE_LOST_ERROR.into());
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

/// Renew the lease. Fails (instead of silently succeeding) when this worker no longer owns the
/// run, so the heartbeat detects a stolen lease rather than believing it still holds it.
pub async fn touch_lock(pool: &PgPool, id: Uuid, worker_id: &str) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_replay_runs SET locked_at = now() WHERE id = $1 AND worker_id = $2",
    )
    .bind(id)
    .bind(worker_id)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if updated.rows_affected() == 0 {
        return Err(LEASE_LOST_ERROR.into());
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

/// Current status of a run (worker role). Cheap enough to poll from a heartbeat thread.
pub async fn run_status_worker(pool: &PgPool, id: Uuid) -> Result<Option<String>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let status =
        sqlx::query_scalar::<_, String>("SELECT status FROM gdsm_replay_runs WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(status)
}

pub async fn save_checkpoint(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &Value,
    resume: &Value,
    status: &str,
) -> Result<(), String> {
    persist_progress_and_release(pool, id, worker_id, progress, Some(resume), status, None).await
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
        Some(resume) => sqlx::query(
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
        .rows_affected(),
        None => sqlx::query(
            "UPDATE gdsm_replay_runs SET progress = $3, locked_at = now()
                 WHERE id = $1 AND worker_id = $2 AND status = 'running'",
        )
        .bind(id)
        .bind(worker_id)
        .bind(progress)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected(),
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
    // Fence the journal write: if another worker took the lease we must not mix
    // our step rows into its run. A user pause/stop clears `worker_id`, so allow
    // journal persistence for those statuses (the partial journal must be kept).
    let owner: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT worker_id, status FROM gdsm_replay_runs WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    let Some((owner_worker, current_status)) = owner else {
        return Err("replay run no longer exists".into());
    };
    let owns_run = owner_worker.as_deref() == Some(worker_id);
    let user_control = current_status == "stopped" || current_status == "paused";
    if !owns_run && !user_control {
        return Err("checkpoint rejected: run is owned by another worker".into());
    }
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
                // A batch continuation (`running`) keeps ownership: the job is still executing, so
                // it must keep its global slot and its lease. Only user-driven stops (paused /
                // stopped) release the run. The worker re-claims its *own* row on the next tick.
                "UPDATE gdsm_replay_runs SET progress = $3, resume = $4, status = $5,
                    worker_id = CASE WHEN $5 = 'running' THEN worker_id ELSE NULL END,
                    locked_at = CASE WHEN $5 = 'running' THEN now() ELSE NULL END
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
                    worker_id = CASE WHEN $4 = 'running' THEN worker_id ELSE NULL END,
                    locked_at = CASE WHEN $4 = 'running' THEN now() ELSE NULL END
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

pub async fn release_claim_to_ready(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
) -> Result<bool, String> {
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
         WHERE id = $1 AND worker_id = $2 AND status = 'running'",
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
        // The user stopped or paused the run while the last batch was finishing.
        // Keep their status, but still persist the journal rows, report and the
        // final progress snapshot so nothing is silently dropped.
        let user_stopped = sqlx::query(
            "UPDATE gdsm_replay_runs SET progress = $2, report = COALESCE($3, report),
                error = COALESCE($4, error), finished_at = now()
             WHERE id = $1 AND status IN ('stopped', 'paused')",
        )
        .bind(id)
        .bind(progress)
        .bind(report)
        .bind(error)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected();
        if user_stopped == 0 {
            return Err("finish_run_with_journal: run not owned by worker".into());
        }
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn append_decisions(
    pool: &PgPool,
    run_id: Uuid,
    rows: &[(String, i64, i64, String, String, Value)],
) -> Result<(), String> {
    append_decision_rows(pool, run_id, rows.iter().map(|row| {
        let (id, step, timestamp, condition, action, payload) = row;
        Ok((id.as_str(), *step, *timestamp, condition.as_str(), action.as_str(), payload))
    })).await
}

pub(crate) async fn append_decision_rows<I, C, A, P>(
    pool: &PgPool,
    run_id: Uuid,
    rows: impl Iterator<Item = Result<(I, i64, i64, C, A, P), String>>,
) -> Result<(), String>
where
    I: AsRef<str>,
    C: AsRef<str>,
    A: AsRef<str>,
    P: std::borrow::Borrow<Value>,
{
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for row in rows {
        let (decision_id, step_index, historical_ts, condition_id, action, payload) = row?;
        sqlx::query(
            "INSERT INTO gdsm_replay_decisions (run_id, decision_id, step_index, historical_ts, condition_id, action, payload)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (run_id, decision_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(decision_id.as_ref())
        .bind(step_index)
        .bind(historical_ts)
        .bind(condition_id.as_ref())
        .bind(action.as_ref())
        .bind(payload.borrow())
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

/// One page of decisions for the finalization analytics, ordered by `(step_index, decision_id)`.
///
/// Finalization must not materialize every decision payload: at 13 markets x 6 h that is ~125k
/// rows and several GiB of `serde_json::Value` (the observed 4.7 GiB peak). Callers stream pages
/// with [`list_decisions_page_worker`] and aggregate incrementally instead.
pub async fn list_decisions_page_worker(
    pool: &PgPool,
    run_id: Uuid,
    after_step: i64,
    after_id: &str,
    limit: i64,
) -> Result<Vec<(i64, String, String, i64, Value)>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query_as::<_, (i64, String, String, i64, Value)>(
        "SELECT step_index, decision_id, action, historical_ts, payload
           FROM gdsm_replay_decisions
          WHERE run_id = $1 AND (step_index, decision_id) > ($2, $3)
          ORDER BY step_index, decision_id
          LIMIT $4",
    )
    .bind(run_id)
    .bind(after_step)
    .bind(after_id)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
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
