//! Strategy Lab persistence.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;
use crate::historical_backtest::MarketSpec;
use crate::strategy_lab::allowlist::merge_baseline_with_overrides;
use crate::strategy_lab::fingerprint::{config_hash, dataset_fingerprint};

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct ExperimentRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub name: String,
    pub description: String,
    pub status: String,
    pub dataset_condition_id: String,
    pub dataset_fingerprint: Option<String>,
    pub fairness_bundle: Value,
    pub baseline_gdsm_config: Value,
    pub progress: Value,
    pub experiment_report: Option<Value>,
    pub locked_at: Option<DateTime<Utc>>,
    pub cancel_requested_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct VariantRow {
    pub id: Uuid,
    pub experiment_id: Uuid,
    pub label: String,
    pub display_name: String,
    pub ordinal: i32,
    pub config_snapshot: Option<Value>,
    pub config_hash: Option<String>,
    pub gdsm_diff: Value,
    pub baseline_variant_id: Option<Uuid>,
    pub replay_run_id: Option<Uuid>,
    pub status: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

fn parse_markets_from_fairness(fairness: &Value) -> Result<Vec<MarketSpec>, String> {
    let Some(arr) = fairness.get("markets").and_then(|v| v.as_array()) else {
        return Err("fairness_bundle needs markets array".into());
    };
    if arr.is_empty() {
        return Err("fairness_bundle needs at least one market".into());
    }
    arr.iter()
        .map(|m| {
            Ok(MarketSpec {
                condition_id: m
                    .get("condition_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "market.condition_id".to_string())?
                    .to_string(),
                yes_token: m
                    .get("yes_token")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "market.yes_token".to_string())?
                    .to_string(),
                no_token: m
                    .get("no_token")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "market.no_token".to_string())?
                    .to_string(),
                title: m
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| m.get("condition_id").and_then(|v| v.as_str()).unwrap_or(""))
                    .to_string(),
                event_group: m
                    .get("event_group")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| {
                        m.get("condition_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default(),
                end_ts: m
                    .get("end_ts")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| "market.end_ts".to_string())?,
                tags: m
                    .get("tags")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

pub async fn create_experiment(
    pool: &PgPool,
    user_id: Uuid,
    name: &str,
    description: &str,
    dataset_condition_id: &str,
    fairness_bundle: &Value,
    baseline_gdsm: &Value,
) -> Result<Uuid, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_strategy_experiments (user_id, name, description, dataset_condition_id, fairness_bundle, baseline_gdsm_config)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id",
    )
    .bind(user_id)
    .bind(name)
    .bind(description)
    .bind(dataset_condition_id)
    .bind(fairness_bundle)
    .bind(baseline_gdsm)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(id)
}

pub async fn list_experiments(pool: &PgPool, user_id: Uuid) -> Result<Vec<ExperimentRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as::<_, ExperimentRow>(
        "SELECT id, user_id, name, description, status, dataset_condition_id, dataset_fingerprint,
                fairness_bundle, baseline_gdsm_config, progress, experiment_report, locked_at,
                cancel_requested_at, created_at, started_at, finished_at, deleted_at
         FROM gdsm_strategy_experiments
         WHERE user_id = $1 AND deleted_at IS NULL
         ORDER BY created_at DESC
         LIMIT 100",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

pub async fn get_experiment(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Option<ExperimentRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let row = sqlx::query_as::<_, ExperimentRow>(
        "SELECT id, user_id, name, description, status, dataset_condition_id, dataset_fingerprint,
                fairness_bundle, baseline_gdsm_config, progress, experiment_report, locked_at,
                cancel_requested_at, created_at, started_at, finished_at, deleted_at
         FROM gdsm_strategy_experiments
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(row)
}

pub async fn patch_experiment_draft(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    name: Option<&str>,
    description: Option<&str>,
    fairness_bundle: Option<&Value>,
    baseline_gdsm: Option<&Value>,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_strategy_experiments SET
            name = COALESCE($3, name),
            description = COALESCE($4, description),
            fairness_bundle = COALESCE($5, fairness_bundle),
            baseline_gdsm_config = COALESCE($6, baseline_gdsm_config)
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL AND locked_at IS NULL AND status = 'draft'",
    )
    .bind(id)
    .bind(user_id)
    .bind(name)
    .bind(description)
    .bind(fairness_bundle)
    .bind(baseline_gdsm)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(updated.rows_affected() > 0)
}

pub async fn soft_delete_experiment(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let updated = sqlx::query(
        "UPDATE gdsm_strategy_experiments SET deleted_at = now(), cancel_requested_at = COALESCE(cancel_requested_at, now())
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(updated.rows_affected() > 0)
}

pub async fn add_variant(
    pool: &PgPool,
    user_id: Uuid,
    experiment_id: Uuid,
    label: &str,
    display_name: &str,
    gdsm_diff: &Value,
) -> Result<Uuid, String> {
    let exp = get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    if exp.locked_at.is_some() {
        return Err("experiment is locked".into());
    }
    merge_baseline_with_overrides(
        &serde_json::from_value(exp.baseline_gdsm_config.clone())
            .unwrap_or_else(|_| crate::gdsm::paper_10k()),
        gdsm_diff,
    )?;
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let ordinal: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM gdsm_strategy_experiment_variants WHERE experiment_id = $1",
    )
    .bind(experiment_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_strategy_experiment_variants (experiment_id, label, display_name, ordinal, gdsm_diff)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id",
    )
    .bind(experiment_id)
    .bind(label)
    .bind(display_name)
    .bind(ordinal)
    .bind(gdsm_diff)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(id)
}

pub async fn list_variants(
    pool: &PgPool,
    user_id: Uuid,
    experiment_id: Uuid,
) -> Result<Vec<VariantRow>, String> {
    let _exp = get_experiment(pool, user_id, experiment_id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    let mut tx = begin_as(pool, Some(user_id), "user")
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

pub async fn clone_variant(pool: &PgPool, user_id: Uuid, variant_id: Uuid) -> Result<Uuid, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let source = sqlx::query_as::<_, VariantRow>(
        "SELECT v.id, v.experiment_id, v.label, v.display_name, v.ordinal, v.config_snapshot, v.config_hash,
                v.gdsm_diff, v.baseline_variant_id, v.replay_run_id, v.status, v.error, v.created_at
         FROM gdsm_strategy_experiment_variants v
         JOIN gdsm_strategy_experiments e ON e.id = v.experiment_id
         WHERE v.id = $1 AND e.user_id = $2 AND e.deleted_at IS NULL AND e.locked_at IS NULL",
    )
    .bind(variant_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "variant not found or experiment locked".to_string())?;
    let ordinal: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM gdsm_strategy_experiment_variants WHERE experiment_id = $1",
    )
    .bind(source.experiment_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let label = format!("{}-copy", source.label);
    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO gdsm_strategy_experiment_variants (experiment_id, label, display_name, ordinal, gdsm_diff, baseline_variant_id)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id",
    )
    .bind(source.experiment_id)
    .bind(&label)
    .bind(format!("{} (clone)", source.display_name))
    .bind(ordinal)
    .bind(&source.gdsm_diff)
    .bind(variant_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(id)
}

pub fn build_variant_replay_config(fairness: &Value, gdsm: &crate::gdsm::GdsmConfig) -> Value {
    let mut config = fairness.clone();
    if let Some(obj) = config.as_object_mut() {
        obj.insert(
            "gdsm_config".to_string(),
            serde_json::to_value(gdsm).unwrap_or(json!({})),
        );
    }
    config
}

pub async fn lock_experiment(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    capture_dir: &std::path::Path,
) -> Result<String, String> {
    let exp = get_experiment(pool, user_id, id)
        .await?
        .ok_or_else(|| "experiment not found".to_string())?;
    if exp.locked_at.is_some() {
        return Err("already locked".into());
    }
    let markets = parse_markets_from_fairness(&exp.fairness_bundle)?;
    let mut filter = crate::historical_backtest::EventFilter::default();
    filter.from_ms = exp.fairness_bundle.get("from_ms").and_then(|v| v.as_i64());
    filter.to_ms = exp.fairness_bundle.get("to_ms").and_then(|v| v.as_i64());
    filter.conditions = markets.iter().map(|m| m.condition_id.clone()).collect();
    let sources: Vec<String> = exp
        .fairness_bundle
        .get("sources")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_else(|| vec!["polymarket_clob/l2_capture".to_string()]);
    if !sources.is_empty() {
        filter.providers = sources
            .iter()
            .filter_map(|s| s.split('/').next().map(str::to_string))
            .collect();
    }
    let fp = dataset_fingerprint(&markets, &filter, &sources, capture_dir)?;
    let baseline: crate::gdsm::GdsmConfig =
        serde_json::from_value(exp.baseline_gdsm_config.clone())
            .unwrap_or_else(|_| crate::gdsm::paper_10k());
    let variants = list_variants(pool, user_id, id).await?;
    if variants.is_empty() {
        return Err("add at least one variant before lock".into());
    }

    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategy_experiments SET dataset_fingerprint = $3, locked_at = now()
         WHERE id = $1 AND user_id = $2 AND locked_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .bind(&fp)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    for variant in variants {
        let merged = merge_baseline_with_overrides(&baseline, &variant.gdsm_diff)?;
        let snap = build_variant_replay_config(&exp.fairness_bundle, &merged);
        let hash = config_hash(&snap);
        sqlx::query(
            "UPDATE gdsm_strategy_experiment_variants SET config_snapshot = $3, config_hash = $4, status = 'pending'
             WHERE id = $1 AND experiment_id = $2",
        )
        .bind(variant.id)
        .bind(id)
        .bind(&snap)
        .bind(&hash)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(fp)
}
