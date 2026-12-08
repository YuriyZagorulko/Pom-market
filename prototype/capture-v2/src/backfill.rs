//! Historical trade backfill. This does not start a socket and does not
//! invent an order book from fills.
//!
//! Official contract (Data API v2 `GET /v2/trades`, read 2026-12-07):
//! envelope `{ data, pagination }`, keyset cursor, `has_more` is exact,
//! `429` and `503` carry `Retry-After` seconds, condition queries ignore
//! `start`/`end` and serve a fixed three-year window. Filters must stay
//! identical across pages. `filter_amount=0` is sent because the API
//! default of 0.01 shares would drop smaller prints.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{format_decimal, parse_decimal, stable_id, CaptureEvent};
use crate::normalize::from_data_api_trade;

pub const SOURCE: &str = "data_api_v2_trades";

#[derive(Debug, thiserror::Error)]
pub enum BackfillError {
    #[error("{0}")]
    Message(String),
    #[error("rate limited after {attempts} attempts")]
    RateLimited { attempts: u32 },
    #[error("transport: {0}")]
    Transport(String),
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_in_flight: usize,
    pub min_interval_ms: u64,
    pub max_retries: u32,
    pub page_limit: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_in_flight: 1,
            min_interval_ms: 50,
            max_retries: 5,
            page_limit: 1000,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PageQuery {
    pub condition_id: String,
    pub taker_only: bool,
    pub limit: u32,
    pub cursor: Option<String>,
    pub filter_amount: &'static str,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PageResponse {
    pub status: u16,
    pub body: String,
    pub retry_after_ms: Option<u64>,
}

pub trait TradePages {
    fn fetch(&mut self, query: &PageQuery) -> Result<PageResponse, BackfillError>;
}

pub trait Clock {
    fn sleep_ms(&mut self, ms: u64);
}

#[derive(Default)]
pub struct ManualClock {
    pub slept_ms: Vec<u64>,
}

impl Clock for ManualClock {
    fn sleep_ms(&mut self, ms: u64) {
        self.slept_ms.push(ms);
    }
}

pub struct RealClock;

impl Clock for RealClock {
    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

pub trait EventSink {
    fn accept(&mut self, event: CaptureEvent) -> Result<(), BackfillError>;

