//! Historical GDSM replay execution (dedicated worker process only).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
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
    list_sorted_parquet_paths_for_filter, load_catalog, run_gdsm_streaming,
    scan_tape_metrics_with_progress, tape_fingerprint, Catalog, CatalogValidation, EventFilter,
    FallibleMerge, FanInPrepListener, HistoricalReport, MarketSpec, MergedReplayEvents,
    ReplayIntegrityMode, Resume, RunSpec, StepAuditEnvelope, StreamBudget, TapeScanMetrics,
    TapeScanProgress, REPLAY_PREP_CANCELLED,
};
use crate::historical_replay::limits::ReplayLimits;
use crate::historical_replay::progress::{
    build_progress, estimate_eta_seconds, merge_stored_progress, process_rss_bytes, ProgressInput,
    STAGE_CATALOG, STAGE_CHUNK_LOAD, STAGE_CLAIMING, STAGE_ENGINE_INIT, STAGE_FINALIZE, STAGE_GDSM,
    STAGE_HISTORICAL, STAGE_PREP, STAGE_TAPE_SCAN,
};
use crate::historical_replay::store::{self, WorkerClaim};
use crate::historical_replay::BATCH_STEPS_DEFAULT;
use crate::historical_replay::{
    append_decisions, set_analytics_report, set_audit_summary, AnalyticsBuilder, SummaryBuilder,
};

/// A replay batch phase slower than this is logged at `warn` with pool occupancy, which
/// separates a genuinely slow batch from connection-pool starvation / DB contention.
const SLOW_PHASE_WARN: Duration = Duration::from_secs(30);

/// Per-phase timing plus connection-pool occupancy for one replay batch.
///
/// Emitted as structured fields so an operator can tell these apart at a batch boundary:
/// a slow batch (`phase=engine_batch, elapsed_ms` high, `pool_idle` normal), DB contention
/// (`pool_idle=0` while a phase stalls), pool starvation (`pool_size` reached, `pool_idle=0`),
/// and a blocked synchronization (`lease heartbeat … did not stop in time` warning).
/// Never includes connection strings, credentials or DSNs.
struct PhaseTimer {
    run_id: Uuid,
    phase: &'static str,
    started: std::time::Instant,
}

impl PhaseTimer {
    fn start(run_id: Uuid, phase: &'static str) -> Self {
        Self {
            run_id,
            phase,
            started: std::time::Instant::now(),
        }
    }

    /// Records the phase result. `rows` is the number of records the phase persisted.
    fn finish(self, pool: &PgPool, rows: usize) {
        let elapsed = self.started.elapsed();
        let elapsed_ms = elapsed.as_millis() as u64;
        let pool_size = pool.size() as u32;
        let pool_idle = pool.num_idle() as u32;
        if elapsed >= SLOW_PHASE_WARN {
            tracing::warn!(
                run_id = %self.run_id,
                phase = self.phase,
                elapsed_ms,
                rows,
                pool_size,
                pool_idle,
                "replay phase is slow (DB contention or pool starvation?)"
            );
        } else {
            tracing::debug!(
                run_id = %self.run_id,
                phase = self.phase,
                elapsed_ms,
                rows,
                pool_size,
                pool_idle,
                "replay phase"
            );
        }
    }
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

    /// Records a preparation snapshot for the next heartbeat to persist.
    pub(crate) fn record_prep_snapshot(&self, snap: FanInPrepSnapshot) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(snap);
        }
    }

    /// Shared slot the preparation listener writes into (`'static`, no borrow of the lease).
    pub(crate) fn snapshot_sink(&self) -> Arc<Mutex<Option<FanInPrepSnapshot>>> {
        self.latest.clone()
    }

    /// Stops publishing preparation progress (from now on only the lease is renewed).
    pub(crate) fn finish_preparation(&self) {
        self.publish_prep.store(false, Ordering::Relaxed);
        if let Ok(mut slot) = self.latest.lock() {
            *slot = None;
        }
    }

    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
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

