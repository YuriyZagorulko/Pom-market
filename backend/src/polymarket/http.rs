use std::time::Duration;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{json, Value};

use super::{parse_activity_cashflows, parse_activity_payload, parse_order_book, RawTrade};
use crate::engine::OrderBook;
use crate::security::redact;

#[derive(Clone, Debug)]
pub struct BookFetch {
    pub book: OrderBook,
    pub timestamp_secs: Option<i64>,
    /// Venue clock at which this book was served uncached (HTTP `Date`). `None`
    /// when the venue gave no usable clock or the response came from a cache.
    pub served_at_secs: Option<i64>,
    /// Exact venue book clock in milliseconds, when present.
    pub timestamp_ms: Option<i64>,
    pub hash: Option<String>,
    /// Raw `cf-cache-status`, recorded for the observation trail.
    pub cache_status: Option<String>,
    /// Local wall clock (ms) when the request was sent and when the body was read.
    pub requested_at_ms: i64,
    pub completed_at_ms: i64,
    /// The venue sent a tick size with this book. `parse_order_book` fills a missing tick with
    /// 0.01 for its older callers; GDSM uses this flag to treat a missing tick as unknown.
    pub tick_reported: bool,
}

/// Books from one `POST /books` call, keyed by token id. A token the venue did
/// not return is simply absent; the caller decides how to fetch it instead.
#[derive(Clone, Debug, Default)]
pub struct BookBatch {
    pub books: std::collections::BTreeMap<String, BookFetch>,
    /// Rows for tokens that were not requested, or that did not parse.
    pub rejected_rows: usize,
}

struct ServedHeaders {
    served_at_secs: Option<i64>,
    cache_status: Option<String>,
}

fn served_headers(response: &reqwest::Response) -> ServedHeaders {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let cache_status = header("cf-cache-status");
    ServedHeaders {
        served_at_secs: super::parse::book_served_at_secs(
            header("date").as_deref(),
            cache_status.as_deref(),
            header("age").as_deref(),
        ),
        cache_status,
    }
}

fn book_fetch_from(
    body: &Value,
    served: &ServedHeaders,
    requested_at_ms: i64,
    completed_at_ms: i64,
) -> Option<BookFetch> {
    let book = parse_order_book(body)?;
    Some(BookFetch {
        timestamp_secs: super::parse::book_timestamp_secs(body),
        timestamp_ms: super::parse::book_timestamp_ms(body),
        hash: body
            .get("hash")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        served_at_secs: served.served_at_secs,
        cache_status: served.cache_status.clone(),
        requested_at_ms,
        completed_at_ms,
        tick_reported: body
            .get("tick_size")
            .or_else(|| body.get("tickSize"))
            .is_some_and(|v| !v.is_null()),
        book,
    })
}

/// Which public Polymarket host a read goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicHost {
    Clob,
    DataApi,
    Gamma,
}

#[derive(Clone)]
pub struct PublicClient {
    http: reqwest::Client,
    data_api: String,
    clob: String,
    gamma: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicProfile {
    pub wallet: String,
    pub positions: usize,
    pub value_usd: Option<Decimal>,
    pub last_trade_at: Option<DateTime<Utc>>,
    pub sample_titles: Vec<String>,
    pub error: Option<String>,
}

impl PublicClient {
    pub fn gamma_host(&self) -> &str {
        &self.gamma
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn new(data_api: String, clob: String, gamma: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("pommarket-copy-platform")
            .build()
            .expect("http client");
        Self {
            http,
            data_api,
            clob,
            gamma,
        }
    }

    async fn send_with_retry(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        let mut attempt = 0u32;
        loop {
            let prepared = request
                .try_clone()
                .ok_or_else(|| "data api request could not be retried".to_string())?;
            let response = prepared.send().await.map_err(|e| redact(&e.to_string()))?;
            let code = response.status().as_u16();
            if code != 429 && code != 503 || attempt >= 3 {
                return Ok(response);
            }
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1)
                .min(10);
            tokio::time::sleep(Duration::from_secs(retry_after)).await;
            attempt += 1;
        }
    }

