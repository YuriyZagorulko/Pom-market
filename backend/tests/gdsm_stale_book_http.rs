//! Stale and invalid books through `PublicClient` and `collect_snaps`, then `apply_snaps`.
//! The HTTP server is local. It is not Polymarket and not the running worker.

mod test_support;

use std::sync::{Arc, Mutex};

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::{
    add_market, apply_snaps, collect_snaps, create_strategy, set_status, CreateGdsm, Inventory,
    InventoryPhase, Leg, ListedMarket, OrderSide, OrderStatus, Persisted, QuoteMode, RestingOrder,
    SimMode,
};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;
use test_support::local_pommarket_test_urls;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const CONDITION: &str = "cond-stale-http";
const YES: &str = "yes-stale-http";
const NO: &str = "no-stale-http";

struct Fixture {
    status: u16,
    yes_timestamp: Option<String>,
    no_timestamp: Option<String>,
    trades: String,
}

async fn serve(state: Arc<Mutex<Fixture>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let text = String::from_utf8_lossy(&buf);
                let path = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (code, body) = {
                    let fixture = state.lock().unwrap();
                    if path.starts_with("/book") {
                        if fixture.status != 200 {
                            (fixture.status, "{}".to_string())
                        } else {
                            let yes = path.contains(YES);
                            let (bid, ask) = if yes {
                                ("0.55", "0.61")
                            } else {
                                ("0.64", "0.70")
                            };
                            let stamp = if yes {
                                fixture.yes_timestamp.clone()
                            } else {
                                fixture.no_timestamp.clone()
                            };
                            let clock = stamp
                                .map(|raw| format!(r#","timestamp":{raw}"#))
                                .unwrap_or_default();
                            (
                                200,
                                format!(
                                    r#"{{"bids":[{{"price":"{bid}","size":"200"}}],"asks":[{{"price":"{ask}","size":"200"}}],"tick_size":"0.01"{clock}}}"#
                                ),
                            )
                        }
                    } else if path.starts_with("/v2/trades") {
                        (200, fixture.trades.clone())
                    } else {
                        (404, "{}".into())
                    }
                };
                let reason = if code == 200 { "OK" } else { "ERR" };
                let bytes = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(bytes.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn millis(secs: i64) -> String {
    format!("\"{}\"", secs.saturating_mul(1000))
}

async fn open_strategy(now: i64) -> (sqlx::PgPool, sqlx::PgPool, Uuid, Uuid) {
    let urls = local_pommarket_test_urls();
    assert!(urls.migration.contains("/pommarket_test"));
    assert!(!urls.migration.contains("pommarket_freshness"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    let app = connect(&urls.app).await.unwrap();
    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Stale HTTP','x','user','active',now()) RETURNING id",
    )
    .bind(format!("gdsm-stale-http-{tag}@example.com"))
    .fetch_one(&migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(&migration)
    .await
    .unwrap();
    let cfg = pommarket::gdsm::paper_10k();
    let id = create_strategy(
        &app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("stale-http-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    add_market(
        &app,
        user,
        id,
        ListedMarket {
            condition_id: CONDITION.into(),
            event_group: "iran".into(),
            title: "Stale HTTP gate".into(),
            yes_token: YES.into(),
            no_token: NO.into(),
            end_ts: now + 60 * 86_400,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        },
    )
    .await
    .unwrap();
    set_status(&app, user, id, true).await.unwrap();
    let mut persisted = load(&migration, id).await;
    let mut inv = Inventory::new(CONDITION, "iran", "Stale HTTP gate");
    inv.yes_shares = Decimal::from(100);
    inv.yes_cost = Decimal::from(50);
    inv.first_fill_ts = Some(now - 86_400);
    inv.unpaired_since = Some(now - 86_400);
    inv.last_fill_ts = Some(now - 86_400);
    inv.phase = InventoryPhase::SecondLegCompletion;
    persisted.engine.markets.insert(CONDITION.into(), inv);
    persisted.engine.capital.invested = Decimal::from(50);
    persisted.engine.capital.available = Decimal::from(9950);
    persisted.engine.last_yes_mid.clear();
    save(&migration, id, &persisted).await;
    (app, migration, user, id)
}

async fn load(pool: &sqlx::PgPool, id: Uuid) -> Persisted {
    let raw: serde_json::Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    serde_json::from_value(raw).unwrap()
}

async fn save(pool: &sqlx::PgPool, id: Uuid, persisted: &Persisted) {
    let value = serde_json::to_value(persisted).unwrap();
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(id)
        .bind(value)
        .execute(pool)
        .await
        .unwrap();
}

fn dec(raw: &str) -> Decimal {
    Decimal::from_str_exact(raw).unwrap()
}

/// The exit engine's decision for the held position (`Inventory.hybrid`). It is taken only
/// on a usable book.
fn exit_action(persisted: &Persisted) -> Option<&'static str> {
    persisted.engine.markets[CONDITION]
        .hybrid
        .as_ref()
        .and_then(|h| h.decision.as_ref())
        .map(|d| d.action.as_str())
}

/// Why an order was cancelled, lower case.
fn cancel_reason(persisted: &Persisted, order_id: &str) -> String {
    persisted
        .engine
        .cancel_meta
        .get(order_id)
        .map(|m| m.reason.to_lowercase())
        .unwrap_or_default()
}

async fn pull(
    base: &str,
    fixture: &Arc<Mutex<Fixture>>,
    app: &sqlx::PgPool,
    migration: &sqlx::PgPool,
    user: Uuid,
    id: Uuid,
    now: i64,
) -> (Persisted, pommarket::gdsm::CollectedSnaps) {
    let client = PublicClient::new(base.into(), base.into(), base.into());
    let market = ListedMarket {
        condition_id: CONDITION.into(),
        event_group: "iran".into(),
        title: "Stale HTTP gate".into(),
        yes_token: YES.into(),
        no_token: NO.into(),
        end_ts: now + 60 * 86_400,
        tags: vec!["geopolitics".into()],
        neg_risk: false,
        closed: false,
    };
    let stored = load(migration, id).await;
    let collected = collect_snaps(&client, base, &[market], now, &stored.engine.last_yes_mid).await;
    assert!(
        collected.misses.is_empty(),
        "book fetch failed: {:?}",
        collected.misses
    );
    assert_eq!(collected.snaps.len(), 1);
    let _ = fixture;
    apply_snaps(app, Some(user), "user", id, &collected.snaps, now)
        .await
        .unwrap();
    (load(migration, id).await, collected)
}

#[tokio::test]
async fn stale_and_invalid_books_hold_through_the_http_client() {
    let now = Utc::now().timestamp();
    let (app, migration, user, id) = open_strategy(now).await;
    let fixture = Arc::new(Mutex::new(Fixture {
        status: 200,
        yes_timestamp: Some(millis(now - 60)),
        no_timestamp: Some(millis(now - 90)),
        trades: r#"{"data":[]}"#.into(),
    }));
    let base = serve(fixture.clone()).await;

    let client = PublicClient::new(base.clone(), base.clone(), base.clone());
    let collected = collect_snaps(
        &client,
        &base,
        &[ListedMarket {
            condition_id: CONDITION.into(),
            event_group: "iran".into(),
            title: "Stale HTTP gate".into(),
            yes_token: YES.into(),
            no_token: NO.into(),
            end_ts: now + 60 * 86_400,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        }],
        now,
        &std::collections::BTreeMap::new(),
    )
    .await;
    assert_eq!(collected.snaps.len(), 1, "{:?}", collected.misses);
    assert!(collected.snaps[0].data_ok);
    assert_eq!(collected.snaps[0].book_ts, now - 90);
    apply_snaps(&app, Some(user), "user", id, &collected.snaps, now)
        .await
        .unwrap();
    let held = load(&migration, id).await;
    // A stale book decides nothing: no exit decision, no order.
    assert_eq!(exit_action(&held), None);
    assert!(held.engine.orders.is_empty());
    assert_eq!(held.engine.capital.available, Decimal::from(9950));
    assert_eq!(held.engine.capital.reserved, Decimal::ZERO);
    assert_eq!(held.engine.capital.invested, Decimal::from(50));
    assert_eq!(
        held.engine.markets[CONDITION].yes_shares,
        Decimal::from(100)
    );
    assert!(held.engine.capital.identity_ok());

    let (again, _) = pull(&base, &fixture, &app, &migration, user, id, now + 1).await;
    assert!(again.engine.orders.is_empty());
    assert_eq!(again.engine.capital.available, Decimal::from(9950));

    {
        let mut seeded = load(&migration, id).await;
        seeded.engine.orders.push(RestingOrder {
            id: "bid-kept".into(),
            condition_id: CONDITION.into(),
            leg: Leg::No,
            side: OrderSide::Buy,
            limit: dec("0.40"),
            original_shares: dec("10"),
            reserved_usd: dec("4"),
            status: OrderStatus::Open,
            placed_ts: now - 30,
            post_only: true,
            ..Default::default()
        });
        seeded.engine.capital.reserved = dec("4");
        seeded.engine.capital.available = dec("9946");
        save(&migration, id, &seeded).await;
    }
    let (resting, _) = pull(&base, &fixture, &app, &migration, user, id, now + 2).await;
    assert_eq!(resting.engine.orders.len(), 1);
    assert_eq!(resting.engine.orders[0].id, "bid-kept");
    assert_eq!(resting.engine.orders[0].status, OrderStatus::CancelPending);
    assert_eq!(resting.engine.orders[0].reserved_usd, dec("4"));
    assert_eq!(resting.engine.capital.reserved, dec("4"));
    assert_eq!(resting.engine.capital.available, dec("9946"));
    assert_eq!(
        resting.engine.markets[CONDITION].yes_shares,
        Decimal::from(100)
    );
    assert!(resting.engine.capital.identity_ok());
    assert!(
        cancel_reason(&resting, "bid-kept").contains("stale"),
        "{}",
        cancel_reason(&resting, "bid-kept")
    );
    assert_eq!(exit_action(&resting), None);

    {
        let mut seeded = load(&migration, id).await;
        seeded.engine.orders.clear();
        seeded.engine.orders.push(RestingOrder {
            id: "sell-partial".into(),
            condition_id: CONDITION.into(),
            leg: Leg::Yes,
            side: OrderSide::Sell,
            limit: dec("0.71"),
            original_shares: dec("100"),
            filled_shares: dec("40"),
            reserved_usd: Decimal::ZERO,
            status: OrderStatus::Partial,
            placed_ts: now - 30,
            post_only: true,
            filled_notional: dec("28.8"),
            ..Default::default()
        });
        let inv = seeded.engine.markets.get_mut(CONDITION).unwrap();
        inv.yes_shares = dec("60");
        inv.yes_cost = dec("30");
        seeded.engine.capital.available = dec("9978.80");
        seeded.engine.capital.invested = dec("30");
        seeded.engine.capital.realized = dec("8.80");
        seeded.engine.capital.reserved = Decimal::ZERO;
        save(&migration, id, &seeded).await;
    }
    fixture.lock().unwrap().trades = format!(
        r#"{{"data":[{{"condition_id":"{CONDITION}","token_id":"{YES}","price":"0.80","size":"40","side":"BUY","timestamp":{now},"transaction_hash":"0xstaleprint"}}]}}"#
    );
    let (partial, partial_snaps) = pull(&base, &fixture, &app, &migration, user, id, now + 3).await;
    assert_eq!(partial_snaps.snaps[0].trades.len(), 1);
    assert_eq!(partial.engine.orders.len(), 1);
    assert_eq!(partial.engine.orders[0].id, "sell-partial");
    assert_eq!(partial.engine.orders[0].filled_shares, dec("40"));
    assert_eq!(partial.engine.orders[0].original_shares, dec("100"));
    assert_eq!(partial.engine.orders[0].status, OrderStatus::CancelPending);
    assert_eq!(partial.engine.markets[CONDITION].yes_shares, dec("60"));
    assert_eq!(partial.engine.capital.realized, dec("8.80"));
    assert_eq!(partial.engine.capital.available, dec("9978.80"));
    assert!(partial.engine.capital.identity_ok());
    assert!(partial.engine.fill_keys.is_empty());

    fixture.lock().unwrap().trades = r#"{"data":[]}"#.into();
    fixture.lock().unwrap().yes_timestamp = Some(millis(now + 4));
    fixture.lock().unwrap().no_timestamp = Some(millis(now + 4));
    let (fresh, fresh_snaps) = pull(&base, &fixture, &app, &migration, user, id, now + 4).await;
    assert!(fresh_snaps.snaps[0].data_ok);
    assert_eq!(fresh_snaps.snaps[0].book_ts, now + 4);
    // A fresh book: the exit engine decides again (the ask clears the profit floor), and
    // places nothing new while the withdrawn ask still claims the shares.
    assert_eq!(exit_action(&fresh), Some("sell"));
    assert_eq!(fresh.engine.orders.len(), 1);
    assert_eq!(fresh.engine.orders[0].filled_shares, dec("40"));
    assert!(fresh.engine.capital.identity_ok());

    fixture.lock().unwrap().yes_timestamp = Some("\"not-a-time\"".into());
    fixture.lock().unwrap().no_timestamp = None;
    let (invalid, invalid_snaps) = pull(&base, &fixture, &app, &migration, user, id, now + 5).await;
    assert!(!invalid_snaps.snaps[0].data_ok);
    assert_eq!(invalid_snaps.snaps[0].book_ts, 0);
    // An invalid book decides nothing either: the last decision stays as it was.
    assert_eq!(exit_action(&invalid), exit_action(&fresh));
    assert_eq!(invalid.engine.orders.len(), 1);
    assert_eq!(invalid.engine.orders[0].filled_shares, dec("40"));
    assert_eq!(invalid.engine.capital.realized, dec("8.80"));
    assert!(invalid.engine.capital.identity_ok());

    fixture.lock().unwrap().status = 500;
    let client = PublicClient::new(base.clone(), base.clone(), base.clone());
    let missed = collect_snaps(
        &client,
        &base,
        &[ListedMarket {
            condition_id: CONDITION.into(),
            event_group: "iran".into(),
            title: "Stale HTTP gate".into(),
            yes_token: YES.into(),
            no_token: NO.into(),
            end_ts: now + 60 * 86_400,
            tags: vec!["geopolitics".into()],
            neg_risk: false,
            closed: false,
        }],
        now + 6,
        &std::collections::BTreeMap::new(),
    )
    .await;
    assert!(missed.snaps.is_empty());
    assert_eq!(missed.misses.len(), 1);
    let unchanged = load(&migration, id).await;
    assert_eq!(unchanged.engine.capital.realized, dec("8.80"));
    assert_eq!(unchanged.engine.orders[0].filled_shares, dec("40"));
    assert!(unchanged.engine.capital.identity_ok());
}
