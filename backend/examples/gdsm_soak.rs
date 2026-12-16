//! Isolated 24h GDSM paper soak.
//! Uses the same engine and the same public book/trade fetch as the worker.
//! Does not open PostgreSQL, does not sign orders, and does not merge on chain.
//! A crash stays down. This process does not restart itself.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use pommarket::gdsm::{
    collect_snaps, paper_10k, release_orders, scan_gamma_detail, screen_market, step, Aggressor,
    EngineState, FillQuality, FillRecord, GdsmConfig, ListedMarket, MarketSnap, QuoteMode,
    RestingOrder, SimMode, StepInput,
};
use pommarket::polymarket::http::PublicClient;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::signal::unix::{signal, SignalKind};

const HOURS: i64 = 24;
const POLL_SECS: u64 = 8;
const SCAN_EVERY_SECS: i64 = 15 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Counters {
    ticks: u64,
    tick_ms_sum: u128,
    tick_ms_max: u128,
    books_ok: u64,
    books_miss: u64,
    book_ms_max: u128,
    trade_ms_max: u128,
    trades_in: u64,
    duplicate_prints: u64,
    prints_before_order: u64,
    buy_prints: u64,
    sell_prints: u64,
    unknown_prints: u64,
    tradeable_passes: u64,
    orders_placed: u64,
    orders_cancelled: u64,
    fills_confirmed: u64,
    fills_estimated: u64,
    fills_rejected: u64,
    merges: u64,
    paired_left: u64,
    data_errors: u64,
    scan_errors: u64,
    empty_universe_ticks: u64,
    no_book_ticks: u64,
    skipped: BTreeMap<String, u64>,
    notes: BTreeMap<String, u64>,
    trade_errors: BTreeMap<String, u64>,
    book_errors: BTreeMap<String, u64>,
}

