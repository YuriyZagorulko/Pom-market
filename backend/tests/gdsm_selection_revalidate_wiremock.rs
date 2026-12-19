//! Apply-time revalidation against wiremock CLOB/Data API (no live Polymarket).

use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{paper_10k, revalidate_auto_add, EngineState, ListedMarket};
use rust_decimal::Decimal;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn listed(snap: &pommarket::gdsm::MarketSnap) -> ListedMarket {
    ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    }
}

/// A venue book stamped `ts` (seconds). A book without the venue `timestamp`
/// is invalid data and fails the freshness screen before tape is looked at.
fn book_json_at(ts: i64) -> serde_json::Value {
    json!({
        "timestamp": (ts * 1000).to_string(),
        "bids": [{"price": "0.40", "size": "500"}],
        "asks": [{"price": "0.43", "size": "500"}],
        "tick_size": "0.01",
        "min_order_size": "1"
    })
}

#[tokio::test]
async fn revalidate_rejects_partial_tape_on_wiremock() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let market = listed(&snap);
    let server = MockServer::start().await;
    let yes = market.yes_token.clone();
    let no = market.no_token.clone();
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", yes.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json_at(now - 2)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", no.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json_at(now - 2)))
        .mount(&server)
        .await;
    let trades = json!({
        "data": [
            {
                "condition_id": market.condition_id,
                "token_id": market.yes_token,
                "side": "SELL",
                "price": "0.35",
                "size": "10",
                "timestamp": now - 10,
                "transaction_hash": "0xabc1"
            },
            // A NO buyer: through a MINT match it is one more seller into YES bids
            // (YES at 0.55), never a way out. A NO *seller* at 0.45 would be a buyer of
            // YES at 0.55 through a MERGE match, i.e. an exit, and would make the tape a
            // whole cycle (2026-12-19).
            {
                "condition_id": market.condition_id,
                "token_id": market.no_token,
                "side": "BUY",
                "price": "0.45",
                "size": "10",
                "timestamp": now - 5,
                "transaction_hash": "0xabc2"
            }
        ]
    });
    Mock::given(method("GET"))
        .and(path("/v2/trades"))
        .respond_with(ResponseTemplate::new(200).set_body_json(trades))
        .mount(&server)
        .await;
    let uri = server.uri();
    let client = pommarket::polymarket::http::PublicClient::new(
        uri.clone(),
        uri.clone(),
        "http://gamma.invalid".into(),
    );
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let out = revalidate_auto_add(&client, &uri, &market, &cfg, &state, now).await;
    assert!(!out.passed);
    assert_eq!(
        out.reason_code,
        Some(pommarket::gdsm::codes::APPLY_REVALIDATE_TAPE)
    );
}

#[tokio::test]
async fn revalidate_fails_on_clob_500() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let market = listed(&snap);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let uri = server.uri();
    let client = pommarket::polymarket::http::PublicClient::new(
        uri.clone(),
        uri.clone(),
        "http://gamma.invalid".into(),
    );
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let out = revalidate_auto_add(&client, &uri, &market, &cfg, &state, now).await;
    assert!(!out.passed);
}