    /// Called after a page is accepted and before the cursor is saved.
    /// The store sink fsyncs the WAL and the dedup batch. A failure leaves
    /// the cursor where it was.
    fn sync_accepted(&mut self) -> Result<(), BackfillError> {
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub condition_id: String,
    pub taker_only: bool,
    pub filter_amount: String,
    pub page_limit: u32,
    pub cursor: Option<String>,
    pub pages_committed: u64,
    pub rows_committed: u64,
    pub duplicates: u64,
    pub complete: bool,
    /// Condition queries ignore start/end. This is not a caller-chosen window.
    pub window: String,
    pub bounds_honored: bool,
    pub l2: String,
    pub trades: String,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunReport {
    pub progress: Progress,
    pub requests: u64,
}

#[derive(Debug)]
pub struct ParsedPage {
    pub rows: Vec<Value>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

pub fn parse_trades_page(body: &str) -> Result<ParsedPage, BackfillError> {
    let value: Value =
        serde_json::from_str(body).map_err(|err| BackfillError::Message(err.to_string()))?;
    let data = value
        .get("data")
        .and_then(|item| item.as_array())
        .ok_or_else(|| BackfillError::Message("trades page is missing data[]".into()))?;
    let pagination = value
        .get("pagination")
        .ok_or_else(|| BackfillError::Message("trades page is missing pagination".into()))?;
    let has_more = pagination
        .get("has_more")
        .and_then(|item| item.as_bool())
        .ok_or_else(|| BackfillError::Message("pagination.has_more is missing".into()))?;
    let next_cursor = match pagination.get("next_cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => {
            return Err(BackfillError::Message(
                "pagination.next_cursor is not a string".into(),
            ))
        }
    };
    if has_more && next_cursor.is_none() {
        return Err(BackfillError::Message(
            "has_more is true and next_cursor is null".into(),
        ));
    }
    if !has_more && next_cursor.is_some() {
        return Err(BackfillError::Message(
            "has_more is false and next_cursor is set".into(),
        ));
    }
    Ok(ParsedPage {
        rows: data.clone(),
        next_cursor,
        has_more,
    })
}

pub fn run(
    root: &Path,
    condition_id: &str,
    taker_only: bool,
    limits: &Limits,
    source: &mut dyn TradePages,
    clock: &mut dyn Clock,
    sink: &mut dyn EventSink,
) -> Result<RunReport, BackfillError> {
    if limits.max_in_flight == 0 {
        return Err(BackfillError::Message(
            "max_in_flight must be at least 1".into(),
        ));
    }
    if limits.max_in_flight != 1 {
        return Err(BackfillError::Message(
            "this runner serves one condition at a time; raise concurrency only with a measured rate budget".into(),
        ));
    }
    if !(1..=1000).contains(&limits.page_limit) {
        return Err(BackfillError::Message("page_limit must be 1..=1000".into()));
    }
    let path = progress_path(root, condition_id, taker_only);
    let mut progress = load_progress(&path, condition_id, taker_only, limits.page_limit)?;
    if progress.complete {
        return Ok(RunReport {
            progress,
            requests: 0,
        });
    }
    let mut requests = 0u64;
    loop {
        let query = PageQuery {
            condition_id: condition_id.to_string(),
            taker_only,
            limit: limits.page_limit,
            cursor: progress.cursor.clone(),
            filter_amount: "0",
        };
        let response = match fetch_with_retry(&query, limits, source, clock, &mut requests) {
            Ok(response) => response,
            Err(err) => {
                progress.last_error = Some(err.to_string());
                progress.trades = "INCOMPLETE".into();
                progress.complete = false;
                save_progress(&path, &progress)?;
                return Err(err);
            }
        };
        if response.status != 200 {
            progress.last_error = Some(format!("HTTP {}", response.status));
            progress.trades = "INCOMPLETE".into();
            save_progress(&path, &progress)?;
            return Err(BackfillError::Message(
                progress.last_error.clone().unwrap_or_default(),
            ));
        }
        let page = match parse_trades_page(&response.body) {
            Ok(page) => page,
            Err(err) => {
                progress.last_error = Some(err.to_string());
                progress.trades = "INCOMPLETE".into();
                save_progress(&path, &progress)?;
                return Err(err);
            }
        };
        if page.has_more && page.next_cursor.as_ref() == query.cursor.as_ref() {
            let err = BackfillError::Message("cursor did not advance".into());
            progress.last_error = Some(err.to_string());
            progress.trades = "INCOMPLETE".into();
            save_progress(&path, &progress)?;
            return Err(err);
        }
        for row in &page.rows {
            let raw = row.to_string();
            let mut event =
                from_data_api_trade(&raw, received_now_us()).map_err(BackfillError::Message)?;
            event.event_id = stable_id(SOURCE, "trade", &canonical_identity(row));
            event.source = format!("{SOURCE}:taker_only={taker_only}");
            event.provenance = "BACKFILLED".into();
            event.wallet_role = if taker_only {
                Some("taker_by_query_mode".into())
            } else {
                None
            };
            match sink.accept(event) {
                Ok(()) => progress.rows_committed += 1,
                Err(BackfillError::Message(text)) if text.starts_with("duplicate") => {
                    progress.duplicates += 1;
                }
                Err(err) => {
                    progress.last_error = Some(err.to_string());
                    progress.trades = "INCOMPLETE".into();
                    save_progress(&path, &progress)?;
                    return Err(err);
                }
            }
        }
        if let Err(err) = sink.sync_accepted() {
            progress.last_error = Some(err.to_string());
            progress.trades = "INCOMPLETE".into();
            progress.complete = false;
            save_progress(&path, &progress)?;
            return Err(err);
        }
        progress.pages_committed += 1;
        progress.cursor = page.next_cursor.clone();
        progress.last_error = None;
        if !page.has_more {
            progress.complete = true;
            progress.trades = "BACKFILLED".into();
            progress.l2 = "UNAVAILABLE".into();
            save_progress(&path, &progress)?;
            return Ok(RunReport { progress, requests });
        }
        progress.trades = "INCOMPLETE".into();
        save_progress(&path, &progress)?;
        if limits.min_interval_ms > 0 {
            clock.sleep_ms(limits.min_interval_ms);
        }
    }
}

fn fetch_with_retry(
    query: &PageQuery,
    limits: &Limits,
    source: &mut dyn TradePages,
    clock: &mut dyn Clock,
    requests: &mut u64,
) -> Result<PageResponse, BackfillError> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        *requests += 1;
        let response = source.fetch(query)?;
        if response.status == 429 || response.status == 503 {
            if attempt > limits.max_retries {
                return Err(BackfillError::RateLimited { attempts: attempt });
            }
            let wait = response.retry_after_ms.unwrap_or(1000);
            clock.sleep_ms(wait);
            continue;
        }
        return Ok(response);
    }
}

pub fn canonical_identity(row: &Value) -> String {
    let text = |key: &str| {
        row.get(key)
            .map(|value| match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    };
    let decimal = |key: &str| {
        let raw = text(key);
        parse_decimal(&raw).map(format_decimal).unwrap_or(raw)
    };
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        text("condition_id"),
        text("token_id"),
        text("proxy_wallet"),
        text("side"),
        decimal("price"),
        decimal("size"),
        text("timestamp"),
        text("transaction_hash")
    )
}

pub fn progress_path(root: &Path, condition_id: &str, taker_only: bool) -> PathBuf {
    let safe: String = condition_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    root.join("backfill")
        .join(format!("condition={safe}"))
        .join(format!("taker_only={taker_only}.json"))
}

fn load_progress(
    path: &Path,
    condition_id: &str,
    taker_only: bool,
    page_limit: u32,
) -> Result<Progress, BackfillError> {
    if !path.exists() {
        return Ok(fresh(condition_id, taker_only, page_limit));
    }
    let bytes = fs::read(path).map_err(|err| BackfillError::Message(err.to_string()))?;
    let saved: Progress =
        serde_json::from_slice(&bytes).map_err(|err| BackfillError::Message(err.to_string()))?;
    if saved.condition_id != condition_id
        || saved.taker_only != taker_only
        || saved.filter_amount != "0"
        || saved.page_limit != page_limit
    {
        return Err(BackfillError::Message(
            "refusing to resume with different filters; the cursor would re-anchor".into(),
        ));
    }
    Ok(saved)
}

fn fresh(condition_id: &str, taker_only: bool, page_limit: u32) -> Progress {
    Progress {
        condition_id: condition_id.to_string(),
        taker_only,
        filter_amount: "0".into(),
        page_limit,
        cursor: None,
        pages_committed: 0,
        rows_committed: 0,
        duplicates: 0,
        complete: false,
        window: "condition_fixed_three_years".into(),
        bounds_honored: false,
        l2: "UNAVAILABLE".into(),
        trades: "INCOMPLETE".into(),
        last_error: None,
    }
}

fn save_progress(path: &Path, progress: &Progress) -> Result<(), BackfillError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| BackfillError::Message(err.to_string()))?;
    }
    let body = serde_json::to_vec_pretty(progress)
        .map_err(|err| BackfillError::Message(err.to_string()))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &body).map_err(|err| BackfillError::Message(err.to_string()))?;
    fs::rename(&tmp, path).map_err(|err| BackfillError::Message(err.to_string()))?;
    Ok(())
}

