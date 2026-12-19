//! Bounded PAPER market-event execution. REST backfills prints into the same
//! matching rules used by replay. The book stream is independent of Capture V2.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use futures_util::{stream::FuturesUnordered, StreamExt};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::{
    sync::{mpsc, watch, Notify},
    task::JoinSet,
    time,
};
use uuid::Uuid;

use crate::{db::begin_as, db_resilience::LivePool, polymarket::http::PublicClient};

use super::{
    event_books::{self, SharedBooks, TOKENS_PER_CONNECTION},
    runtime, store, Book, ListedMarket, MarketSnap, Print,
};

pub const DEFAULT_TECHNICAL_MAX_MARKETS: usize = 200;
pub const TARGET_SOFT_MARKETS: usize = 100;
const BASELINE_MARKETS: usize = 20;
const TAPE_WORKERS: usize = 8;
const FALLBACK_WORKERS: usize = 4;
const WRITE_BATCH: usize = 32;
const WRITE_QUEUE: usize = 128;
const CAPACITY_FLOOR: usize = BASELINE_MARKETS;
const CAPACITY_PRESSURE_HOLD: Duration = Duration::from_secs(30);
const CAPACITY_STABLE_HOLD: Duration = Duration::from_secs(60);
const CAPACITY_ADJUSTMENT_COOLDOWN: Duration = Duration::from_secs(45);
const CAPACITY_RECOVERY_STEP: usize = 5;
const COMMIT_PRESSURE_WINDOW: Duration = Duration::from_secs(30);
const METRICS_WINDOW: Duration = Duration::from_secs(60);
const METRICS_SAMPLE_LIMIT: usize = 16_384;
const TAPE_INTERVAL: Duration = Duration::from_secs(15);
const BOOK_MAX_AGE_US: i64 = 15_000_000;
/// How long a market with resting orders or inventory may stay without a confirmed book
/// before its orders are cancelled. During this window nothing is quoted or repriced on
/// the market, its prints are kept for later matching, and a REST book is requested every
/// `RECOVERY_FALLBACK_INTERVAL`. A stream reconnect takes 0.25–5 s and a REST book 0.1–0.4 s
/// (production, 2026-12-17), so the window allows several attempts of both, including one
/// REST request that runs into its 8 s timeout. With `BOOK_MAX_AGE_US` an order rests on
/// unconfirmed data for at most 45 s.
const BOOK_RECOVERY_WINDOW: Duration = Duration::from_secs(30);
const RECOVERY_FALLBACK_INTERVAL: Duration = Duration::from_secs(3);

/// Book-recovery counters since process start, reported with the capacity line.
#[derive(Default)]
struct RecoveryCounters {
    started: AtomicU64,
    recovered: AtomicU64,
    expired: AtomicU64,
    held_observations: AtomicU64,
    rest_books: AtomicU64,
    rest_failures: AtomicU64,
    clocks_reconciled: AtomicU64,
    stale_snapshots_rejected: AtomicU64,
}

static RECOVERY: RecoveryCounters = RecoveryCounters {
    started: AtomicU64::new(0),
    recovered: AtomicU64::new(0),
    expired: AtomicU64::new(0),
    held_observations: AtomicU64::new(0),
    rest_books: AtomicU64::new(0),
    rest_failures: AtomicU64::new(0),
    clocks_reconciled: AtomicU64::new(0),
    stale_snapshots_rejected: AtomicU64::new(0),
};

/// A book whose source clock was behind the state already acted on, accepted because the
/// evidence itself was newer.
pub(super) fn note_book_clock_reconciled() {
    RECOVERY.clocks_reconciled.fetch_add(1, Ordering::Relaxed);
}

/// An older REST book without newer venue evidence, not used.
pub(super) fn note_stale_snapshot_rejected() {
    RECOVERY
        .stale_snapshots_rejected
        .fetch_add(1, Ordering::Relaxed);
}
#[derive(Debug, PartialEq, Eq)]
enum RecoveryAction {
    /// Send the observation to the engine: the book is confirmed, the market holds
    /// nothing to protect, or the recovery window ran out and the engine must cancel.
    Step,
    /// Keep the market's orders and wait for a confirmed book.
    Hold,
}

/// Decides what a market with (`usable`) or without a confirmed book does this pass.
/// `since`/`expired` are the market's recovery state; the window is counted from the
/// first pass without a confirmed book and is not restarted by further failures.
fn recovery_action(
    since: &mut Option<Instant>,
    expired: &mut bool,
    usable: bool,
    required: bool,
    now: Instant,
) -> RecoveryAction {
    if usable {
        if since.take().is_some() && !*expired {
            RECOVERY.recovered.fetch_add(1, Ordering::Relaxed);
        }
        *expired = false;
        return RecoveryAction::Step;
    }
    if !required {
        return RecoveryAction::Step;
    }
    let started = *since.get_or_insert_with(|| {
        RECOVERY.started.fetch_add(1, Ordering::Relaxed);
        now
    });
    if now.saturating_duration_since(started) < BOOK_RECOVERY_WINDOW {
        RECOVERY.held_observations.fetch_add(1, Ordering::Relaxed);
        return RecoveryAction::Hold;
    }
    if !*expired {
        *expired = true;
        RECOVERY.expired.fetch_add(1, Ordering::Relaxed);
    }
    RecoveryAction::Step
}

/// A book update that reached this process more than this long after the venue stamped it.
const BOOK_FEED_LAG_PRESSURE_MS: u64 = 2_000;
const FEED_LAG_WINDOW_SAMPLES: usize = 8_192;
const VENUE_WS: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";

#[derive(Clone, Debug)]
pub struct EventExecutionSettings {
    pub websocket: String,
    pub hard_markets: usize,
    pub certified_markets: usize,
}

