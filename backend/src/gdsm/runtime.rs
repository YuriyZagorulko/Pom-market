//! Live-feed paper tick. Reads public books and prints. Never places an exchange order.
//! A failed book fetch skips that market for the tick. It does not invent a fill.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Instant;

use chrono::Utc;
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::PgPool;

use crate::polymarket::http::PublicClient;

use super::engine::{screen_meta, Book, Leg, Level, MarketSnap, Print};
use super::store::{self, ListedMarket, Persisted};

#[derive(Clone, Debug)]
pub struct SnapMiss {
    pub condition_id: String,
    pub error: String,
    pub elapsed_ms: u128,
}

#[derive(Clone, Debug)]
pub struct SnapTiming {
    pub condition_id: String,
    pub book_ms: u128,
    pub trade_ms: u128,
    pub trades: usize,
    pub trade_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CollectedSnaps {
    pub snaps: Vec<MarketSnap>,
    pub misses: Vec<SnapMiss>,
    pub timings: Vec<SnapTiming>,
}

/// Public books and prints for a paper tick. One HTTP client for the whole pass.
/// A failed book is a miss. It is not turned into a snap or a fill.
pub async fn collect_snaps(
    client: &PublicClient,
    data_api: &str,
    markets: &[ListedMarket],
    now: i64,
    prev_mids: &BTreeMap<String, Decimal>,
) -> CollectedSnaps {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .user_agent("pommarket-copy-platform")
        .build();
    let mut out = CollectedSnaps {
        snaps: vec![],
        misses: vec![],
        timings: vec![],
    };
    let Ok(http) = http else {
        for market in markets {
            out.misses.push(SnapMiss {
                condition_id: market.condition_id.clone(),
                error: "trade http client".into(),
                elapsed_ms: 0,
            });
        }
        return out;
    };
    for market in markets {
        let started = Instant::now();
        let prev_mid = prev_mids.get(&market.condition_id).copied();
        match build_snap(client, &http, data_api, market, now, prev_mid).await {
            Ok((snap, timing)) => {
                out.timings.push(timing);
                out.snaps.push(snap);
            }
            Err(error) => out.misses.push(SnapMiss {
                condition_id: market.condition_id.clone(),
                error,
                elapsed_ms: started.elapsed().as_millis(),
            }),
        }
    }
    out
}

pub async fn tick_running(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(store::running_ids_sql())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    for id in ids {
        if let Err(err) = tick_strategy(pool, client, data_api, id).await {
            tracing::warn!(strategy = %id, error = %err, "gdsm paper tick skipped");
        }
    }
    Ok(())
}

async fn tick_strategy(
    pool: &PgPool,
    client: &PublicClient,
    data_api: &str,
    id: uuid::Uuid,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<Value> =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some(raw) = raw else { return Ok(()) };
    let persisted: Persisted = serde_json::from_value(raw).map_err(|e| e.to_string())?;
    if persisted.universe.is_empty() {
        return Ok(());
    }
    let now = Utc::now().timestamp();
    let collected = collect_snaps(
        client,
        data_api,
        &persisted.universe,
        now,
        &persisted.engine.last_yes_mid,
    )
    .await;
    for miss in &collected.misses {
        tracing::info!(market = %miss.condition_id, error = %miss.error, "gdsm book unavailable");
    }
    let snaps = collected.snaps;
    if snaps.is_empty() {
        tracing::info!(
            strategy = %id,
            markets = persisted.universe.len(),
            "gdsm paper tick skipped: no usable books"
        );
        return Ok(());
    }
    let report = store::apply_snaps(pool, None, "worker", id, &snaps, now).await?;
    let trades: usize = snaps.iter().map(|snap| snap.trades.len()).sum();
    tracing::info!(
        strategy = %id,
        snaps = snaps.len(),
        trades,
        placed = report.placed.len(),
        fills = report.new_fills.len(),
        merges = report.new_merges.len(),
        notes = report.notes.len(),
        "gdsm paper tick"
    );
    Ok(())
}

async fn build_snap(
    client: &PublicClient,
    http: &reqwest::Client,
    data_api: &str,
    market: &ListedMarket,
    now: i64,
    prev_yes_mid: Option<Decimal>,
) -> Result<(MarketSnap, SnapTiming), String> {
    let books_started = Instant::now();
    let yes = to_book(client.order_book(&market.yes_token).await?);
    let no = to_book(client.order_book(&market.no_token).await?);
    let book_ms = books_started.elapsed().as_millis();
    let trades_started = Instant::now();
    let (trades, trade_error) = fetch_prints(
        http,
        data_api,
        &market.condition_id,
        &market.yes_token,
        &market.no_token,
    )
    .await;
    let trade_ms = trades_started.elapsed().as_millis();
    let timing = SnapTiming {
        condition_id: market.condition_id.clone(),
        book_ms,
        trade_ms,
        trades: trades.len(),
        trade_error,
    };
    let jump = match (prev_yes_mid, yes.microprice()) {
        (Some(prev), Some(mid)) => (mid - prev).abs(),
        _ => Decimal::ZERO,
    };
    let signed_flow: Decimal = trades
        .iter()
        .map(|print| {
            if print.leg == Leg::Yes {
                print.size
            } else {
                -print.size
            }
        })
        .sum();
    Ok((
        MarketSnap {
            condition_id: market.condition_id.clone(),
            event_group: market.event_group.clone(),
            title: market.title.clone(),
            yes_token: market.yes_token.clone(),
            no_token: market.no_token.clone(),
            liquidity_usd: visible_notional(&yes) + visible_notional(&no),
            yes,
            no,
            trades,
            data_ok: true,
            book_ts: now,
            jump,
            volatility: jump,
            neg_risk: market.neg_risk,
            closed: market.closed,
            resolved: false,
            end_ts: market.end_ts,
            tags: market.tags.clone(),
            binary: true,
            signed_flow,
        },
        timing,
    ))
}

fn visible_notional(book: &Book) -> Decimal {
    book.bids
        .iter()
        .chain(book.asks.iter())
        .map(|level| level.price * level.size)
        .sum()
}

fn to_book(book: crate::engine::OrderBook) -> Book {
    Book {
        bids: book
            .bids
            .into_iter()
            .map(|l| Level {
                price: l.price,
                size: l.size,
            })
            .collect(),
        asks: book
            .asks
            .into_iter()
            .map(|l| Level {
                price: l.price,
                size: l.size,
            })
            .collect(),
        tick_size: if book.tick > Decimal::ZERO {
            book.tick
        } else {
            Decimal::new(1, 2)
        },
    }
}

async fn fetch_prints(
    http: &reqwest::Client,
    data_api: &str,
    condition: &str,
    yes_token: &str,
    no_token: &str,
) -> (Vec<Print>, Option<String>) {
    let url = format!("{}/v2/trades", data_api.trim_end_matches('/'));
    // `token_id` is ignored by Data API v2 and returns an unfiltered tape.
    let response = match http
        .get(url)
        .query(&[("conditionId", condition), ("limit", "40")])
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => return (vec![], Some(err.to_string())),
    };
    if !response.status().is_success() {
        let status = response.status();
        tracing::info!(condition, status = %status, "gdsm public trades unavailable");
        return (vec![], Some(format!("HTTP {status}")));
    }
    let Ok(body) = response.json::<Value>().await else {
        return (vec![], Some("trades json".into()));
    };
    let rows = body
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in rows {
        if row.get("condition_id").and_then(|v| v.as_str()) != Some(condition) {
            continue;
        }
        let asset = json_id(row.get("token_id").or_else(|| row.get("asset")));
        let leg = if asset == yes_token {
            Leg::Yes
        } else if asset == no_token {
            Leg::No
        } else {
            continue;
        };
        let Some(price) = row.get("price").and_then(num) else {
            continue;
        };
        let Some(size) = row.get("size").and_then(num) else {
            continue;
        };
        let tx = row
            .get("transaction_hash")
            .or_else(|| row.get("transactionHash"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tx.is_empty() {
            continue;
        }
        let mut ts = row.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        if ts > 10_000_000_000 {
            ts /= 1000;
        }
        let aggressor = match row
            .get("side")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_uppercase())
            .as_deref()
        {
            Some("SELL") => super::engine::Aggressor::Sell,
            Some("BUY") => super::engine::Aggressor::Buy,
            _ => super::engine::Aggressor::Unknown,
        };
        out.push(Print {
            id: format!("{tx}:{asset}:{price}:{size}:{ts}"),
            leg,
            price,
            size,
            ts,
            aggressor,
        });
    }
    (out, None)
}

fn json_id(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn num(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => Decimal::from_str(s).ok(),
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

/// Inexpensive Gamma fields used only to rank which listings receive CLOB analysis.
/// Not persisted on `ListedMarket`.
#[derive(Clone, Debug)]
pub struct GammaRankMeta {
    pub liquidity_usd: Decimal,
    pub volume_24h_usd: Decimal,
    /// Missing when Gamma omits `spread`. Zero is a real tight spread.
    pub spread: Option<Decimal>,
    /// False only when Gamma explicitly says the book is not accepting orders.
    pub accepting_orders: bool,
}

impl Default for GammaRankMeta {
    fn default() -> Self {
        Self {
            liquidity_usd: Decimal::ZERO,
            volume_24h_usd: Decimal::ZERO,
            spread: None,
            accepting_orders: true,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GammaScan {
    pub listed: Vec<ListedMarket>,
    /// Parallel to `listed`. Empty when a caller built the scan without rank data.
    pub rank_meta: Vec<GammaRankMeta>,
    pub seen: u64,
    pub rejected: BTreeMap<String, u64>,
}

pub async fn scan_gamma(
    gamma_host: &str,
    cfg: &super::engine::GdsmConfig,
) -> Result<Vec<ListedMarket>, String> {
    Ok(scan_gamma_detail(gamma_host, cfg).await?.listed)
}

pub async fn scan_gamma_detail(
    gamma_host: &str,
    cfg: &super::engine::GdsmConfig,
) -> Result<GammaScan, String> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let now = Utc::now().timestamp();
    let mut found = GammaScan::default();
    let tags = if cfg.include_elections {
        vec!["geopolitics", "politics", "elections"]
    } else {
        vec!["geopolitics", "politics"]
    };
    for tag in tags {
        let url = format!(
            "{}/events?closed=false&limit=40&tag_slug={tag}",
            gamma_host.trim_end_matches('/')
        );
        let response = http.get(url).send().await.map_err(|e| e.to_string())?;
        if !response.status().is_success() {
            continue;
        }
        let body: Value = response.json().await.map_err(|e| e.to_string())?;
        let events = body.as_array().cloned().unwrap_or_default();
        for event in events {
            let event_tags = event_tag_slugs(&event);
            let group = event
                .get("slug")
                .and_then(|v| v.as_str())
                .unwrap_or("event")
                .to_string();
            let markets = event
                .get("markets")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for market in markets {
                found.seen += 1;
                match listed_from_gamma(&market, &event_tags, &group, cfg, now) {
                    Ok((row, meta)) => {
                        if !found
                            .listed
                            .iter()
                            .any(|m: &ListedMarket| m.condition_id == row.condition_id)
                        {
                            found.listed.push(row);
                            found.rank_meta.push(meta);
                        }
                    }
                    Err(reason) => {
                        *found.rejected.entry(reason).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    if cfg.all_binary {
        let url = format!(
            "{}/markets?closed=false&active=true&limit=100",
            gamma_host.trim_end_matches('/')
        );
        if let Ok(response) = http.get(url).send().await {
            if response.status().is_success() {
                if let Ok(body) = response.json::<Value>().await {
                    let markets = body
                        .as_array()
                        .cloned()
                        .or_else(|| body.get("data").and_then(|v| v.as_array()).cloned())
                        .unwrap_or_default();
                    for market in markets {
                        found.seen += 1;
                        let tags = event_tag_slugs(&market);
                        match listed_from_gamma(&market, &tags, "binary", cfg, now) {
                            Ok((row, meta)) => {
                                if !found
                                    .listed
                                    .iter()
                                    .any(|m: &ListedMarket| m.condition_id == row.condition_id)
                                {
                                    found.listed.push(row);
                                    found.rank_meta.push(meta);
                                }
                            }
                            Err(reason) => {
                                *found.rejected.entry(reason).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    debug_assert_eq!(found.listed.len(), found.rank_meta.len());
    Ok(found)
}

fn listed_from_gamma(
    market: &Value,
    tags: &[String],
    group: &str,
    cfg: &super::engine::GdsmConfig,
    now: i64,
) -> Result<(ListedMarket, GammaRankMeta), String> {
    let condition_id = market
        .get("conditionId")
        .and_then(|v| v.as_str())
        .ok_or("missing condition")?
        .to_string();
    let title = market
        .get("question")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let neg_risk = market
        .get("negRisk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let closed = market
        .get("closed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let end_raw = market.get("endDate").and_then(|v| v.as_str()).unwrap_or("");
    let end_ts = chrono::DateTime::parse_from_rfc3339(end_raw)
        .ok()
        .map(|d| d.timestamp())
        .unwrap_or(0);
    let tokens = json_list(market.get("clobTokenIds"));
    let outcomes = json_list(market.get("outcomes"));
    if tokens.len() != 2 || outcomes.len() != 2 {
        return Err("not a two-outcome market".into());
    }
    let yes_at = outcomes
        .iter()
        .position(|o| o.eq_ignore_ascii_case("yes"))
        .unwrap_or(0);
    let no_at = outcomes
        .iter()
        .position(|o| o.eq_ignore_ascii_case("no"))
        .unwrap_or(1);
    if yes_at == no_at {
        return Err("yes and no are not distinct".into());
    }
    screen_meta(
        &condition_id,
        tags,
        neg_risk,
        closed,
        false,
        true,
        end_ts,
        cfg,
        now,
    )?;
    let meta = gamma_rank_meta(market);
    Ok((
        ListedMarket {
            condition_id,
            event_group: group.into(),
            title,
            yes_token: tokens[yes_at].clone(),
            no_token: tokens[no_at].clone(),
            end_ts,
            tags: tags.to_vec(),
            neg_risk,
            closed,
        },
        meta,
    ))
}

fn gamma_rank_meta(market: &Value) -> GammaRankMeta {
    let accepting_orders = !explicitly_false(market, "acceptingOrders")
        && !explicitly_false(market, "enableOrderBook");
    GammaRankMeta {
        liquidity_usd: first_present_decimal(market, &["liquidityNum", "liquidity"]),
        volume_24h_usd: first_present_decimal(
            market,
            &["volume24hr", "volume24hrClob", "volumeNum", "volume"],
        ),
        spread: market
            .get("spread")
            .and_then(num)
            .filter(|d| *d >= Decimal::ZERO),
        accepting_orders,
    }
}

fn explicitly_false(market: &Value, key: &str) -> bool {
    matches!(market.get(key), Some(Value::Bool(false)))
}

/// First key that is present and numeric. A present zero stays zero so a dead
/// 24h volume does not fall through to lifetime volume.
fn first_present_decimal(market: &Value, keys: &[&str]) -> Decimal {
    for key in keys {
        if let Some(value) = market.get(*key) {
            if let Some(amount) = num(value) {
                return amount.max(Decimal::ZERO);
            }
        }
    }
    Decimal::ZERO
}

fn event_tag_slugs(event: &Value) -> Vec<String> {
    event
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|tags| {
            tags.iter()
                .filter_map(|t| {
                    t.get("slug")
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn json_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else { return vec![] };
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
    }
    if let Some(raw) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw) {
            return parsed;
        }
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn gamma_rank_uses_present_fields_and_keeps_a_zero_volume() {
        let market = serde_json::json!({
            "liquidityNum": "1500.25",
            "liquidity": "1",
            "volume24hr": "0",
            "volumeNum": "40",
            "spread": "0.02",
            "acceptingOrders": false,
            "enableOrderBook": true
        });
        let meta = gamma_rank_meta(&market);
        assert_eq!(meta.liquidity_usd, dec("1500.25"));
        assert_eq!(meta.volume_24h_usd, Decimal::ZERO);
        assert_eq!(meta.spread, Some(dec("0.02")));
        assert!(!meta.accepting_orders);
    }

    #[test]
    fn gamma_rank_prefers_recent_volume_and_assumes_tradable_when_flags_are_absent() {
        let market = serde_json::json!({
            "volume24hr": "80",
            "volume": "99999"
        });
        let meta = gamma_rank_meta(&market);
        assert_eq!(meta.volume_24h_usd, dec("80"));
        assert!(meta.accepting_orders);
        assert!(meta.spread.is_none());

        let closed_book = serde_json::json!({ "enableOrderBook": false });
        assert!(!gamma_rank_meta(&closed_book).accepting_orders);
    }
}