fn received_now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_micros() as i64)
        .unwrap_or(0)
}

/// Live Data API client. Not used by tests.
pub struct HttpTrades {
    pub base: String,
}

impl TradePages for HttpTrades {
    fn fetch(&mut self, query: &PageQuery) -> Result<PageResponse, BackfillError> {
        let mut url = format!(
            "{}/v2/trades?condition={}&limit={}&taker_only={}&filter_amount={}",
            self.base.trim_end_matches('/'),
            query.condition_id,
            query.limit,
            query.taker_only,
            query.filter_amount
        );
        if let Some(cursor) = &query.cursor {
            url.push_str("&cursor=");
            url.push_str(&urlencoding_min(cursor));
        }
        match ureq::get(&url).call() {
            Ok(response) => Ok(PageResponse {
                status: response.status(),
                body: response
                    .into_string()
                    .map_err(|err| BackfillError::Transport(err.to_string()))?,
                retry_after_ms: None,
            }),
            Err(ureq::Error::Status(status, response)) => {
                let retry_after_ms = response
                    .header("retry-after")
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(|seconds| seconds.saturating_mul(1000));
                let body = response.into_string().unwrap_or_default();
                Ok(PageResponse {
                    status,
                    body,
                    retry_after_ms,
                })
            }
            Err(err) => Err(BackfillError::Transport(err.to_string())),
        }
    }
}

