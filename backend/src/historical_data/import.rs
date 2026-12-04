//! Resolve Polymarket URLs via Gamma / CLOB and upsert catalog rows with N outcomes.

use serde::Serialize;
use serde_json::Value;

use crate::clob_capture::{replace_watch_outcomes, upsert_watch, WatchOutcome};
use crate::db::Tx;
use crate::polymarket::http::PublicClient;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OutcomeToken {
    pub index: i32,
    pub name: String,
    pub token_id: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ResolvedMarket {
    pub condition_id: String,
    pub yes_token_id: String,
    pub no_token_id: Option<String>,
    pub question: Option<String>,
    pub market_slug: Option<String>,
    pub event_slug: Option<String>,
    pub gamma_event_id: Option<String>,
    pub end_ts_ms: Option<i64>,
    pub category: Option<String>,
    pub icon_url: Option<String>,
    pub neg_risk: bool,
    pub outcomes: Vec<OutcomeToken>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ImportPreview {
    pub reference_type: String,
    pub reference: String,
    pub event_title: Option<String>,
    pub event_slug: Option<String>,
    pub market_count: usize,
    pub outcome_count: usize,
    pub markets: Vec<ResolvedMarket>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ImportApplyResult {
    pub created: usize,
    pub updated: usize,
    pub market_count: usize,
    pub outcome_count: usize,
    pub market_ids: Vec<uuid::Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceKind {
    ConditionId,
    EventUrl,
    MarketUrl,
    BareSlug,
}

pub fn reference_kind(raw: &str) -> ReferenceKind {
    let trimmed = raw.trim();
    if trimmed.starts_with("0x") && trimmed.len() >= 10 {
        return ReferenceKind::ConditionId;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("/event/") {
        return ReferenceKind::EventUrl;
    }
    if lower.contains("/market/") || lower.contains("/sports/") {
        return ReferenceKind::MarketUrl;
    }
    ReferenceKind::BareSlug
}

pub async fn preview_polymarket_import(
    client: &PublicClient,
    raw: &str,
) -> Result<ImportPreview, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("paste a Polymarket market or event URL".into());
    }
    match reference_kind(trimmed) {
        ReferenceKind::ConditionId => {
            let market = resolve_condition(client, trimmed).await?;
            Ok(summary(trimmed, "condition", None, None, vec![market]))
        }
        ReferenceKind::EventUrl => {
            let slug = extract_slug(trimmed)?;
            let (event, markets) = fetch_event_markets(client, &slug).await?;
            let title = event
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Ok(summary(trimmed, "event", title, Some(slug), markets))
        }
        ReferenceKind::MarketUrl => {
            let slug = extract_slug(trimmed)?;
            let market = fetch_market_by_slug(client, &slug).await?;
            Ok(summary(trimmed, "market", None, None, vec![market]))
        }
        ReferenceKind::BareSlug => {
            if let Ok(market) = fetch_market_by_slug(client, trimmed).await {
                return Ok(summary(trimmed, "market", None, None, vec![market]));
            }
            let slug = extract_slug(trimmed)?;
            let (event, markets) = fetch_event_markets(client, &slug).await?;
            let title = event
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Ok(summary(trimmed, "event", title, Some(slug), markets))
        }
    }
}

pub async fn apply_polymarket_import(
    tx: &mut Tx<'_>,
    preview: &ImportPreview,
) -> Result<ImportApplyResult, String> {
    if preview.markets.is_empty() {
        return Err("nothing to import".into());
    }
    let mut created = 0usize;
    let mut updated = 0usize;
    let mut market_ids = Vec::new();
    for market in &preview.markets {
        validate_market_complete(market)?;
        let (yes, no) = legacy_pair_tokens(market);
        if yes.is_empty() {
            return Err(format!(
                "market {} has no outcome tokens",
                market.condition_id
            ));
        }
        let event_title = market
            .gamma_event_id
            .is_some()
            .then(|| preview.event_title.as_deref())
            .flatten();
        let (id, fresh) = upsert_watch(
            tx,
            &market.condition_id,
            &yes,
            no.as_deref(),
            market.question.as_deref(),
            market.market_slug.as_deref(),
            market.event_slug.as_deref(),
            market.gamma_event_id.as_deref(),
            event_title,
            market.end_ts_ms,
            market.category.as_deref(),
            market.icon_url.as_deref(),
        )
        .await?;
        let stored: Vec<WatchOutcome> = market
            .outcomes
            .iter()
            .map(|o| WatchOutcome {
                index: o.index,
                name: o.name.clone(),
                token_id: o.token_id.clone(),
            })
            .collect();
        replace_watch_outcomes(tx, id, &market.condition_id, &stored).await?;
        if fresh {
            created += 1;
        } else {
            updated += 1;
        }
        market_ids.push(id);
    }
    Ok(ImportApplyResult {
        created,
        updated,
        market_count: preview.market_count,
        outcome_count: preview.outcome_count,
        market_ids,
    })
}

/// Backward-compatible single-market resolver (binary-focused errors preserved for old callers).
pub async fn resolve_polymarket_ref(
    client: &PublicClient,
    raw: &str,
) -> Result<ResolvedMarket, String> {
    let preview = preview_polymarket_import(client, raw).await?;
    if preview.markets.len() != 1 {
        return Err(format!(
            "reference resolved to {} markets; use unified import for events",
            preview.markets.len()
        ));
    }
    Ok(preview.markets.into_iter().next().unwrap())
}

fn summary(
    reference: &str,
    reference_type: &str,
    event_title: Option<String>,
    event_slug: Option<String>,
    markets: Vec<ResolvedMarket>,
) -> ImportPreview {
    let outcome_count = markets.iter().map(|m| m.outcomes.len()).sum();
    ImportPreview {
        reference_type: reference_type.into(),
        reference: reference.into(),
        event_title,
        event_slug,
        market_count: markets.len(),
        outcome_count,
        markets,
    }
}

fn validate_market_complete(market: &ResolvedMarket) -> Result<(), String> {
    if !market.condition_id.starts_with("0x") {
        return Err(format!(
            "market {} missing condition id",
            market.question.as_deref().unwrap_or("?")
        ));
    }
    if market.outcomes.is_empty() {
        return Err("market has no outcomes".into());
    }
    for outcome in &market.outcomes {
        if outcome.token_id.is_empty() {
            return Err(format!("outcome {} missing token id", outcome.name));
        }
    }
    Ok(())
}

pub fn legacy_pair_tokens(market: &ResolvedMarket) -> (String, Option<String>) {
    let yes = market
        .outcomes
        .iter()
        .find(|o| o.name.eq_ignore_ascii_case("yes"))
        .map(|o| o.token_id.clone());
    let no = market
        .outcomes
        .iter()
        .find(|o| o.name.eq_ignore_ascii_case("no"))
        .map(|o| o.token_id.clone());
    if let (Some(y), Some(n)) = (yes, no) {
        return (y, Some(n));
    }
    if market.outcomes.len() >= 2 {
        return (
            market.outcomes[0].token_id.clone(),
            Some(market.outcomes[1].token_id.clone()),
        );
    }
    (market.outcomes[0].token_id.clone(), None)
}

async fn resolve_condition(
    client: &PublicClient,
    condition_id: &str,
) -> Result<ResolvedMarket, String> {
    let market = client.market_by_condition_id(condition_id).await?;
    parse_clob_market(&market, None, None)
}

async fn fetch_market_by_slug(client: &PublicClient, slug: &str) -> Result<ResolvedMarket, String> {
    let url = format!("{}/markets", client.gamma_host().trim_end_matches('/'));
    let response = client
        .http_client()
        .get(url)
        .query(&[("slug", slug), ("limit", "5")])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("gamma markets HTTP {}", response.status()));
    }
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    let rows = body.as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return Err(format!("no market found for slug {slug}"));
    }
    if rows.len() > 1 {
        return Err(format!(
            "slug {slug} matches {} markets; use a full market URL",
            rows.len()
        ));
    }
    parse_gamma_market(&rows[0], None, None)
}

