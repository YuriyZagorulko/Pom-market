//! Trading lifecycle against `pommarket_test` only, with a wiremock CLOB for books:
//! SOFT CLOSE, EMERGENCY STOP, GDSM HARD CLOSE (full, idempotent, zero-bid, API failure),
//! reconciliation blocking, manual residual actions and the worker lease.
//! PAPER only: nothing here can reach a live venue.

mod test_support;

use chrono::Utc;
use pommarket::db::{connect, migrate};
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, set_status, Aggressor, CreateGdsm, Leg, ListedMarket,
    MarketSnap, Persisted, Print, QuoteMode, SimMode,
};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::PgPool;
use test_support::local_pommarket_test_urls;
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Env {
    migration: PgPool,
    app: PgPool,
    worker: PgPool,
}

async fn env() -> Env {
    let urls = local_pommarket_test_urls();
    assert!(urls.migration.contains("/pommarket_test"));
    migrate(&urls.migration)
        .await
        .expect("migrate pommarket_test");
    let migration = connect(&urls.migration).await.unwrap();
    test_support::ensure_local_test_login_roles(&migration).await;
    Env {
        migration,
        app: connect(&urls.app).await.unwrap(),
        worker: connect(&urls.worker).await.unwrap(),
    }
}

struct Fixture {
    user: Uuid,
    account: Uuid,
    strategy: Uuid,
    template: MarketSnap,
    t0: i64,
}

fn frame(template: &MarketSnap, now: i64, trades: Vec<Print>) -> MarketSnap {
    let mut snap = template.clone();
    snap.trades = trades;
    snap.book_ts = now;
    snap.data_ok = true;
    snap.jump = Decimal::ZERO;
    snap
}

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

async fn load(pool: &PgPool, id: Uuid) -> Persisted {
    let raw: Value = sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_value(raw).unwrap()
}

/// A running paper GDSM strategy on a fresh account, quoting one market. Cancels take
/// effect on the next tick (`cancel_delay_secs = 0`) to keep the test fast; the delay
/// itself is covered by the engine tests.
async fn fixture(env: &Env, label: &str) -> Fixture {
    let tag = Uuid::new_v4();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1,'Lifecycle','x','user','active',now()) RETURNING id",
    )
    .bind(format!("lifecycle-{label}-{tag}@example.com"))
    .fetch_one(&env.migration)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    let mut cfg = pommarket::gdsm::paper_10k();
    cfg.cancel_delay_secs = 0;
    // Cancel mechanics with an in-sync feed: no late-print grace (F1 2026-12-11), so a
    // cancelled order is final on the next tick.
    cfg.late_print_grace_secs = 0;
    let strategy = create_strategy(
        &env.app,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: format!("lifecycle-{label}-{tag}"),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(cfg),
        },
    )
    .await
    .unwrap();
    let t0 = Utc::now().timestamp() - 30;
    let template = frame(&rich_snap(t0), t0, vec![]);
    add_market(
        &env.app,
        user,
        strategy,
        ListedMarket {
            condition_id: template.condition_id.clone(),
            event_group: template.event_group.clone(),
            title: template.title.clone(),
            yes_token: template.yes_token.clone(),
            no_token: template.no_token.clone(),
            end_ts: template.end_ts,
            tags: template.tags.clone(),
            neg_risk: template.neg_risk,
            closed: template.closed,
        },
    )
    .await
    .unwrap();
    set_status(&env.app, user, strategy, true).await.unwrap();
    Fixture {
        user,
        account,
        strategy,
        template,
        t0,
    }
}

/// Place both legs, then fill the YES bid with a print through its limit: one-sided YES
/// inventory backed by a real fill, plus a resting NO bid.
async fn yes_position(env: &Env, f: &Fixture) -> Decimal {
    position(env, f, Leg::Yes).await
}

