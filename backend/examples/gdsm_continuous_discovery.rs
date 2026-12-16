//! Continuous paper discovery for one local GDSM strategy.
//! Pages the existing Gamma scanner, re-checks rejects when books refresh,
//! and starts `ba76af44` only after three markets pass the current admission
//! rules on a fresh clock. Does not place a live order and does not start
//! any other strategy.

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use pommarket::db::connect;
use pommarket::gdsm::{
    auto_add_eligible, collect_snaps, evaluate_candidate, launch_three_market_paper,
    revalidate_auto_add, EngineState, EvaluateInput, GdsmConfig, ListedMarket, MarketSnap,
};
use pommarket::polymarket::http::PublicClient;
use serde_json::{json, Value};
use sqlx::Row;
use tokio::sync::Semaphore;
use uuid::Uuid;

const STRATEGY_PREFIX: &str = "ba76af44";
const REQUIRED: usize = 3;
const BOOK_REUSE_SECS: i64 = 12;
const LOCAL_DB: &str = "pommarket_freshness";

struct Target {
    id: Uuid,
    user_id: Uuid,
    name: String,
    cfg: GdsmConfig,
    bankroll: rust_decimal::Decimal,
}

struct CachedBook {
    fetched_at: i64,
    book_ts: i64,
    data_ok: bool,
    fingerprint: String,
    skip: Option<String>,
    score: Option<u32>,
}

