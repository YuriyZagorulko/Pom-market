//! Worker batches for historical GDSM replay.

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::gdsm::{paper_10k, GdsmConfig, QuoteMode, SimMode};
use crate::historical_backtest::{
    group_seconds, load_events, run_gdsm_with_records, EventFilter, MarketSpec, Resume, RunSpec,
    StepAuditEnvelope,
};
use crate::historical_replay::store::{self, WorkerClaim};
use crate::historical_replay::BATCH_STEPS_DEFAULT;
use crate::historical_replay::{
    append_decisions, build_analytics_report, set_analytics_report, set_audit_summary, summarize,
};

fn tape_cache() -> &'static Mutex<HashMap<Uuid, Vec<crate::historical_backtest::ReplayEvent>>> {
    static CACHE: OnceLock<Mutex<HashMap<Uuid, Vec<crate::historical_backtest::ReplayEvent>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Debug, Deserialize)]
struct ReplayConfig {
    capital: String,
    #[serde(default)]
    fee_bps: Option<i32>,
    #[serde(default)]
    slippage_bps: Option<i32>,
    #[serde(default)]
    latency_ms: Option<i64>,
    #[serde(default)]
    sim_mode: Option<String>,
    #[serde(default)]
    quote_mode: Option<String>,
    #[serde(default)]
    gdsm_config: Option<GdsmConfig>,
    markets: Vec<ReplayMarket>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    from_ms: Option<i64>,
    #[serde(default)]
    to_ms: Option<i64>,
    #[serde(default)]
    playback_speed: Option<String>,
    #[serde(default)]
    speed_factor: Option<f64>,
    #[serde(default)]
    batch_steps: Option<usize>,
    #[serde(default)]
    replay_integrity_mode: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct ReplayMarket {
    condition_id: String,
    yes_token: String,
    no_token: String,
    #[serde(default)]
    title: Option<String>,
    end_ts: i64,
    #[serde(default)]
    event_group: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

fn parse_config(raw: &Value) -> Result<(ReplayConfig, RunSpec, EventFilter), String> {
    let cfg: ReplayConfig = serde_json::from_value(raw.clone()).map_err(|err| err.to_string())?;
    let capital =
        Decimal::from_str(&cfg.capital).map_err(|_| "capital must be a decimal".to_string())?;
    if capital <= Decimal::ZERO {
        return Err("capital must be positive".into());
    }
    if cfg.markets.is_empty() {
        return Err("select at least one market".into());
    }
    let user_supplied_gdsm = cfg.gdsm_config.is_some();
    let mut config = cfg.gdsm_config.clone().unwrap_or_else(paper_10k);
    config = crate::historical_replay::apply_replay_gdsm_defaults(
        config,
        user_supplied_gdsm,
        cfg.fee_bps,
    );
    let sim_mode = match cfg.sim_mode.as_deref() {
        Some("optimistic") => SimMode::Optimistic,
        _ => SimMode::Conservative,
    };
    let quote_mode = match cfg.quote_mode.as_deref() {
        Some("asymmetric") => QuoteMode::Asymmetric,
        Some("sequential") => QuoteMode::Sequential,
        Some("hybrid") => QuoteMode::Hybrid,
        _ => QuoteMode::Simultaneous,
    };
    let markets: Vec<MarketSpec> = cfg
        .markets
        .iter()
        .map(|market| MarketSpec {
            condition_id: market.condition_id.clone(),
            yes_token: market.yes_token.clone(),
            no_token: market.no_token.clone(),
            title: market
                .title
                .clone()
                .unwrap_or_else(|| market.condition_id.clone()),
            event_group: market
                .event_group
                .clone()
                .unwrap_or_else(|| market.condition_id.clone()),
            end_ts: market.end_ts,
            tags: market.tags.clone(),
        })
        .collect();
    let spec = RunSpec {
        capital,
        markets,
        quote_mode,
        sim_mode,
        config,
        slippage_bps: cfg.slippage_bps.unwrap_or(0),
        latency_ms: cfg.latency_ms.unwrap_or(0),
        max_steps: None,
        integrity_mode: crate::historical_backtest::ReplayIntegrityMode::parse(
            cfg.replay_integrity_mode.as_deref(),
        ),
    };
    let mut filter = EventFilter::default();
    filter.from_ms = cfg.from_ms;
    filter.to_ms = cfg.to_ms;
    filter.conditions = cfg
        .markets
        .iter()
        .map(|market| market.condition_id.clone())
        .collect();
    if !cfg.sources.is_empty() {
        filter.providers = cfg
            .sources
            .iter()
            .filter_map(|source| source.split('/').next().map(str::to_string))
            .collect();
    }
    Ok((cfg, spec, filter))
}

fn capture_dir() -> Result<PathBuf, String> {
    crate::clob_capture::resolve_capture_dir(None)
}

fn tape_for(
    run_id: Uuid,
    filter: &EventFilter,
) -> Result<Vec<crate::historical_backtest::ReplayEvent>, String> {
    {
        let guard = tape_cache()
            .lock()
            .map_err(|_| "tape cache lock poisoned".to_string())?;
        if let Some(events) = guard.get(&run_id) {
            return Ok(events.clone());
        }
    }
    let dir = capture_dir()?;
    let events = load_events(&dir, filter)?;
    let mut guard = tape_cache()
        .lock()
        .map_err(|_| "tape cache lock poisoned".to_string())?;
    guard.insert(run_id, events.clone());
    Ok(events)
}

fn drop_tape(run_id: Uuid) {
    if let Ok(mut guard) = tape_cache().lock() {
        guard.remove(&run_id);
    }
}

fn playback_delay(cfg: &ReplayConfig, steps: usize, last_ts: i64, first_ts: i64) -> Duration {
    match cfg.playback_speed.as_deref().unwrap_or("max") {
        "realtime" => {
            let span = (last_ts - first_ts).max(0) as u64;
            Duration::from_secs(span * steps.max(1) as u64 / steps.max(1) as u64)
        }
        "accelerated" => {
            let factor = cfg.speed_factor.unwrap_or(10.0).max(0.1);
            let span = (last_ts - first_ts).max(0) as f64;
            Duration::from_secs_f64(span / factor)
        }
        _ => Duration::ZERO,
    }
}

pub async fn tick_replay_runs(pool: &PgPool) -> Result<(), String> {
    let worker_id = format!("replay-{}", std::process::id());
    let stale = std::env::var("GDSM_REPLAY_LOCK_STALE_SECS")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(120i64);
    let Some(claim) = store::claim_run(pool, &worker_id, stale).await? else {
        return Ok(());
    };
    let run_id = claim.id;
    if let Err(err) = process_claim(pool, &worker_id, claim).await {
        tracing::warn!(error = %err, run_id = %run_id, "gdsm replay batch failed");
        handle_batch_failure(pool, run_id, &worker_id, &err).await;
    }
    Ok(())
}

async fn handle_batch_failure(pool: &PgPool, run_id: Uuid, worker_id: &str, err: &str) {
    if replay_batch_error_is_transient(err) {
        match store::release_claim_to_ready(pool, run_id, worker_id).await {
            Ok(true) => {
                tracing::info!(
                    run_id = %run_id,
                    error = %err,
                    "released replay claim for retry after transient batch error"
                );
            }
            Ok(false) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %err,
                    "transient replay error but claim no longer owned by this worker"
                );
            }
            Err(release_err) => {
                tracing::warn!(
                    error = %release_err,
                    run_id = %run_id,
                    "failed to release replay claim after transient error"
                );
            }
        }
    } else {
        let progress = json!({ "failed_batch": true });
        if let Err(finish_err) = store::finish_run(
            pool,
            run_id,
            worker_id,
            "failed",
            &progress,
            None,
            Some(err),
            None,
        )
        .await
        {
            tracing::warn!(
                error = %finish_err,
                run_id = %run_id,
                "failed to persist terminal replay failure"
            );
        }
    }
    drop_tape(run_id);
}

