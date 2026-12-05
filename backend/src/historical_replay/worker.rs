//! Historical GDSM replay execution (dedicated worker process only).

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::sleep;
use uuid::Uuid;

use crate::gdsm::{paper_10k, GdsmConfig, QuoteMode, SimMode};
use crate::historical_backtest::{
    list_sorted_parquet_paths_for_filter, load_catalog, run_gdsm_streaming, scan_tape_metrics,
    tape_fingerprint, EventFilter, FallibleMerge, MergedReplayEvents, MarketSpec,
    ReplayIntegrityMode, Resume, RunSpec, StepAuditEnvelope, StreamBudget, TapeScanMetrics,
};
use crate::historical_replay::limits::{count_active_replay_jobs, ReplayLimits};
use crate::historical_replay::progress::{
    build_progress, estimate_eta_seconds, merge_stored_progress, process_rss_bytes, ProgressInput,
    STAGE_CATALOG, STAGE_CHUNK_LOAD, STAGE_GDSM, STAGE_HISTORICAL, STAGE_PREP,
};
use crate::historical_backtest::FanInPrepSnapshot;
use crate::historical_replay::store::{self, WorkerClaim};
use crate::historical_replay::BATCH_STEPS_DEFAULT;
use crate::historical_replay::{
    append_decisions, build_analytics_report, set_analytics_report, set_audit_summary, summarize,
};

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

#[derive(Clone, Debug)]
pub struct ReplayWorkerSettings {
    pub poll_interval: Duration,
    pub lock_stale_secs: i64,
}