impl EventExecutionSettings {
    pub fn from_env() -> Option<Self> {
        if !std::env::var("GDSM_EVENT_EXECUTION")
            .is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        {
            return None;
        }
        let get = |name, default| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(default)
                .clamp(1, DEFAULT_TECHNICAL_MAX_MARKETS)
        };
        let hard_markets = get("GDSM_TECHNICAL_MAX_MARKETS", DEFAULT_TECHNICAL_MAX_MARKETS);
        Some(Self {
            websocket: std::env::var("GDSM_MARKET_WS_URL").unwrap_or_else(|_| VENUE_WS.into()),
            hard_markets,
            certified_markets: get("GDSM_CERTIFIED_MARKETS", BASELINE_MARKETS).min(hard_markets),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueLane {
    P0,
    P1,
    P2,
}

impl QueueLane {
    fn index(self) -> usize {
        match self {
            Self::P0 => 0,
            Self::P1 => 1,
            Self::P2 => 2,
        }
    }

    fn higher_priority(self, other: Self) -> Self {
        if self.index() <= other.index() {
            self
        } else {
            other
        }
    }
}

struct LaneCounters {
    capacity: usize,
    depth: AtomicUsize,
    enqueued: AtomicU64,
    dequeued: AtomicU64,
    processed: AtomicU64,
    backpressure_deferrals: AtomicU64,
    result_deferrals: AtomicU64,
    retries: AtomicU64,
    coalesced: AtomicU64,
    lost: AtomicU64,
    queue_wait_max_ms: AtomicU64,
    saturation_since_ms: AtomicU64,
    saturation_events: AtomicU64,
    saturation_total_ms: AtomicU64,
    saturation_max_ms: AtomicU64,
    window: Mutex<LaneWindow>,
}

#[derive(Default)]
struct LaneWindow {
    wait_ms: VecDeque<(u64, u64)>,
    processing_ms: VecDeque<(u64, u64)>,
    db_work_ms: VecDeque<(u64, u64)>,
    commit_ms: VecDeque<(u64, u64)>,
    end_to_end_ms: VecDeque<(u64, u64)>,
    batch_size: VecDeque<(u64, u64)>,
    saturation_ms: VecDeque<(u64, u64)>,
    rate_points: VecDeque<(u64, u64, u64, u64)>,
}

#[derive(Clone, Debug, serde::Serialize)]
struct LaneSnapshot {
    capacity: usize,
    depth: usize,
    utilization: f64,
    enqueue_per_sec_60s: f64,
    dequeue_per_sec_60s: f64,
    processed_per_sec_60s: f64,
    queue_wait_p50_p95_p99_ms: [Option<u64>; 3],
    queue_wait_max_ms_60s: Option<u64>,
    queue_wait_max_ms_total: u64,
    continuous_saturation_ms: u64,
    max_saturation_ms_60s: Option<u64>,
    saturation_ms_60s: u64,
    saturation_events_total: u64,
    saturation_ms_total: u64,
    max_saturation_ms_total: u64,
    processing_p50_p95_p99_ms: [Option<u64>; 3],
    db_work_p50_p95_p99_ms: [Option<u64>; 3],
    commit_p50_p95_p99_ms: [Option<u64>; 3],
    end_to_end_p50_p95_p99_ms: [Option<u64>; 3],
    batch_size_p50_p95_p99: [Option<u64>; 3],
    backpressure_deferrals: u64,
    result_deferrals: u64,
    retries: u64,
    coalesced: u64,
    lost: u64,
}

struct QueueMetrics {
    started: Instant,
    lanes: [LaneCounters; 3],
}

impl QueueMetrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            lanes: [
                LaneCounters::new(WRITE_QUEUE),
                LaneCounters::new(WRITE_QUEUE / 2),
                LaneCounters::new(WRITE_QUEUE / 2),
            ],
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn lane(&self, lane: QueueLane) -> &LaneCounters {
        &self.lanes[lane.index()]
    }

    fn enqueued(&self, lane: QueueLane) {
        let metrics = self.lane(lane);
        metrics.enqueued.fetch_add(1, Ordering::Relaxed);
        let depth = metrics.depth.fetch_add(1, Ordering::Relaxed) + 1;
        if depth >= metrics.capacity {
            let now = self.elapsed_ms().max(1);
            let _ = metrics.saturation_since_ms.compare_exchange(
                0,
                now,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    fn dequeued(&self, lane: QueueLane, queued_at: Instant) -> Instant {
        let now_instant = Instant::now();
        let now_ms = self.elapsed_ms();
        let metrics = self.lane(lane);
        metrics.dequeued.fetch_add(1, Ordering::Relaxed);
        let before = metrics.depth.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(before > 0, "queue depth metric underflow");
        if before >= metrics.capacity {
            let since = metrics.saturation_since_ms.swap(0, Ordering::Relaxed);
            if since > 0 {
                let duration = now_ms.saturating_add(1).saturating_sub(since);
                metrics
                    .saturation_total_ms
                    .fetch_add(duration, Ordering::Relaxed);
                metrics.saturation_events.fetch_add(1, Ordering::Relaxed);
                atomic_max(&metrics.saturation_max_ms, duration);
                push_sample(
                    &mut metrics.window.lock().unwrap().saturation_ms,
                    now_ms,
                    duration,
                );
            }
        }
        let wait_ms = now_instant
            .duration_since(queued_at)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        atomic_max(&metrics.queue_wait_max_ms, wait_ms);
        push_sample(&mut metrics.window.lock().unwrap().wait_ms, now_ms, wait_ms);
        now_instant
    }

    fn backpressure_deferred(&self, lane: QueueLane) {
        self.lane(lane)
            .backpressure_deferrals
            .fetch_add(1, Ordering::Relaxed);
    }

    fn result_deferred(&self, lane: QueueLane) {
        self.lane(lane)
            .result_deferrals
            .fetch_add(1, Ordering::Relaxed);
    }

    fn retry(&self, lane: QueueLane) {
        self.lane(lane).retries.fetch_add(1, Ordering::Relaxed);
    }

    fn coalesced(&self, lane: QueueLane) {
        self.lane(lane).coalesced.fetch_add(1, Ordering::Relaxed);
    }

    fn lost(&self, lane: QueueLane) {
        self.lane(lane).lost.fetch_add(1, Ordering::Relaxed);
    }

    fn completed(
        &self,
        lane: QueueLane,
        queued_at: Instant,
        dequeued_at: Instant,
        db_work_ms: u64,
        commit_ms: u64,
        batch_size: usize,
    ) {
        let now = self.elapsed_ms();
        let metrics = self.lane(lane);
        metrics.processed.fetch_add(1, Ordering::Relaxed);
        let mut window = metrics.window.lock().unwrap();
        push_sample(
            &mut window.processing_ms,
            now,
            dequeued_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
        push_sample(&mut window.db_work_ms, now, db_work_ms);
        push_sample(&mut window.commit_ms, now, commit_ms);
        push_sample(
            &mut window.end_to_end_ms,
            now,
            queued_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
        );
        push_sample(&mut window.batch_size, now, batch_size as u64);
    }

    fn snapshot(&self) -> [LaneSnapshot; 3] {
        let now_ms = self.elapsed_ms();
        std::array::from_fn(|index| {
            let metrics = &self.lanes[index];
            let depth = metrics.depth.load(Ordering::Relaxed);
            let enqueued = metrics.enqueued.load(Ordering::Relaxed);
            let dequeued = metrics.dequeued.load(Ordering::Relaxed);
            let processed = metrics.processed.load(Ordering::Relaxed);
            let saturation_start = metrics.saturation_since_ms.load(Ordering::Relaxed);
            let continuous_saturation_ms = if saturation_start == 0 {
                0
            } else {
                now_ms.saturating_add(1).saturating_sub(saturation_start)
            };
            let mut window = metrics.window.lock().unwrap();
            let cutoff = now_ms.saturating_sub(METRICS_WINDOW.as_millis() as u64);
            prune_samples(&mut window.wait_ms, cutoff);
            prune_samples(&mut window.processing_ms, cutoff);
            prune_samples(&mut window.db_work_ms, cutoff);
            prune_samples(&mut window.commit_ms, cutoff);
            prune_samples(&mut window.end_to_end_ms, cutoff);
            prune_samples(&mut window.batch_size, cutoff);
            prune_samples(&mut window.saturation_ms, cutoff);
            window
                .rate_points
                .push_back((now_ms, enqueued, dequeued, processed));
            while window.rate_points.len() > 2
                && window
                    .rate_points
                    .get(1)
                    .is_some_and(|point| point.0 < cutoff)
            {
                window.rate_points.pop_front();
            }
            let rates = window
                .rate_points
                .front()
                .zip(window.rate_points.back())
                .map(|(first, last)| {
                    let seconds = last.0.saturating_sub(first.0).max(1) as f64 / 1_000.0;
                    [
                        (last.1.saturating_sub(first.1)) as f64 / seconds,
                        (last.2.saturating_sub(first.2)) as f64 / seconds,
                        (last.3.saturating_sub(first.3)) as f64 / seconds,
                    ]
                })
                .unwrap_or([0.0; 3]);
            LaneSnapshot {
                capacity: metrics.capacity,
                depth,
                utilization: depth as f64 / metrics.capacity as f64,
                enqueue_per_sec_60s: rates[0],
                dequeue_per_sec_60s: rates[1],
                processed_per_sec_60s: rates[2],
                queue_wait_p50_p95_p99_ms: percentiles(&window.wait_ms),
                queue_wait_max_ms_60s: window.wait_ms.iter().map(|sample| sample.1).max(),
                queue_wait_max_ms_total: metrics.queue_wait_max_ms.load(Ordering::Relaxed),
                continuous_saturation_ms,
                max_saturation_ms_60s: window
                    .saturation_ms
                    .iter()
                    .map(|sample| sample.1)
                    .chain((continuous_saturation_ms > 0).then_some(continuous_saturation_ms))
                    .max(),
                saturation_ms_60s: window
                    .saturation_ms
                    .iter()
                    .map(|sample| sample.1)
                    .sum::<u64>()
                    + continuous_saturation_ms,
                saturation_events_total: metrics.saturation_events.load(Ordering::Relaxed),
                saturation_ms_total: metrics.saturation_total_ms.load(Ordering::Relaxed)
                    + continuous_saturation_ms,
                max_saturation_ms_total: metrics
                    .saturation_max_ms
                    .load(Ordering::Relaxed)
                    .max(continuous_saturation_ms),
                processing_p50_p95_p99_ms: percentiles(&window.processing_ms),
                db_work_p50_p95_p99_ms: percentiles(&window.db_work_ms),
                commit_p50_p95_p99_ms: percentiles(&window.commit_ms),
                end_to_end_p50_p95_p99_ms: percentiles(&window.end_to_end_ms),
                batch_size_p50_p95_p99: percentiles(&window.batch_size),
                backpressure_deferrals: metrics.backpressure_deferrals.load(Ordering::Relaxed),
                result_deferrals: metrics.result_deferrals.load(Ordering::Relaxed),
                retries: metrics.retries.load(Ordering::Relaxed),
                coalesced: metrics.coalesced.load(Ordering::Relaxed),
                lost: metrics.lost.load(Ordering::Relaxed),
            }
        })
    }

    fn sustained_pressure(&self) -> bool {
        self.snapshot().iter().any(|lane| {
            lane.continuous_saturation_ms >= CAPACITY_PRESSURE_HOLD.as_millis() as u64
                || lane.saturation_ms_60s >= 20_000
                || lane.queue_wait_p50_p95_p99_ms[1].is_some_and(|p95| p95 >= 500)
                || (lane.utilization >= 0.5
                    && lane.enqueue_per_sec_60s > lane.dequeue_per_sec_60s + 1.0)
        })
    }
}

impl LaneCounters {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            depth: AtomicUsize::new(0),
            enqueued: AtomicU64::new(0),
            dequeued: AtomicU64::new(0),
            processed: AtomicU64::new(0),
            backpressure_deferrals: AtomicU64::new(0),
            result_deferrals: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            queue_wait_max_ms: AtomicU64::new(0),
            saturation_since_ms: AtomicU64::new(0),
            saturation_events: AtomicU64::new(0),
            saturation_total_ms: AtomicU64::new(0),
            saturation_max_ms: AtomicU64::new(0),
            window: Mutex::new(LaneWindow::default()),
        }
    }
}

fn atomic_max(target: &AtomicU64, value: u64) {
    let mut current = target.load(Ordering::Relaxed);
    while value > current {
        match target.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn push_sample(window: &mut VecDeque<(u64, u64)>, at_ms: u64, value: u64) {
    if window.len() == METRICS_SAMPLE_LIMIT {
        window.pop_front();
    }
    window.push_back((at_ms, value));
}

fn prune_samples(window: &mut VecDeque<(u64, u64)>, cutoff_ms: u64) {
    while window.front().is_some_and(|sample| sample.0 < cutoff_ms) {
        window.pop_front();
    }
}

fn percentiles(samples: &VecDeque<(u64, u64)>) -> [Option<u64>; 3] {
    if samples.is_empty() {
        return [None; 3];
    }
    let mut values = samples.iter().map(|sample| sample.1).collect::<Vec<_>>();
    values.sort_unstable();
    [50usize, 95, 99].map(|percentile| {
        values
            .get((values.len() * percentile).div_ceil(100).saturating_sub(1))
            .copied()
    })
}

#[derive(Default)]
struct AdmissionStatus {
    monitored: BTreeSet<String>,
    soft: usize,
    overload: bool,
}
static ADMISSION: OnceLock<RwLock<AdmissionStatus>> = OnceLock::new();
static ADMITTED: OnceLock<Notify> = OnceLock::new();

pub(super) fn certification_limit() -> usize {
    EventExecutionSettings::from_env()
        .map_or(BASELINE_MARKETS, |settings| settings.certified_markets)
}

pub(super) fn event_admission(market: &str) -> Option<bool> {
    let status = ADMISSION.get()?.read().unwrap();
    Some(
        !status.overload
            && (status.monitored.contains(market) || status.monitored.len() < status.soft),
    )
}

pub(super) fn technical_reduce_only() -> bool {
    ADMISSION
        .get()
        .is_some_and(|state| state.read().unwrap().overload)
}

/// Read-only controller view for diagnostics and the local acceptance probe:
/// monitored routes, soft capacity and whether new risk is technically paused.
pub fn admission_snapshot() -> Option<(usize, usize, bool)> {
    let status = ADMISSION.get()?.read().unwrap();
    Some((status.monitored.len(), status.soft, status.overload))
}

pub(super) fn notify_admission() {
    ADMITTED.get_or_init(Notify::new).notify_one();
}

struct Capacity {
    soft: usize,
    ceiling: usize,
    pressure_since: Option<Instant>,
    stable_since: Option<Instant>,
    last_adjustment: Option<Instant>,
    reject_new_risk: bool,
}

impl Capacity {
    fn new(settings: &EventExecutionSettings) -> Self {
        Self {
            soft: TARGET_SOFT_MARKETS
                .min(settings.certified_markets)
                .min(settings.hard_markets),
            ceiling: settings.certified_markets.min(settings.hard_markets),
            pressure_since: None,
            stable_since: None,
            last_adjustment: None,
            reject_new_risk: false,
        }
    }

    /// A short pressure signal immediately pauses new market admission. Soft
    /// capacity only changes after sustained pressure or a sustained recovery.
    fn observe(&mut self, pressure: bool, sustained_pressure: bool, now: Instant) {
        if pressure {
            self.reject_new_risk = true;
            self.stable_since = None;
        }
        if sustained_pressure {
            self.reject_new_risk = true;
            self.stable_since = None;
            let since = *self.pressure_since.get_or_insert(now);
            let sustained = now.saturating_duration_since(since) >= CAPACITY_PRESSURE_HOLD;
            let cooldown_elapsed = self.last_adjustment.is_none_or(|last| {
                now.saturating_duration_since(last) >= CAPACITY_ADJUSTMENT_COOLDOWN
            });
            if sustained && cooldown_elapsed {
                let step = (self.soft / 10).max(5);
                self.soft = self
                    .soft
                    .saturating_sub(step)
                    .max(CAPACITY_FLOOR.min(self.ceiling))
                    .min(self.ceiling);
                self.last_adjustment = Some(now);
                self.pressure_since = Some(now);
            }
        } else {
            self.pressure_since = None;
            if pressure {
                self.stable_since = None;
            } else {
                let stable_since = *self.stable_since.get_or_insert(now);
                if now.saturating_duration_since(stable_since) >= CAPACITY_STABLE_HOLD {
                    self.reject_new_risk = false;
                    let cooldown_elapsed = self.last_adjustment.is_none_or(|last| {
                        now.saturating_duration_since(last) >= CAPACITY_ADJUSTMENT_COOLDOWN
                    });
                    if cooldown_elapsed && self.soft < self.ceiling {
                        self.soft = (self.soft + CAPACITY_RECOVERY_STEP).min(self.ceiling);
                        self.last_adjustment = Some(now);
                    }
                }
            }
        }
    }
}

/// Book pressure: more than 1 % of at least 20 recent book updates arrived late.
///
/// The age of a book at decision time is not a pressure signal. A quiet market's book is
/// old because nothing changed, and a decision on it is as fresh as the venue allows.
fn sustained_book_pressure(feed_lags_ms: impl ExactSizeIterator<Item = u64>) -> bool {
    let total = feed_lags_ms.len();
    total >= 20
        && feed_lags_ms
            .filter(|lag| *lag > BOOK_FEED_LAG_PRESSURE_MS)
            .count()
            * 100
            > total
}

fn expire_pressure_samples<T>(samples: &mut VecDeque<(Instant, T)>, now: Instant) {
    while samples
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= COMMIT_PRESSURE_WINDOW)
    {
        samples.pop_front();
    }
}

#[derive(Default)]
struct ResourcePressure {
    previous_cpu: Option<(Instant, u64)>,
    cpu: Option<f64>,
    memory: Option<f64>,
}

impl ResourcePressure {
    fn sample(&mut self) {
        let now = Instant::now();
        let read = |name| std::fs::read_to_string(format!("/sys/fs/cgroup/{name}")).ok();
        let usage = read("cpu.stat").and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("usage_usec ")?.parse::<u64>().ok())
        });
        let quota = read("cpu.max").and_then(|text| {
            let mut columns = text.split_whitespace();
            Some(columns.next()?.parse::<f64>().ok()? / columns.next()?.parse::<f64>().ok()?)
        });
        self.cpu = usage.zip(quota).and_then(|(usage, quota)| {
            let (previous, base) = self.previous_cpu.replace((now, usage))?;
            let elapsed = now.duration_since(previous).as_secs_f64();
            (elapsed > 0.0 && quota > 0.0)
                .then_some((usage.saturating_sub(base) as f64 / 1_000_000.0) / elapsed / quota)
        });
        self.memory = read("memory.current")
            .and_then(|text| text.trim().parse::<f64>().ok())
            .zip(read("memory.max").and_then(|text| text.trim().parse::<f64>().ok()))
            .and_then(|(used, limit)| (limit > 0.0).then_some(used / limit));
    }

    fn overloaded(&self) -> bool {
        self.cpu.is_some_and(|value| value >= 0.70)
            || self.memory.is_some_and(|value| value >= 0.75)
    }
}

#[derive(Clone)]
struct MarketRoute {
    market: ListedMarket,
    // true when the venue data must be kept for positions or live orders.
    strategies: BTreeMap<Uuid, bool>,
}

impl MarketRoute {
    fn required(&self) -> bool {
        self.strategies.values().any(|held| *held)
    }
}

async fn routes(pool: &PgPool) -> Result<BTreeMap<String, MarketRoute>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    type Row = (
        Uuid,
        sqlx::types::Json<Vec<ListedMarket>>,
        sqlx::types::Json<BTreeMap<String, ListedMarket>>,
        Vec<String>,
        bool,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, COALESCE(doc.state->'universe','[]'::jsonb),
            COALESCE(doc.state->'engine'->'obligation_routes','{}'::jsonb),
            ARRAY(
              SELECT key FROM jsonb_each(COALESCE(doc.state->'engine'->'markets','{}'::jsonb))
              WHERE COALESCE((value->>'yes_shares')::numeric,0) > 0
                 OR COALESCE((value->>'no_shares')::numeric,0) > 0
              UNION
              SELECT o->>'condition_id' FROM jsonb_array_elements(COALESCE(doc.state->'engine'->'orders','[]'::jsonb)) o
              WHERE (o->>'status' IN ('open','partial','cancel_pending','pending_submission')
                     AND COALESCE((o->>'original_shares')::numeric,0) > COALESCE((o->>'filled_shares')::numeric,0))
                 OR COALESCE((o->>'reserved_usd')::numeric,0) > 0
              UNION
              SELECT h.payload->>'condition_id' FROM gdsm_engine_history h
              WHERE h.strategy_id = gdsm_strategies.id AND h.kind = 'order'
                AND COALESCE((h.payload->>'reserved_usd')::numeric,0) > 0
                AND reserved_cash_usd > (
                    SELECT COALESCE(sum((o->>'reserved_usd')::numeric),0)
                    FROM jsonb_array_elements(COALESCE(doc.state#>'{engine,orders}','[]'::jsonb)) o
                )
              UNION
              SELECT p->>'condition_id' FROM jsonb_array_elements(COALESCE(doc.state->'engine'->'pending_replaces','[]'::jsonb)) p
            ), COALESCE(config->>'selection_mode','manual') = 'automatic'
         FROM gdsm_strategies
         CROSS JOIN LATERAL (SELECT gdsm_state_doc(id, engine_state) AS state OFFSET 0) doc
         WHERE status = 'running' AND deleted_at IS NULL ORDER BY id",
    ).fetch_all(&mut *tx).await.map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let mut routes = BTreeMap::<String, MarketRoute>::new();
    for (strategy, sqlx::types::Json(universe), sqlx::types::Json(saved), held, automatic) in rows {
        let held = held.into_iter().collect::<BTreeSet<_>>();
        let listed_ids = universe
            .iter()
            .map(|market| market.condition_id.clone())
            .collect::<BTreeSet<_>>();
        let qualified = !automatic || universe.iter().filter(|market| !market.closed).count() >= 3;
        let recovered = held.difference(&listed_ids).filter_map(|id| {
            let market = saved.get(id).filter(|market| {
                market.condition_id == *id && !market.yes_token.is_empty()
                    && !market.no_token.is_empty() && market.yes_token != market.no_token
            });
            if market.is_none() {
                tracing::error!(%strategy, market = %id,
                    "gdsm obligation has no persisted route; new risk blocked until route recovery");
            } else {
                tracing::warn!(%strategy, market = %id,
                    "gdsm obligation missing from universe; using persisted required route");
            }
            market.cloned()
        });
        for market in universe.into_iter().chain(recovered) {
            let required = held.contains(&market.condition_id);
            if !required && (!qualified || market.closed) {
                continue;
            }
            let route = routes
                .entry(market.condition_id.clone())
                .or_insert_with(|| MarketRoute {
                    market: market.clone(),
                    strategies: BTreeMap::new(),
                });
            if route.market.yes_token == market.yes_token
                && route.market.no_token == market.no_token
            {
                route.strategies.insert(strategy, required);
            } else {
                tracing::error!(%strategy, market = %market.condition_id,
                    "gdsm conflicting market route token ids");
            }
        }
    }
    Ok(routes)
}

fn choose_routes(
    available: BTreeMap<String, MarketRoute>,
    current: &BTreeMap<String, MarketRoute>,
    soft: usize,
) -> BTreeMap<String, MarketRoute> {
    let mut optional = Vec::new();
    let mut selected = BTreeMap::new();
    for (id, route) in available {
        if route.required() {
            selected.insert(id, route);
        } else {
            optional.push((!current.contains_key(&id), id, route));
        }
    }
    optional.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let headroom = soft.saturating_sub(selected.len());
    selected.extend(
        optional
            .into_iter()
            .take(headroom)
            .map(|(_, id, route)| (id, route)),
    );
    selected
}

#[derive(Default)]
struct Shards {
    assignments: BTreeMap<String, usize>,
    plans: Vec<watch::Sender<BTreeSet<String>>>,
    tasks: JoinSet<()>,
}

impl Shards {
    fn reconcile(
        &mut self,
        tokens: &BTreeSet<String>,
        url: &str,
        books: &SharedBooks,
        safety_wake: &Arc<Notify>,
    ) {
        self.assignments.retain(|token, _| tokens.contains(token));
        let mut counts = vec![0; self.plans.len()];
        for &shard in self.assignments.values() {
            counts[shard] += 1;
        }
        for token in tokens {
            if self.assignments.contains_key(token) {
                continue;
            }
            let index = counts
                .iter()
                .position(|n| *n < TOKENS_PER_CONNECTION)
                .unwrap_or_else(|| {
                    let index = counts.len();
                    counts.push(0);
                    let (plan, receiver) = watch::channel(BTreeSet::new());
                    self.plans.push(plan);
                    self.tasks.spawn(event_books::connection(
                        url.into(),
                        index as u32,
                        receiver,
                        books.clone(),
                        safety_wake.clone(),
                    ));
                    index
                });
            self.assignments.insert(token.clone(), index);
            counts[index] += 1;
        }
        let mut plans = vec![BTreeSet::new(); self.plans.len()];
        for (token, &index) in &self.assignments {
            plans[index].insert(token.clone());
        }
        for (current, next) in self.plans.iter().zip(plans) {
            current.send_if_modified(|set| {
                if *set == next {
                    return false;
                }
                *set = next;
                true
            });
        }
        books.lock().unwrap().retain(tokens);
    }
}

#[derive(Default)]
struct MarketWork {
    first_monitored_at: Option<Instant>,
    next_tape: Option<Instant>,
    next_fallback: Option<Instant>,
    dirty: bool,
    next_stale_check: Option<Instant>,
    last_yes_mid: Option<Decimal>,
    tape: BTreeMap<String, Print>,
    complete: Option<i64>,
    // REST only supplies a snapshot. Its lifetime is bounded even while the
    // WebSocket is reconnecting.
    fallback: Option<FallbackBook>,
    /// Since when this market has had no confirmed book (`BOOK_RECOVERY_WINDOW`).
    recovering_since: Option<Instant>,
    recovery_expired: bool,
}

struct FallbackBook {
    yes: Book,
    no: Book,
    exchange_ts: i64,
    confirmed_ts: i64,
    received_us: i64,
}

pub(super) fn current_ws_pair(
    books: &SharedBooks,
    yes_token: &str,
    no_token: &str,
) -> Option<(Book, Book, i64)> {
    let now = Utc::now().timestamp_micros();
    let (yes, no) = {
        let cache = books.lock().unwrap();
        cache.view(yes_token).zip(cache.view(no_token))?
    };
    let exchange_ms = yes.exchange_ms.min(no.exchange_ms);
    if now - yes.received_us.min(no.received_us) > BOOK_MAX_AGE_US
        || now - 1_000 * exchange_ms > BOOK_MAX_AGE_US
    {
        return None;
    }
    for (token, min) in [(yes_token, yes.min_size), (no_token, no.min_size)] {
        if let Some(min) = min {
            runtime::note_token_minimum(token, min);
        }
    }
    Some((yes.book, no.book, exchange_ms))
}

pub(super) fn liquidity(yes: &Book, no: &Book) -> Decimal {
    yes.bids
        .iter()
        .chain(&yes.asks)
        .chain(&no.bids)
        .chain(&no.asks)
        .map(|level| level.price * level.size)
        .sum()
}

fn build_snap(route: &MarketRoute, work: &MarketWork, books: &SharedBooks) -> (MarketSnap, bool) {
    let m = &route.market;
    let now = Utc::now().timestamp_micros();
    let ws = current_ws_pair(books, &m.yes_token, &m.no_token);
    let ws_source = ws.is_some();
    let quote = ws
        .map(|(yes, no, ms)| (yes, no, ms / 1_000, 0))
        .or_else(|| {
            work.fallback
                .as_ref()
                .filter(|book| now - book.received_us <= BOOK_MAX_AGE_US)
                .map(|book| {
                    (
                        book.yes.clone(),
                        book.no.clone(),
                        book.exchange_ts,
                        book.confirmed_ts,
                    )
                })
        });
    let data_ok = quote.is_some();
    let empty = || Book {
        bids: vec![],
        asks: vec![],
        tick_size: Decimal::ZERO,
    };
    let (yes, no, book_ts, venue_confirmed_ts) = quote.unwrap_or_else(|| (empty(), empty(), 0, 0));
    let liquidity_usd = liquidity(&yes, &no);
    let mut trades: Vec<_> = work.tape.values().cloned().collect();
    trades.sort_by(|a, b| (a.ts, &a.id).cmp(&(b.ts, &b.id)));
    let signed_flow = trades
        .iter()
        .map(|print| {
            if print.leg == super::Leg::Yes {
                print.size
            } else {
                -print.size
            }
        })
        .sum();
    (
        MarketSnap {
            condition_id: m.condition_id.clone(),
            title: m.title.clone(),
            event_group: m.event_group.clone(),
            yes_token: m.yes_token.clone(),
            no_token: m.no_token.clone(),
            yes,
            no,
            trades,
            data_ok,
            book_ts,
            venue_confirmed_ts,
            jump: Decimal::ZERO,
            volatility: Decimal::ZERO,
            liquidity_usd,
            neg_risk: m.neg_risk,
            closed: m.closed,
            resolved: false,
            end_ts: m.end_ts,
            tags: m.tags.clone(),
            binary: true,
            signed_flow,
            tape_since: 0,
        },
        ws_source,
    )
}

enum Acquisition {
    Tape(String, Vec<Print>, Option<i64>),
    Books(String, Option<FallbackBook>),
}

struct Observation {
    strategies: Vec<Uuid>,
    snap: MarketSnap,
    complete_tape: Option<i64>,
    queued_at: Instant,
    dequeued_at: Option<Instant>,
    lane: QueueLane,
    websocket: bool,
    safety: bool,
}

enum WriterResult {
    Committed {
        oldest_ms: u64,
        transaction_ms: u64,
        book_age_ms: Vec<u64>,
    },
    Retry(Observation),
    Deferred(Observation),
}

async fn writer(
    db: LivePool,
    books: SharedBooks,
    mut fills: mpsc::Receiver<Observation>,
    mut positions: mpsc::Receiver<Observation>,
    mut quotes: mpsc::Receiver<Observation>,
    feedback: mpsc::Sender<WriterResult>,
    metrics: Arc<QueueMetrics>,
) {
    let mut queue = Vec::with_capacity(WRITE_BATCH);
    let mut quantum = 0;
    let mut last_books = BTreeMap::<(Uuid, String), Instant>::new();
    // Strategy state between transactions. Only this task reads or writes it.
    let mut state_cache = store::StepCache::default();
    let flush_interval = super::step_cache::flush_interval();
    loop {
        // Give fills and safety work the first opportunity, but reserve one
        // turn for position/quote work under a continuous P0 burst.
        let preferred = match quantum % 8 {
            7 => quotes.try_recv(),
            3 => positions.try_recv(),
            _ => fills.try_recv(),
        };
        let first = preferred
            .or_else(|_| fills.try_recv())
            .or_else(|_| positions.try_recv())
            .or_else(|_| quotes.try_recv());
        let first = match first {
            Ok(event) => event,
            Err(_) => {
                // No event is waiting. What the writer still holds only in memory is
                // saved once it has waited the flush interval, also on a quiet stream.
                let idle = state_cache
                    .next_flush_in(flush_interval)
                    .unwrap_or(Duration::from_secs(3600));
                tokio::select! {
                    biased;
                    // A queue that is closed and drained is left out, and a queue that
                    // closes while the writer waits here sends it round the loop: once
                    // all three are gone the timer is left out too and the loop ends.
                    // The timer alone would keep the writer alive after shutdown.
                    event = fills.recv(), if !(fills.is_closed() && fills.is_empty()) => {
                        match event {
                            Some(event) => event,
                            None => continue,
                        }
                    }
                    event = positions.recv(), if !(positions.is_closed() && positions.is_empty()) => {
                        match event {
                            Some(event) => event,
                            None => continue,
                        }
                    }
                    event = quotes.recv(), if !(quotes.is_closed() && quotes.is_empty()) => {
                        match event {
                            Some(event) => event,
                            None => continue,
                        }
                    }
                    _ = time::sleep(idle), if !(fills.is_closed()
                        && positions.is_closed()
                        && quotes.is_closed()) => {
                        if !store::flush_step_cache(&db.get(), &mut state_cache, false).await {
                            // PostgreSQL is not taking the flush: do not spin on it.
                            time::sleep(Duration::from_secs(1)).await;
                        }
                        continue;
                    }
                    else => break,
                }
            }
        };
        quantum += 1;
        let mut first = first;
        first.dequeued_at = Some(metrics.dequeued(first.lane, first.queued_at));
        let safety_batch = first.safety;
        queue.push(first);
        // Use the existing critical queue's bounded capacity to coalesce a gap
        // affecting many markets. Quotes cannot lengthen this transaction.
        let limit = if safety_batch {
            WRITE_QUEUE
        } else {
            WRITE_BATCH
        };
        while queue.len() < limit {
            let next = if safety_batch {
                fills.try_recv()
            } else {
                fills
                    .try_recv()
                    .or_else(|_| positions.try_recv())
                    .or_else(|_| quotes.try_recv())
            };
            match next {
                Ok(mut event) => {
                    event.dequeued_at = Some(metrics.dequeued(event.lane, event.queued_at));
                    queue.push(event);
                }
                Err(_) => break,
            }
        }
        // A lower-priority book update that waited behind a more recent observation
        // cannot replace the book already handed to the engine.
        last_books.retain(|_, time| time.elapsed() < Duration::from_secs(30));
        queue.sort_by_key(|observation| observation.queued_at);
        let oldest = queue.iter().map(|o| o.queued_at).min().unwrap();
        let mut by_strategy = BTreeMap::<
            Uuid,
            BTreeMap<String, (MarketSnap, Option<i64>, bool, QueueLane, Instant, Instant)>,
        >::new();
        // The newest observation of a market decides whether it is a safety observation.
        let mut safety_by = BTreeMap::<(Uuid, String), bool>::new();
        for observation in queue.drain(..) {
            let lane = observation.lane;
            let enqueued_at = observation.queued_at;
            let dequeued_at = observation.dequeued_at.unwrap_or(enqueued_at);
            for strategy in observation.strategies {
                let market = observation.snap.condition_id.clone();
                let group = by_strategy.entry(strategy).or_default();
                let key = (strategy, market.clone());
                if observation.snap.trades.is_empty()
                    && last_books
                        .get(&key)
                        .is_some_and(|last| *last > observation.queued_at)
                {
                    metrics.coalesced(lane);
                    continue;
                }
                safety_by.insert(key.clone(), observation.safety);
                last_books
                    .entry(key)
                    .and_modify(|last| *last = (*last).max(observation.queued_at))
                    .or_insert(observation.queued_at);
                let old = group.remove(&market);
                let mut snap = observation.snap.clone();
                let mut complete = observation.complete_tape;
                let (lane, enqueued_at, dequeued_at) = if let Some((
                    old,
                    previous_complete,
                    _,
                    previous_lane,
                    previous_enqueued_at,
                    previous_dequeued_at,
                )) = old
                {
                    metrics.coalesced(lane);
                    let mut prints = old
                        .trades
                        .into_iter()
                        .map(|print| (print.id.clone(), print))
                        .collect::<BTreeMap<_, _>>();
                    prints.extend(
                        snap.trades
                            .into_iter()
                            .map(|print| (print.id.clone(), print)),
                    );
                    snap.trades = prints.into_values().collect();
                    snap.trades
                        .sort_by(|a, b| (a.ts, &a.id).cmp(&(b.ts, &b.id)));
                    complete = complete.max(previous_complete);
                    (
                        lane.higher_priority(previous_lane),
                        enqueued_at.min(previous_enqueued_at),
                        if enqueued_at <= previous_enqueued_at {
                            dequeued_at
                        } else {
                            previous_dequeued_at
                        },
                    )
                } else {
                    (lane, enqueued_at, dequeued_at)
                };
                group.insert(
                    market,
                    (
                        snap,
                        complete,
                        observation.websocket,
                        lane,
                        enqueued_at,
                        dequeued_at,
                    ),
                );
            }
        }
        let pool = db.get();
        for (strategy, markets) in by_strategy {
            let ws_sources = markets
                .iter()
                .filter(|(_, (_, _, ws, _, _, _))| *ws)
                .map(|(market, _)| market.clone())
                .collect::<BTreeSet<_>>();
            let safety = markets
                .keys()
                .filter(|market| safety_by.get(&(strategy, (*market).clone())) == Some(&true))
                .cloned()
                .collect::<BTreeSet<_>>();
            let complete = markets
                .iter()
                .filter_map(|(market, (_, complete, _, _, _, _))| {
                    complete.map(|ts| (market.clone(), ts))
                })
                .collect::<BTreeMap<_, _>>();
            let prepared = markets
                .into_values()
                .map(|(snap, _, _, lane, enqueued_at, dequeued_at)| {
                    (snap, lane, enqueued_at, dequeued_at)
                })
                .collect::<Vec<_>>();
            let snaps = prepared
                .iter()
                .map(|(snap, _, _, _)| snap.clone())
                .collect::<Vec<_>>();
            match store::apply_live_market_events(
                &pool,
                strategy,
                &snaps,
                &complete,
                &books,
                &ws_sources,
                &safety,
                technical_reduce_only(),
                &mut state_cache,
            )
            .await
            {
                Ok(outcome) => {
                    let transaction_ms = outcome.db_work_ms.saturating_add(outcome.commit_ms);
                    let oldest_ms = oldest.elapsed().as_millis() as u64;
                    tracing::debug!(%strategy, markets = snaps.len(), fills = outcome.report.new_fills.len(),
                        merges = outcome.report.new_merges.len(), apply_ms = transaction_ms,
                        deferred_markets = outcome.deferred.len(), "gdsm event batch committed");
                    for (_, lane, queued_at, dequeued_at) in &prepared {
                        metrics.completed(
                            *lane,
                            *queued_at,
                            *dequeued_at,
                            outcome.db_work_ms,
                            outcome.commit_ms,
                            snaps.len(),
                        );
                    }
                    for (snap, lane, queued_at, _) in prepared
                        .iter()
                        .filter(|(snap, _, _, _)| outcome.deferred.contains(&snap.condition_id))
                    {
                        metrics.result_deferred(*lane);
                        if feedback
                            .send(WriterResult::Deferred(Observation {
                                strategies: vec![strategy],
                                complete_tape: complete.get(&snap.condition_id).copied(),
                                websocket: ws_sources.contains(&snap.condition_id),
                                safety: safety.contains(&snap.condition_id),
                                snap: snap.clone(),
                                queued_at: *queued_at,
                                dequeued_at: None,
                                lane: *lane,
                            }))
                            .await
                            .is_err()
                        {
                            metrics.lost(*lane);
                            return;
                        }
                    }
                    if feedback
                        .send(WriterResult::Committed {
                            oldest_ms,
                            transaction_ms,
                            book_age_ms: outcome.book_age_ms,
                        })
                        .await
                        .is_err()
                    {
                        for (_, lane, _, _) in &prepared {
                            metrics.lost(*lane);
                        }
                        return;
                    }
                }
                Err(error) => {
                    tracing::warn!(%strategy, error = %crate::security::redact(&error), "gdsm event batch failed");
                    if error != "strategy is not running"
                        && error != "gdsm market observations no longer belong to this strategy"
                    {
                        time::sleep(Duration::from_millis(100)).await;
                        for (snap, lane, queued_at, _) in &prepared {
                            metrics.retry(*lane);
                            let observation = Observation {
                                strategies: vec![strategy],
                                complete_tape: complete.get(&snap.condition_id).copied(),
                                websocket: ws_sources.contains(&snap.condition_id),
                                safety: safety.contains(&snap.condition_id),
                                snap: snap.clone(),
                                queued_at: *queued_at,
                                dequeued_at: None,
                                lane: *lane,
                            };
                            if feedback
                                .send(WriterResult::Retry(observation))
                                .await
                                .is_err()
                            {
                                metrics.lost(*lane);
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
    // The queues are closed (shutdown): save what is still held only in memory.
    store::flush_step_cache(&db.get(), &mut state_cache, true).await;
}

pub async fn run_event_execution(
    db: LivePool,
    client: PublicClient,
    data_api: String,
    mut settings: EventExecutionSettings,
    mut shutdown: watch::Receiver<bool>,
) {
    settings.hard_markets = settings.hard_markets.min(DEFAULT_TECHNICAL_MAX_MARKETS);
    ADMISSION.get_or_init(|| RwLock::new(AdmissionStatus::default()));
    let admitted = ADMITTED.get_or_init(Notify::new);
    let books = SharedBooks::default();
    let safety_wake = Arc::new(Notify::new());
    let mut shards = Shards::default();
    let mut capacity = Capacity::new(&settings);
    let mut registry = BTreeMap::<String, MarketRoute>::new();
    let mut work = BTreeMap::<String, MarketWork>::new();
    let mut token_map = BTreeMap::<String, BTreeSet<String>>::new();
    let (fill_tx, fills) = mpsc::channel(WRITE_QUEUE);
    let (position_tx, positions) = mpsc::channel(WRITE_QUEUE / 2);
    let (quote_tx, quotes) = mpsc::channel(WRITE_QUEUE / 2);
    let (feedback, mut results) = mpsc::channel(WRITE_QUEUE);
    let metrics = Arc::new(QueueMetrics::new());
    let writer = tokio::spawn(writer(
        db.clone(),
        books.clone(),
        fills,
        positions,
        quotes,
        feedback,
        metrics.clone(),
    ));
    let mut tapes = FuturesUnordered::new();
    let mut fallbacks = FuturesUnordered::new();
    let mut in_flight = BTreeSet::new();
    let mut listings = time::interval(Duration::from_secs(2));
    let mut pulse = time::interval(Duration::from_millis(100));
    let mut diagnostics = time::interval(Duration::from_secs(5));
    let mut lag = 0;
    let mut lag_observed_at = None;
    let mut samples = VecDeque::<(Instant, (u64, u64))>::with_capacity(512);
    let mut book_ages = VecDeque::<(Instant, u64)>::with_capacity(512);
    let mut feed_lags = VecDeque::<(Instant, u64)>::with_capacity(512);
    let mut route_reader = JoinSet::<Result<BTreeMap<String, MarketRoute>, String>>::new();
    let mut latest_routes = None;
    let mut resources = ResourcePressure::default();
    loop {
        let refresh = tokio::select! {
            _ = shutdown.changed() => break,
            _ = listings.tick() => true,
            _ = admitted.notified() => true,
            _ = pulse.tick() => false,
            _ = safety_wake.notified() => false,
            _ = diagnostics.tick() => {
                let percentiles = |metric: fn(&(u64, u64)) -> u64| {
                    let mut values = samples.iter().map(|(_, sample)| metric(sample)).collect::<Vec<_>>();
                    values.sort_unstable();
                    [50, 95, 99].map(|p| values.get((values.len() * p).div_ceil(100).saturating_sub(1)).copied())
                };
                let mut ages = book_ages.iter().map(|(_, age)| *age).collect::<Vec<_>>();
                ages.sort_unstable();
                let decision_age = [50, 95, 99].map(|p|
                    ages.get((ages.len() * p).div_ceil(100).saturating_sub(1)).copied());
                let mut lags = feed_lags.iter().map(|(_, lag)| *lag).collect::<Vec<_>>();
                lags.sort_unstable();
                let feed_lag = [50, 95, 99].map(|p|
                    lags.get((lags.len() * p).div_ceil(100).saturating_sub(1)).copied());
                let cache = books.lock().unwrap();
                let queue_metrics = metrics.snapshot();
                tracing::info!(markets = registry.len(), required = registry.values().filter(|r| r.required()).count(),
                    tokens = token_map.len(), soft = capacity.soft, hard = settings.hard_markets,
                    p0_pending = WRITE_QUEUE - fill_tx.capacity(),
                    p1_pending = WRITE_QUEUE / 2 - position_tx.capacity(),
                    p2_pending = WRITE_QUEUE / 2 - quote_tx.capacity(), lag_ms = lag,
                    batch_queue_to_commit_ms = ?percentiles(|s| s.0),
                    transaction_ms = ?percentiles(|s| s.1),
                    decision_book_age_ms = ?decision_age,
                    book_feed_lag_ms = ?feed_lag,
                    deferred_print_markets = work.values().filter(|market| !market.tape.is_empty()).count(),
                    cpu_quota_fraction = resources.cpu, memory_limit_fraction = resources.memory,
                    queue_metrics = %serde_json::to_string(&queue_metrics).unwrap_or_default(),
                    persistence = %super::step_cache::metrics_snapshot(),
                    reject_new_risk = capacity.reject_new_risk,
                    gaps = cache.gaps, reconnects = cache.reconnects,
                    recovering = work.values().filter(|market| market.recovering_since.is_some()).count(),
                    recoveries_started = RECOVERY.started.load(Ordering::Relaxed),
                    recoveries_completed = RECOVERY.recovered.load(Ordering::Relaxed),
                    recoveries_expired = RECOVERY.expired.load(Ordering::Relaxed),
                    held_observations = RECOVERY.held_observations.load(Ordering::Relaxed),
                    rest_books = RECOVERY.rest_books.load(Ordering::Relaxed),
                    rest_failures = RECOVERY.rest_failures.load(Ordering::Relaxed),
                    book_clocks_reconciled = RECOVERY.clocks_reconciled.load(Ordering::Relaxed),
                    stale_snapshots_rejected = RECOVERY.stale_snapshots_rejected.load(Ordering::Relaxed),
                    "gdsm market data capacity");
                false
            }
            result = results.recv() => {
                match result {
                    Some(WriterResult::Committed { oldest_ms, transaction_ms, book_age_ms }) => {
                        lag = oldest_ms;
                        let observed_at = Instant::now();
                        lag_observed_at = Some(observed_at);
                        if samples.len() == 512 {
                            samples.pop_front();
                        }
                        samples.push_back((observed_at, (oldest_ms, transaction_ms)));
                        for age in book_age_ms {
                            if book_ages.len() == 512 {
                                book_ages.pop_front();
                            }
                            book_ages.push_back((observed_at, age));
                        }
                    },
                    Some(WriterResult::Retry(failed)) => {
                        lag = failed.queued_at.elapsed().as_millis() as u64;
                        lag_observed_at = Some(Instant::now());
                        if let Some(item) = work.get_mut(&failed.snap.condition_id) {
                            item.dirty = true;
                            item.complete = item.complete.max(failed.complete_tape);
                            item.tape.extend(failed.snap.trades.into_iter().map(|print| (print.id.clone(), print)));
                        }
                    }
                    Some(WriterResult::Deferred(event)) => {
                        if let Some(item) = work.get_mut(&event.snap.condition_id) {
                            // Look at the market again shortly: its book may be confirmed
                            // by then, or its recovery window may have run out.
                            item.next_stale_check
                                .get_or_insert(Instant::now() + Duration::from_secs(1));
                            item.complete = item.complete.max(event.complete_tape);
                            item.tape.extend(event.snap.trades.into_iter().map(|print| (print.id.clone(), print)));
                        }
                    }
                    None => break,
                }
                false
            }
            Some(result) = route_reader.join_next(), if !route_reader.is_empty() => {
                match result {
                    Ok(Ok(routes)) => latest_routes = Some(routes),
                    Ok(Err(error)) => tracing::warn!(error = %crate::security::redact(&error), "gdsm market registry refresh failed"),
                    Err(error) => tracing::warn!(%error, "gdsm market registry task failed"),
                }
                false
            }
            Some(Acquisition::Tape(id, prints, complete)) = tapes.next(), if !tapes.is_empty() => {
                in_flight.remove(&id);
                if let Some(item) = work.get_mut(&id) {
                    item.tape.extend(prints.into_iter().map(|print| (print.id.clone(), print)));
                    item.complete = complete;
                    item.dirty = true;
                }
                false
            }
            Some(Acquisition::Books(id, fallback)) = fallbacks.next(), if !fallbacks.is_empty() => {
                if let Some(item) = work.get_mut(&id) {
                    // A failed read does not erase the last book: that one expires by its
                    // own age.
                    if fallback.is_some() {
                        RECOVERY.rest_books.fetch_add(1, Ordering::Relaxed);
                        item.fallback = fallback;
                    } else {
                        RECOVERY.rest_failures.fetch_add(1, Ordering::Relaxed);
                    }
                    item.dirty = true;
                }
                false
            }
        };
        if *shutdown.borrow() {
            break;
        }
        if !crate::worker_lease::held() {
            latest_routes = None;
            continue;
        }
        if refresh {
            resources.sample();
            let now = Instant::now();
            expire_pressure_samples(&mut samples, now);
            expire_pressure_samples(&mut book_ages, now);
            for lag in books.lock().unwrap().take_feed_lags() {
                if feed_lags.len() == FEED_LAG_WINDOW_SAMPLES {
                    feed_lags.pop_front();
                }
                feed_lags.push_back((now, lag));
            }
            expire_pressure_samples(&mut feed_lags, now);
            let recent_lag = lag > 1_500
                && lag_observed_at
                    .is_some_and(|at| now.saturating_duration_since(at) < COMMIT_PRESSURE_WINDOW);
            let sustained_db = samples.len() >= 20
                && samples.iter().filter(|(_, (_, ms))| *ms > 500).count() * 20 > samples.len();
            let sustained_books = sustained_book_pressure(feed_lags.iter().map(|(_, lag)| *lag));
            let queue_snapshot = metrics.snapshot();
            let lane_pressure = queue_snapshot.iter().any(|lane| lane.utilization >= 0.90);
            let processing_pressure = resources.overloaded()
                || sustained_db
                || sustained_books
                || lane_pressure
                || recent_lag;
            let sustained_pressure = metrics.sustained_pressure()
                || resources.overloaded()
                || sustained_db
                || sustained_books
                || (recent_lag && samples.len() >= 20);
            capacity.observe(processing_pressure, sustained_pressure, now);
            if route_reader.is_empty() {
                let db = db.clone();
                route_reader.spawn(async move { routes(&db.get()).await });
            }
        }
        let registry_refreshed = latest_routes.is_some();
        if let Some(all) = latest_routes.take() {
            registry = choose_routes(all, &registry, capacity.soft);
            work.retain(|id, _| registry.contains_key(id));
            token_map.clear();
            for (id, route) in &registry {
                work.entry(id.clone()).or_insert_with(|| MarketWork {
                    first_monitored_at: Some(Instant::now()),
                    dirty: route.required(),
                    ..MarketWork::default()
                });
                for token in [&route.market.yes_token, &route.market.no_token] {
                    token_map
                        .entry(token.clone())
                        .or_default()
                        .insert(id.clone());
                }
            }
            shards.reconcile(
                &token_map.keys().cloned().collect(),
                &settings.websocket,
                &books,
                &safety_wake,
            );
        }
        if refresh || registry_refreshed {
            *ADMISSION.get().unwrap().write().unwrap() = AdmissionStatus {
                monitored: registry.keys().cloned().collect(),
                soft: capacity.soft,
                overload: capacity.reject_new_risk || registry.len() > settings.hard_markets,
            };
        }
        let (dirty, hints) = {
            let mut cache = books.lock().unwrap();
            (
                std::mem::take(&mut cache.dirty),
                std::mem::take(&mut cache.trade_hints),
            )
        };
        for (tokens, hint) in [(dirty, false), (hints, true)] {
            for market in tokens
                .iter()
                .filter_map(|token| token_map.get(token))
                .flatten()
            {
                let item = work.get_mut(market).unwrap();
                if hint {
                    let sooner = Instant::now() + Duration::from_millis(250);
                    if item.next_tape.is_some_and(|deadline| deadline > sooner) {
                        item.next_tape = Some(sooner);
                    }
                } else {
                    item.dirty = true;
                }
            }
        }

        let now = Instant::now();
        let now_secs = Utc::now().timestamp();
        let mut priorities = work
            .iter()
            .map(|(market, item)| {
                // Earliest due within each class. Periodic reconciliation still gives quiet
                // markets a bounded chance to advance in a hot market's trade burst.
                (
                    item.next_tape
                        .is_some_and(|at| now.saturating_duration_since(at) >= TAPE_INTERVAL),
                    registry[market].required(),
                    item.next_tape,
                    market.clone(),
                )
            })
            .collect::<Vec<_>>();
        priorities.sort_by_key(|(late, required, deadline, market)| {
            // Complete the initial mandatory pass before overdue repeat
            // polling can occupy every Data API permit.
            (
                !(*required && deadline.is_none()),
                !late,
                !required,
                *deadline,
                market.clone(),
            )
        });
        for (_, _, _, id) in priorities {
            let route = &registry[&id];
            let item = work.get_mut(&id).unwrap();
            if tapes.len() < TAPE_WORKERS
                && item.next_tape.is_none_or(|at| at <= now)
                && !in_flight.contains(&id)
                && item.tape.len() < 5_000
            {
                item.next_tape = Some(
                    now + if route.required() {
                        TAPE_INTERVAL
                    } else {
                        Duration::from_secs(45)
                    },
                );
                in_flight.insert(id.clone());
                let client = client.clone();
                let data_api = data_api.clone();
                let market = route.market.clone();
                let id = id.clone();
                tapes.push(async move {
                    let (prints, complete) =
                        runtime::read_execution_tape(client.http_client(), &data_api, &market)
                            .await;
                    Acquisition::Tape(id, prints, complete)
                });
            }
            if fallbacks.len() < FALLBACK_WORKERS && item.next_fallback.is_none_or(|at| at <= now) {
                let now_us = Utc::now().timestamp_micros();
                let ws_current = {
                    let cache = books.lock().unwrap();
                    [&route.market.yes_token, &route.market.no_token]
                        .into_iter()
                        .all(|token| cache.current(token, now_us, 12_000_000))
                };
                if ws_current {
                    item.next_fallback = Some(now + Duration::from_secs(1));
                } else {
                    item.next_fallback = Some(
                        now + if item.recovering_since.is_some() {
                            RECOVERY_FALLBACK_INTERVAL
                        } else {
                            Duration::from_secs(10)
                        },
                    );
                    let client = client.clone();
                    let market = route.market.clone();
                    let id = id.clone();
                    fallbacks.push(async move {
                        let (yes, no) = tokio::join!(
                            runtime::execution_fallback_book(&client, &market.yes_token),
                            runtime::execution_fallback_book(&client, &market.no_token),
                        );
                        let pair = yes.zip(no).and_then(|(yes, no)| {
                            let ts = yes.timestamp_secs?.min(no.timestamp_secs?);
                            let observed = yes.completed_at_ms.min(no.completed_at_ms) * 1000;
                            runtime::note_token_minimum(&market.yes_token, yes.book.min_order_size);
                            runtime::note_token_minimum(&market.no_token, no.book.min_order_size);
                            Some(FallbackBook {
                                yes: runtime::fetch_to_book(&yes),
                                no: runtime::fetch_to_book(&no),
                                exchange_ts: ts,
                                confirmed_ts: runtime::venue_confirmation(
                                    yes.served_at_secs,
                                    no.served_at_secs,
                                    Utc::now().timestamp(),
                                ),
                                received_us: observed,
                            })
                        });
                        Acquisition::Books(id, pair)
                    });
                }
            }
            if item
                .next_stale_check
                .is_some_and(|deadline| deadline <= now)
            {
                item.dirty = true;
                item.next_stale_check = None;
            }
            if item.dirty && (route.required() || !item.tape.is_empty() || item.next_tape.is_some())
            {
                let (snap, websocket) = build_snap(route, item, &books);
                let usable = snap.data_ok
                    && (now_secs - snap.book_ts <= 15
                        || (snap.venue_confirmed_ts >= snap.book_ts
                            && now_secs - snap.venue_confirmed_ts <= 15));
                // A mandatory market's safety check must not wait for its first
                // Data API permit. Give its two initial book snapshots a brief
                // chance to arrive before treating an unseen book as a gap.
                if !usable
                    && item.last_yes_mid.is_none()
                    && item
                        .first_monitored_at
                        .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
                {
                    continue;
                }
                // Losing the transport says nothing about the orders resting on this
                // market. They stay for a bounded time while the stream reconnects and
                // REST is asked for the book. The market is not stepped meanwhile, so
                // nothing is quoted, repriced or filled on unconfirmed data; its
                // prints wait in `tape` and are matched once the book is confirmed.
                match recovery_action(
                    &mut item.recovering_since,
                    &mut item.recovery_expired,
                    usable,
                    route.required(),
                    now,
                ) {
                    RecoveryAction::Step => {}
                    RecoveryAction::Hold => {
                        item.dirty = false;
                        item.next_stale_check = Some(now + Duration::from_secs(1));
                        if item
                            .next_fallback
                            .is_none_or(|at| at > now + RECOVERY_FALLBACK_INTERVAL)
                        {
                            item.next_fallback = Some(now + Duration::from_millis(100));
                        }
                        continue;
                    }
                }
                let mid = snap.yes.microprice();
                let moving_book = item
                    .last_yes_mid
                    .zip(mid)
                    .is_some_and(|(previous, next)| previous != next);
                let lane =
                    if !usable || moving_book || !snap.trades.is_empty() || item.complete.is_some()
                    {
                        QueueLane::P0
                    } else if route.required() {
                        QueueLane::P1
                    } else {
                        QueueLane::P2
                    };
                let sender = match lane {
                    QueueLane::P0 => &fill_tx,
                    QueueLane::P1 => &position_tx,
                    QueueLane::P2 => &quote_tx,
                };
                let Ok(permit) = sender.try_reserve() else {
                    metrics.backpressure_deferred(lane);
                    capacity.observe(true, false, Instant::now());
                    if let Some(admission) = ADMISSION.get() {
                        admission.write().unwrap().overload = true;
                    }
                    item.dirty = true;
                    continue;
                };
                let complete_tape = if usable { item.complete } else { None };
                if usable {
                    item.tape.clear();
                    item.complete = None;
                }
                item.dirty = false;
                item.last_yes_mid = mid;
                metrics.enqueued(lane);
                item.next_stale_check = usable.then(|| {
                    let evidence = snap.book_ts.max(snap.venue_confirmed_ts);
                    let until = (evidence + 16).saturating_sub(now_secs).clamp(1, 16);
                    now + Duration::from_secs(until as u64)
                });
                permit.send(Observation {
                    strategies: route.strategies.keys().copied().collect(),
                    snap,
                    complete_tape,
                    queued_at: now,
                    dequeued_at: None,
                    lane,
                    websocket,
                    safety: !usable,
                });
            }
        }
    }
    drop(fill_tx);
    drop(position_tx);
    drop(quote_tx);
    let mut recovery_prints: usize = work.values().map(|market| market.tape.len()).sum();
    while let Some(outcome) = results.recv().await {
        if let WriterResult::Retry(event) | WriterResult::Deferred(event) = outcome {
            recovery_prints += event.snap.trades.len();
        }
    }
    let _ = writer.await;
    if recovery_prints > 0 {
        tracing::warn!(
            prints = recovery_prints,
            "gdsm shutdown left prints for REST reconciliation"
        );
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_market_without_a_confirmed_book_keeps_its_orders_for_the_recovery_window_only() {
        let start = Instant::now();
        let (mut since, mut expired) = (None, false);
        // First and second legs alike: `required` is all the decision knows.
        assert_eq!(
            recovery_action(&mut since, &mut expired, false, true, start),
            RecoveryAction::Hold
        );
        assert_eq!(since, Some(start));
        // Further failures (REST errors, more reconnects) do not restart the window.
        for secs in [1, 5, 15, 29] {
            let now = start + Duration::from_secs(secs);
            assert_eq!(
                recovery_action(&mut since, &mut expired, false, true, now),
                RecoveryAction::Hold
            );
            assert_eq!(since, Some(start));
        }
        // The window is over: the observation goes to the engine, which cancels.
        let late = start + BOOK_RECOVERY_WINDOW;
        assert_eq!(
            recovery_action(&mut since, &mut expired, false, true, late),
            RecoveryAction::Step
        );
        assert!(expired);
        assert_eq!(
            recovery_action(
                &mut since,
                &mut expired,
                false,
                true,
                late + Duration::from_secs(60)
            ),
            RecoveryAction::Step
        );
        // A confirmed book ends the episode; the next loss gets a full window again.
        let back = late + Duration::from_secs(90);
        assert_eq!(
            recovery_action(&mut since, &mut expired, true, true, back),
            RecoveryAction::Step
        );
        assert_eq!((since, expired), (None, false));
        assert_eq!(
            recovery_action(
                &mut since,
                &mut expired,
                false,
                true,
                back + Duration::from_secs(1)
            ),
            RecoveryAction::Hold
        );
    }

    #[test]
    fn a_short_reconnect_ends_without_a_safety_observation() {
        let start = Instant::now();
        let (mut since, mut expired) = (None, false);
        assert_eq!(
            recovery_action(&mut since, &mut expired, false, true, start),
            RecoveryAction::Hold
        );
        assert_eq!(
            recovery_action(
                &mut since,
                &mut expired,
                true,
                true,
                start + Duration::from_secs(4)
            ),
            RecoveryAction::Step
        );
        assert_eq!((since, expired), (None, false));
    }

    #[test]
    fn a_market_with_nothing_to_protect_is_not_held() {
        let (mut since, mut expired) = (None, false);
        assert_eq!(
            recovery_action(&mut since, &mut expired, false, false, Instant::now()),
            RecoveryAction::Step
        );
        assert_eq!((since, expired), (None, false));
    }

    #[test]
    fn the_recovery_window_is_bounded_and_covers_several_recovery_attempts() {
        // Reconnect backoff tops out at 15 s with a 5 s connect timeout; a REST book has
        // an 8 s timeout. The window fits one worst case of each and stays under a minute
        // of unconfirmed resting together with the 15 s book age limit.
        assert!(BOOK_RECOVERY_WINDOW >= Duration::from_secs(8 + 15));
        assert!(BOOK_RECOVERY_WINDOW.as_micros() as i64 + BOOK_MAX_AGE_US <= 60_000_000);
        assert!(BOOK_RECOVERY_WINDOW >= RECOVERY_FALLBACK_INTERVAL * 5);
    }
    use super::*;

    #[test]
    fn capacity_keeps_mandatory_markets_above_the_limit() {
        let mk = |id: &str, held| MarketRoute {
            market: ListedMarket {
                condition_id: id.into(),
                event_group: id.into(),
                title: id.into(),
                yes_token: format!("{id}-yes"),
                no_token: format!("{id}-no"),
                end_ts: 0,
                tags: vec![],
                neg_risk: false,
                closed: false,
            },
            strategies: BTreeMap::from([(Uuid::nil(), held)]),
        };
        let selected = choose_routes(
            BTreeMap::from([
                ("flat".into(), mk("flat", false)),
                ("old".into(), mk("old", true)),
                ("cancel".into(), mk("cancel", true)),
            ]),
            &BTreeMap::new(),
            1,
        );
        assert_eq!(
            selected.keys().map(String::as_str).collect::<Vec<_>>(),
            ["cancel", "old"]
        );
    }

    #[test]
    fn certified_capacity_recovers_gradually_after_stability() {
        let mut capacity = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 200,
        });
        let start = Instant::now();
        assert_eq!(capacity.soft, 100);
        for minute in 1..=25 {
            capacity.observe(false, false, start + Duration::from_secs(minute * 60));
        }
        assert_eq!(capacity.soft, 200);
    }

    #[test]
    fn capacity_has_hysteresis_and_is_bounded_by_certification() {
        let mut c = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 80,
        });
        let start = Instant::now();
        assert_eq!(c.soft, 80);
        c.observe(true, false, start + Duration::from_secs(5));
        assert!(c.reject_new_risk);
        assert_eq!(c.soft, 80);
        c.observe(false, true, start + Duration::from_secs(5));
        c.observe(false, true, start + Duration::from_secs(34));
        assert_eq!(c.soft, 80);
        c.observe(false, true, start + Duration::from_secs(35));
        assert_eq!(c.soft, 72);
        c.observe(false, false, start + Duration::from_secs(60));
        assert!(c.reject_new_risk);
        for minute in 2..=20 {
            c.observe(false, false, start + Duration::from_secs(minute * 60));
        }
        assert_eq!(c.soft, 80);
        assert!(!c.reject_new_risk);
    }

    /// PAPER run 2026-12-16: four quiet markets, commits in ~30 ms, and decisions on books
    /// that had not changed for up to 13 s kept new risk paused for most of an hour.
    #[test]
    fn timely_book_updates_are_not_pressure() {
        assert!(!sustained_book_pressure([80u64; 200].into_iter()));
        assert!(!sustained_book_pressure(Vec::<u64>::new().into_iter()));
    }

    #[test]
    fn late_book_delivery_is_pressure() {
        let mut lags = vec![80u64; 97];
        lags.extend([2_500, 3_000, 9_000]);
        assert!(sustained_book_pressure(lags.iter().copied()));
        // Exactly 1 % late is tolerated; fewer than 20 samples decide nothing.
        let mut one = vec![80u64; 99];
        one.push(5_000);
        assert!(!sustained_book_pressure(one.iter().copied()));
        assert!(!sustained_book_pressure([9_000u64; 19].into_iter()));
        assert!(sustained_book_pressure([9_000u64; 20].into_iter()));
    }

    #[test]
    fn a_fresh_commit_does_not_keep_old_overload_samples_alive() {
        let start = Instant::now();
        let later = start + COMMIT_PRESSURE_WINDOW;
        let mut samples = VecDeque::from([(start, 800), (later, 30)]);
        expire_pressure_samples(&mut samples, later);
        assert_eq!(samples, [(later, 30)]);
    }

    #[test]
    fn intermittent_pressure_pauses_admission_without_shrinking_capacity() {
        let mut c = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 200,
        });
        let start = Instant::now();
        for sec in [0, 10, 20, 30, 40, 50] {
            c.observe(true, false, start + Duration::from_secs(sec));
            c.observe(false, false, start + Duration::from_secs(sec + 1));
        }
        assert_eq!(c.soft, 100);
        assert!(c.reject_new_risk);
        c.observe(false, false, start + Duration::from_secs(111));
        assert!(!c.reject_new_risk);
    }

    #[test]
    fn capacity_pressure_never_reduces_below_baseline() {
        let mut c = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 200,
        });
        let start = Instant::now();
        for sec in 0..20_000 {
            c.observe(false, true, start + Duration::from_secs(sec));
        }
        assert_eq!(c.soft, CAPACITY_FLOOR);
    }

    #[test]
    fn capacity_floor_never_exceeds_a_smaller_certified_limit() {
        let mut c = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 10,
        });
        let start = Instant::now();
        for sec in 0..100 {
            c.observe(false, true, start + Duration::from_secs(sec));
        }
        assert_eq!(c.soft, 10);
    }

    #[test]
    fn downshift_and_recovery_respect_the_adjustment_cooldown() {
        let mut c = Capacity::new(&EventExecutionSettings {
            websocket: "test".into(),
            hard_markets: 200,
            certified_markets: 200,
        });
        let start = Instant::now();
        c.observe(false, true, start);
        c.observe(false, true, start + Duration::from_secs(30));
        assert_eq!(c.soft, 90);
        c.observe(false, true, start + Duration::from_secs(74));
        assert_eq!(c.soft, 90);
        c.observe(false, true, start + Duration::from_secs(75));
        assert_eq!(c.soft, 81);

        c.observe(false, false, start + Duration::from_secs(76));
        c.observe(false, false, start + Duration::from_secs(136));
        assert_eq!(c.soft, 86);
        c.observe(false, false, start + Duration::from_secs(180));
        assert_eq!(c.soft, 86);
        c.observe(false, false, start + Duration::from_secs(181));
        assert_eq!(c.soft, 91);
    }

    #[test]
    fn lane_metrics_keep_p0_p1_and_p2_accounting_separate() {
        let metrics = QueueMetrics::new();
        let lanes = [QueueLane::P0, QueueLane::P1, QueueLane::P2];
        for lane in lanes {
            let queued_at = Instant::now() - Duration::from_millis(10);
            metrics.enqueued(lane);
            metrics.backpressure_deferred(lane);
            metrics.retry(lane);
            metrics.coalesced(lane);
            let dequeued_at = metrics.dequeued(lane, queued_at);
            metrics.completed(lane, queued_at, dequeued_at, 3, 1, 1);
        }
        let snapshots = metrics.snapshot();
        for (index, lane) in lanes.into_iter().enumerate() {
            let snapshot = &snapshots[index];
            assert_eq!(snapshot.depth, 0);
            assert!(snapshot.queue_wait_p50_p95_p99_ms[0].is_some());
            assert!(snapshot.processing_p50_p95_p99_ms[0].is_some());
            assert_eq!(snapshot.db_work_p50_p95_p99_ms, [Some(3); 3]);
            assert_eq!(snapshot.commit_p50_p95_p99_ms, [Some(1); 3]);
            assert!(snapshot.end_to_end_p50_p95_p99_ms[0] >= snapshot.queue_wait_p50_p95_p99_ms[0]);
            assert_eq!(snapshot.backpressure_deferrals, 1);
            assert_eq!(snapshot.retries, 1);
            assert_eq!(snapshot.coalesced, 1);
            assert_eq!(snapshot.lost, 0);
            assert_eq!(metrics.lane(lane).enqueued.load(Ordering::Relaxed), 1);
        }
    }

    /// Shutdown closes the three queues. The idle flush timer must not keep the writer
    /// alive after that: the runtime awaits this task before it returns.
    #[tokio::test]
    async fn writer_ends_when_its_queues_are_closed() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let (fills_tx, fills) = mpsc::channel::<Observation>(1);
        let (positions_tx, positions) = mpsc::channel::<Observation>(1);
        let (quotes_tx, quotes) = mpsc::channel::<Observation>(1);
        let (feedback, _results) = mpsc::channel(1);
        let task = tokio::spawn(writer(
            LivePool::fixed(pool),
            SharedBooks::default(),
            fills,
            positions,
            quotes,
            feedback,
            Arc::new(QueueMetrics::new()),
        ));
        // The writer is idle, waiting on its queues and the flush timer.
        time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished());
        drop((fills_tx, positions_tx, quotes_tx));
        time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the writer kept running after its queues were closed")
            .unwrap();
    }
}

#[cfg(test)]
#[path = "event_runtime_db_tests.rs"]
mod db_tests;