/// One-sided inventory on `leg`, backed by a real engine fill.
async fn position(env: &Env, f: &Fixture, leg: Leg) -> Decimal {
    let placed = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        std::slice::from_ref(&f.template),
        f.t0,
    )
    .await
    .unwrap();
    assert!(!placed.placed.is_empty(), "the market is quoted");
    let state = load(&env.migration, f.strategy).await;
    let bid = state
        .engine
        .orders
        .iter()
        .find(|o| o.leg == leg && o.live())
        .expect("bid on the leg")
        .clone();
    let through = Print {
        id: format!("through-{}", Uuid::new_v4()),
        leg,
        price: bid.limit - d("0.05"),
        size: Decimal::from(100_000),
        ts: f.t0 + 2,
        aggressor: Aggressor::Sell,
    };
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 3, vec![through])],
        f.t0 + 3,
    )
    .await
    .unwrap();
    assert!(!r.new_fills.is_empty(), "the bid fills");
    let state = load(&env.migration, f.strategy).await;
    let inv = state.engine.markets.get(&f.template.condition_id).unwrap();
    let held = if leg == Leg::Yes {
        inv.yes_shares
    } else {
        inv.no_shares
    };
    assert!(held > Decimal::ZERO);
    held
}

async fn set_mode(env: &Env, account: Uuid, state: &str) {
    sqlx::query("UPDATE trading_accounts SET trading_control_state = $2, trading_control_changed_at = now() WHERE id = $1")
        .bind(account)
        .bind(state)
        .execute(&env.migration)
        .await
        .unwrap();
}

fn book_json(bids: Value) -> Value {
    json!({
        "timestamp": (Utc::now().timestamp() * 1000).to_string(),
        "bids": bids,
        "asks": [{"price": "0.60", "size": "500"}],
        "tick_size": "0.01",
        "min_order_size": "5"
    })
}

async fn clob(yes_bids: Value, no_bids: Value) -> (MockServer, PublicClient) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", "yes-t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json(yes_bids)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .and(query_param("token_id", "no-t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(book_json(no_bids)))
        .mount(&server)
        .await;
    let uri = server.uri();
    let client = PublicClient::new(uri.clone(), uri, "http://gamma.invalid".into());
    (server, client)
}

async fn failing_clob() -> (MockServer, PublicClient) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/book"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let uri = server.uri();
    let client = PublicClient::new(uri.clone(), uri, "http://gamma.invalid".into());
    (server, client)
}

fn live_buys(p: &Persisted) -> usize {
    p.engine
        .orders
        .iter()
        .filter(|o| o.live() && o.side == pommarket::gdsm::OrderSide::Buy)
        .count()
}

fn sells(p: &Persisted) -> usize {
    p.engine
        .orders
        .iter()
        .filter(|o| o.side == pommarket::gdsm::OrderSide::Sell)
        .count()
}

async fn account_state(env: &Env, account: Uuid) -> String {
    sqlx::query_scalar("SELECT trading_control_state FROM trading_accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&env.migration)
        .await
        .unwrap()
}

/// `process_operations` drives every active HARD CLOSE in the database, so the tests that
/// run it are serialized, and operations left active by an earlier (failed) run are closed
/// first: they belong to throwaway test users on `pommarket_test`.
static HARD_CLOSE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn isolate_hard_close(env: &Env) -> tokio::sync::MutexGuard<'static, ()> {
    let guard = HARD_CLOSE_LOCK.lock().await;
    sqlx::query(
        "UPDATE gdsm_liquidation_items SET status = 'failed', error = 'test isolation: stale operation from an earlier run'
         WHERE status IN ('pending', 'cancelling', 'liquidating')",
    )
    .execute(&env.migration)
    .await
    .unwrap();
    guard
}