async fn fetch_event_markets(
    client: &PublicClient,
    slug: &str,
) -> Result<(Value, Vec<ResolvedMarket>), String> {
    let url = format!("{}/events", client.gamma_host().trim_end_matches('/'));
    let response = client
        .http_client()
        .get(url)
        .query(&[("slug", slug), ("limit", "3")])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("gamma events HTTP {}", response.status()));
    }
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    let events = body.as_array().cloned().unwrap_or_default();
    let event = events
        .first()
        .ok_or_else(|| format!("no event found for slug {slug}"))?
        .clone();
    let event_slug = event
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let event_id = event.get("id").and_then(json_string);
    let nested = event
        .get("markets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if nested.is_empty() {
        return Err(format!("event {slug} has no markets"));
    }
    let event_icon = gamma_icon_url(&event);
    let mut markets = Vec::with_capacity(nested.len());
    let mut errors = Vec::new();
    for item in nested {
        match parse_gamma_market(&item, event_slug.as_deref(), event_id.as_deref()) {
            Ok(mut m) => {
                if m.icon_url.is_none() {
                    m.icon_url = event_icon.clone();
                }
                markets.push(m);
            }
            Err(err) => errors.push(err),
        }
    }
    if markets.is_empty() {
        return Err(format!(
            "event {slug}: no valid markets ({})",
            errors.join("; ")
        ));
    }
    if !errors.is_empty() {
        return Err(format!(
            "event {slug} has incomplete markets: {}",
            errors.join("; ")
        ));
    }
    Ok((event, markets))
}

