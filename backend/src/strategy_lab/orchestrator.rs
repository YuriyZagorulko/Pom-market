//! Batch replay orchestration on top of Historical Replay (sequential, one variant replay at a time).

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;
use crate::historical_replay::get_run_worker;
use crate::historical_replay::{queue_replay_from_config, set_user_status};
use crate::strategy_lab::store::{ExperimentRow, VariantRow};

const TERMINAL_RUN: &[&str] = &["completed", "failed", "stopped"];
const ACTIVE_RUN: &[&str] = &["ready", "running", "paused"];

pub fn compute_progress(variants: &[VariantRow]) -> Value {
    let total = variants.len() as u64;
    let mut completed = 0u64;
    let mut failed = 0u64;
    let mut pending = 0u64;
    let mut running = 0u64;
    let mut skipped = 0u64;
    let mut cancelled = 0u64;
    let mut current: Option<&VariantRow> = None;
    for v in variants {
        match v.status.as_str() {
            "completed" => completed += 1,
            "failed" => failed += 1,
            "pending" => pending += 1,
            "running" => {
                running += 1;
                current = Some(v);
            }
            "skipped" => skipped += 1,
            "cancelled" => cancelled += 1,
            _ => pending += 1,
        }
    }
    if current.is_none() {
        current = variants
            .iter()
            .find(|v| v.replay_run_id.is_some() && v.status == "running");
    }
    json!({
        "total_variants": total,
        "completed_variants": completed,
        "failed_variants": failed,
        "pending_variants": pending,
        "running_variants": running,
        "skipped_variants": skipped,
        "cancelled_variants": cancelled,
        "current_variant_id": current.map(|v| v.id),
        "current_variant_label": current.map(|v| v.label.as_str()),
        "current_replay_run_id": current.and_then(|v| v.replay_run_id),
    })
}

pub fn can_start(status: &str, locked: bool) -> Result<(), String> {
    if !locked {
        return Err("experiment must be locked before start".into());
    }
    match status {
        "draft" => Ok(()),
        "queued" => Ok(()),
        "running" | "cancel_requested" => Err("experiment is already running".into()),
        "completed" | "failed" | "cancelled" => Err("experiment has already finished".into()),
        other => Err(format!("cannot start from status {other}")),
    }
}

pub async fn start_experiment(
    pool: &PgPool,
    user_id: Uuid,
    experiment_id: Uuid,
) -> Result<ExperimentRow, String> {
    let exp = crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    let locked = exp.locked_at.is_some();
    can_start(&exp.status, locked)?;
    if exp.dataset_fingerprint.as_deref().unwrap_or("").is_empty() {
        return Err("dataset fingerprint missing; lock experiment first".into());
    }
    let variants = crate::strategy_lab::store::list_variants(pool, user_id, experiment_id).await?;
    if variants.is_empty() {
        return Err("no variants".into());
    }
    for v in &variants {
        if v.config_snapshot.is_none() || v.config_hash.as_deref().unwrap_or("").is_empty() {
            return Err(format!("variant {} missing config snapshot", v.label));
        }
    }
    if exp.status == "queued" {
        return crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
            .await?
            .ok_or_else(|| "experiment not found".to_string());
    }
    let progress = compute_progress(&variants);
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_strategy_experiments SET status = 'queued', progress = $3, started_at = COALESCE(started_at, now())
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL AND locked_at IS NOT NULL AND status = 'draft'",
    )
    .bind(experiment_id)
    .bind(user_id)
    .bind(&progress)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    if updated.rows_affected() == 0 {
        return Err("could not queue experiment (already started or not draft)".into());
    }
    crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())
}

pub async fn cancel_experiment(
    pool: &PgPool,
    user_id: Uuid,
    experiment_id: Uuid,
) -> Result<ExperimentRow, String> {
    let exp = crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    match exp.status.as_str() {
        "completed" | "failed" | "cancelled" => {
            return Ok(exp);
        }
        "queued" => {
            let mut tx = begin_as(pool, Some(user_id), "user")
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiment_variants SET status = 'skipped'
                 WHERE experiment_id = $1 AND status = 'pending'",
            )
            .bind(experiment_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiments SET status = 'cancelled', cancel_requested_at = now(), finished_at = now()
                 WHERE id = $1 AND user_id = $2",
            )
            .bind(experiment_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
        }
        "running" | "cancel_requested" => {
            let variants =
                crate::strategy_lab::store::list_variants(pool, user_id, experiment_id).await?;
            for v in variants.iter().filter(|v| v.status == "running") {
                if let Some(run_id) = v.replay_run_id {
                    let _ = set_user_status(
                        pool,
                        user_id,
                        run_id,
                        &["running", "paused", "ready"],
                        "stopped",
                    )
                    .await;
                }
            }
            let mut tx = begin_as(pool, Some(user_id), "user")
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiments SET status = 'cancel_requested', cancel_requested_at = COALESCE(cancel_requested_at, now())
                 WHERE id = $1 AND user_id = $2 AND status IN ('running', 'cancel_requested')",
            )
            .bind(experiment_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
        }
        "draft" => {
            let mut tx = begin_as(pool, Some(user_id), "user")
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiments SET status = 'cancelled', finished_at = now()
                 WHERE id = $1 AND user_id = $2",
            )
            .bind(experiment_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
        }
        other => return Err(format!("cannot cancel from status {other}")),
    }
    crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())
}