impl Counters {
    fn new() -> Self {
        Self {
            ticks: 0,
            tick_ms_sum: 0,
            tick_ms_max: 0,
            books_ok: 0,
            books_miss: 0,
            book_ms_max: 0,
            trade_ms_max: 0,
            trades_in: 0,
            duplicate_prints: 0,
            prints_before_order: 0,
            buy_prints: 0,
            sell_prints: 0,
            unknown_prints: 0,
            tradeable_passes: 0,
            orders_placed: 0,
            orders_cancelled: 0,
            fills_confirmed: 0,
            fills_estimated: 0,
            fills_rejected: 0,
            merges: 0,
            paired_left: 0,
            data_errors: 0,
            scan_errors: 0,
            empty_universe_ticks: 0,
            no_book_ticks: 0,
            skipped: BTreeMap::new(),
            notes: BTreeMap::new(),
            trade_errors: BTreeMap::new(),
            book_errors: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Soak {
    started_unix: i64,
    deadline_unix: i64,
    status: String,
    halt_reason: Option<String>,
    restarts: u32,
    last_scan_unix: i64,
    last_hour: i64,
    discovered: BTreeSet<String>,
    tradeable: BTreeSet<String>,
    seen_prints: BTreeSet<String>,
    engine: EngineState,
    universe: Vec<ListedMarket>,
    config: GdsmConfig,
    stats: Counters,
}

fn main() {
    let code = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(run());
    std::process::exit(code);
}

async fn run() -> i32 {
    if std::env::var("CONFIRM_LIVE_TRADING").ok().as_deref() == Some("true") {
        eprintln!("gdsm soak refused: CONFIRM_LIVE_TRADING is true");
        return 2;
    }
    let dir = PathBuf::from(std::env::var("GDSM_SOAK_DIR").unwrap_or_else(|_| ".gdsm-soak".into()));
    fs::create_dir_all(&dir).expect("soak dir");
    let mut soak = match load(&dir) {
        Some(existing) => match resume(existing) {
            Ok(soak) => soak,
            Err(err) => {
                eprintln!("gdsm soak refused to resume: {err}");
                return 2;
            }
        },
        None => fresh(),
    };
    let client = PublicClient::new(
        "https://data-api.polymarket.com".into(),
        "https://clob.polymarket.com".into(),
        "https://gamma-api.polymarket.com".into(),
    );
    append_event(
        &dir,
        json!({"event": "process_up", "restarts": soak.restarts, "status": soak.status}),
    );
    let mut sigterm = signal(SignalKind::terminate()).expect("sigterm");
    loop {
        if Path::new(&dir.join("STOP")).exists() || Utc::now().timestamp() >= soak.deadline_unix {
            return finish(&dir, &mut soak, "stopped");
        }
        if Utc::now().timestamp() - soak.last_scan_unix >= SCAN_EVERY_SECS {
            if let Err(err) = refresh_universe(&mut soak).await {
                soak.stats.scan_errors += 1;
                append_event(&dir, json!({"event": "scan_error", "error": err}));
            }
            soak.last_scan_unix = Utc::now().timestamp();
        }
        let tick_started = Instant::now();
        let halt = tick(&client, &mut soak).await;
        let tick_ms = tick_started.elapsed().as_millis();
        soak.stats.ticks += 1;
        soak.stats.tick_ms_sum += tick_ms;
        soak.stats.tick_ms_max = soak.stats.tick_ms_max.max(tick_ms);
        roll_hour(&dir, &mut soak);
        if let Err(err) = save(&dir, &soak) {
            eprintln!("gdsm soak state save failed: {err}");
            append_event(&dir, json!({"event": "save_failed", "error": err}));
            return 2;
        }
        write_latest(&dir, &soak, tick_ms);
        if let Some(err) = halt {
            soak.status = "halted".into();
            soak.halt_reason = Some(err.clone());
            let _ = save(&dir, &soak);
            append_event(&dir, json!({"event": "halt", "error": err}));
            eprintln!("gdsm soak halted: {err}");
            return 2;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(POLL_SECS)) => {}
            _ = tokio::signal::ctrl_c() => {
                append_event(&dir, json!({"event": "signal", "kind": "interrupt"}));
                let _ = save(&dir, &soak);
                eprintln!("gdsm soak stopped by signal with orders left resting");
                return 0;
            }
            _ = sigterm.recv() => {
                append_event(&dir, json!({"event": "signal", "kind": "terminate"}));
                let _ = save(&dir, &soak);
                eprintln!("gdsm soak stopped by signal with orders left resting");
                return 0;
            }
        }
    }
}

fn fresh() -> Soak {
    let mut config = paper_10k();
    config.max_clip_usd = dec("25");
    config.max_pair_cost = dec("0.97");
    let now = Utc::now().timestamp();
    Soak {
        started_unix: now,
        deadline_unix: now + HOURS * 3600,
        status: "running".into(),
        halt_reason: None,
        restarts: 0,
        last_scan_unix: 0,
        last_hour: 0,
        discovered: BTreeSet::new(),
        tradeable: BTreeSet::new(),
        seen_prints: BTreeSet::new(),
        engine: EngineState::new(dec("10000")),
        universe: vec![],
        config,
        stats: Counters::new(),
    }
}

fn resume(mut soak: Soak) -> Result<Soak, String> {
    if soak.status != "running" {
        return Err(format!("status is {}", soak.status));
    }
    if Utc::now().timestamp() >= soak.deadline_unix {
        return Err("deadline already passed".into());
    }
    if !soak.engine.capital.identity_ok() {
        return Err("saved capital identity is already broken".into());
    }
    let mut expected = paper_10k();
    expected.max_clip_usd = dec("25");
    expected.max_pair_cost = dec("0.97");
    if soak.config != expected {
        return Err("saved config does not match the soak profile".into());
    }
    soak.restarts += 1;
    Ok(soak)
}

async fn refresh_universe(soak: &mut Soak) -> Result<(), String> {
    let scan = scan_gamma_detail("https://gamma-api.polymarket.com", &soak.config).await?;
    for (reason, count) in scan.rejected {
        *soak
            .stats
            .notes
            .entry(format!("scan reject: {reason}"))
            .or_insert(0) += count;
    }
    let mut next = Vec::new();
    for market in scan.listed {
        soak.discovered.insert(market.condition_id.clone());
        if let Some(existing) = soak
            .universe
            .iter()
            .find(|row| row.condition_id == market.condition_id)
        {
            let mut kept = existing.clone();
            kept.title = market.title;
            kept.tags = market.tags;
            kept.end_ts = market.end_ts;
            kept.closed = market.closed;
            next.push(kept);
        } else {
            next.push(market);
        }
    }
    for market in &soak.universe {
        let open = soak.engine.markets.contains_key(&market.condition_id)
            || soak
                .engine
                .orders
                .iter()
                .any(|order| order.live() && order.condition_id == market.condition_id);
        if open
            && !next
                .iter()
                .any(|row| row.condition_id == market.condition_id)
        {
            next.push(market.clone());
        }
    }
    soak.universe = next;
    Ok(())
}

async fn tick(client: &PublicClient, soak: &mut Soak) -> Option<String> {
    if soak.universe.is_empty() {
        soak.stats.empty_universe_ticks += 1;
        return None;
    }
    let now = Utc::now().timestamp();
    let collected = collect_snaps(
        client,
        "https://data-api.polymarket.com",
        &soak.universe,
        now,
        &soak.engine.last_yes_mid,
    )
    .await;
    soak.stats.books_ok += collected.snaps.len() as u64;
    soak.stats.books_miss += collected.misses.len() as u64;
    for miss in &collected.misses {
        soak.stats.data_errors += 1;
        *soak
            .stats
            .book_errors
            .entry(miss.error.clone())
            .or_insert(0) += 1;
    }
    for timing in &collected.timings {
        soak.stats.book_ms_max = soak.stats.book_ms_max.max(timing.book_ms);
        soak.stats.trade_ms_max = soak.stats.trade_ms_max.max(timing.trade_ms);
        soak.stats.trades_in += timing.trades as u64;
        if let Some(err) = &timing.trade_error {
            soak.stats.data_errors += 1;
            *soak.stats.trade_errors.entry(err.clone()).or_insert(0) += 1;
        }
    }
    if collected.snaps.is_empty() {
        soak.stats.no_book_ticks += 1;
        return None;
    }
    let before_fills: BTreeSet<String> = soak
        .engine
        .fills
        .iter()
        .map(|fill| fill.id.clone())
        .collect();
    let before_merges: BTreeSet<String> = soak
        .engine
        .merges
        .iter()
        .map(|merge| merge.id.clone())
        .collect();
    let capital_before = soak.engine.capital.clone();
    count_prints(soak, &collected.snaps);
    for snap in &collected.snaps {
        match screen_market(snap, &soak.config, now) {
            Ok(()) => {
                soak.stats.tradeable_passes += 1;
                soak.tradeable.insert(snap.condition_id.clone());
            }
            Err(reason) => {
                *soak.stats.skipped.entry(reason).or_insert(0) += 1;
            }
        }
    }
    let report = step(
        &mut soak.engine,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: &soak.config,
            snaps: &collected.snaps,
        },
    );
    soak.stats.orders_placed += report.placed.len() as u64;
    soak.stats.orders_cancelled += report.cancelled.len() as u64;
    for note in &report.notes {
        let key = bucket(note);
        if key.contains("rejected fill") {
            soak.stats.fills_rejected += 1;
        }
        *soak.stats.notes.entry(key).or_insert(0) += 1;
    }
    for fill in &soak.engine.fills {
        if before_fills.contains(&fill.id) {
            continue;
        }
        match fill.quality {
            FillQuality::ConfirmedThrough | FillQuality::BookWalk => {
                soak.stats.fills_confirmed += 1
            }
            FillQuality::EstimatedQueue
            | FillQuality::EstimatedUnknownSide
            | FillQuality::EstimatedUnknownQueue => soak.stats.fills_estimated += 1,
        }
        let order = soak
            .engine
            .orders
            .iter()
            .find(|order| order.id == fill.order_id);
        if order.is_some_and(|order| fill.ts < order.placed_ts) {
            return Some(format!("fill {} is older than its order", fill.id));
        }
        if fill.quality != FillQuality::ConfirmedThrough {
            return Some(format!(
                "conservative mode produced {}",
                quality_name(fill.quality)
            ));
        }
        if !confirmed_by_sell(&collected.snaps, fill, order) {
            return Some(format!(
                "fill {} has no post-order taker sell through the bid",
                fill.id
            ));
        }
    }
    for merge in &soak.engine.merges {
        if !before_merges.contains(&merge.id) {
            soak.stats.merges += 1;
        }
    }
    soak.stats.paired_left = soak
        .engine
        .markets
        .values()
        .filter(|market| market.paired() > Decimal::ZERO)
        .count() as u64;
    if !soak.engine.capital.identity_ok() {
        return Some(format!(
            "identity broken bankroll {} realized {} available {} reserved {} invested {}",
            soak.engine.capital.bankroll,
            soak.engine.capital.realized,
            soak.engine.capital.available,
            soak.engine.capital.reserved,
            soak.engine.capital.invested
        ));
    }
    if collected.misses.len() == soak.universe.len() {
        let same = soak.engine.capital == capital_before;
        if !same {
            return Some("capital changed on a tick with no books".into());
        }
    }
    None
}

fn count_prints(soak: &mut Soak, snaps: &[MarketSnap]) {
    for snap in snaps {
        for print in &snap.trades {
            if !soak.seen_prints.insert(print.id.clone()) {
                soak.stats.duplicate_prints += 1;
            }
            match print.aggressor {
                Aggressor::Buy => soak.stats.buy_prints += 1,
                Aggressor::Sell => soak.stats.sell_prints += 1,
                Aggressor::Unknown => soak.stats.unknown_prints += 1,
            }
            let older = soak.engine.orders.iter().any(|order| {
                order.live()
                    && order.condition_id == snap.condition_id
                    && order.leg == print.leg
                    && print.ts < order.placed_ts
            });
            if older {
                soak.stats.prints_before_order += 1;
            }
        }
    }
}

fn confirmed_by_sell(
    snaps: &[MarketSnap],
    fill: &FillRecord,
    order: Option<&RestingOrder>,
) -> bool {
    let Some(order) = order else { return false };
    snaps
        .iter()
        .filter(|snap| snap.condition_id == fill.condition_id)
        .any(|snap| {
            snap.trades.iter().any(|print| {
                print.leg == fill.leg
                    && print.price == fill.price
                    && print.ts == fill.ts
                    && print.aggressor == Aggressor::Sell
                    && print.price < order.limit
                    && print.ts >= order.placed_ts
            })
        })
}

fn bucket(note: &str) -> String {
    let rest = note.split_once(' ').map(|(_, rest)| rest).unwrap_or(note);
    if rest.contains("rejected fill") {
        return "rejected fill: actual purchase breaks the pair limit".into();
    }
    if rest.contains("ignored print") {
        return "ignored print: aggressor side is missing".into();
    }
    if rest.contains("second leg not placed") && rest.contains("ask") {
        return "second leg not placed: ask breaks the pair limit".into();
    }
    if rest.contains("second leg") && rest.contains("pair limit") {
        return "second leg limit breaks the pair limit".into();
    }
    rest.to_string()
}

fn quality_name(quality: FillQuality) -> &'static str {
    match quality {
        FillQuality::ConfirmedThrough => "confirmed_through",
        FillQuality::EstimatedQueue => "estimated_queue",
        FillQuality::EstimatedUnknownSide => "estimated_unknown_side",
        FillQuality::EstimatedUnknownQueue => "estimated_unknown_queue",
        FillQuality::BookWalk => "book_walk",
    }
}