fn parse_gamma_market(
    market: &Value,
    event_slug: Option<&str>,
    event_id: Option<&str>,
) -> Result<ResolvedMarket, String> {
    let condition_id = market
        .get("conditionId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "gamma response missing conditionId".to_string())?;
    let outcomes = parse_outcomes(market)?;
    if outcomes.is_empty() {
        return Err("market has no outcomes".into());
    }
    let (yes_token_id, no_token_id) = legacy_pair_tokens(&ResolvedMarket {
        condition_id: condition_id.into(),
        yes_token_id: String::new(),
        no_token_id: None,
        question: market
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        market_slug: market
            .get("slug")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        event_slug: event_slug.map(str::to_string),
        gamma_event_id: event_id.map(str::to_string),
        end_ts_ms: parse_end_ts(market),
        category: market
            .get("category")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        icon_url: gamma_icon_url(market),
        neg_risk: market
            .get("negRisk")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        outcomes: outcomes.clone(),
    });
    Ok(ResolvedMarket {
        condition_id: condition_id.into(),
        yes_token_id,
        no_token_id,
        question: market
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        market_slug: market
            .get("slug")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        event_slug: event_slug.map(str::to_string),
        gamma_event_id: event_id.map(str::to_string),
        end_ts_ms: parse_end_ts(market),
        category: market
            .get("category")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        icon_url: gamma_icon_url(market),
        neg_risk: market
            .get("negRisk")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        outcomes,
    })
}

fn parse_clob_market(
    market: &Value,
    event_slug: Option<&str>,
    event_id: Option<&str>,
) -> Result<ResolvedMarket, String> {
    let condition_id = market
        .get("condition_id")
        .or_else(|| market.get("conditionId"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "CLOB market missing condition_id".to_string())?;
    let mut outcomes = Vec::new();
    if let Some(tokens) = market.get("tokens").and_then(|v| v.as_array()) {
        for (index, token) in tokens.iter().enumerate() {
            let token_id = token.get("token_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = token.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
            if token_id.is_empty() {
                continue;
            }
            outcomes.push(OutcomeToken {
                index: index as i32,
                name: name.to_string(),
                token_id: token_id.to_string(),
            });
        }
    }
    if outcomes.is_empty() {
        return Err("CLOB market response does not list outcome tokens".into());
    }
    let neg_risk = market
        .get("neg_risk")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let draft = ResolvedMarket {
        condition_id: condition_id.into(),
        yes_token_id: String::new(),
        no_token_id: None,
        question: market
            .get("question")
            .or_else(|| market.get("title"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        market_slug: market
            .get("market_slug")
            .or_else(|| market.get("slug"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        event_slug: event_slug.map(str::to_string),
        gamma_event_id: event_id.map(str::to_string),
        end_ts_ms: market
            .get("end_date_iso")
            .and_then(|v| v.as_str())
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|d| d.timestamp_millis()),
        category: None,
        icon_url: gamma_icon_url(market),
        neg_risk,
        outcomes: outcomes.clone(),
    };
    let (yes_token_id, no_token_id) = legacy_pair_tokens(&draft);
    Ok(ResolvedMarket {
        yes_token_id,
        no_token_id,
        ..draft
    })
}

fn parse_outcomes(market: &Value) -> Result<Vec<OutcomeToken>, String> {
    let tokens = json_token_list(market.get("clobTokenIds"));
    let outcomes = json_token_list(market.get("outcomes"));
    if tokens.len() != outcomes.len() {
        return Err(format!(
            "outcomes ({}) and clobTokenIds ({}) length mismatch",
            outcomes.len(),
            tokens.len()
        ));
    }
    if tokens.is_empty() {
        return Err("market has no clobTokenIds".into());
    }
    Ok(tokens
        .into_iter()
        .zip(outcomes.into_iter())
        .enumerate()
        .map(|(index, (token_id, name))| OutcomeToken {
            index: index as i32,
            name,
            token_id,
        })
        .collect())
}

/// Gamma uses `icon` and `image` with the same URL in practice (confirmed on live API).
fn gamma_icon_url(value: &Value) -> Option<String> {
    value
        .get("icon")
        .or_else(|| value.get("image"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.starts_with("http"))
        .map(str::to_string)
}

pub async fn backfill_watchlist_icons(
    client: &PublicClient,
    tx: &mut Tx<'_>,
    max_events: usize,
    max_standalone_markets: usize,
) -> Result<u32, String> {
    let mut updated = 0u32;
    let event_slugs: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT event_slug FROM clob_capture_watchlist
         WHERE removed_at IS NULL AND icon_url IS NULL
           AND event_slug IS NOT NULL AND btrim(event_slug) <> ''
         ORDER BY event_slug
         LIMIT $1",
    )
    .bind(max_events as i64)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    for slug in event_slugs {
        let (_, markets) = fetch_event_markets(client, &slug).await?;
        for market in markets {
            if let Some(url) = market.icon_url.as_deref() {
                updated += patch_icon_url(tx, &market.condition_id, url).await?;
            }
        }
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT condition_id, market_slug FROM clob_capture_watchlist
         WHERE removed_at IS NULL AND icon_url IS NULL
           AND market_slug IS NOT NULL AND btrim(market_slug) <> ''
         ORDER BY created_at
         LIMIT $1",
    )
    .bind(max_standalone_markets as i64)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    for (condition_id, slug) in rows {
        if let Ok(market) = fetch_market_by_slug(client, &slug).await {
            if let Some(url) = market.icon_url.as_deref() {
                updated += patch_icon_url(tx, &condition_id, url).await?;
            }
        }
    }
    Ok(updated)
}

async fn patch_icon_url(
    tx: &mut Tx<'_>,
    condition_id: &str,
    icon_url: &str,
) -> Result<u32, String> {
    let result = sqlx::query(
        "UPDATE clob_capture_watchlist SET icon_url = $2
         WHERE condition_id = $1 AND removed_at IS NULL AND icon_url IS NULL",
    )
    .bind(condition_id)
    .bind(icon_url)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(result.rows_affected() as u32)
}

fn parse_end_ts(market: &Value) -> Option<i64> {
    market
        .get("endDate")
        .or_else(|| market.get("endDateIso"))
        .and_then(|v| v.as_str())
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|d| d.timestamp_millis())
}

fn json_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn extract_slug(raw: &str) -> Result<String, String> {
    if !raw.contains('/') && !raw.contains('.') {
        return Ok(raw.to_lowercase());
    }
    let segments: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    for window in segments.windows(2) {
        if matches!(window[0], "event" | "market" | "sports") {
            let slug = window[1].split('?').next().unwrap_or(window[1]);
            if !slug.is_empty() {
                return Ok(slug.to_lowercase());
            }
        }
    }
    if let Some(last) = segments.last() {
        let slug = last.split('?').next().unwrap_or(last);
        if !slug.is_empty() && !slug.contains('.') {
            return Ok(slug.to_lowercase());
        }
    }
    Err("could not extract a Polymarket slug from the URL".into())
}

fn json_token_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else { return vec![] };
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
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
    use serde_json::json;

    #[test]
    fn slug_from_event_url() {
        let slug = extract_slug("https://polymarket.com/event/fed-decision-in-october").unwrap();
        assert_eq!(slug, "fed-decision-in-october");
        assert_eq!(
            reference_kind("https://polymarket.com/event/foo"),
            ReferenceKind::EventUrl
        );
    }

    #[test]
    fn slug_from_market_url() {
        let slug = extract_slug("https://polymarket.com/market/some-market").unwrap();
        assert_eq!(slug, "some-market");
        assert_eq!(
            reference_kind("https://polymarket.com/market/bar"),
            ReferenceKind::MarketUrl
        );
    }

    #[test]
    fn parse_gamma_three_outcomes() {
        let market = json!({
            "conditionId": "0xabc",
            "question": "Who wins?",
            "clobTokenIds": ["t1", "t2", "t3"],
            "outcomes": ["Alice", "Bob", "Carol"],
            "negRisk": true
        });
        let parsed = parse_gamma_market(&market, Some("evt"), Some("99")).unwrap();
        assert_eq!(parsed.outcomes.len(), 3);
        assert_eq!(parsed.outcomes[1].name, "Bob");
        assert_eq!(parsed.yes_token_id, "t1");
        assert_eq!(parsed.no_token_id.as_deref(), Some("t2"));
    }

    #[test]
    fn parse_gamma_icon_url() {
        let market = json!({
            "conditionId": "0xabc",
            "clobTokenIds": ["yes-id", "no-id"],
            "outcomes": ["Yes", "No"],
            "image": "https://polymarket-upload.s3.us-east-2.amazonaws.com/sample.jpg",
        });
        let parsed = parse_gamma_market(&market, None, None).unwrap();
        assert_eq!(
            parsed.icon_url.as_deref(),
            Some("https://polymarket-upload.s3.us-east-2.amazonaws.com/sample.jpg")
        );
    }

    #[test]
    fn parse_gamma_binary_yes_no() {
        let market = json!({
            "conditionId": "0xabc",
            "clobTokenIds": ["yes-id", "no-id"],
            "outcomes": ["Yes", "No"]
        });
        let parsed = parse_gamma_market(&market, None, None).unwrap();
        assert_eq!(parsed.yes_token_id, "yes-id");
        assert_eq!(parsed.no_token_id.as_deref(), Some("no-id"));
    }

    #[test]
    fn invalid_slug_url_rejected() {
        assert!(extract_slug("https://polymarket.com/").is_err());
    }

    #[test]
    fn reference_kind_condition() {
        assert_eq!(reference_kind("0xdeadbeef"), ReferenceKind::ConditionId);
    }

    #[test]
    fn mismatch_lengths_rejected() {
        let market = json!({
            "conditionId": "0xabc",
            "clobTokenIds": ["a", "b"],
            "outcomes": ["Yes", "No", "Draw"]
        });
        assert!(parse_gamma_market(&market, None, None).is_err());
    }

    #[test]
    fn parse_event_nested_markets() {
        let event = json!({
            "slug": "multi",
            "title": "Bundle",
            "id": "12",
            "markets": [
                {
                    "conditionId": "0x1",
                    "question": "M1",
                    "clobTokenIds": ["a", "b"],
                    "outcomes": ["Yes", "No"]
                },
                {
                    "conditionId": "0x2",
                    "question": "M2",
                    "clobTokenIds": ["c", "d", "e"],
                    "outcomes": ["A", "B", "C"]
                }
            ]
        });
        let markets = event
            .get("markets")
            .and_then(|v| v.as_array())
            .unwrap()
            .iter()
            .map(|m| parse_gamma_market(m, Some("multi"), Some("12")))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(markets.len(), 2);
        assert_eq!(markets[1].outcomes.len(), 3);
    }

    #[test]
    fn legacy_pair_from_three() {
        let market = ResolvedMarket {
            condition_id: "0x1".into(),
            yes_token_id: String::new(),
            no_token_id: None,
            question: None,
            market_slug: None,
            event_slug: None,
            gamma_event_id: None,
            end_ts_ms: None,
            category: None,
            icon_url: None,
            neg_risk: false,
            outcomes: vec![
                OutcomeToken {
                    index: 0,
                    name: "A".into(),
                    token_id: "t0".into(),
                },
                OutcomeToken {
                    index: 1,
                    name: "B".into(),
                    token_id: "t1".into(),
                },
                OutcomeToken {
                    index: 2,
                    name: "C".into(),
                    token_id: "t2".into(),
                },
            ],
        };
        let (yes, no) = legacy_pair_tokens(&market);
        assert_eq!(yes, "t0");
        assert_eq!(no.as_deref(), Some("t1"));
    }
}
