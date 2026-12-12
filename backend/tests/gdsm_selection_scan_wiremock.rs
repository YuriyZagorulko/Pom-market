//! `run_strategy_selection_scan` against wiremock Gamma + CLOB (batch size, ranking).

use chrono::{Duration, Utc};
use pommarket::gdsm::{
    normalize_scan_limits, paper_10k, run_strategy_selection_scan, EngineState, SelectionContext,
    SelectionScanLimits,
};
use pommarket::polymarket::http::PublicClient;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn book_json() -> Value {
    json!({
        "bids": [{"price": "0.40", "size": "500"}],
        "asks": [{"price": "0.43", "size": "500"}],
        "tick_size": "0.01",
        "min_order_size": "1"
    })
}

fn gamma_market(index: usize, liquidity: &str) -> Value {
    let cid = format!("m{index:04}");
    let end = (Utc::now() + Duration::days(30)).to_rfc3339();
    json!({
        "conditionId": cid,
        "question": format!("Market {cid}"),
        "endDate": end,
        "negRisk": false,
        "closed": false,
        "clobTokenIds": [format!("{cid}-yes"), format!("{cid}-no")],
        "outcomes": ["Yes", "No"],
        "liquidityNum": liquidity,
        "volume24hr": "500",
        "acceptingOrders": true,
        "enableOrderBook": true
    })
}

fn gamma_events_body(markets: Vec<Value>) -> Value {
    json!([{
        "slug": "geo-bundle",
        "tags": [{"slug": "geopolitics"}],
        "markets": markets
    }])
}

/// One short events page per tag at offset 0. Any later page, or a page size the
/// scan chooses, is answered with an empty list, which ends the walk as complete.
async fn mount_gamma(server: &MockServer, markets: Vec<Value>) {
    let body = gamma_events_body(markets);
    for tag in ["geopolitics", "politics"] {
        Mock::given(method("GET"))
            .and(path("/events"))
            .and(query_param("closed", "false"))
            .and(query_param("offset", "0"))
            .and(query_param("tag_slug", tag))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(if tag == "geopolitics" {
                    body.clone()
                } else {
                    json!([])
                }),
            )
            .with_priority(1)
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(server)
        .await;
}

async fn mount_clob_and_trades(clob: &MockServer, data_api: &MockServer, expected_books: u64) {
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json()))
        .expect(expected_books)
        .mount(clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(data_api)
        .await;
}

fn scan_context() -> SelectionContext {
    SelectionContext {
        config: paper_10k(),
        engine: EngineState::new(rust_decimal::Decimal::from(10_000)),
        universe: vec![],
    }
}

#[tokio::test]
async fn selection_scan_batches_clob_to_max_candidates() {
    let gamma = MockServer::start().await;
    let clob = MockServer::start().await;
    let data_api = MockServer::start().await;
    let markets: Vec<Value> = (0..60)
        .map(|i| {
            let liq = if i == 59 { "9000000" } else { "1000" };
            gamma_market(i, liq)
        })
        .collect();
    mount_gamma(&gamma, markets).await;
    mount_clob_and_trades(&clob, &data_api, 50).await;

    let client = PublicClient::new(data_api.uri(), clob.uri(), gamma.uri());
    let limits = SelectionScanLimits { max_candidates: 25 };
    let report = run_strategy_selection_scan(
        &gamma.uri(),
        &data_api.uri(),
        &client,
        &scan_context(),
        limits,
    )
    .await;

    assert!(report.gamma.error.is_none());
    assert_eq!(report.gamma.listed, 60);
    assert_eq!(report.limits.max_candidates, 25);
    assert_eq!(report.limits.evaluated, 25);
    assert_eq!(report.clob.requested, 25, "CLOB must match analysis batch");
    assert!(report.limits.truncated);
    let ids: Vec<_> = report
        .evaluated_markets
        .iter()
        .map(|m| m.condition_id.as_str())
        .collect();
    assert!(ids.iter().any(|id| *id == "m0059"));
    let mut lex: Vec<String> = (0..60).map(|i| format!("m{i:04}")).collect();
    lex.sort();
    lex.truncate(25);
    assert_ne!(ids, lex, "batch must not be lexicographic take(25)");
}

#[tokio::test]
async fn selection_scan_respects_the_hard_candidate_cap() {
    // The hard cap is 120 since dbe01f2 (documented in the GDSM skill). A request
    // above it is clamped, and CLOB reads stay at two books per capped candidate.
    const CAP: usize = 120;
    let gamma = MockServer::start().await;
    let clob = MockServer::start().await;
    let data_api = MockServer::start().await;
    let markets: Vec<Value> = (0..160).map(|i| gamma_market(i, "2000")).collect();
    mount_gamma(&gamma, markets).await;
    mount_clob_and_trades(&clob, &data_api, 2 * CAP as u64).await;
    let client = PublicClient::new(data_api.uri(), clob.uri(), gamma.uri());
    let limits = normalize_scan_limits(Some(200));
    assert_eq!(limits.max_candidates, CAP);
    let report = run_strategy_selection_scan(
        &gamma.uri(),
        &data_api.uri(),
        &client,
        &scan_context(),
        limits,
    )
    .await;
    assert_eq!(report.limits.evaluated, CAP);
    assert_eq!(report.clob.requested, CAP);
}

#[tokio::test]
async fn ranking_metadata_change_moves_high_id_into_batch() {
    let gamma = MockServer::start().await;
    let clob = MockServer::start().await;
    let data_api = MockServer::start().await;
    let mut markets: Vec<Value> = (0..60).map(|i| gamma_market(i, "1000")).collect();
    markets[59] = gamma_market(59, "1000");
    mount_gamma(&gamma, markets.clone()).await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json()))
        .mount(&clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&data_api)
        .await;
    let client = PublicClient::new(data_api.uri(), clob.uri(), gamma.uri());
    let limits = SelectionScanLimits { max_candidates: 25 };
    let first = run_strategy_selection_scan(
        &gamma.uri(),
        &data_api.uri(),
        &client,
        &scan_context(),
        limits.clone(),
    )
    .await;
    let first_has_top = first
        .evaluated_markets
        .iter()
        .any(|m| m.condition_id == "m0059");

    gamma.reset().await;
    let mut hot = (0..60).map(|i| gamma_market(i, "1000")).collect::<Vec<_>>();
    hot[59] = gamma_market(59, "8000000");
    mount_gamma(&gamma, hot).await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json()))
        .mount(&clob)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .mount(&data_api)
        .await;

    let second = run_strategy_selection_scan(
        &gamma.uri(),
        &data_api.uri(),
        &client,
        &scan_context(),
        limits,
    )
    .await;
    assert!(
        second
            .evaluated_markets
            .iter()
            .any(|m| m.condition_id == "m0059"),
        "high liquidity m0059 should enter batch after metadata change"
    );
    if !first_has_top {
        assert_ne!(
            first
                .evaluated_markets
                .iter()
                .map(|m| m.condition_id.clone())
                .collect::<Vec<_>>(),
            second
                .evaluated_markets
                .iter()
                .map(|m| m.condition_id.clone())
                .collect::<Vec<_>>()
        );
    }
}