fn roll_hour(dir: &Path, soak: &mut Soak) {
    let hour = (Utc::now().timestamp() - soak.started_unix) / 3600;
    if hour <= soak.last_hour && soak.stats.ticks > 1 {
        return;
    }
    if soak.stats.ticks == 1 || hour > soak.last_hour {
        append_jsonl(&dir.join("hours.jsonl"), &hour_row(soak, hour));
        soak.last_hour = hour;
    }
}

fn hour_row(soak: &Soak, hour: i64) -> serde_json::Value {
    json!({
        "hour": hour,
        "at": Utc::now().to_rfc3339(),
        "ticks": soak.stats.ticks,
        "books_ok": soak.stats.books_ok,
        "books_miss": soak.stats.books_miss,
        "trades_in": soak.stats.trades_in,
        "discovered": soak.discovered.len(),
        "tradeable_ever": soak.tradeable.len(),
        "universe": soak.universe.len(),
        "orders_placed": soak.stats.orders_placed,
        "fills_confirmed": soak.stats.fills_confirmed,
        "fills_estimated": soak.stats.fills_estimated,
        "fills_rejected": soak.stats.fills_rejected,
        "merges": soak.stats.merges,
        "duplicate_prints": soak.stats.duplicate_prints,
        "data_errors": soak.stats.data_errors,
        "tick_ms_max": soak.stats.tick_ms_max,
        "capital": capital_json(&soak.engine),
        "identity": soak.engine.capital.identity_ok(),
        "top_skips": top_map(&soak.stats.skipped, 8),
    })
}