#[tokio::main]
async fn main() {
    let app_url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    local_database_only(&app_url).expect("local database required");
    let pool = connect(&app_url)
        .await
        .map_err(|_| "database connection failed")
        .expect("database connection failed");
    let current: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .expect("current database");
    assert_eq!(
        current, LOCAL_DB,
        "refusing to run outside the local database"
    );

    let out_dir = std::env::var("DISCOVERY_OUT")
        .unwrap_or_else(|_| "/home/yuri/Desktop/my/projects/te0n2-research/gdsm-continuous".into());
    fs::create_dir_all(&out_dir).expect("discovery directory");

    let gamma = std::env::var("POLYMARKET_GAMMA_HOST")
        .unwrap_or_else(|_| "https://gamma-api.polymarket.com".into());
    let data = std::env::var("POLYMARKET_DATA_API_HOST")
        .unwrap_or_else(|_| "https://data-api.polymarket.com".into());
    let clob = std::env::var("POLYMARKET_CLOB_HOST")
        .unwrap_or_else(|_| "https://clob.polymarket.com".into());
    let client = Arc::new(PublicClient::new(data.clone(), clob, gamma.clone()));
    let started = Instant::now();
    let mut pass = 0u64;
    let mut cache: BTreeMap<String, CachedBook> = BTreeMap::new();
    let mut launch_blocked: Option<String> = None;

    loop {
        pass += 1;
        let target = match load_target(&pool).await {
            Ok(target) => target,
            Err(err) => {
                write_progress(
                    &out_dir,
                    &progress(
                        pass,
                        started.elapsed(),
                        "infrastructure_blocked",
                        &err,
                        json!({}),
                    ),
                );
                eprintln!("pass {pass}: {err}");
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        let scan = match pommarket::gdsm::scan_gamma_detail(&gamma, &target.cfg).await {
            Ok(scan) => scan,
            Err(err) => {
                write_progress(
                    &out_dir,
                    &progress(
                        pass,
                        started.elapsed(),
                        "infrastructure_blocked",
                        &err,
                        json!({}),
                    ),
                );
                eprintln!("pass {pass}: gamma {err}");
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        eprintln!(
            "pass {pass}: gamma seen={} listed={} pages={} truncated={}",
            scan.seen,
            scan.listed.len(),
            scan.pages,
            scan.truncated
        );
        let now = Utc::now().timestamp();
        let mut to_fetch = Vec::new();
        let mut reused = 0u64;
        for market in &scan.listed {
            let gamma_fp = format!("{}:{}", market.end_ts, market.title);
            if let Some(cached) = cache.get(&market.condition_id) {
                if now - cached.fetched_at < BOOK_REUSE_SECS
                    && cached.fingerprint.starts_with(&gamma_fp)
                {
                    reused += 1;
                    continue;
                }
            }
            to_fetch.push((market.clone(), gamma_fp));
        }
        let sem = Arc::new(Semaphore::new(8));
        let state = Arc::new(EngineState::new(target.bankroll));
        let cfg = Arc::new(target.cfg.clone());
        let mut tasks = tokio::task::JoinSet::new();
        for (market, gamma_fp) in to_fetch {
            let sem = sem.clone();
            let client = client.clone();
            let data = data.clone();
            let state = state.clone();
            tasks.spawn(async move {
                let _permit = sem.acquire().await.expect("semaphore");
                let fetched_at = Utc::now().timestamp();
                let collected = collect_snaps(
                    &client,
                    &data,
                    &[market.clone()],
                    fetched_at,
                    &state.last_yes_mid,
                )
                .await;
                let snap = collected.snaps.into_iter().next();
                let miss = collected.misses.into_iter().next().map(|m| m.error);
                (market, gamma_fp, fetched_at, snap, miss)
            });
        }
        let mut evaluated = 0u64;
        let mut unchanged = 0u64;
        let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
        while let Some(joined) = tasks.join_next().await {
            let (market, gamma_fp, fetched_at, snap, miss) = joined.expect("book task");
            evaluated += 1;
            let (skip, score, book_ts, data_ok, fingerprint) = judge(
                &market,
                &gamma_fp,
                snap.as_ref(),
                miss.as_deref(),
                fetched_at,
                &state,
                &cfg,
            );
            if let Some(prev) = cache.get(&market.condition_id) {
                if prev.fingerprint == fingerprint {
                    unchanged += 1;
                }
            }
            *reasons
                .entry(skip.clone().unwrap_or_else(|| "eligible".into()))
                .or_insert(0) += 1;
            cache.insert(
                market.condition_id.clone(),
                CachedBook {
                    fetched_at,
                    book_ts,
                    data_ok,
                    fingerprint,
                    skip,
                    score,
                },
            );
            if evaluated % 50 == 0 {
                eprintln!("pass {pass}: evaluated {evaluated}");
            }
        }
        for market in &scan.listed {
            let Some(cached) = cache.get(&market.condition_id) else {
                continue;
            };
            if cached.fetched_at > now || now - cached.fetched_at >= BOOK_REUSE_SECS {
                continue;
            }
            let fresh = cached.data_ok
                && cached.book_ts > 0
                && now - cached.book_ts <= target.cfg.book_stale_secs;
            let key = if fresh {
                cached.skip.clone().unwrap_or_else(|| "eligible".into())
            } else {
                "stale_book".into()
            };
            *reasons.entry(key).or_insert(0) += 1;
        }
        let fresh_now = Utc::now().timestamp();
        let still_fresh = scan
            .listed
            .iter()
            .filter(|m| {
                cache.get(&m.condition_id).is_some_and(|c| {
                    c.skip.is_none()
                        && c.data_ok
                        && c.book_ts > 0
                        && fresh_now - c.book_ts <= target.cfg.book_stale_secs
                })
            })
            .count();
        // Books fetched early in a long pass age out before the pass ends.
        // Keep every market that passed on its own fresh book, then revalidate
        // that set together before anything can count toward the gate.
        let mut qualifying: Vec<&ListedMarket> = scan
            .listed
            .iter()
            .filter(|m| cache.get(&m.condition_id).is_some_and(|c| c.skip.is_none()))
            .collect();
        qualifying.sort_by(|a, b| {
            let sa = cache
                .get(&a.condition_id)
                .and_then(|c| c.score)
                .unwrap_or(0);
            let sb = cache
                .get(&b.condition_id)
                .and_then(|c| c.score)
                .unwrap_or(0);
            sb.cmp(&sa)
                .then_with(|| a.condition_id.cmp(&b.condition_id))
        });
        let qualifying_view: Vec<Value> = qualifying
            .iter()
            .map(|m| {
                let c = cache.get(&m.condition_id);
                json!({
                    "condition_id": m.condition_id,
                    "title": m.title,
                    "score": c.and_then(|c| c.score),
                    "book_ts": c.map(|c| c.book_ts),
                })
            })
            .collect();
        let body = json!({
            "gamma_seen": scan.seen,
            "gamma_listed": scan.listed.len(),
            "gamma_pages": scan.pages,
            "gamma_truncated": scan.truncated,
            "gamma_rejected": scan.rejected,
            "evaluated": evaluated,
            "reused_fresh_books": reused,
            "unchanged_books": unchanged,
            "eligible_before_revalidate": qualifying.len(),
            "still_fresh_at_pass_end": still_fresh,
            "qualifying": qualifying.len(),
            "qualifying_markets": qualifying_view,
            "rejection_reasons": reasons,
            "strategy_status": strategy_status(&pool, target.id).await,
            "launch_blocked": launch_blocked,
        });
        eprintln!(
            "pass {pass}: qualifying {} of {} listed",
            qualifying.len(),
            scan.listed.len()
        );
        if qualifying.len() < REQUIRED {
            write_progress(
                &out_dir,
                &progress(pass, started.elapsed(), "search_continues", "", body),
            );
            tokio::time::sleep(Duration::from_secs(20)).await;
            continue;
        }
        if launch_blocked.is_some() {
            write_progress(
                &out_dir,
                &progress(
                    pass,
                    started.elapsed(),
                    "infrastructure_blocked",
                    launch_blocked.as_deref().unwrap_or(""),
                    body,
                ),
            );
            tokio::time::sleep(Duration::from_secs(20)).await;
            continue;
        }
        let confirmed = confirm_three(&client, &data, &qualifying, &target).await;
        if confirmed.len() < REQUIRED {
            eprintln!("pass {pass}: revalidation left {}", confirmed.len());
            let mut body = body;
            body["revalidated"] = json!(confirmed.len());
            write_progress(
                &out_dir,
                &progress(
                    pass,
                    started.elapsed(),
                    "search_continues",
                    "revalidation dropped the set",
                    body,
                ),
            );
            tokio::time::sleep(Duration::from_secs(20)).await;
            continue;
        }
        if let Err(err) = worker_is_paper_only() {
            launch_blocked = Some(err.clone());
            write_progress(
                &out_dir,
                &progress(
                    pass,
                    started.elapsed(),
                    "infrastructure_blocked",
                    &err,
                    body,
                ),
            );
            eprintln!("pass {pass}: {err}");
            tokio::time::sleep(Duration::from_secs(20)).await;
            continue;
        }
        if let Err(err) = strategy_is_single_stopped_paper(&pool, &target).await {
            launch_blocked = Some(err.clone());
            write_progress(
                &out_dir,
                &progress(
                    pass,
                    started.elapsed(),
                    "infrastructure_blocked",
                    &err,
                    body,
                ),
            );
            eprintln!("pass {pass}: {err}");
            tokio::time::sleep(Duration::from_secs(20)).await;
            continue;
        }
        let before_seq = engine_seq(&pool, target.id).await;
        match launch_three_market_paper(&pool, target.user_id, target.id, &confirmed).await {
            Ok(()) => {
                let observed = observe_tick(&pool, target.id, before_seq).await;
                let launched = json!({
                    "launched_at": Utc::now().to_rfc3339(),
                    "strategy_id": target.id,
                    "markets": confirmed.iter().map(|m| json!({"condition_id": m.condition_id, "title": m.title})).collect::<Vec<_>>(),
                    "first_tick": observed,
                });
                fs::write(
                    format!("{out_dir}/launch.json"),
                    serde_json::to_string_pretty(&launched).unwrap(),
                )
                .expect("launch record");
                write_progress(
                    &out_dir,
                    &progress(
                        pass,
                        started.elapsed(),
                        "paper_launch",
                        "",
                        json!({ "launch": launched, "search": body }),
                    ),
                );
                eprintln!("paper launch recorded");
                return;
            }
            Err(err) => {
                launch_blocked = Some(err.clone());
                write_progress(
                    &out_dir,
                    &progress(
                        pass,
                        started.elapsed(),
                        "infrastructure_blocked",
                        &err,
                        body,
                    ),
                );
                eprintln!("launch refused: {err}");
            }
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

fn judge(
    market: &ListedMarket,
    gamma_fp: &str,
    snap: Option<&MarketSnap>,
    miss: Option<&str>,
    now: i64,
    state: &EngineState,
    cfg: &GdsmConfig,
) -> (Option<String>, Option<u32>, i64, bool, String) {
    let Some(snap) = snap else {
        return (
            Some(miss.unwrap_or("clob_miss").to_string()),
            None,
            0,
            false,
            format!("{gamma_fp}:miss"),
        );
    };
    let fingerprint = format!(
        "{gamma_fp}:{}:{}:{}:{}",
        snap.book_ts,
        snap.data_ok,
        top_price(&snap.yes),
        top_price(&snap.no)
    );
    let fresh =
        snap.data_ok && snap.book_ts > 0 && now.saturating_sub(snap.book_ts) <= cfg.book_stale_secs;
    let ev = evaluate_candidate(EvaluateInput {
        market,
        snap: Some(snap),
        snap_miss: None,
        cfg,
        state,
        universe: &[],
        now,
    });
    let skip = if !fresh {
        Some("stale_book".into())
    } else {
        auto_add_eligible(&ev).map(|s| s.to_string())
    };
    (skip, ev.score, snap.book_ts, snap.data_ok, fingerprint)
}

fn top_price(book: &pommarket::gdsm::Book) -> String {
    book.best_bid()
        .map(|l| l.price.to_string())
        .unwrap_or_else(|| "-".into())
}

async fn confirm_three(
    client: &PublicClient,
    data: &str,
    qualifying: &[&ListedMarket],
    target: &Target,
) -> Vec<ListedMarket> {
    let first = fresh_pass(client, data, qualifying, target).await;
    if first.len() < REQUIRED {
        return first.into_iter().map(|(market, _)| market).collect();
    }
    let shortlist: Vec<ListedMarket> = first.iter().map(|(market, _)| market.clone()).collect();
    let refs: Vec<&ListedMarket> = shortlist.iter().collect();
    let second = fresh_pass(client, data, &refs, target).await;
    pick_distinct(&second, REQUIRED)
}

async fn fresh_pass(
    client: &PublicClient,
    data: &str,
    markets: &[&ListedMarket],
    target: &Target,
) -> Vec<(ListedMarket, u32)> {
    let state = Arc::new(EngineState::new(target.bankroll));
    let cfg = Arc::new(target.cfg.clone());
    let sem = Arc::new(Semaphore::new(8));
    let client = Arc::new(client.clone());
    let data = data.to_string();
    let mut tasks = tokio::task::JoinSet::new();
    for market in markets {
        let market = (*market).clone();
        let sem = sem.clone();
        let client = client.clone();
        let data = data.clone();
        let state = state.clone();
        let cfg = cfg.clone();
        tasks.spawn(async move {
            let _permit = sem.acquire().await.ok()?;
            let now = Utc::now().timestamp();
            let collected =
                collect_snaps(&client, &data, &[market.clone()], now, &state.last_yes_mid).await;
            let snap = collected.snaps.into_iter().next()?;
            if !snap.data_ok || snap.book_ts <= 0 || now - snap.book_ts > cfg.book_stale_secs {
                return None;
            }
            let ev = evaluate_candidate(EvaluateInput {
                market: &market,
                snap: Some(&snap),
                snap_miss: None,
                cfg: &cfg,
                state: &state,
                universe: &[],
                now,
            });
            if auto_add_eligible(&ev).is_some() {
                return None;
            }
            let verdict = revalidate_auto_add(&client, &data, &market, &cfg, &state, now).await;
            if !verdict.passed {
                return None;
            }
            Some((market, ev.score.unwrap_or(0)))
        });
    }
    let mut passed = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Some(row)) = joined {
            passed.push(row);
        }
    }
    passed.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.condition_id.cmp(&b.0.condition_id))
    });
    passed
}

fn pick_distinct(rows: &[(ListedMarket, u32)], limit: usize) -> Vec<ListedMarket> {
    let mut tokens = BTreeMap::<String, ()>::new();
    let mut out = Vec::new();
    for (market, _) in rows {
        if out.len() == limit {
            break;
        }
        if tokens.contains_key(&market.yes_token) || tokens.contains_key(&market.no_token) {
            continue;
        }
        tokens.insert(market.yes_token.clone(), ());
        tokens.insert(market.no_token.clone(), ());
        out.push(market.clone());
    }
    out
}

async fn load_target(pool: &sqlx::PgPool) -> Result<Target, String> {
    let rows = sqlx::query(
        "SELECT id, user_id, name, config, bankroll_usd
         FROM gdsm_strategies
         WHERE id::text LIKE $1",
    )
    .bind(format!("{STRATEGY_PREFIX}%"))
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if rows.len() != 1 {
        return Err(format!(
            "expected one {STRATEGY_PREFIX} strategy, found {}",
            rows.len()
        ));
    }
    let row = &rows[0];
    let cfg: GdsmConfig = serde_json::from_value(row.get("config")).map_err(|e| e.to_string())?;
    Ok(Target {
        id: row.get("id"),
        user_id: row.get("user_id"),
        name: row.get("name"),
        cfg,
        bankroll: row.get("bankroll_usd"),
    })
}

async fn strategy_status(pool: &sqlx::PgPool, id: Uuid) -> Value {
    let row = sqlx::query(
        "SELECT status, deleted_at IS NOT NULL AS archived,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd, realized_pnl_usd
         FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return json!({"missing": true});
    };
    json!({
        "status": row.get::<String, _>("status"),
        "archived": row.get::<bool, _>("archived"),
        "bankroll": row.get::<rust_decimal::Decimal, _>("bankroll_usd").to_string(),
        "available": row.get::<rust_decimal::Decimal, _>("available_cash_usd").to_string(),
        "reserved": row.get::<rust_decimal::Decimal, _>("reserved_cash_usd").to_string(),
        "invested": row.get::<rust_decimal::Decimal, _>("invested_capital_usd").to_string(),
        "realized": row.get::<rust_decimal::Decimal, _>("realized_pnl_usd").to_string(),
    })
}

async fn strategy_is_single_stopped_paper(
    pool: &sqlx::PgPool,
    target: &Target,
) -> Result<(), String> {
    let running_same_name: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_strategies
         WHERE name = $1 AND status = 'running' AND deleted_at IS NULL AND id <> $2",
    )
    .bind(&target.name)
    .bind(target.id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if running_same_name != 0 {
        return Err("another running copy of this strategy exists".into());
    }
    let row = sqlx::query(
        "SELECT g.status, g.deleted_at IS NOT NULL AS archived, a.account_type, a.operating_mode
         FROM gdsm_strategies g
         JOIN trading_accounts a ON a.id = g.trading_account_id
         WHERE g.id = $1 AND g.user_id = $2",
    )
    .bind(target.id)
    .bind(target.user_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    let status: String = row.get("status");
    let archived: bool = row.get("archived");
    let account_type: String = row.get("account_type");
    let operating_mode: String = row.get("operating_mode");
    if status != "stopped" || account_type != "paper" || operating_mode != "paper_trading" {
        return Err(format!(
            "strategy is {status}, account {account_type}, mode {operating_mode}"
        ));
    }
    if !archived {
        return Err("strategy is not the archived paper row".into());
    }
    Ok(())
}

fn worker_is_paper_only() -> Result<(), String> {
    let names = Command::new("docker")
        .args([
            "ps",
            "--filter",
            "name=pom-market-worker",
            "--format",
            "{{.Names}}",
        ])
        .output()
        .map_err(|_| "worker inspection failed".to_string())?;
    if !names.status.success() {
        return Err("worker inspection failed".into());
    }
    let names_text = String::from_utf8_lossy(&names.stdout).to_string();
    let running: Vec<&str> = names_text
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if running != ["pom-market-worker-1"] {
        return Err("the local worker is not the single running worker".into());
    }
    let env = Command::new("docker")
        .args([
            "inspect",
            "pom-market-worker-1",
            "--format",
            "{{range .Config.Env}}{{println .}}{{end}}",
        ])
        .output()
        .map_err(|_| "worker inspection failed".to_string())?;
    if !env.status.success() {
        return Err("worker inspection failed".into());
    }
    let text = String::from_utf8_lossy(&env.stdout);
    let flag = text
        .lines()
        .find_map(|line| line.strip_prefix("CONFIRM_LIVE_TRADING="));
    match flag {
        Some("false") => Ok(()),
        Some(_) => Err("CONFIRM_LIVE_TRADING is not false".into()),
        None => Err("worker has no live-trading flag".into()),
    }
}

async fn engine_seq(pool: &sqlx::PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE((engine_state->>'seq')::bigint, 0) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(0)
}

async fn observe_tick(pool: &sqlx::PgPool, id: Uuid, before_seq: i64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let seq = engine_seq(pool, id).await;
        if seq > before_seq {
            let steps = sqlx::query(
                "SELECT kind, payload, created_at
                 FROM gdsm_journal
                 WHERE strategy_id = $1 AND created_at > now() - interval '5 minutes'
                   AND kind IN ('step', 'launched', 'fill', 'merge')
                 ORDER BY created_at DESC
                 LIMIT 5",
            )
            .bind(id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
            let journal: Vec<Value> = steps
                .iter()
                .map(|row| {
                    json!({
                        "kind": row.get::<String, _>("kind"),
                        "payload": row.get::<Value, _>("payload"),
                        "at": row.get::<chrono::DateTime<Utc>, _>("created_at").to_rfc3339(),
                    })
                })
                .collect();
            return json!({
                "seq_before": before_seq,
                "seq_after": seq,
                "journal": journal,
                "status": strategy_status(pool, id).await,
            });
        }
        if Instant::now() >= deadline {
            return json!({
                "seq_before": before_seq,
                "seq_after": seq,
                "observed": false,
                "status": strategy_status(pool, id).await,
            });
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn local_database_only(url: &str) -> Result<(), String> {
    let after_scheme = url.split("://").nth(1).unwrap_or("");
    let after_user = after_scheme.split('@').nth(1).unwrap_or("");
    let host = after_user.split('/').next().unwrap_or("");
    if !host.starts_with("127.0.0.1:") {
        return Err("database host is not the local port".into());
    }
    if !after_user
        .split('?')
        .next()
        .unwrap_or("")
        .ends_with(&format!("/{LOCAL_DB}"))
    {
        return Err("database is not the local market database".into());
    }
    Ok(())
}

fn progress(pass: u64, elapsed: Duration, state: &str, note: &str, body: Value) -> Value {
    json!({
        "pass": pass,
        "elapsed_secs": elapsed.as_secs(),
        "state": state,
        "note": note,
        "at": Utc::now().to_rfc3339(),
        "detail": body,
    })
}

fn write_progress(dir: &str, value: &Value) {
    let path = format!("{dir}/progress.json");
    let _ = fs::write(
        &path,
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into()),
    );
    let log = format!("{dir}/progress.jsonl");
    if let Ok(line) = serde_json::to_string(value) {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "{line}")
            });
    }
}
