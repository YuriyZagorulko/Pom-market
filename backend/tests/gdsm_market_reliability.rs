//! Market loop reliability: Gamma discovery pagination, retries and completeness,
//! and batched CLOB book collection with per-observation metadata.
//! Every venue here is a local wiremock server. Nothing reaches Polymarket.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use pommarket::gdsm::{collect_snaps, paper_10k, scan_gamma_detail, ListedMarket};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

// ---------------------------------------------------------------- Gamma

fn gamma_event(id: u64) -> Value {
    let cid = format!("0xevent{id:05}");
    let end = (Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    json!({
        "id": id.to_string(),
        "slug": format!("event-{id}"),
        "tags": [{"slug": "geopolitics"}],
        "markets": [{
            "conditionId": cid,
            "question": format!("Will thing {id} happen?"),
            "endDate": end,
            "negRisk": false,
            "closed": false,
            "clobTokenIds": [format!("{cid}-yes"), format!("{cid}-no")],
            "outcomes": ["Yes", "No"],
            "liquidityNum": "2000",
            "volume24hr": "500",
            "acceptingOrders": true,
            "enableOrderBook": true
        }]
    })
}

/// What the catalog does on the n-th geopolitics request (0-based).
type Plan = Box<dyn Fn(usize, usize, &mut Vec<Value>) -> Option<ResponseTemplate> + Send + Sync>;

/// A live ascending-id events listing. `plan` may fail a request or mutate the
/// catalog before the page is cut. Other tags are empty.
struct Catalog {
    events: Mutex<Vec<Value>>,
    calls: Mutex<usize>,
    log: Mutex<Vec<(usize, usize)>>,
    plan: Plan,
}

impl Catalog {
    fn new(count: u64, plan: Plan) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new((1..=count).map(gamma_event).collect()),
            calls: Mutex::new(0),
            log: Mutex::new(vec![]),
            plan,
        })
    }
}

struct CatalogResponder(Arc<Catalog>);

impl Respond for CatalogResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query: BTreeMap<String, String> = request.url.query_pairs().into_owned().collect();
        if query.get("tag_slug").map(String::as_str) != Some("geopolitics") {
            return ResponseTemplate::new(200).set_body_json(json!([]));
        }
        let offset: usize = query
            .get("offset")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let limit: usize = query
            .get("limit")
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);
        let call = {
            let mut calls = self.0.calls.lock().unwrap();
            *calls += 1;
            *calls - 1
        };
        self.0.log.lock().unwrap().push((offset, limit));
        let mut events = self.0.events.lock().unwrap();
        if let Some(response) = (self.0.plan)(call, offset, &mut events) {
            return response;
        }
        let page: Vec<Value> = events.iter().skip(offset).take(limit).cloned().collect();
        ResponseTemplate::new(200).set_body_json(page)
    }
}

async fn gamma_server(catalog: Arc<Catalog>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/events"))
        .respond_with(CatalogResponder(catalog))
        .mount(&server)
        .await;
    server
}

fn no_plan() -> Plan {
    Box::new(|_, _, _| None)
}

#[tokio::test]
async fn gamma_overlapping_pages_list_every_market_once_and_complete() {
    let catalog = Catalog::new(120, no_plan());
    let server = gamma_server(catalog.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    let h = &scan.health;
    assert!(h.complete, "{:?}", h.incomplete_reasons);
    assert!(!scan.truncated);
    assert_eq!(scan.listed.len(), 120);
    assert_eq!(h.markets_distinct, 120);
    assert_eq!(h.pages_failed, 0);
    assert_eq!(h.retries, 0);
    assert_eq!(h.pagination_gaps, 0);
    // Windows overlap by 5 rows: 0, 45, 90 for a 50-row page.
    let offsets: Vec<usize> = catalog
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|(o, _)| *o)
        .collect();
    assert_eq!(offsets, vec![0, 45, 90]);
    assert_eq!(h.overlap_rows_skipped, 10);
    let mut ids: Vec<_> = scan.listed.iter().map(|m| m.condition_id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 120, "no duplicate listings");
    assert!(h.pages_requested >= 3 && h.pages_completed == h.pages_requested);
}

#[tokio::test]
async fn gamma_transient_failure_is_retried_and_the_scan_stays_complete() {
    let catalog = Catalog::new(
        120,
        Box::new(|call, _, _| (call == 1).then(|| ResponseTemplate::new(503))),
    );
    let server = gamma_server(catalog).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    let h = &scan.health;
    assert!(h.complete, "{:?}", h.incomplete_reasons);
    assert_eq!(scan.listed.len(), 120);
    assert_eq!(h.retries, 1);
    assert_eq!(h.pages_retried, 1);
    assert_eq!(h.pages_failed, 0);
}