fn finish(dir: &Path, soak: &mut Soak, status: &str) -> i32 {
    release_orders(&mut soak.engine);
    soak.engine.note_equity();
    if !soak.engine.capital.identity_ok() {
        soak.status = "halted".into();
        soak.halt_reason = Some("identity broken while releasing paper orders".into());
        let _ = save(dir, soak);
        return 2;
    }
    soak.status = status.into();
    let _ = save(dir, soak);
    let report = json!({
        "status": soak.status,
        "started_unix": soak.started_unix,
        "ended_unix": Utc::now().timestamp(),
        "restarts": soak.restarts,
        "discovered": soak.discovered.len(),
        "tradeable_ever": soak.tradeable.len(),
        "stats": soak.stats,
        "capital": capital_json(&soak.engine),
        "fills": soak.engine.fills,
        "merges": soak.engine.merges,
        "inventory": soak.engine.markets,
    });
    let _ = fs::write(
        dir.join("report.json"),
        serde_json::to_vec_pretty(&report).unwrap_or_default(),
    );
    append_event(dir, json!({"event": "finished", "status": status}));
    eprintln!("gdsm soak finished status={status}");
    0
}

fn capital_json(engine: &EngineState) -> serde_json::Value {
    json!({
        "bankroll": engine.capital.bankroll,
        "realized": engine.capital.realized,
        "available": engine.capital.available,
        "reserved": engine.capital.reserved,
        "invested": engine.capital.invested,
        "identity": engine.capital.identity_ok(),
        "yes_shares": engine.markets.values().map(|m| m.yes_shares).sum::<Decimal>(),
        "no_shares": engine.markets.values().map(|m| m.no_shares).sum::<Decimal>(),
        "paired_shares": engine.markets.values().map(|m| m.paired()).sum::<Decimal>(),
    })
}

