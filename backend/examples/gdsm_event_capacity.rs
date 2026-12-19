// Local PAPER-only acceptance probe with a private Postgres socket and a scripted venue.
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    routing::get,
    Json, Router,
};
use chrono::Utc;
use pommarket::{gdsm::*, polymarket::http::PublicClient, worker_lease};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool,
};
use std::str::FromStr;
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Default)]
struct Mock {
    eligible: Mutex<BTreeMap<String, Instant>>,
    trade_ts: Mutex<BTreeMap<String, i64>>,
    trace_trade_rounds: Mutex<HashMap<String, i64>>,
    fixed_trade_ts: Option<i64>,
    partials: bool,
    soak: bool,
    safety: bool,
    admission: bool,
    admission_auto: bool,
    gamma_events: Vec<Value>,
    trace: Option<Arc<TracePlayback>>,
    safety_events: Mutex<BTreeMap<String, Instant>>,
    subscribed_tokens: Mutex<std::collections::BTreeSet<String>>,
    // 0 lists every Gamma fixture; otherwise only the first `gamma_limit`.
    gamma_limit: std::sync::atomic::AtomicUsize,
    // Scripted prints per market: (serve from this unix second, tape row).
    extra_prints: Mutex<BTreeMap<String, Vec<(i64, Value)>>>,
    // One-shot WS frames: (token that must be subscribed, frame, market key).
    inject: Mutex<Vec<(String, Value, String)>>,
    quiet_tape: bool,
}

fn print_row(market: &str, leg: &str, ts: i64, size: u32, tag: &str) -> Value {
    json!({"condition_id":market,"token_id":format!("{market}-{leg}"),"side":"SELL",
        "price":0.30,"size":size,"timestamp":ts,
        "transaction_hash":format!("{tag}-{market}-{leg}-{ts}")})
}

#[derive(Clone, serde::Deserialize)]
struct TraceEvent {
    at_us: i64,
    event_type: String,
    market: u32,
    token: u8,
    #[serde(default)]
    outcome: Option<String>,
}

struct TracePlayback {
    events: Vec<TraceEvent>,
    source_markets: usize,
    source_duration_us: i64,
    multiplier: f64,
    ready: AtomicBool,
    started: Mutex<Option<Instant>>,
    dispatched: Mutex<BTreeMap<String, u64>>,
}

struct BenchFixture {
    id: Uuid,
    email: String,
    password: String,
}

struct JointReplay {
    client: reqwest::Client,
    base: String,
    bearer: String,
    email: String,
    password: String,
    last_auth_refresh: Instant,
    strategy_id: Uuid,
    replay_id: Uuid,
    started: Instant,
    replay_finished_s: Option<f64>,
    replay_running: bool,
    replay_events: u64,
    replay_error: Option<String>,
    api_gdsm_ms: Vec<f64>,
    api_orders_ms: Vec<f64>,
    api_successes: u64,
}

async fn json_request(request: reqwest::RequestBuilder) -> Result<(Value, f64), String> {
    let started = Instant::now();
    let response = request
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    let value = response
        .json::<Value>()
        .await
        .map_err(|error| error.to_string())?;
    Ok((value, started.elapsed().as_secs_f64() * 1000.0))
}

async fn profile_api_memory(base: &str, pid: u32, fixture: &BenchFixture) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let (login, _) = json_request(client.post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"email":fixture.email,"password":fixture.password}))).await?;
    let bearer = login["access_token"].as_str().ok_or("missing access token")?;
    let sample = || -> Result<[u64; 2], String> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .map_err(|err| err.to_string())?;
        let bytes = |key| status.lines().find_map(|line| {
            line.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()
        }).map(|kib| kib * 1024).ok_or_else(|| format!("missing API process metric {key}"));
        Ok([bytes("VmRSS:")?, bytes("RssAnon:")?])
    };
    for (route, suffix) in [("detail", "?live=true"), ("orders", "/orders?limit=100&offset=0"), ("selection", "/selection")] {
        let baseline = sample()?;
        let mut peak = baseline;
        let mut total_bytes = 0usize;
        let mut timings = Vec::new();
        for _ in 0..30 {
            let started = Instant::now();
            let request = async {
                client.get(format!("{base}/api/v1/gdsm/{}{suffix}", fixture.id))
                    .bearer_auth(bearer).send().await?.error_for_status()?.bytes().await
            };
            tokio::pin!(request);
            let mut clock = tokio::time::interval(Duration::from_millis(5));
            loop {
                tokio::select! {
                    response = &mut request => {
                        total_bytes += response.map_err(|error| error.to_string())?.len();
                        break;
                    }
                    _ = clock.tick() => {
                        for (max, reading) in peak.iter_mut().zip(sample()?) {
                            *max = (*max).max(reading);
                        }
                    }
                }
            }
            timings.push(started.elapsed().as_secs_f64() * 1000.0);
            for (max, reading) in peak.iter_mut().zip(sample()?) {
                *max = (*max).max(reading);
            }
        }
        println!("{}", json!({
            "route": route, "requests": 30, "total_response_bytes": total_bytes,
            "p50_p95_p99_ms": pcts(timings), "baseline_rss_anon_bytes": baseline,
            "peak_rss_anon_bytes": peak, "after_rss_anon_bytes": sample()?,
        }));
    }
    Ok(())
}

