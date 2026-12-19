//! Live-feed paper tick. Reads public books and prints. Never places an exchange order.
//! A failed book fetch skips that market for the tick. It does not invent a fill.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::time::Instant;

use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgPool;

use crate::polymarket::http::{BookBatch, BookFetch, PublicClient};

use super::engine::{screen_meta, Book, Leg, Level, MarketSnap, Print};
use super::store::{self, ListedMarket, Persisted};

#[derive(Clone, Debug)]
pub struct SnapMiss {
    pub condition_id: String,
    pub error: String,
    pub elapsed_ms: u128,
}

#[derive(Clone, Debug)]
pub struct SnapTiming {
    pub condition_id: String,
    pub book_ms: u128,
    pub trade_ms: u128,
    pub trades: usize,
    pub trade_error: Option<String>,
    pub trade_pages: u64,
    pub trade_saturated: bool,
}

/// One CLOB book read, kept with the snap it produced so every freshness and
/// cancel decision can be traced to the exact response behind it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BookObservation {
    pub token_id: String,
    /// `batch` (`POST /books`) or `single` (`GET /book` fallback).
    pub source: &'static str,
    pub requested_at_ms: i64,
    pub completed_at_ms: i64,
    pub book_ts_ms: Option<i64>,
    pub hash: Option<String>,
    /// Venue `Date` of an uncached response, in seconds. `None` when cached or absent.
    pub venue_served_at: Option<i64>,
    pub cache_status: Option<String>,
}

/// Every read behind one market's snap (or its miss).
#[derive(Clone, Debug, serde::Serialize)]
pub struct MarketObservation {
    pub condition_id: String,
    pub yes: Option<BookObservation>,
    pub no: Option<BookObservation>,
    pub trades_requested_at_ms: i64,
    pub trades_completed_at_ms: i64,
    pub trades: usize,
    pub trade_error: Option<String>,
    pub trade_pages: u64,
    pub trade_saturated: bool,
    /// `ok`, or why no snap was built.
    pub validation: String,
}

/// Pass-level accounting for one collection.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct CollectStats {
    pub markets: usize,
    pub total_ms: u64,
    pub trades_ms: u64,
    pub books_ms: u64,
    pub trade_requests: u64,
    pub trade_errors: u64,
    pub trade_retries: u64,
    /// Data API pages read and requests whose sampling cap was reached.
    pub trade_pages: u64,
    pub trade_saturated: u64,
    pub trade_oldest_age_max_secs: i64,
    /// Longest wait for a Data API rate slot.
    pub trade_queue_wait_ms_max: u64,
    /// Longest wait for a process-wide venue permit.
    pub permit_wait_ms_max: u64,
    pub book_tokens: usize,
    pub book_batches: u64,
    pub book_batch_failures: u64,
    pub book_fallbacks: u64,
    pub book_misses: u64,
    /// Most venue requests in flight at once, process-wide, during this pass.
    pub peak_in_flight: usize,
}

#[derive(Clone, Debug)]
pub struct CollectedSnaps {
    pub snaps: Vec<MarketSnap>,
    pub misses: Vec<SnapMiss>,
    pub timings: Vec<SnapTiming>,
    /// Wall clock read after the last book and print request returned. The paper
    /// step uses this as its `now`. A clock read before the reads would stamp
    /// placements and cancels earlier than the data they act on.
    pub collected_at: i64,
    /// The same read in milliseconds. Read-to-decision lag is measured against this: the
    /// whole-second `collected_at` made it negative by up to 999 ms (audit 2026-12-11).
    pub collected_at_ms: i64,
    /// One entry per requested market, in request order.
    pub observations: Vec<MarketObservation>,
    pub stats: CollectStats,
}

/// Public venue reads in flight at once, process-wide. The paper loop and the
/// selection loop share it, so neither can flood the venue.
pub(crate) const VENUE_MAX_IN_FLIGHT: usize = 16;
static VENUE_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(VENUE_MAX_IN_FLIGHT);
static DISCOVERY_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static DISCOVERY_NEXT_SLOT: std::sync::Mutex<Option<tokio::time::Instant>> =
    std::sync::Mutex::new(None);
/// Venue `min_order_size` per token from the last book read (2026-12-12). Copied into
/// `EngineState::venue_min_order` before each step (`note_venue_minimums`), so the dust policy
/// uses the exchange's own minimum. Process-local: a fresh worker learns it on its first read.
static VENUE_MIN_ORDER: std::sync::Mutex<BTreeMap<String, Decimal>> =
    std::sync::Mutex::new(BTreeMap::new());

fn remember_venue_min(token: &str, fetch: &BookFetch) {
    let min = fetch.book.min_order_size;
    if min > Decimal::ZERO && !token.is_empty() {
        if let Ok(mut map) = VENUE_MIN_ORDER.lock() {
            map.insert(token.to_string(), min);
        }
    }
}

/// Copies the venue minimum order size of each snapped market's tokens into the engine state.
pub(crate) fn note_venue_minimums(state: &mut super::engine::EngineState, snaps: &[MarketSnap]) {
    let Ok(map) = VENUE_MIN_ORDER.lock() else {
        return;
    };
    for snap in snaps {
        for (leg, token) in [(Leg::Yes, &snap.yes_token), (Leg::No, &snap.no_token)] {
            if let Some(min) = map.get(token.as_str()) {
                state
                    .venue_min_order
                    .insert(super::dust::leg_key(&snap.condition_id, leg), *min);
            }
        }
    }
}

static VENUE_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Markets whose prints are read at once within one pass.
pub(crate) const TRADES_CONCURRENCY: usize = 8;
/// Data API print requests per second, process-wide.
pub(crate) const TRADES_PER_SECOND: u64 = 15;
static TRADES_NEXT_SLOT: std::sync::Mutex<Option<tokio::time::Instant>> =
    std::sync::Mutex::new(None);
/// Tokens per `POST /books` request.
pub(crate) const BOOKS_BATCH_SIZE: usize = 100;
const BOOKS_BATCH_CONCURRENCY: usize = 4;
/// Single-book fallback reads in flight per pass.
const BOOK_FALLBACK_CONCURRENCY: usize = 8;
/// Whole-request budget for one venue read. A slow market fails alone.
pub(crate) const VENUE_REQUEST_TIMEOUT_SECS: u64 = 8;

struct VenuePermit {
    _permit: tokio::sync::SemaphorePermit<'static>,
    _discovery: Option<tokio::sync::SemaphorePermit<'static>>,
}