impl ReplayWorkerSettings {
    pub fn from_env() -> Self {
        let poll_ms = std::env::var("GDSM_REPLAY_POLL_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000)
            .max(500);
        let stale = std::env::var("GDSM_REPLAY_LOCK_STALE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        Self {
            poll_interval: Duration::from_millis(poll_ms),
            lock_stale_secs: stale,
        }
    }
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

fn estimate_catalog_events(dir: &PathBuf, filter: &EventFilter) -> Result<u64, String> {
    let catalog = load_catalog(dir);
    let set: std::collections::BTreeSet<_> = filter.conditions.iter().cloned().collect();
    let mut total = 0u64;
    for market in catalog.markets.values() {
        if !set.is_empty() && !set.contains(&market.condition_id) {
            continue;
        }
        if let (Some(from), Some(max)) = (filter.from_ms, market.max_ts_ms) {
            if max < from {
                continue;
            }
        }
        if let (Some(to), Some(min)) = (filter.to_ms, market.min_ts_ms) {
            if min > to {
                continue;
            }
        }
        total = total.saturating_add(market.events);
    }
    Ok(total)
}

fn tape_metrics_from_progress(progress: &Value) -> Option<TapeScanMetrics> {
    let events_total = progress.get("events_total")?.as_u64()?;
    let seconds_total = progress
        .get("total_steps")
        .or_else(|| progress.get("seconds_total"))
        .and_then(|v| v.as_u64())?;
    let chunks_total = progress.get("chunks_total")?.as_u64()?;
    Some(TapeScanMetrics {
        events_total,
        seconds_total,
        chunks_total,
        gaps_seen: progress.get("gaps").and_then(|v| v.as_u64()).unwrap_or(0),
    })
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

/// Process at most one replay job (used by dedicated replay worker).
pub async fn tick_replay_runs(pool: &PgPool) -> Result<(), String> {
    let limits = ReplayLimits::from_env();
    let settings = ReplayWorkerSettings::from_env();
    tick_replay_runs_with(pool, &limits, &settings).await
}

pub async fn tick_replay_runs_with(
    pool: &PgPool,
    limits: &ReplayLimits,
    settings: &ReplayWorkerSettings,
) -> Result<(), String> {
    let active = count_active_replay_jobs(pool).await?;
    if active >= limits.max_concurrent_jobs as i64 {
        return Ok(());
    }
    let worker_id = std::env::var("GDSM_REPLAY_WORKER_ID")
        .unwrap_or_else(|_| format!("replay-{}", std::process::id()));
    let Some(claim) = store::claim_run(pool, &worker_id, settings.lock_stale_secs).await? else {
        return Ok(());
    };
    let run_id = claim.id;
    if let Err(err) = process_claim(pool, &worker_id, claim, limits).await {
        tracing::warn!(error = %err, run_id = %run_id, "gdsm replay batch failed");
        handle_batch_failure(pool, run_id, &worker_id, &err).await;
    }
    Ok(())
}

/// Dedicated historical replay worker main loop (SIGTERM/SIGINT stops after current tick).
pub async fn run_replay_worker_loop(pool: PgPool) -> Result<(), String> {
    let limits = ReplayLimits::from_env();
    let settings = ReplayWorkerSettings::from_env();
    let mut term = signal(SignalKind::terminate()).map_err(|err| err.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|err| err.to_string())?;
    tracing::info!(
        poll_ms = settings.poll_interval.as_millis() as u64,
        max_concurrent = limits.max_concurrent_jobs,
        max_events = limits.max_events_per_job,
        "historical replay worker started"
    );
    loop {
        tokio::select! {
            _ = term.recv() => {
                tracing::info!("historical replay worker received SIGTERM");
                break;
            }
            _ = interrupt.recv() => {
                tracing::info!("historical replay worker received SIGINT");
                break;
            }
            _ = sleep(settings.poll_interval) => {
                if let Err(err) = tick_replay_runs_with(&pool, &limits, &settings).await {
                    tracing::warn!(error = %err, "historical replay worker tick failed");
                }
            }
        }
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
}

pub(crate) fn replay_batch_error_is_transient(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("too many connections")
        || lower.contains("pool timed out")
        || lower.contains("pool closed")
}

async fn process_claim(
    pool: &PgPool,
    worker_id: &str,
    claim: WorkerClaim,
    limits: &ReplayLimits,
) -> Result<(), String> {
    let run_id = claim.id;
    limits.validate_config(&claim.config)?;
    let status_row = store::get_run_worker(pool, run_id).await?;
    let Some(row) = status_row else {
        return Ok(());
    };
    if row.status == "paused" || row.status == "stopped" {
        return Ok(());
    }
    if let Some(started) = row.started_at {
        let elapsed = Utc::now().signed_duration_since(started).num_seconds().max(0) as u64;
        if elapsed > limits.max_wall_clock_secs {
            store::finish_run(
                pool,
                run_id,
                worker_id,
                "failed",
                &json!({ "timeout": true, "elapsed_secs": elapsed }),
                None,
                Some("replay exceeded wall-clock limit"),
                None,
            )
            .await?;
            return Ok(());
        }
    }
    limits.memory_ok()?;
    let (replay_cfg, mut spec, filter) = parse_config(&claim.config)?;
    let batch = replay_cfg
        .batch_steps
        .unwrap_or(BATCH_STEPS_DEFAULT)
        .min(limits.max_batch_steps);
    let dir = capture_dir()?;
    let estimate = estimate_catalog_events(&dir, &filter)?;
    if estimate > limits.max_events_per_job as u64 {
        return Err(format!(
            "replay catalog estimate {estimate} events exceeds limit {}",
            limits.max_events_per_job
        ));
    }
    let max_events = Some(limits.max_events_per_job as u64);
    let budget = StreamBudget::from_limits(limits);
    limits.memory_ok()?;
    let scoped_paths = list_sorted_parquet_paths_for_filter(&dir, &filter)?;
    let tape_path_count = scoped_paths.len();
    if tape_path_count <= budget.max_merge_fan_in {
        budget.check_segment_open(tape_path_count)?;
    } else {
        budget.check_active_readers(budget.max_merge_fan_in)?;
    }
    let metrics = if let Some(metrics) = tape_metrics_from_progress(&claim.progress) {
        metrics
    } else {
        let scanning = build_progress(&ProgressInput {
            status: "running".into(),
            current_stage: STAGE_CATALOG.into(),
            chunks_total: Some(tape_path_count as u64),
            gaps: claim
                .progress
                .get("gaps")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            partial: true,
            memory_limit_bytes: Some(limits.memory_budget_bytes),
            worker_locked_at: row.locked_at,
            ..ProgressInput::default()
        });
        store::checkpoint_in_batch(
            pool,
            run_id,
            worker_id,
            &scanning,
            claim.resume.as_ref(),
        )
        .await?;
        let scanned = scan_tape_metrics(&dir, &filter, max_events, budget.clone())?;
        let stage = build_progress(&ProgressInput {
            status: "running".into(),
            current_stage: STAGE_CATALOG.into(),
            events_total: Some(scanned.events_total),
            chunks_total: Some(scanned.chunks_total),
            total_steps: Some(scanned.seconds_total as i64),
            gaps: scanned.gaps_seen,
            ..ProgressInput::default()
        });
        store::checkpoint_in_batch(
            pool,
            run_id,
            worker_id,
            &stage,
            claim.resume.as_ref(),
        )
        .await?;
        scanned
    };
    if spec.integrity_mode == ReplayIntegrityMode::Strict && metrics.gaps_seen > 0 {
        return Err(format!(
            "strict replay blocked: {} gap row(s) in selected range",
            metrics.gaps_seen
        ));
    }
    let total_steps = metrics.seconds_total as i64;
    let resume: Option<Resume> = claim
        .resume
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let start_step = resume
        .as_ref()
        .map(|item| item.next_step as i64)
        .unwrap_or(0);
    spec.max_steps = Some(batch);
    let tape_fp = tape_fingerprint(&scoped_paths, &filter);
    let stream_cursor = resume
        .as_ref()
        .and_then(|item| item.tape_cursor.as_ref())
        .filter(|cursor| cursor.tape_fingerprint == tape_fp);
    if resume.as_ref().is_some_and(|item| item.next_step > 0)
        && stream_cursor.is_none()
        && resume
            .as_ref()
            .and_then(|item| item.replay_snapshot.as_ref())
            .is_none()
    {
        return Err(
            "resume requires tape cursor and replay snapshot for streaming worker".into(),
        );
    }
    let fan_in_needed = tape_path_count > budget.max_merge_fan_in;
    let prep_pool = pool.clone();
    let prep_run_id = run_id;
    let prep_worker = worker_id.to_string();
    let prep_limits = limits.clone();
    let prep_row_started = row.started_at;
    let prep_locked = row.locked_at;
    let prep_metrics = metrics.clone();
    let prep_total_steps = total_steps;
    let prep_start_step = start_step;
    let mut fan_in_listener = fan_in_needed.then(|| {
        Box::new(move |snap: FanInPrepSnapshot| {
            let progress = build_progress(&fan_in_prep_shell(
                prep_row_started,
                &prep_metrics,
                prep_total_steps,
                prep_start_step,
                &snap,
                prep_limits.memory_budget_bytes,
                prep_limits.max_merge_temp_disk_bytes,
                prep_locked,
            ));
            let pool = prep_pool.clone();
            let worker = prep_worker.clone();
            tokio::runtime::Handle::current().spawn(async move {
                let _ = store::update_running_progress(&pool, prep_run_id, &worker, &progress).await;
            });
        }) as crate::historical_backtest::FanInPrepListener
    });
    let mut merge = MergedReplayEvents::open_with_cursor_prep(
        &dir,
        &filter,
        max_events,
        budget.clone(),
        stream_cursor,
        limits.max_merge_temp_disk_bytes,
        &mut fan_in_listener,
    )?;
    let chunks_total = merge.chunks_total();
    let mut fallible = FallibleMerge::new(&mut merge);
    let prep = build_progress(&progress_shell(
        row.started_at,
        &metrics,
        chunks_total,
        total_steps,
        start_step,
        STAGE_PREP,
        limits.memory_budget_bytes,
        row.locked_at,
    ));
    store::checkpoint_in_batch(
        pool,
        run_id,
        worker_id,
        &merge_stored_progress(&claim.progress, prep),
        claim.resume.as_ref(),
    )
    .await?;
    let mut records = Some(Vec::new());
    let mut audit_envelopes = Some(Vec::new());
    let output = run_gdsm_streaming(
        &mut fallible,
        Some(metrics.seconds_total as usize),
        &spec,
        resume.clone(),
        &mut records,
        &mut audit_envelopes,
    )?;
    if let Some(err) = fallible.take_error() {
        return Err(err);
    }
    let records = records.unwrap_or_default();
    let report = serde_json::to_value(&output.report).unwrap_or(json!({}));
    let fingerprint = output.report.fingerprint.clone();
    let completed_steps = output.report.next_step as i64;
    let events_processed = metrics
        .events_total
        .min(start_step as u64 * metrics.events_total / metrics.seconds_total.max(1))
        .saturating_add(records.len() as u64);
    let progress = build_progress(&progress_shell(
        row.started_at,
        &TapeScanMetrics {
            events_total: metrics.events_total,
            seconds_total: metrics.seconds_total,
            chunks_total: metrics.chunks_total,
            gaps_seen: output.report.gaps,
        },
        chunks_total,
        total_steps,
        completed_steps,
        if output.report.stopped && (completed_steps as usize) < total_steps as usize {
            STAGE_GDSM
        } else {
            STAGE_HISTORICAL
        },
        limits.memory_budget_bytes,
        row.locked_at,
    ));
    let mut progress = merge_stored_progress(&claim.progress, progress);
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("partial".into(), json!(output.report.stopped));
        obj.insert("gaps".into(), json!(output.report.gaps));
        obj.insert(
            "last_ts".into(),
            json!(output.report.journal.last().map(|j| j.ts)),
        );
        obj.insert("events_processed".into(), json!(events_processed));
        obj.insert("chunks_processed".into(), json!(chunks_total));
    }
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
    if let Some(envelopes) = audit_envelopes {
        persist_decisions(pool, run_id, &envelopes).await?;
    }

    let resume_value =
        serde_json::to_value(checkpoint_resume(&output, &merge, &tape_fp)).unwrap_or(json!({}));
    let fresh = store::get_run_worker(pool, run_id).await?;
    if let Some(fresh) = fresh {
        if fresh.status == "stopped" {
            store::persist_replay_batch(
                pool,
                run_id,
                worker_id,
                &progress,
                &resume_value,
                "stopped",
                &journal_rows,
            )
            .await?;
            return Ok(());
        }
        if fresh.status == "paused" {
            store::persist_replay_batch(
                pool,
                run_id,
                worker_id,
                &progress,
                &resume_value,
                "paused",
                &journal_rows,
            )
            .await?;
            return Ok(());
        }
    }

    if output.report.stopped && (completed_steps as usize) < total_steps as usize {
        store::persist_replay_batch(
            pool,
            run_id,
            worker_id,
            &progress,
            &resume_value,
            "running",
            &journal_rows,
        )
        .await?;
        if let (Some(first), Some(last)) = (records.first(), records.last()) {
            let delay = playback_delay(&replay_cfg, records.len(), last.ts, first.ts);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        return Ok(());
    }

    store::finish_run_with_journal(
        pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some(&fingerprint),
        Some(&journal_rows),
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
    Ok(())
}

fn checkpoint_resume(
    output: &crate::historical_backtest::RunOutput,
    merge: &MergedReplayEvents,
    tape_fp: &str,
) -> Resume {
    let mut item = Resume::carry(output);
    item.tape_cursor = Some(merge.tape_cursor(tape_fp.to_string()));
    item
}

fn fan_in_prep_shell(
    started_at: Option<chrono::DateTime<Utc>>,
    metrics: &TapeScanMetrics,
    total_steps: i64,
    completed_steps: i64,
    snap: &FanInPrepSnapshot,
    memory_limit_bytes: u64,
    disk_limit_bytes: u64,
    locked_at: Option<chrono::DateTime<Utc>>,
) -> ProgressInput {
    let elapsed_seconds = started_at.map(|start| {
        Utc::now()
            .signed_duration_since(start)
            .num_seconds()
            .max(0) as u64
    });
    let segments_total = snap.segments_total.max(1);
    let fan_in_percent = (snap.segments_merged as f64 / segments_total as f64).clamp(0.0, 1.0);
    ProgressInput {
        status: "running".into(),
        current_stage: STAGE_CHUNK_LOAD.into(),
        events_total: Some(metrics.events_total),
        events_processed: (metrics.events_total as f64 * fan_in_percent) as u64,
        chunks_total: Some(snap.segments_total),
        chunks_processed: snap.segments_merged,
        total_steps: Some(total_steps),
        completed_steps,
        started_at,
        elapsed_seconds,
        estimated_remaining_seconds: None,
        events_per_second: None,
        memory_used_bytes: process_rss_bytes(),
        memory_limit_bytes: Some(memory_limit_bytes),
        disk_used_bytes: Some(snap.disk_used_bytes),
        last_checkpoint_at: None,
        worker_locked_at: locked_at,
        error: None,
        partial: true,
        gaps: metrics.gaps_seen,
        last_ts: None,
        fan_in_segments_total: Some(snap.segments_total),
        fan_in_segments_merged: Some(snap.segments_merged),
        fan_in_runs_created: Some(snap.intermediate_runs_created),
        fan_in_prep_elapsed_seconds: Some(snap.elapsed_ms / 1000),
        fan_in_disk_limit_bytes: Some(disk_limit_bytes),
    }
}

fn progress_shell(
    started_at: Option<chrono::DateTime<Utc>>,
    metrics: &TapeScanMetrics,
    chunks_total: u64,
    total_steps: i64,
    completed_steps: i64,
    stage: &str,
    memory_limit_bytes: u64,
    locked_at: Option<chrono::DateTime<Utc>>,
) -> ProgressInput {
    let elapsed_seconds = started_at.map(|start| {
        Utc::now()
            .signed_duration_since(start)
            .num_seconds()
            .max(0) as u64
    });
    let events_processed = metrics
        .events_total
        .saturating_mul(completed_steps.max(0) as u64)
        .checked_div(metrics.seconds_total.max(1))
        .unwrap_or(0);
    let events_per_second = elapsed_seconds.and_then(|elapsed| {
        if elapsed == 0 {
            None
        } else {
            Some(events_processed as f64 / elapsed as f64)
        }
    });
    let estimated_remaining_seconds = elapsed_seconds.and_then(|elapsed| {
        estimate_eta_seconds(Some(metrics.events_total), events_processed, elapsed)
    });
    ProgressInput {
        status: "running".into(),
        current_stage: stage.into(),
        events_total: Some(metrics.events_total),
        events_processed,
        chunks_total: Some(chunks_total),
        chunks_processed: chunks_total,
        total_steps: Some(total_steps),
        completed_steps,
        started_at,
        elapsed_seconds,
        estimated_remaining_seconds,
        events_per_second,
        memory_used_bytes: crate::historical_replay::progress::process_rss_bytes(),
        memory_limit_bytes: Some(memory_limit_bytes),
        disk_used_bytes: None,
        last_checkpoint_at: Some(Utc::now()),
        worker_locked_at: locked_at,
        error: None,
        partial: false,
        gaps: metrics.gaps_seen,
        last_ts: None,
        fan_in_segments_total: None,
        fan_in_segments_merged: None,
        fan_in_runs_created: None,
        fan_in_prep_elapsed_seconds: None,
        fan_in_disk_limit_bytes: None,
    }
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
    fn event_limit_errors_are_terminal() {
        assert!(!replay_batch_error_is_transient(
            "loaded tape 999 events exceeds limit 100"
        ));
    }
}