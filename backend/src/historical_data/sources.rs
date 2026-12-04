use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::clob_capture::{outcomes_by_watchlist, strategy_market_tokens, watchlist};
use crate::db::Tx;
use crate::historical_backtest::Catalog;

#[derive(Clone, Debug)]
pub struct UnifiedMarket {
    pub condition_id: String,
    pub watch_id: Option<Uuid>,
    pub question: Option<String>,
    pub market_slug: Option<String>,
    pub event_slug: Option<String>,
    pub gamma_event_id: Option<String>,
    pub gamma_event_title: Option<String>,
    pub category: Option<String>,
    pub icon_url: Option<String>,
    pub yes_token_id: String,
    pub no_token_id: Option<String>,
    pub end_ts_ms: Option<i64>,
    pub record_enabled: bool,
    pub max_storage_bytes: Option<i64>,
    pub retention_days: Option<i32>,
    pub retention_enabled: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub sources: BTreeSet<String>,
    pub strategy_ids: BTreeSet<String>,
    pub outcomes: Vec<(String, String)>,
}

impl UnifiedMarket {
    pub fn new(condition_id: String) -> Self {
        Self {
            condition_id,
            watch_id: None,
            question: None,
            market_slug: None,
            event_slug: None,
            gamma_event_id: None,
            gamma_event_title: None,
            category: None,
            icon_url: None,
            yes_token_id: String::new(),
            no_token_id: None,
            end_ts_ms: None,
            record_enabled: false,
            max_storage_bytes: None,
            retention_days: None,
            retention_enabled: false,
            created_at: None,
            sources: BTreeSet::new(),
            strategy_ids: BTreeSet::new(),
            outcomes: Vec::new(),
        }
    }
}

pub async fn unified_markets(
    tx: &mut Tx<'_>,
    catalog: &Catalog,
) -> Result<BTreeMap<String, UnifiedMarket>, String> {
    let mut map: BTreeMap<String, UnifiedMarket> = BTreeMap::new();
    let watch_outcomes = outcomes_by_watchlist(tx).await.unwrap_or_default();
    for row in watchlist(tx).await? {
        let entry = map
            .entry(row.condition_id.clone())
            .or_insert_with(|| UnifiedMarket::new(row.condition_id.clone()));
        entry.watch_id = Some(row.id);
        entry.question = row.question.clone();
        entry.market_slug = row.market_slug.clone();
        entry.event_slug = row.event_slug.clone();
        entry.gamma_event_id = row.gamma_event_id.clone();
        entry.gamma_event_title = row.gamma_event_title.clone();
        entry.category = row.category.clone();
        entry.icon_url = row.icon_url.clone();
        entry.yes_token_id = row.yes_token_id.clone();
        entry.no_token_id = row.no_token_id.clone();
        entry.end_ts_ms = row.end_ts_ms;
        entry.record_enabled = row.record_enabled;
        entry.max_storage_bytes = row.max_storage_bytes;
        entry.retention_days = row.retention_days;
        entry.retention_enabled = row.retention_enabled;
        entry.created_at = Some(row.created_at);
        entry.sources.insert("watchlist".into());
        if let Some(items) = watch_outcomes.get(&row.id) {
            entry.outcomes = items
                .iter()
                .map(|o| (o.name.clone(), o.token_id.clone()))
                .collect();
        }
    }
    let strategies = strategy_market_tokens(tx).await?;
    for token in &strategies {
        let entry = map
            .entry(token.condition_id.clone())
            .or_insert_with(|| UnifiedMarket::new(token.condition_id.clone()));
        for consumer in &token.consumers {
            if let Some(id) = consumer.strip_prefix("strategy:") {
                entry.sources.insert("copy_strategy".into());
                entry.strategy_ids.insert(id.into());
            }
            if consumer.starts_with("watch:") {
                entry.sources.insert("watchlist".into());
            }
        }
        if token.outcome.eq_ignore_ascii_case("yes") && entry.yes_token_id.is_empty() {
            entry.yes_token_id = token.token_id.clone();
        }
        if token.outcome.eq_ignore_ascii_case("no")
            && entry.no_token_id.as_deref().unwrap_or("").is_empty()
        {
            entry.no_token_id = Some(token.token_id.clone());
        }
    }
    for condition_id in catalog.markets.keys() {
        let entry = map
            .entry(condition_id.clone())
            .or_insert_with(|| UnifiedMarket::new(condition_id.clone()));
        entry.sources.insert("archive".into());
        if entry.yes_token_id.is_empty() || entry.no_token_id.as_deref().unwrap_or("").is_empty() {
            if let Some(market) = catalog.markets.get(condition_id) {
                let tokens: Vec<&String> = market.tokens.keys().collect();
                if entry.yes_token_id.is_empty() {
                    entry.yes_token_id = tokens.first().cloned().unwrap_or(&String::new()).clone();
                }
                if entry.no_token_id.as_deref().unwrap_or("").is_empty() {
                    entry.no_token_id = tokens.get(1).cloned().map(|s| (*s).clone());
                }
            }
        }
    }
    Ok(map)
}

pub fn sources_payload(row: &UnifiedMarket) -> Vec<String> {
    row.sources.iter().cloned().collect()
}
