//! Worker selection lifecycle tick — separate clock from `tick_running`.

use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::polymarket::http::PublicClient;

use super::super::store::{self, ListedMarket};
use super::codes;
use super::lifecycle::{
    auto_add_eligible, decision_idempotency_key, plan_lifecycle, LifecyclePlan,
};
use super::revalidate::revalidate_auto_add;
use super::universe::check_universe_add_listed;
use super::{normalize_scan_limits, run_strategy_selection_scan, selection_context_from_persisted};

pub const SELECTION_SCAN_STALE_SECS: i64 = 1_800;

pub async fn tick_selection(
    pool: &PgPool,
    client: &PublicClient,
    gamma_host: &str,
    data_api: &str,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let ids: Vec<Uuid> = sqlx::query_scalar(store::running_ids_sql())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;

    for id in ids {
        if let Err(err) = tick_strategy_selection(pool, client, gamma_host, data_api, id).await {
            tracing::warn!(strategy = %id, error = %err, "gdsm selection tick skipped");
        }
    }
    Ok(())
}

async fn tick_strategy_selection(
    pool: &PgPool,
    client: &PublicClient,
    gamma_host: &str,
    data_api: &str,
    strategy_id: Uuid,
) -> Result<(), String> {
    let interval = match store::peek_selection_interval(pool, strategy_id).await? {
        Some(secs) if secs > 0 => secs,
        _ => return Ok(()),
    };

    let run_id = match store::try_begin_selection_scan(
        pool,
        strategy_id,
        interval,
        SELECTION_SCAN_STALE_SECS,
    )
    .await?
    {
        Some(id) => id,
        None => return Ok(()),
    };

    let scan_result = async {
        let (cfg, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
        let ctx = selection_context_from_persisted(cfg.clone(), persisted.clone());
        let limits = normalize_scan_limits(None);
        let report = run_strategy_selection_scan(gamma_host, data_api, client, &ctx, limits).await;
        let meta_updates =
            store::refresh_universe_metadata_worker(pool, strategy_id, run_id, &report.catalog_listings).await?;
        if meta_updates > 0 {
            tracing::info!(strategy = %strategy_id, updates = meta_updates, "gdsm universe metadata refreshed");
        }
        let (cfg, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
        let plan = plan_lifecycle(
            &report.candidates,
            &persisted.universe,
            &persisted.engine,
            cfg.selection_auto_max_adds_per_scan,
        );
        let now = Utc::now().timestamp();
        apply_lifecycle_plan(
            pool,
            client,
            data_api,
            strategy_id,
            run_id,
            now,
            &cfg,
            &report.candidates,
            &report.evaluated_markets,
            &plan,
        )
        .await?;
        // Execution funnel: quality tiers say the market is worth looking at; these counters
        // say whether a pair could actually be executed on the observed books.
        let quality_qualified = report
            .candidates
            .iter()
            .filter(|c| matches!(c.tier, super::score::Tier::Excellent | super::score::Tier::Good))
            .count();
        let exec_qualified = report
            .candidates
            .iter()
            .filter(|c| c.execution_qualified)
            .count();
        let dual_sided = report
            .candidates
            .iter()
            .filter(|c| c.dual_sided_executable)
            .count();
        let first_leg_only = report
            .candidates
            .iter()
            .filter(|c| c.first_leg_only_executable)
            .count();
        let mut rejection_reasons: std::collections::BTreeMap<String, u32> =
            std::collections::BTreeMap::new();
        for ev in report.candidates.iter().filter(|c| !c.execution_qualified) {
            for code in &ev.execution_codes {
                *rejection_reasons.entry(code.clone()).or_insert(0) += 1;
            }
        }
        let adds_skipped_execution = plan
            .adds
            .iter()
            .filter(|a| a.skip_reason == Some("execution_not_qualified"))
            .count();
        let stats = json!({
            "discovered": report.stats.discovered,
            "analyzed": report.stats.analyzed,
            "excellent": report.stats.excellent,
            "good": report.stats.good,
            "moderate": report.stats.moderate,
            "rejected": report.stats.rejected,
            "markets_quality_qualified": quality_qualified,
            "markets_execution_qualified": exec_qualified,
            "simultaneous_opportunities": dual_sided,
            "first_leg_only_opportunities": first_leg_only,
            "execution_rejected": report.candidates.len().saturating_sub(exec_qualified),
            "execution_rejection_reasons": rejection_reasons,
            "adds_skipped_execution": adds_skipped_execution,
            "gamma_error": report.gamma.error,
            "clob_misses": report.clob.misses.len(),
            "universe_metadata_updates": meta_updates,
            "adds_attempted": plan.adds.iter().filter(|a| a.skip_reason.is_none()).count(),
            "removes_executed": plan.removes.iter().filter(|r| r.execute).count(),
        });
        store::finish_selection_scan(
            pool,
            strategy_id,
            run_id,
            "completed",
            stats,
            None,
            false,
        )
        .await
    }
    .await;

    if let Err(err) = scan_result {
        let _ = store::finish_selection_scan(
            pool,
            strategy_id,
            run_id,
            "failed",
            json!({}),
            Some(err.clone()),
            true,
        )
        .await;
        return Err(err);
    }
    Ok(())
}

async fn apply_lifecycle_plan(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    strategy_id: Uuid,
    run_id: Uuid,
    now: i64,
    cfg: &super::super::engine::GdsmConfig,
    candidates: &[super::CandidateEvaluation],
    listed: &[ListedMarket],
    plan: &LifecyclePlan,
) -> Result<(), String> {
    if !store::selection_run_owns_lock(pool, strategy_id, run_id).await? {
        return Err("selection run superseded before apply".into());
    }
    let by_id: std::collections::BTreeMap<_, _> = candidates
        .iter()
        .map(|c| (c.condition_id.as_str(), c))
        .collect();
    let market_by_id: std::collections::BTreeMap<_, _> = listed
        .iter()
        .map(|m| (m.condition_id.as_str(), m))
        .collect();

    for add in &plan.adds {
        let detail = json!({
            "skip_reason": add.skip_reason,
            "tier": format!("{:?}", add.tier).to_lowercase(),
            "score": add.score,
        });
        let action = if add.skip_reason.is_none() {
            "auto_add"
        } else {
            "auto_add_skipped"
        };
        let key = decision_idempotency_key(strategy_id, run_id, action, &add.condition_id);
        if let Some(ev) = by_id.get(add.condition_id.as_str()) {
            store::insert_selection_decision(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                action,
                Some(tier_label(ev.tier)),
                ev.score,
                Some(ev.tape_quality.as_str()),
                &ev.reason_codes,
                detail,
                &key,
            )
            .await?;
        }
        if add.skip_reason.is_some() {
            continue;
        }
        let Some(ev) = by_id.get(add.condition_id.as_str()) else {
            continue;
        };
        if auto_add_eligible(ev).is_some() {
            continue;
        }
        let Some(market) = market_by_id.get(add.condition_id.as_str()).copied() else {
            continue;
        };
        if !store::selection_run_owns_lock(pool, strategy_id, run_id).await? {
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                codes::APPLY_REVALIDATE_FENCE,
                "fence lost before capital check",
            )
            .await?;
            return Err("selection run superseded during auto-add".into());
        }
        let (_, fresh) = store::load_selection_context_worker(pool, strategy_id).await?;
        if auto_add_eligible(ev).is_some() {
            continue;
        }
        let deploy = check_universe_add_listed(&market, cfg, &fresh.engine, &fresh.universe);
        if !deploy.can_add {
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                codes::APPLY_REVALIDATE_CAPITAL,
                &deploy.explanations.join("; "),
            )
            .await?;
            tracing::info!(
                strategy = %strategy_id,
                market = %ev.condition_id,
                "gdsm auto-add skipped at apply: capital/capacity"
            );
            continue;
        }
        if !store::selection_run_owns_lock(pool, strategy_id, run_id).await? {
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                codes::APPLY_REVALIDATE_FENCE,
                "fence lost before revalidation",
            )
            .await?;
            return Err("selection run superseded before clob revalidation".into());
        }
        let check = revalidate_auto_add(client, data_api, &market, cfg, &fresh.engine, now).await;
        if !check.passed {
            let code = check.reason_code.unwrap_or(codes::APPLY_REVALIDATE_CLOB);
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                code,
                &check.detail,
            )
            .await?;
            continue;
        }
        if !store::selection_run_owns_lock(pool, strategy_id, run_id).await? {
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                codes::APPLY_REVALIDATE_FENCE,
                "fence lost before add",
            )
            .await?;
            return Err("selection run superseded after revalidation".into());
        }
        if let Err(err) = store::add_market_worker(pool, strategy_id, market.clone()).await {
            tracing::info!(strategy = %strategy_id, market = %ev.condition_id, error = %err, "gdsm auto-add skipped");
        }
    }

    for rem in &plan.removes {
        let key = decision_idempotency_key(strategy_id, run_id, "auto_remove", &rem.condition_id);
        store::insert_selection_decision(
            pool,
            run_id,
            strategy_id,
            &rem.condition_id,
            if rem.execute {
                "auto_remove"
            } else {
                "auto_remove_skipped"
            },
            None,
            None,
            None,
            &[],
            json!({ "reason": rem.reason, "execute": rem.execute }),
            &key,
        )
        .await?;
        if !rem.execute {
            continue;
        }
        if !store::selection_run_owns_lock(pool, strategy_id, run_id).await? {
            return Err("selection run superseded during auto-remove".into());
        }
        if let Err(err) = store::remove_market_worker(pool, strategy_id, &rem.condition_id).await {
            tracing::info!(strategy = %strategy_id, market = %rem.condition_id, error = %err, "gdsm auto-remove skipped");
        }
    }

    Ok(())
}

async fn record_revalidate_skip(
    pool: &PgPool,
    run_id: Uuid,
    strategy_id: Uuid,
    condition_id: &str,
    ev: &super::CandidateEvaluation,
    code: &str,
    detail: &str,
) -> Result<(), String> {
    let key = decision_idempotency_key(
        strategy_id,
        run_id,
        "auto_add_revalidate_skipped",
        condition_id,
    );
    store::insert_selection_decision(
        pool,
        run_id,
        strategy_id,
        condition_id,
        "auto_add_revalidate_skipped",
        Some(tier_label(ev.tier)),
        ev.score,
        Some(ev.tape_quality.as_str()),
        &[code.to_string()],
        json!({ "detail": detail }),
        &key,
    )
    .await
}

fn tier_label(tier: super::score::Tier) -> &'static str {
    match tier {
        super::score::Tier::Excellent => "excellent",
        super::score::Tier::Good => "good",
        super::score::Tier::Moderate => "moderate",
        super::score::Tier::Rejected => "rejected",
    }
}
