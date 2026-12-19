//! Worker selection lifecycle tick — separate clock from `tick_running`.

use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::polymarket::http::PublicClient;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::super::engine::{
    book_state, book_unusable, resting_pair_economics, EngineState, GdsmConfig, MarketSnap,
    OrderSide, OrderStatus, Regime,
};
use super::super::runtime::{self, scan_gamma_detail_with};
use super::super::store::{self, ListedMarket};
use super::codes;
use super::evaluate::{evaluate_candidate, EvaluateInput};
use super::incremental::{
    admission_action, claim_admission, release_claim, snap_pre_entry, AdmissionAction,
    AdmissionState, PreEntry,
};
use super::lifecycle::{
    auto_add_eligible, decision_idempotency_key, plan_lifecycle, LifecyclePlan,
};
use super::revalidate::revalidate_auto_add;
use super::universe::check_universe_add_listed;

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
    // F2 (2026-12-11): a scan stamps decisions and run durations with the local clock;
    // while the paper tick has just seen that clock disagree with the venue, wait.
    if let Some(skew) = super::super::clock_guard::recently_suspect(chrono::Utc::now().timestamp())
    {
        tracing::error!(
            strategy = %strategy_id,
            clock_skew_s = skew,
            "gdsm selection scan skipped: local clock disagrees with the venue clock"
        );
        return Ok(());
    }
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
        // Closed / resolved markets first (2026-12-12): a confirmed close frees its slot before
        // this scan counts the universe, so the walk below can admit a replacement.
        let closure = super::closure_sweep::run(pool, client, strategy_id, run_id).await?;
        let (cfg, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
        // Slot accounting (`gdsm::slots`, 2026-12-12): admission compares the slots that are
        // really taken, plus reserved fresh entries, with the cap; not the universe length.
        let rotation_state = store::load_rotation_state(pool, strategy_id).await?;
        let slot_usage_start = crate::gdsm::slots::slot_usage(
            &persisted.engine,
            persisted.universe.iter().map(|m| m.condition_id.as_str()),
            &rotation_state.admitted_at,
            Utc::now().timestamp(),
        );
        let progress = Arc::new(tokio::sync::Mutex::new(ScanProgress::from_loaded(
            &persisted.universe,
            slot_usage_start.used(),
            cfg.selection_auto_max_adds_per_scan,
            cfg.max_concurrent_markets,
        )));
        progress.lock().await.closed_markets =
            persisted.engine.closed_markets.keys().cloned().collect();
        // Cooldowns come from rotation and from idle-slot release; both are honoured whether or
        // not rotation itself is enabled.
        progress.lock().await.rotation_cooldown = rotation_state.cooldown_until.clone();
        let context_cache = Arc::new(store::SelectionContextCache::default());
        let scan = scan_gamma_detail_with(gamma_host, &cfg, {
            let pool = pool.clone();
            let client = client.clone();
            let data_api = data_api.to_string();
            let progress = progress.clone();
            let context_cache = context_cache.clone();
            move |market| {
                let pool = pool.clone();
                let client = client.clone();
                let data_api = data_api.clone();
                let progress = progress.clone();
                let context_cache = context_cache.clone();
                async move {
                    consider_market(
                        &pool,
                        &client,
                        &data_api,
                        strategy_id,
                        run_id,
                        market,
                        &progress,
                        &context_cache,
                    )
                    .await;
                }
            }
        })
        .await?;
        let (context_loads, context_reuses) = context_cache.counts();
        let meta_updates = store::refresh_universe_metadata_worker(
            pool,
            strategy_id,
            run_id,
            &scan.listed,
        )
        .await?;
        if meta_updates > 0 {
            tracing::info!(strategy = %strategy_id, updates = meta_updates, "gdsm universe metadata refreshed");
        }
        let (cfg, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
        let plan = plan_lifecycle(&[], &persisted.universe, &persisted.engine, 0);
        let now = Utc::now().timestamp();
        apply_lifecycle_plan(
            pool,
            client,
            data_api,
            strategy_id,
            run_id,
            now,
            &cfg,
            &[],
            &[],
            &plan,
        )
        .await?;
        let progress = progress.lock().await.clone();
        let rotation = if cfg.market_rotation.enabled {
            match super::rotation_cycle::run(
                pool,
                client,
                data_api,
                strategy_id,
                run_id,
                &progress.rotation_candidates,
            )
            .await
            {
                Ok(stats) => stats,
                Err(err) => {
                    tracing::warn!(strategy = %strategy_id, error = %err, "gdsm market rotation cycle failed");
                    json!({ "enabled": true, "error": err })
                }
            }
        } else {
            json!({ "enabled": false })
        };
        let idle_release = match super::idle_release::run(pool, strategy_id, run_id, &cfg).await {
            Ok(stats) => stats,
            Err(err) => {
                tracing::warn!(strategy = %strategy_id, error = %err, "gdsm idle slot release failed");
                json!({ "error": err })
            }
        };
        let removes_executed = plan.removes.iter().filter(|r| r.execute).count();
        let milestone = admission_milestone(
            &persisted,
            progress.rejected.values().copied().sum(),
            removes_executed,
        );
        let stats = json!({
            "discovered": scan.seen,
            "listed": scan.listed.len(),
            "pages": scan.pages,
            "truncated": scan.truncated,
            "gamma_rejected": scan.rejected,
            "analyzed": progress.evaluated,
            "rejected": progress.rejected,
            "skipped": progress.skipped,
            "neg_risk": progress.neg_risk,
            "universe_metadata_updates": meta_updates,
            "adds_attempted": progress.entered.len(),
            "entered": progress.entered,
            "entry_notes": progress.entry_notes,
            "removes_executed": removes_executed,
            "admission_milestone": milestone,
            "gamma": scan.health,
            "rotation": rotation,
            "closure": closure,
            "slots_at_start": {
                "cap": cfg.max_concurrent_markets,
                "used": slot_usage_start.used(),
                "free": slot_usage_start.free(cfg.max_concurrent_markets),
                "usage": slot_usage_start,
            },
            "idle_release": idle_release,
            "context_loads": context_loads,
            "context_reuses": context_reuses,
        });
        // An incomplete catalog walk is never reported as a completed scan. Markets
        // admitted from the pages that did return stay admitted (each passed the
        // same screens), and nothing is removed for being absent from the listing.
        // It does not count as a consecutive failure: the scan did useful work.
        let (status, error) = scan_outcome(&scan.health);
        store::finish_selection_scan(pool, strategy_id, run_id, status, stats, error, false).await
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

/// `completed` only when the Gamma walk was complete. The run table allows
/// `running`, `completed` and `failed`; a partial walk is recorded as `failed`
/// with an explicit discovery error and `stats.gamma.complete = false`.
pub(crate) fn scan_outcome(
    health: &super::super::runtime::GammaScanHealth,
) -> (&'static str, Option<String>) {
    if health.complete {
        return ("completed", None);
    }
    (
        "failed",
        Some(format!(
            "gamma discovery incomplete ({} of {} pages returned, {} failed): {}",
            health.pages_completed,
            health.pages_requested,
            health.pages_failed,
            health.incomplete_reasons.join("; ")
        )),
    )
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
        if super::super::event_runtime::event_admission(&market.condition_id) == Some(false) {
            record_revalidate_skip(
                pool,
                run_id,
                strategy_id,
                &add.condition_id,
                ev,
                "technical_capacity",
                "market monitor capacity reached",
            )
            .await?;
            continue;
        }
        if let Err(err) = store::add_market_worker(pool, strategy_id, market.clone(), None).await {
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
        // Only confirmed-closed markets reach here; the strict check is repeated under the lock.
        if let Err(err) =
            store::remove_closed_market_worker(pool, strategy_id, &rem.condition_id).await
        {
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

#[derive(Clone)]
struct ScanProgress {
    state: AdmissionState,
    evaluated: u64,
    rejected: BTreeMap<String, u32>,
    skipped: BTreeMap<String, u32>,
    entered: Vec<String>,
    entry_notes: Vec<String>,
    /// Market rotation (F3): capacity-blocked candidates that passed every filter and the
    /// flow gate, with their flow metrics.
    rotation_candidates: Vec<(String, super::super::rotation::FlowMetrics)>,
    /// Markets rotated out recently: not re-admitted before the time stored here.
    rotation_cooldown: BTreeMap<String, i64>,
    /// Markets the venue confirmed closed (`engine.closed_markets`): never re-admitted.
    closed_markets: std::collections::BTreeSet<String>,
    /// The funnel of neg-risk candidates alone (`considered`, `analyzed`, `entered`); their
    /// rejection reasons are in the journal (`detail.neg_risk`).
    neg_risk: BTreeMap<String, u32>,
}

impl ScanProgress {
    fn from_loaded(
        universe: &[ListedMarket],
        slots_used: usize,
        max_adds: u32,
        max_concurrent: u32,
    ) -> Self {
        let mut state =
            AdmissionState::with_slots(universe.len(), slots_used, max_adds, max_concurrent);
        for market in universe {
            state.claimed.insert(market.condition_id.clone());
        }
        Self {
            state,
            evaluated: 0,
            rejected: BTreeMap::new(),
            skipped: BTreeMap::new(),
            entered: Vec::new(),
            entry_notes: Vec::new(),
            rotation_candidates: Vec::new(),
            rotation_cooldown: BTreeMap::new(),
            closed_markets: std::collections::BTreeSet::new(),
            neg_risk: BTreeMap::new(),
        }
    }

    fn bump(&mut self, reason: &str) {
        *self.rejected.entry(reason.to_string()).or_insert(0) += 1;
    }

    fn note_neg_risk(&mut self, stage: &str) {
        *self.neg_risk.entry(stage.to_string()).or_insert(0) += 1;
    }

    fn note_skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
    }
}

fn admission_milestone(
    persisted: &super::super::store::Persisted,
    rejected: u32,
    removed: usize,
) -> serde_json::Value {
    let admitted = persisted.universe.len();
    let mut orders = BTreeSet::new();
    for order in &persisted.engine.orders {
        if order.side == OrderSide::Buy {
            orders.insert(order.condition_id.clone());
        }
    }
    let mut fills = BTreeSet::new();
    for fill in &persisted.engine.fills {
        fills.insert(fill.condition_id.clone());
    }
    json!({
        "admitted": admitted,
        "first_leg_orders": orders.len(),
        "fills": fills.len(),
        "rejected_before_entry": rejected,
        "removed": removed,
        "initial_three_complete": admitted >= 3,
    })
}

/// A previous data halt does not describe this listing. Global daily-loss and
/// event pauses are enforced inside `step` after the candidate's own book is known.
pub(crate) fn saved_regime_blocks_candidate(_regime: Regime) -> bool {
    false
}

fn snap_decision_detail(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    state: &EngineState,
    now: i64,
    saved: Regime,
) -> serde_json::Value {
    let econ = resting_pair_economics(snap, cfg, state, Regime::Quiet);
    let depth = snap.yes.bid_depth_usd().min(snap.no.bid_depth_usd());
    let opportunity = crate::gdsm::maker_quote::opportunity(state, cfg, snap, now);
    let tape_since = if snap.tape_since > 0 {
        snap.tape_since
    } else {
        now - crate::gdsm::maker_quote::DEFAULT_TAPE_SECS
    };
    let state = book_state(snap, cfg, now);
    json!({
        "neg_risk": snap.neg_risk,
        "tape_prints": snap.trades.len(),
        "tape_secs": now.saturating_sub(tape_since),
        "opportunity": {
            "entry": opportunity.entry,
            "code": opportunity.code,
            "leg": opportunity.leg.map(|l| format!("{l:?}")),
            "price": opportunity.price.map(|p| p.to_string()),
            "fill_probability": opportunity.fill_probability,
            "exit_probability": opportunity.exit_probability,
            "ev_per_share": opportunity.ev_per_share,
            "samples": opportunity.samples,
            "uncertain": opportunity.uncertain,
            "note": opportunity.note,
        },
        "decision_ts": now,
        "book_ts": snap.book_ts,
        "book_age_secs": now.saturating_sub(snap.book_ts),
        "book_state": state.code(),
        "book_unusable_reason": (!state.is_usable()).then_some(state.code()),
        "book_fresh": !book_unusable(snap, cfg, now),
        "saved_regime": format!("{saved:?}"),
        "pair_cost": econ.all_in_resting.map(|value| value.to_string()),
        "expected_edge": econ.net_edge.map(|value| value.to_string()),
        "available_depth_usd": depth.to_string(),
        "yes_bid": snap.yes.best_bid().map(|level| level.price.to_string()),
        "yes_ask": snap.yes.best_ask().map(|level| level.price.to_string()),
        "no_bid": snap.no.best_bid().map(|level| level.price.to_string()),
        "no_ask": snap.no.best_ask().map(|level| level.price.to_string()),
        "order_id": serde_json::Value::Null,
    })
}

async fn journal_candidate(
    pool: &PgPool,
    run_id: Uuid,
    strategy_id: Uuid,
    condition_id: &str,
    evaluated: bool,
    outcome: &str,
    reason: &str,
    mut detail: serde_json::Value,
) {
    if let Some(obj) = detail.as_object_mut() {
        obj.insert("evaluated".into(), json!(evaluated));
        obj.insert("outcome".into(), json!(outcome));
        obj.insert("rejection_reason".into(), json!(reason));
    } else {
        detail = json!({
            "evaluated": evaluated,
            "outcome": outcome,
            "rejection_reason": reason,
        });
    }
    let action = if evaluated {
        "candidate_evaluated"
    } else {
        "candidate_not_evaluated"
    };
    let _ = store::insert_selection_decision(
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
        &decision_idempotency_key(strategy_id, run_id, action, condition_id),
    )
    .await;
}

async fn consider_market(
    pool: &sqlx::PgPool,
    client: &crate::polymarket::http::PublicClient,
    data_api: &str,
    strategy_id: uuid::Uuid,
    run_id: uuid::Uuid,
    market: ListedMarket,
    progress: &tokio::sync::Mutex<ScanProgress>,
    context_cache: &store::SelectionContextCache,
) {
    {
        let skip = {
            let guard = progress.lock().await;
            if guard.state.claimed.contains(&market.condition_id) {
                Some("already_claimed")
            } else if guard.state.adds_done >= guard.state.max_adds {
                Some("max_adds_per_scan")
            } else {
                None
            }
        };
        if let Some(reason) = skip {
            if reason == "max_adds_per_scan" {
                progress.lock().await.note_skip(reason);
            }
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                false,
                "skipped",
                reason,
                json!({ "order_id": serde_json::Value::Null }),
            )
            .await;
            return;
        }
    }
    if market.neg_risk {
        progress.lock().await.note_neg_risk("considered");
    }
    let context = match context_cache.load(pool, strategy_id).await {
        Ok(loaded) => loaded,
        Err(err) => {
            progress.lock().await.bump(&err);
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                false,
                "skipped",
                "context_unavailable",
                json!({ "error": err, "order_id": serde_json::Value::Null }),
            )
            .await;
            return;
        }
    };
    let (cfg, persisted) = (&context.0, &context.1);
    if saved_regime_blocks_candidate(persisted.engine.regime) {
        progress.lock().await.bump("strategy_halted");
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            false,
            "rejected",
            "global_risk_halt",
            json!({
                "saved_regime": format!("{:?}", persisted.engine.regime),
                "order_id": serde_json::Value::Null,
            }),
        )
        .await;
        return;
    }
    if progress
        .lock()
        .await
        .closed_markets
        .contains(&market.condition_id)
    {
        progress.lock().await.bump("market_closed");
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            false,
            "rejected",
            "market_closed",
            json!({ "source": "engine.closed_markets", "order_id": serde_json::Value::Null }),
        )
        .await;
        return;
    }
    {
        let until = progress
            .lock()
            .await
            .rotation_cooldown
            .get(&market.condition_id)
            .copied();
        if let Some(until) = until.filter(|u| *u > Utc::now().timestamp()) {
            progress.lock().await.bump("rotation_cooldown");
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                false,
                "rejected",
                "rotation_cooldown",
                json!({ "readmit_after": until, "order_id": serde_json::Value::Null }),
            )
            .await;
            return;
        }
    }
    if has_live_buy(&persisted.engine, &market.condition_id) {
        progress.lock().await.note_skip("duplicate");
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            false,
            "rejected",
            "already_has_live_order",
            json!({
                "saved_regime": format!("{:?}", persisted.engine.regime),
                "order_id": serde_json::Value::Null,
            }),
        )
        .await;
        return;
    }
    let now = Utc::now().timestamp();
    let collected = runtime::collect_discovery_snaps(
        client,
        data_api,
        &[market.clone()],
        now,
        &persisted.engine.last_yes_mid,
    )
    .await;
    {
        let mut guard = progress.lock().await;
        guard.evaluated += 1;
        if market.neg_risk {
            guard.note_neg_risk("analyzed");
        }
    }
    let Some(mut snap) = collected.snaps.into_iter().next() else {
        let reason = collected
            .misses
            .into_iter()
            .next()
            .map(|m| m.error)
            .unwrap_or_else(|| "clob_miss".into());
        progress.lock().await.bump(&reason);
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            false,
            "rejected",
            &reason,
            json!({
                "saved_regime": format!("{:?}", persisted.engine.regime),
                "book_fresh": false,
                "order_id": serde_json::Value::Null,
            }),
        )
        .await;
        return;
    };
    let gate = snap_pre_entry(&snap, &cfg, now);
    if gate == PreEntry::Ready {
        // The candidate is judged on a day of prints, not on the last 15 minutes.
        runtime::extend_candidate_tape(client.http_client(), data_api, &mut snap, now).await;
        let ev = evaluate_candidate(EvaluateInput {
            market: &market,
            snap: Some(&snap),
            snap_miss: None,
            cfg: &cfg,
            state: &persisted.engine,
            universe: &persisted.universe,
            now,
        });
        if let Some(skip) = auto_add_eligible(&ev) {
            progress.lock().await.bump(skip);
            let mut detail =
                snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime);
            if let Some(obj) = detail.as_object_mut() {
                obj.insert("skip".into(), json!(skip));
            }
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                true,
                "rejected",
                skip,
                detail,
            )
            .await;
            let _ = store::insert_selection_decision(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                "auto_add_skipped",
                None,
                ev.score,
                Some(ev.tape_quality.as_str()),
                &ev.reason_codes,
                json!({ "skip": skip }),
                &decision_idempotency_key(
                    strategy_id,
                    run_id,
                    "auto_add_skipped",
                    &market.condition_id,
                ),
            )
            .await;
            // `universe_cap` is the last eligibility check: a market refused only for the
            // market cap passed every quality filter and is a rotation candidate.
            if skip == "universe_cap"
                && cfg.market_rotation.enabled
                && ev
                    .universe_add
                    .reason_codes
                    .iter()
                    .all(|c| c == codes::UNIVERSE_MAX_CONCURRENT)
            {
                note_rotation_candidate(
                    pool,
                    client,
                    data_api,
                    strategy_id,
                    run_id,
                    &snap,
                    &cfg,
                    now,
                    progress,
                )
                .await;
            }
            return;
        }
    }
    let snapshot = progress.lock().await.state.clone();
    match admission_action(&market.condition_id, gate, &snapshot) {
        AdmissionAction::Enter => {}
        AdmissionAction::Reject(reason) => {
            progress.lock().await.bump(reason);
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                true,
                "rejected",
                reason,
                snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime),
            )
            .await;
            return;
        }
        AdmissionAction::Skip(reason) => {
            progress.lock().await.note_skip(reason);
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                true,
                "skipped",
                reason,
                snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime),
            )
            .await;
            if reason == "max_concurrent_markets" && cfg.market_rotation.enabled {
                note_rotation_candidate(
                    pool,
                    client,
                    data_api,
                    strategy_id,
                    run_id,
                    &snap,
                    &cfg,
                    now,
                    progress,
                )
                .await;
            }
            return;
        }
    }
    let verdict =
        revalidate_auto_add(client, data_api, &market, &cfg, &persisted.engine, now).await;
    if !verdict.passed {
        let reason = verdict.reason_code.unwrap_or("revalidate_failed");
        progress.lock().await.bump(reason);
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            true,
            "rejected",
            reason,
            snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime),
        )
        .await;
        return;
    }
    let mut flow_detail: Option<super::super::rotation::FlowMetrics> = None;
    if cfg.market_rotation.enabled {
        let gate = match super::flow::flow_for_snap(
            client.http_client(),
            data_api,
            &snap,
            now,
            &cfg.market_rotation,
        )
        .await
        {
            Ok(m) => super::super::rotation::admission_check(&m, &cfg.market_rotation)
                .map(|()| m.clone())
                .map_err(|code| (code.to_string(), Some(m))),
            // Fail closed: no tape, no admission.
            Err(err) => Err(("flow_unavailable".to_string(), None)).inspect_err(|_| {
                tracing::info!(market = %market.condition_id, error = %err, "gdsm flow gate: tape unavailable");
            }),
        };
        match gate {
            Ok(m) => flow_detail = Some(m),
            Err((code, metrics)) => {
                progress.lock().await.bump(&code);
                let mut detail = snap_decision_detail(
                    &snap,
                    &cfg,
                    &persisted.engine,
                    now,
                    persisted.engine.regime,
                );
                if let Some(obj) = detail.as_object_mut() {
                    obj.insert("flow".into(), json!(metrics));
                }
                journal_candidate(
                    pool,
                    run_id,
                    strategy_id,
                    &market.condition_id,
                    true,
                    "rejected",
                    &code,
                    detail,
                )
                .await;
                let _ = store::insert_selection_decision(
                    pool,
                    run_id,
                    strategy_id,
                    &market.condition_id,
                    "auto_add_skipped",
                    None,
                    None,
                    None,
                    &[code.clone()],
                    json!({ "skip": code, "flow": metrics }),
                    &decision_idempotency_key(
                        strategy_id,
                        run_id,
                        "auto_add_skipped",
                        &market.condition_id,
                    ),
                )
                .await;
                return;
            }
        }
    }
    let deploy = check_universe_add_listed(&market, &cfg, &persisted.engine, &persisted.universe);
    if !deploy.can_add {
        let reason = deploy
            .reason_codes
            .first()
            .cloned()
            .unwrap_or_else(|| "capacity".into());
        progress.lock().await.bump(&reason);
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            true,
            "rejected",
            &reason,
            snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime),
        )
        .await;
        return;
    }
    {
        let mut guard = progress.lock().await;
        if !claim_admission(&mut guard.state, &market.condition_id) {
            guard.bump("duplicate");
            drop(guard);
            journal_candidate(
                pool,
                run_id,
                strategy_id,
                &market.condition_id,
                true,
                "skipped",
                "already_claimed",
                snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime),
            )
            .await;
            return;
        }
    }
    if super::super::event_runtime::event_admission(&market.condition_id) == Some(false) {
        let mut guard = progress.lock().await;
        release_claim(&mut guard.state, &market.condition_id);
        guard.bump("technical_capacity");
        drop(guard);
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            true,
            "skipped",
            "technical_capacity",
            json!({"order_id": null}),
        )
        .await;
        return;
    }
    let seed = crate::gdsm::maker_quote::seed_market(&cfg, &snap, now);
    if let Err(err) = store::add_market_worker(pool, strategy_id, market.clone(), Some(seed)).await
    {
        let mut guard = progress.lock().await;
        if err.contains("already") {
            guard.note_skip("duplicate");
        } else {
            release_claim(&mut guard.state, &market.condition_id);
            guard.bump(&err);
        }
        drop(guard);
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            true,
            "rejected",
            "admission_failed",
            json!({ "error": err, "order_id": serde_json::Value::Null }),
        )
        .await;
        return;
    }
    if super::super::event_runtime::event_admission(&market.condition_id).is_some() {
        super::super::event_runtime::notify_admission();
        journal_candidate(
            pool,
            run_id,
            strategy_id,
            &market.condition_id,
            true,
            "entered",
            "first_leg_queued",
            json!({"order_id": null}),
        )
        .await;
        let mut guard = progress.lock().await;
        if market.neg_risk {
            guard.note_neg_risk("entered");
        }
        guard.entered.push(market.condition_id);
        return;
    }
    let note = match runtime::tick_admitted_market(
        pool,
        client,
        data_api,
        strategy_id,
        &market.condition_id,
    )
    .await
    {
        Ok(()) => "first-leg attempt finished".to_string(),
        Err(err) => err,
    };
    let order_id = store::load_selection_context_worker(pool, strategy_id)
        .await
        .ok()
        .and_then(|(_, loaded)| {
            loaded.engine.orders.iter().find_map(|order| {
                (order.condition_id == market.condition_id
                    && order.side == OrderSide::Buy
                    && matches!(
                        order.status,
                        OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
                    ))
                .then(|| order.id.clone())
            })
        });
    let mut entered =
        snap_decision_detail(&snap, &cfg, &persisted.engine, now, persisted.engine.regime);
    if let Some(obj) = entered.as_object_mut() {
        obj.insert(
            "order_id".into(),
            order_id
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
        obj.insert("tick_note".into(), json!(note.clone()));
        if let Some(flow) = &flow_detail {
            obj.insert("flow".into(), json!(flow));
        }
    }
    let (outcome, reason) = if order_id.is_some() {
        ("order_placed", "first_leg_order")
    } else {
        ("admitted_not_quoted", "admitted_quote_declined")
    };
    journal_candidate(
        pool,
        run_id,
        strategy_id,
        &market.condition_id,
        true,
        outcome,
        reason,
        entered,
    )
    .await;
    let mut guard = progress.lock().await;
    if market.neg_risk {
        guard.note_neg_risk("entered");
    }
    guard.entered.push(market.condition_id.clone());
    guard.entry_notes.push(note);
}