    /// Read-only GET against one of the public hosts. Used for on-demand operator views
    /// (recent trades, price history, market metadata); never for order submission.
    pub async fn public_get_json(
        &self,
        host: PublicHost,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, String> {
        let base = match host {
            PublicHost::Clob => &self.clob,
            PublicHost::DataApi => &self.data_api,
            PublicHost::Gamma => &self.gamma,
        };
        let url = format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let response = self
            .http
            .get(url)
            .query(query)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        response.json().await.map_err(|e| redact(&e.to_string()))
    }

    pub async fn clob_ok(&self) -> Result<bool, String> {
        let url = format!("{}/ok", self.clob.trim_end_matches('/'));
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        Ok(response.status().is_success())
    }

    pub async fn order_book(&self, token_id: &str) -> Result<OrderBook, String> {
        Ok(self.order_book_with_time(token_id).await?.book)
    }

    /// Book plus the venue timestamp. `timestamp_secs` is `None` when the payload
    /// has no usable clock. Callers must not replace that with the local time.
    pub async fn order_book_with_time(&self, token_id: &str) -> Result<BookFetch, String> {
        self.order_book_timed(token_id, None).await
    }

    /// One book with an optional per-request timeout (the client default is 20 s).
    pub async fn order_book_timed(
        &self,
        token_id: &str,
        timeout: Option<Duration>,
    ) -> Result<BookFetch, String> {
        let url = format!("{}/book", self.clob.trim_end_matches('/'));
        let requested_at_ms = Utc::now().timestamp_millis();
        let mut request = self.http.get(url).query(&[("token_id", token_id)]);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await.map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("order book HTTP {}", response.status()));
        }
        let served = served_headers(&response);
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let completed_at_ms = Utc::now().timestamp_millis();
        book_fetch_from(&body, &served, requested_at_ms, completed_at_ms)
            .ok_or_else(|| "order book response was not usable".to_string())
    }

