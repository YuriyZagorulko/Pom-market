//! Historical GDSM replay execution (dedicated worker process only).

use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tokio::time::sleep;
use uuid::Uuid;

use crate::gdsm::{paper_10k, GdsmConfig, QuoteMode, SimMode};
use crate::historical_backtest::FanInPrepSnapshot;
use crate::historical_backtest::{
    load_catalog, scan_tape_metrics_with_progress, Catalog, EventFilter, MarketSpec, RunSpec,
    StreamBudget, TapeScanMetrics, TapeScanProgress,
};
use crate::historical_replay::limits::ReplayLimits;
use crate::historical_replay::progress::{
    build_progress, process_rss_bytes, ProgressInput, STAGE_CATALOG, STAGE_CHUNK_LOAD,
    STAGE_CLAIMING, STAGE_FINALIZE, STAGE_TAPE_SCAN,
};
use crate::historical_replay::store::{self, WorkerClaim};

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

/// Events the catalog attributes to this replay scope. Metadata only: this is scale,
/// never a measured denominator (progress marks it as an estimate).
fn estimate_events_for(catalog: &Catalog, filter: &EventFilter) -> u64 {
    let set: BTreeSet<_> = filter.conditions.iter().cloned().collect();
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
    total
}

/// Gap rows sealed into the segments that cover this scope (manifest counters).
fn estimate_catalog_gaps_for(catalog: &Catalog, filter: &EventFilter) -> u64 {
    let set: BTreeSet<_> = filter.conditions.iter().cloned().collect();
    catalog
        .markets
        .values()
        .filter(|market| set.is_empty() || set.contains(&market.condition_id))
        .map(|market| market.manifest_gaps)
        .sum()
}

fn catalog_tape_metrics(
    catalog: &Catalog,
    filter: &EventFilter,
    chunks_total: u64,
) -> TapeScanMetrics {
    TapeScanMetrics {
        events_total: estimate_events_for(catalog, filter),
        seconds_total: 0,
        chunks_total,
        gaps_seen: estimate_catalog_gaps_for(catalog, filter),
    }
}

fn replay_force_full_tape_scan() -> bool {
    std::env::var("GDSM_REPLAY_FULL_TAPE_SCAN")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// True when the run must stop the current step: user pause/stop, terminal status,
/// or the row no longer exists.
async fn run_cancelled(pool: &PgPool, run_id: Uuid) -> Result<bool, String> {
    match store::run_status_worker(pool, run_id).await? {
        Some(status) => Ok(status != "running"),
        None => Ok(true),
    }
}

const STOP_NONE: u8 = 0;
const STOP_PAUSED: u8 = 1;
const STOP_STOPPED: u8 = 2;
const STOP_LOST: u8 = 3;

/// Why the lease keeper asked the current batch to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    None,
    Paused,
    Stopped,
    LostLease,
}

/// Lease/heartbeat inputs that stay constant for one claimed batch.
#[derive(Clone, Debug)]
pub(crate) struct LeaseBase {
    pub metrics: TapeScanMetrics,
    pub total_steps: i64,
    pub completed_steps: i64,
    pub memory_limit_bytes: u64,
    pub disk_limit_bytes: u64,
    pub locked_at: Option<chrono::DateTime<Utc>>,
    pub started_at: Option<chrono::DateTime<Utc>>,
}

/// Keeps `gdsm_replay_runs.locked_at` fresh from a dedicated OS thread while the
/// async task runs CPU-bound Parquet preparation or a step batch.
///
/// A dedicated thread is deliberate: the heartbeat must not depend on the async
/// task making progress, otherwise a long merge would let the lease expire and
/// another worker would steal a run that is still being processed. The same
/// thread publishes the latest fan-in snapshot as `dataset_preparation` progress
/// and turns a user pause/stop into a cancellation flag.
pub(crate) struct RunLease {
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    publish_prep: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<FanInPrepSnapshot>>>,
    reason: Arc<AtomicU8>,
    handle: Option<std::thread::JoinHandle<()>>,
    waker: Option<std::sync::mpsc::Sender<()>>,
    /// Signalled by the heartbeat thread as its very last action, so `shutdown()` can wait a
    /// *bounded* time instead of joining a thread that may be blocked in a DB acquire.
    done: Option<std::sync::mpsc::Receiver<()>>,
}

/// How long `shutdown()` waits for the heartbeat thread to observe `stop`.
///
/// The heartbeat may be inside a DB call while the batch still holds pool connections.
/// Joining it unconditionally there deadlocks the batch (the batch cannot release its
/// connection because it is blocked in `drop`). After this bound the thread is detached:
/// it owns only `Arc`s and its own runtime, exits on its next `stop` check, and cannot
/// touch the finished batch's state.
const LEASE_SHUTDOWN_WAIT: Duration = Duration::from_millis(500);