/// Rotation candidate (F3): a market that passed every admission filter and was skipped only
/// for the market cap. Its flow is measured (bounded per scan) and kept if it passes the gate.
#[allow(clippy::too_many_arguments)]
async fn note_rotation_candidate(
    pool: &sqlx::PgPool,
    client: &crate::polymarket::http::PublicClient,
    data_api: &str,
    strategy_id: uuid::Uuid,
    run_id: uuid::Uuid,
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    now: i64,
    progress: &tokio::sync::Mutex<ScanProgress>,
) {
    {
        let guard = progress.lock().await;
        if guard.rotation_candidates.len() >= cfg.market_rotation.max_candidates_per_scan as usize
            || guard
                .rotation_candidates
                .iter()
                .any(|(id, _)| *id == snap.condition_id)
        {
            return;
        }
    }
    let metrics = match super::flow::flow_for_snap(
        client.http_client(),
        data_api,
        snap,
        now,
        &cfg.market_rotation,
    )
    .await
    {
        Ok(m) => m,
        Err(err) => {
            tracing::info!(market = %snap.condition_id, error = %err, "gdsm rotation candidate: tape unavailable");
            return;
        }
    };
    let gate = super::super::rotation::admission_check(&metrics, &cfg.market_rotation);
    let _ = store::insert_selection_decision(
        pool,
        run_id,
        strategy_id,
        &snap.condition_id,
        "rotation_candidate",
        None,
        None,
        None,
        &[gate.err().unwrap_or("flow_ok").to_string()],
        json!({ "flow": metrics, "admissible": gate.is_ok() }),
        &decision_idempotency_key(
            strategy_id,
            run_id,
            "rotation_candidate",
            &snap.condition_id,
        ),
    )
    .await;
    if gate.is_ok() {
        progress
            .lock()
            .await
            .rotation_candidates
            .push((snap.condition_id.clone(), metrics));
    }
}