/// Let pending retries run now (the retry interval is 15 s of wall time).
async fn expire_retry_wait(env: &Env, op: Uuid) {
    sqlx::query("UPDATE gdsm_liquidation_items SET last_attempt_at = now() - interval '1 hour' WHERE operation_id = $1")
        .bind(op)
        .execute(&env.migration)
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn soft_close_blocks_entries_cancels_buys_and_persists() {
    let env = env().await;
    let f = fixture(&env, "soft").await;
    yes_position(&env, &f).await;
    assert!(live_buys(&load(&env.migration, f.strategy).await) > 0);

    set_mode(&env, f.account, "soft_close").await;
    // The API applies the mode immediately (cancels requested now).
    pommarket::gdsm::control::apply_account_control_now(&env.app, f.user, f.account)
        .await
        .unwrap();
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 10, vec![])],
        f.t0 + 10,
    )
    .await
    .unwrap();
    assert!(
        r.placed.is_empty(),
        "SOFT CLOSE places nothing: {:?}",
        r.placed
    );
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(live_buys(&p), 0, "every buy is cancelled");
    assert_eq!(sells(&p), 0, "SOFT CLOSE never sells by itself");
    assert!(p.engine.stats.account_control_refusals > 0 || r.placed.is_empty());
    assert!(
        p.engine.markets[&f.template.condition_id].yes_shares > Decimal::ZERO,
        "inventory kept"
    );

    // Persisted: a new tick (as after a restart) still runs reduce-only.
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 20, vec![])],
        f.t0 + 20,
    )
    .await
    .unwrap();
    assert!(r.placed.is_empty());
    assert_eq!(account_state(&env, f.account).await, "soft_close");

    let rec =
        pommarket::gdsm::control::reconcile_account(&env.app, Some(f.user), "user", f.account)
            .await
            .unwrap();
    assert!(rec.ok, "{:?}", rec.failures);
    assert_eq!(rec.live_buy_orders, 0);
}

#[tokio::test]
async fn emergency_stop_blocks_all_orders_and_never_sells() {
    let env = env().await;
    let f = fixture(&env, "estop").await;
    let held = yes_position(&env, &f).await;
    set_mode(&env, f.account, "kill_switch").await;
    pommarket::gdsm::control::apply_account_control_now(&env.app, f.user, f.account)
        .await
        .unwrap();
    // A tick with a bid well above cost: still no sell and no entry.
    let mut rich = f.template.clone();
    rich.yes.bids[0].price = d("0.90");
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&rich, f.t0 + 10, vec![])],
        f.t0 + 10,
    )
    .await
    .unwrap();
    assert!(r.placed.is_empty());
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(live_buys(&p), 0);
    assert_eq!(sells(&p), 0, "EMERGENCY STOP never sells automatically");
    assert_eq!(p.engine.markets[&f.template.condition_id].yes_shares, held);
    // Ticks without books also enforce the stop.
    pommarket::gdsm::enforce_control_tick(&env.worker, f.strategy, Utc::now().timestamp())
        .await
        .unwrap();
    assert_eq!(
        account_state(&env, f.account).await,
        "kill_switch",
        "no automatic return to RUN"
    );
    // Worker restart: the startup reconciliation runs, never changes the mode, never sells.
    let rec = pommarket::gdsm::control::reconcile_account(&env.worker, None, "worker", f.account)
        .await
        .unwrap();
    assert!(rec.ok, "{:?}", rec.failures);
    assert_eq!(account_state(&env, f.account).await, "kill_switch");
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&rich, f.t0 + 30, vec![])],
        f.t0 + 30,
    )
    .await
    .unwrap();
    assert!(r.placed.is_empty());
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(sells(&p), 0);
    assert_eq!(p.engine.markets[&f.template.condition_id].yes_shares, held);
}

#[tokio::test]
async fn hard_close_sells_everything_once_and_reports() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "hc").await;
    let held = yes_position(&env, &f).await;
    let (_server, client) = clob(
        json!([{"price": "0.45", "size": "100000"}]),
        json!([{"price": "0.50", "size": "100000"}]),
    )
    .await;

    let key = format!("k-{}", Uuid::new_v4());
    let op = pommarket::hard_close::start_hard_close(
        &env.app,
        f.user,
        f.account,
        None,
        Some(key.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        account_state(&env, f.account).await,
        "hard_close_in_progress"
    );
    // Duplicate requests: the same key returns the same operation; another request is refused.
    let again =
        pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, Some(key))
            .await
            .unwrap();
    assert_eq!(again, op);
    assert!(
        pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
            .await
            .is_err()
    );
    let items: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gdsm_liquidation_items WHERE operation_id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(items, 1);

    for _ in 0..3 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &client)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let p = load(&env.migration, f.strategy).await;
    let inv = &p.engine.markets[&f.template.condition_id];
    assert_eq!(inv.yes_shares, Decimal::ZERO, "position closed");
    assert_eq!(live_buys(&p), 0);
    let sold: Decimal = p
        .engine
        .fills
        .iter()
        .filter(|fl| {
            p.engine
                .orders
                .iter()
                .any(|o| o.id == fl.order_id && o.side == pommarket::gdsm::OrderSide::Sell)
        })
        .map(|fl| fl.shares)
        .sum();
    assert_eq!(sold, held, "sold exactly the held shares, once");
    assert!(p.engine.capital.identity_ok());

    let (status, report): (String, Value) =
        sqlx::query_as("SELECT status, report FROM hard_close_operations WHERE id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(account_state(&env, f.account).await, "hard_close_completed");
    assert_eq!(report["gdsm"]["closed"], json!(1));
    assert!(
        report["gdsm"]["capital_recovered_usd"]
            .as_str()
            .map(|s| d(s) > Decimal::ZERO)
            .unwrap_or(false),
        "{report}"
    );

    // Idempotent: more passes (a retried tick, a restarted worker) sell nothing more.
    let sells_before = sells(&p);
    for _ in 0..2 {
        expire_retry_wait(&env, op).await;
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &client)
            .await
            .unwrap();
    }
    assert_eq!(sells(&load(&env.migration, f.strategy).await), sells_before);
}