async fn list_worker_experiments(pool: &PgPool) -> Result<Vec<ExperimentRow>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as::<_, ExperimentRow>(
        "SELECT id, user_id, name, description, status, dataset_condition_id, dataset_fingerprint,
                fairness_bundle, baseline_gdsm_config, progress, experiment_report, locked_at,
                cancel_requested_at, created_at, started_at, finished_at, deleted_at
         FROM gdsm_strategy_experiments
         WHERE deleted_at IS NULL AND status IN ('queued', 'running', 'cancel_requested')
         ORDER BY created_at",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

async fn list_variants_worker(
    pool: &PgPool,
    experiment_id: Uuid,
) -> Result<Vec<VariantRow>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as::<_, VariantRow>(
        "SELECT id, experiment_id, label, display_name, ordinal, config_snapshot, config_hash, gdsm_diff,
                baseline_variant_id, replay_run_id, status, error, created_at
         FROM gdsm_strategy_experiment_variants
         WHERE experiment_id = $1
         ORDER BY ordinal",
    )
    .bind(experiment_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

async fn sync_variant_from_replay(
    pool: &PgPool,
    user_id: Uuid,
    variant: &VariantRow,
) -> Result<VariantRow, String> {
    let Some(run_id) = variant.replay_run_id else {
        return Ok(variant.clone());
    };
    let Some(run) = get_run_worker(pool, run_id).await? else {
        return Ok(variant.clone());
    };
    if ACTIVE_RUN.contains(&run.status.as_str()) {
        if variant.status != "running" {
            let mut tx = begin_as(pool, None, "worker")
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiment_variants SET status = 'running' WHERE id = $1 AND experiment_id = $2",
            )
            .bind(variant.id)
            .bind(variant.experiment_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
        }
        return list_variants_worker(pool, variant.experiment_id)
            .await?
            .into_iter()
            .find(|v| v.id == variant.id)
            .ok_or_else(|| "variant missing".to_string());
    }
    if !TERMINAL_RUN.contains(&run.status.as_str()) {
        return Ok(variant.clone());
    }
    let (vstatus, err): (&str, Option<&str>) = match run.status.as_str() {
        "completed" => ("completed", None),
        "failed" => ("failed", run.error.as_deref()),
        "stopped" => ("cancelled", Some("stopped")),
        _ => ("failed", Some(run.status.as_str())),
    };
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategy_experiment_variants SET status = $3, error = COALESCE($4, error)
         WHERE id = $1 AND experiment_id = $2 AND status = 'running'",
    )
    .bind(variant.id)
    .bind(variant.experiment_id)
    .bind(vstatus)
    .bind(err)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    list_variants_worker(pool, variant.experiment_id)
        .await?
        .into_iter()
        .find(|v| v.id == variant.id)
        .ok_or_else(|| "variant missing".to_string())
}

async fn finalize_experiment_if_done(
    pool: &PgPool,
    exp: &ExperimentRow,
    variants: &[VariantRow],
) -> Result<(), String> {
    let open = variants
        .iter()
        .any(|v| matches!(v.status.as_str(), "pending" | "running"));
    if open {
        return Ok(());
    }
    let failed = variants.iter().any(|v| v.status == "failed");
    let final_status =
        if exp.status == "cancel_requested" || variants.iter().any(|v| v.status == "cancelled") {
            "cancelled"
        } else if failed {
            "failed"
        } else {
            "completed"
        };
    let progress = compute_progress(variants);
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategy_experiments SET status = $2, progress = $3, finished_at = now()
         WHERE id = $1 AND status IN ('running', 'cancel_requested', 'queued')",
    )
    .bind(exp.id)
    .bind(final_status)
    .bind(&progress)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn any_active_replay_globally(pool: &PgPool) -> Result<bool, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM gdsm_replay_runs WHERE status IN ('ready', 'running', 'paused')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(count > 0)
}