fn has_live_buy(engine: &EngineState, condition_id: &str) -> bool {
    engine.orders.iter().any(|order| {
        order.condition_id == condition_id
            && order.side == OrderSide::Buy
            && matches!(
                order.status,
                OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
            )
    })
}

fn tier_label(tier: super::score::Tier) -> &'static str {
    match tier {
        super::score::Tier::Excellent => "excellent",
        super::score::Tier::Good => "good",
        super::score::Tier::Moderate => "moderate",
        super::score::Tier::Rejected => "rejected",
    }
}

/// Reasons for the scan stats map. Execution codes win when the book was assessed.
/// Earlier rejects (screen, no post-only bid) often have an empty `execution_codes`
/// list; their `reason_codes` are the real cause and must still be counted.
pub(crate) fn rejection_reason_keys(
    execution_codes: &[String],
    reason_codes: &[String],
) -> Vec<String> {
    if !execution_codes.is_empty() {
        return execution_codes.to_vec();
    }
    if !reason_codes.is_empty() {
        return reason_codes.to_vec();
    }
    vec!["unspecified".into()]
}

#[cfg(test)]
mod tests {
    use super::rejection_reason_keys;
    use crate::gdsm::Regime;

    #[test]
    fn rejection_stats_keep_early_reason_codes_when_execution_codes_are_empty() {
        let early = rejection_reason_keys(&[], &["screen_failed".into()]);
        assert_eq!(early, vec!["screen_failed".to_string()]);
        let assessed = rejection_reason_keys(
            &["exec_executable_liquidity_failed".into()],
            &["data_tape_partial".into()],
        );
        assert_eq!(
            assessed,
            vec!["exec_executable_liquidity_failed".to_string()]
        );
        assert_eq!(
            rejection_reason_keys(&[], &[]),
            vec!["unspecified".to_string()]
        );
    }

