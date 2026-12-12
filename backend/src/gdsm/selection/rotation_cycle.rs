//! One market-rotation cycle at the end of a selection scan (F3). The decisions are made by
//! the pure planner (`gdsm::rotation::plan_rotation`); this file reads the inputs, applies the
//! plan through the locked store functions and records every step in
//! `gdsm_selection_decisions` and `selection_lifecycle.rotation.history`.

use std::collections::BTreeSet;

use chrono::Utc;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::polymarket::http::PublicClient;

use super::super::rotation::{
    plan_rotation, reconcile_drains, DrainRecord, FlowMetrics, RotationEvent,
};
use super::super::runtime;
use super::super::store::{self, ListedMarket};
use super::flow::flow_for_snap;
use super::lifecycle::decision_idempotency_key;

async fn decision(
    pool: &PgPool,
    run_id: Uuid,
    strategy_id: Uuid,
    condition_id: &str,
    action: &str,
    reason: &str,
    detail: Value,
) {
    let key = decision_idempotency_key(strategy_id, run_id, action, condition_id);
    if let Err(err) = store::insert_selection_decision(
        pool,
        run_id,
        strategy_id,
        condition_id,
        action,
        None,
        None,
        None,
        &[reason.to_string()],
        detail,
        &key,
    )
    .await
    {
        tracing::warn!(strategy = %strategy_id, market = condition_id, action, error = %err, "gdsm rotation decision not recorded");
    }
}

fn event(
    at: i64,
    condition_id: &str,
    action: &str,
    reason: &str,
    old: Option<FlowMetrics>,
    candidate: Option<String>,
    candidate_metrics: Option<FlowMetrics>,
) -> RotationEvent {
    RotationEvent {
        at,
        condition_id: condition_id.to_string(),
        action: action.to_string(),
        reason: reason.to_string(),
        old_metrics: old,
        candidate,
        candidate_metrics,
    }
}