#[tokio::test]
async fn gamma_garbled_body_is_retried() {
    let catalog = Catalog::new(
        60,
        Box::new(|call, _, _| {
            (call == 0).then(|| {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string("[{\"id\": \"1\", \"slug\": \"cut-off")
            })
        }),
    );
    let server = gamma_server(catalog).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    assert!(scan.health.complete, "{:?}", scan.health.incomplete_reasons);
    assert_eq!(scan.listed.len(), 60);
    assert_eq!(scan.health.retries, 1);
}

#[tokio::test]
async fn gamma_permanent_error_is_not_retried_marks_the_scan_partial_and_keeps_rows() {
    let catalog = Catalog::new(
        200,
        Box::new(|_, offset, _| (offset == 45).then(|| ResponseTemplate::new(404))),
    );
    let server = gamma_server(catalog.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    let h = &scan.health;
    assert!(!h.complete);
    assert!(
        scan.truncated,
        "a partial scan is never reported as a full one"
    );
    assert_eq!(h.retries, 0, "a 404 is permanent");
    assert_eq!(h.pages_failed, 1);
    assert!(h.page_errors.iter().any(|e| e.offset == 45));
    assert!(h.incomplete_reasons.iter().any(|r| r.contains("offset 45")));
    // Rows from the good pages are kept; only the failed window is missing.
    assert!(scan.listed.len() >= 150, "kept {}", scan.listed.len());
    let hits_at_45 = catalog
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|(o, _)| *o == 45)
        .count();
    assert_eq!(hits_at_45, 1);
}