impl Drop for VenuePermit {
    fn drop(&mut self) {
        VENUE_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Waits for a process-wide venue permit. Returns the permit and the wait in ms.
async fn venue_permit(
    peak: &std::sync::atomic::AtomicUsize,
    discovery: bool,
) -> (VenuePermit, u64) {
    let started = Instant::now();
    let discovery = if discovery {
        Some(
            DISCOVERY_PERMITS
                .acquire()
                .await
                .expect("discovery permits open"),
        )
    } else {
        None
    };
    let permit = VENUE_PERMITS
        .acquire()
        .await
        .expect("venue semaphore is never closed");
    let now = VENUE_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    peak.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
    (
        VenuePermit {
            _permit: permit,
            _discovery: discovery,
        },
        started.elapsed().as_millis() as u64,
    )
}

/// Waits for the next Data API rate slot. Returns the wait in ms.
pub(crate) async fn trades_rate_slot() -> u64 {
    rate_slot(&TRADES_NEXT_SLOT, TRADES_PER_SECOND).await
}

pub(super) async fn discovery_trades_rate_slot() -> u64 {
    let reserved = rate_slot(&DISCOVERY_NEXT_SLOT, 5).await;
    reserved + trades_rate_slot().await
}

async fn rate_slot(lock: &std::sync::Mutex<Option<tokio::time::Instant>>, rate: u64) -> u64 {
    let interval = std::time::Duration::from_millis(1000 / rate);
    let now = tokio::time::Instant::now();
    let slot = {
        let mut next = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = next.map_or(now, |n| n.max(now));
        *next = Some(slot + interval);
        slot
    };
    tokio::time::sleep_until(slot).await;
    slot.saturating_duration_since(now).as_millis() as u64
}

struct PrintsFetch {
    prints: Vec<Print>,
    error: Option<String>,
    requested_at_ms: i64,
    completed_at_ms: i64,
    retries: u64,
    queue_wait_ms: u64,
    permit_wait_ms: u64,
    pages: u64,
    saturated: bool,
    oldest_age_secs: i64,
}

async fn fetch_prints_observed(
    http: &reqwest::Client,
    data_api: &str,
    market: &ListedMarket,
    peak: &std::sync::atomic::AtomicUsize,
    discovery: bool,
) -> PrintsFetch {
    let mut retries = 0u64;
    let mut queue_wait_ms = 0u64;
    let mut permit_wait_ms = 0u64;
    let requested_at_ms = Utc::now().timestamp_millis();
    loop {
        let waited = if discovery {
            discovery_trades_rate_slot().await
        } else {
            trades_rate_slot().await
        };
        queue_wait_ms = queue_wait_ms.max(waited);
        let (permit, waited) = venue_permit(peak, discovery).await;
        permit_wait_ms = permit_wait_ms.max(waited);
        let fetch = fetch_prints(
            http,
            data_api,
            &market.condition_id,
            &market.yes_token,
            &market.no_token,
            discovery,
            TRADE_LOOKBACK_SECS,
            TRADE_MAX_PAGES,
        )
        .await;
        drop(permit);
        // One bounded retry for a throttled, failing or timed-out read.
        if fetch.retryable && retries == 0 {
            retries += 1;
            let jitter = {
                use rand::Rng;
                rand::thread_rng().gen_range(250..=750)
            };
            tokio::time::sleep(std::time::Duration::from_millis(jitter)).await;
            continue;
        }
        return PrintsFetch {
            prints: fetch.prints,
            error: fetch.error,
            requested_at_ms,
            completed_at_ms: Utc::now().timestamp_millis(),
            retries,
            queue_wait_ms,
            permit_wait_ms,
            pages: fetch.pages,
            saturated: fetch.saturated,
            oldest_age_secs: fetch.oldest_age_secs,
        };
    }
}

pub(super) async fn read_execution_tape(
    http: &reqwest::Client,
    data_api: &str,
    market: &ListedMarket,
) -> (Vec<Print>, Option<i64>) {
    let result = fetch_prints_observed(
        http,
        data_api,
        market,
        &std::sync::atomic::AtomicUsize::new(0),
        false,
    )
    .await;
    // The fetch started at this instant. A later HTTP response cannot prove the
    // venue published trades all the way through the response's local timestamp.
    let covered =
        (result.error.is_none() && !result.saturated).then_some(result.requested_at_ms / 1_000);
    (result.prints, covered)
}

pub(super) fn note_token_minimum(token: &str, min: Decimal) {
    if min > Decimal::ZERO {
        if let Ok(mut map) = VENUE_MIN_ORDER.lock() {
            map.insert(token.to_string(), min);
        }
    }
}

pub(super) async fn execution_fallback_book(
    client: &PublicClient,
    token: &str,
) -> Option<BookFetch> {
    let timeout = std::time::Duration::from_secs(VENUE_REQUEST_TIMEOUT_SECS);
    let peak = std::sync::atomic::AtomicUsize::new(0);
    let (_permit, _) = venue_permit(&peak, false).await;
    client.order_book_timed(token, Some(timeout)).await.ok()
}

fn book_observation(token: &str, source: &'static str, fetch: &BookFetch) -> BookObservation {
    BookObservation {
        token_id: token.to_string(),
        source,
        requested_at_ms: fetch.requested_at_ms,
        completed_at_ms: fetch.completed_at_ms,
        book_ts_ms: fetch.timestamp_ms,
        hash: fetch.hash.clone(),
        venue_served_at: fetch.served_at_secs,
        cache_status: fetch.cache_status.clone(),
    }
}

/// Public books and prints for a paper tick.
///
/// Prints are read first, concurrently and rate limited. Books are read last, in
/// `POST /books` batches with a per-token `GET /book` fallback, so they are the
/// newest data when the step runs. Each request has its own timeout: a slow or
/// failed market becomes a miss and does not hold up the others. Reads only;
/// order state is changed afterwards, in one locked step per strategy.
pub async fn collect_snaps(
    client: &PublicClient,
    data_api: &str,
    markets: &[ListedMarket],
    now: i64,
    prev_mids: &BTreeMap<String, Decimal>,
) -> CollectedSnaps {
    collect_snaps_with_lane(client, data_api, markets, now, prev_mids, false).await
}

pub(super) async fn collect_discovery_snaps(
    client: &PublicClient,
    data_api: &str,
    markets: &[ListedMarket],
    now: i64,
    prev_mids: &BTreeMap<String, Decimal>,
) -> CollectedSnaps {
    collect_snaps_with_lane(client, data_api, markets, now, prev_mids, true).await
}

async fn collect_snaps_with_lane(
    client: &PublicClient,
    data_api: &str,
    markets: &[ListedMarket],
    now: i64,
    prev_mids: &BTreeMap<String, Decimal>,
    discovery: bool,
) -> CollectedSnaps {
    use futures_util::stream::{self, StreamExt};

    let started = Instant::now();
    let timeout = std::time::Duration::from_secs(VENUE_REQUEST_TIMEOUT_SECS);
    let mut out = CollectedSnaps {
        snaps: vec![],
        misses: vec![],
        timings: vec![],
        collected_at: now,
        collected_at_ms: now.saturating_mul(1000),
        observations: vec![],
        stats: CollectStats {
            markets: markets.len(),
            ..Default::default()
        },
    };
    let http = match reqwest::Client::builder()
        .timeout(timeout)
        .user_agent("pommarket-copy-platform")
        .build()
    {
        Ok(http) => http,
        Err(_) => {
            for market in markets {
                out.misses.push(SnapMiss {
                    condition_id: market.condition_id.clone(),
                    error: "trade http client".into(),
                    elapsed_ms: 0,
                });
            }
            return out;
        }
    };
    let peak = std::sync::atomic::AtomicUsize::new(0);

    // Phase 1: prints.
    let trades_started = Instant::now();
    let mut prints: Vec<Option<PrintsFetch>> = (0..markets.len()).map(|_| None).collect();
    // Futures are built eagerly (not in a `map` closure) so the future stays `Send`
    // for every lifetime the axum handler needs.
    let trade_futures: Vec<_> = markets
        .iter()
        .enumerate()
        .map(|(index, market)| {
            let http = &http;
            let peak = &peak;
            async move {
                (
                    index,
                    fetch_prints_observed(http, data_api, market, peak, discovery).await,
                )
            }
        })
        .collect();
    let fetched: Vec<(usize, PrintsFetch)> = stream::iter(trade_futures)
        .buffer_unordered(TRADES_CONCURRENCY)
        .collect()
        .await;
    for (index, fetch) in fetched {
        out.stats.trade_requests += 1 + fetch.retries;
        out.stats.trade_retries += fetch.retries;
        out.stats.trade_errors += u64::from(fetch.error.is_some());
        out.stats.trade_pages += fetch.pages;
        out.stats.trade_saturated += u64::from(fetch.saturated);
        out.stats.trade_oldest_age_max_secs = out
            .stats
            .trade_oldest_age_max_secs
            .max(fetch.oldest_age_secs);
        out.stats.trade_queue_wait_ms_max =
            out.stats.trade_queue_wait_ms_max.max(fetch.queue_wait_ms);
        out.stats.permit_wait_ms_max = out.stats.permit_wait_ms_max.max(fetch.permit_wait_ms);
        prints[index] = Some(fetch);
    }
    out.stats.trades_ms = trades_started.elapsed().as_millis() as u64;

    // Phase 2: books, last.
    let books_started = Instant::now();
    let mut tokens: Vec<String> = Vec::with_capacity(markets.len() * 2);
    let mut token_set = std::collections::BTreeSet::new();
    for market in markets {
        for token in [&market.yes_token, &market.no_token] {
            if token_set.insert(token.clone()) {
                tokens.push(token.clone());
            }
        }
    }
    out.stats.book_tokens = tokens.len();
    let mut books: BTreeMap<String, (BookFetch, &'static str)> = BTreeMap::new();
    let mut book_errors: BTreeMap<String, String> = BTreeMap::new();
    type BatchResult = (Vec<String>, Result<BookBatch, String>, u64);
    let batch_futures: Vec<_> = tokens
        .chunks(BOOKS_BATCH_SIZE)
        .map(<[String]>::to_vec)
        .map(|chunk| {
            let peak = &peak;
            async move {
                let (permit, waited) = venue_permit(peak, discovery).await;
                let result = client.order_books_batch(&chunk, timeout).await;
                drop(permit);
                (chunk, result, waited)
            }
        })
        .collect();
    let batches: Vec<BatchResult> = stream::iter(batch_futures)
        .buffer_unordered(BOOKS_BATCH_CONCURRENCY)
        .collect()
        .await;
    for (chunk, result, waited) in batches {
        out.stats.book_batches += 1;
        out.stats.permit_wait_ms_max = out.stats.permit_wait_ms_max.max(waited);
        match result {
            Ok(batch) => {
                for (token, fetch) in batch.books {
                    merge_newer(&mut books, token, fetch, "batch");
                }
            }
            Err(error) => {
                out.stats.book_batch_failures += 1;
                tracing::info!(tokens = chunk.len(), error = %error, "gdsm book batch failed; reading books one by one");
                for token in chunk {
                    book_errors.insert(token, error.clone());
                }
            }
        }
    }
    let missing: Vec<String> = tokens
        .iter()
        .filter(|token| !books.contains_key(*token))
        .cloned()
        .collect();
    let single_futures: Vec<_> = missing
        .into_iter()
        .map(|token| {
            let peak = &peak;
            async move {
                let (permit, waited) = venue_permit(peak, discovery).await;
                let result = client.order_book_timed(&token, Some(timeout)).await;
                drop(permit);
                (token, result, waited)
            }
        })
        .collect();
    let singles: Vec<(String, Result<BookFetch, String>, u64)> = stream::iter(single_futures)
        .buffer_unordered(BOOK_FALLBACK_CONCURRENCY)
        .collect()
        .await;
    for (token, result, waited) in singles {
        out.stats.book_fallbacks += 1;
        out.stats.permit_wait_ms_max = out.stats.permit_wait_ms_max.max(waited);
        match result {
            Ok(fetch) => {
                book_errors.remove(&token);
                merge_newer(&mut books, token, fetch, "single");
            }
            Err(error) => {
                out.stats.book_misses += 1;
                book_errors.insert(token, error);
            }
        }
    }
    out.stats.books_ms = books_started.elapsed().as_millis() as u64;

    // Assemble in request order, one market at a time.
    for (index, market) in markets.iter().enumerate() {
        let fetch = prints[index].take().unwrap_or(PrintsFetch {
            prints: vec![],
            error: Some("prints not read".into()),
            requested_at_ms: 0,
            completed_at_ms: 0,
            retries: 0,
            queue_wait_ms: 0,
            permit_wait_ms: 0,
            pages: 0,
            saturated: false,
            oldest_age_secs: 0,
        });
        let yes = books.get(&market.yes_token);
        let no = books.get(&market.no_token);
        let mut observation = MarketObservation {
            condition_id: market.condition_id.clone(),
            yes: yes.map(|(f, source)| book_observation(&market.yes_token, source, f)),
            no: no.map(|(f, source)| book_observation(&market.no_token, source, f)),
            trades_requested_at_ms: fetch.requested_at_ms,
            trades_completed_at_ms: fetch.completed_at_ms,
            trades: fetch.prints.len(),
            trade_error: fetch.error.clone(),
            trade_pages: fetch.pages,
            trade_saturated: fetch.saturated,
            validation: "ok".into(),
        };
        match (yes, no) {
            (Some((yes_fetch, _)), Some((no_fetch, _))) => {
                let book_ms = [yes_fetch, no_fetch]
                    .iter()
                    .map(|f| (f.completed_at_ms - f.requested_at_ms).max(0) as u128)
                    .max()
                    .unwrap_or(0);
                out.timings.push(SnapTiming {
                    condition_id: market.condition_id.clone(),
                    book_ms,
                    trade_ms: (fetch.completed_at_ms - fetch.requested_at_ms).max(0) as u128,
                    trades: fetch.prints.len(),
                    trade_error: fetch.error.clone(),
                    trade_pages: fetch.pages,
                    trade_saturated: fetch.saturated,
                });
                let prev_mid = prev_mids.get(&market.condition_id).copied();
                out.snaps.push(snap_from_reads(
                    market,
                    yes_fetch,
                    no_fetch,
                    fetch.prints,
                    prev_mid,
                ));
            }
            _ => {
                let error = [&market.yes_token, &market.no_token]
                    .iter()
                    .find_map(|token| book_errors.get(*token).cloned())
                    .unwrap_or_else(|| "order book not returned".into());
                observation.validation = error.clone();
                out.misses.push(SnapMiss {
                    condition_id: market.condition_id.clone(),
                    error,
                    elapsed_ms: started.elapsed().as_millis(),
                });
            }
        }
        out.observations.push(observation);
    }
    out.stats.peak_in_flight = peak.load(std::sync::atomic::Ordering::Relaxed);
    out.stats.total_ms = started.elapsed().as_millis() as u64;
    out.collected_at_ms = Utc::now().timestamp_millis();
    out.collected_at = out.collected_at_ms.div_euclid(1000);
    out
}

/// Keeps the read with the newer venue clock for a token.
fn merge_newer(
    books: &mut BTreeMap<String, (BookFetch, &'static str)>,
    token: String,
    fetch: BookFetch,
    source: &'static str,
) {
    let newer = books.get(&token).is_none_or(|(existing, _)| {
        fetch.timestamp_ms.unwrap_or(0) > existing.timestamp_ms.unwrap_or(0)
    });
    if newer {
        books.insert(token, (fetch, source));
    }
}

pub async fn tick_running(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(store::running_ids_sql())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    for id in ids {
        if let Err(err) = tick_strategy(pool, client, data_api, id).await {
            tracing::warn!(strategy = %id, error = %err, "gdsm paper tick skipped");
        }
    }
    Ok(())
}

async fn tick_strategy(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    id: uuid::Uuid,
) -> Result<(), String> {
    tick_strategy_scope(pool, client, data_api, id, None).await
}

pub(crate) async fn tick_admitted_market(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    id: uuid::Uuid,
    condition: &str,
) -> Result<(), String> {
    tick_strategy_scope(pool, client, data_api, id, Some(condition)).await
}

async fn tick_strategy_scope(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    id: uuid::Uuid,
    condition: Option<&str>,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<Value> = sqlx::query_scalar(
        "SELECT gdsm_state_doc(id, engine_state) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some(raw) = raw else { return Ok(()) };
    let mut persisted: Persisted = serde_json::from_value(raw).map_err(|e| e.to_string())?;
    if let Some(condition) = condition {
        persisted
            .universe
            .retain(|market| market.condition_id == condition);
    }
    if persisted.universe.is_empty() {
        return Ok(());
    }
    let collected = collect_snaps(
        client,
        data_api,
        &persisted.universe,
        Utc::now().timestamp(),
        &persisted.engine.last_yes_mid,
    )
    .await;
    // The step clock is read after the books and prints are in hand. Per-market
    // HTTP reads take tens of seconds, and a clock read before them stamped
    // placements and cancels earlier than the data that justified them.
    let now = collected.collected_at;
    for miss in &collected.misses {
        tracing::info!(market = %miss.condition_id, error = %miss.error, "gdsm book unavailable");
    }
    // F2 (2026-12-11): every judgement in the step (book age, cancel timing, print
    // eligibility) is made on the local clock. When the venue clocks in this very pass
    // disagree with it, nothing is applied: no fill, cancel, placement or merge. Prints stay
    // unseen and are matched on the next tick whose clock agrees. Operator controls (SOFT
    // CLOSE / EMERGENCY STOP / HARD CLOSE) are still enforced.
    let clock = super::clock_guard::assess(&clock_samples(&collected.observations));
    super::clock_guard::note(&clock, now);
    if clock.verdict.suspect() {
        tracing::error!(
            strategy = %id,
            verdict = ?clock.verdict,
            clock_skew_s = ?clock.skew_secs,
            date_samples = clock.date_samples,
            books_from_the_future = clock.books_from_the_future,
            local_now = now,
            "gdsm paper tick not applied: local clock disagrees with the venue clock"
        );
        store::enforce_control_tick(pool, id, now).await?;
        return Ok(());
    }
    let snaps = collected.snaps;
    if snaps.is_empty() {
        tracing::info!(
            strategy = %id,
            markets = persisted.universe.len(),
            misses = collected.misses.len(),
            "gdsm paper tick skipped: no usable books"
        );
        // SOFT CLOSE / EMERGENCY STOP / HARD CLOSE still cancel resting orders while the
        // venue is unreachable.
        store::enforce_control_tick(pool, id, Utc::now().timestamp()).await?;
        return Ok(());
    }
    let apply_started = Instant::now();
    let report = if condition.is_some() {
        let complete = collected
            .observations
            .iter()
            .filter(|row| !row.trade_saturated && row.trade_error.is_none())
            .map(|row| (row.condition_id.clone(), row.trades_requested_at_ms / 1_000))
            .collect();
        store::apply_market_events(pool, id, &snaps, &complete).await?
    } else {
        store::apply_snaps(pool, None, "worker", id, &snaps, now).await?
    };
    let apply_ms = apply_started.elapsed().as_millis() as u64;
    log_tick_decisions(
        id,
        &collected.observations,
        &collected.stats,
        &snaps,
        &report,
        now,
        apply_ms,
        collected.collected_at_ms,
        clock.skew_secs,
    );
    Ok(())
}

/// Clock evidence from every book read of a pass.
fn clock_samples(observations: &[MarketObservation]) -> Vec<super::clock_guard::ClockSample> {
    observations
        .iter()
        .flat_map(|o| [o.yes.as_ref(), o.no.as_ref()])
        .flatten()
        .map(|b| super::clock_guard::ClockSample {
            local_completed_ms: b.completed_at_ms,
            venue_served_at: b.venue_served_at,
            book_ts_ms: b.book_ts_ms,
        })
        .collect()
}

/// Book-level state the engine settled on for one market this tick, from its own audits.
fn market_book_state(report: &super::engine::StepReport, condition_id: &str) -> &'static str {
    let has = |action: &str| {
        report
            .audits
            .iter()
            .any(|row| row.condition_id == condition_id && row.action == action)
    };
    if report
        .notes
        .iter()
        .any(|note| note.starts_with("BOOK_TS_REGRESSION ") && note.contains(condition_id))
    {
        "out_of_order"
    } else if has("STALE_BOOK") {
        "stale"
    } else if has("QUIET_BOOK_HOLD") {
        "quiet_hold"
    } else {
        "fresh"
    }
}

fn median(values: &mut [i64]) -> i64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    values[values.len() / 2]
}

/// Structured, secret-free decision trace for one paper tick.
///
/// * `gdsm paper tick`: one line per tick: collection timings, concurrency, retries,
///   book age and decision lag at decision time, and the engine's outcome counts.
/// * `gdsm order decision`: one line per order lifecycle event, joined to the exact
///   observation (venue book clock, venue `Date`, cache status, read times) behind it.
/// * `gdsm market decision` (debug): the same join for every market, order or not.
fn log_tick_decisions(
    strategy: uuid::Uuid,
    observations: &[MarketObservation],
    stats: &CollectStats,
    snaps: &[MarketSnap],
    report: &super::engine::StepReport,
    now: i64,
    apply_ms: u64,
    collected_at_ms: i64,
    clock_skew_s: Option<i64>,
) {
    let now_ms = collected_at_ms;
    let by_market: BTreeMap<&str, &MarketObservation> = observations
        .iter()
        .map(|o| (o.condition_id.as_str(), o))
        .collect();
    let snap_by_market: BTreeMap<&str, &MarketSnap> =
        snaps.iter().map(|s| (s.condition_id.as_str(), s)).collect();
    let mut book_ages: Vec<i64> = snaps
        .iter()
        .filter(|s| s.data_ok && s.book_ts > 0)
        .map(|s| now - s.book_ts)
        .collect();
    let mut decision_lag_ms: Vec<i64> = observations
        .iter()
        .flat_map(|o| [o.yes.as_ref(), o.no.as_ref()])
        .flatten()
        .map(|b| now_ms - b.completed_at_ms)
        .collect();
    let mut states: BTreeMap<&'static str, usize> = BTreeMap::new();
    for snap in snaps {
        *states
            .entry(market_book_state(report, &snap.condition_id))
            .or_insert(0) += 1;
    }
    let kinds = |kind: &str| {
        report
            .order_events
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    };
    let book_age_max = book_ages.iter().copied().max().unwrap_or(0);
    let lag_max = decision_lag_ms.iter().copied().max().unwrap_or(0);
    tracing::info!(
        strategy = %strategy,
        markets = stats.markets,
        snaps = snaps.len(),
        misses = stats.markets.saturating_sub(snaps.len()),
        trades = snaps.iter().map(|s| s.trades.len()).sum::<usize>(),
        collect_ms = stats.total_ms,
        trades_ms = stats.trades_ms,
        books_ms = stats.books_ms,
        apply_ms,
        clock_skew_s = clock_skew_s.unwrap_or(0),
        clock_samples = clock_skew_s.is_some(),
        peak_in_flight = stats.peak_in_flight,
        trade_requests = stats.trade_requests,
        trade_retries = stats.trade_retries,
        trade_errors = stats.trade_errors,
        trade_pages = stats.trade_pages,
        trade_saturated = stats.trade_saturated,
        trade_oldest_age_max_s = stats.trade_oldest_age_max_secs,
        trade_queue_wait_ms_max = stats.trade_queue_wait_ms_max,
        permit_wait_ms_max = stats.permit_wait_ms_max,
        book_tokens = stats.book_tokens,
        book_batches = stats.book_batches,
        book_batch_failures = stats.book_batch_failures,
        book_fallbacks = stats.book_fallbacks,
        book_misses = stats.book_misses,
        book_age_median_s = median(&mut book_ages),
        book_age_max_s = book_age_max,
        decision_lag_median_ms = median(&mut decision_lag_ms),
        decision_lag_max_ms = lag_max,
        fresh = states.get("fresh").copied().unwrap_or(0),
        quiet_hold = states.get("quiet_hold").copied().unwrap_or(0),
        stale = states.get("stale").copied().unwrap_or(0),
        out_of_order = states.get("out_of_order").copied().unwrap_or(0),
        placed = report.placed.len(),
        cancel_scheduled = kinds("cancel_scheduled"),
        cancelled = kinds("cancelled"),
        repriced = kinds("repriced"),
        fills = report.new_fills.len(),
        merges = report.new_merges.len(),
        notes = report.notes.len(),
        "gdsm paper tick"
    );
    for event in &report.order_events {
        let observation = by_market.get(event.condition_id.as_str());
        let book = observation.and_then(|o| match event.leg {
            super::engine::Leg::Yes => o.yes.as_ref(),
            super::engine::Leg::No => o.no.as_ref(),
        });
        let snap = snap_by_market.get(event.condition_id.as_str());
        tracing::info!(
            strategy = %strategy,
            market = %event.condition_id,
            order_id = %event.order_id,
            leg = ?event.leg,
            decision = %event.kind,
            reason = event.reason.as_deref().unwrap_or(""),
            limit = ?event.limit,
            shares = ?event.shares,
            price = ?event.price,
            local_ts = now,
            venue_book_ts = snap.map(|s| s.book_ts).unwrap_or(0),
            venue_confirmed_ts = snap.map(|s| s.venue_confirmed_ts).unwrap_or(0),
            book_age_s = snap.map(|s| now - s.book_ts).unwrap_or(-1),
            book_state = market_book_state(report, &event.condition_id),
            cache = book.and_then(|b| b.cache_status.as_deref()).unwrap_or(""),
            source = book.map(|b| b.source).unwrap_or(""),
            book_hash = book.and_then(|b| b.hash.as_deref()).unwrap_or(""),
            read_started_ms = book.map(|b| b.requested_at_ms).unwrap_or(0),
            read_completed_ms = book.map(|b| b.completed_at_ms).unwrap_or(0),
            "gdsm order decision"
        );
    }
    for decision in &report.replacement_decisions {
        let opt = |v: Option<Decimal>| v.map(|x| x.to_string()).unwrap_or_default();
        tracing::info!(
            strategy = %strategy,
            market = %decision.condition_id,
            token = %decision.token_id,
            leg = ?decision.leg,
            order_id = decision.existing_order_id.as_deref().unwrap_or(""),
            policy = ?decision.policy,
            shadow = decision.shadow,
            existing_price = %opt(decision.existing_price),
            proposed_price = %opt(decision.proposed_price),
            diff_ticks = %opt(decision.price_diff_ticks),
            threshold_ticks = %decision.material_threshold_ticks,
            tick = %decision.tick_size,
            spread_ticks = %opt(decision.spread_ticks),
            best_bid = %opt(decision.best_bid),
            best_ask = %opt(decision.best_ask),
            existing_age_s = decision.existing_age_secs,
            book_age_s = decision.book_age_secs,
            existing_post_only = decision.existing_post_only_valid,
            proposed_post_only = ?decision.proposed_post_only_valid,
            existing_economics = decision.existing_economics_ok,
            proposed_economics = ?decision.proposed_economics_ok,
            existing_remaining = %decision.existing_remaining,
            existing_filled = %decision.existing_filled,
            proposed_shares = %decision.proposed_shares,
            queue_ahead = %opt(decision.queue_ahead),
            cooldown_applies = decision.cooldown_applies,
            cooldown_remaining_s = decision.cooldown_remaining_secs,
            oscillating = decision.oscillating,
            decision = decision.outcome.as_str(),
            legacy_decision = decision.counterfactual.map(|c| c.as_str()).unwrap_or(""),
            queue_priority = %decision.queue_priority,
            reason = %decision.reason,
            "gdsm replacement decision"
        );
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        for observation in observations {
            let snap = snap_by_market.get(observation.condition_id.as_str());
            tracing::debug!(
                strategy = %strategy,
                market = %observation.condition_id,
                local_ts = now,
                venue_book_ts = snap.map(|s| s.book_ts).unwrap_or(0),
                venue_confirmed_ts = snap.map(|s| s.venue_confirmed_ts).unwrap_or(0),
                book_state = snap
                    .map(|s| market_book_state(report, &s.condition_id))
                    .unwrap_or("unavailable"),
                yes_cache = observation.yes.as_ref().and_then(|b| b.cache_status.as_deref()).unwrap_or(""),
                no_cache = observation.no.as_ref().and_then(|b| b.cache_status.as_deref()).unwrap_or(""),
                trades = observation.trades,
                trade_error = observation.trade_error.as_deref().unwrap_or(""),
                validation = %observation.validation,
                "gdsm market decision"
            );
        }
    }
}

fn snap_from_reads(
    market: &ListedMarket,
    yes_fetch: &BookFetch,
    no_fetch: &BookFetch,
    trades: Vec<Print>,
    prev_yes_mid: Option<Decimal>,
) -> MarketSnap {
    let (data_ok, book_ts) = snap_clock(
        yes_fetch.timestamp_secs,
        no_fetch.timestamp_secs,
        Utc::now().timestamp(),
    );
    let venue_confirmed_ts = venue_confirmation(
        yes_fetch.served_at_secs,
        no_fetch.served_at_secs,
        Utc::now().timestamp(),
    );
    remember_venue_min(&market.yes_token, yes_fetch);
    remember_venue_min(&market.no_token, no_fetch);
    let yes = fetch_to_book(&yes_fetch);
    let no = fetch_to_book(&no_fetch);
    let jump = match (prev_yes_mid, yes.microprice()) {
        (Some(prev), Some(mid)) => (mid - prev).abs(),
        _ => Decimal::ZERO,
    };
    let signed_flow: Decimal = trades
        .iter()
        .map(|print| {
            if print.leg == Leg::Yes {
                print.size
            } else {
                -print.size
            }
        })
        .sum();
    MarketSnap {
        condition_id: market.condition_id.clone(),
        event_group: market.event_group.clone(),
        title: market.title.clone(),
        yes_token: market.yes_token.clone(),
        no_token: market.no_token.clone(),
        liquidity_usd: visible_notional(&yes) + visible_notional(&no),
        yes,
        no,
        trades,
        data_ok,
        book_ts,
        venue_confirmed_ts,
        jump,
        volatility: jump,
        neg_risk: market.neg_risk,
        closed: market.closed,
        resolved: false,
        end_ts: market.end_ts,
        tags: market.tags.clone(),
        binary: true,
        signed_flow,
        tape_since: 0,
    }
}

/// Older of the two venue clocks. A missing, non-positive, or far-future
/// clock is not fresh data. `book_ts` stays 0 in that case so a later reader
/// cannot mistake it for the tick time.
fn snap_clock(yes_secs: Option<i64>, no_secs: Option<i64>, now: i64) -> (bool, i64) {
    let (Some(yes), Some(no)) = (yes_secs, no_secs) else {
        return (false, 0);
    };
    if yes <= 0 || no <= 0 {
        return (false, 0);
    }
    let ts = yes.min(no);
    if ts > now.saturating_add(120) {
        return (false, 0);
    }
    (true, ts)
}

/// Older of the two venue serve clocks, or 0 when either book has no uncached
/// venue clock. A clock far ahead of the local clock is not evidence. The local
/// clock is only used to reject such a value, never as the confirmation itself.
pub(super) fn venue_confirmation(
    yes_served: Option<i64>,
    no_served: Option<i64>,
    local_now: i64,
) -> i64 {
    let (Some(yes), Some(no)) = (yes_served, no_served) else {
        return 0;
    };
    let ts = yes.min(no);
    if ts <= 0 || ts > local_now.saturating_add(120) {
        return 0;
    }
    ts
}

fn visible_notional(book: &Book) -> Decimal {
    book.bids
        .iter()
        .chain(book.asks.iter())
        .map(|level| level.price * level.size)
        .sum()
}

pub(crate) fn to_book(book: crate::engine::OrderBook) -> Book {
    Book {
        bids: book
            .bids
            .into_iter()
            .map(|l| Level {
                price: l.price,
                size: l.size,
            })
            .collect(),
        asks: book
            .asks
            .into_iter()
            .map(|l| Level {
                price: l.price,
                size: l.size,
            })
            .collect(),
        // No default tick (2026-12-10): a missing or non-positive tick stays zero, which every
        // GDSM pricing path treats as invalid metadata (no quote, resting bids cancelled).
        tick_size: book.tick.max(Decimal::ZERO),
    }
}

/// `to_book` for a venue fetch: a tick the venue did not send is unknown, not 0.01.
pub(crate) fn fetch_to_book(fetch: &crate::polymarket::http::BookFetch) -> Book {
    let mut book = to_book(fetch.book.clone());
    if !fetch.tick_reported {
        book.tick_size = Decimal::ZERO;
    }
    book
}

const TRADE_PAGE_LIMIT: usize = 500;
const TRADE_MAX_PAGES: usize = 5;
pub(super) const TRADE_LOOKBACK_SECS: i64 = 900;

#[derive(Clone, Debug, Default)]
struct TradeFetch {
    prints: Vec<Print>,
    error: Option<String>,
    retryable: bool,
    pages: u64,
    saturated: bool,
    oldest_age_secs: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TradePageAction {
    Done,
    Next,
    Saturated,
}

fn page_next_cursor(body: &Value) -> Option<String> {
    body.get("pagination")
        .and_then(|p| p.get("next_cursor"))
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

fn page_oldest_ts(body: &Value) -> Option<i64> {
    body.get("data")
        .and_then(|v| v.as_array())
        .and_then(|rows| {
            rows.iter()
                .filter_map(|r| r.get("timestamp").and_then(|v| v.as_i64()))
                .map(|ts| if ts > 10_000_000_000 { ts / 1000 } else { ts })
                .min()
        })
}

fn trade_page_action(
    rows: usize,
    next_cursor: Option<&str>,
    oldest_ts: Option<i64>,
    since: i64,
    pages: u64,
    max_pages: usize,
) -> TradePageAction {
    if rows == 0 || next_cursor.is_none() || oldest_ts.is_some_and(|ts| ts < since) {
        TradePageAction::Done
    } else if pages >= max_pages as u64 {
        TradePageAction::Saturated
    } else {
        TradePageAction::Next
    }
}

fn parse_print_page(
    body: &Value,
    condition: &str,
    yes_token: &str,
    no_token: &str,
    seen: &mut BTreeSet<String>,
) -> Vec<Print> {
    let rows = body
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in rows {
        if row.get("condition_id").and_then(|v| v.as_str()) != Some(condition) {
            continue;
        }
        let asset = json_id(row.get("token_id").or_else(|| row.get("asset")));
        let leg = if asset == yes_token {
            Leg::Yes
        } else if asset == no_token {
            Leg::No
        } else {
            continue;
        };
        let Some(price) = row.get("price").and_then(num) else {
            continue;
        };
        let Some(size) = row.get("size").and_then(num) else {
            continue;
        };
        let tx = row
            .get("transaction_hash")
            .or_else(|| row.get("transactionHash"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tx.is_empty() {
            continue;
        }
        let mut ts = row.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        if ts > 10_000_000_000 {
            ts /= 1000;
        }
        let id = format!("{tx}:{asset}:{price}:{size}:{ts}");
        if !seen.insert(id.clone()) {
            continue;
        }
        let aggressor = match row
            .get("side")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_uppercase())
            .as_deref()
        {
            Some("SELL") => super::engine::Aggressor::Sell,
            Some("BUY") => super::engine::Aggressor::Buy,
            _ => super::engine::Aggressor::Unknown,
        };
        out.push(Print {
            id,
            leg,
            price,
            size,
            ts,
            aggressor,
        });
    }
    out
}

/// Prints for one market. The third value says whether the failure is worth
/// one retry (timeout, connection error, HTTP 429 or 5xx).
#[allow(clippy::too_many_arguments)]
async fn fetch_prints(
    http: &reqwest::Client,
    data_api: &str,
    condition: &str,
    yes_token: &str,
    no_token: &str,
    discovery: bool,
    lookback_secs: i64,
    max_pages: usize,
) -> TradeFetch {
    let url = format!("{}/v2/trades", data_api.trim_end_matches('/'));
    let now = Utc::now().timestamp();
    let since = now - lookback_secs;
    let mut result = TradeFetch::default();
    let mut seen = BTreeSet::new();
    let mut cursor: Option<String> = None;
    for page in 1..=max_pages {
        if page > 1 {
            if discovery {
                discovery_trades_rate_slot().await;
            } else {
                trades_rate_slot().await;
            }
        }
        // One row per match, the taker's: a maker row of the same match would count the
        // same trade twice (`taker_only` is the API default; it is stated so a change of
        // default cannot double the tape).
        let mut query: Vec<(&str, String)> = vec![
            ("conditionId", condition.to_string()),
            ("limit", TRADE_PAGE_LIMIT.to_string()),
            ("taker_only", "true".to_string()),
        ];
        if let Some(c) = &cursor {
            query.push(("cursor", c.clone()));
        }
        let response = match http.get(&url).query(&query).send().await {
            Ok(response) => response,
            Err(err) => {
                result.error = Some(error_chain(&err));
                result.retryable = true;
                result.saturated = true;
                return result;
            }
        };
        if !response.status().is_success() {
            let status = response.status();
            tracing::info!(condition, status = %status, "gdsm public trades unavailable");
            result.error = Some(format!("HTTP {status}"));
            result.retryable = status.as_u16() == 429 || status.is_server_error();
            result.saturated = true;
            return result;
        }
        let body = match response.json::<Value>().await {
            Ok(body) => body,
            Err(err) => {
                result.error = Some(format!("trades json: {}", error_chain(&err)));
                result.retryable = true;
                result.saturated = true;
                return result;
            }
        };
        let rows = body
            .get("data")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        let batch = parse_print_page(&body, condition, yes_token, no_token, &mut seen);
        for print in batch {
            result.oldest_age_secs = result.oldest_age_secs.max(now - print.ts);
            result.prints.push(print);
        }
        result.pages = page as u64;
        let next = page_next_cursor(&body);
        let oldest = page_oldest_ts(&body);
        match trade_page_action(rows, next.as_deref(), oldest, since, page as u64, max_pages) {
            TradePageAction::Done => return result,
            TradePageAction::Next => cursor = next,
            TradePageAction::Saturated => {
                result.saturated = true;
                return result;
            }
        }
    }
    result.saturated = true;
    result
}

/// Lookback of the tape a selection candidate is judged on.
pub const CANDIDATE_TAPE_SECS: i64 = 86_400;
const CANDIDATE_TAPE_PAGES: usize = 10;
/// A candidate tape is read again after this long. Shorter than the paper read's own
/// lookback (`TRADE_LOOKBACK_SECS`), so a cached tape and a fresh 15-minute read always
/// overlap and leave no hole.
const CANDIDATE_TAPE_TTL_SECS: i64 = 600;

type CandidateTape = (i64, Vec<Print>, i64);
static CANDIDATE_TAPES: std::sync::Mutex<BTreeMap<String, CandidateTape>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Merge `older` prints into a snapshot: the same print (same id) is counted once, and
/// the tape start becomes `since`. Pure, for tests.
pub fn merge_tape(snap: &mut MarketSnap, older: &[Print], since: i64) {
    let known: BTreeSet<String> = snap.trades.iter().map(|p| p.id.clone()).collect();
    snap.trades.extend(
        older
            .iter()
            .filter(|p| p.ts >= since && !known.contains(&p.id))
            .cloned(),
    );
    snap.trades
        .sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.id.cmp(&b.id)));
    snap.tape_since = since;
}

/// Extend a selection candidate's tape (15 minutes from the paper read) to the last
/// 24 hours, so the entry decision and the first trade-rate estimate rest on a day of
/// trading, not on whether the last quarter of an hour happened to have prints. Cached
/// per market for 10 minutes. A read that hit its page cap starts the tape at the oldest
/// print read (so the rate is not diluted over hours that were not read). A failed read
/// leaves the snapshot as it is.
pub async fn extend_candidate_tape(
    http: &reqwest::Client,
    data_api: &str,
    snap: &mut MarketSnap,
    now: i64,
) {
    let cached = {
        let guard = CANDIDATE_TAPES.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .get(&snap.condition_id)
            .filter(|(at, _, _)| now - *at < CANDIDATE_TAPE_TTL_SECS)
            .cloned()
    };
    let (prints, since) = match cached {
        Some((_, prints, since)) => (prints, since),
        None => {
            let fetch = fetch_prints(
                http,
                data_api,
                &snap.condition_id,
                &snap.yes_token,
                &snap.no_token,
                true,
                CANDIDATE_TAPE_SECS,
                CANDIDATE_TAPE_PAGES,
            )
            .await;
            if fetch.error.is_some() {
                return;
            }
            let since = if fetch.saturated {
                fetch
                    .prints
                    .iter()
                    .map(|p| p.ts)
                    .min()
                    .unwrap_or(now - TRADE_LOOKBACK_SECS)
            } else {
                now - CANDIDATE_TAPE_SECS
            };
            let mut guard = CANDIDATE_TAPES.lock().unwrap_or_else(|p| p.into_inner());
            guard.retain(|_, (at, _, _)| now - *at < CANDIDATE_TAPE_TTL_SECS);
            guard.insert(
                snap.condition_id.clone(),
                (now, fetch.prints.clone(), since),
            );
            (fetch.prints, since)
        }
    };
    merge_tape(snap, &prints, since);
}

fn json_id(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn num(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => Decimal::from_str(s).ok(),
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

/// Inexpensive Gamma fields used only to rank which listings receive CLOB analysis.
/// Not persisted on `ListedMarket`.
#[derive(Clone, Debug)]
pub struct GammaRankMeta {
    pub liquidity_usd: Decimal,
    pub volume_24h_usd: Decimal,
    /// Missing when Gamma omits `spread`. Zero is a real tight spread.
    pub spread: Option<Decimal>,
    /// False only when Gamma explicitly says the book is not accepting orders.
    pub accepting_orders: bool,
}

impl Default for GammaRankMeta {
    fn default() -> Self {
        Self {
            liquidity_usd: Decimal::ZERO,
            volume_24h_usd: Decimal::ZERO,
            spread: None,
            accepting_orders: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GammaScan {
    pub listed: Vec<ListedMarket>,
    /// Parallel to `listed`. Empty when a caller built the scan without rank data.
    pub rank_meta: Vec<GammaRankMeta>,
    pub seen: u64,
    pub rejected: BTreeMap<String, u64>,
    /// Gamma HTTP pages walked. A short page ends the walk. A full page at the cap sets `truncated`.
    pub pages: u64,
    /// True when the scan is not complete: a page failed after its retries, the
    /// offset stopped advancing, a pagination gap could not be closed, or the
    /// page cap was hit. Always `!health.complete`.
    pub truncated: bool,
    /// Page-level accounting and the completeness verdict.
    pub health: GammaScanHealth,
    /// Distinct condition ids already listed, so a repeat is O(log n).
    listed_ids: std::collections::BTreeSet<String>,
    /// Distinct condition ids seen in any event or market row.
    seen_ids: std::collections::BTreeSet<String>,
}

/// One Gamma page that needed a retry or failed for good.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct GammaPageError {
    pub walk: String,
    pub offset: u32,
    pub attempts: u32,
    pub error: String,
    /// True when a later attempt returned the page.
    pub recovered: bool,
}

/// Completeness of one Gamma catalog walk. `complete` is true only when every
/// walk ended on a short page with no failed page and no unclosed gap.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct GammaScanHealth {
    pub pages_requested: u64,
    pub pages_completed: u64,
    pub pages_failed: u64,
    /// Pages that needed at least one retry before they returned.
    pub pages_retried: u64,
    /// Retry attempts across all pages.
    pub retries: u64,
    /// Distinct condition ids in the walked catalog.
    pub markets_distinct: u64,
    /// Market rows whose condition id had already been seen (tag overlap).
    pub markets_duplicate: u64,
    /// Rows dropped because the overlapping page window had already returned them.
    pub overlap_rows_skipped: u64,
    /// Windows re-fetched because ids jumped past the previous page's last id.
    pub gap_refetches: u64,
    /// Gaps that a re-fetch could not close.
    pub pagination_gaps: u64,
    pub duration_ms: u64,
    pub complete: bool,
    pub incomplete_reasons: Vec<String>,
    /// Capped at `GAMMA_MAX_PAGE_ERRORS` entries.
    pub page_errors: Vec<GammaPageError>,
}

impl GammaScanHealth {
    fn incomplete(&mut self, reason: String) {
        if !self.incomplete_reasons.contains(&reason) && self.incomplete_reasons.len() < 20 {
            self.incomplete_reasons.push(reason);
        }
    }

    fn page_error(&mut self, error: GammaPageError) {
        if self.page_errors.len() < GAMMA_MAX_PAGE_ERRORS {
            self.page_errors.push(error);
        }
    }
}

/// Gamma rejects `limit=100` on `/events` with HTTP 406. Fifty is the largest page that returns.
pub(crate) const GAMMA_EVENTS_PAGE_SIZE: usize = 50;
/// Open `/markets` pages accept 100.
pub(crate) const GAMMA_MARKETS_PAGE_SIZE: usize = 100;
/// Stuck-feed guard. The configured tag catalogs are smaller than this; hitting it means the offset stopped.
pub(crate) const GAMMA_PAGE_CAP: u32 = 100;
/// Consecutive pages repeated in the next window. Gamma lists ascending by id, so
/// an event that closes mid-walk shifts later rows left; the overlap absorbs up
/// to this many removals per window, and the id check below catches more.
pub(crate) const GAMMA_PAGE_OVERLAP: usize = 5;
/// One attempt plus three retries per page.
pub(crate) const GAMMA_MAX_ATTEMPTS: u32 = 4;
const GAMMA_BACKOFF_BASE_MS: u64 = 500;
const GAMMA_BACKOFF_CAP_MS: u64 = 8_000;
/// Two pages in a row that fail after their retries end that walk.
const GAMMA_MAX_CONSECUTIVE_PAGE_FAILURES: u32 = 2;
const GAMMA_MAX_PAGE_ERRORS: usize = 40;
/// Whole-request budget for one page, body included. Pages are 1-4.5 MB
/// uncompressed and 0.2-0.4 MB gzip; 20 s was too short for a slow uncompressed
/// body, and reqwest reported that timeout as "error decoding response body".
const GAMMA_REQUEST_TIMEOUT_SECS: u64 = 60;
const GAMMA_CONNECT_TIMEOUT_SECS: u64 = 10;

pub(crate) fn gamma_events_page_url(host: &str, tag: &str, offset: u32) -> String {
    format!(
        "{}/events?closed=false&limit={}&offset={}&tag_slug={tag}",
        host.trim_end_matches('/'),
        GAMMA_EVENTS_PAGE_SIZE,
        offset
    )
}

pub(crate) fn gamma_markets_page_url(host: &str, offset: u32) -> String {
    format!(
        "{}/markets?closed=false&active=true&limit={}&offset={offset}",
        host.trim_end_matches('/'),
        GAMMA_MARKETS_PAGE_SIZE
    )
}

pub async fn scan_gamma(
    gamma_host: &str,
    cfg: &super::engine::GdsmConfig,
) -> Result<Vec<ListedMarket>, String> {
    Ok(scan_gamma_detail(gamma_host, cfg).await?.listed)
}

pub async fn scan_gamma_detail(
    gamma_host: &str,
    cfg: &super::engine::GdsmConfig,
) -> Result<GammaScan, String> {
    scan_gamma_detail_with(gamma_host, cfg, |_| std::future::ready(())).await
}

/// Pages the catalog and invokes `on_listed` as soon as each new market passes
/// the metadata screen, before later pages are fetched.
pub async fn scan_gamma_detail_with<F, Fut>(
    gamma_host: &str,
    cfg: &super::engine::GdsmConfig,
    mut on_listed: F,
) -> Result<GammaScan, String>
where
    F: FnMut(ListedMarket) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let http = gamma_http_client()?;
    let started = Instant::now();
    let now = Utc::now().timestamp();
    let mut found = GammaScan::default();
    let tags = if cfg.include_elections {
        vec!["geopolitics", "politics", "elections"]
    } else {
        vec!["geopolitics", "politics"]
    };
    for tag in tags {
        let host = gamma_host.to_string();
        let tag_owned = tag.to_string();
        let mut walker = GammaPageWalker::new(
            format!("events:{tag}"),
            GAMMA_EVENTS_PAGE_SIZE,
            Box::new(move |offset| gamma_events_page_url(&host, &tag_owned, offset)),
        );
        while let Some(events) = walker.next_page(&http, &mut found).await {
            for event in &events {
                for row in ingest_gamma_event(&mut found, event, cfg, now) {
                    on_listed(row).await;
                }
            }
        }
    }
    if cfg.all_binary {
        let host = gamma_host.to_string();
        let mut walker = GammaPageWalker::new(
            "markets".into(),
            GAMMA_MARKETS_PAGE_SIZE,
            Box::new(move |offset| gamma_markets_page_url(&host, offset)),
        );
        while let Some(markets) = walker.next_page(&http, &mut found).await {
            for market in &markets {
                if let Some(row) = ingest_gamma_market(
                    &mut found,
                    market,
                    &event_tag_slugs(market),
                    "binary",
                    cfg,
                    now,
                ) {
                    on_listed(row).await;
                }
            }
        }
    }
    found.health.markets_distinct = found.seen_ids.len() as u64;
    found.health.duration_ms = started.elapsed().as_millis() as u64;
    found.health.complete = found.health.incomplete_reasons.is_empty();
    found.truncated = !found.health.complete;
    tracing::info!(
        complete = found.health.complete,
        pages_requested = found.health.pages_requested,
        pages_completed = found.health.pages_completed,
        pages_failed = found.health.pages_failed,
        pages_retried = found.health.pages_retried,
        retries = found.health.retries,
        markets_seen = found.seen,
        markets_distinct = found.health.markets_distinct,
        listed = found.listed.len(),
        gap_refetches = found.health.gap_refetches,
        duration_ms = found.health.duration_ms,
        reasons = ?found.health.incomplete_reasons,
        "gdsm gamma scan"
    );
    debug_assert_eq!(found.listed.len(), found.rank_meta.len());
    Ok(found)
}

fn gamma_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(GAMMA_REQUEST_TIMEOUT_SECS))
        .connect_timeout(std::time::Duration::from_secs(GAMMA_CONNECT_TIMEOUT_SECS))
        .gzip(true)
        .user_agent("pommarket-copy-platform")
        .build()
        .map_err(|e| e.to_string())
}

/// Walks one Gamma listing with overlapping windows. Each call returns the rows
/// of the next page that this walk has not returned before, or `None` when the
/// walk is over. Completeness problems are recorded on `found.health`.
pub(crate) struct GammaPageWalker {
    label: String,
    page_size: usize,
    url: Box<dyn Fn(u32) -> String + Send + Sync>,
    offset: u32,
    pages_fetched: u32,
    consecutive_failures: u32,
    /// Highest numeric id returned so far, when the listing is ascending by id.
    last_id: Option<u64>,
    /// Offsets whose gap was already re-read once. A second jump there is a gap.
    refetched_offsets: std::collections::BTreeSet<u32>,
    /// True while the current request re-reads an earlier window. Such a window may
    /// hold only rows already returned; that is not a stalled offset.
    in_refetch: bool,
    seen_rows: std::collections::BTreeSet<String>,
    done: bool,
}

impl GammaPageWalker {
    pub(crate) fn new(
        label: String,
        page_size: usize,
        url: Box<dyn Fn(u32) -> String + Send + Sync>,
    ) -> Self {
        Self {
            label,
            page_size,
            url,
            offset: 0,
            pages_fetched: 0,
            consecutive_failures: 0,
            last_id: None,
            refetched_offsets: Default::default(),
            in_refetch: false,
            seen_rows: Default::default(),
            done: false,
        }
    }

    fn step(&self) -> u32 {
        u32::try_from(self.page_size.saturating_sub(GAMMA_PAGE_OVERLAP).max(1)).unwrap_or(1)
    }

    pub(crate) async fn next_page(
        &mut self,
        http: &reqwest::Client,
        found: &mut GammaScan,
    ) -> Option<Vec<Value>> {
        loop {
            if self.done {
                return None;
            }
            if self.pages_fetched >= GAMMA_PAGE_CAP {
                found
                    .health
                    .incomplete(format!("{}: page cap {GAMMA_PAGE_CAP} reached", self.label));
                *found.rejected.entry("gamma page cap".into()).or_insert(0) += 1;
                self.done = true;
                return None;
            }
            let offset = self.offset;
            let url = (self.url)(offset);
            found.health.pages_requested += 1;
            self.pages_fetched += 1;
            let page =
                match fetch_gamma_page(http, &url, &self.label, offset, &mut found.health).await {
                    Ok(page) => page,
                    Err(error) => {
                        found.health.pages_failed += 1;
                        found.health.incomplete(format!(
                            "{}: page at offset {offset} failed: {error}",
                            self.label
                        ));
                        *found.rejected.entry(error).or_insert(0) += 1;
                        self.consecutive_failures += 1;
                        if self.consecutive_failures >= GAMMA_MAX_CONSECUTIVE_PAGE_FAILURES {
                            found.health.incomplete(format!(
                                "{}: walk stopped after {} failed pages in a row",
                                self.label, self.consecutive_failures
                            ));
                            self.done = true;
                            return None;
                        }
                        // Keep the rows already collected and move on; the scan stays incomplete.
                        // The skipped window is a known hole, so the next page is not compared
                        // against the last id (that would re-read the failed window).
                        self.last_id = None;
                        self.offset = offset.saturating_add(self.step());
                        continue;
                    }
                };
            self.consecutive_failures = 0;
            found.health.pages_completed += 1;
            found.pages += 1;
            let full = page.len() >= self.page_size;
            let ids: Option<Vec<u64>> = page.iter().map(gamma_numeric_id).collect();
            let ascending = ids
                .as_ref()
                .is_some_and(|ids| ids.windows(2).all(|pair| pair[0] < pair[1]));
            if let (Some(prev), Some(ids), true) = (self.last_id, ids.as_ref(), ascending) {
                let jumped = ids.first().is_some_and(|first| *first > prev) && !ids.contains(&prev);
                if jumped && offset > 0 {
                    if self.refetched_offsets.insert(offset) {
                        // Rows shifted left by more than the overlap since the last window.
                        // Re-read one window earlier; already returned rows are dropped below.
                        found.health.gap_refetches += 1;
                        self.in_refetch = true;
                        self.offset = offset.saturating_sub(self.step());
                        continue;
                    }
                    found.health.pagination_gaps += 1;
                    found.health.incomplete(format!(
                        "{}: pagination gap after id {prev} at offset {offset}",
                        self.label
                    ));
                }
            }
            let mut fresh = Vec::with_capacity(page.len());
            for row in page {
                let key = gamma_page_marker(&row).unwrap_or_else(|| row.to_string());
                if self.seen_rows.insert(key) {
                    fresh.push(row);
                } else {
                    found.health.overlap_rows_skipped += 1;
                }
            }
            if let (Some(ids), true) = (ids, ascending) {
                if let Some(max) = ids.last() {
                    self.last_id = Some(self.last_id.map_or(*max, |prev| prev.max(*max)));
                }
            }
            let was_refetch = std::mem::take(&mut self.in_refetch);
            if !full {
                self.done = true;
            } else if fresh.is_empty() && !was_refetch {
                found.health.incomplete(format!(
                    "{}: offset {offset} returned no new rows on a full page",
                    self.label
                ));
                *found
                    .rejected
                    .entry("gamma offset did not advance".into())
                    .or_insert(0) += 1;
                self.done = true;
            } else {
                self.offset = offset.saturating_add(self.step());
            }
            return Some(fresh);
        }
    }
}

#[derive(Debug)]
pub(crate) struct GammaFetchError {
    pub transient: bool,
    pub message: String,
}

/// One page with bounded retries. Timeouts, connection and body errors, HTTP
/// 408/425/429/5xx, and a body that is not JSON are retried with exponential
/// backoff and jitter; any other 4xx or an unexpected payload shape is not.
pub(crate) async fn fetch_gamma_page(
    http: &reqwest::Client,
    url: &str,
    label: &str,
    offset: u32,
    health: &mut GammaScanHealth,
) -> Result<Vec<Value>, String> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match fetch_gamma_once(http, url).await {
            Ok(rows) => {
                if attempt > 1 {
                    health.pages_retried += 1;
                    health.page_error(GammaPageError {
                        walk: label.into(),
                        offset,
                        attempts: attempt,
                        error: "recovered after retry".into(),
                        recovered: true,
                    });
                }
                return Ok(rows);
            }
            Err(err) => {
                if !err.transient || attempt >= GAMMA_MAX_ATTEMPTS {
                    tracing::warn!(walk = label, offset, attempts = attempt, error = %err.message, "gdsm gamma page failed");
                    health.page_error(GammaPageError {
                        walk: label.into(),
                        offset,
                        attempts: attempt,
                        error: err.message.clone(),
                        recovered: false,
                    });
                    return Err(err.message);
                }
                health.retries += 1;
                let delay = gamma_backoff_ms(attempt);
                tracing::info!(walk = label, offset, attempt, delay_ms = delay, error = %err.message, "gdsm gamma page retry");
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        }
    }
}

/// Exponential backoff after attempt `n` (1-based) with up to 50% jitter.
pub(crate) fn gamma_backoff_ms(attempt: u32) -> u64 {
    use rand::Rng;
    let base = GAMMA_BACKOFF_BASE_MS
        .saturating_mul(1u64 << attempt.saturating_sub(1).min(16))
        .min(GAMMA_BACKOFF_CAP_MS);
    base + rand::thread_rng().gen_range(0..=base / 2)
}

/// The error and its causes. reqwest reports a body read that timed out as
/// "error decoding response body"; the cause chain says "operation timed out".
pub(crate) fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let part = cause.to_string();
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        source = cause.source();
    }
    text
}

async fn fetch_gamma_once(
    http: &reqwest::Client,
    url: &str,
) -> Result<Vec<Value>, GammaFetchError> {
    let transient = |message: String| GammaFetchError {
        transient: true,
        message,
    };
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|e| transient(error_chain(&e)))?;
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        return Err(GammaFetchError {
            transient: matches!(code, 408 | 425 | 429) || status.is_server_error(),
            message: format!("gamma status {status}"),
        });
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| transient(format!("gamma body: {}", error_chain(&e))))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|e| {
        transient(format!(
            "gamma body is not json ({} bytes): {e}",
            bytes.len()
        ))
    })?;
    if let Some(rows) = body.as_array() {
        return Ok(rows.clone());
    }
    if let Some(rows) = body.get("data").and_then(|v| v.as_array()) {
        return Ok(rows.clone());
    }
    Err(GammaFetchError {
        transient: false,
        message: "gamma payload is not a list".into(),
    })
}