async fn begin_joint_replay(
    base: String,
    fixture: &BenchFixture,
    universe_path: &str,
) -> Result<JointReplay, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?;
    let (login, _) = json_request(
        client
            .post(format!("{base}/api/v1/auth/login"))
            .json(&json!({"email":fixture.email,"password":fixture.password})),
    )
    .await?;
    let bearer = login["access_token"]
        .as_str()
        .ok_or("API login response did not contain an access token")?
        .to_owned();
    let headers = || reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer}"));

    let (listed, _) = json_request(
        client
            .get(format!(
                "{base}/api/v1/historical-replay/datasets?limit=1000"
            ))
            .header(
                reqwest::header::AUTHORIZATION,
                headers().map_err(|e| e.to_string())?,
            ),
    )
    .await?;
    let universe: Vec<Value> =
        serde_json::from_slice(&std::fs::read(universe_path).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
    let market_by_id = universe
        .into_iter()
        .filter_map(|market| {
            let condition = market["condition_id"].as_str()?.to_owned();
            Some((condition, market))
        })
        .collect::<BTreeMap<_, _>>();
    let mut candidates = listed["markets"]
        .as_array()
        .ok_or("Replay dataset response has no markets array")?
        .iter()
        .filter(|entry| {
            entry["l2_ready"] == true
                && entry["manifest_ok"] == true
                && entry["gaps"].as_u64() == Some(0)
                && entry["events"].as_u64().unwrap_or(0) >= 10
        })
        .filter_map(|entry| {
            let condition = entry["condition_id"].as_str()?;
            let market = market_by_id.get(condition)?;
            let tokens = entry["tokens"].as_object()?;
            let yes = market["yes_token"].as_str()?;
            let no = market["no_token"].as_str()?;
            (tokens.contains_key(yes) && tokens.contains_key(no)).then(|| {
                (
                    entry["events"].as_u64().unwrap_or(0),
                    entry.clone(),
                    market.clone(),
                )
            })
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|row| std::cmp::Reverse(row.0));
    if candidates.is_empty() {
        return Err(
            "No l2_ready, sealed Capture V2 market overlaps the local Replay fixture universe"
                .into(),
        );
    }

    let candidates = candidates.into_iter().take(20).map(|(_, catalog, market)| {
        let lo = catalog["min_ts_ms"].as_i64().ok_or("dataset market has no min_ts_ms")?;
        let hi = catalog["max_ts_ms"].as_i64().ok_or("dataset market has no max_ts_ms")?;
        let candidate = json!({"condition_id":market["condition_id"],
            "yes_token":market["yes_token"],"no_token":market["no_token"],
            "title":market["title"],"end_ts":market["end_ts"]});
        Ok((lo, hi, candidate))
    }).collect::<Result<Vec<_>, &str>>()?;
    let check = |markets: &[Value], from_ms, to_ms| {
        let request = client.post(format!("{base}/api/v1/historical-replay/preflight"))
            .bearer_auth(&bearer)
            .json(&json!({"markets":markets,"sources":[],"from_ms":from_ms,"to_ms":to_ms}));
        async move { json_request(request).await.map(|(response, _)| response["ready"] == true) }
    };
    let mut min_ms = candidates.iter().map(|(lo, _, _)| *lo).min().unwrap();
    let mut max_ms = candidates.iter().map(|(_, hi, _)| *hi).max().unwrap();
    let mut selected: Vec<_> = candidates.iter().map(|(_, _, market)| market.clone()).collect();
    let mut ready = check(&selected, min_ms, max_ms).await?;
    // Usually all catalog-ready candidates pass. If any candidate does not, retain
    // the same validated prefix selection as the original one-by-one probe.
    if !ready {
        selected.clear();
        min_ms = i64::MAX;
        max_ms = i64::MIN;
        for (lo, hi, market) in candidates {
            selected.push(market);
            if check(&selected, min_ms.min(lo), max_ms.max(hi)).await? {
                min_ms = min_ms.min(lo);
                max_ms = max_ms.max(hi);
                ready = true;
            } else {
                selected.pop();
            }
        }
    }
    if !ready || selected.is_empty() {
        return Err(
            "Capture V2 market candidates did not pass the real Replay API preflight".into(),
        );
    }
    let launch = json!({"capital":"10000","sim_mode":"conservative",
        "quote_mode":"sequential","markets":selected,"sources":[],
        "from_ms":min_ms,"to_ms":max_ms,"playback_speed":"max",
        "replay_integrity_mode":"gap_aware","batch_steps":120});
    let (queued, _) = json_request(
        client
            .post(format!("{base}/api/v1/historical-replay/launch"))
            .header(
                reqwest::header::AUTHORIZATION,
                headers().map_err(|e| e.to_string())?,
            )
            .json(&launch),
    )
    .await?;
    let replay_id = Uuid::parse_str(
        queued["id"]
            .as_str()
            .ok_or("Replay launch response has no id")?,
    )
    .map_err(|error| error.to_string())?;
    eprintln!(
        "joint Capture V2 replay queued: markets={} status={}",
        selected.len(),
        queued["status"].as_str().unwrap_or("unknown")
    );
    Ok(JointReplay {
        client,
        base,
        bearer,
        email: fixture.email.clone(),
        password: fixture.password.clone(),
        last_auth_refresh: Instant::now(),
        strategy_id: fixture.id,
        replay_id,
        started: Instant::now(),
        replay_finished_s: None,
        replay_running: false,
        replay_events: 0,
        replay_error: None,
        api_gdsm_ms: Vec::new(),
        api_orders_ms: Vec::new(),
        api_successes: 0,
    })
}

async fn joint_api_tick(joint: &mut JointReplay) -> Result<(), String> {
    if joint.last_auth_refresh.elapsed() >= Duration::from_secs(300) {
        let (login, _) = json_request(
            joint
                .client
                .post(format!("{}/api/v1/auth/login", joint.base))
                .json(&json!({"email":joint.email,"password":joint.password})),
        )
        .await?;
        joint.bearer = login["access_token"]
            .as_str()
            .ok_or("API login response did not contain an access token")?
            .to_owned();
        joint.last_auth_refresh = Instant::now();
    }
    let bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", joint.bearer))
        .map_err(|error| error.to_string())?;
    let (value, elapsed) = json_request(
        joint
            .client
            .get(format!(
                "{}/api/v1/gdsm/{}?live=true",
                joint.base, joint.strategy_id
            ))
            .header(reqwest::header::AUTHORIZATION, bearer.clone()),
    )
    .await?;
    if value.is_null() {
        return Err("GDSM live API returned null".into());
    }
    joint.api_gdsm_ms.push(elapsed);
    let (orders, elapsed) = json_request(
        joint
            .client
            .get(format!(
                "{}/api/v1/gdsm/{}/orders?limit=100&offset=0",
                joint.base, joint.strategy_id
            ))
            .header(reqwest::header::AUTHORIZATION, bearer.clone()),
    )
    .await?;
    if orders["orders"].as_array().is_none() {
        return Err("GDSM orders API response has no rows".into());
    }
    joint.api_orders_ms.push(elapsed);
    let (status, _) = json_request(
        joint
            .client
            .get(format!(
                "{}/api/v1/historical-replay/{}/status",
                joint.base, joint.replay_id
            ))
            .header(reqwest::header::AUTHORIZATION, bearer),
    )
    .await?;
    joint.replay_events = status["progress"]["events_processed"]
        .as_u64()
        .unwrap_or(joint.replay_events);
    match status["status"].as_str().unwrap_or("") {
        "running" => joint.replay_running = true,
        "completed" => {
            joint
                .replay_finished_s
                .get_or_insert(joint.started.elapsed().as_secs_f64());
        }
        "failed" | "cancelled" | "stopped" => {
            joint.replay_error = Some(
                status["error"]
                    .as_str()
                    .unwrap_or("Replay did not complete")
                    .to_owned(),
            );
        }
        _ => {}
    }
    joint.api_successes += 1;
    Ok(())
}

fn load_capture_trace(path: &str, markets: usize, multiplier: f64) -> Arc<TracePlayback> {
    let input = BufReader::new(File::open(path).expect("open normalized Capture V2 trace"));
    let mut lines = input.lines();
    let header: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(header["kind"], "gdsm_capture_v2_trace");
    assert_eq!(header["schema_version"], 2);
    let source_markets = header["market_count"].as_u64().unwrap() as usize;
    assert!(source_markets > 0 && markets > 0);
    let source_duration_us = header["duration_us"].as_i64().unwrap();
    let mut source = Vec::<TraceEvent>::new();
    for line in lines {
        let event = serde_json::from_str::<TraceEvent>(&line.unwrap()).unwrap();
        source.push(event);
    }
    assert!(
        !source.is_empty(),
        "Capture V2 trace contains no event rows"
    );
    let mut events = Vec::with_capacity(source.len() * markets.div_ceil(source_markets));
    for event in source {
        if event.event_type == "gap" {
            events.push(event);
            continue;
        }
        let source_market = event.market as usize;
        if source_markets <= markets {
            for target_market in (source_market..markets).step_by(source_markets) {
                events.push(TraceEvent {
                    at_us: event.at_us,
                    event_type: event.event_type.clone(),
                    market: target_market as u32,
                    token: event.token,
                    outcome: event.outcome.clone(),
                });
            }
        } else {
            let target_market = source_market * markets / source_markets;
            let representative_source = (target_market * source_markets + markets - 1) / markets;
            if source_market == representative_source {
                events.push(TraceEvent {
                    at_us: event.at_us,
                    event_type: event.event_type,
                    market: target_market as u32,
                    token: event.token,
                    outcome: event.outcome,
                });
            }
        }
    }
    events.sort_by_key(|event| event.at_us);
    Arc::new(TracePlayback {
        events,
        source_markets,
        source_duration_us,
        multiplier,
        ready: AtomicBool::new(std::env::var_os("GDSM_JOINT_READY_FILE").is_none()),
        started: Mutex::new(None),
        dispatched: Mutex::new(BTreeMap::new()),
    })
}

fn book(token: &str) -> Value {
    let (bid, ask) = if token.ends_with("-yes") {
        ("0.40", "0.43")
    } else {
        ("0.52", "0.55")
    };
    json!({"event_type":"book","asset_id":token,"market":token.trim_end_matches("-yes").trim_end_matches("-no"),
        "timestamp":Utc::now().timestamp_millis().to_string(),"tick_size":"0.01","min_order_size":"5",
        "bids":[{"price":bid,"size":"1000"}],"asks":[{"price":ask,"size":"1000"}]})
}

async fn websocket(mut ws: WebSocket, mock: Arc<Mock>) {
    let connected_at = Instant::now();
    let mut active = Vec::<String>::new();
    let mut trace_cursor = 0usize;
    let mut trace_cursor_initialized = false;
    let mut gap_sent = false;
    let mut last_baseline = Instant::now() - Duration::from_secs(1);
    let mut fresh = tokio::time::interval(if mock.trace.is_some() {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(1500)
    });
    loop {
        tokio::select! {
            frame = ws.recv() => {
                let Some(Ok(Message::Text(text))) = frame else {return};
                if text.as_str() == "PING" {
                    if ws.send(Message::Text("PONG".into())).await.is_err() {return;}
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(text.as_str()) else {continue;};
                let Some(ids) = msg["assets_ids"].as_array() else {continue};
                for id in ids.iter().filter_map(Value::as_str) {
                    if msg["operation"] == "unsubscribe" { active.retain(|token| token != id); }
                    else if !active.iter().any(|token| token == id) {
                        active.push(id.into());
                        mock.subscribed_tokens.lock().unwrap().insert(id.into());
                        if !gap_sent && ws.send(Message::Text(book(id).to_string().into())).await.is_err() {return;}
                    }
                }
            }
            _ = fresh.tick() => {
                if let Some(trace) = &mock.trace {
                    if active.is_empty() {
                        continue;
                    }
                    if !trace.ready.load(Ordering::Acquire) {
                        if last_baseline.elapsed() >= Duration::from_secs(1) {
                            let batch: Vec<_> = active.iter().map(|id| book(id)).collect();
                            if ws.send(Message::Text(json!(batch).to_string().into())).await.is_err() {
                                return;
                            }
                            last_baseline = Instant::now();
                        }
                        continue;
                    }
                    let origin = {
                        let mut started = trace.started.lock().unwrap();
                        *started.get_or_insert_with(Instant::now)
                    };
                    let elapsed_us = (origin.elapsed().as_secs_f64() * 1_000_000.0
                        * trace.multiplier) as i64;
                    if !trace_cursor_initialized {
                        trace_cursor = trace.events.partition_point(|event| event.at_us < elapsed_us);
                        trace_cursor_initialized = true;
                    }
                    let mut batch = Vec::new();
                    while trace_cursor < trace.events.len()
                        && trace.events[trace_cursor].at_us <= elapsed_us
                    {
                        let event = &trace.events[trace_cursor];
                        trace_cursor += 1;
                        if event.event_type == "gap" {
                            let _ = ws.send(Message::Close(None)).await;
                            return;
                        }
                        let outcome = event.outcome.as_deref().unwrap_or("");
                        let token = format!("event-bench-{:04}-{}", event.market,
                            if outcome.eq_ignore_ascii_case("no") || (outcome.is_empty() && event.token != 0) { "no" } else { "yes" });
                        if !active.iter().any(|subscribed| subscribed == &token) {
                            continue;
                        }
                        let market = format!("event-bench-{:04}", event.market);
                        let timestamp = Utc::now().timestamp_millis().to_string();
                        let payload = match event.event_type.as_str() {
                            "book" => Some(book(&token)),
                            "price_change" => {
                                let (price, side) = if event.token == 0 { ("0.40", "BUY") } else { ("0.52", "BUY") };
                                Some(json!({"event_type":"price_change","market":market,
                                    "timestamp":timestamp,"price_changes":[{"asset_id":token,
                                    "price":price,"size":"1000","side":side}]}))
                            }
                            "best_bid_ask" => {
                                let (bid, ask) = if event.token == 0 { ("0.40", "0.43") } else { ("0.52", "0.55") };
                                Some(json!({"event_type":"best_bid_ask","market":market,
                                    "asset_id":token,"timestamp":timestamp,"best_bid":bid,"best_ask":ask}))
                            }
                            "last_trade_price" | "trade" => {
                                let price = if event.token == 0 { "0.40" } else { "0.52" };
                                Some(json!({"event_type":"last_trade_price","market":market,
                                    "asset_id":token,"timestamp":timestamp,"price":price,
                                    "size":"100","side":"SELL"}))
                            }
                            _ => None,
                        };
                        if let Some(payload) = payload {
                            *trace.dispatched.lock().unwrap().entry(event.event_type.clone()).or_default() += 1;
                            batch.push(payload);
                        }
                    }
                    if !batch.is_empty()
                        && ws.send(Message::Text(json!(batch).to_string().into())).await.is_err()
                    {
                        return;
                    }
                    continue;
                }
                if mock.soak && connected_at.elapsed() >= Duration::from_secs(43) {
                    let _ = ws.send(Message::Close(None)).await;
                    return;
                }
                if active.is_empty() || gap_sent { continue; }
                let scripted: Vec<(Value, String)> = {
                    let mut inject = mock.inject.lock().unwrap();
                    let mut due = Vec::new();
                    inject.retain(|(token, frame, market)| {
                        let subscribed = active.iter().any(|id| id == token);
                        if subscribed { due.push((frame.clone(), market.clone())); }
                        !subscribed
                    });
                    due
                };
                if !scripted.is_empty() {
                    for (frame, market) in scripted {
                        mock.safety_events.lock().unwrap().insert(market, Instant::now());
                        if ws.send(Message::Text(frame.to_string().into())).await.is_err() { return; }
                    }
                    // Leave the scripted frame in force until the next refresh.
                    continue;
                }
                if mock.safety && connected_at.elapsed() >= Duration::from_secs(3) {
                    let now = Instant::now();
                    let mut batch = Vec::new();
                    {
                        let mut observations = mock.safety_events.lock().unwrap();
                        for token in active.iter().filter(|token| token.ends_with("-yes")) {
                            let market = token.trim_end_matches("-yes");
                            observations.entry(market.to_string()).or_insert(now);
                            batch.push(json!({"event_type":"price_change", "market":market,
                                "timestamp":Utc::now().timestamp_millis().to_string(),
                                "price_changes":[{"asset_id":token,"price":"0.40","size":"20","side":"INVALID"}]}));
                        }
                    }
                    gap_sent = true;
                    if ws.send(Message::Text(json!(batch).to_string().into())).await.is_err() { return; }
                    continue;
                }
                let batch: Vec<_> = active.iter().map(|id| book(id)).collect();
                if ws.send(Message::Text(json!(batch).to_string().into())).await.is_err() {return;}
            }
        }
    }
}

async fn tape(
    State(mock): State<Arc<Mock>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    let market = &q["conditionId"];
    let extras: Vec<Value> = {
        let now = Utc::now().timestamp();
        mock.extra_prints.lock().unwrap().get(market).map_or_else(Vec::new, |rows| {
            rows.iter().filter(|(at, _)| *at <= now).map(|(_, row)| row.clone()).collect()
        })
    };
    if mock.admission_auto {
        let now = Utc::now().timestamp();
        let mut data = (0..28)
            .map(|index| {
                let leg = if index % 2 == 0 { "yes" } else { "no" };
                json!({"condition_id":market,"token_id":format!("{market}-{leg}"),
                    "side":"SELL","price":if leg == "yes" {0.40} else {0.52},
                    "size":100,"timestamp":now - ((28-index) as i64 * 21_600),
                    "transaction_hash":format!("auto-admission-{market}-{index}")})
            })
            .collect::<Vec<_>>();
        data.extend(extras);
        return Json(json!({"data":data}));
    }
    if let Some(trace) = &mock.trace {
        let now = Utc::now().timestamp();
        mock.eligible.lock().unwrap().entry(market.to_owned()).or_insert_with(Instant::now);
        if trace.source_duration_us >= 1_800_000_000 {
            // Keep the seeded obligation alive across the full soak. Even
            // uninterrupted fills at each slot consume less than the 1,000
            // seeded shares. Polling the same slot returns the same print.
            let slot = now.div_euclid(30);
            let data = [slot, slot - 1].map(|slot| json!({
                "condition_id": market, "token_id": format!("{market}-no"),
                "side": "SELL", "price": "0.30", "size": "10", "timestamp": slot * 30,
                "transaction_hash": format!("soak-print-{market}-{slot}"),
            }));
            return Json(json!({"data": data}));
        }
        let round = {
            let mut rounds = mock.trace_trade_rounds.lock().unwrap();
            let value = rounds.entry(market.clone()).or_default();
            *value += 1;
            *value
        };
        let leg = if round % 2 == 0 { "yes" } else { "no" };
        // These synthetic prints pass through either resting limit, so the
        // fill probe does not first need to drain the displayed queue.
        let price = 0.30;
        return Json(
            json!({"data":[{"condition_id":market,"token_id":format!("{market}-{leg}"),
            "side":"SELL","price":price,"size":100,"timestamp":now-1,
            "transaction_hash":format!("capture-trace-{market}-{round}")}]}),
        );
    }
    if mock.safety || mock.admission || mock.quiet_tape {
        return Json(json!({"data":extras}));
    }
    mock.eligible
        .lock()
        .unwrap()
        .entry(market.to_string())
        .or_insert_with(Instant::now);
    let now = Utc::now().timestamp();
    let ts = *mock
        .trade_ts
        .lock()
        .unwrap()
        .entry(market.clone())
        .or_insert_with(|| mock.fixed_trade_ts.unwrap_or(now - 1));
    let size = if mock.partials { 7 } else { 100 };
    let latest_round = if mock.soak { (now - ts).max(0) / 24 } else { 0 };
    let mut data = ((latest_round - 4).max(0)..=latest_round)
        .map(|round| {
            let leg = if round % 2 == 0 { "yes" } else { "no" };
            json!({"condition_id":market, "token_id":format!("{market}-{leg}"), "side":"SELL",
            "price":0.30, "size":size, "timestamp":ts + 24*round,
            "transaction_hash":format!("confirmed-{market}-{round}")})
        })
        .collect::<Vec<_>>();
    data.extend(extras);
    Json(json!({"data":data}))
}

async fn book_rest(
    State(mock): State<Arc<Mock>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    if mock.safety {
        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Json(book(&q["token_id"])))
}

async fn books_batch(
    State(mock): State<Arc<Mock>>,
    Json(requests): Json<Vec<Value>>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    if mock.safety {
        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
    let rows = requests
        .iter()
        .filter_map(|request| request.get("token_id").and_then(Value::as_str))
        .map(|token| book(token))
        .collect::<Vec<_>>();
    Ok(Json(json!(rows)))
}

async fn gamma_events(
    State(mock): State<Arc<Mock>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = match mock.gamma_limit.load(Ordering::Acquire) {
        0 => usize::MAX,
        limit => limit,
    };
    let events = mock
        .gamma_events
        .iter()
        .take(limit)
        .skip(offset)
        .take(50)
        .cloned()
        .collect::<Vec<_>>();
    Json(json!(events))
}

fn gamma_fixtures(n: usize) -> Vec<Value> {
    let expiry = (Utc::now() + chrono::Duration::days(30)).to_rfc3339();
    (0..n)
        .map(|index| {
            let condition = format!("event-bench-{index:04}");
            json!({
                "id": format!("{index}"),
                "slug": format!("event-bench-{index:04}"),
                "title": format!("Fixture event {index}"),
                "tags": [{"slug":"geopolitics"}],
                "markets": [{
                    "conditionId": condition,
                    "question": format!("Will fixture event {index} happen?"),
                    "negRisk": false,
                    "closed": false,
                    "endDate": expiry,
                    "clobTokenIds": [format!("{condition}-yes"), format!("{condition}-no")],
                    "outcomes": ["Yes", "No"],
                    "liquidityNum": 10_000,
                    "volume24hr": 10_000,
                    "spread": 0.03,
                    "acceptingOrders": true,
                    "enableOrderBook": true
                }]
            })
        })
        .collect()
}

async fn fixture(
    pool: &PgPool, n: usize, admission: bool, admission_auto: bool, trace_profile: bool,
    paired_groups: bool,
) -> BenchFixture {
    let email = format!("bench-{}@example.invalid", Uuid::new_v4());
    let password = pommarket::security::random_token();
    let password_hash = pommarket::security::hash_password(&password).unwrap();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email,display_name,password_hash,role,status,email_verified_at)
        VALUES ($1,'Event benchmark',$2,'user','active',now()) RETURNING id",
    )
    .bind(&email)
    .bind(password_hash)
    .fetch_one(pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id,name,operating_mode,account_type,status)
        VALUES ($1,'Event benchmark','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 0;
    cfg.max_open_orders = (n * 2) as u32;
    cfg.max_deployed_usd = Decimal::from(n as u64 * 500);
    cfg.exposure_limits_pct = None;
    cfg.max_unpaired_total_usd = cfg.max_deployed_usd;
    // The entry valuation and exit settings of the strategy profile, for the cost of the
    // valuation itself; the capacity limits above stay those of the benchmark.
    let full_valuation = std::env::var("GDSM_BENCH_PROFILE").is_ok_and(|v| v == "1");
    if full_valuation {
        let profile = pommarket::gdsm::profiles::adaptive_maker_inventory_config(
            Decimal::from(10_000),
        );
        cfg.maker_quoting = profile.maker_quoting;
        cfg.hybrid_exit = profile.hybrid_exit;
    }
    let bankroll = Decimal::from(n as u64 * 1000);
    if admission {
        cfg = paper_strategy_defaults();
        cfg.max_concurrent_markets = 0;
        cfg.technical_max_markets = Some(n as u32);
        cfg.max_open_orders = (n * 2) as u32;
        cfg.max_deployed_usd = Decimal::from(n as u64 * 500);
        cfg.max_unpaired_per_market_usd = Decimal::from(500);
        cfg.max_unpaired_total_usd = cfg.max_deployed_usd;
        cfg.max_event_group_unpaired_usd = Decimal::from(500);
        if admission_auto {
            cfg.selection_scan_interval_secs = 60;
            cfg.selection_auto_max_adds_per_scan = 50;
            cfg.selection_max_candidates = 120;
        }
    }
    let strategy = create_strategy(
        pool,
        user,
        CreateGdsm {
            trading_account_id: account,
            name: "Event capacity benchmark".into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: bankroll,
            config: Some(cfg.clone()),
        },
    )
    .await
    .unwrap();
    if admission {
        set_status(pool, user, strategy, true).await.unwrap();
        return BenchFixture {
            id: strategy,
            email,
            password,
        };
    }
    let now = Utc::now().timestamp() - 5;
    let mut universe = vec![];
    let mut frames = vec![];
    for i in 0..n {
        let mut frame = fixtures::rich_snap(now);
        frame.condition_id = format!("event-bench-{i:04}");
        frame.event_group = if paired_groups {
            format!("event-group-{:04}", i / 2)
        } else {
            frame.condition_id.clone()
        };
        frame.yes_token = format!("{}-yes", frame.condition_id);
        frame.no_token = format!("{}-no", frame.condition_id);
        frame.trades.clear();
        universe.push(ListedMarket {
            condition_id: frame.condition_id.clone(),
            title: frame.title.clone(),
            yes_token: frame.yes_token.clone(),
            no_token: frame.no_token.clone(),
            event_group: frame.event_group.clone(),
            end_ts: frame.end_ts,
            tags: frame.tags.clone(),
            neg_risk: false,
            closed: false,
        });
        frames.push(frame);
    }
    let mut engine = EngineState::new(bankroll);
    if trace_profile && n > pommarket::gdsm::TARGET_SOFT_MARKETS {
        // Exercise the requested number of real routes above the initial soft
        // cap with existing PAPER inventory. The controller still owns new risk.
        let shares = Decimal::from(1_000);
        let cost = Decimal::from(300);
        for market in &universe {
            let mut inventory = pommarket::gdsm::Inventory::new(
                &market.condition_id, &market.event_group, &market.title,
            );
            inventory.yes_shares = shares;
            inventory.yes_cost = cost;
            inventory.unpaired_since = Some(now);
            inventory.first_fill_ts = Some(now);
            inventory.last_fill_ts = Some(now);
            engine.markets.insert(market.condition_id.clone(), inventory);
            engine.capital.available -= cost;
            engine.capital.invested += cost;
        }
        assert!(engine.capital.identity_ok());
    } else if !trace_profile {
        let report = step(
            &mut engine,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &frames,
            },
        );
        // Every market is quoted; a pair entry quotes both legs of one market.
        let quoted: std::collections::BTreeSet<_> = engine
            .orders
            .iter()
            .filter(|o| report.placed.contains(&o.id))
            .map(|o| o.condition_id.clone())
            .collect();
        if full_valuation {
            // The valuation may refuse a market; it never quotes one twice over.
            assert!(quoted.len() <= n);
        } else {
            assert_eq!(quoted.len(), n);
        }
    }
    // Trace profiles start after the mock listener binds. First quotes then come
    // from the real worker against fresh books, like a newly started strategy.
    sqlx::query(
        "UPDATE gdsm_strategies SET status=$5,engine_state=$1,
        available_cash_usd=$2,reserved_cash_usd=$3,invested_capital_usd=$6 WHERE id=$4",
    )
    .bind(json!({"engine":engine,"universe":universe}))
    .bind(engine.capital.available)
    .bind(engine.capital.reserved)
    .bind(strategy)
    .bind(if trace_profile { "stopped" } else { "running" })
    .bind(engine.capital.invested)
    .execute(pool)
    .await
    .unwrap();
    BenchFixture {
        id: strategy,
        email,
        password,
    }
}

async fn opening_order_markets(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(DISTINCT o->>'condition_id')
         FROM gdsm_strategies s,
              jsonb_array_elements(gdsm_read_engine(s.id, gdsm_state_doc(s.id, s.engine_state))->'engine'->'orders') o
         WHERE s.id=$1 AND o->>'status'='open' AND o->>'leg_role'='first_leg'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn admitted_universe_size(pool: &PgPool, id: Uuid) -> usize {
    let state: Value = sqlx::query_scalar(
        "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    state["universe"].as_array().map_or(0, Vec::len)
}

async fn admission_probe(pool: &PgPool, id: Uuid, n: usize) -> Vec<Value> {
    assert!((3..=100).contains(&n));
    let mut admitted = 0;
    let mut checkpoints = Vec::new();
    let mut targets = [2, 3, 20, 40, 60]
        .into_iter()
        .filter(|level| *level < n)
        .collect::<Vec<_>>();
    targets.push(n);
    for target in targets {
        for index in admitted..target {
            let condition_id = format!("event-bench-{index:04}");
            let frame = fixtures::rich_snap(Utc::now().timestamp());
            add_market_worker(
                pool,
                id,
                ListedMarket {
                    title: frame.title,
                    event_group: condition_id.clone(),
                    yes_token: format!("{condition_id}-yes"),
                    no_token: format!("{condition_id}-no"),
                    condition_id,
                    end_ts: frame.end_ts,
                    tags: frame.tags,
                    neg_risk: false,
                    closed: false,
                },
            )
            .await
            .unwrap();
        }
        admitted = target;
        let elapsed = Instant::now();
        if target == 2 {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let expected = if target < 3 { 0 } else { target as i64 };
        let mut observed = opening_order_markets(pool, id).await;
        while observed != expected && elapsed.elapsed() < Duration::from_secs(18) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            observed = opening_order_markets(pool, id).await;
        }
        checkpoints.push(json!({"admitted":admitted, "first_leg_markets":observed,
            "wait_ms":elapsed.elapsed().as_millis()}));
    }
    checkpoints
}

async fn automatic_admission_probe(
    pool: &PgPool,
    id: Uuid,
    n: usize,
    client: &PublicClient,
    venue_url: &str,
) -> Vec<Value> {
    assert!([100, 150, 200].contains(&n));
    let milestones = [100usize, 150, 200]
        .into_iter()
        .filter(|target| *target <= n)
        .collect::<Vec<_>>();
    let started = Instant::now();
    let mut checkpoints = Vec::new();
    let mut next_milestone = 0;
    loop {
        pommarket::gdsm::tick_selection(pool, client, venue_url, venue_url)
            .await
            .expect("automatic Gamma selection scan");
        let admitted = admitted_universe_size(pool, id).await;
        let first_legs = opening_order_markets(pool, id).await.max(0) as usize;
        while milestones
            .get(next_milestone)
            .is_some_and(|target| admitted >= *target && first_legs >= *target)
        {
            let target = milestones[next_milestone];
            let latest_stats: Option<Value> = sqlx::query_scalar(
                "SELECT stats FROM gdsm_selection_runs WHERE strategy_id=$1
                 ORDER BY started_at DESC LIMIT 1",
            )
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap();
            checkpoints.push(json!({
                "target": target,
                "discovered_universe": admitted,
                "first_leg_markets": first_legs,
                "elapsed_s": started.elapsed().as_secs(),
                "selection_stats": latest_stats
            }));
            next_milestone += 1;
        }
        if admitted >= n && first_legs >= n {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2_700),
            "automatic discovery/admission did not reach {n} markets within 45 minutes; admitted={admitted}, first_legs={first_legs}"
        );
        // The configured discovery cadence is 60 seconds. Calling the public
        // worker entry point again is harmless before the persisted scan lease expires.
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    checkpoints
}

#[derive(Clone, Copy, Debug)]
struct CycleStats {
    universe: i32,
    first_leg_markets: i64,
    fills: i64,
    merges: i64,
}

async fn cycle_stats(pool: &PgPool, id: Uuid) -> CycleStats {
    let (universe, first_leg_markets, fills, merges): (i32, i64, i64, i64) = sqlx::query_as(
        "SELECT jsonb_array_length(COALESCE(gdsm_state_doc(s.id, s.engine_state)->'universe','[]'::jsonb)),
            (SELECT count(DISTINCT o->>'condition_id')
               FROM jsonb_array_elements(COALESCE(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}','[]'::jsonb)) o
              WHERE o->>'leg_role'='first_leg' AND o->>'status' IN ('open','partial')),
            (SELECT count(*) FROM gdsm_journal j WHERE j.strategy_id=s.id AND j.kind='fill'),
            (SELECT count(*) FROM gdsm_journal j WHERE j.strategy_id=s.id AND j.kind='merge')
         FROM gdsm_strategies s WHERE s.id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    CycleStats { universe, first_leg_markets, fills, merges }
}

/// Open first legs on markets `event-bench-{from..}` placed at or after `since`.
async fn new_first_legs(pool: &PgPool, id: Uuid, from: usize, since: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT count(DISTINCT o->>'condition_id') FROM gdsm_strategies s,
            jsonb_array_elements(COALESCE(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}','[]'::jsonb)) o
         WHERE s.id=$1 AND o->>'leg_role'='first_leg' AND o->>'status' IN ('open','partial')
           AND o->>'condition_id' >= $2 AND (o->>'placed_ts')::bigint >= $3",
    )
    .bind(id)
    .bind(format!("event-bench-{from:04}"))
    .bind(since)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn first_legs_placed_after(pool: &PgPool, id: Uuid, since: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM gdsm_strategies s,
                    jsonb_array_elements(COALESCE(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}','[]'::jsonb)) o
                  WHERE s.id=$1 AND o->>'leg_role'='first_leg' AND (o->>'placed_ts')::bigint > $2)
              + (SELECT count(*) FROM gdsm_engine_history h
                  WHERE h.strategy_id=$1 AND h.kind='order' AND h.payload->>'leg_role'='first_leg'
                    AND (h.payload->>'placed_ts')::bigint > $2)",
    )
    .bind(id)
    .bind(since)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn set_overload(pool: &PgPool, enabled: bool) {
    sqlx::query("UPDATE gdsm_overload_probe SET enabled=$1")
        .bind(enabled)
        .execute(pool)
        .await
        .unwrap();
}

fn controller() -> (usize, usize, bool) {
    admission_snapshot().unwrap_or((0, 0, false))
}

/// Normal admission, a real commit-latency overload, recovery, renewed
/// admission with first legs, then repeated short pressure spikes.
async fn overload_cycle(
    pool: &PgPool,
    id: Uuid,
    n: usize,
    mock: &Arc<Mock>,
    client: &PublicClient,
    venue_url: &str,
) -> Vec<Value> {
    const BASE: usize = 40;
    const AFTER_OVERLOAD: usize = 60;
    const AFTER_SPIKES: usize = 70;
    const FILL_MARKETS: usize = 6;
    const SAFETY_MARKET: usize = 6;
    assert_eq!(n, 100, "the overload cycle is sized for a 100-market controller");
    // Scratch-only delay on the strategy row update: every writer commit of
    // the real event path becomes slow while the flag is set.
    for sql in [
        "CREATE TABLE gdsm_overload_probe (enabled boolean NOT NULL)",
        "INSERT INTO gdsm_overload_probe VALUES (false)",
        "CREATE FUNCTION gdsm_overload_probe_delay() RETURNS trigger LANGUAGE plpgsql
         SECURITY DEFINER AS $$ BEGIN
           IF (SELECT bool_or(enabled) FROM gdsm_overload_probe) THEN PERFORM pg_sleep(0.7); END IF;
           RETURN NEW; END $$",
        "CREATE TRIGGER gdsm_overload_probe_delay BEFORE UPDATE ON gdsm_strategies
         FOR EACH ROW EXECUTE FUNCTION gdsm_overload_probe_delay()",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    mock.gamma_limit.store(BASE, Ordering::Release);
    let scans = {
        let (pool, client, url) = (pool.clone(), client.clone(), venue_url.to_owned());
        tokio::spawn(async move {
            loop {
                if let Err(error) = pommarket::gdsm::tick_selection(&pool, &client, &url, &url).await {
                    eprintln!("selection tick failed: {error}");
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        })
    };
    let started = Instant::now();
    let mut checkpoints = Vec::new();
    let tick = Duration::from_millis(500);

    // 1. Normal operation and admission.
    loop {
        let stats = cycle_stats(pool, id).await;
        if stats.universe as usize == BASE && stats.first_leg_markets as usize == BASE {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(600), "baseline admission stalled: {stats:?}");
        tokio::time::sleep(tick).await;
    }
    tokio::time::sleep(Duration::from_secs(15)).await;
    let (_, initial_soft, overloaded) = controller();
    let baseline = cycle_stats(pool, id).await;
    assert!(!overloaded, "controller reported overload in the normal phase");
    checkpoints.push(json!({"phase":"normal","elapsed_s":started.elapsed().as_secs(),
        "universe":baseline.universe,"first_leg_markets":baseline.first_leg_markets,
        "soft":initial_soft,"technical_reduce_only":overloaded}));
    eprintln!("cycle: {}", checkpoints.last().unwrap());

    // 2-5. Overload: new risk pauses, capacity shrinks, obligations are served.
    let first_legs: Vec<(String, String)> = sqlx::query_as(
        "SELECT o->>'condition_id', o->>'leg' FROM gdsm_strategies s,
            jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}') o
         WHERE s.id=$1 AND o->>'leg_role'='first_leg' AND o->>'condition_id' < $2",
    )
    .bind(id)
    .bind(format!("event-bench-{FILL_MARKETS:04}"))
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(first_legs.len(), FILL_MARKETS);
    set_overload(pool, true).await;
    let overload_started = Instant::now();
    while !controller().2 {
        assert!(overload_started.elapsed() < Duration::from_secs(90), "overload was not detected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let detected_s = overload_started.elapsed().as_secs_f64();
    let detected_ts = Utc::now().timestamp();
    // Qualified candidates appear only now, while new risk is paused.
    mock.gamma_limit.store(AFTER_OVERLOAD, Ordering::Release);
    {
        let mut extra = mock.extra_prints.lock().unwrap();
        for (market, leg) in &first_legs {
            extra.entry(market.clone()).or_default().push((
                detected_ts,
                print_row(market, leg, detected_ts, 20, "overload-first"),
            ));
        }
    }
    let safety_market = format!("event-bench-{SAFETY_MARKET:04}");
    mock.inject.lock().unwrap().push((
        format!("{safety_market}-yes"),
        json!({"event_type":"price_change","market":safety_market,
            "timestamp":Utc::now().timestamp_millis().to_string(),
            "price_changes":[{"asset_id":format!("{safety_market}-yes"),"price":"0.40","size":"20","side":"INVALID"}]}),
        safety_market.clone(),
    ));
    let mut second_sent = std::collections::BTreeSet::new();
    let mut min_soft = initial_soft;
    let mut reduce_only_lapses = 0u32;
    let mut safety_cancel_ms = None;
    let mut under_overload;
    loop {
        let (_, soft, overloaded) = controller();
        min_soft = min_soft.min(soft);
        reduce_only_lapses += u32::from(!overloaded);
        under_overload = cycle_stats(pool, id).await;
        assert_eq!(under_overload.universe as usize, BASE, "a market was admitted during overload");
        let seconds: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT o->>'condition_id', o->>'leg', (o->>'placed_ts')::bigint FROM gdsm_strategies s,
                jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}') o
             WHERE s.id=$1 AND o->>'leg_role'='second_leg' AND o->>'status' IN ('open','partial')",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap();
        for (market, leg, placed) in seconds {
            if second_sent.insert(market.clone()) {
                let ts = Utc::now().timestamp().max(placed + 1);
                mock.extra_prints.lock().unwrap().entry(market.clone()).or_default()
                    .push((ts, print_row(&market, &leg, ts, 20, "overload-second")));
            }
        }
        if safety_cancel_ms.is_none() {
            let pending: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM gdsm_strategies s,
                    jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}') o
                  WHERE s.id=$1 AND o->>'condition_id'=$2 AND o->>'status'='cancel_pending')",
            )
            .bind(id)
            .bind(&safety_market)
            .fetch_one(pool)
            .await
            .unwrap();
            if pending {
                safety_cancel_ms = mock.safety_events.lock().unwrap().get(&safety_market)
                    .map(|sent| sent.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let done = min_soft + 15 <= initial_soft
            && under_overload.merges as usize >= FILL_MARKETS
            && safety_cancel_ms.is_some()
            && overload_started.elapsed() >= Duration::from_secs(100);
        if done {
            break;
        }
        assert!(
            overload_started.elapsed() < Duration::from_secs(480),
            "overload obligations incomplete: soft={soft} stats={under_overload:?} safety={safety_cancel_ms:?}"
        );
        tokio::time::sleep(tick).await;
    }
    let refused_scans: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_selection_runs WHERE strategy_id=$1
           AND started_at >= to_timestamp($2) AND stats::text LIKE '%technical_capacity%'",
    )
    .bind(id)
    .bind(detected_ts as f64)
    .fetch_one(pool)
    .await
    .unwrap();
    let new_risk = first_legs_placed_after(pool, id, detected_ts).await;
    checkpoints.push(json!({"phase":"overload","elapsed_s":started.elapsed().as_secs(),
        "detected_after_s":detected_s,"overload_s":overload_started.elapsed().as_secs_f64(),
        "soft_before":initial_soft,"soft_min":min_soft,"reduce_only_lapses":reduce_only_lapses,
        "universe":under_overload.universe,"listed_candidates":AFTER_OVERLOAD,
        "selection_runs_refused_for_capacity":refused_scans,
        "first_legs_placed_during_overload":new_risk,
        "fills_during_overload":under_overload.fills - baseline.fills,
        "second_leg_markets":second_sent.len(),
        "merges_during_overload":under_overload.merges - baseline.merges,
        "safety_cancel_ms":safety_cancel_ms}));
    eprintln!("cycle: {}", checkpoints.last().unwrap());
    assert_eq!(new_risk, 0, "a first leg was placed during technical overload");
    assert_eq!(reduce_only_lapses, 0, "technical reduce-only lapsed during sustained overload");
    assert!(refused_scans > 0, "no candidate was refused for technical capacity");
    assert!(under_overload.fills - baseline.fills >= 2 * FILL_MARKETS as i64);

    // 6-10. Load removed: capacity and admission recover, first legs are placed.
    set_overload(pool, false).await;
    let released = Instant::now();
    let released_ts = Utc::now().timestamp();
    let mut reduce_only_cleared_s = None;
    let mut first_recovery_step_s = None;
    let mut admitted_s = None;
    let mut soft_restored_s = None;
    loop {
        let (_, soft, overloaded) = controller();
        let now_s = released.elapsed().as_secs_f64();
        if !overloaded && reduce_only_cleared_s.is_none() {
            reduce_only_cleared_s = Some(now_s);
        }
        if soft > min_soft && first_recovery_step_s.is_none() {
            first_recovery_step_s = Some(now_s);
        }
        if soft >= initial_soft && soft_restored_s.is_none() {
            soft_restored_s = Some(now_s);
        }
        if admitted_s.is_none() {
            let stats = cycle_stats(pool, id).await;
            assert!(
                reduce_only_cleared_s.is_some() || stats.universe as usize == BASE,
                "a market was admitted before technical reduce-only cleared"
            );
            if stats.universe as usize == AFTER_OVERLOAD
                && new_first_legs(pool, id, BASE, released_ts).await as usize == AFTER_OVERLOAD - BASE
            {
                admitted_s = Some(now_s);
            }
        }
        if admitted_s.is_some() && soft_restored_s.is_some() {
            break;
        }
        assert!(
            released.elapsed() < Duration::from_secs(1_200),
            "recovery incomplete: soft={soft} overload={overloaded} cleared={reduce_only_cleared_s:?} admitted={admitted_s:?}"
        );
        tokio::time::sleep(tick).await;
    }
    let recovered = cycle_stats(pool, id).await;
    checkpoints.push(json!({"phase":"recovery","elapsed_s":started.elapsed().as_secs(),
        "technical_reduce_only_cleared_after_s":reduce_only_cleared_s,
        "first_soft_recovery_step_after_s":first_recovery_step_s,
        "soft_restored_after_s":soft_restored_s,"soft":controller().1,
        "new_markets_admitted_with_first_leg_after_s":admitted_s,
        "universe":recovered.universe,
        "new_first_leg_markets":new_first_legs(pool, id, BASE, released_ts).await}));
    eprintln!("cycle: {}", checkpoints.last().unwrap());

    // Repeated short spikes must not block admission once they stop.
    let soft_before_spikes = controller().1;
    let mut soft_min_spikes = soft_before_spikes;
    let mut spikes_detected = 0;
    let mut listed = false;
    for _ in 0..4 {
        set_overload(pool, true).await;
        let spike = Instant::now();
        let mut seen = false;
        while spike.elapsed() < Duration::from_secs(20) {
            if spike.elapsed() >= Duration::from_secs(3) {
                set_overload(pool, false).await;
            }
            let (_, soft, overloaded) = controller();
            soft_min_spikes = soft_min_spikes.min(soft);
            if overloaded && !seen {
                seen = true;
                spikes_detected += 1;
                if !listed {
                    listed = true;
                    mock.gamma_limit.store(AFTER_SPIKES, Ordering::Release);
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        set_overload(pool, false).await;
    }
    assert!(spikes_detected > 0, "no short spike reached the controller");
    let spikes_ended = Instant::now();
    let spikes_ended_ts = Utc::now().timestamp();
    let admitted_before_end = new_first_legs(pool, id, AFTER_OVERLOAD, 0).await;
    loop {
        let stats = cycle_stats(pool, id).await;
        if stats.universe as usize == AFTER_SPIKES
            && new_first_legs(pool, id, AFTER_OVERLOAD, 0).await as usize == AFTER_SPIKES - AFTER_OVERLOAD
        {
            break;
        }
        assert!(
            spikes_ended.elapsed() < Duration::from_secs(600),
            "admission stayed blocked after short spikes: {stats:?} controller={:?}", controller()
        );
        tokio::time::sleep(tick).await;
    }
    let _ = spikes_ended_ts;
    checkpoints.push(json!({"phase":"short_spikes","elapsed_s":started.elapsed().as_secs(),
        "spikes":4,"spike_s":3,"period_s":20,"spikes_detected":spikes_detected,
        "soft_before":soft_before_spikes,"soft_min":soft_min_spikes,"soft_after":controller().1,
        "markets_admitted_between_spikes":admitted_before_end,
        "admission_complete_after_last_spike_s":spikes_ended.elapsed().as_secs_f64(),
        "universe":AFTER_SPIKES}));
    eprintln!("cycle: {}", checkpoints.last().unwrap());
    scans.abort();
    sqlx::query("DROP TRIGGER gdsm_overload_probe_delay ON gdsm_strategies")
        .execute(pool)
        .await
        .unwrap();
    checkpoints
}

/// One market of an event group jumps; its sibling's resting order must be
/// cancelled by that scoped step, unrelated groups stay, a late print fills.
async fn jump_probe(pool: &PgPool, id: Uuid, n: usize, mock: &Arc<Mock>) -> Value {
    assert!(n >= 4 && n % 2 == 0);
    let orders = |status: &'static str| async move {
        sqlx::query_as::<_, (String, String, String, i64, Option<i64>, String, String)>(
            "SELECT o->>'condition_id', o->>'id', o->>'leg', (o->>'placed_ts')::bigint,
                    (o->>'cancel_effective_ts')::bigint, o->>'reserved_usd', o->>'limit'
             FROM gdsm_strategies s, jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}') o
             WHERE s.id=$1 AND o->>'status'=$2 ORDER BY 1",
        )
        .bind(id)
        .bind(status)
        .fetch_all(pool)
        .await
        .unwrap()
    };
    // The worker starts with persisted orders only: nothing but the stored
    // Universe can tell it which markets share an event.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let before = orders("open").await;
    assert_eq!(before.len(), n, "every market must hold a resting first leg");
    let shock = "event-bench-0000";
    let sibling = "event-bench-0001";
    mock.inject.lock().unwrap().push((
        format!("{shock}-yes"),
        json!({"event_type":"book","asset_id":format!("{shock}-yes"),"market":shock,
            "timestamp":(Utc::now().timestamp_millis() + 1).to_string(),"tick_size":"0.01",
            "min_order_size":"5","bids":[{"price":"0.51","size":"1000"}],
            "asks":[{"price":"0.54","size":"1000"}]}),
        shock.into(),
    ));
    let waiting = Instant::now();
    let (sibling_order, cancel_ms) = loop {
        let pending = orders("cancel_pending").await;
        if let Some(order) = pending.iter().find(|order| order.0 == sibling) {
            let sent = *mock.safety_events.lock().unwrap().get(shock).expect("jump frame sent");
            break (order.clone(), sent.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(waiting.elapsed() < Duration::from_secs(20), "sibling order was not cancelled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let unrelated = |rows: &[(String, String, String, i64, Option<i64>, String, String)]| {
        rows.iter().filter(|order| order.0.as_str() > sibling).count()
    };
    assert_eq!(unrelated(&orders("open").await), n - 2, "an unrelated market was cancelled");
    // A print stamped before the effective cancel, delivered after it.
    let effective = sibling_order.4.expect("cancel effective time");
    assert!(effective - 1 > sibling_order.3);
    mock.extra_prints.lock().unwrap().entry(sibling.into()).or_default().push((
        effective + 2,
        print_row(sibling, &sibling_order.2, effective - 1, 5, "late-before-cancel"),
    ));
    let late = Instant::now();
    let late_fill: (String, String) = loop {
        let fill: Option<(String, String)> = sqlx::query_as(
            "SELECT payload->>'order_id', payload->>'shares' FROM gdsm_journal
             WHERE strategy_id=$1 AND kind='fill' AND payload->>'condition_id'=$2",
        )
        .bind(id)
        .bind(sibling)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some(fill) = fill {
            break fill;
        }
        assert!(late.elapsed() < Duration::from_secs(60), "late print was not applied");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(late_fill.0, sibling_order.1);
    assert_eq!(Decimal::from_str(&late_fill.1).unwrap(), Decimal::from(5));
    let after = orders("cancel_pending").await;
    let after_sibling = after.iter().find(|order| order.0 == sibling).expect("grace keeps the order");
    let reserve_before = Decimal::from_str(&sibling_order.5).unwrap();
    let reserve_after = Decimal::from_str(&after_sibling.5).unwrap();
    let limit = Decimal::from_str(&sibling_order.6).unwrap();
    assert_eq!(reserve_before - reserve_after, Decimal::from(5) * limit, "late fill reserve");
    let still_open = orders("open").await;
    assert_eq!(unrelated(&still_open), n - 2, "an unrelated market was cancelled later");
    for order in still_open.iter().filter(|order| order.0.as_str() > sibling) {
        let original = before.iter().find(|row| row.1 == order.1).expect("same resting order");
        assert_eq!(original.5, order.5, "unrelated reserve changed");
    }
    let state: sqlx::types::Json<Persisted> =
        sqlx::query_scalar("SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(state.engine.capital.identity_ok());
    assert_eq!(state.engine.capital.reserved, state.engine.order_reserved_total());
    json!({"jump_frame_to_sibling_cancel_pending_ms":cancel_ms,"sibling_order":sibling_order.1,
        "unrelated_open_orders":n - 2,"late_fill_shares":late_fill.1,
        "late_fill_after_effective_cancel_s":late.elapsed().as_secs_f64(),
        "reserve_released_by_late_fill":(reserve_before - reserve_after).to_string(),
        "reserved_equals_order_reserves":true})
}

fn pcts(mut data: Vec<f64>) -> Value {
    if data.is_empty() {
        return Value::Null;
    }
    data.sort_by(f64::total_cmp);
    json!([50usize, 95, 99].map(|p| data[(data.len() * p).div_ceil(100) - 1]))
}

fn trace_multiplier(mode: &str) -> Option<f64> {
    match mode {
        "capture-1x" => Some(1.0),
        "capture-2x" => Some(2.0),
        "capture-5x" => Some(5.0),
        "capture-10x" => Some(10.0),
        _ => None,
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("pommarket::gdsm::event_runtime=info")
        .with_writer(std::io::stderr)
        .without_time()
        .with_ansi(false)
        .init();
    let args: Vec<_> = std::env::args().collect();
    let n: usize = args[1].parse().unwrap();
    assert!((1..=1_000).contains(&n));
    assert!(
        std::path::Path::new(&args[2])
            .join("gdsm-capacity-scratch")
            .is_file(),
        "Use the socket directory of a disposable PostgreSQL cluster marked gdsm-capacity-scratch"
    );
    let opt = PgConnectOptions::new()
        .socket(&args[2])
        .port(
            std::env::var("GDSM_TEST_PGPORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(55481),
        )
        .username(
            &std::env::var("GDSM_TEST_PGUSER")
                .or_else(|_| std::env::var("USER"))
                .unwrap(),
        )
        .database(&std::env::var("GDSM_TEST_PGDATABASE").unwrap_or_else(|_| "postgres".into()));
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(opt)
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations"),
    )
    .await
    .unwrap()
    .run(&pool)
    .await
    .unwrap();
    let mode = args.get(4).map(String::as_str).unwrap_or("sample");
    let orphan = mode == "recover-orphan";
    let overload = mode == "overload";
    let jump = mode == "jump";
    let recovering = mode == "recover" || orphan;
    let crash = mode == "crash";
    let safety = mode == "safety";
    let admission = mode == "admit" || mode == "admit-auto" || overload;
    let admission_auto = mode == "admit-auto" || overload;
    let trace = trace_multiplier(mode).map(|multiplier| {
        assert!((20..=200).contains(&n), "Capture V2 profile market count out of range");
        let path = args
            .get(5)
            .expect("Capture V2 profile JSONL path is required");
        load_capture_trace(path, n, multiplier)
    });
    let soak_seconds = mode
        .strip_prefix("soak=")
        .map(|value| value.parse::<u64>().unwrap());
    let active: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,name FROM gdsm_strategies WHERE status='running'")
            .fetch_all(&pool)
            .await
            .unwrap();
    let (id, bench_fixture) = if recovering {
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, "Event capacity benchmark");
        assert_eq!(n, 1);
        if orphan {
            let (listed, routed): (i32, bool) = sqlx::query_as(
                "SELECT jsonb_array_length(COALESCE(gdsm_state_doc(id, engine_state)->'universe','[]'::jsonb)),
                        gdsm_state_doc(id, engine_state)#>'{engine,obligation_routes}' ? 'event-bench-0000'
                 FROM gdsm_strategies WHERE id=$1",
            ).bind(active[0].0).fetch_one(&pool).await.unwrap();
            assert_eq!(listed, 0, "the orphan scenario needs the market removed from the Universe");
            assert!(routed, "the obligation route was not persisted before the crash");
        }
        (active[0].0, None)
    } else {
        assert!(
            active.is_empty(),
            "The scratch cluster contains a running PAPER strategy"
        );
        let fixture = fixture(&pool, n, admission, admission_auto, trace.is_some(), jump).await;
        (fixture.id, Some(fixture))
    };
    let fixed_trade_ts = if crash || recovering {
        assert_eq!(n, 1);
        let ts = sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM created_at))::bigint - 1 FROM gdsm_strategies WHERE id=$1",
        ).bind(id).fetch_one(&pool).await.unwrap();
        Some(ts)
    } else {
        None
    };
    let history: i64 = args.get(3).map_or(0, |value| value.parse().unwrap());
    assert!((0..=1_000_000).contains(&history));
    if history > 0 {
        sqlx::query(
            "INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload, engine_history_seq)
             SELECT s.user_id, s.id, 'fill', s.id::text || ':seed-' || idx,
                 jsonb_build_object('id', 'seed-' || idx, 'order_id', 'seed-order-' || idx,
                   'condition_id', 'historical-fixture', 'leg', 'yes', 'price', '0.40', 'shares', '1',
                   'notional', '0.40', 'fee', '0', 'quality', 'confirmed_through', 'ts', 1700000000),
                 nextval('gdsm_history_seq')
             FROM gdsm_strategies s CROSS JOIN generate_series(1, $2::bigint) idx WHERE s.id = $1",
        ).bind(id).bind(history).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO gdsm_engine_history (strategy_id, user_id, kind, key, payload)
             SELECT s.id, s.user_id, 'fill_keys', 'seed-print-' || idx, 'null'::jsonb
             FROM gdsm_strategies s CROSS JOIN generate_series(1, $2::bigint) idx WHERE s.id = $1",
        )
        .bind(id)
        .bind(history)
        .execute(&pool)
        .await
        .unwrap();
    }
    if mode == "api-memory" {
        let archived_order = pommarket::gdsm::RestingOrder {
            condition_id: "event-bench-0000".into(),
            status: pommarket::gdsm::OrderStatus::Cancelled,
            ..Default::default()
        };
        let mut tx = pool.begin().await.expect("begin API fixture archive");
        sqlx::query(
            "INSERT INTO gdsm_engine_history (strategy_id,user_id,kind,key,payload)
             SELECT s.id,s.user_id,'order','api-memory-'||i,
                    $3::jsonb || jsonb_build_object('id','api-memory-'||i,'placed_ts',1700000000+i)
             FROM gdsm_strategies s CROSS JOIN generate_series(1,$2::bigint) i WHERE s.id=$1",
        )
        .bind(id).bind(history).bind(sqlx::types::Json(archived_order))
        .execute(&mut *tx).await.expect("seed archived API orders");
        sqlx::query("UPDATE gdsm_strategies SET status='stopped',
            engine_state=engine_state || '{\"history_version\":1}' WHERE id=$1")
            .bind(id).execute(&mut *tx).await.expect("freeze API measurement fixture");
        tx.commit().await.expect("commit API measurement fixture");
        let base = std::env::var("GDSM_JOINT_API_URL").expect("isolated API URL");
        let pid = std::env::var("GDSM_JOINT_API_PID").expect("isolated API PID")
            .parse().expect("numeric API PID");
        let result = profile_api_memory(&base, pid, bench_fixture.as_ref().expect("API fixture")).await;
        result.expect("profile isolated GDSM API");
        return;
    }
    // Large synthetic inserts otherwise leave planner statistics behind the data. Keep
    // the capacity measurements representative of an analyzed, stable archive.
    sqlx::query("ANALYZE gdsm_journal")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ANALYZE gdsm_engine_history")
        .execute(&pool)
        .await
        .unwrap();
    let start_history_seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT engine_history_seq FROM gdsm_journal
         WHERE strategy_id=$1 AND kind='fill' AND engine_history_seq IS NOT NULL
         ORDER BY engine_history_seq DESC LIMIT 1), 0)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let initial_hot_bytes: i32 = sqlx::query_scalar(
        "SELECT octet_length(gdsm_state_doc(id, engine_state)::text) FROM gdsm_strategies WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let wal_before: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    let harness_only = std::env::var("GDSM_HARNESS_ONLY").is_ok_and(|value| value == "true");
    let lease = if harness_only {
        None
    } else {
        let identity = worker_lease::install(worker_lease::WorkerIdentity::generate(
            "event-capacity-bench",
        ));
        worker_lease::acquire_blocking(&pool, identity).await;
        Some(identity)
    };
    let renew =
        lease.map(|identity| tokio::spawn(worker_lease::heartbeat_loop(pool.clone(), identity)));
    let mock = Arc::new(Mock {
        fixed_trade_ts,
        partials: crash || recovering || soak_seconds.is_some(),
        soak: soak_seconds.is_some(),
        safety,
        admission,
        admission_auto,
        quiet_tape: jump,
        trace: trace.clone(),
        gamma_events: if admission_auto {
            gamma_fixtures(n)
        } else {
            vec![]
        },
        ..Mock::default()
    });
    let app = Router::new()
        .route(
            "/ws",
            get(
                |upgrade: WebSocketUpgrade, State(mock): State<Arc<Mock>>| async move {
                    upgrade.on_upgrade(move |socket| websocket(socket, mock))
                },
            ),
        )
        .route(
            "/rtds",
            get(|upgrade: WebSocketUpgrade| async move {
                upgrade
                    .on_upgrade(|mut socket| async move { while socket.recv().await.is_some() {} })
            }),
        )
        .route("/book", get(book_rest))
        .route("/books", axum::routing::post(books_batch))
        .route("/events", get(gamma_events))
        .route("/v2/trades", get(tape))
        .with_state(mock.clone());
    let mock_host = std::env::var("GDSM_MOCK_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let mock_port = std::env::var("GDSM_MOCK_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let listener = tokio::net::TcpListener::bind((mock_host.as_str(), mock_port))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    if trace.is_some() {
        sqlx::query("UPDATE gdsm_strategies SET status='running' WHERE id=$1")
            .bind(id).execute(&pool).await.expect("activate trace strategy after mock bind");
    }
    let url = format!("http://{addr}");
    let client = PublicClient::new(url.clone(), url.clone(), url.clone());
    let selection_client = client.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let execution = (!harness_only).then(|| {
        tokio::spawn(run_event_execution(
            pool.clone().into(),
            client,
            url.clone(),
            EventExecutionSettings {
                websocket: format!("ws://{addr}/ws"),
                hard_markets: n,
                certified_markets: n,
            },
            stop_rx,
        ))
    });
    let mut first = BTreeMap::new();
    let mut second = BTreeMap::new();
    let mut safety_cancels = BTreeMap::new();
    let mut observed_history_seq = start_history_seq;
    let mut observed_fill_rows = 0usize;
    let mut observer_query_ms = Vec::new();
    let max_seconds = trace.as_ref().map_or_else(
        || {
            soak_seconds.unwrap_or(match mode {
                "recover" => 4,
                "recover-orphan" => 75,
                "safety" => 12,
                _ => 55,
            })
        },
        |profile| {
            let playback = (profile.source_duration_us as f64 / 1_000_000.0 / profile.multiplier).ceil() as u64;
            // Keep sampling beyond the controller's 60 s stability window and one
            // 45 s adjustment interval after the high-rate input ends.
            playback + if profile.multiplier >= 5.0 { 125 } else { 5 }
        },
    );
    let mut joint = match (
        std::env::var("GDSM_JOINT_API_URL").ok(),
        bench_fixture.as_ref(),
        std::env::var("GDSM_REPLAY_UNIVERSE_PATH").ok(),
    ) {
        (Some(base), Some(fixture), Some(universe_path)) => Some(
            begin_joint_replay(base, fixture, &universe_path)
                .await
                .unwrap_or_else(|error| {
                    panic!("could not create a Replay job through the real API: {error}")
                }),
        ),
        _ => None,
    };
    if let Some(joint) = joint.as_mut() {
        let deadline = Instant::now() + Duration::from_secs(300);
        while !joint.replay_running {
            joint_api_tick(joint)
                .await
                .unwrap_or_else(|error| panic!("Replay readiness probe failed: {error}"));
            assert!(
                joint.replay_error.is_none(),
                "Replay failed before load started"
            );
            assert!(
                joint.replay_finished_s.is_none(),
                "Replay finished before load started"
            );
            assert!(
                Instant::now() < deadline,
                "Replay did not start within 300 seconds"
            );
            if !joint.replay_running {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    if let Some(trace) = &trace {
        if let Some(path) = std::env::var_os("GDSM_JOINT_READY_FILE") {
            assert!(
                joint.is_some(),
                "joint readiness marker requires a Replay job"
            );
            std::fs::write(path, b"ready\n").expect("write joint readiness marker");
        }
        trace.ready.store(true, Ordering::Release);
    }
    let started = Instant::now();
    let mut last_window = started;
    let mut last_api_probe = started - Duration::from_secs(5);
    let jump_report = if jump {
        Some(jump_probe(&pool, id, n, &mock).await)
    } else {
        None
    };
    let mut orphan_print = false;
    let admission_checkpoints = if overload {
        tokio::time::sleep(Duration::from_secs(3)).await;
        overload_cycle(&pool, id, n, &mock, &selection_client, &url).await
    } else if admission_auto {
        tokio::time::sleep(Duration::from_secs(3)).await;
        automatic_admission_probe(&pool, id, n, &selection_client, &url).await
    } else if admission {
        admission_probe(&pool, id, n).await
    } else {
        Vec::new()
    };
    while !admission
        && !jump
        && started.elapsed() < Duration::from_secs(max_seconds)
        && (trace.is_some()
            || harness_only
            || recovering
            || soak_seconds.is_some()
            // Benchmarks of two strategies run for the same time: their own end
            // condition (a second leg everywhere) is a property of one of them.
            || std::env::var("GDSM_BENCH_FIXED_SECS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|secs| started.elapsed() < Duration::from_secs(secs))
            || second.len() < n
            || first.len() < n)
    {
        if let Some(joint) = joint.as_mut() {
            if last_api_probe.elapsed() >= Duration::from_secs(2) {
                joint_api_tick(joint).await.unwrap_or_else(|error| {
                    panic!("real GDSM / Replay API request failed: {error}")
                });
                last_api_probe = Instant::now();
            }
        }
        let query_started = Instant::now();
        if safety {
            let cancelled: Vec<String> = sqlx::query_scalar(
                "SELECT o->>'condition_id' FROM gdsm_strategies s,
                 jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state) #> '{engine,orders}') o
                 WHERE s.id=$1 AND o->>'status'='cancel_pending'",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap();
            let sent = mock.safety_events.lock().unwrap();
            for market in cancelled
                .into_iter()
                .filter(|market| sent.contains_key(market))
            {
                safety_cancels.entry(market).or_insert_with(Instant::now);
            }
            if safety_cancels.len() == n {
                break;
            }
            drop(sent);
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        let fill_rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT engine_history_seq, payload->>'condition_id'
             FROM gdsm_journal
             WHERE strategy_id=$1 AND kind='fill' AND engine_history_seq > $2
             ORDER BY engine_history_seq LIMIT 4096",
        )
        .bind(id)
        .bind(observed_history_seq)
        .fetch_all(&pool)
        .await
        .unwrap();
        let order_rows: Vec<String>=sqlx::query_scalar("SELECT o->>'condition_id' FROM gdsm_strategies s,
            jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)->'engine'->'orders') o WHERE s.id=$1 AND o->>'leg_role'='second_leg'")
            .bind(id).fetch_all(&pool).await.unwrap();
        observer_query_ms.push(query_started.elapsed().as_secs_f64() * 1_000.0);
        if orphan {
            if !orphan_print {
                let second_leg: Option<(String, i64)> = sqlx::query_as(
                    "SELECT o->>'leg', (o->>'placed_ts')::bigint FROM gdsm_strategies s,
                        jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state)#>'{engine,orders}') o
                     WHERE s.id=$1 AND o->>'leg_role'='second_leg' AND o->>'status'='open'",
                ).bind(id).fetch_optional(&pool).await.unwrap();
                if let Some((leg, placed)) = second_leg {
                    let ts = Utc::now().timestamp().max(placed + 1);
                    mock.extra_prints.lock().unwrap().entry("event-bench-0000".into()).or_default()
                        .push((ts + 1, print_row("event-bench-0000", &leg, ts, 7, "orphan-second")));
                    orphan_print = true;
                }
            }
            let merged: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM gdsm_journal WHERE strategy_id=$1 AND kind='merge')",
            ).bind(id).fetch_one(&pool).await.unwrap();
            if merged && started.elapsed() >= Duration::from_secs(4) {
                for (history_seq, cid) in fill_rows {
                    observed_history_seq = observed_history_seq.max(history_seq);
                    observed_fill_rows += 1;
                    first.entry(cid).or_insert_with(Instant::now);
                }
                break;
            }
        }
        if crash && !fill_rows.is_empty() {
            let partial: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM gdsm_strategies s,
                   jsonb_array_elements(gdsm_state_doc(s.id, s.engine_state) #> '{engine,orders}') o
                   WHERE s.id=$1 AND o->>'status'='partial')",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(partial, "fault fixture must leave a partially filled order");
            eprintln!("fixture committed a partial fill; terminating the test worker");
            std::process::abort();
        }
        if last_window.elapsed() >= Duration::from_secs(60) {
            eprintln!(
                "elapsed_s={} fill_rows={} first_fill_markets={} second_leg_markets={}",
                started.elapsed().as_secs(),
                fill_rows.len(),
                first.len(),
                second.len()
            );
            observer_query_ms.clear();
            last_window = Instant::now();
        }
        for (history_seq, cid) in fill_rows {
            observed_history_seq = observed_history_seq.max(history_seq);
            observed_fill_rows += 1;
            first.entry(cid).or_insert_with(Instant::now);
        }
        for cid in order_rows {
            second.entry(cid).or_insert_with(Instant::now);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = stop.send(true);
    if let Some(execution) = execution {
        execution.await.unwrap();
    }
    if let Some(joint) = joint.as_mut() {
        let replay_deadline = Instant::now() + Duration::from_secs(1_800);
        while joint.replay_finished_s.is_none() && joint.replay_error.is_none() {
            if Instant::now() >= replay_deadline {
                panic!("Historical Replay API job did not complete within 30 minutes");
            }
            joint_api_tick(joint).await.unwrap_or_else(|error| {
                panic!("real GDSM / Replay API request failed while waiting for Replay: {error}")
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if let Some(error) = &joint.replay_error {
            panic!("Historical Replay job failed: {error}");
        }
    }
    if let Some(renew) = renew {
        renew.abort();
    }
    // Fence out new worker writes before draining and checking the final journal.
    sqlx::query("UPDATE gdsm_strategies SET status='stopped' WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    server.abort();
    if let Some(lease) = lease {
        worker_lease::release(&pool, lease, worker_lease::TRADING_LEASE)
            .await
            .unwrap();
    }
    loop {
        let fill_rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT engine_history_seq, payload->>'condition_id'
             FROM gdsm_journal
             WHERE strategy_id=$1 AND kind='fill' AND engine_history_seq > $2
             ORDER BY engine_history_seq LIMIT 4096",
        )
        .bind(id)
        .bind(observed_history_seq)
        .fetch_all(&pool)
        .await
        .unwrap();
        if fill_rows.is_empty() {
            break;
        }
        for (history_seq, cid) in fill_rows {
            observed_history_seq = observed_history_seq.max(history_seq);
            observed_fill_rows += 1;
            first.entry(cid).or_insert_with(Instant::now);
        }
    }
    let persisted: sqlx::types::Json<Persisted> =
        sqlx::query_scalar("SELECT gdsm_state_doc(id, engine_state) FROM gdsm_strategies WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let count = observed_fill_rows as i64;
    let hydrate_start = Instant::now();
    let classic_bytes: i32 = sqlx::query_scalar(
        "SELECT octet_length(gdsm_read_engine(id, gdsm_state_doc(id, engine_state))::text) FROM gdsm_strategies WHERE id=$1",
    ).bind(id).fetch_one(&pool).await.unwrap();
    let history_read_ms = hydrate_start.elapsed().as_secs_f64() * 1000.0;
    let hot_bytes: i32 = sqlx::query_scalar(
        "SELECT octet_length(gdsm_state_doc(id, engine_state)::text) FROM gdsm_strategies WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let wal_bytes: i64 = sqlx::query_scalar(
        "SELECT pg_wal_lsn_diff(pg_current_wal_insert_lsn(), $1::text::pg_lsn)::bigint",
    )
    .bind(wal_before)
    .fetch_one(&pool)
    .await
    .unwrap();
    let eligible = mock.eligible.lock().unwrap();
    let elapsed = |events: &BTreeMap<String, Instant>| {
        events
            .iter()
            .filter_map(|(id, at)| {
                eligible
                    .get(id)
                    .map(|t| at.saturating_duration_since(*t).as_secs_f64() * 1000.0)
            })
            .collect::<Vec<_>>()
    };
    let cancel_ms = {
        let sent = mock.safety_events.lock().unwrap();
        let samples = safety_cancels
            .iter()
            .filter_map(|(market, observed)| {
                sent.get(market)
                    .map(|at| observed.saturating_duration_since(*at).as_secs_f64() * 1000.0)
            })
            .collect();
        pcts(samples)
    };
    let merge_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM gdsm_journal WHERE strategy_id=$1 AND kind='merge'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let trace_report = trace.as_ref().map(|profile| {
        json!({
            "multiplier": profile.multiplier,
            "source_markets": profile.source_markets,
            "source_duration_s": profile.source_duration_us as f64 / 1_000_000.0,
            "dispatched_by_type": profile.dispatched.lock().unwrap().clone(),
        })
    });
    let joint_report = joint.as_ref().map(|joint| {
        json!({
            "replay_id": joint.replay_id,
            "replay_elapsed_s": joint.replay_finished_s,
            "replay_events_processed": joint.replay_events,
            "replay_events_per_s": joint.replay_finished_s
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| joint.replay_events as f64 / seconds),
            "gdsm_live_api_ms_p50_p95_p99": pcts(joint.api_gdsm_ms.clone()),
            "gdsm_orders_api_ms_p50_p95_p99": pcts(joint.api_orders_ms.clone()),
            "api_successful_probe_cycles": joint.api_successes,
        })
    });
    let subscribed_tokens = mock.subscribed_tokens.lock().unwrap().len();
    if let Some(joint) = &joint {
        assert!(
            joint.replay_events > 0,
            "Replay completed without processing events"
        );
        assert!(joint.api_successes > 0, "no real API probe cycle completed");
    }
    if harness_only && trace.is_some() {
        assert!(
            subscribed_tokens > 0,
            "event worker subscribed to no market tokens"
        );
        let dispatched = trace
            .as_ref()
            .unwrap()
            .dispatched
            .lock()
            .unwrap()
            .values()
            .sum::<u64>();
        assert!(
            dispatched > 0,
            "event worker received no Capture V2 trace events"
        );
    }
    println!(
        "{}",
        json!({"mode":mode,"merges":merge_count,"admission_checkpoints":admission_checkpoints,"jump":jump_report,"safety_cancel_markets":safety_cancels.len(),
        "capture_trace":trace_report,"joint_load":joint_report,
        "subscribed_tokens":subscribed_tokens,
        "safety_cancel_p50_p95_p99_ms":cancel_ms,"markets":n,"eligible":eligible.len(),"committed_fill_markets":first.len(),
        "second_leg_markets":second.len(),"fill_rows":count,"history_fills":history,
        "initial_hot_bytes":initial_hot_bytes,"hot_bytes":hot_bytes,"hydrated_bytes":classic_bytes,
        "history_read_ms":history_read_ms,
        "wal_bytes":wal_bytes,"cash_identity":persisted.engine.capital.identity_ok(),
        "persistence":pommarket::gdsm::step_cache::metrics_snapshot(),
        "response_to_commit_p50_p95_p99_ms":pcts(elapsed(&first)),
        "response_to_second_leg_p50_p95_p99_ms":pcts(elapsed(&second)), "observer_queries_p50_p95_p99_ms":pcts(observer_query_ms),
        "wall_s":started.elapsed().as_secs_f64()})
    );
    assert!(persisted.engine.capital.identity_ok());
    if safety {
        assert_eq!(safety_cancels.len(), n);
    } else if overload {
        assert_eq!(admission_checkpoints.len(), 4);
        let (fills, unique): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT payload->>'id') FROM gdsm_journal
             WHERE strategy_id=$1 AND kind IN ('fill','merge')",
        ).bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(fills, unique, "duplicate fill or merge in the overload cycle");
        let state: sqlx::types::Json<Persisted> = sqlx::query_scalar(
            "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id=$1",
        ).bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(state.engine.capital.reserved, state.engine.order_reserved_total());
    } else if jump {
        assert!(jump_report.is_some());
    } else if admission_auto {
        assert!(admission_checkpoints.iter().all(|row| {
            row["discovered_universe"].as_u64().unwrap() >= row["target"].as_u64().unwrap()
                && row["first_leg_markets"].as_u64().unwrap() >= row["target"].as_u64().unwrap()
        }));
        assert_eq!(admitted_universe_size(&pool, id).await, n);
        assert_eq!(opening_order_markets(&pool, id).await, n as i64);
    } else if admission {
        assert!(admission_checkpoints.iter().all(|row| {
            let admitted = row["admitted"].as_i64().unwrap();
            row["first_leg_markets"].as_i64() == Some(if admitted < 3 { 0 } else { admitted })
        }));
    } else if orphan {
        // The route came from persisted metadata only: the Universe is empty.
        assert_eq!(subscribed_tokens, 2, "the orphaned obligation had no event feed");
        assert!(persisted.universe.is_empty(), "the worker must not re-list a market by itself");
        assert_eq!(count, 1, "only the new second-leg print may fill after the restart");
        let (fills, unique): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT payload->>'id') FROM gdsm_journal
             WHERE strategy_id=$1 AND kind='fill'",
        ).bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!((fills, unique, merge_count), (2, 2, 1));
        assert_eq!(persisted.engine.capital.reserved, persisted.engine.order_reserved_total());
    } else if recovering {
        assert_eq!(eligible.len(), 1);
        assert_eq!(count, 0, "persisted partial fill must not execute again");
    } else if trace.is_some() {
        assert!(!first.is_empty(), "trace profile committed no real fills");
        assert!(!second.is_empty(), "trace profile did not reach a second leg");
        let (persisted_count, unique_fills): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(DISTINCT payload->>'id') FROM gdsm_journal
             WHERE strategy_id=$1 AND kind='fill' AND engine_history_seq > $2",
        ).bind(id).bind(start_history_seq).fetch_one(&pool).await.expect("verify trace fills");
        assert_eq!(persisted_count, unique_fills, "duplicate or unidentified trace fill");
        assert_eq!(persisted_count, count, "trace observer missed committed fills");
    } else if soak_seconds.is_none() {
        assert_eq!(count as usize, first.len());
    } else {
        assert!(count as usize >= first.len());
    }
}