#[tokio::test]
async fn hard_close_with_zero_bid_is_reported_incomplete_and_escalated() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "zero").await;
    let held = yes_position(&env, &f).await;
    let (_server, client) = clob(json!([]), json!([])).await;
    let op = pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
        .await
        .unwrap();
    for _ in 0..12 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &client)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let (item_status, attempts, err): (String, i32, Option<String>) = sqlx::query_as(
        "SELECT status, attempts, error FROM gdsm_liquidation_items WHERE operation_id = $1",
    )
    .bind(op)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert_eq!(item_status, "failed", "{err:?}");
    assert_eq!(attempts, 8, "bounded attempts");
    let status: String =
        sqlx::query_scalar("SELECT status FROM hard_close_operations WHERE id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_ne!(status, "completed", "never a false success");
    assert_eq!(account_state(&env, f.account).await, "hard_close_partial");
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(
        p.engine.markets[&f.template.condition_id].yes_shares, held,
        "nothing sold below the book"
    );
    let residual: (String, String) = sqlx::query_as(
        "SELECT source, status FROM gdsm_residuals WHERE strategy_id = $1 AND status <> 'resolved'",
    )
    .bind(f.strategy)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert_eq!(residual.0, "hard_close");
    assert_eq!(residual.1, "needs_attention");
}

#[tokio::test]
async fn hard_close_survives_book_api_failure_then_completes_on_retry() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "apifail").await;
    yes_position(&env, &f).await;
    let (_bad, failing) = failing_clob().await;
    let op = pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
        .await
        .unwrap();
    for _ in 0..3 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &failing)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let (st, detail): (String, Option<String>) =
        sqlx::query_as("SELECT status, detail FROM gdsm_liquidation_items WHERE operation_id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(st, "liquidating");
    assert!(detail
        .unwrap_or_default()
        .contains("order book unavailable"));
    let (_good, client) = clob(
        json!([{"price": "0.45", "size": "100000"}]),
        json!([{"price": "0.50", "size": "100000"}]),
    )
    .await;
    for _ in 0..2 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &client)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let status: String =
        sqlx::query_scalar("SELECT status FROM hard_close_operations WHERE id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(status, "completed");
}

#[tokio::test]
async fn failed_reconciliation_blocks_buys_until_it_passes() {
    let env = env().await;
    let f = fixture(&env, "recon").await;
    yes_position(&env, &f).await;
    // Corrupt the stored state: inventory no longer matches the fill history.
    let mut p = load(&env.migration, f.strategy).await;
    p.engine
        .markets
        .get_mut(&f.template.condition_id)
        .unwrap()
        .yes_shares += Decimal::from(7);
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(f.strategy)
        .bind(serde_json::to_value(&p).unwrap())
        .execute(&env.migration)
        .await
        .unwrap();
    let rec =
        pommarket::gdsm::control::reconcile_account(&env.app, Some(f.user), "user", f.account)
            .await
            .unwrap();
    assert!(!rec.ok);
    assert!(
        rec.failures
            .iter()
            .any(|x| x.contains("inventory_matches_fill_history")),
        "{:?}",
        rec.failures
    );
    let status: String = sqlx::query_scalar(
        "SELECT reconciliation_status FROM account_trading_runtime WHERE trading_account_id = $1",
    )
    .bind(f.account)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    // RUN mode, but the failed reconciliation keeps buys blocked.
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 10, vec![])],
        f.t0 + 10,
    )
    .await
    .unwrap();
    assert!(
        r.placed.is_empty(),
        "no new entries while reconciliation is failed: {:?}",
        r.placed
    );
    // Repair; reconciliation passes and RUN resumes.
    p.engine
        .markets
        .get_mut(&f.template.condition_id)
        .unwrap()
        .yes_shares -= Decimal::from(7);
    sqlx::query("UPDATE gdsm_strategies SET engine_state = $2 WHERE id = $1")
        .bind(f.strategy)
        .bind(serde_json::to_value(&p).unwrap())
        .execute(&env.migration)
        .await
        .unwrap();
    let rec =
        pommarket::gdsm::control::reconcile_account(&env.app, Some(f.user), "user", f.account)
            .await
            .unwrap();
    assert!(rec.ok, "{:?}", rec.failures);
}