fn gamma_numeric_id(value: &Value) -> Option<u64> {
    match value.get("id")? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn gamma_page_marker(value: &Value) -> Option<String> {
    let id = value.get("id").map(|v| match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    });
    let slug = value.get("slug").and_then(|v| v.as_str()).unwrap_or("");
    let marker = match id {
        Some(id) if !id.is_empty() => format!("{id}:{slug}"),
        _ if !slug.is_empty() => slug.to_string(),
        _ => return None,
    };
    Some(marker)
}

fn ingest_gamma_event(
    found: &mut GammaScan,
    event: &Value,
    cfg: &super::engine::GdsmConfig,
    now: i64,
) -> Vec<ListedMarket> {
    let event_tags = event_tag_slugs(event);
    let group = event
        .get("slug")
        .and_then(|v| v.as_str())
        .unwrap_or("event")
        .to_string();
    let markets = event
        .get("markets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut fresh = Vec::new();
    for market in &markets {
        if let Some(row) = ingest_gamma_market(found, market, &event_tags, &group, cfg, now) {
            fresh.push(row);
        }
    }
    fresh
}

fn ingest_gamma_market(
    found: &mut GammaScan,
    market: &Value,
    tags: &[String],
    group: &str,
    cfg: &super::engine::GdsmConfig,
    now: i64,
) -> Option<ListedMarket> {
    found.seen += 1;
    if let Some(condition) = market.get("conditionId").and_then(|v| v.as_str()) {
        if !found.seen_ids.insert(condition.to_string()) {
            found.health.markets_duplicate += 1;
        }
    }
    match listed_from_gamma(market, tags, group, cfg, now) {
        Ok((row, meta)) => {
            if found.listed_ids.insert(row.condition_id.clone()) {
                found.listed.push(row.clone());
                found.rank_meta.push(meta);
                Some(row)
            } else {
                None
            }
        }
        Err(reason) => {
            *found.rejected.entry(reason).or_insert(0) += 1;
            None
        }
    }
}

fn listed_from_gamma(
    market: &Value,
    tags: &[String],
    group: &str,
    cfg: &super::engine::GdsmConfig,
    now: i64,
) -> Result<(ListedMarket, GammaRankMeta), String> {
    let condition_id = market
        .get("conditionId")
        .and_then(|v| v.as_str())
        .ok_or("missing condition")?
        .to_string();
    let title = market
        .get("question")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let neg_risk = market
        .get("negRisk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // The placeholder outcome of an augmented neg-risk event ("Other") pays for whatever is
    // not listed yet: its meaning changes as outcomes are added. Never traded.
    if neg_risk
        && market
            .get("negRiskOther")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Err("neg risk placeholder outcome (Other) is excluded".into());
    }
    let closed = market
        .get("closed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let end_raw = market.get("endDate").and_then(|v| v.as_str()).unwrap_or("");
    let end_ts = chrono::DateTime::parse_from_rfc3339(end_raw)
        .ok()
        .map(|d| d.timestamp())
        .unwrap_or(0);
    let tokens = json_list(market.get("clobTokenIds"));
    let outcomes = json_list(market.get("outcomes"));
    if tokens.len() != 2 || outcomes.len() != 2 {
        return Err("not a two-outcome market".into());
    }
    let yes_at = outcomes
        .iter()
        .position(|o| o.eq_ignore_ascii_case("yes"))
        .unwrap_or(0);
    let no_at = outcomes
        .iter()
        .position(|o| o.eq_ignore_ascii_case("no"))
        .unwrap_or(1);
    if yes_at == no_at {
        return Err("yes and no are not distinct".into());
    }
    screen_meta(
        &condition_id,
        tags,
        neg_risk,
        closed,
        false,
        true,
        end_ts,
        cfg,
        now,
    )?;
    let meta = gamma_rank_meta(market);
    Ok((
        ListedMarket {
            condition_id,
            event_group: group.into(),
            title,
            yes_token: tokens[yes_at].clone(),
            no_token: tokens[no_at].clone(),
            end_ts,
            tags: tags.to_vec(),
            neg_risk,
            closed,
        },
        meta,
    ))
}

fn gamma_rank_meta(market: &Value) -> GammaRankMeta {
    let accepting_orders = !explicitly_false(market, "acceptingOrders")
        && !explicitly_false(market, "enableOrderBook");
    GammaRankMeta {
        liquidity_usd: first_present_decimal(market, &["liquidityNum", "liquidity"]),
        volume_24h_usd: first_present_decimal(
            market,
            &["volume24hr", "volume24hrClob", "volumeNum", "volume"],
        ),
        spread: market
            .get("spread")
            .and_then(num)
            .filter(|d| *d >= Decimal::ZERO),
        accepting_orders,
    }
}

fn explicitly_false(market: &Value, key: &str) -> bool {
    matches!(market.get(key), Some(Value::Bool(false)))
}

/// First key that is present and numeric. A present zero stays zero so a dead
/// 24h volume does not fall through to lifetime volume.
fn first_present_decimal(market: &Value, keys: &[&str]) -> Decimal {
    for key in keys {
        if let Some(value) = market.get(*key) {
            if let Some(amount) = num(value) {
                return amount.max(Decimal::ZERO);
            }
        }
    }
    Decimal::ZERO
}

fn event_tag_slugs(event: &Value) -> Vec<String> {
    event
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|tags| {
            tags.iter()
                .filter_map(|t| {
                    t.get("slug")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else { return vec![] };
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(raw) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw) {
            return parsed;
        }
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn venue_confirmation_needs_both_books_and_keeps_the_older_clock() {
        let now = 1_700_000_100;
        assert_eq!(
            venue_confirmation(Some(now - 3), Some(now - 1), now),
            now - 3
        );
        // One book without an uncached venue clock: no evidence for the market.
        assert_eq!(venue_confirmation(Some(now), None, now), 0);
        assert_eq!(venue_confirmation(None, Some(now), now), 0);
        assert_eq!(venue_confirmation(None, None, now), 0);
        // A venue clock far ahead of ours is not evidence.
        assert_eq!(venue_confirmation(Some(now + 500), Some(now), now), now);
        assert_eq!(venue_confirmation(Some(now + 500), Some(now + 400), now), 0);
        assert_eq!(venue_confirmation(Some(0), Some(now), now), 0);
    }

    #[test]
    fn snap_clock_keeps_the_older_valid_venue_time() {
        let now = 1_700_000_100;
        assert_eq!(
            snap_clock(Some(1_700_000_040), Some(1_700_000_080), now),
            (true, 1_700_000_040)
        );
        assert_eq!(
            snap_clock(Some(now + 120), Some(now - 5), now),
            (true, now - 5)
        );
    }

    #[test]
    fn snap_clock_rejects_missing_unusable_and_far_future_clocks() {
        let now = 1_700_000_100;
        assert_eq!(snap_clock(None, Some(now), now), (false, 0));
        assert_eq!(snap_clock(Some(now), None, now), (false, 0));
        assert_eq!(snap_clock(Some(0), Some(now), now), (false, 0));
        assert_eq!(snap_clock(Some(-5), Some(now), now), (false, 0));
        // Both clocks are past the 120s future bound, so the book is unusable.
        assert_eq!(
            snap_clock(Some(now + 121), Some(now + 180), now),
            (false, 0)
        );
        // One far-future clock does not move book_ts forward. The older valid clock remains.
        assert_eq!(
            snap_clock(Some(now + 121), Some(now - 1), now),
            (true, now - 1)
        );
    }

    #[test]
    fn neg_risk_outcomes_are_listed_and_the_placeholder_is_not() {
        let mut cfg = super::super::profiles::adaptive_maker_inventory_config(dec("10000"));
        let now = 1_800_000_000;
        let market = |other: bool| {
            serde_json::json!({
                "conditionId": "0xc1",
                "question": "Will the rate be cut by 25 bps?",
                "negRisk": true,
                "negRiskOther": other,
                "endDate": "2027-03-01T00:00:00Z",
                "clobTokenIds": "[\"1\", \"2\"]",
                "outcomes": "[\"Yes\", \"No\"]",
            })
        };
        let tags = vec!["geopolitics".to_string()];
        let (listed, _) = listed_from_gamma(&market(false), &tags, "fed-march", &cfg, now)
            .expect("a named neg-risk outcome is a binary market");
        assert!(listed.neg_risk);
        assert_eq!(
            listed.event_group, "fed-march",
            "outcomes share their event's group"
        );
        let other = listed_from_gamma(&market(true), &tags, "fed-march", &cfg, now).unwrap_err();
        assert!(other.contains("placeholder"), "{other}");
        // With neg-risk trading off, every neg-risk outcome is excluded.
        cfg.neg_risk_trading = false;
        let off = listed_from_gamma(&market(false), &tags, "fed-march", &cfg, now).unwrap_err();
        assert!(off.contains("neg risk"), "{off}");
    }

    #[test]
    fn gamma_rank_uses_present_fields_and_keeps_a_zero_volume() {
        let market = serde_json::json!({
            "liquidityNum": "1500.25",
            "liquidity": "1",
            "volume24hr": "0",
            "volumeNum": "40",
            "spread": "0.02",
            "acceptingOrders": false,
            "enableOrderBook": true
        });
        let meta = gamma_rank_meta(&market);
        assert_eq!(meta.liquidity_usd, dec("1500.25"));
        assert_eq!(meta.volume_24h_usd, Decimal::ZERO);
        assert_eq!(meta.spread, Some(dec("0.02")));
        assert!(!meta.accepting_orders);
    }

    #[test]
    fn gamma_rank_prefers_recent_volume_and_assumes_tradable_when_flags_are_absent() {
        let market = serde_json::json!({
            "volume24hr": "80",
            "volume": "99999"
        });
        let meta = gamma_rank_meta(&market);
        assert_eq!(meta.volume_24h_usd, dec("80"));
        assert!(meta.accepting_orders);
        assert!(meta.spread.is_none());

        let closed_book = serde_json::json!({ "enableOrderBook": false });
        assert!(!gamma_rank_meta(&closed_book).accepting_orders);
    }

    #[test]
    fn gamma_events_url_requests_the_next_page() {
        let url = gamma_events_page_url("https://gamma-api.polymarket.com/", "politics", 50);
        assert_eq!(
            url,
            "https://gamma-api.polymarket.com/events?closed=false&limit=50&offset=50&tag_slug=politics"
        );
        assert_eq!(
            gamma_markets_page_url("https://gamma-api.polymarket.com", 100),
            "https://gamma-api.polymarket.com/markets?closed=false&active=true&limit=100&offset=100"
        );
    }

    #[test]
    fn print_pages_dedupe_rows_and_parse_both_tokens() {
        let row = |tx: &str, token: &str, ts: i64| {
            serde_json::json!({
                "condition_id": "c1",
                "token_id": token,
                "transaction_hash": tx,
                "price": "0.40",
                "size": "10",
                "timestamp": ts,
                "side": "SELL"
            })
        };
        let page = serde_json::json!({
            "data": [
                row("t1", "Y", 1_800_000_000),
                row("t1", "Y", 1_800_000_000),
                row("t2", "N", 1_800_000_000_000i64),
                row("t3", "OTHER", 1_800_000_000)
            ],
            "pagination": { "next_cursor": "cursor-2" }
        });
        let mut seen = BTreeSet::new();
        let prints = parse_print_page(&page, "c1", "Y", "N", &mut seen);
        assert_eq!(prints.len(), 2);
        assert_eq!(prints[0].leg, Leg::Yes);
        assert_eq!(prints[1].leg, Leg::No);
        assert_eq!(prints[1].ts, 1_800_000_000);
        assert_eq!(page_next_cursor(&page).as_deref(), Some("cursor-2"));
        assert_eq!(page_oldest_ts(&page), Some(1_800_000_000));
        // Re-reading the same page adds nothing (duplicates are controlled across pages).
        assert!(parse_print_page(&page, "c1", "Y", "N", &mut seen).is_empty());
    }

    #[test]
    fn trade_pagination_stops_at_end_old_window_or_cap_and_marks_saturation() {
        let since = 1_800_000_000;
        assert_eq!(
            trade_page_action(500, Some("next"), Some(since + 10), since, 1, 5),
            TradePageAction::Next
        );
        assert_eq!(
            trade_page_action(10, None, Some(since + 10), since, 1, 5),
            TradePageAction::Done
        );
        assert_eq!(
            trade_page_action(500, Some("next"), Some(since - 1), since, 1, 5),
            TradePageAction::Done
        );
        assert_eq!(
            trade_page_action(500, Some("next"), Some(since + 10), since, 5, 5),
            TradePageAction::Saturated
        );
        assert_eq!(
            trade_page_action(0, Some("next"), None, since, 1, 5),
            TradePageAction::Done
        );
    }
}