fn top_map(map: &BTreeMap<String, u64>, limit: usize) -> Vec<serde_json::Value> {
    let mut rows: Vec<_> = map.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1));
    rows.into_iter()
        .take(limit)
        .map(|(k, v)| json!({"reason": k, "count": v}))
        .collect()
}

fn load(dir: &Path) -> Option<Soak> {
    let raw = fs::read(dir.join("state.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn save(dir: &Path, soak: &Soak) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(soak).map_err(|e| e.to_string())?;
    let tmp = dir.join("state.json.tmp");
    let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join("state.json")).map_err(|e| e.to_string())
}

fn write_latest(dir: &Path, soak: &Soak, tick_ms: u128) {
    let body = json!({
        "status": soak.status,
        "pid": std::process::id(),
        "tick_ms": tick_ms,
        "ticks": soak.stats.ticks,
        "universe": soak.universe.len(),
        "discovered": soak.discovered.len(),
        "tradeable_ever": soak.tradeable.len(),
        "orders_placed": soak.stats.orders_placed,
        "fills_confirmed": soak.stats.fills_confirmed,
        "fills_estimated": soak.stats.fills_estimated,
        "merges": soak.stats.merges,
        "identity": soak.engine.capital.identity_ok(),
        "deadline_unix": soak.deadline_unix,
        "updated_unix": unix_now(),
        "capital": capital_json(&soak.engine),
        "top_skips": top_map(&soak.stats.skipped, 5),
    });
    let _ = fs::write(
        dir.join("latest.json"),
        serde_json::to_vec_pretty(&body).unwrap_or_default(),
    );
}

fn append_event(dir: &Path, value: serde_json::Value) {
    let mut row = value;
    if let Some(map) = row.as_object_mut() {
        map.insert("at".into(), json!(Utc::now().to_rfc3339()));
    }
    append_jsonl(&dir.join("events.jsonl"), &row);
}

fn append_jsonl(path: &Path, value: &serde_json::Value) {
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{value}");
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dec(s: &str) -> Decimal {
    s.parse().unwrap_or_else(|_| panic!("decimal {s}"))
}