/// Run the replay-scoped catalog validation on a blocking thread.
///
/// The heartbeat and the stop request are handled by this async loop (2 s cadence,
/// exactly like the tape scan), so a slow HDD cannot let the lease expire while the
/// worker is still validating: `locked_at` is refreshed and real counters are published
/// while the blocking task reads Parquet footers.
#[allow(clippy::too_many_arguments)]
async fn validate_catalog_scope(
    pool: &PgPool,
    run_id: Uuid,
    worker_id: &str,
    dir: &Path,
    catalog: &Catalog,
    filter: &EventFilter,
    markets: &[MarketSpec],
    claim_progress: &Value,
    locked_at: Option<chrono::DateTime<Utc>>,
    started_at: Option<chrono::DateTime<Utc>>,
    limits: &ReplayLimits,
    markets_total: u32,
    check_parquet_headers: bool,
) -> Result<CatalogValidation, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<(u64, u64)>();
    let task_dir = dir.to_path_buf();
    let task_catalog = catalog.clone();
    let task_filter = filter.clone();
    let task_markets = markets.to_vec();
    let task_cancel = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let sender = progress_tx;
        crate::historical_backtest::validate_for_replay_with_progress(
            &task_dir,
            &task_catalog,
            &task_filter,
            &task_markets,
            &|checked, total| {
                let _ = sender.send((checked, total));
            },
            &|| task_cancel.load(Ordering::Relaxed),
            check_parquet_headers,
        )
    });
    tokio::pin!(handle);
    let mut last = (0u64, 0u64);
    loop {
        tokio::select! {
            snap = progress_rx.recv() => {
                if let Some((checked, total)) = snap {
                    last = (checked, total);
                    let progress = catalog_stage_progress(checked, total, claim_progress, locked_at, started_at, limits, markets_total);
                    let _ = store::update_running_progress(pool, run_id, worker_id, &progress).await;
                } else {
                    return (&mut handle).await.map_err(|err| err.to_string());
                }
            }
            _ = sleep(Duration::from_secs(2)) => {
                let _ = store::touch_lock(pool, run_id, worker_id).await;
                let progress = catalog_stage_progress(last.0, last.1, claim_progress, locked_at, started_at, limits, markets_total);
                let _ = store::update_running_progress(pool, run_id, worker_id, &progress).await;
                if run_cancelled(pool, run_id).await? {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            res = &mut handle => {
                return res.map_err(|err| err.to_string());
            }
        }
    }
}

/// Progress for the catalog stage: real file counters, an explicitly estimated event
/// total, and the heartbeat timestamp the UI shows.
fn catalog_stage_progress(
    checked: u64,
    total: u64,
    claim_progress: &Value,
    locked_at: Option<chrono::DateTime<Utc>>,
    started_at: Option<chrono::DateTime<Utc>>,
    limits: &ReplayLimits,
    markets_total: u32,
) -> Value {
    let input = ProgressInput {
        status: "running".into(),
        current_stage: STAGE_CATALOG.into(),
        current_operation: Some(format!(
            "Validating catalog scope: {checked}/{total} segment(s)"
        )),
        chunks_total: Some(total.max(checked)),
        chunks_processed: checked,
        markets_total: Some(markets_total),
        partial: true,
        memory_used_bytes: process_rss_bytes(),
        memory_limit_bytes: Some(limits.memory_budget_bytes),
        worker_locked_at: locked_at,
        started_at,
        last_progress_at: Some(Utc::now()),
        ..ProgressInput::default()
    };
    merge_stored_progress(claim_progress, build_progress(&input))
}

/// Apply stored integrity verdicts to the segments this replay selected.
///
/// Replay never hashes here: it compares the stored per-file verdict with the size/mtime
/// the catalog validation just observed. `corrupt`, `unreadable` and `changed_since_seal`
/// block the run; anything without a matching verdict is simply *not verified* and the
/// replay proceeds, because a full integrity check is not a prerequisite for replay.
async fn integrity_gate_for_scope(
    pool: &PgPool,
    catalog: &Catalog,
    validation: &CatalogValidation,
) -> Result<crate::historical_data::integrity::ScopedIntegrityGate, String> {
    let paths: Vec<String> = validation
        .scoped_meta
        .iter()
        .map(|meta| meta.path.clone())
        .collect();
    let states = crate::historical_data::integrity::scoped_file_states(pool, &paths).await?;
    if !states.archive_ever_checked {
        return Ok(crate::historical_data::integrity::ScopedIntegrityGate::not_checked());
    }
    let mut gate = crate::historical_data::integrity::evaluate_scoped_files(
        &validation.scoped_meta,
        &states.files,
    );
    if !gate.passes() {
        let mut market_by_path: HashMap<String, String> = HashMap::new();
        for meta in &validation.scoped_meta {
            if let Some(segment) = catalog.segments.get(&meta.path) {
                if let Some(contribution) = segment.contributions.first() {
                    market_by_path
                        .entry(meta.path.clone())
                        .or_insert_with(|| contribution.condition_id.clone());
                }
            }
        }
        gate.annotate_markets(&market_by_path);
    }
    Ok(gate)
}

/// Publish the catalog-validation result before preparation starts.
#[allow(clippy::too_many_arguments)]
async fn record_catalog_validation(
    pool: &PgPool,
    run_id: Uuid,
    worker_id: &str,
    validation: &CatalogValidation,
    metrics: &TapeScanMetrics,
    claim: &WorkerClaim,
    locked_at: Option<chrono::DateTime<Utc>>,
    started_at: Option<chrono::DateTime<Utc>>,
    memory_limit_bytes: u64,
    integrity: &crate::historical_data::integrity::ScopedIntegrityGate,
) -> Result<(), String> {
    let input = ProgressInput {
        status: "running".into(),
        current_stage: STAGE_CATALOG.into(),
        current_operation: Some(format!(
            "Validated {} segment(s) ({} bytes) for {} market(s) in {} ms",
            validation.checked_files,
            validation.scoped_bytes,
            validation.markets_present,
            validation.elapsed_ms
        )),
        events_total: Some(metrics.events_total),
        events_total_is_estimate: true,
        chunks_total: Some(metrics.chunks_total.max(validation.scoped_files)),
        chunks_processed: validation.checked_files,
        gaps: metrics.gaps_seen,
        markets_total: Some(validation.markets_requested as u32),
        markets_completed: Some(validation.markets_present as u32),
        integrity_verified_files: Some(integrity.verified),
        integrity_unverified_files: Some(integrity.unverified),
        integrity_archive_checked: Some(!integrity.never_checked),
        partial: true,
        memory_used_bytes: process_rss_bytes(),
        memory_limit_bytes: Some(memory_limit_bytes),
        worker_locked_at: locked_at,
        started_at,
        last_progress_at: Some(Utc::now()),
        ..ProgressInput::default()
    };
    let progress = merge_stored_progress(&claim.progress, build_progress(&input));
    store::checkpoint_in_batch(pool, run_id, worker_id, &progress, claim.resume.as_ref()).await?;
    if validation.warning_count() > 0 {
        tracing::warn!(
            run_id = %run_id,
            warnings = validation.warning_count(),
            "catalog validation finished with warnings"
        );
    }
    Ok(())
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
    if let Err(err) = process_claim(pool, &worker_id, claim, limits).await {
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

async fn finish_v2_replay(
    pool: &PgPool,
    worker_id: &str,
    run_id: Uuid,
    started_at: Option<chrono::DateTime<Utc>>,
    cfg: &ReplayConfig,
    spec: &RunSpec,
) -> Result<(), String> {
    let root = crate::historical_backtest::v2_root(&cfg.sources).ok_or_else(|| {
        "V2 replay needs a capture root written as V2_ONLY:/absolute/path".to_string()
    })?;
    let _retention_hold = capture_v2::service::ReplayGuard::acquire(&root)?;
    let replay = crate::historical_backtest::run_gdsm_v2(&root, spec, cfg.from_ms, cfg.to_ms)?;
    let mut report = serde_json::to_value(&replay.output.report).unwrap_or(json!({}));
    if let Some(obj) = report.as_object_mut() {
        obj.insert("source".into(), json!("capture_v2"));
        obj.insert("events_loaded".into(), json!(replay.events_loaded));
        obj.insert("seals_read".into(), json!(replay.seals_read));
        obj.insert("root".into(), json!(root.display().to_string()));
    }
    let events = replay.events_loaded as u64;
    let progress = build_progress(&ProgressInput {
        status: "completed".into(),
        current_stage: STAGE_FINALIZE.into(),
        current_operation: Some("GDSM replay from capture_v2".into()),
        events_total: Some(events),
        events_processed: events,
        completed_steps: replay.output.report.next_step as i64,
        started_at,
        ..ProgressInput::default()
    });
    store::finish_run(
        pool,
        run_id,
        worker_id,
        "completed",
        &progress,
        Some(&report),
        None,
        Some(replay.output.report.fingerprint.as_str()),
    )
    .await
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
    limits.memory_ok()?;
    let claiming = build_progress(&ProgressInput {
        status: "running".into(),
        current_stage: STAGE_CLAIMING.into(),
        current_operation: Some("Worker claimed replay job".into()),
        worker_locked_at: row.locked_at,
        started_at: row.started_at,
        ..ProgressInput::default()
    });
    store::checkpoint_in_batch(pool, run_id, worker_id, &claiming, claim.resume.as_ref()).await?;
    let (replay_cfg, mut spec, filter) = parse_config(&claim.config)?;
    if crate::historical_backtest::classify(&replay_cfg.sources)?
        == crate::historical_backtest::ReplaySource::V2Only
    {
        return finish_v2_replay(
            pool,
            worker_id,
            run_id,
            row.started_at,
            &replay_cfg,
            &spec,
        )
        .await;
    }
    let markets_total = replay_cfg.markets.len() as u32;
    let batch = replay_cfg
        .batch_steps
        .unwrap_or(BATCH_STEPS_DEFAULT)
        .min(limits.max_batch_steps);
    let dir = capture_dir()?;
    let catalog = load_catalog(&dir);
    let estimate = estimate_events_for(&catalog, &filter);
    if estimate > limits.max_events_per_job as u64 {
        return Err(format!(
            "replay catalog estimate {estimate} events exceeds limit {}",
            limits.max_events_per_job
        ));
    }
    let max_events = Some(limits.max_events_per_job as u64);
    let budget = StreamBudget::from_limits(limits);
    limits.memory_ok()?;

    // Stage 1 — Catalog validation. Replay-scoped: only the selected markets/window.
    // No hashing and no full-tree scan (see `historical_backtest::catalog_validation`).
    let indexed = catalog.indexed && !catalog.segments.is_empty();
    // A resumed batch re-checks the scope (mount, index, markets, files) but does not
    // re-open every Parquet header again on each tick.
    let resuming = claim
        .resume
        .as_ref()
        .and_then(|value| value.get("next_step"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
        > 0;
    let validated = if indexed {
        let validation = validate_catalog_scope(
            pool,
            run_id,
            worker_id,
            &dir,
            &catalog,
            &filter,
            &spec.markets,
            &claim.progress,
            row.locked_at,
            row.started_at,
            limits,
            markets_total,
            !resuming,
        )
        .await?;
        if !validation.ready {
            return Err(format!(
                "catalog validation failed: {}",
                validation.failure_summary()
            ));
        }
        Some(validation)
    } else {
        None
    };
    // Stage 1b — known-integrity gate. Stored verdicts only: no hashing, no file reads,
    // and no requirement that a full integrity check has ever run.
    let integrity_gate = match &validated {
        Some(validation) => integrity_gate_for_scope(pool, &catalog, validation).await?,
        None => crate::historical_data::integrity::ScopedIntegrityGate::not_checked(),
    };
    if !integrity_gate.passes() {
        return Err(integrity_gate.failure());
    }
    if !integrity_gate.never_checked && integrity_gate.unverified > 0 {
        tracing::info!(
            run_id = %run_id,
            verified = integrity_gate.verified,
            unverified = integrity_gate.unverified,
            "replay scope includes segments not verified by the last integrity check"
        );
    }
    let scoped_paths = match &validated {
        Some(validation) => validation.paths.clone(),
        // No index: legacy path (opt-in walk + measured tape scan).
        None => list_sorted_parquet_paths_for_filter(&dir, &filter)?,
    };
    let tape_path_count = scoped_paths.len();
    if tape_path_count <= budget.max_merge_fan_in {
        budget.check_segment_open(tape_path_count)?;
    } else {
        budget.check_active_readers(budget.max_merge_fan_in)?;
    }
    let metrics = match &validated {
        Some(validation) if !replay_force_full_tape_scan() => {
            match tape_metrics_from_progress(&claim.progress) {
                Some(metrics) if metrics.seconds_total > 0 || metrics.events_total > 0 => metrics,
                _ => {
                    let metrics = TapeScanMetrics {
                        events_total: estimate,
                        seconds_total: 0,
                        chunks_total: validation.scoped_files,
                        gaps_seen: estimate_catalog_gaps_for(&catalog, &filter),
                    };
                    record_catalog_validation(
                        pool,
                        run_id,
                        worker_id,
                        validation,
                        &metrics,
                        &claim,
                        row.locked_at,
                        row.started_at,
                        limits.memory_budget_bytes,
                        &integrity_gate,
                    )
                    .await?;
                    metrics
                }
            }
        }
        _ => {
            resolve_tape_metrics(
                pool,
                run_id,
                worker_id,
                &dir,
                &filter,
                max_events,
                budget.clone(),
                tape_path_count as u64,
                &claim.progress,
                row.locked_at,
                row.started_at,
                limits,
                markets_total,
            )
            .await?
        }
    };
    if spec.integrity_mode == ReplayIntegrityMode::Strict && metrics.gaps_seen > 0 {
        return Err(format!(
            "strict replay blocked: {} gap row(s) in selected range",
            metrics.gaps_seen
        ));
    }
    let total_steps = metrics.seconds_total as i64;
    let events_total_is_estimate = metrics.seconds_total == 0;
    let mut resume: Option<Resume> = claim
        .resume
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let start_step = resume
        .as_ref()
        .map(|item| item.next_step as i64)
        .unwrap_or(0);
    spec.max_steps = Some(batch);
    let tape_fp = tape_fingerprint(&scoped_paths, &filter);
    let stream_cursor: Option<crate::historical_backtest::TapeCursor> = resume
        .as_ref()
        .and_then(|item| item.tape_cursor.clone())
        .filter(|cursor| cursor.tape_fingerprint == tape_fp);
    // Keep the engine's view of the stream honest: a cursor that no longer matches the
    // tape means the merged stream starts at the beginning, so the resume must not claim
    // it is already positioned at the checkpoint.
    if stream_cursor.is_none() {
        if let Some(item) = resume.as_mut() {
            item.tape_cursor = None;
        }
    }
    if resume.as_ref().is_some_and(|item| item.next_step > 0)
        && stream_cursor.is_none()
        && resume
            .as_ref()
            .and_then(|item| item.replay_snapshot.as_ref())
            .is_none()
    {
        return Err("resume requires tape cursor and replay snapshot for streaming worker".into());
    }
    let lease = RunLease::start(
        pool.clone(),
        std::env::var("WORKER_DATABASE_URL").ok(),
        run_id,
        worker_id.to_string(),
        LeaseBase {
            metrics: metrics.clone(),
            total_steps,
            completed_steps: start_step,
            memory_limit_bytes: limits.memory_budget_bytes,
            disk_limit_bytes: limits.max_merge_temp_disk_bytes,
            locked_at: row.locked_at,
            started_at: row.started_at,
        },
        Duration::from_secs(2),
    );
    let prep_progress = build_progress(&progress_shell(
        row.started_at,
        &metrics,
        tape_path_count as u64,
        total_steps,
        start_step,
        STAGE_PREP,
        limits.memory_budget_bytes,
        row.locked_at,
        events_total_is_estimate,
        markets_total,
    ));
    store::checkpoint_in_batch(
        pool,
        run_id,
        worker_id,
        &merge_stored_progress(&claim.progress, prep_progress),
        claim.resume.as_ref(),
    )
    .await?;
    let fan_in_needed = tape_path_count > budget.max_merge_fan_in;
    // Preparation (parquet opens + fan-in rewrite) is CPU bound. The lease thread
    // keeps `locked_at` fresh and publishes the latest preparation snapshot, so a
    // long merge is neither falsely stalled nor stolen by another worker.
    let opened = {
        let sink = lease.snapshot_sink();
        let mut fan_in_listener: Option<FanInPrepListener> = fan_in_needed.then(|| {
            Box::new(move |snap: FanInPrepSnapshot| {
                if let Ok(mut slot) = sink.lock() {
                    *slot = Some(snap);
                }
            }) as FanInPrepListener
        });
        let cancel_flag = lease.cancel_flag();
        let cancel = move || cancel_flag.load(Ordering::Relaxed);
        MergedReplayEvents::open_with_cursor_prep_cancel(
            &dir,
            &filter,
            max_events,
            budget.clone(),
            stream_cursor.as_ref(),
            limits.max_merge_temp_disk_bytes,
            &mut fan_in_listener,
            &cancel,
        )
    };
    lease.finish_preparation();
    let mut merge = match opened {
        Ok(merge) => merge,
        Err(err) => {
            return Err(match lease.stop_reason() {
                StopReason::None => err,
                _ => format!("{REPLAY_PREP_CANCELLED}: {err}"),
            })
        }
    };
    let chunks_total = merge.chunks_total();
    let mut fallible = FallibleMerge::new(&mut merge);
    let engine_init = build_progress(&ProgressInput {
        status: "running".into(),
        current_stage: STAGE_ENGINE_INIT.into(),
        current_operation: Some("Opening merged historical event stream".into()),
        events_total: Some(metrics.events_total),
        events_total_is_estimate,
        chunks_total: Some(chunks_total),
        total_steps: if total_steps > 0 {
            Some(total_steps)
        } else {
            None
        },
        completed_steps: start_step,
        markets_total: Some(markets_total),
        partial: true,
        memory_limit_bytes: Some(limits.memory_budget_bytes),
        worker_locked_at: row.locked_at,
        started_at: row.started_at,
        gaps: metrics.gaps_seen,
        ..ProgressInput::default()
    });
    store::checkpoint_in_batch(
        pool,
        run_id,
        worker_id,
        &merge_stored_progress(&claim.progress, engine_init),
        claim.resume.as_ref(),
    )
    .await?;
    let prep = build_progress(&progress_shell(
        row.started_at,
        &metrics,
        chunks_total,
        total_steps,
        start_step,
        STAGE_GDSM,
        limits.memory_budget_bytes,
        row.locked_at,
        events_total_is_estimate,
        markets_total,
    ));
    store::checkpoint_in_batch(
        pool,
        run_id,
        worker_id,
        &merge_stored_progress(&claim.progress, prep),
        claim.resume.as_ref(),
    )
    .await?;
    if lease.cancelled() {
        return Err(format!(
            "{REPLAY_PREP_CANCELLED}: stop requested before GDSM execution"
        ));
    }
    let mut records = Some(Vec::new());
    let mut audit_envelopes = Some(Vec::new());
    // Catalog-first metrics do not know the number of replay seconds (0). Passing
    // `Some(0)` as the hint makes the engine reject any resume as "past the tape",
    // so an unknown total must be `None`.
    let total_seconds_hint = if metrics.seconds_total > 0 {
        Some(metrics.seconds_total as usize)
    } else {
        None
    };
    let engine_phase = PhaseTimer::start(run_id, "engine_batch");
    let output = run_gdsm_streaming(
        &mut fallible,
        total_seconds_hint,
        &spec,
        resume.clone(),
        &mut records,
        &mut audit_envelopes,
    )?;
    if let Some(err) = fallible.take_error() {
        return Err(err);
    }
    let records = records.unwrap_or_default();
    engine_phase.finish(pool, records.len());
    let report = serde_json::to_value(&output.report).unwrap_or(json!({}));
    let fingerprint = output.report.fingerprint.clone();
    let completed_steps = output.report.next_step as i64;
    // Checkpoint anchored on applied work only: the raw merge position can already be
    // one event past the last applied step (grouping look-ahead), which would drop that
    // event on resume.
    let checkpoint = checkpoint_resume(&output, &merge, &tape_fp);
    // Actual events consumed from the merged tape (cursor-aware). When the batch
    // reaches the end of the tape this is the exact total, so measured counters
    // replace catalog estimates instead of being approximated proportionally.
    let events_consumed = checkpoint
        .tape_cursor
        .as_ref()
        .map(|cursor| cursor.events_consumed)
        .unwrap_or_else(|| merge.events_yielded());
    let finished = !output.report.stopped;
    let exact_steps_total = if total_steps > 0 {
        Some(total_steps)
    } else if finished && completed_steps > 0 {
        Some(completed_steps)
    } else {
        None
    };
    let (events_total, events_estimate) = if finished && events_consumed > 0 {
        (events_consumed, false)
    } else {
        (metrics.events_total, events_total_is_estimate)
    };
    let execution_stage =
        if finished && exact_steps_total.is_some_and(|total| completed_steps >= total) {
            STAGE_FINALIZE
        } else {
            STAGE_GDSM
        };
    let last_journal_ts = output.report.journal.last().map(|j| j.ts);
    let elapsed_seconds = row
        .started_at
        .map(|start| Utc::now().signed_duration_since(start).num_seconds().max(0) as u64);
    let events_per_second = elapsed_seconds.and_then(|elapsed| {
        if elapsed == 0 || events_consumed == 0 {
            None
        } else {
            Some(events_consumed as f64 / elapsed as f64)
        }
    });
    let estimated_remaining_seconds = if finished {
        None
    } else {
        elapsed_seconds
            .and_then(|elapsed| estimate_eta_seconds(Some(events_total), events_consumed, elapsed))
    };
    let progress = build_progress(&ProgressInput {
        status: "running".into(),
        current_stage: execution_stage.into(),
        current_operation: Some(match last_journal_ts {
            Some(ts) => format!("GDSM step {completed_steps} at replay ts {ts}"),
            None => "Running GDSM steps".into(),
        }),
        events_total: Some(events_total),
        events_total_is_estimate: events_estimate,
        events_processed: events_consumed,
        chunks_total: Some(chunks_total),
        chunks_processed: chunks_total,
        total_steps: exact_steps_total,
        completed_steps,
        started_at: row.started_at,
        elapsed_seconds,
        estimated_remaining_seconds,
        events_per_second,
        memory_used_bytes: process_rss_bytes(),
        memory_limit_bytes: Some(limits.memory_budget_bytes),
        last_checkpoint_at: Some(Utc::now()),
        worker_locked_at: row.locked_at,
        partial: !finished,
        gaps: output.report.gaps,
        last_ts: last_journal_ts,
        markets_total: Some(markets_total),
        current_market_ts: last_journal_ts,
        integrity_verified_files: Some(integrity_gate.verified),
        integrity_unverified_files: Some(integrity_gate.unverified),
        integrity_archive_checked: Some(!integrity_gate.never_checked),
        ..ProgressInput::default()
    });
    let mut progress = merge_stored_progress(&claim.progress, progress);
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("partial".into(), json!(output.report.stopped));
        obj.insert("gaps".into(), json!(output.report.gaps));
        obj.insert("last_ts".into(), json!(last_journal_ts));
        obj.insert("events_processed".into(), json!(events_consumed));
        obj.insert("chunks_processed".into(), json!(chunks_total));
        obj.insert("orders_generated".into(), json!(output.report.orders));
        obj.insert("orders_filled".into(), json!(output.report.fills));
        obj.insert("merges_performed".into(), json!(output.report.merges));
        obj.insert(
            "capital_available".into(),
            json!(output.report.final_capital.to_string()),
        );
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
    let decision_count = audit_envelopes.as_ref().map(|e| e.len()).unwrap_or(0);
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("decisions_evaluated".into(), json!(decision_count));
    }
    if let Some(envelopes) = audit_envelopes {
        let decision_phase = PhaseTimer::start(run_id, "persist_decisions");
        let decision_rows = envelopes.len();
        persist_decisions(pool, run_id, &envelopes).await?;
        decision_phase.finish(pool, decision_rows);
    }

    let resume_value = serde_json::to_value(&checkpoint).unwrap_or(json!({}));
    let progress_stopped = progress_with_status(&progress, "stopped");
    let progress_paused = progress_with_status(&progress, "paused");
    let fresh = store::get_run_worker(pool, run_id).await?;
    if let Some(fresh) = fresh {
        if fresh.status == "stopped" {
            store::persist_replay_batch(
                pool,
                run_id,
                worker_id,
                &progress_stopped,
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
                &progress_paused,
                &resume_value,
                "paused",
                &journal_rows,
            )
            .await?;
            return Ok(());
        }
    }

    // `report.stopped` means the engine hit the per-batch step cap (`spec.max_steps`)
    // and the tape still has events behind it. That is the only reliable "more work
    // remains" signal: with catalog-first metrics the worker does not know the exact
    // step total, so comparing against `total_steps` would silently truncate a
    // multi-batch run and mark it completed.
    if output.report.stopped {
        let commit_phase = PhaseTimer::start(run_id, "checkpoint_commit");
        store::persist_replay_batch(
            pool,
            run_id,
            worker_id,
            &progress_with_status(&progress, "running"),
            &resume_value,
            "running",
            &journal_rows,
        )
        .await?;
        commit_phase.finish(pool, journal_rows.len());
        if let (Some(first), Some(last)) = (records.first(), records.last()) {
            let delay = playback_delay(&replay_cfg, records.len(), last.ts, first.ts);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        return Ok(());
    }

    let progress_completed = progress_with_status(&progress, "completed");
    let finalize_phase = PhaseTimer::start(run_id, "finalize_report");
    store::finish_run_with_journal(
        pool,
        run_id,
        worker_id,
        "completed",
        &progress_completed,
        Some(&report),
        None,
        Some(&fingerprint),
        Some(&journal_rows),
    )
    .await?;
    finalize_phase.finish(pool, journal_rows.len());
    if let Err(err) = finalize_analytics(pool, run_id, &output.report, &progress_completed).await {
        tracing::warn!(run_id = %run_id, error = %err, "replay analytics finalization skipped");
    }
    Ok(())
}

/// Decisions read per page while building the finalization analytics.
///
/// The analytics documents are derived from **every** persisted decision, but the decisions are
/// streamed: materializing all payloads at once needed ~4.7 GiB at 13 markets x 6 h (125k rows),
/// which is what pushed finalization past the memory budget.
const ANALYTICS_PAGE_ROWS: i64 = 1_000;

/// Streams persisted decisions into the audit summary and analytics builders page by page, so peak
/// finalization memory is bounded by the page plus the derived series (not by every payload).
async fn finalize_analytics(
    pool: &PgPool,
    run_id: Uuid,
    report: &HistoricalReport,
    progress: &Value,
) -> Result<(), String> {
    let mut summary = SummaryBuilder::new();
    let mut analytics = AnalyticsBuilder::new();
    let mut after_step = i64::MIN;
    let mut after_id = String::new();
    let phase = PhaseTimer::start(run_id, "finalize_analytics");
    let mut rows = 0usize;
    loop {
        let page = store::list_decisions_page_worker(
            pool,
            run_id,
            after_step,
            &after_id,
            ANALYTICS_PAGE_ROWS,
        )
        .await?;
        if page.is_empty() {
            break;
        }
        for (step_index, decision_id, action, historical_ts, payload) in &page {
            summary.push(action, payload);
            analytics.push(decision_id, action, *historical_ts, payload);
        }
        if let Some((step_index, decision_id, _, _, _)) = page.last() {
            after_step = *step_index;
            after_id = decision_id.clone();
        }
        rows += page.len();
        drop(page);
    }
    let summary_doc = summary.finish();
    set_audit_summary(pool, run_id, &summary_doc).await?;
    let analytics_doc = analytics.finish(report, progress, &summary_doc);
    set_analytics_report(pool, run_id, &analytics_doc).await?;
    phase.finish(pool, rows);
    Ok(())
}

/// Progress snapshot tagged with the run status it belongs to.
fn progress_with_status(progress: &Value, status: &str) -> Value {
    let mut out = progress.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("status".into(), json!(status));
    }
    out
}

/// Cursor checkpoint for the batch that just ran: anchored on applied work only.
fn checkpoint_cursor(
    output: &crate::historical_backtest::RunOutput,
    merge: &MergedReplayEvents,
    tape_fp: &str,
) -> crate::historical_backtest::TapeCursor {
    merge.checkpoint_cursor(
        tape_fp.to_string(),
        output.processed_through.as_ref(),
        output.unprocessed_event.as_ref(),
    )
}

/// Full worker checkpoint (engine snapshot + report series + corrected tape cursor).
fn checkpoint_resume(
    output: &crate::historical_backtest::RunOutput,
    merge: &MergedReplayEvents,
    tape_fp: &str,
) -> Resume {
    let mut item = Resume::carry(output);
    item.tape_cursor = Some(checkpoint_cursor(output, merge, tape_fp));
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

fn progress_shell(
    started_at: Option<chrono::DateTime<Utc>>,
    metrics: &TapeScanMetrics,
    chunks_total: u64,
    total_steps: i64,
    completed_steps: i64,
    stage: &str,
    memory_limit_bytes: u64,
    locked_at: Option<chrono::DateTime<Utc>>,
    events_total_is_estimate: bool,
    markets_total: u32,
) -> ProgressInput {
    let elapsed_seconds =
        started_at.map(|start| Utc::now().signed_duration_since(start).num_seconds().max(0) as u64);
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
        events_total_is_estimate,
        events_processed,
        chunks_total: Some(chunks_total),
        chunks_processed: chunks_total,
        total_steps: if total_steps > 0 {
            Some(total_steps)
        } else {
            None
        },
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
        markets_total: Some(markets_total),
        fan_in_segments_total: None,
        fan_in_segments_merged: None,
        fan_in_runs_created: None,
        fan_in_prep_elapsed_seconds: None,
        fan_in_disk_limit_bytes: None,
        ..ProgressInput::default()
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
