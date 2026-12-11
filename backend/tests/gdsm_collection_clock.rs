//! Paper tick input: the step clock is read after the venue reads, and only prints
//! for the market's own YES/NO tokens reach the engine.
//! The venue is a local TCP server with a deliberate delay. It is not Polymarket.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::Utc;
use pommarket::gdsm::{collect_snaps, Aggressor, Leg, ListedMarket};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CONDITION: &str = "cond-collection-clock";
const YES: &str = "yes-collection-clock";
const NO: &str = "no-collection-clock";
const READ_DELAY: Duration = Duration::from_millis(600);

/// Serves one book per token and the given trade tape. Every read waits `READ_DELAY`.
async fn serve_slow_venue(trades_body: String) -> String {
    serve_venue(trades_body, 0, String::new()).await
}

/// Like `serve_slow_venue`, but each book last changed `book_age_secs` ago and its
/// response carries `book_headers`. `{date}` in the headers becomes the serve time
/// as an HTTP date.
async fn serve_venue(trades_body: String, book_age_secs: i64, book_headers: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let trades_body = trades_body.clone();
            let book_headers = book_headers.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let text = String::from_utf8_lossy(&buf).to_string();
                let path = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                tokio::time::sleep(READ_DELAY).await;
                let mut extra = String::new();
                let body = if path.starts_with("/books") {
                    // Batched `POST /books`: one row per requested token, matched by asset_id.
                    extra = book_headers.replace(
                        "{date}",
                        &Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                    );
                    let stamp_ms = Utc::now().timestamp_millis() - book_age_secs * 1000;
                    let row = |token: &str| {
                        format!(
                            r#"{{"asset_id":"{token}","bids":[{{"price":"0.55","size":"200"}}],"asks":[{{"price":"0.61","size":"200"}}],"tick_size":"0.01","timestamp":"{stamp_ms}"}}"#
                        )
                    };
                    format!("[{},{}]", row(YES), row(NO))
                } else if path.starts_with("/book") {
                    extra = book_headers.replace(
                        "{date}",
                        &Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                    );
                    let stamp_ms = Utc::now().timestamp_millis() - book_age_secs * 1000;
                    format!(
                        r#"{{"bids":[{{"price":"0.55","size":"200"}}],"asks":[{{"price":"0.61","size":"200"}}],"tick_size":"0.01","timestamp":{stamp_ms}}}"#
                    )
                } else if path.starts_with("/v2/trades") {
                    trades_body
                } else {
                    "{}".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn market() -> ListedMarket {
    ListedMarket {
        condition_id: CONDITION.into(),
        event_group: "iran".into(),
        title: "Collection clock".into(),
        yes_token: YES.into(),
        no_token: NO.into(),
        end_ts: Utc::now().timestamp() + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        neg_risk: false,
        closed: false,
    }
}

#[tokio::test]
async fn paper_step_clock_is_read_after_the_venue_reads() {
    let base = serve_slow_venue(r#"{"data":[]}"#.into()).await;
    let client = PublicClient::new(base.clone(), base.clone(), base.clone());

    // Prints are read first, then both books in one `POST /books` batch: two
    // sequential venue phases, at least 1.2 s, so the second has moved on.
    let before = Utc::now().timestamp();
    let started = Instant::now();
    let collected = collect_snaps(&client, &base, &[market()], before, &BTreeMap::new()).await;
    let took = started.elapsed();

    assert!(collected.misses.is_empty(), "{:?}", collected.misses);
    assert_eq!(collected.snaps.len(), 1);
    assert!(
        took >= READ_DELAY * 2,
        "two sequential venue phases should take at least {:?}, took {took:?}",
        READ_DELAY * 2
    );
    assert!(
        collected.collected_at >= before + 1,
        "step clock {} was read before the venue reads finished (collection started at {before}, took {took:?})",
        collected.collected_at
    );
    assert!(
        collected.snaps[0].book_ts <= collected.collected_at,
        "book clock {} is later than the step clock {}",
        collected.snaps[0].book_ts,
        collected.collected_at
    );
}

#[tokio::test]
async fn only_this_markets_yes_and_no_prints_reach_the_engine() {
    let now = Utc::now().timestamp();
    let tape = format!(
        r#"{{"data":[
            {{"condition_id":"{CONDITION}","token_id":"{YES}","side":"SELL","price":0.30,"size":55,"timestamp":{now},"transaction_hash":"0xaaa"}},
            {{"condition_id":"{CONDITION}","token_id":"{NO}","side":"SELL","price":0.20,"size":10,"timestamp":{now},"transaction_hash":"0xbbb"}},
            {{"condition_id":"{CONDITION}","token_id":"some-other-token","side":"SELL","price":0.30,"size":900,"timestamp":{now},"transaction_hash":"0xccc"}},
            {{"condition_id":"cond-some-other-market","token_id":"{YES}","side":"SELL","price":0.30,"size":900,"timestamp":{now},"transaction_hash":"0xddd"}},
            {{"condition_id":"{CONDITION}","token_id":"{YES}","side":"SELL","price":0.30,"size":900,"timestamp":{now}}}
        ]}}"#
    );
    let base = serve_slow_venue(tape).await;
    let client = PublicClient::new(base.clone(), base.clone(), base.clone());
    let collected = collect_snaps(&client, &base, &[market()], now, &BTreeMap::new()).await;

    assert!(collected.misses.is_empty(), "{:?}", collected.misses);
    let prints = &collected.snaps[0].trades;
    assert_eq!(
        prints.len(),
        2,
        "only the two prints on this market's tokens with a transaction hash: {prints:?}"
    );

    let yes = prints
        .iter()
        .find(|p| p.leg == Leg::Yes)
        .expect("YES print");
    assert_eq!(yes.price, Decimal::new(30, 2));
    assert_eq!(yes.size, Decimal::from(55));
    assert_eq!(yes.aggressor, Aggressor::Sell);

    let no = prints.iter().find(|p| p.leg == Leg::No).expect("NO print");
    assert_eq!(no.price, Decimal::new(20, 2));
    assert_eq!(no.size, Decimal::from(10));
    assert_eq!(no.aggressor, Aggressor::Sell);
}