pub(super) async fn run(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    strategy_id: Uuid,
    run_id: Uuid,
    candidates: &[(String, FlowMetrics)],
) -> Result<Value, String> {
    let (cfg, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
    let rc = &cfg.market_rotation;
    if !rc.enabled {
        return Ok(json!({ "enabled": false }));
    }
    let mut state = store::load_rotation_state(pool, strategy_id).await?;
    let now = Utc::now().timestamp();
    let mut universe_ids: Vec<String> = persisted
        .universe
        .iter()
        .map(|m| m.condition_id.clone())
        .collect();
    for id in &universe_ids {
        state.note_admitted(id, now);
    }

    // A crash between the engine write and the lifecycle write leaves the two drain sets out
    // of step; the lifecycle record is the source of truth.
    let (to_set, to_clear) = reconcile_drains(&state, &persisted.engine.rotation_draining);
    for id in to_set {
        let since = state.draining.get(&id).map_or(now, |r| r.started_at);
        if let Err(err) =
            store::set_rotation_drain_worker(pool, strategy_id, &id, Some(since)).await
        {
            tracing::warn!(strategy = %strategy_id, market = %id, error = %err, "gdsm rotation drain not restored");
        }
    }
    for id in to_clear {
        let _ = store::set_rotation_drain_worker(pool, strategy_id, &id, None).await;
    }

    // Daily flow evaluation of the universe (a bounded number per scan).
    let due: Vec<ListedMarket> = persisted
        .universe
        .iter()
        .filter(|m| !m.closed && state.due_for_evaluation(&m.condition_id, now, rc))
        .take(rc.max_evaluations_per_scan as usize)
        .cloned()
        .collect();
    let mut evaluated = Vec::new();
    let mut evaluation_errors = Vec::new();
    if !due.is_empty() {
        let collected =
            runtime::collect_snaps(client, data_api, &due, now, &persisted.engine.last_yes_mid)
                .await;
        for miss in &collected.misses {
            evaluation_errors.push(json!({ "market": miss.condition_id, "error": miss.error }));
        }
        for snap in &collected.snaps {
            match flow_for_snap(client.http_client(), data_api, snap, now, rc).await {
                Ok(metrics) => {
                    state.record_evaluation(&snap.condition_id, metrics.clone(), now, rc);
                    let streak = state.evaluations[&snap.condition_id].bad_streak;
                    decision(
                        pool,
                        run_id,
                        strategy_id,
                        &snap.condition_id,
                        "rotation_evaluated",
                        if streak > 0 {
                            "flow_below_exclusion"
                        } else {
                            "flow_ok"
                        },
                        json!({ "flow": metrics, "bad_streak": streak }),
                    )
                    .await;
                    evaluated.push(snap.condition_id.clone());
                }
                Err(err) => {
                    evaluation_errors.push(json!({ "market": snap.condition_id, "error": err }))
                }
            }
        }
    }

    let plan = plan_rotation(
        rc,
        &state,
        &universe_ids,
        &persisted.engine,
        candidates,
        now,
    );
    let mut executed = Vec::new();
    let mut started = Vec::new();
    let mut aborted = Vec::new();

    for (id, reason) in &plan.aborts {
        if universe_ids.contains(id) {
            if let Err(err) = store::set_rotation_drain_worker(pool, strategy_id, id, None).await {
                tracing::warn!(strategy = %strategy_id, market = %id, error = %err, "gdsm rotation drain not stopped");
                continue;
            }
        }
        let record = state.draining.remove(id);
        state.push_event(event(
            now,
            id,
            "drain_aborted",
            reason,
            record.as_ref().map(|r| r.old_metrics.clone()),
            record.as_ref().map(|r| r.candidate.clone()),
            None,
        ));
        decision(
            pool,
            run_id,
            strategy_id,
            id,
            "rotation_drain_aborted",
            reason,
            json!({ "drain": record }),
        )
        .await;
        aborted.push(id.clone());
    }

    for id in &plan.completes {
        match store::remove_rotated_market_worker(pool, strategy_id, id).await {
            Ok(()) => {
                let record = state.draining.remove(id);
                state
                    .cooldown_until
                    .insert(id.clone(), now + rc.readmit_cooldown_secs);
                universe_ids.retain(|u| u != id);
                state.push_event(event(
                    now,
                    id,
                    "rotation_executed",
                    "drained market removed: no position, no live order, no queued replace",
                    record.as_ref().map(|r| r.old_metrics.clone()),
                    record.as_ref().map(|r| r.candidate.clone()),
                    record.as_ref().map(|r| r.candidate_metrics.clone()),
                ));
                decision(
                    pool,
                    run_id,
                    strategy_id,
                    id,
                    "rotation_executed",
                    "drained_and_removed",
                    json!({ "drain": record, "readmit_after": now + rc.readmit_cooldown_secs }),
                )
                .await;
                tracing::info!(strategy = %strategy_id, market = %id, "gdsm market rotated out");
                executed.push(id.clone());
            }
            Err(err) => {
                tracing::info!(strategy = %strategy_id, market = %id, error = %err, "gdsm rotation removal deferred");
            }
        }
    }

    for drain in &plan.drains {
        match store::set_rotation_drain_worker(pool, strategy_id, &drain.market, Some(now)).await {
            Ok(()) => {
                state.draining.insert(
                    drain.market.clone(),
                    DrainRecord {
                        started_at: now,
                        reason: drain.reason.clone(),
                        old_metrics: drain.old_metrics.clone(),
                        candidate: drain.candidate.clone(),
                        candidate_metrics: drain.candidate_metrics.clone(),
                    },
                );
                state.push_event(event(
                    now,
                    &drain.market,
                    "drain_started",
                    &drain.reason,
                    Some(drain.old_metrics.clone()),
                    Some(drain.candidate.clone()),
                    Some(drain.candidate_metrics.clone()),
                ));
                decision(
                    pool,
                    run_id,
                    strategy_id,
                    &drain.market,
                    "rotation_drain_started",
                    "flow_below_exclusion_confirmed",
                    json!({
                        "reason": drain.reason,
                        "market_flow": drain.old_metrics,
                        "candidate": drain.candidate,
                        "candidate_flow": drain.candidate_metrics,
                    }),
                )
                .await;
                tracing::info!(strategy = %strategy_id, market = %drain.market, candidate = %drain.candidate, "gdsm rotation drain started");
                started.push(drain.market.clone());
            }
            Err(err) => {
                decision(
                    pool,
                    run_id,
                    strategy_id,
                    &drain.market,
                    "rotation_refused",
                    "drain_refused_by_store",
                    json!({ "error": err }),
                )
                .await;
            }
        }
    }

    for (id, reason) in &plan.refusals {
        if !state.should_log_refusal(id, reason, now) {
            continue;
        }
        state
            .last_refusal
            .insert(id.clone(), (reason.to_string(), now));
        let metrics = state.evaluations.get(id).map(|e| e.metrics.clone());
        state.push_event(event(
            now,
            id,
            "refused",
            reason,
            metrics.clone(),
            None,
            None,
        ));
        decision(
            pool,
            run_id,
            strategy_id,
            id,
            "rotation_refused",
            reason,
            json!({ "market_flow": metrics, "candidates": candidates.len() }),
        )
        .await;
    }

    let universe: BTreeSet<String> = universe_ids.iter().cloned().collect();
    state.prune(&universe, now);
    store::save_rotation_state(pool, strategy_id, &state).await?;
    Ok(json!({
        "enabled": true,
        "evaluated": evaluated,
        "evaluation_errors": evaluation_errors,
        "candidates": candidates.iter().map(|(id, m)| json!({ "market": id, "best_est_days": m.best_est_days() })).collect::<Vec<_>>(),
        "drains_started": started,
        "rotations_executed": executed,
        "drains_aborted": aborted,
        "refusals": plan.refusals.iter().map(|(id, r)| json!({ "market": id, "reason": r })).collect::<Vec<_>>(),
        "draining": state.draining.keys().collect::<Vec<_>>(),
    }))
}
