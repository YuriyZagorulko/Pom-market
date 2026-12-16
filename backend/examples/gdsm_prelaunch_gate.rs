//! One-shot read-only admission gate. Uses the same Gamma scan, book fetch,
//! `evaluate_candidate`, and `auto_add_eligible` path as the worker.
//! Does not open PostgreSQL and does not submit an order.

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use chrono::Utc;
use pommarket::gdsm::{
    auto_add_eligible, collect_snaps, evaluate_candidate, paper_10k, revalidate_auto_add,
    scan_gamma_detail, EngineState, EvaluateInput, ListedMarket, MarketSnap, SelectionMode,
};
use pommarket::polymarket::http::PublicClient;
use serde::Serialize;
use serde_json::json;
use tokio::sync::Semaphore;

#[derive(Serialize)]
struct Row {
    condition_id: String,
    title: String,
    event_group: String,
    yes_token: String,
    no_token: String,
    score: Option<u32>,
    tier: String,
    tape_quality: String,
    pair_ok: bool,
    pair_cost: Option<String>,
    net_edge: Option<String>,
    yes_bid: Option<String>,
    yes_ask: Option<String>,
    yes_bid_size: Option<String>,
    yes_ask_size: Option<String>,
    no_bid: Option<String>,
    no_ask: Option<String>,
    no_bid_size: Option<String>,
    no_ask_size: Option<String>,
    yes_depth_usd: Option<String>,
    no_depth_usd: Option<String>,
    yes_spread: Option<String>,
    no_spread: Option<String>,
    liquidity_usd: Option<String>,
    execution_qualified: bool,
    dual_sided_executable: bool,
    first_leg_only_executable: bool,
    execution_detail: String,
    execution_codes: Vec<String>,
    passed_checks: Vec<String>,
    rejected_checks: Vec<String>,
    reason_codes: Vec<String>,
    skip_reason: Option<String>,
    book_ts: Option<i64>,
}

fn level(book: &pommarket::gdsm::Book, bid: bool) -> (Option<String>, Option<String>) {
    let level = if bid {
        book.best_bid()
    } else {
        book.best_ask()
    };
    match level {
        Some(l) => (Some(l.price.to_string()), Some(l.size.to_string())),
        None => (None, None),
    }
}

fn row_from(
    market: &ListedMarket,
    snap: Option<&MarketSnap>,
    now: i64,
    state: &EngineState,
    cfg: &pommarket::gdsm::GdsmConfig,
) -> Row {
    let ev = evaluate_candidate(EvaluateInput {
        market,
        snap,
        snap_miss: None,
        cfg,
        state,
        universe: &[],
        now,
    });
    let (
        yes_bid,
        yes_bid_size,
        yes_ask,
        yes_ask_size,
        no_bid,
        no_bid_size,
        no_ask,
        no_ask_size,
        book_ts,
    ) = if let Some(snap) = snap {
        let (yb, ybs) = level(&snap.yes, true);
        let (ya, yas) = level(&snap.yes, false);
        let (nb, nbs) = level(&snap.no, true);
        let (na, nas) = level(&snap.no, false);
        (yb, ybs, ya, yas, nb, nbs, na, nas, Some(snap.book_ts))
    } else {
        (None, None, None, None, None, None, None, None, None)
    };
    let skip = if snap.is_none() {
        Some("clob_miss".to_string())
    } else {
        auto_add_eligible(&ev).map(|s| s.to_string())
    };
    Row {
        condition_id: market.condition_id.clone(),
        title: market.title.clone(),
        event_group: market.event_group.clone(),
        yes_token: market.yes_token.clone(),
        no_token: market.no_token.clone(),
        score: ev.score,
        tier: format!("{:?}", ev.tier),
        tape_quality: ev.tape_quality,
        pair_ok: ev.pair_ok,
        pair_cost: ev.pair_cost,
        net_edge: ev.net_edge,
        yes_bid,
        yes_ask,
        yes_bid_size,
        yes_ask_size,
        no_bid,
        no_ask,
        no_bid_size,
        no_ask_size,
        yes_depth_usd: ev.yes_depth_usd,
        no_depth_usd: ev.no_depth_usd,
        yes_spread: ev.yes_spread,
        no_spread: ev.no_spread,
        liquidity_usd: ev.liquidity_usd,
        execution_qualified: ev.execution_qualified,
        dual_sided_executable: ev.dual_sided_executable,
        first_leg_only_executable: ev.first_leg_only_executable,
        execution_detail: ev.execution_detail,
        execution_codes: ev.execution_codes,
        passed_checks: ev.passed_checks,
        rejected_checks: ev.rejected_checks,
        reason_codes: ev.reason_codes,
        skip_reason: skip,
        book_ts,
    }
}