#[tokio::test]
async fn an_uncached_venue_date_confirms_a_quiet_book_and_a_cached_one_does_not() {
    // Both books last changed 60 s ago. Only the serve clock differs.
    let quiet = serve_venue(
        r#"{"data":[]}"#.into(),
        60,
        "Date: {date}\r\ncf-cache-status: DYNAMIC\r\n".into(),
    )
    .await;
    let cached = serve_venue(
        r#"{"data":[]}"#.into(),
        60,
        "Date: {date}\r\ncf-cache-status: HIT\r\nAge: 30\r\n".into(),
    )
    .await;
    let silent = serve_venue(r#"{"data":[]}"#.into(), 60, String::new()).await;

    let before = Utc::now().timestamp();
    let read = |base: String| async move {
        let client = PublicClient::new(base.clone(), base.clone(), base.clone());
        let collected = collect_snaps(
            &client,
            &base,
            &[market()],
            Utc::now().timestamp(),
            &BTreeMap::new(),
        )
        .await;
        assert!(collected.misses.is_empty(), "{:?}", collected.misses);
        collected.snaps[0].clone()
    };

    let snap = read(quiet).await;
    assert!(snap.data_ok);
    assert!(
        // Stamped "60 s before the serve"; the serve follows `before` by the read delay.
        snap.book_ts <= before - 50,
        "the book itself is a minute old"
    );
    assert!(
        snap.venue_confirmed_ts >= before,
        "an uncached venue Date confirms the book now: {} < {before}",
        snap.venue_confirmed_ts
    );
    assert!(snap.venue_confirmed_ts >= snap.book_ts);

    let snap = read(cached).await;
    assert_eq!(snap.venue_confirmed_ts, 0, "a cached copy is not evidence");

    let snap = read(silent).await;
    assert_eq!(snap.venue_confirmed_ts, 0, "no venue Date, no evidence");
}