    #[test]
    fn a_partial_gamma_walk_is_never_recorded_as_a_completed_scan() {
        let mut health = crate::gdsm::GammaScanHealth {
            pages_requested: 3,
            pages_completed: 3,
            complete: true,
            ..Default::default()
        };
        assert_eq!(super::scan_outcome(&health), ("completed", None));
        health.complete = false;
        health.pages_requested = 4;
        health.pages_failed = 1;
        health.incomplete_reasons = vec!["events:politics: page at offset 45 failed".into()];
        let (status, error) = super::scan_outcome(&health);
        assert_eq!(status, "failed");
        let error = error.unwrap();
        assert!(error.contains("3 of 4 pages returned, 1 failed"), "{error}");
        assert!(error.contains("offset 45"));
    }

    #[test]
    fn a_saved_halt_does_not_block_the_next_candidate() {
        assert!(!super::saved_regime_blocks_candidate(Regime::Halted));
        assert!(!super::saved_regime_blocks_candidate(Regime::Quiet));
        assert!(!super::saved_regime_blocks_candidate(Regime::Event));
    }

    #[test]
    fn a_stale_snap_records_its_own_book_and_does_not_claim_a_pass() {
        use crate::gdsm::selection::fixtures::rich_snap;
        use crate::gdsm::{paper_10k, EngineState};
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        assert_eq!(cfg.book_stale_secs, 15);
        let mut snap = rich_snap(now);
        snap.book_ts = now - 40;
        let detail = super::snap_decision_detail(
            &snap,
            &cfg,
            &EngineState::new(rust_decimal::Decimal::from(10_000)),
            now,
            Regime::Halted,
        );
        assert_eq!(detail["evaluated"], serde_json::Value::Null);
        assert_eq!(detail["book_fresh"], serde_json::Value::Bool(false));
        assert_eq!(detail["book_age_secs"], serde_json::json!(40));
        assert_eq!(detail["saved_regime"], "Halted");
        assert!(detail["pair_cost"].is_string() || detail["pair_cost"].is_null());
        assert!(detail.get("outcome").is_none());
    }
}