#[tokio::test]
async fn residual_actions_are_previewed_idempotent_audited_and_resolve_only_when_flat() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "residual").await;
    let held = yes_position(&env, &f).await;
    // A zero-bid HARD CLOSE leaves the position as a residual.
    let (_none, empty) = clob(json!([]), json!([])).await;
    let op = pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
        .await
        .unwrap();
    for _ in 0..10 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &empty)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let rid: Uuid = sqlx::query_scalar(
        "SELECT id FROM gdsm_residuals WHERE strategy_id = $1 AND status <> 'resolved'",
    )
    .bind(f.strategy)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    use pommarket::gdsm::residuals::{
        execute_action, list, preview_action, ActionRequest, ResidualFilter,
    };
    let rows = list(&env.app, f.user, &ResidualFilter::default())
        .await
        .unwrap();
    assert!(rows.iter().any(|r| r.id == rid));
    let ack = |key: &str| ActionRequest {
        action: "acknowledge".into(),
        idempotency_key: Some(key.into()),
        confirm: None,
        leg: None,
        shares: None,
        min_price: None,
        note: None,
        status: None,
    };
    execute_action(&env.app, &empty, f.user, rid, ack("ack-1"))
        .await
        .unwrap();
    let st: String = sqlx::query_scalar("SELECT status FROM gdsm_residuals WHERE id = $1")
        .bind(rid)
        .fetch_one(&env.migration)
        .await
        .unwrap();
    assert_eq!(st, "acknowledged");

    // Sell needs confirmation and a preview; then it executes once per key.
    let (_ok, books) = clob(
        json!([{"price": "0.45", "size": "100000"}]),
        json!([{"price": "0.50", "size": "100000"}]),
    )
    .await;
    // Leave HARD CLOSE partial state: manual actions are allowed there.
    let sell = |key: &str, confirm: bool| ActionRequest {
        action: "sell".into(),
        idempotency_key: Some(key.into()),
        confirm: Some(confirm),
        leg: Some("YES".into()),
        shares: Some(held),
        min_price: Some(d("0.40")),
        note: None,
        status: None,
    };
    let pv = preview_action(&env.app, &books, f.user, rid, &sell("x", false))
        .await
        .unwrap();
    assert!(pv.to_string().contains("estimate"), "{pv}");
    assert!(
        execute_action(&env.app, &books, f.user, rid, sell("s-1", false))
            .await
            .is_err(),
        "confirmation is required"
    );
    // A specified quantity first: the residual is reduced, not resolved.
    let half =
        (held / Decimal::from(2)).round_dp_with_strategy(2, rust_decimal::RoundingStrategy::ToZero);
    let mut part = sell("s-half", true);
    part.shares = Some(half);
    let first = execute_action(&env.app, &books, f.user, rid, part.clone())
        .await
        .unwrap();
    assert_eq!(first["duplicate"], json!(false), "{first}");
    let again = execute_action(&env.app, &books, f.user, rid, part)
        .await
        .unwrap();
    assert_eq!(
        again["duplicate"],
        json!(true),
        "same key never sells twice"
    );
    let (st, yes_left): (String, Decimal) =
        sqlx::query_as("SELECT status, yes_shares FROM gdsm_residuals WHERE id = $1")
            .bind(rid)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(st, "partially_resolved", "not resolved while shares remain");
    assert_eq!(yes_left, held - half, "remaining exposure updated");
    // Restart: the registry is in the database; listing again shows the same state.
    let rows = list(&env.app, f.user, &ResidualFilter::default())
        .await
        .unwrap();
    let row = rows.iter().find(|r| r.id == rid).unwrap();
    assert_eq!(row.yes_shares, held - half);
    let mut rest = sell("s-rest", true);
    rest.shares = Some(held - half);
    execute_action(&env.app, &books, f.user, rid, rest)
        .await
        .unwrap();
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(
        p.engine.markets[&f.template.condition_id].yes_shares,
        Decimal::ZERO
    );
    assert!(sells(&p) >= 1);
    let sold: Decimal = p
        .engine
        .fills
        .iter()
        .filter(|fl| {
            p.engine
                .orders
                .iter()
                .any(|o| o.id == fl.order_id && o.side == pommarket::gdsm::OrderSide::Sell)
        })
        .map(|fl| fl.shares)
        .sum();
    assert_eq!(sold, held);

    // RESOLVED only once verified flat (no shares, no live orders); history kept.
    let (st, resolved_at): (String, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT status, resolved_at FROM gdsm_residuals WHERE id = $1")
            .bind(rid)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(st, "resolved");
    assert!(resolved_at.is_some());
    let actions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gdsm_residual_actions WHERE residual_id = $1")
            .bind(rid)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert!(
        actions >= 3,
        "opened + acknowledge + sell are recorded: {actions}"
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE target = $1 AND action LIKE 'gdsm_residual_%'",
    )
    .bind(rid.to_string())
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert!(audits >= 2);
    let set_resolved = ActionRequest {
        action: "set_status".into(),
        idempotency_key: Some("st-1".into()),
        confirm: None,
        leg: None,
        shares: None,
        min_price: None,
        note: None,
        status: Some("resolved".into()),
    };
    assert!(
        execute_action(&env.app, &books, f.user, rid, set_resolved)
            .await
            .is_err(),
        "RESOLVED cannot be set by hand"
    );
}