fn urlencoding_min(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub struct TailPoll {
    pub events: Vec<CaptureEvent>,
    pub completeness: String,
    pub requests: u64,
}

/// One newest page. Condition queries do not honor a time window, so this is
/// an overlap read. Callers dedup. It does not mean the three-year tape is complete.
pub fn poll_newest_page(
    condition_id: &str,
    taker_only: bool,
    limit: u32,
    source: &mut dyn TradePages,
) -> Result<TailPoll, BackfillError> {
    let response = source.fetch(&PageQuery {
        condition_id: condition_id.to_string(),
        taker_only,
        limit,
        cursor: None,
        filter_amount: "0",
    })?;
    if response.status == 429 || response.status == 503 {
        return Err(BackfillError::RateLimited { attempts: 1 });
    }
    if response.status != 200 {
        return Err(BackfillError::Message(format!("HTTP {}", response.status)));
    }
    let page = parse_trades_page(&response.body)?;
    let mut events = Vec::new();
    for row in &page.rows {
        let raw = row.to_string();
        let mut event = from_data_api_trade(&raw, 0).map_err(BackfillError::Message)?;
        event.event_id = stable_id(SOURCE, "trade", &canonical_identity(row));
        event.source = format!("{SOURCE}:taker_only={taker_only}");
        event.provenance = "BACKFILLED".into();
        event.wallet_role = if taker_only {
            Some("taker_by_query_mode".into())
        } else {
            None
        };
        events.push(event);
    }
    Ok(TailPoll {
        events,
        completeness: "newest_page_overlap_not_a_bounded_window".into(),
        requests: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::BookRegistry;
    use crate::event::CaptureEvent;
    use std::collections::HashSet;

    struct Script {
        pages: Vec<PageResponse>,
    }

    impl TradePages for Script {
        fn fetch(&mut self, _query: &PageQuery) -> Result<PageResponse, BackfillError> {
            if self.pages.is_empty() {
                return Err(BackfillError::Message("no more scripted pages".into()));
            }
            Ok(self.pages.remove(0))
        }
    }

    struct Mem {
        ids: HashSet<String>,
        events: Vec<CaptureEvent>,
    }

    impl EventSink for Mem {
        fn accept(&mut self, event: CaptureEvent) -> Result<(), BackfillError> {
            if !self.ids.insert(event.event_id.clone()) {
                return Err(BackfillError::Message(format!(
                    "duplicate {}",
                    event.event_id
                )));
            }
            self.events.push(event);
            Ok(())
        }
    }

    fn envelope(row: &str, cursor: Option<&str>, has_more: bool) -> String {
        let cursor = match cursor {
            Some(value) => format!("\"{value}\""),
            None => "null".into(),
        };
        format!(
            r#"{{"data":[{row}],"pagination":{{"limit":1,"offset":0,"has_more":{has_more},"next_cursor":{cursor}}}}}"#
        )
    }

    fn row(price: &str) -> String {
        format!(
            r#"{{"proxy_wallet":"0xabc","side":"BUY","token_id":"tok","condition_id":"0xcond","size":"1.50","price":"{price}","timestamp":1796601395,"outcome":"Yes","transaction_hash":"0xtx","title":"","slug":"","icon":"","event_slug":"","outcome_index":0,"name":"","pseudonym":"","bio":"","profile_image":"","profile_image_optimized":""}}"#
        )
    }

    fn limits() -> Limits {
        Limits {
            min_interval_ms: 0,
            ..Limits::default()
        }
    }

    #[test]
    fn backfill_is_resumable_idempotent_and_does_not_build_a_book() {
        let dir = std::env::temp_dir().join(format!("cap-v2-bf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let row_a = row("0.30");
        let row_b = row("0.40");
        let mut source = Script {
            pages: vec![
                PageResponse {
                    status: 429,
                    body: "{}".into(),
                    retry_after_ms: Some(25),
                },
                PageResponse {
                    status: 200,
                    body: envelope(&row_a, Some("cursor-1"), true),
                    retry_after_ms: None,
                },
            ],
        };
        let mut clock = ManualClock::default();
        let mut sink = Mem {
            ids: HashSet::new(),
            events: Vec::new(),
        };
        let err = run(
            &dir,
            "0xcond",
            true,
            &limits(),
            &mut source,
            &mut clock,
            &mut sink,
        );
        assert!(err.is_err(), "script ended before the last page");
        assert_eq!(clock.slept_ms, vec![25]);
        assert_eq!(sink.events.len(), 1);
        assert_eq!(sink.events[0].provenance, "BACKFILLED");
        assert_eq!(
            sink.events[0].wallet_role.as_deref(),
            Some("taker_by_query_mode")
        );

        let mut source = Script {
            pages: vec![PageResponse {
                status: 200,
                body: envelope(&row_b, None, false),
                retry_after_ms: None,
            }],
        };
        let report = run(
            &dir,
            "0xcond",
            true,
            &limits(),
            &mut source,
            &mut clock,
            &mut sink,
        )
        .unwrap();
        assert!(report.progress.complete);
        assert_eq!(report.progress.l2, "UNAVAILABLE");
        assert_eq!(report.progress.trades, "BACKFILLED");
        assert!(!report.progress.bounds_honored);
        assert_eq!(sink.events.len(), 2);

        let mut source = Script { pages: Vec::new() };
        let again = run(
            &dir,
            "0xcond",
            true,
            &limits(),
            &mut source,
            &mut clock,
            &mut sink,
        )
        .unwrap();
        assert_eq!(again.requests, 0);
        assert_eq!(sink.events.len(), 2);

        let mut books = BookRegistry::default();
        for event in &mut sink.events {
            books.observe(event);
        }
        let book = books.tokens.get("tok").unwrap();
        assert!(book.bids.is_empty());
        assert!(book.asks.is_empty());
        assert_eq!(book.quality, crate::book::Quality::WaitingForSnapshot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stuck_cursor_is_an_error_and_not_a_completed_window() {
        let dir = std::env::temp_dir().join(format!("cap-v2-bf-stuck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let body = envelope(&row("0.2"), Some("same"), true);
        let mut source = Script {
            pages: vec![
                PageResponse {
                    status: 200,
                    body: body.clone(),
                    retry_after_ms: None,
                },
                PageResponse {
                    status: 200,
                    body,
                    retry_after_ms: None,
                },
            ],
        };
        let mut clock = ManualClock::default();
        let mut sink = Mem {
            ids: HashSet::new(),
            events: Vec::new(),
        };
        let err = run(
            &dir,
            "0xcond",
            false,
            &limits(),
            &mut source,
            &mut clock,
            &mut sink,
        )
        .unwrap_err();
        assert!(err.to_string().contains("cursor did not advance"));
        let saved: Progress =
            serde_json::from_slice(&fs::read(progress_path(&dir, "0xcond", false)).unwrap())
                .unwrap();
        assert!(!saved.complete);
        assert_eq!(saved.trades, "INCOMPLETE");
        assert!(sink.events[0].wallet_role.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_more_without_a_cursor_is_rejected() {
        let err = parse_trades_page(
            r#"{"data":[],"pagination":{"limit":1,"offset":0,"has_more":true,"next_cursor":null}}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("has_more"));
    }

    #[test]
    fn the_live_page_is_an_overlap_and_not_a_completed_history() {
        let row = row("0.40");
        let mut source = Script {
            pages: vec![PageResponse {
                status: 200,
                body: envelope(&row, None, false),
                retry_after_ms: None,
            }],
        };
        let polled = poll_newest_page("0xcond", true, 1, &mut source).unwrap();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].provenance, "BACKFILLED");
        assert_eq!(
            polled.events[0].wallet_role.as_deref(),
            Some("taker_by_query_mode")
        );
        assert!(polled.completeness.contains("not_a_bounded_window"));
        let again = poll_newest_page("0xcond", true, 1, &mut source);
        assert!(
            again.is_err(),
            "the script has no second page; the caller must retry, not invent coverage"
        );
    }

    #[test]
    fn a_sync_failure_does_not_advance_the_trade_cursor() {
        struct Boom;
        impl EventSink for Boom {
            fn accept(&mut self, _event: CaptureEvent) -> Result<(), BackfillError> {
                Ok(())
            }
            fn sync_accepted(&mut self) -> Result<(), BackfillError> {
                Err(BackfillError::Message("wal sync failed".into()))
            }
        }
        let dir = std::env::temp_dir().join(format!("capv2-cursor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let row = row("0.40");
        let mut source = Script {
            pages: vec![PageResponse {
                status: 200,
                body: envelope(&row, Some("next-page"), true),
                retry_after_ms: None,
            }],
        };
        let err = run(
            &dir,
            "0xcond",
            true,
            &Limits {
                min_interval_ms: 0,
                ..Limits::default()
            },
            &mut source,
            &mut ManualClock::default(),
            &mut Boom,
        )
        .unwrap_err();
        assert!(err.to_string().contains("wal sync failed"));
        let saved: Progress =
            serde_json::from_slice(&fs::read(progress_path(&dir, "0xcond", true)).unwrap())
                .unwrap();
        assert!(saved.cursor.is_none());
        assert!(!saved.complete);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_same_fill_with_a_different_json_price_spelling_is_one_trade() {
        let mut left: Value = serde_json::from_str(&row("0.30")).unwrap();
        let mut right = left.clone();
        right["price"] = serde_json::json!(0.3);
        left["price"] = serde_json::json!("0.30");
        assert_eq!(canonical_identity(&left), canonical_identity(&right));
    }
}
