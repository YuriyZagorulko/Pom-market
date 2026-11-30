use serde::Serialize;
use serde_json::Value;

use crate::polymarket::http::PublicClient;

#[derive(Clone, Debug, Serialize)]
pub struct ResolvedMarket {
    pub condition_id: String,
    pub yes_token_id: String,
    pub no_token_id: String,
    pub question: Option<String>,
    pub market_slug: Option<String>,
    pub event_slug: Option<String>,
    pub end_ts_ms: Option<i64>,
    pub category: Option<String>,
}

pub async fn resolve_polymarket_ref(client: &PublicClient, raw: &str) -> Result<ResolvedMarket, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("paste a Polymarket URL, slug, or condition id".into());
    }
    if trimmed.starts_with("0x") && trimmed.len() >= 10 {
        return resolve_condition(client, trimmed).await;
    }
    let slug = extract_slug(trimmed)?;
    resolve_slug(client, &slug).await
}

async fn resolve_condition(client: &PublicClient, condition_id: &str) -> Result<ResolvedMarket, String> {
    let market = client.market_by_condition_id(condition_id).await?;
    tokens_from_market_json(&market, condition_id)
}

async fn resolve_slug(client: &PublicClient, slug: &str) -> Result<ResolvedMarket, String> {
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
        return Err(format!("slug {slug} matches {} markets; use condition id instead", rows.len()));
    }
    let market = &rows[0];
    let condition_id = market
        .get("conditionId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "gamma response missing conditionId".to_string())?;
  let mut resolved = tokens_from_gamma(market, condition_id)?;
    resolved.market_slug = market.get("slug").and_then(|v| v.as_str()).map(str::to_string);
    Ok(resolved)
}

fn tokens_from_gamma(market: &Value, condition_id: &str) -> Result<ResolvedMarket, String> {
    let question = market.get("question").and_then(|v| v.as_str()).map(str::to_string);
    let tokens = json_token_list(market.get("clobTokenIds"));
    let outcomes = json_token_list(market.get("outcomes"));
    if tokens.len() != 2 || outcomes.len() != 2 {
        return Err("market is not a two-outcome binary market".into());
    }
    let yes_at = outcomes.iter().position(|o| o.eq_ignore_ascii_case("yes")).unwrap_or(0);
    let no_at = outcomes.iter().position(|o| o.eq_ignore_ascii_case("no")).unwrap_or(1);
    if yes_at == no_at {
        return Err("yes and no outcomes are not distinct".into());
    }
    let end_ts_ms = market
        .get("endDate")
        .and_then(|v| v.as_str())
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|d| d.timestamp_millis());
    Ok(ResolvedMarket {
        condition_id: condition_id.into(),
        yes_token_id: tokens[yes_at].clone(),
        no_token_id: tokens[no_at].clone(),
        question,
        market_slug: market.get("slug").and_then(|v| v.as_str()).map(str::to_string),
        event_slug: None,
        end_ts_ms,
        category: market.get("category").and_then(|v| v.as_str()).map(str::to_string),
    })
}

fn tokens_from_market_json(market: &Value, condition_id: &str) -> Result<ResolvedMarket, String> {
    let question = market
        .get("question")
        .or_else(|| market.get("title"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let tokens = market
        .get("tokens")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if tokens.len() < 2 {
        return Err("CLOB market response does not list two outcome tokens".into());
    }
    let mut yes = String::new();
    let mut no = String::new();
    for token in &tokens {
        let id = token.get("token_id").and_then(|v| v.as_str()).unwrap_or("");
        let outcome = token.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
        if outcome.eq_ignore_ascii_case("yes") {
            yes = id.into();
        } else if outcome.eq_ignore_ascii_case("no") {
            no = id.into();
        }
    }
    if yes.is_empty() || no.is_empty() {
        let a = tokens[0].get("token_id").and_then(|v| v.as_str()).unwrap_or("");
        let b = tokens[1].get("token_id").and_then(|v| v.as_str()).unwrap_or("");
        yes = a.into();
        no = b.into();
    }
    Ok(ResolvedMarket {
        condition_id: condition_id.into(),
        yes_token_id: yes,
        no_token_id: no,
        question,
        market_slug: market.get("market_slug").and_then(|v| v.as_str()).map(str::to_string),
        event_slug: None,
        end_ts_ms: market
            .get("end_date_iso")
            .and_then(|v| v.as_str())
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|d| d.timestamp_millis()),
        category: None,
    })
}

pub(crate) fn extract_slug(raw: &str) -> Result<String, String> {
    if !raw.contains('/') && !raw.contains('.') {
        return Ok(raw.to_lowercase());
    }
    let path = raw
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .skip_while(|part| *part != "polymarket.com" && !part.contains('.'))
        .collect::<Vec<_>>();
    let segments: Vec<&str> = if raw.contains("polymarket.com") {
        raw.split('/').filter(|s| !s.is_empty()).collect()
    } else {
        path
    };
    for window in segments.windows(2) {
        if matches!(window[0], "event" | "market" | "sports") {
            let slug = window[1].split('?').next().unwrap_or(window[1]);
            if !slug.is_empty() {
                return Ok(slug.to_lowercase());
            }
        }
    }
    Err("could not extract a Polymarket slug from the URL".into())
}

#[cfg(test)]
mod tests {
    use super::extract_slug;

    #[test]
    fn slug_from_event_url() {
        let slug = extract_slug("https://polymarket.com/event/fed-decision-in-october").unwrap();
        assert_eq!(slug, "fed-decision-in-october");
    }

    #[test]
    fn bare_slug() {
        assert_eq!(extract_slug("my-market-slug").unwrap(), "my-market-slug");
    }
}

fn json_token_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else { return vec![] };
    if let Some(items) = value.as_array() {
        return items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    }
    if let Some(raw) = value.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw) {
            return parsed;
        }
    }
    vec![]
}