#[tokio::test]
async fn worker_lease_allows_one_holder_and_hands_over_on_release_or_expiry() {
    use pommarket::worker_lease::{release, renew, try_acquire, WorkerIdentity};
    let env = env().await;
    let lease = format!("test-lease-{}", Uuid::new_v4());
    let a = WorkerIdentity::generate("old");
    let b = WorkerIdentity::generate("new");
    assert!(try_acquire(&env.worker, &a, &lease, 30).await.unwrap());
    assert!(
        !try_acquire(&env.worker, &b, &lease, 30).await.unwrap(),
        "second worker refused"
    );
    assert!(renew(&env.worker, &a, &lease, 30).await.unwrap());
    assert!(release(&env.worker, &a, &lease).await.unwrap());
    assert!(
        try_acquire(&env.worker, &b, &lease, 30).await.unwrap(),
        "handover after release"
    );
    assert!(
        !renew(&env.worker, &a, &lease, 30).await.unwrap(),
        "old worker cannot renew"
    );
    // Crash: the holder stops renewing; after expiry another instance takes over.
    sqlx::query(
        "UPDATE worker_leases SET expires_at = now() - interval '1 second' WHERE lease_name = $1",
    )
    .bind(&lease)
    .execute(&env.migration)
    .await
    .unwrap();
    assert!(
        try_acquire(&env.worker, &a, &lease, 30).await.unwrap(),
        "takeover after expiry"
    );
    assert!(!renew(&env.worker, &b, &lease, 30).await.unwrap());
    sqlx::query("DELETE FROM worker_leases WHERE lease_name = $1")
        .bind(&lease)
        .execute(&env.migration)
        .await
        .unwrap();
}