#[tokio::test]
async fn gamma_two_failed_pages_in_a_row_stop_the_walk_as_partial() {
    let catalog = Catalog::new(
        400,
        Box::new(|_, offset, _| (offset >= 45).then(|| ResponseTemplate::new(400))),
    );
    let server = gamma_server(catalog.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    assert!(!scan.health.complete);
    assert_eq!(scan.health.pages_failed, 2);
    assert_eq!(scan.listed.len(), 50);
    assert_eq!(
        catalog.log.lock().unwrap().len(),
        3,
        "bounded: no endless walk"
    );
}

#[tokio::test]
async fn gamma_rows_shifting_between_pages_are_refetched_without_a_skip() {
    // After the first page, ten earlier events close and every later row moves left
    // by more than the 5-row overlap. Without a re-read, events 51..55 are skipped.
    let catalog = Catalog::new(
        120,
        Box::new(|call, _, events| {
            if call == 1 {
                events.drain(0..10);
            }
            None
        }),
    );
    let server = gamma_server(catalog).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    let h = &scan.health;
    assert!(h.complete, "{:?}", h.incomplete_reasons);
    assert_eq!(h.gap_refetches, 1);
    assert_eq!(h.pagination_gaps, 0);
    assert_eq!(
        scan.listed.len(),
        120,
        "every event seen once, none skipped"
    );
}

#[tokio::test]
async fn gamma_persistent_gap_is_reported_and_bounded() {
    // The window at offset 45 always jumps far ahead of the first page.
    let catalog = Catalog::new(
        50,
        Box::new(|_, offset, _| {
            (offset == 45).then(|| {
                let page: Vec<Value> = (500..550).map(gamma_event).collect();
                ResponseTemplate::new(200).set_body_json(page)
            })
        }),
    );
    let server = gamma_server(catalog.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    let h = &scan.health;
    assert!(!h.complete);
    assert_eq!(h.gap_refetches, 1, "one re-read per offset");
    assert_eq!(h.pagination_gaps, 1);
    assert!(h
        .incomplete_reasons
        .iter()
        .any(|r| r.contains("pagination gap")));
    assert!(
        catalog.log.lock().unwrap().len() <= 6,
        "no ping-pong between windows"
    );
}

#[tokio::test]
async fn gamma_walk_ends_on_a_short_page_and_a_runaway_feed_stops_at_the_page_cap() {
    // Short page: 94 events are two pages (0..50, 45..94), the second one short.
    let catalog = Catalog::new(94, no_plan());
    let server = gamma_server(catalog.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    assert!(scan.health.complete);
    assert_eq!(catalog.log.lock().unwrap().len(), 2);
    assert_eq!(scan.listed.len(), 94);

    // A feed that always returns a full page of new rows stops at 100 pages, partial.
    let runaway = Catalog::new(
        0,
        Box::new(|_, offset, _| {
            let first = offset as u64 + 1;
            let page: Vec<Value> = (first..first + 50).map(gamma_event).collect();
            Some(ResponseTemplate::new(200).set_body_json(page))
        }),
    );
    let server = gamma_server(runaway.clone()).await;
    let scan = scan_gamma_detail(&server.uri(), &paper_10k())
        .await
        .unwrap();
    assert!(!scan.health.complete);
    assert!(scan
        .health
        .incomplete_reasons
        .iter()
        .any(|r| r.contains("page cap")));
    assert_eq!(runaway.log.lock().unwrap().len(), 100);
}

// ---------------------------------------------------------------- CLOB books

fn listed(i: usize) -> ListedMarket {
    ListedMarket {
        condition_id: format!("cond-{i}"),
        event_group: format!("group-{i}"),
        title: format!("Market {i}"),
        yes_token: format!("yes-{i}"),
        no_token: format!("no-{i}"),
        end_ts: Utc::now().timestamp() + 30 * 86_400,
        tags: vec!["geopolitics".into()],
        neg_risk: false,
        closed: false,
    }
}

/// A `/books` row. The bid price encodes the token so a mix-up is visible.
fn book_row(token: &str, bid: &str, ts_ms: i64) -> Value {
    json!({
        "asset_id": token,
        "market": "ignored",
        "timestamp": ts_ms.to_string(),
        "hash": format!("h-{token}-{ts_ms}"),
        "bids": [{"price": bid, "size": "100"}],
        "asks": [{"price": "0.90", "size": "100"}],
        "tick_size": "0.01"
    })
}

fn bid_for(token: &str) -> String {
    // yes-i -> 0.1i, no-i -> 0.2i (two decimals)
    let (side, n) = token.split_once('-').unwrap();
    let n: u32 = n.parse().unwrap();
    let base = if side == "yes" { 10 } else { 40 };
    format!("0.{:02}", base + n)
}

/// Answers `POST /books` for the requested tokens, in reverse order, with an
/// unrequested row, a duplicate older row, and without `skip` tokens.
struct BooksResponder {
    now_ms: i64,
    skip: Vec<String>,
    batches: Arc<Mutex<Vec<usize>>>,
}

impl Respond for BooksResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Vec<Value> = serde_json::from_slice(&request.body).unwrap();
        self.batches.lock().unwrap().push(body.len());
        let mut rows = vec![book_row("not-requested", "0.99", self.now_ms)];
        for item in body.iter().rev() {
            let token = item["token_id"].as_str().unwrap().to_string();
            if self.skip.contains(&token) {
                continue;
            }
            // An older duplicate first, then the current row: the newer must win.
            rows.push(book_row(&token, "0.01", self.now_ms - 60_000));
            rows.push(book_row(&token, &bid_for(&token), self.now_ms));
        }
        ResponseTemplate::new(200)
            .insert_header("cf-cache-status", "DYNAMIC")
            .insert_header(
                "date",
                Utc::now()
                    .format("%a, %d %b %Y %H:%M:%S GMT")
                    .to_string()
                    .as_str(),
            )
            .set_body_json(rows)
    }
}

async fn mount_trades(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn books_are_read_in_batches_matched_by_asset_id_newest_row_wins() {
    let clob = MockServer::start().await;
    let data = MockServer::start().await;
    let now_ms = Utc::now().timestamp_millis();
    let batches = Arc::new(Mutex::new(vec![]));
    Mock::given(method("POST"))
        .and(path("/books"))
        .respond_with(BooksResponder {
            now_ms,
            skip: vec![],
            batches: batches.clone(),
        })
        .mount(&clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&clob)
        .await;
    mount_trades(&data).await;
    let markets: Vec<ListedMarket> = (0..60).map(listed).collect();
    let client = PublicClient::new(data.uri(), clob.uri(), "http://gamma.invalid".into());
    let out = collect_snaps(
        &client,
        &data.uri(),
        &markets,
        Utc::now().timestamp(),
        &BTreeMap::new(),
    )
    .await;
    assert!(
        out.misses.is_empty(),
        "{:?}",
        out.misses.first().map(|m| &m.error)
    );
    assert_eq!(out.snaps.len(), 60);
    // 120 tokens in batches of at most 100.
    let mut sizes = batches.lock().unwrap().clone();
    sizes.sort();
    assert_eq!(sizes, vec![20, 100]);
    assert_eq!(out.stats.book_batches, 2);
    assert_eq!(out.stats.book_fallbacks, 0);
    for (market, snap) in markets.iter().zip(&out.snaps) {
        assert_eq!(snap.condition_id, market.condition_id, "request order kept");
        assert_eq!(
            snap.yes.bids[0].price.to_string(),
            bid_for(&market.yes_token)
        );
        assert_eq!(snap.no.bids[0].price.to_string(), bid_for(&market.no_token));
        assert!(snap.data_ok);
        assert_eq!(snap.book_ts, now_ms / 1000);
    }
    let obs = &out.observations[0];
    let yes = obs.yes.as_ref().unwrap();
    assert_eq!(yes.cache_status.as_deref(), Some("DYNAMIC"));
    assert_eq!(yes.book_ts_ms, Some(now_ms));
    assert!(
        yes.venue_served_at.is_some(),
        "uncached response with a Date header"
    );
    assert!(yes.completed_at_ms >= yes.requested_at_ms);
    assert_eq!(obs.validation, "ok");
}

#[tokio::test]
async fn a_token_missing_from_the_batch_is_read_alone_and_a_failed_market_does_not_block_others() {
    let clob = MockServer::start().await;
    let data = MockServer::start().await;
    let now_ms = Utc::now().timestamp_millis();
    Mock::given(method("POST"))
        .and(path("/books"))
        .respond_with(BooksResponder {
            now_ms,
            skip: vec!["yes-1".into(), "no-2".into()],
            batches: Arc::new(Mutex::new(vec![])),
        })
        .mount(&clob)
        .await;
    // yes-1 is served by the single-book fallback; no-2 fails there too.
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", "yes-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "timestamp": now_ms.to_string(),
            "bids": [{"price": bid_for("yes-1"), "size": "100"}],
            "asks": [{"price": "0.90", "size": "100"}],
            "tick_size": "0.01"
        })))
        .expect(1)
        .mount(&clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", "no-2"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&clob)
        .await;
    mount_trades(&data).await;
    let markets: Vec<ListedMarket> = (0..4).map(listed).collect();
    let client = PublicClient::new(data.uri(), clob.uri(), "http://gamma.invalid".into());
    let out = collect_snaps(
        &client,
        &data.uri(),
        &markets,
        Utc::now().timestamp(),
        &BTreeMap::new(),
    )
    .await;
    let ids: Vec<&str> = out.snaps.iter().map(|s| s.condition_id.as_str()).collect();
    assert_eq!(ids, vec!["cond-0", "cond-1", "cond-3"]);
    assert_eq!(out.misses.len(), 1);
    assert_eq!(out.misses[0].condition_id, "cond-2");
    assert_eq!(out.stats.book_fallbacks, 2);
    assert_eq!(out.stats.book_misses, 1);
    assert_eq!(
        out.observations.len(),
        4,
        "one observation per market, failed or not"
    );
    assert_ne!(out.observations[2].validation, "ok");
    assert_eq!(out.observations[1].yes.as_ref().unwrap().source, "single");
}