pub(crate) fn replay_batch_error_is_transient(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("too many connections")
        || lower.contains("pool timed out")
        || lower.contains("pool closed")
        || lower.contains("tape cache lock poisoned")
}

async fn process_claim(pool: &PgPool, worker_id: &str, claim: WorkerClaim) -> Result<(), String> {
    let run_id = claim.id;
    let status_row = store::get_run_worker(pool, run_id).await?;
    let Some(row) = status_row else {
        return Ok(());
    };
    if row.status == "paused" || row.status == "stopped" {
        return Ok(());
    }
    let (replay_cfg, mut spec, filter) = parse_config(&claim.config)?;
    let batch = replay_cfg.batch_steps.unwrap_or(BATCH_STEPS_DEFAULT);
    let events = tape_for(run_id, &filter)?;
    let total_steps = group_seconds(events.clone()).len() as i64;
    let resume: Option<Resume> = claim
        .resume
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let start_step = resume
        .as_ref()
        .map(|item| item.next_step as i64)
        .unwrap_or(0);
    spec.max_steps = Some(batch);
    let mut records = Some(Vec::new());
    let mut audit_envelopes = Some(Vec::new());
    let output = run_gdsm_with_records(events, &spec, resume, &mut records, &mut audit_envelopes)?;
    let records = records.unwrap_or_default();
    let report = serde_json::to_value(&output.report).unwrap_or(json!({}));
    let fingerprint = output.report.fingerprint.clone();
    let completed_steps = output.report.next_step as i64;
    let progress = json!({
        "total_steps": total_steps,
        "completed_steps": completed_steps,
        "events_loaded": output.report.journal.len(),
        "gaps": output.report.gaps,
        "partial": output.report.stopped,
        "last_ts": output.report.journal.last().map(|j| j.ts),
    });
    let journal_base = start_step;
    let journal_rows: Vec<(i64, i64, Value)> = records
        .iter()
        .enumerate()
        .map(|(offset, record)| {
            let step_index = journal_base + offset as i64;
            (
                step_index,
                record.ts,
                serde_json::to_value(record).unwrap_or(json!({})),
            )
        })
        .collect();
    store::append_journal(pool, run_id, journal_base - 1, &journal_rows).await?;
    if let Some(envelopes) = audit_envelopes {
        persist_decisions(pool, run_id, &envelopes).await?;
    }

    let fresh = store::get_run_worker(pool, run_id).await?;
    if let Some(fresh) = fresh {
        if fresh.status == "stopped" {
            let resume_value = serde_json::to_value(Resume::carry(&output)).unwrap_or(json!({}));
            store::save_checkpoint(pool, run_id, worker_id, &progress, &resume_value, "stopped")
                .await?;
            drop_tape(run_id);
            return Ok(());
        }
        if fresh.status == "paused" {
            let resume_value = serde_json::to_value(Resume::carry(&output)).unwrap_or(json!({}));
            store::save_checkpoint(pool, run_id, worker_id, &progress, &resume_value, "paused")
                .await?;
            return Ok(());
        }
    }

    if output.report.stopped && (completed_steps as usize) < total_steps as usize {
        let resume_value = serde_json::to_value(Resume::carry(&output)).unwrap_or(json!({}));
        store::save_checkpoint(pool, run_id, worker_id, &progress, &resume_value, "running")
            .await?;
        if let (Some(first), Some(last)) = (records.first(), records.last()) {
            let delay = playback_delay(&replay_cfg, records.len(), last.ts, first.ts);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        store::touch_lock(pool, run_id, worker_id).await?;
        return Ok(());
    }

    store::finish_run(
        pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some(&fingerprint),
    )
    .await?;
    if let Ok(rows) = store::list_all_decisions_worker(pool, run_id).await {
        let summary = summarize(&rows);
        let _ = set_audit_summary(pool, run_id, &summary).await;
        let decisions: Vec<(String, String, i64, Value)> = rows
            .into_iter()
            .map(|(id, action, ts, payload)| (id, action, ts, payload))
            .collect();
        let analytics = build_analytics_report(&output.report, &progress, &summary, &decisions);
        let _ = set_analytics_report(pool, run_id, &analytics).await;
    }
    drop_tape(run_id);
    Ok(())
}

async fn persist_decisions(
    pool: &PgPool,
    run_id: Uuid,
    envelopes: &[StepAuditEnvelope],
) -> Result<(), String> {
    let mut rows = Vec::new();
    for envelope in envelopes {
        for decision in &envelope.decisions {
            let decision_id = format!(
                "{}:{}:{}",
                envelope.step_index, decision.seq, decision.action
            );
            let mut payload = serde_json::to_value(decision).map_err(|err| err.to_string())?;
            if let Value::Object(ref mut map) = payload {
                map.insert(
                    "triggers".into(),
                    serde_json::to_value(&envelope.triggers).unwrap_or(json!([])),
                );
                map.insert(
                    "processing_ts".into(),
                    json!(chrono::Utc::now().to_rfc3339()),
                );
                map.insert(
                    "algorithm".into(),
                    json!(crate::historical_backtest::STRATEGY_VERSION),
                );
                map.insert("audit_version".into(), json!(crate::gdsm::AUDIT_VERSION));
            }
            rows.push((
                decision_id,
                envelope.step_index,
                envelope.historical_ts,
                decision.condition_id.clone(),
                decision.action.clone(),
                payload,
            ));
        }
    }
    append_decisions(pool, run_id, &rows).await
}

#[cfg(test)]
mod tests {
    use super::replay_batch_error_is_transient;

    #[test]
    fn capture_dir_errors_are_terminal() {
        assert!(!replay_batch_error_is_transient(
            "CLOB_CAPTURE_DATA_DIR is required"
        ));
        assert!(!replay_batch_error_is_transient("capture data directory is unavailable"));
    }

    #[test]
    fn db_connectivity_errors_are_transient() {
        assert!(replay_batch_error_is_transient("connection refused"));
        assert!(replay_batch_error_is_transient("too many connections"));
    }

    #[test]
    fn config_parse_errors_are_terminal() {
        assert!(!replay_batch_error_is_transient("capital must be positive"));
        assert!(!replay_batch_error_is_transient("select at least one market"));
    }
}