/// Client-side bound for one heartbeat DB call. It sits **above** the 5 s server-side
/// `statement_timeout` the heartbeat sets on its own connection, so the server always aborts a
/// stuck statement first and the client never has to cancel a statement mid-flight.
const LEASE_BEAT_DB_TIMEOUT: Duration = Duration::from_secs(10);

/// One heartbeat beat: renew the lease (or publish preparation progress) and
/// translate a user pause/stop/terminal status into a stop reason.
///
/// Every DB call is bounded by [`LEASE_BEAT_DB_TIMEOUT`]: connection-pool contention while a
/// batch holds connections must degrade to a skipped beat (with a diagnostic), never to a
/// heartbeat thread parked forever — that is what made a batch boundary deadlock.
async fn lease_beat(
    pool: &PgPool,
    run_id: Uuid,
    worker_id: &str,
    base: &LeaseBase,
    snapshot: Option<FanInPrepSnapshot>,
    publish_prep: bool,
) -> Option<u8> {
    let status = match tokio::time::timeout(
        LEASE_BEAT_DB_TIMEOUT,
        store::run_status_worker(pool, run_id),
    )
    .await
    {
        Ok(Ok(status)) => status,
        Ok(Err(_)) => return None,
        Err(_) => {
            tracing::warn!(
                run_id = %run_id,
                timeout_ms = LEASE_BEAT_DB_TIMEOUT.as_millis() as u64,
                "lease status query timed out; skipping this heartbeat"
            );
            return None;
        }
    };
    match status {
        Some(status) if status == "running" => {
            let renew = match snapshot {
                Some(snap) if publish_prep => {
                    let progress = build_progress(&fan_in_prep_shell(
                        base.started_at,
                        &base.metrics,
                        base.total_steps,
                        base.completed_steps,
                        &snap,
                        base.memory_limit_bytes,
                        base.disk_limit_bytes,
                        base.locked_at,
                    ));
                    tokio::time::timeout(
                        LEASE_BEAT_DB_TIMEOUT,
                        store::update_running_progress(pool, run_id, worker_id, &progress),
                    )
                    .await
                }
                _ => {
                    tokio::time::timeout(
                        LEASE_BEAT_DB_TIMEOUT,
                        store::touch_lock(pool, run_id, worker_id),
                    )
                    .await
                }
            };
            match renew {
                Ok(Ok(())) => None,
                Ok(Err(_)) => Some(STOP_LOST),
                Err(_) => {
                    tracing::warn!(
                        run_id = %run_id,
                        timeout_ms = LEASE_BEAT_DB_TIMEOUT.as_millis() as u64,
                        "lease renewal timed out; skipping this heartbeat"
                    );
                    None
                }
            }
        }
        Some(status) if status == "paused" => Some(STOP_PAUSED),
        Some(status) if status == "stopped" => Some(STOP_STOPPED),
        // Terminal or missing row: this worker no longer owns the batch.
        Some(_) | None => Some(STOP_LOST),
    }
}

impl RunLease {
    pub(crate) fn start(
        pool: PgPool,
        lease_url: Option<String>,
        run_id: Uuid,
        worker_id: String,
        base: LeaseBase,
        interval: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let publish_prep = Arc::new(AtomicBool::new(true));
        let latest: Arc<Mutex<Option<FanInPrepSnapshot>>> = Arc::new(Mutex::new(None));
        let reason = Arc::new(AtomicU8::new(STOP_NONE));
        let (waker, wake_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let thread_stop = stop.clone();
        let thread_cancel = cancel.clone();
        let thread_publish = publish_prep.clone();
        let thread_latest = latest.clone();
        let thread_reason = reason.clone();
        let interval = interval.max(Duration::from_millis(250));
        let handle = std::thread::Builder::new()
            .name(format!("replay-lease-{run_id}"))
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                // The heartbeat must never perform I/O on a connection created by another
                // runtime. A tokio `TcpStream` is bound to the reactor that created it; using a
                // pooled connection from this thread delivers the readiness wakeup to the wrong
                // driver, so a *later* borrower of that connection (here: the batch persisting
                // decisions) waits forever for a response the server already sent. That is the
                // observed batch-boundary hang. The heartbeat therefore owns a dedicated
                // single-connection pool created **inside this runtime**.
                let beat_pool = match lease_url {
                    Some(url) => match rt.block_on(
                        sqlx::postgres::PgPoolOptions::new()
                            .max_connections(1)
                            .min_connections(0)
                            .acquire_timeout(LEASE_BEAT_DB_TIMEOUT)
                            .connect(&url),
                    ) {
                        Ok(dedicated) => {
                            // Server-side bound: a stuck statement errors out instead of parking
                            // the heartbeat thread forever.
                            let _ = rt.block_on(
                                sqlx::query("SET statement_timeout = 5000").execute(&dedicated),
                            );
                            dedicated
                        }
                        Err(err) => {
                            tracing::warn!(
                                run_id = %run_id,
                                error = %err,
                                "lease heartbeat could not open its dedicated connection;                                  falling back to the shared pool"
                            );
                            pool
                        }
                    },
                    None => pool,
                };
                loop {
                    match wake_rx.recv_timeout(interval) {
                        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let snapshot = thread_latest.lock().ok().and_then(|slot| slot.clone());
                    let publish = thread_publish.load(Ordering::Relaxed);
                    let outcome = rt.block_on(lease_beat(
                        &beat_pool, run_id, &worker_id, &base, snapshot, publish,
                    ));
                    if let Some(code) = outcome {
                        thread_cancel.store(true, Ordering::Relaxed);
                        thread_reason.store(code, Ordering::Relaxed);
                    }
                }
                // Tell `shutdown()` we are out; it never blocks on us indefinitely.
                let _ = done_tx.send(());
            })
            .ok();
        Self {
            stop,
            cancel,
            publish_prep,
            latest,
            reason,
            handle,
            waker: Some(waker),
            done: Some(done_rx),
        }
    }