#[tokio::test]
async fn a_slow_trade_tape_is_bounded_and_does_not_hold_the_other_markets() {
    let clob = MockServer::start().await;
    let data = MockServer::start().await;
    let now_ms = Utc::now().timestamp_millis();
    Mock::given(method("POST"))
        .and(path("/books"))
        .respond_with(BooksResponder {
            now_ms,
            skip: vec![],
            batches: Arc::new(Mutex::new(vec![])),
        })
        .mount(&clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .and(query_param("conditionId", "cond-0"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": []}))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&data)
        .await;
    mount_trades(&data).await;
    let markets: Vec<ListedMarket> = (0..10).map(listed).collect();
    let client = PublicClient::new(data.uri(), clob.uri(), "http://gamma.invalid".into());
    let started = Instant::now();
    let out = collect_snaps(
        &client,
        &data.uri(),
        &markets,
        Utc::now().timestamp(),
        &BTreeMap::new(),
    )
    .await;
    let took = started.elapsed();
    // One 8 s timeout, one retry of it, plus jitter: well under the 30 s stall.
    assert!(took < Duration::from_secs(20), "took {took:?}");
    assert_eq!(out.snaps.len(), 10, "the book still reaches the engine");
    assert!(out.observations[0].trade_error.is_some());
    assert!(out.observations[1..]
        .iter()
        .all(|o| o.trade_error.is_none()));
    assert_eq!(out.stats.trade_retries, 1);
    assert!(out.stats.peak_in_flight <= 16);
    let _ = Decimal::ZERO;
}