async fn start_next_variant(
    pool: &PgPool,
    exp: &ExperimentRow,
    variants: &[VariantRow],
) -> Result<(), String> {
    if exp.status == "cancel_requested" {
        let pending: Vec<_> = variants.iter().filter(|v| v.status == "pending").collect();
        if pending.is_empty() {
            return finalize_experiment_if_done(pool, exp, variants).await;
        }
        for v in pending {
            let mut tx = begin_as(pool, None, "worker")
                .await
                .map_err(|e| e.to_string())?;
            sqlx::query(
                "UPDATE gdsm_strategy_experiment_variants SET status = 'skipped' WHERE id = $1 AND status = 'pending'",
            )
            .bind(v.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
        }
        let refreshed = list_variants_worker(pool, exp.id).await?;
        return finalize_experiment_if_done(pool, exp, &refreshed).await;
    }
    if variants.iter().any(|v| v.status == "running") {
        return Ok(());
    }
    let Some(next) = variants.iter().find(|v| v.status == "pending") else {
        return finalize_experiment_if_done(pool, exp, variants).await;
    };
    if next.replay_run_id.is_some() {
        let mut tx = begin_as(pool, None, "worker")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE gdsm_strategy_experiment_variants SET status = 'running' WHERE id = $1",
        )
        .bind(next.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    if any_active_replay_globally(pool).await? {
        return Ok(());
    }
    let config = next
        .config_snapshot
        .clone()
        .ok_or_else(|| "missing config snapshot".to_string())?;
    let run_id = queue_replay_from_config(pool, exp.user_id, &config).await?;
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategy_experiment_variants SET replay_run_id = $3, status = 'running'
         WHERE id = $1 AND experiment_id = $2 AND replay_run_id IS NULL AND status = 'pending'",
    )
    .bind(next.id)
    .bind(exp.id)
    .bind(run_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategy_experiments SET status = 'running', progress = $2
         WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(exp.id)
    .bind(compute_progress(variants))
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn tick_one_experiment(pool: &PgPool, exp: &ExperimentRow) -> Result<(), String> {
    let mut variants = list_variants_worker(pool, exp.id).await?;
    for v in variants
        .iter()
        .filter(|v| v.replay_run_id.is_some() && v.status == "running")
    {
        let _ = sync_variant_from_replay(pool, exp.user_id, v).await?;
    }
    variants = list_variants_worker(pool, exp.id).await?;
    let progress = compute_progress(&variants);
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("UPDATE gdsm_strategy_experiments SET progress = $2 WHERE id = $1")
        .bind(exp.id)
        .bind(&progress)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    start_next_variant(pool, exp, &variants).await
}

/// Worker tick: advance at most one batch experiment (sequential variants).
pub async fn tick_strategy_lab_experiments(pool: &PgPool) -> Result<(), String> {
    let experiments = list_worker_experiments(pool).await?;
    if experiments.is_empty() {
        return Ok(());
    }
    let active = experiments
        .iter()
        .find(|e| e.status == "running" || e.status == "cancel_requested");
    let target = active.or_else(|| experiments.iter().find(|e| e.status == "queued"));
    let Some(exp) = target else {
        return Ok(());
    };
    tick_one_experiment(pool, exp).await
}

pub async fn build_progress_report(
    pool: &PgPool,
    user_id: Uuid,
    experiment_id: Uuid,
) -> Result<Value, String> {
    let exp = crate::strategy_lab::store::get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    let variants = crate::strategy_lab::store::list_variants(pool, user_id, experiment_id).await?;
    let counters = compute_progress(&variants);
    let mut variant_rows = Vec::new();
    for v in &variants {
        let mut row = json!({
            "id": v.id,
            "label": v.label,
            "display_name": v.display_name,
            "status": v.status,
            "config_hash": v.config_hash,
            "replay_run_id": v.replay_run_id,
            "error": v.error,
        });
        if let Some(run_id) = v.replay_run_id {
            if let Ok(Some(run)) = get_run_worker(pool, run_id).await {
                row["replay_status"] = json!(run.status);
                row["replay_progress"] = run.progress.clone();
                if let Some(err) = &run.error {
                    row["replay_error"] = json!(err);
                }
            }
        }
        variant_rows.push(row);
    }
    Ok(json!({
        "experiment_id": exp.id,
        "status": exp.status,
        "cancel_requested_at": exp.cancel_requested_at,
        "started_at": exp.started_at,
        "finished_at": exp.finished_at,
        "dataset_fingerprint": exp.dataset_fingerprint,
        "counters": counters,
        "variants": variant_rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(status: &str, run_id: Option<Uuid>) -> VariantRow {
        VariantRow {
            id: Uuid::new_v4(),
            experiment_id: Uuid::new_v4(),
            label: "A".into(),
            display_name: "".into(),
            ordinal: 0,
            config_snapshot: None,
            config_hash: None,
            gdsm_diff: json!({}),
            baseline_variant_id: None,
            replay_run_id: run_id,
            status: status.into(),
            error: None,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn can_start_locked_draft() {
        assert!(can_start("draft", true).is_ok());
    }

    #[test]
    fn cannot_start_running() {
        assert!(can_start("running", true).is_err());
    }

    #[test]
    fn progress_counts() {
        let p = compute_progress(&[variant("completed", None), variant("pending", None)]);
        assert_eq!(p["total_variants"], 2);
        assert_eq!(p["completed_variants"], 1);
        assert_eq!(p["pending_variants"], 1);
    }
}