#[tokio::test]
async fn hard_close_with_thin_depth_retries_partials_then_reports_remaining() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "thin").await;
    let held = yes_position(&env, &f).await;
    // Severe liquidity deterioration: each attempt can sell only a small slice.
    let slice = (held / Decimal::from(20)).round_dp(2).max(Decimal::from(5));
    let (_server, client) = clob(
        json!([{"price": "0.45", "size": slice.to_string()}]),
        json!([]),
    )
    .await;
    let op = pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
        .await
        .unwrap();
    for _ in 0..12 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &client)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let (status, attempts, sold, remaining): (String, i32, Decimal, Decimal) = sqlx::query_as(
        "SELECT status, attempts, sold_yes, remaining_yes FROM gdsm_liquidation_items WHERE operation_id = $1",
    )
    .bind(op)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert_eq!(attempts, 8);
    assert_eq!(status, "partial");
    assert_eq!(
        sold,
        slice * Decimal::from(8),
        "each attempt sold the visible depth once"
    );
    assert_eq!(remaining, held - sold);
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(
        p.engine.markets[&f.template.condition_id].yes_shares, remaining,
        "engine and report agree"
    );
    let op_status: String =
        sqlx::query_scalar("SELECT status FROM hard_close_operations WHERE id = $1")
            .bind(op)
            .fetch_one(&env.migration)
            .await
            .unwrap();
    assert_eq!(op_status, "partial");
    let res_yes: Decimal = sqlx::query_scalar(
        "SELECT yes_shares FROM gdsm_residuals WHERE strategy_id = $1 AND status <> 'resolved'",
    )
    .bind(f.strategy)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    assert_eq!(
        res_yes, remaining,
        "the residual carries the unsold exposure"
    );
    // Operator retry: a new bounded round with new keys; nothing already sold is repeated.
    let (_s2, deep) = clob(json!([{"price": "0.45", "size": "100000"}]), json!([])).await;
    pommarket::hard_close::retry_operation(&env.app, f.user, f.account, None, op)
        .await
        .unwrap();
    for _ in 0..2 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &deep)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(
        p.engine.markets[&f.template.condition_id].yes_shares,
        Decimal::ZERO
    );
    let sold_total: Decimal = p
        .engine
        .fills
        .iter()
        .filter(|fl| {
            p.engine
                .orders
                .iter()
                .any(|o| o.id == fl.order_id && o.side == pommarket::gdsm::OrderSide::Sell)
        })
        .map(|fl| fl.shares)
        .sum();
    assert_eq!(sold_total, held, "retry sold exactly the remainder");
}