    /// Many books in one `POST /books` request. Rows are matched to the request by
    /// `asset_id` (the venue does not keep request order). Two rows for one token
    /// keep the newer venue clock, so an older row never replaces a newer one.
    pub async fn order_books_batch(
        &self,
        token_ids: &[String],
        timeout: Duration,
    ) -> Result<BookBatch, String> {
        let url = format!("{}/books", self.clob.trim_end_matches('/'));
        let wanted: std::collections::BTreeSet<&str> =
            token_ids.iter().map(String::as_str).collect();
        let payload: Vec<Value> = token_ids
            .iter()
            .map(|token| json!({ "token_id": token }))
            .collect();
        let requested_at_ms = Utc::now().timestamp_millis();
        let response = self
            .http
            .post(url)
            .timeout(timeout)
            .json(&payload)
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("order books HTTP {}", response.status()));
        }
        let served = served_headers(&response);
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let completed_at_ms = Utc::now().timestamp_millis();
        let rows = body
            .as_array()
            .ok_or_else(|| "order books response was not a list".to_string())?;
        let mut batch = BookBatch::default();
        for row in rows {
            let asset = match row.get("asset_id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if !wanted.contains(asset.as_str()) {
                batch.rejected_rows += 1;
                continue;
            }
            let Some(fetch) = book_fetch_from(row, &served, requested_at_ms, completed_at_ms)
            else {
                batch.rejected_rows += 1;
                continue;
            };
            let keep = match batch.books.get(&asset) {
                Some(existing) => {
                    fetch.timestamp_ms.unwrap_or(0) > existing.timestamp_ms.unwrap_or(0)
                }
                None => true,
            };
            if keep {
                batch.books.insert(asset, fetch);
            }
        }
        Ok(batch)
    }

    pub async fn fee_schedule(&self, token_id: &str) -> Option<crate::engine::FeeSchedule> {
        let market = self.market_by_token(token_id).await?;
        parse_market_fee(&market)
    }

    /// Leader CLOB trades (`/v2/trades`). Unlike `/v2/activity`, this includes SELL for
    /// high-volume wallets where activity pagination is BUY-heavy.
    pub async fn trades_page(
        &self,
        wallet: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<RawTrade>, Option<String>), String> {
        let base = self.data_api.trim_end_matches('/');
        let url = format!("{base}/v2/trades");
        let mut request = self
            .http
            .get(url)
            .query(&[("user", wallet), ("limit", "100")]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let response = self.send_with_retry(request).await?;
        if !response.status().is_success() {
            return Err(format!("data api trades HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let trades = parse_activity_payload(&body, "data_api");
        let next = body
            .pointer("/pagination/next_cursor")
            .or_else(|| body.get("next_cursor"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok((trades, next))
    }

    pub async fn activity_page(
        &self,
        wallet: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<RawTrade>, Option<String>), String> {
        let (body, next) = self.fetch_activity_body(wallet, cursor).await?;
        Ok((parse_activity_payload(&body, "data_api"), next))
    }

    pub async fn activity_cashflows_page(
        &self,
        wallet: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<super::RawCashflow>, Option<String>), String> {
        let (body, next) = self.fetch_activity_body(wallet, cursor).await?;
        Ok((parse_activity_cashflows(&body, "data_api_activity"), next))
    }

    async fn fetch_activity_body(
        &self,
        wallet: &str,
        cursor: Option<&str>,
    ) -> Result<(Value, Option<String>), String> {
        let base = self.data_api.trim_end_matches('/');
        let url = format!("{base}/v2/activity");
        let mut request = self
            .http
            .get(url)
            .query(&[("user", wallet), ("limit", "100")]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let response = self.send_with_retry(request).await?;
        if response.status().as_u16() == 410 || response.status().as_u16() == 404 {
            return Ok((serde_json::json!({"data": []}), None));
        }
        if !response.status().is_success() {
            return Err(format!("data api HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let next = body
            .pointer("/pagination/next_cursor")
            .or_else(|| body.get("next_cursor"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok((body, next))
    }

    async fn activity_fallback(
        &self,
        wallet: &str,
    ) -> Result<(Vec<RawTrade>, Option<String>), String> {
        let url = format!("{}/v2/trades", self.data_api.trim_end_matches('/'));
        let response = self
            .http
            .get(url)
            .query(&[("user", wallet), ("limit", "100")])
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("data api trades HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        Ok((parse_activity_payload(&body, "data_api"), None))
    }

    pub async fn profile_for_registration(&self, wallet: &str) -> PublicProfile {
        match tokio::time::timeout(Duration::from_secs(8), self.profile(wallet)).await {
            Ok(profile) => profile,
            Err(_) => PublicProfile {
                wallet: wallet.to_string(),
                positions: 0,
                value_usd: None,
                last_trade_at: None,
                sample_titles: Vec::new(),
                error: Some(
                    "initial Polymarket profile sync timed out; wallet was added and monitoring can continue"
                        .into(),
                ),
            },
        }
    }

    pub async fn profile(&self, wallet: &str) -> PublicProfile {
        let positions_url = format!("{}/v2/positions", self.data_api.trim_end_matches('/'));
        let value_url = format!("{}/v2/value", self.data_api.trim_end_matches('/'));
        let positions: Value = match self
            .http
            .get(&positions_url)
            .query(&[("user", wallet)])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => resp.json().await.unwrap_or(json!([])),
            Ok(resp) => {
                return PublicProfile {
                    wallet: wallet.to_string(),
                    positions: 0,
                    value_usd: None,
                    last_trade_at: None,
                    sample_titles: Vec::new(),
                    error: Some(format!("positions HTTP {}", resp.status())),
                };
            }
            Err(err) => {
                return PublicProfile {
                    wallet: wallet.to_string(),
                    positions: 0,
                    value_usd: None,
                    last_trade_at: None,
                    sample_titles: Vec::new(),
                    error: Some(redact(&err.to_string())),
                };
            }
        };
        let rows = positions
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .or_else(|| positions.as_array().cloned())
            .unwrap_or_default();
        let titles = rows
            .iter()
            .filter_map(|row| {
                row.get("title")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .take(5)
            .collect();
        let value_usd = match self
            .http
            .get(&value_url)
            .query(&[("user", wallet)])
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                resp.json::<Value>().await.ok().and_then(|v| {
                    let node = v.get("data").unwrap_or(&v);
                    node.get("value").and_then(json_decimal)
                })
            }
            _ => None,
        };
        let (trades, _) = self
            .activity_page(wallet, None)
            .await
            .unwrap_or((Vec::new(), None));
        PublicProfile {
            wallet: wallet.to_string(),
            positions: rows.len(),
            value_usd,
            last_trade_at: trades.iter().map(|t| t.event_ts).max(),
            sample_titles: titles,
            error: None,
        }
    }

    pub async fn market_by_token(&self, token_id: &str) -> Option<Value> {
        let url = format!("{}/markets", self.gamma.trim_end_matches('/'));
        let response = self
            .http
            .get(url)
            .query(&[("clob_token_ids", token_id), ("limit", "1")])
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body: Value = response.json().await.ok()?;
        body.as_array().and_then(|rows| rows.first().cloned())
    }

    pub async fn polygon_logs(
        &self,
        rpc: &str,
        address: &str,
        topic0: &str,
        from_block: u64,
        to_block: u64,
    ) -> Result<Vec<Value>, String> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_getLogs",
            "params": [{
                "address": address,
                "fromBlock": format!("0x{from_block:x}"),
                "toBlock": format!("0x{to_block:x}"),
                "topics": [topic0]
            }]
        });
        let response = self
            .http
            .post(rpc)
            .json(&body)
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        let payload: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        if let Some(error) = payload.get("error") {
            return Err(redact(&error.to_string()));
        }
        Ok(payload
            .get("result")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// `GET /v2/value` — open position mark value (excludes free collateral).
    pub async fn portfolio_value_usd(&self, proxy_wallet: &str) -> Result<Decimal, String> {
        let url = format!("{}/v2/value", self.data_api.trim_end_matches('/'));
        let response = self
            .http
            .get(&url)
            .query(&[("user", proxy_wallet)])
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("data api value HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let node = body.get("data").unwrap_or(&body);
        node.get("value")
            .and_then(json_decimal)
            .ok_or_else(|| "value field missing".into())
    }

    /// Sum `current_value` on combo positions when present.
    pub async fn combo_positions_value_usd(&self, proxy_wallet: &str) -> Result<Decimal, String> {
        let url = format!(
            "{}/v2/positions/combos",
            self.data_api.trim_end_matches('/')
        );
        let response = self
            .http
            .get(&url)
            .query(&[("user", proxy_wallet), ("limit", "100")])
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if !response.status().is_success() {
            return Err(format!("data api combos HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        let rows = body
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let sum = rows
            .iter()
            .filter_map(|row| row.get("current_value").and_then(json_decimal))
            .fold(Decimal::ZERO, |a, b| a + b);
        Ok(sum.round_dp(8))
    }

    /// CLOB market metadata including resolution (`tokens[].winner`, `closed`).
    /// `GET /v2/user-stats?user=`
    pub async fn user_stats(&self, wallet: &str) -> Result<Value, String> {
        let url = format!("{}/v2/user-stats", self.data_api.trim_end_matches('/'));
        let response = self
            .send_with_retry(self.http.get(url).query(&[("user", wallet)]))
            .await?;
        if !response.status().is_success() {
            return Err(format!("data api user-stats HTTP {}", response.status()));
        }
        response.json().await.map_err(|e| redact(&e.to_string()))
    }

    /// `GET /v2/user-pnl?user=&interval=`
    pub async fn user_pnl_series(&self, wallet: &str, interval: &str) -> Result<Value, String> {
        let url = format!("{}/v2/user-pnl", self.data_api.trim_end_matches('/'));
        let response = self
            .send_with_retry(
                self.http
                    .get(url)
                    .query(&[("user", wallet), ("interval", interval)]),
            )
            .await?;
        if !response.status().is_success() {
            return Err(format!("data api user-pnl HTTP {}", response.status()));
        }
        response.json().await.map_err(|e| redact(&e.to_string()))
    }

    /// `GET /v2/user-volume?user=`
    pub async fn user_volume(&self, wallet: &str) -> Result<Value, String> {
        let url = format!("{}/v2/user-volume", self.data_api.trim_end_matches('/'));
        let response = self
            .send_with_retry(self.http.get(url).query(&[("user", wallet)]))
            .await?;
        if !response.status().is_success() {
            return Err(format!("data api user-volume HTTP {}", response.status()));
        }
        response.json().await.map_err(|e| redact(&e.to_string()))
    }

    /// Open positions with mark and PnL fields (`/v2/positions`).
    pub async fn positions_v2(&self, wallet: &str) -> Result<Vec<Value>, String> {
        let url = format!("{}/v2/positions", self.data_api.trim_end_matches('/'));
        let response = self
            .send_with_retry(self.http.get(url).query(&[("user", wallet)]))
            .await?;
        if !response.status().is_success() {
            return Err(format!("data api positions HTTP {}", response.status()));
        }
        let body: Value = response.json().await.map_err(|e| redact(&e.to_string()))?;
        Ok(body
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn market_by_condition_id(&self, condition_id: &str) -> Result<Value, String> {
        let cid = condition_id.trim();
        if cid.is_empty() {
            return Err("condition_id missing".into());
        }
        let url = format!("{}/markets/{}", self.clob.trim_end_matches('/'), cid);
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| redact(&e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err("market HTTP 404 Not Found".into());
        }
        if !response.status().is_success() {
            return Err(format!("market HTTP {}", response.status()));
        }
        response.json().await.map_err(|e| redact(&e.to_string()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarketResolutionKind {
    Active,
    ClosedPending,
    Win,
    Loss,
    RefundHalf,
}

#[derive(Clone, Debug)]
pub struct MarketResolution {
    pub kind: MarketResolutionKind,
    pub payout_per_share: Decimal,
    pub winning_outcome: Option<String>,
}

/// Resolve payout for a held outcome token from CLOB market JSON.
pub fn resolution_for_token(
    market: &Value,
    token_id: &str,
    held_outcome: Option<&str>,
) -> MarketResolution {
    let closed = market
        .get("closed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tokens = market
        .get("tokens")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if tokens.is_empty() {
        return MarketResolution {
            kind: if closed {
                MarketResolutionKind::ClosedPending
            } else {
                MarketResolutionKind::Active
            },
            payout_per_share: Decimal::ZERO,
            winning_outcome: None,
        };
    }
    let ours = tokens.iter().find(|t| {
        t.get("token_id")
            .and_then(|v| v.as_str())
            .map(|id| id == token_id)
            .unwrap_or(false)
    });
    let winner_set = tokens
        .iter()
        .any(|t| t.get("winner").and_then(|v| v.as_bool()) == Some(true));
    if !closed {
        return MarketResolution {
            kind: MarketResolutionKind::Active,
            payout_per_share: Decimal::ZERO,
            winning_outcome: None,
        };
    }
    if !winner_set {
        let half = tokens.iter().all(|t| {
            t.get("price")
                .and_then(json_decimal)
                .map(|p| (p - Decimal::new(5, 1)).abs() <= Decimal::new(1, 2))
                .unwrap_or(false)
        });
        if half {
            return MarketResolution {
                kind: MarketResolutionKind::RefundHalf,
                payout_per_share: Decimal::new(5, 1),
                winning_outcome: None,
            };
        }
        return MarketResolution {
            kind: MarketResolutionKind::ClosedPending,
            payout_per_share: Decimal::ZERO,
            winning_outcome: None,
        };
    }
    let win_token = tokens
        .iter()
        .find(|t| t.get("winner").and_then(|v| v.as_bool()) == Some(true));
    let winning_outcome = win_token
        .and_then(|t| t.get("outcome").and_then(|v| v.as_str()))
        .map(str::to_string);
    let we_won = ours
        .and_then(|t| t.get("winner").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let _ = held_outcome;
    if we_won {
        return MarketResolution {
            kind: MarketResolutionKind::Win,
            payout_per_share: Decimal::ONE,
            winning_outcome,
        };
    }
    MarketResolution {
        kind: MarketResolutionKind::Loss,
        payout_per_share: Decimal::ZERO,
        winning_outcome,
    }
}

pub fn parse_market_fee(market: &Value) -> Option<crate::engine::FeeSchedule> {
    let enabled = market.get("feesEnabled").and_then(|v| v.as_bool());
    if enabled == Some(false) {
        return Some(crate::engine::FeeSchedule {
            fees_enabled: false,
            rate: Decimal::ZERO,
            exponent: 1,
            taker_only: true,
            rebate_rate: None,
            source: "gamma.feesDisabled".into(),
        });
    }
    let schedule = market.get("feeSchedule")?;
    let rate = schedule.get("rate").and_then(json_decimal)?;
    let exponent = schedule
        .get("exponent")
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u32;
    let taker_only = schedule
        .get("takerOnly")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let rebate_rate = schedule.get("rebateRate").and_then(json_decimal);
    Some(crate::engine::FeeSchedule {
        fees_enabled: enabled.unwrap_or(true),
        rate,
        exponent,
        taker_only,
        rebate_rate,
        source: "gamma.feeSchedule".into(),
    })
}

pub fn fee_rate_from_raw(raw: Decimal) -> Decimal {
    if raw > Decimal::ONE {
        raw / Decimal::from(10_000)
    } else {
        raw
    }
}

fn json_decimal(value: &Value) -> Option<Decimal> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.to_string().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_fee_bps_are_not_used_as_a_multiplier() {
        assert_eq!(
            fee_rate_from_raw(Decimal::from(1000))
                .normalize()
                .to_string(),
            "0.1"
        );
        let market = json!({
            "feesEnabled": true,
            "feeSchedule": {"exponent": 1, "rate": 0.07, "takerOnly": true, "rebateRate": 0.2}
        });
        let parsed = parse_market_fee(&market).unwrap();
        assert_eq!(parsed.rate, Decimal::new(7, 2));
        assert!(parsed.taker_only);
        assert!(parse_market_fee(&json!({"feesEnabled": true})).is_none());
    }

    #[test]
    fn fees_disabled_is_known_zero_schedule() {
        let market = json!({"feesEnabled": false, "feeSchedule": null});
        let parsed = parse_market_fee(&market).unwrap();
        assert!(!parsed.fees_enabled);
        assert_eq!(parsed.rate, Decimal::ZERO);
        assert_eq!(parsed.source, "gamma.feesDisabled");
    }
}