    /// Stops publishing preparation progress (from now on only the lease is renewed).
    pub(crate) fn finish_preparation(&self) {
        self.publish_prep.store(false, Ordering::Relaxed);
        if let Ok(mut slot) = self.latest.lock() {
            *slot = None;
        }
    }

    pub(crate) fn stop_reason(&self) -> StopReason {
        match self.reason.load(Ordering::Relaxed) {
            STOP_PAUSED => StopReason::Paused,
            STOP_STOPPED => StopReason::Stopped,
            STOP_LOST => StopReason::LostLease,
            _ => StopReason::None,
        }
    }

    /// Stops the heartbeat thread and waits for it **at most** [`LEASE_SHUTDOWN_WAIT`].
    ///
    /// A batch boundary must never block on the heartbeat: while the batch still owns pool
    /// connections the thread can be parked in a DB acquire, and an unbounded `join()` there
    /// deadlocks the batch (observed as a `futex_wait` stall with an `idle in transaction`
    /// connection). If the thread does not acknowledge in time it is detached — it only owns
    /// `Arc`s plus its own runtime, checks `stop` on every beat, and exits on its own.
    fn shutdown(&mut self) {
        let started = std::time::Instant::now();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(waker) = self.waker.take() {
            let _ = waker.send(());
        }
        let mut detached = false;
        if let Some(done) = self.done.take() {
            match done.recv_timeout(LEASE_SHUTDOWN_WAIT) {
                Ok(()) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    detached = true;
                    tracing::warn!(
                        wait_ms = LEASE_SHUTDOWN_WAIT.as_millis() as u64,
                        "lease heartbeat did not stop in time; detaching the thread"
                    );
                }
            }
        }
        // Dropping a `JoinHandle` detaches instead of blocking.
        self.handle.take();
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            detached,
            "lease heartbeat stopped"
        );
    }
}