#[tokio::main]
async fn main() {
    let mut cfg = paper_10k();
    cfg.adaptive_unpaired = true;
    cfg.selection_mode = SelectionMode::Automatic;
    let state = EngineState::new(rust_decimal::Decimal::from(10_000));
    let gamma = std::env::var("POLYMARKET_GAMMA_HOST")
        .unwrap_or_else(|_| "https://gamma-api.polymarket.com".into());
    let data = std::env::var("POLYMARKET_DATA_API_HOST")
        .unwrap_or_else(|_| "https://data-api.polymarket.com".into());
    let clob = std::env::var("POLYMARKET_CLOB_HOST")
        .unwrap_or_else(|_| "https://clob.polymarket.com".into());
    let client = PublicClient::new(data.clone(), clob, gamma.clone());
    let out_dir = std::env::var("GATE_OUT")
        .unwrap_or_else(|_| "/home/yuri/Desktop/my/projects/te0n2-research/gdsm-prelaunch".into());
    fs::create_dir_all(&out_dir).expect("out dir");

    let scan = scan_gamma_detail(&gamma, &cfg).await.expect("gamma scan");
    eprintln!(
        "gamma seen={} listed={} rejected_buckets={}",
        scan.seen,
        scan.listed.len(),
        scan.rejected.len()
    );
    let markets = scan.listed;
    let sem = Arc::new(Semaphore::new(8));
    let client = Arc::new(client);
    let cfg = Arc::new(cfg);
    let state = Arc::new(state);
    let mut tasks = tokio::task::JoinSet::new();
    for market in markets {
        let sem = sem.clone();
        let client = client.clone();
        let data = data.clone();
        let cfg = cfg.clone();
        let state = state.clone();
        tasks.spawn(async move {
            let _permit = sem.acquire().await.expect("sem");
            let now = Utc::now().timestamp();
            let collected =
                collect_snaps(&client, &data, &[market.clone()], now, &state.last_yes_mid).await;
            let snap = collected.snaps.into_iter().next();
            let row = row_from(&market, snap.as_ref(), now, &state, &cfg);
            (market, row)
        });
    }
    let mut rows = Vec::new();
    let mut done = 0usize;
    while let Some(joined) = tasks.join_next().await {
        let (_market, row) = joined.expect("task");
        done += 1;
        if done % 25 == 0 {
            eprintln!("evaluated {done}");
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| a.condition_id.cmp(&b.condition_id));
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    for row in &rows {
        let key = row.skip_reason.clone().unwrap_or_else(|| "eligible".into());
        *reasons.entry(key).or_insert(0) += 1;
    }
    let eligible: Vec<&Row> = rows.iter().filter(|r| r.skip_reason.is_none()).collect();
    eprintln!("eligible_before_revalidate={}", eligible.len());

    let qualified: Vec<String> = eligible.iter().map(|r| r.condition_id.clone()).collect();

    // Rebuild listed markets for revalidation from the first-pass rows is not enough:
    // screen_meta needs the original end_ts and tags. Re-scan gamma and match ids.
    let scan2 = scan_gamma_detail(&gamma, &cfg).await.expect("gamma rescan");
    let by_id: BTreeMap<_, _> = scan2
        .listed
        .iter()
        .map(|m| (m.condition_id.clone(), m.clone()))
        .collect();
    let mut final_rows = Vec::new();
    let mut seen_tokens = BTreeMap::<String, String>::new();
    for id in &qualified {
        let Some(market) = by_id.get(id) else {
            eprintln!("dropped {id}: absent from the immediate gamma rescan");
            continue;
        };
        if seen_tokens
            .values()
            .any(|t| t == &market.yes_token || t == &market.no_token)
        {
            eprintln!("dropped {id}: token already used by another qualified market");
            continue;
        }
        let fresh_now = Utc::now().timestamp();
        let verdict = revalidate_auto_add(&client, &data, market, &cfg, &state, fresh_now).await;
        let collected = collect_snaps(
            &client,
            &data,
            &[market.clone()],
            fresh_now,
            &state.last_yes_mid,
        )
        .await;
        let snap = collected.snaps.into_iter().next();
        let mut fresh = row_from(market, snap.as_ref(), fresh_now, &state, &cfg);
        if !verdict.passed {
            fresh.skip_reason = Some(format!(
                "revalidate:{}",
                verdict.reason_code.unwrap_or("failed")
            ));
        }
        if fresh.skip_reason.is_none() && verdict.passed {
            seen_tokens.insert(market.condition_id.clone(), market.yes_token.clone());
            seen_tokens.insert(
                format!("{}:no", market.condition_id),
                market.no_token.clone(),
            );
            final_rows.push(json!({
                "market": fresh,
                "revalidate": verdict,
                "revalidated_at": fresh_now,
            }));
        } else {
            eprintln!(
                "revalidate fail {} {}",
                market.condition_id,
                fresh.skip_reason.as_deref().unwrap_or("")
            );
        }
    }

    let payload = json!({
        "generated_at": Utc::now().to_rfc3339(),
        "gamma_seen": scan.seen,
        "gamma_listed": rows.len(),
        "gamma_rejected": scan.rejected,
        "analyzed": rows.iter().filter(|r| r.skip_reason.as_deref() != Some("clob_miss")).count(),
        "skip_reasons": reasons,
        "eligible_before_revalidate": eligible.len(),
        "qualified": final_rows,
        "config": {
            "sim_mode": "conservative",
            "quote_mode": "hybrid",
            "adaptive_unpaired": true,
            "max_pair_cost": "0.98",
            "min_net_edge": "0.01",
            "admit_first_leg_on_partial_tape": false,
            "selection_max_candidates_runtime_default": 25,
            "gate_evaluated": "every market listed by scan_gamma_detail",
        }
    });
    let path = format!("{out_dir}/scan.json");
    fs::write(&path, serde_json::to_string_pretty(&payload).unwrap()).unwrap();
    // Also keep the full evaluation for the rejection table.
    fs::write(
        format!("{out_dir}/evaluations.json"),
        serde_json::to_string_pretty(&rows).unwrap(),
    )
    .unwrap();
    eprintln!(
        "wrote {path} qualified={}",
        payload["qualified"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    );
}