#[tokio::test]
async fn no_leg_residual_cancel_orders_and_sell_no() {
    let env = env().await;
    let _serial = isolate_hard_close(&env).await;
    let f = fixture(&env, "noleg").await;
    let held = position(&env, &f, Leg::No).await;
    let (_none, empty) = clob(json!([]), json!([])).await;
    let op = pommarket::hard_close::start_hard_close(&env.app, f.user, f.account, None, None)
        .await
        .unwrap();
    for _ in 0..10 {
        pommarket::gdsm::liquidation_ops::process_operations(&env.worker, &empty)
            .await
            .unwrap();
        expire_retry_wait(&env, op).await;
    }
    let rid: Uuid = sqlx::query_scalar(
        "SELECT id FROM gdsm_residuals WHERE strategy_id = $1 AND status <> 'resolved'",
    )
    .bind(f.strategy)
    .fetch_one(&env.migration)
    .await
    .unwrap();
    // The operator returns the account to SOFT CLOSE; the engine may complete nothing new
    // (reduce only), but RUN would place bids again. Resume RUN to get a live order.
    set_mode(&env, f.account, "normal").await;
    apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 40, vec![])],
        f.t0 + 40,
    )
    .await
    .unwrap();
    let live = live_buys(&load(&env.migration, f.strategy).await);
    use pommarket::gdsm::residuals::{detail, execute_action, ActionRequest};
    let req = |action: &str, key: &str| ActionRequest {
        action: action.into(),
        idempotency_key: Some(key.into()),
        confirm: Some(true),
        leg: None,
        shares: None,
        min_price: None,
        note: None,
        status: None,
    };
    let r = execute_action(&env.app, &empty, f.user, rid, req("cancel_orders", "c-1"))
        .await
        .unwrap();
    assert_eq!(r["duplicate"], json!(false));
    if live > 0 {
        // Cancels are requests; with cancel_delay_secs = 0 the next tick makes them effective.
        set_mode(&env, f.account, "soft_close").await;
        apply_snaps(
            &env.app,
            Some(f.user),
            "user",
            f.strategy,
            &[frame(&f.template, f.t0 + 41, vec![])],
            f.t0 + 41,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        live_buys(&load(&env.migration, f.strategy).await),
        0,
        "orders cancelled"
    );
    let mut note = req("note", "n-1");
    note.note = Some("waiting for liquidity".into());
    note.confirm = None;
    execute_action(&env.app, &empty, f.user, rid, note)
        .await
        .unwrap();

    let (_ok, books) = clob(json!([]), json!([{"price": "0.50", "size": "100000"}])).await;
    let d = detail(&env.app, &books, f.user, rid).await.unwrap();
    assert_eq!(
        d["position"]["no_shares"]
            .as_str()
            .map(|s| s.parse::<Decimal>().unwrap()),
        Some(held)
    );
    assert!(
        d["live_market"]["no"]["available"].as_bool().unwrap(),
        "current book shown"
    );
    assert_eq!(
        d["history"]["bought"]["NO"]["shares"]
            .as_str()
            .map(|s| s.parse::<Decimal>().unwrap()),
        Some(held),
        "acquisition history from real fills"
    );
    assert!(d["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["body"] == "waiting for liquidity"));
    let mut sell = req("sell", "sn-1");
    sell.leg = Some("NO".into());
    sell.shares = Some(held);
    execute_action(&env.app, &books, f.user, rid, sell)
        .await
        .unwrap();
    let p = load(&env.migration, f.strategy).await;
    assert_eq!(
        p.engine.markets[&f.template.condition_id].no_shares,
        Decimal::ZERO
    );
    let st: String = sqlx::query_scalar("SELECT status FROM gdsm_residuals WHERE id = $1")
        .bind(rid)
        .fetch_one(&env.migration)
        .await
        .unwrap();
    assert_eq!(st, "resolved");
}

#[tokio::test]
async fn startup_reconciliation_error_marks_the_account_failed_not_ok() {
    let env = env().await;
    let f = fixture(&env, "startup-recon").await;
    yes_position(&env, &f).await;
    let rec =
        pommarket::gdsm::control::reconcile_account(&env.app, Some(f.user), "user", f.account)
            .await
            .unwrap();
    assert!(rec.ok, "{:?}", rec.failures);
    let status = |env: &Env| {
        let pool = env.migration.clone();
        let account = f.account;
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT reconciliation_status FROM account_trading_runtime WHERE trading_account_id = $1",
            )
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(status(&env).await, "ok");

    // The strategy config can no longer be read: reconciliation of this account errors.
    let saved: Value = sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
        .bind(f.strategy)
        .fetch_one(&env.migration)
        .await
        .unwrap();
    sqlx::query("UPDATE gdsm_strategies SET config = '\"unreadable\"'::jsonb WHERE id = $1")
        .bind(f.strategy)
        .execute(&env.migration)
        .await
        .unwrap();
    let summary = pommarket::gdsm::control::startup_reconcile_accounts(&env.worker, &[f.account])
        .await
        .expect("an account error is recorded, not fatal");
    assert_eq!(summary["accounts_ok"], json!(0), "{summary}");
    assert_eq!(
        summary["accounts_failed"][0]["account_id"],
        json!(f.account),
        "{summary}"
    );
    // It must not keep the earlier `ok`: buys stay blocked until a reconciliation passes.
    assert_eq!(status(&env).await, "failed");
    let r = apply_snaps(
        &env.app,
        Some(f.user),
        "user",
        f.strategy,
        &[frame(&f.template, f.t0 + 10, vec![])],
        f.t0 + 10,
    )
    .await;
    assert!(
        r.map(|r| r.placed.is_empty()).unwrap_or(true),
        "no new entries while unreconciled"
    );

    // Repaired: the next reconciliation passes again.
    sqlx::query("UPDATE gdsm_strategies SET config = $2 WHERE id = $1")
        .bind(f.strategy)
        .bind(&saved)
        .execute(&env.migration)
        .await
        .unwrap();
    let summary = pommarket::gdsm::control::startup_reconcile_accounts(&env.worker, &[f.account])
        .await
        .unwrap();
    assert_eq!(summary["accounts_ok"], json!(1), "{summary}");
    assert_eq!(status(&env).await, "ok");
}