impl Drop for RunLease {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Resolve the tape metrics for a claimed run.
///
/// Default path is catalog-first: estimates come from the capture index and the
/// tape is never pre-scanned (the merge that follows reads it exactly once).
/// `GDSM_REPLAY_FULL_TAPE_SCAN=1` (or a missing catalog index) opts into a real
/// scan, which runs on a blocking thread with heartbeats and cancellation.
pub async fn resolve_tape_metrics(
    pool: &PgPool,
    run_id: Uuid,
    worker_id: &str,
    dir: &Path,
    filter: &EventFilter,
    max_events: Option<u64>,
    budget: StreamBudget,
    chunks_total: u64,
    claim_progress: &Value,
    row_locked_at: Option<chrono::DateTime<Utc>>,
    row_started_at: Option<chrono::DateTime<Utc>>,
    limits: &ReplayLimits,
    markets_total: u32,
) -> Result<TapeScanMetrics, String> {
    if let Some(metrics) = tape_metrics_from_progress(claim_progress) {
        if metrics.seconds_total > 0 || metrics.events_total > 0 {
            return Ok(metrics);
        }
    }
    let catalog = load_catalog(dir);
    let use_catalog = catalog.indexed && !replay_force_full_tape_scan();
    if use_catalog {
        let metrics = catalog_tape_metrics(&catalog, filter, chunks_total);
        let progress = build_progress(&ProgressInput {
            status: "running".into(),
            current_stage: STAGE_CATALOG.into(),
            current_operation: Some("Validated catalog metadata for selected markets".into()),
            events_total: Some(metrics.events_total),
            events_total_is_estimate: true,
            chunks_total: Some(chunks_total),
            chunks_processed: chunks_total,
            gaps: metrics.gaps_seen,
            markets_total: Some(markets_total),
            partial: true,
            memory_limit_bytes: Some(limits.memory_budget_bytes),
            worker_locked_at: row_locked_at,
            started_at: row_started_at,
            ..ProgressInput::default()
        });
        store::checkpoint_in_batch(pool, run_id, worker_id, &progress, None).await?;
        return Ok(metrics);
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<TapeScanProgress>();
    let scan_dir = dir.to_path_buf();
    let scan_filter = filter.clone();
    let scan_budget = budget.clone();
    let scan_cancel = cancel.clone();
    let scan_handle = tokio::task::spawn_blocking(move || {
        scan_tape_metrics_with_progress(
            &scan_dir,
            &scan_filter,
            max_events,
            scan_budget,
            |snap| {
                let _ = progress_tx.send(snap);
            },
            || scan_cancel.load(Ordering::Relaxed),
        )
    });

    let mut last_snap = TapeScanProgress::default();
    tokio::pin!(scan_handle);
    let metrics = loop {
        tokio::select! {
            snap = progress_rx.recv() => {
                if let Some(snap) = snap {
                    last_snap = snap.clone();
                    let progress = build_progress(&ProgressInput {
                        status: "running".into(),
                        current_stage: STAGE_TAPE_SCAN.into(),
                        current_operation: Some("Scanning historical Parquet segments".into()),
                        events_processed: snap.events_processed,
                        events_total: if snap.events_processed > 0 {
                            Some(snap.events_processed)
                        } else {
                            None
                        },
                        chunks_total: Some(snap.chunks_total),
                        chunks_processed: snap.chunks_processed,
                        partial: true,
                        markets_total: Some(markets_total),
                        memory_used_bytes: process_rss_bytes(),
                        memory_limit_bytes: Some(limits.memory_budget_bytes),
                        worker_locked_at: row_locked_at,
                        started_at: row_started_at,
                        ..ProgressInput::default()
                    });
                    let _ = store::update_running_progress(pool, run_id, worker_id, &progress).await;
                } else {
                    // progress channel closed — wait for scan task
                    let res = (&mut scan_handle).await.map_err(|e| e.to_string())??;
                    break res;
                }
            }
            _ = sleep(Duration::from_secs(2)) => {
                let _ = store::touch_lock(pool, run_id, worker_id).await;
                if run_cancelled(pool, run_id).await? {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            res = &mut scan_handle => {
                break res.map_err(|e| e.to_string())??;
            }
        }
    };

    let final_progress = build_progress(&ProgressInput {
        status: "running".into(),
        current_stage: STAGE_TAPE_SCAN.into(),
        events_total: Some(metrics.events_total),
        events_processed: metrics.events_total,
        chunks_total: Some(last_snap.chunks_total.max(chunks_total)),
        chunks_processed: last_snap.chunks_total.max(chunks_total),
        total_steps: Some(metrics.seconds_total as i64),
        gaps: metrics.gaps_seen,
        partial: false,
        markets_total: Some(markets_total),
        memory_limit_bytes: Some(limits.memory_budget_bytes),
        worker_locked_at: row_locked_at,
        started_at: row_started_at,
        ..ProgressInput::default()
    });
    store::checkpoint_in_batch(pool, run_id, worker_id, &final_progress, None).await?;
    Ok(metrics)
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
    // Fast path only: occupancy of *executing* jobs owned by other workers. Queued `ready` rows
    // are never counted (a deep queue can no longer block admission) and neither is a run this
    // worker already owns (a batch continuation). The authoritative limit is enforced atomically
    // inside `store::claim_run` (advisory lock + capacity check + claim in one transaction).
    let worker_id = std::env::var("GDSM_REPLAY_WORKER_ID")
        .unwrap_or_else(|_| format!("replay-{}", std::process::id()));
    let running =
        store::count_foreign_active_replay_jobs(pool, settings.lock_stale_secs, &worker_id).await?;
    if running >= limits.max_concurrent_jobs as i64 {
        return Ok(());
    }
    let Some(claim) = store::claim_run(
        pool,
        &worker_id,
        settings.lock_stale_secs,
        limits.max_concurrent_jobs,
    )
    .await?
    else {
        return Ok(());
    };
    let run_id = claim.id;
    let outcome = process_claim(pool, &worker_id, claim, limits).await;
    // Whatever the job built is freed by now, whether it completed, failed, was stopped
    // or was ended by the memory guard. Hand the freed pages back so the next job's guard
    // measures live memory, not the previous job's peak.
    let held = super::memory::HeapUsage::read();
    let (rss_before, rss_after) = super::memory::release_retained_memory();
    tracing::info!(
        run_id = %run_id,
        ok = outcome.is_ok(),
        rss_before_bytes = rss_before,
        rss_after_bytes = rss_after,
        heap_in_use_bytes = held.in_use_bytes,
        heap_held_free_bytes = held.free_bytes,
        memory_budget_bytes = limits.memory_budget_bytes,
        "replay job memory released"
    );
    if let Err(err) = outcome {
        if replay_batch_error_is_cancelled(&err) {
            // Leave paused/stopped rows untouched; requeue a run that we cancelled
            // for any other reason (the release is fenced on our worker id).
            let requeued = store::release_claim_to_ready(pool, run_id, &worker_id)
                .await
                .unwrap_or(false);
            let status = store::run_status_worker(pool, run_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "unknown".into());
            tracing::info!(
                run_id = %run_id,
                status = %status,
                requeued,
                error = %err,
                "replay batch stopped before execution"
            );
        } else if replay_batch_error_is_lease_lost(&err) {
            tracing::warn!(
                run_id = %run_id,
                error = %err,
                "replay batch lost its lease; leaving the run to the new owner"
            );
        } else {
            tracing::warn!(error = %err, run_id = %run_id, "gdsm replay batch failed");
            handle_batch_failure(pool, run_id, &worker_id, &err).await;
        }
    }
    Ok(())
}

/// Worker-side cancellation (stop/pause during scan or preparation).
pub(crate) fn replay_batch_error_is_cancelled(err: &str) -> bool {
    err.contains("cancelled")
}

/// The lease was taken over by another worker (or the row changed underneath us).
pub(crate) fn replay_batch_error_is_lease_lost(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("not owned by worker") || lower.contains("lost") && lower.contains("lease")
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
    // "Check data integrity" is an explicit, archive-wide operation. It runs in its own
    // task so a long HDD scan never delays a replay tick.
    let integrity_pool = pool.clone();
    let integrity_task = tokio::spawn(async move {
        crate::historical_data::integrity::run_integrity_worker_loop(
            integrity_pool,
            Duration::from_secs(5),
        )
        .await
    });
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
    integrity_task.abort();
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
        // Keep the last known counters so the UI can show where the run died.
        let progress = failed_progress(pool, run_id, json!({ "failed_batch": true }), err).await;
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

/// Terminal progress snapshot that preserves the previous counters and records why
/// the run failed (instead of replacing progress with a bare flag object).
async fn failed_progress(pool: &PgPool, run_id: Uuid, extra: Value, err: &str) -> Value {
    let mut progress = store::get_run_worker(pool, run_id)
        .await
        .ok()
        .flatten()
        .map(|row| row.progress)
        .unwrap_or_else(|| json!({}));
    if !progress.is_object() {
        progress = json!({});
    }
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("status".into(), json!("failed"));
        obj.insert("current_stage".into(), json!(STAGE_FAILED_PROGRESS));
        obj.insert("current_operation".into(), json!(err));
        obj.insert("error".into(), json!(err));
        obj.insert("last_progress_at".into(), json!(Utc::now().to_rfc3339()));
        if let Some(extra_obj) = extra.as_object() {
            for (key, value) in extra_obj {
                obj.insert(key.clone(), value.clone());
            }
        }
    }
    progress
}

/// Progress stage used when a run ends in failure.
pub(crate) const STAGE_FAILED_PROGRESS: &str = "failed";

pub(crate) fn replay_batch_error_is_transient(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("too many connections")
        || lower.contains("pool timed out")
        || lower.contains("pool closed")
}

fn replay_store_is_read_only(err: &str) -> bool {
    std::env::var("CLOB_CAPTURE_CATALOG_READ_ONLY")
        .ok()
        .as_deref()
        == Some("1")
        || err.contains("Read-only file system")
        || err.contains("os error 30")
}

async fn finish_v2_replay(
    pool: &PgPool,
    worker_id: &str,
    run_id: Uuid,
    row_locked_at: Option<chrono::DateTime<Utc>>,
    started_at: Option<chrono::DateTime<Utc>>,
    cfg: &ReplayConfig,
    spec: &RunSpec,
    limits: &ReplayLimits,
) -> Result<(), String> {
    let root = crate::historical_backtest::v2_root(&cfg.sources).ok_or_else(|| {
        "no Capture V2 store: set CLOB_CAPTURE_DATA_DIR or select V2_ONLY:/absolute/path"
            .to_string()
    })?;
    // The guard stops V2 retention from deleting sealed parts while this replay reads
    // them. Production mounts the store read-only into this worker
    // (`CLOB_CAPTURE_CATALOG_READ_ONLY=1`), so the guard cannot be written there; the
    // replay then proceeds, and a part removed mid-run fails the run instead of being
    // skipped.
    let retention_hold = match capture_v2::service::ReplayGuard::acquire(&root) {
        Ok(guard) => Some(guard),
        Err(err) if replay_store_is_read_only(&err) => {
            tracing::warn!(
                run_id = %run_id,
                root = %root.display(),
                "capture v2 store is read-only here; replay runs without a retention guard"
            );
            None
        }
        Err(err) => return Err(err),
    };
    // Keep the claim fresh while the replay runs so no other worker reclaims it, and
    // learn about a user stop or a lost lease before the result is written.
    let mut lease = RunLease::start(
        pool.clone(),
        std::env::var("WORKER_DATABASE_URL").ok(),
        run_id,
        worker_id.to_string(),
        LeaseBase {
            metrics: TapeScanMetrics::default(),
            total_steps: 0,
            completed_steps: 0,
            memory_limit_bytes: limits.memory_budget_bytes,
            disk_limit_bytes: limits.max_merge_temp_disk_bytes,
            locked_at: row_locked_at,
            started_at,
        },
        Duration::from_secs(2),
    );
    lease.finish_preparation();
    // The replay is CPU-bound: run it off the async runtime so the worker's other
    // tasks (integrity loop, health) keep running.
    let (blocking_root, blocking_spec, blocking_limits) =
        (root.clone(), spec.clone(), limits.clone());
    let (from_ms, to_ms) = (cfg.from_ms, cfg.to_ms);
    let replay = tokio::task::spawn_blocking(move || {
        crate::historical_backtest::run_gdsm_v2_with_limits(
            &blocking_root,
            &blocking_spec,
            from_ms,
            to_ms,
            &blocking_limits,
            // The decision audit goes to a temporary file, not the heap: its size grows
            // with the window and would otherwise decide the job's peak memory.
            crate::historical_backtest::AuditStore::Disk,
        )
    })
    .await
    .map_err(|err| format!("V2 replay task failed: {err}"))?;
    // The heartbeat keeps running while the result is persisted below, so a large decision
    // write cannot let the lease go stale; every early return drops (and stops) it.
    let stop = lease.stop_reason();
    match stop {
        StopReason::None => {}
        StopReason::LostLease => return Err(store::LEASE_LOST_ERROR.into()),
        // A user pause or stop wins over the finished result; the run row already says so.
        StopReason::Paused | StopReason::Stopped => return Ok(()),
    }
    let replay = replay?;
    let mut report = serde_json::to_value(&replay.output.report).unwrap_or(json!({}));
    if let Some(obj) = report.as_object_mut() {
        obj.insert("source".into(), json!("capture_v2"));
        obj.insert("events_loaded".into(), json!(replay.events_loaded));
        obj.insert("seals_read".into(), json!(replay.seals_read));
        obj.insert("root".into(), json!(root.display().to_string()));
        obj.insert("retention_guard".into(), json!(retention_hold.is_some()));
        obj.insert(
            "initialization_summary".into(),
            replay.output.report.initialization.summary(),
        );
        obj.insert(
            "memory".into(),
            json!({
                "peak_arrow_batch_bytes": replay.peak_arrow_batch_bytes,
                "peak_stream_buffer_bytes": replay.peak_stream_buffer_bytes,
                "peak_accounted_job_bytes": replay.peak_accounted_job_bytes,
                "rss_at_result_bytes": process_rss_bytes(),
                "budget_bytes": limits.memory_budget_bytes,
            }),
        );
    }
    let events = replay.events_loaded as u64;
    let mut progress = build_progress(&ProgressInput {
        status: "completed".into(),
        current_stage: STAGE_FINALIZE.into(),
        current_operation: Some("GDSM replay from capture_v2".into()),
        events_total: Some(events),
        events_processed: events,
        completed_steps: replay.output.report.next_step as i64,
        started_at,
        ..ProgressInput::default()
    });
    if let Some(obj) = progress.as_object_mut() {
        obj.insert(
            "initialization".into(),
            replay.output.report.initialization.summary(),
        );
        obj.insert(
            "decisions_evaluated".into(),
            json!(replay.audit_spool.as_ref().map_or(0, |spool| spool.decisions())),
        );
        obj.insert(
            "decision_steps".into(),
            json!(replay.audit_spool.as_ref().map_or(0, |spool| spool.steps())),
        );
        obj.insert(
            "orders_generated".into(),
            json!(replay.output.report.orders),
        );
        obj.insert("orders_filled".into(), json!(replay.output.report.fills));
        obj.insert(
            "merges_performed".into(),
            json!(replay.output.report.merges),
        );
    }
    // Decisions are keyed by (run_id, decision_id) and inserted ON CONFLICT DO NOTHING,
    // so a worker that dies after this point and replays the run again does not
    // duplicate them.
    if let Some(spool) = replay.audit_spool.as_ref() {
        persist_decisions(pool, run_id, spool.read()?, limits).await?;
    }
    let journal_rows: Vec<(i64, i64, Value)> = replay
        .records
        .iter()
        .enumerate()
        .map(|(step, record)| {
            (
                step as i64,
                record.ts,
                serde_json::to_value(record).unwrap_or(json!({})),
            )
        })
        .collect();
    store::finish_run_with_journal(
        pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some(replay.output.report.fingerprint.as_str()),
        Some(&journal_rows),
    )
    .await?;
    lease.shutdown();
    if let Err(err) = finalize_analytics(pool, run_id, &replay.output.report, &progress).await {
        tracing::warn!(run_id = %run_id, error = %err, "replay analytics finalization skipped");
    }
    Ok(())
}

/// Decisions read per page while building the finalization analytics. The documents are
/// built from every persisted decision, streamed page by page so the payloads are never
/// all in memory at once.
const ANALYTICS_PAGE_ROWS: i64 = 1_000;

async fn finalize_analytics(
    pool: &PgPool,
    run_id: Uuid,
    report: &crate::historical_backtest::HistoricalReport,
    progress: &Value,
) -> Result<(), String> {
    let mut summary = crate::historical_replay::analytics::SummaryBuilder::new();
    let mut analytics = crate::historical_replay::report::AnalyticsBuilder::new();
    let mut after_step = i64::MIN;
    let mut after_id = String::new();
    loop {
        let page = store::list_decisions_page_worker(
            pool,
            run_id,
            after_step,
            &after_id,
            ANALYTICS_PAGE_ROWS,
        )
        .await?;
        let Some((last_step, last_id, _, _, _)) = page.last() else {
            break;
        };
        (after_step, after_id) = (*last_step, last_id.clone());
        for (_, decision_id, action, historical_ts, payload) in &page {
            summary.push(action, payload);
            analytics.push(decision_id, action, *historical_ts, payload);
        }
    }
    let summary_doc = summary.finish();
    store::set_audit_summary(pool, run_id, &summary_doc).await?;
    let analytics_doc = analytics.finish(report, progress, &summary_doc);
    store::set_analytics_report(pool, run_id, &analytics_doc).await
}

async fn persist_decisions(
    pool: &PgPool,
    run_id: Uuid,
    envelopes: impl Iterator<Item = Result<crate::historical_backtest::StepAuditEnvelope, String>>,
    limits: &ReplayLimits,
) -> Result<(), String> {
    // Keep one transactional decision write, but hold only one step's decisions at a
    // time: the envelopes are read back from the replay's audit spool as they are bound.
    let rows = envelopes.flat_map(|envelope| {
        let step = envelope.and_then(|envelope| {
            limits.process_memory_ok()?;
            let triggers =
                serde_json::to_value(&envelope.triggers).map_err(|err| err.to_string())?;
            envelope
                .decisions
                .iter()
                .map(|decision| {
                    let decision_id = format!(
                        "{}:{}:{}",
                        envelope.step_index, decision.seq, decision.action
                    );
                    let mut payload =
                        serde_json::to_value(decision).map_err(|err| err.to_string())?;
                    if let Value::Object(ref mut map) = payload {
                        map.insert("triggers".into(), triggers.clone());
                        map.insert("processing_ts".into(), json!(Utc::now().to_rfc3339()));
                        map.insert(
                            "algorithm".into(),
                            json!(crate::historical_backtest::STRATEGY_VERSION),
                        );
                        map.insert("audit_version".into(), json!(crate::gdsm::AUDIT_VERSION));
                    }
                    Ok((
                        decision_id,
                        envelope.step_index,
                        envelope.historical_ts,
                        decision.condition_id.clone(),
                        decision.action.clone(),
                        payload,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()
        });
        match step {
            Ok(rows) => rows.into_iter().map(Ok).collect::<Vec<_>>(),
            Err(err) => vec![Err(err)],
        }
    });
    store::append_decision_rows(pool, run_id, rows).await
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
        let elapsed = Utc::now()
            .signed_duration_since(started)
            .num_seconds()
            .max(0) as u64;
        if elapsed > limits.max_wall_clock_secs {
            let message = format!("replay exceeded wall-clock limit ({elapsed}s)");
            let progress = failed_progress(
                pool,
                run_id,
                json!({ "timeout": true, "elapsed_secs": elapsed }),
                &message,
            )
            .await;
            store::finish_run(
                pool,
                run_id,
                worker_id,
                "failed",
                &progress,
                None,
                Some(&message),
                None,
            )
            .await?;
            return Ok(());
        }
    }
    limits.process_memory_ok()?;
    let claiming = build_progress(&ProgressInput {
        status: "running".into(),
        current_stage: STAGE_CLAIMING.into(),
        current_operation: Some("Worker claimed replay job".into()),
        worker_locked_at: row.locked_at,
        started_at: row.started_at,
        ..ProgressInput::default()
    });
    store::checkpoint_in_batch(pool, run_id, worker_id, &claiming, claim.resume.as_ref()).await?;
    let (replay_cfg, spec, _filter) = parse_config(&claim.config)?;
    // Capture V2 is the only replay source: `classify` refuses a V1 `l2_capture` tape
    // and there is no V1 batch path to fall back to.
    let crate::historical_backtest::ReplaySource::V2Only =
        crate::historical_backtest::classify(&replay_cfg.sources)?;
    finish_v2_replay(
        pool,
        worker_id,
        run_id,
        row.locked_at,
        row.started_at,
        &replay_cfg,
        &spec,
        limits,
    )
    .await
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
    let elapsed_seconds =
        started_at.map(|start| Utc::now().signed_duration_since(start).num_seconds().max(0) as u64);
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
        ..ProgressInput::default()
    }
}

#[cfg(test)]
mod tests {
    use super::replay_batch_error_is_transient;

    #[test]
    fn capture_dir_errors_are_terminal() {
        assert!(!replay_batch_error_is_transient(
            "CLOB_CAPTURE_DATA_DIR is required"
        ));
        assert!(!replay_batch_error_is_transient(
            "capture data directory is unavailable"
        ));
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

    /// Regression for the batch-boundary hang (`futex_wait`, `idle in transaction`).
    ///
    /// The heartbeat thread is made to park inside a DB acquire: the listener accepts the TCP
    /// connection and never answers, so `pool.acquire()` blocks exactly like the observed
    /// deadlock — a heartbeat waiting for a connection while the batch task is inside
    /// `drop`. Shutting the lease down must be **bounded**; the previous implementation
    /// joined the thread unconditionally and deadlocked the batch forever.
    #[test]
    fn lease_shutdown_does_not_block_when_heartbeat_is_stuck_in_db() {
        use super::{LeaseBase, RunLease, LEASE_SHUTDOWN_WAIT};
        use crate::historical_backtest::TapeScanMetrics;
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind silent listener");
        let port = listener.local_addr().expect("local addr").port();
        let url = format!("postgres://user:pass@127.0.0.1:{port}/pommarket");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let pool = rt.block_on(async {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .min_connections(0)
                .acquire_timeout(Duration::from_secs(60))
                .connect_lazy(&url)
                .expect("lazy pool")
        });

        let base = LeaseBase {
            metrics: TapeScanMetrics::default(),
            total_steps: 1,
            completed_steps: 0,
            memory_limit_bytes: 1 << 20,
            disk_limit_bytes: 1 << 20,
            locked_at: None,
            started_at: None,
        };
        let lease = RunLease::start(
            pool,
            None,
            uuid::Uuid::new_v4(),
            "worker-lock".into(),
            base,
            Duration::from_millis(50),
        );
        // Give the heartbeat thread time to enter the blocked DB call.
        std::thread::sleep(Duration::from_millis(400));

        let started = Instant::now();
        drop(lease);
        let elapsed = started.elapsed();
        assert!(
            elapsed < LEASE_SHUTDOWN_WAIT + Duration::from_secs(2),
            "lease shutdown must be bounded, took {elapsed:?}"
        );
        // Closing the socket lets the leaked heartbeat observe `stop` and exit.
        drop(listener);
    }

    /// A single heartbeat beat is bounded: an unreachable database is a *skipped* beat, never
    /// a heartbeat thread parked forever, and never a false "lease lost".
    #[tokio::test]
    async fn lease_beat_is_bounded_when_db_is_unreachable() {
        use super::{lease_beat, LeaseBase, LEASE_BEAT_DB_TIMEOUT};
        use crate::historical_backtest::TapeScanMetrics;
        use std::time::Duration;

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .connect_lazy("postgres://user:pass@127.0.0.1:1/pommarket")
            .expect("lazy pool");
        let base = LeaseBase {
            metrics: TapeScanMetrics::default(),
            total_steps: 1,
            completed_steps: 0,
            memory_limit_bytes: 1 << 20,
            disk_limit_bytes: 1 << 20,
            locked_at: None,
            started_at: None,
        };
        let outcome = tokio::time::timeout(
            LEASE_BEAT_DB_TIMEOUT + Duration::from_secs(3),
            lease_beat(&pool, uuid::Uuid::new_v4(), "worker-x", &base, None, true),
        )
        .await
        .expect("a beat must never block indefinitely");
        assert_eq!(
            outcome, None,
            "an unreachable DB skips the beat instead of cancelling the batch"
        );
    }
}
