//! Persistence for GDSM. The engine JSON is the accounting source of truth.
//! Capital columns are a projection of that state. Copy-strategy ledgers are not touched.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

use super::engine::{
    normalize_engine_after_load, paper_10k, release_orders, release_orders_for_market, replay,
    screen_meta, step_controlled, AccountControl, EngineState, GdsmConfig, MarketSnap, QuoteMode,
    SelectionMode, SimMode, StepInput, StepReport,
};
use super::state_parts;
pub(super) use super::step_cache::StepCache;
use super::step_cache::{self, CachedStrategy, DeferredNote, METRICS};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ListedMarket {
    pub condition_id: String,
    pub event_group: String,
    pub title: String,
    pub yes_token: String,
    pub no_token: String,
    pub end_ts: i64,
    pub tags: Vec<String>,
    pub neg_risk: bool,
    pub closed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Persisted {
    pub engine: EngineState,
    pub universe: Vec<ListedMarket>,
}

fn obligation_ids(engine: &EngineState) -> BTreeSet<&str> {
    engine
        .markets
        .iter()
        .filter(|(_, inv)| inv.yes_shares > Decimal::ZERO || inv.no_shares > Decimal::ZERO)
        .map(|(id, _)| id.as_str())
        .chain(
            engine
                .orders
                .iter()
                .filter(|order| order.live() || order.reserved_usd > Decimal::ZERO)
                .map(|order| order.condition_id.as_str()),
        )
        .chain(
            engine
                .pending_replaces
                .iter()
                .map(|replace| replace.condition_id.as_str()),
        )
        .collect()
}

fn has_orphan_obligation(persisted: &Persisted) -> bool {
    let listed: BTreeSet<_> = persisted
        .universe
        .iter()
        .map(|market| market.condition_id.as_str())
        .collect();
    obligation_ids(&persisted.engine)
        .iter()
        .any(|id| !listed.contains(id))
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateGdsm {
    pub trading_account_id: Uuid,
    pub name: String,
    #[serde(default = "default_mode")]
    pub quote_mode: QuoteMode,
    #[serde(default = "default_sim")]
    pub sim_mode: SimMode,
    pub bankroll_usd: Decimal,
    pub config: Option<GdsmConfig>,
}

fn default_mode() -> QuoteMode {
    QuoteMode::Hybrid
}
fn default_sim() -> SimMode {
    SimMode::Conservative
}

#[derive(Clone, Debug, Deserialize)]
pub struct PatchGdsm {
    pub name: Option<String>,
    pub quote_mode: Option<QuoteMode>,
    pub sim_mode: Option<SimMode>,
    pub config: Option<GdsmConfig>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct StrategyRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub trading_account_id: Uuid,
    pub name: String,
    pub profile: String,
    pub status: String,
    pub quote_mode: String,
    pub sim_mode: String,
    pub config: Value,
    pub bankroll_usd: Decimal,
    pub available_cash_usd: Decimal,
    pub reserved_cash_usd: Decimal,
    pub invested_capital_usd: Decimal,
    pub realized_pnl_usd: Decimal,
    pub peak_equity_usd: Decimal,
    pub max_drawdown_usd: Decimal,
    pub engine_state: Value,
}

fn config_for(bankroll: Decimal, override_cfg: Option<GdsmConfig>) -> GdsmConfig {
    // A create without `config` gets the one profile at its own bankroll: order size,
    // exposure limits and slots all follow the bankroll. A supplied `config` is taken as
    // written.
    override_cfg.unwrap_or_else(|| super::profiles::adaptive_maker_inventory_config(bankroll))
}

pub async fn create_strategy(
    pool: &PgPool,
    user_id: Uuid,
    body: CreateGdsm,
) -> Result<Uuid, String> {
    if body.name.trim().is_empty() {
        return Err("name is required".into());
    }
    if body.bankroll_usd <= Decimal::ZERO {
        return Err("bankroll must be positive".into());
    }
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let account: Option<(String,)> =
        sqlx::query_as("SELECT account_type FROM trading_accounts WHERE id = $1 AND user_id = $2")
            .bind(body.trading_account_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let Some((account_type,)) = account else {
        return Err("trading account not found".into());
    };
    if account_type != "paper" {
        return Err("GDSM can be attached only to a paper account".into());
    }
    let mut cfg = config_for(body.bankroll_usd, body.config);
    super::replacement::validate(&cfg)?;
    super::hold_first::validate(&cfg)?;
    super::hybrid_exit::validate(&cfg)?;
    super::maker_quote::validate(&cfg)?;
    super::hybrid_exit::check_research_gate(&cfg)?;
    super::engine::validate_late_print_grace(&cfg)?;
    super::engine::validate_settings(&cfg)?;
    cfg.market_rotation.validate()?;
    super::exposure_limits::materialize(&mut cfg, body.bankroll_usd)?;
    let persisted = Persisted {
        engine: EngineState::new(body.bankroll_usd),
        universe: vec![],
    };
    let state = serde_json::to_value(&persisted).map_err(|e| e.to_string())?;
    let cfg_json = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO gdsm_strategies (
            user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
            bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
            realized_pnl_usd, peak_equity_usd, max_drawdown_usd, engine_state
         ) VALUES (
            $1, $2, $3, 'geopolitical-gdsm-paper-10k', 'draft', $4, $5, $6,
            $7, $7, 0, 0, 0, $7, 0, $8
         ) RETURNING id",
    )
    .bind(user_id)
    .bind(body.trading_account_id)
    .bind(body.name.trim())
    .bind(mode_str(body.quote_mode))
    .bind(sim_str(body.sim_mode))
    .bind(cfg_json)
    .bind(body.bankroll_usd)
    .bind(state)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    if let Some(Ok(r)) = super::exposure_limits::resolved_for(&cfg, body.bankroll_usd) {
        tracing::info!(
            target: "gdsm::exposure_limits",
            strategy_id = %id,
            "gdsm exposure limits on create: {}",
            super::exposure_limits::describe(&r)
        );
    }
    Ok(id)
}

pub async fn list_admin(pool: &PgPool) -> Result<Vec<StrategyRow>, String> {
    let mut tx = begin_as(pool, None, "admin")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state
         FROM gdsm_strategies WHERE deleted_at IS NULL ORDER BY created_at DESC",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

pub async fn list_strategies(pool: &PgPool, user_id: Uuid) -> Result<Vec<StrategyRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state
         FROM gdsm_strategies WHERE user_id = $1 AND deleted_at IS NULL ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

pub async fn load_selection_context(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<(GdsmConfig, Persisted), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(Value, Value)> = sqlx::query_as(
        "SELECT config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((cfg_json, state_json)) = row else {
        return Err("strategy not found".into());
    };
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    let persisted: Persisted = persisted_from_json(state_json)?;
    Ok((cfg, persisted))
}

/// Overview for polling clients that only need current trading state.
/// Adaptive maker quoting summary of one strategy (`maker_quote::summary`). `user_id`
/// `None` reads as admin. Read-only: the hot state only, no history.
pub(crate) async fn get_maker_summary(
    pool: &PgPool,
    user_id: Option<Uuid>,
    id: Uuid,
) -> Result<Value, String> {
    let mut tx = begin_as(
        pool,
        user_id,
        if user_id.is_some() { "user" } else { "admin" },
    )
    .await
    .map_err(|err| err.to_string())?;
    let row: Option<(Value, Value, String)> = sqlx::query_as(
        "SELECT config, gdsm_state_doc(id, engine_state), name
         FROM gdsm_strategies
         WHERE id=$1 AND ($2::uuid IS NULL OR user_id=$2) AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let Some((config, doc, name)) = row else {
        return Err("strategy not found".into());
    };
    let cfg: GdsmConfig = serde_json::from_value(config).map_err(|err| err.to_string())?;
    let engine: EngineState =
        serde_json::from_value(doc.get("engine").cloned().unwrap_or_default())
            .map_err(|err| err.to_string())?;
    let mut out = super::maker_quote::summary(&engine, &cfg, Utc::now().timestamp());
    out["strategy_id"] = json!(id);
    out["name"] = json!(name);
    Ok(out)
}

pub(crate) async fn get_live_strategy(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|err| err.to_string())?;
    let mut strategy: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd,
                gdsm_state_doc(id, engine_state) AS engine_state
         FROM gdsm_strategies WHERE id=$1 AND user_id=$2 AND deleted_at IS NULL",
    ).bind(id).bind(user_id).fetch_optional(&mut *tx).await.map_err(|err| err.to_string())?;
    let Some(mut strategy) = strategy.take() else {
        return Err("strategy not found".into());
    };
    let journal: Vec<(String, Value, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT kind, payload, created_at FROM gdsm_journal
         WHERE strategy_id = $1 AND user_id = $2 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let journal = journal
        .into_iter()
        .map(|(kind, payload, at)| json!({ "kind": kind, "payload": payload, "at": at }))
        .collect::<Vec<_>>();
    let recent = journal.iter().rev().collect::<Vec<_>>();
    let recent_fills = recent
        .iter()
        .filter(|entry| entry["kind"] == "fill")
        .map(|entry| entry["payload"].clone())
        .collect::<Vec<_>>();
    let recent_merges = recent
        .iter()
        .filter(|entry| entry["kind"] == "merge")
        .map(|entry| entry["payload"].clone())
        .collect::<Vec<_>>();
    if let Some(engine) = strategy.engine_state.get_mut("engine") {
        engine["fills"] = json!(recent_fills);
        engine["merges"] = json!(recent_merges);
    }
    let diagnostics = diagnostics_from_row(&strategy);
    Ok(json!({ "strategy": strategy, "journal": journal, "diagnostics": diagnostics }))
}

pub async fn get_strategy(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state
         FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(row) = row else {
        return Err("strategy not found".into());
    };
    let journal: Vec<(String, Value, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT kind, payload, created_at FROM gdsm_journal
         WHERE strategy_id = $1 AND user_id = $2 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let journal = journal
        .into_iter()
        .map(|(kind, payload, at)| json!({ "kind": kind, "payload": payload, "at": at }))
        .collect::<Vec<_>>();
    let diagnostics = diagnostics_from_row(&row);
    Ok(json!({ "strategy": row, "journal": journal, "diagnostics": diagnostics }))
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct ArchivedStrategySummary {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub bankroll_usd: Decimal,
    pub invested_capital_usd: Decimal,
    pub realized_pnl_usd: Decimal,
    pub deleted_at: chrono::DateTime<Utc>,
}

pub async fn list_archived_strategies(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Vec<ArchivedStrategySummary>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let rows = sqlx::query_as(
        "SELECT id, name, status, bankroll_usd, invested_capital_usd, realized_pnl_usd, deleted_at
         FROM gdsm_strategies
         WHERE user_id = $1 AND deleted_at IS NOT NULL
         ORDER BY deleted_at DESC",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Loads the persisted engine state and universe for a strategy.
///
/// Read-only projection for the order ledger endpoint: `EngineState::orders` is the single
/// source of truth for the order book, so the API never keeps a second order store.
pub async fn load_engine_view(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<(super::engine::EngineState, Vec<ListedMarket>), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<sqlx::types::Json<Persisted>> = sqlx::query_scalar(
        "SELECT jsonb_build_object('universe', doc.state->'universe', 'engine',
                   ((gdsm_read_engine(id, doc.state, true)->'engine') - 'fills' - 'merges' - 'equity' - 'residual_log')
                   || jsonb_build_object('fill_keys', '[]'::jsonb, 'merge_keys', '[]'::jsonb, 'settle_keys', '[]'::jsonb))
                 FROM gdsm_strategies
                 CROSS JOIN LATERAL (SELECT gdsm_state_doc(id, engine_state) AS state OFFSET 0) doc
          WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some(sqlx::types::Json(mut persisted)) = raw else {
        return Err("strategy not found".into());
    };
    // Event writes group the cold orders ahead of the active set. Present the
    // ledger by placement time, using the generated sequence within a second.
    persisted.engine.orders.sort_by_cached_key(|order| {
        let seq = order
            .id
            .rsplit_once('-')
            .and_then(|(_, seq)| seq.parse::<u64>().ok());
        (order.placed_ts, seq)
    });
    Ok((persisted.engine, persisted.universe))
}

pub async fn load_engine_order_page(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    offset: usize,
    limit: usize,
) -> Result<(EngineState, Vec<ListedMarket>, usize), String> {
    // The page and total are read by one SQL statement and therefore share its MVCC
    // snapshot. Separate page requests use separate snapshots: concurrent new orders or
    // archival can change totals and shift offset positions between requests.
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<(sqlx::types::Json<Persisted>, i64)> = sqlx::query_as(
        "SELECT jsonb_build_object(
            'universe', doc.state->'universe',
            'engine', ((doc.state->'engine') - 'fills' - 'merges' - 'equity' - 'residual_log')
                || jsonb_build_object(
                    'orders', page->'orders', 'fill_keys', '[]'::jsonb,
                    'merge_keys', '[]'::jsonb, 'settle_keys', '[]'::jsonb,
                    'cancel_meta', COALESCE((
                        SELECT jsonb_object_agg(h.key, h.payload)
                        FROM gdsm_engine_history h
                        WHERE h.strategy_id = gdsm_strategies.id AND h.kind = 'cancel_meta'
                          AND h.key IN (
                              SELECT o->>'id' FROM jsonb_array_elements(page->'orders') o)),
                        '{}'::jsonb) || COALESCE(doc.state->'engine'->'cancel_meta', '{}'::jsonb)),
            'history_version', doc.state->'history_version')::jsonb,
            (page->>'total')::bigint
         FROM gdsm_strategies
         CROSS JOIN LATERAL (SELECT gdsm_state_doc(id, engine_state) AS state OFFSET 0) doc
         CROSS JOIN LATERAL gdsm_read_order_page(id, doc.state, $3, $4) page
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .bind(offset.min(i64::MAX as usize) as i64)
    .bind(limit as i32)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((sqlx::types::Json(persisted), total)) = raw else {
        return Err("strategy not found".into());
    };
    Ok((persisted.engine, persisted.universe, total.max(0) as usize))
}

pub async fn get_archived_strategy(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state
         FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NOT NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(row) = row else {
        return Err("archived strategy not found".into());
    };
    let deleted_at: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT deleted_at FROM gdsm_strategies WHERE id = $1 AND user_id = $2")
            .bind(id)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let journal: Vec<(String, Value, chrono::DateTime<Utc>)> = sqlx::query_as(
        "SELECT kind, payload, created_at FROM gdsm_journal
         WHERE strategy_id = $1 AND user_id = $2 ORDER BY created_at DESC LIMIT 200",
    )
    .bind(id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let journal = journal
        .into_iter()
        .map(|(kind, payload, at)| json!({ "kind": kind, "payload": payload, "at": at }))
        .collect::<Vec<_>>();
    let diagnostics = diagnostics_from_row(&row);
    Ok(json!({
        "archived": true,
        "deleted_at": deleted_at,
        "strategy": row,
        "journal": journal,
        "diagnostics": diagnostics,
    }))
}

fn diagnostics_from_row(row: &StrategyRow) -> Value {
    let cfg: GdsmConfig =
        serde_json::from_value(row.config.clone()).unwrap_or_else(|_| paper_10k());
    let persisted: Result<Persisted, _> = serde_json::from_value(row.engine_state.clone());
    let Ok(p) = persisted else {
        return json!({ "available": false });
    };
    crate::gdsm::analytics::operator_view(&p.engine, &cfg, Utc::now().timestamp())
}

pub async fn patch_strategy(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    body: PatchGdsm,
) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(String, Decimal)> = sqlx::query_as(
        "SELECT status, bankroll_usd FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((_status, bankroll)) = row else {
        return Err("strategy not found".into());
    };
    if let Some(name) = body.name {
        sqlx::query("UPDATE gdsm_strategies SET name = $3, updated_at = now() WHERE id = $1 AND user_id = $2")
            .bind(id)
            .bind(user_id)
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    if let Some(mode) = body.quote_mode {
        sqlx::query("UPDATE gdsm_strategies SET quote_mode = $3, updated_at = now() WHERE id = $1 AND user_id = $2")
            .bind(id).bind(user_id).bind(mode_str(mode))
            .execute(&mut *tx).await.map_err(|e| e.to_string())?;
    }
    if let Some(sim) = body.sim_mode {
        sqlx::query("UPDATE gdsm_strategies SET sim_mode = $3, updated_at = now() WHERE id = $1 AND user_id = $2")
            .bind(id).bind(user_id).bind(sim_str(sim))
            .execute(&mut *tx).await.map_err(|e| e.to_string())?;
    }
    if let Some(mut cfg) = body.config {
        super::replacement::validate(&cfg)?;
        super::hold_first::validate(&cfg)?;
        super::hybrid_exit::validate(&cfg)?;
        super::maker_quote::validate(&cfg)?;
        super::hybrid_exit::check_research_gate(&cfg)?;
        super::engine::validate_late_print_grace(&cfg)?;
        super::engine::validate_settings(&cfg)?;
        cfg.market_rotation.validate()?;
        // Dynamic caps: the stored dollars always match the bankroll (never a stale fallback).
        super::exposure_limits::materialize(&mut cfg, bankroll)?;
        let cfg_json = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
        sqlx::query("UPDATE gdsm_strategies SET config = $3, updated_at = now() WHERE id = $1 AND user_id = $2")
            .bind(id).bind(user_id).bind(cfg_json)
            .execute(&mut *tx).await.map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Idempotent paper lifecycle transitions used by `set_status`.
pub(crate) fn paper_start_transition(
    current: &str,
    universe_len: usize,
    mode: SelectionMode,
) -> Result<Option<&'static str>, String> {
    if current == "running" {
        return Ok(None);
    }
    if universe_len == 0 && mode != SelectionMode::Automatic {
        return Err("No markets selected. Add markets before starting.".into());
    }
    if matches!(current, "draft" | "stopped" | "halted") {
        return Ok(Some("running"));
    }
    Err(format!("cannot start from status {current}"))
}

fn selection_lifecycle_ready_for_immediate_scan() -> SelectionLifecycleState {
    SelectionLifecycleState {
        scan_in_progress: false,
        scan_started_at: None,
        last_scan_at: None,
        last_run_id: None,
        consecutive_failures: 0,
        ..SelectionLifecycleState::default()
    }
}

/// `None` means no state write; caller should return `current` unchanged.
pub(crate) fn paper_stop_transition(current: &str) -> Option<&'static str> {
    if matches!(current, "stopped" | "draft") {
        return None;
    }
    if matches!(current, "running" | "halted") {
        return Some("stopped");
    }
    None
}

pub async fn set_status(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    running: bool,
) -> Result<String, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    lock_strategy_row(&mut tx, id, user_id).await?;
    let row: Option<(String, Value, Value)> = sqlx::query_as(
        "SELECT status, config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((current, cfg_json, state_json)) = row else {
        return Err("strategy not found".into());
    };
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    let mut persisted: Persisted = persisted_from_json(state_json)?;
    if running {
        // Dynamic exposure caps need a valid configured bankroll: refuse to start without one.
        let bankroll = persisted.engine.capital.bankroll;
        super::exposure_limits::validate_for_start(&cfg, bankroll)?;
        // A research loss exit never starts in a process without the research switch.
        super::hybrid_exit::check_research_gate(&cfg)?;
        if let Some(Ok(r)) = super::exposure_limits::resolved_for(&cfg, bankroll) {
            tracing::info!(
                target: "gdsm::exposure_limits",
                strategy_id = %id,
                "gdsm exposure limits on start: {}",
                super::exposure_limits::describe(&r)
            );
        }
        match paper_start_transition(&current, persisted.universe.len(), cfg.selection_mode)? {
            None => {
                tx.commit().await.map_err(|e| e.to_string())?;
                return Ok("running".into());
            }
            Some(next) => {
                save_locked(&mut tx, user_id, id, &persisted, next).await?;
                if cfg.selection_mode == SelectionMode::Automatic {
                    let lc = serde_json::to_value(selection_lifecycle_ready_for_immediate_scan())
                        .map_err(|e| e.to_string())?;
                    sqlx::query(
                        "UPDATE gdsm_strategies SET selection_lifecycle = $3, updated_at = now() WHERE id = $1 AND user_id = $2",
                    )
                    .bind(id)
                    .bind(user_id)
                    .bind(lc)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| e.to_string())?;
                }
                tx.commit().await.map_err(|e| e.to_string())?;
                return Ok(next.into());
            }
        }
    }
    let Some(next) = paper_stop_transition(&current) else {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(current);
    };
    release_orders(&mut persisted.engine);
    save_locked(&mut tx, user_id, id, &persisted, next).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(next.into())
}

pub async fn add_market(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    market: ListedMarket,
) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let (_, _, _, cfg, mut persisted) = lock_parts(&mut tx, id).await?;
    let now = Utc::now().timestamp();
    screen_meta(
        &market.condition_id,
        &market.tags,
        market.neg_risk,
        market.closed,
        false,
        true,
        market.end_ts,
        &cfg,
        now,
    )?;
    if market.yes_token.is_empty()
        || market.no_token.is_empty()
        || market.yes_token == market.no_token
    {
        return Err("yes and no token ids are required".into());
    }
    if persisted
        .universe
        .iter()
        .any(|m| m.condition_id == market.condition_id)
    {
        return Err("market already added".into());
    }
    if persisted.universe.len() >= super::selection::technical_market_cap(&cfg) {
        return Err("technical market cap reached".into());
    }
    persisted.universe.push(market);
    let status = current_status(&mut tx, id).await?;
    save_locked(&mut tx, user_id, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn remove_market(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    condition_id: &str,
) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let mut persisted = lock_state(&mut tx, user_id, id).await?;
    remove_market_locked(&mut persisted, condition_id)?;
    let status = current_status(&mut tx, id).await?;
    save_locked(&mut tx, user_id, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

fn remove_market_locked(persisted: &mut Persisted, condition_id: &str) -> Result<bool, String> {
    let safe = super::selection::check_universe_remove_safe(condition_id, &persisted.engine);
    if !safe.safe_to_remove {
        return Err(format!(
            "market not safe to remove: {}",
            safe.explanations.join("; ")
        ));
    }
    if !persisted
        .universe
        .iter()
        .any(|market| market.condition_id == condition_id)
    {
        return Ok(false);
    }
    release_orders_for_market(&mut persisted.engine, condition_id)?;
    persisted
        .universe
        .retain(|market| market.condition_id != condition_id);
    Ok(true)
}

pub async fn apply_snaps(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
    snaps: &[MarketSnap],
    now: i64,
) -> Result<StepReport, String> {
    apply_observations(pool, user_id, role, id, snaps, now, None, None, None)
        .await
        .map(|outcome| outcome.report)
}

pub(super) async fn apply_market_events(
    pool: &PgPool,
    id: Uuid,
    snaps: &[MarketSnap],
    complete_tapes: &BTreeMap<String, i64>,
) -> Result<StepReport, String> {
    apply_observations(
        pool,
        None,
        "worker",
        id,
        snaps,
        Utc::now().timestamp(),
        Some(complete_tapes),
        None,
        None,
    )
    .await
    .map(|outcome| outcome.report)
}

/// A REST book counts as newer evidence than the state already acted on only when the venue
/// served it at least this long after that state's clock. The stream and REST may be a
/// moment apart.
const REST_CONFIRMATION_MARGIN_SECS: i64 = 2;

pub(super) struct AppliedEvents {
    pub(super) report: StepReport,
    pub(super) deferred: BTreeSet<String>,
    pub(super) book_age_ms: Vec<u64>,
    pub(super) db_work_ms: u64,
    pub(super) commit_ms: u64,
}

type LiveBooks<'a> = (
    &'a super::event_books::SharedBooks,
    &'a BTreeSet<String>,
    &'a BTreeSet<String>,
    bool,
);

pub(super) async fn apply_live_market_events(
    pool: &PgPool,
    id: Uuid,
    snaps: &[MarketSnap],
    complete_tapes: &BTreeMap<String, i64>,
    books: &super::event_books::SharedBooks,
    ws_sources: &BTreeSet<String>,
    safety: &BTreeSet<String>,
    technical_reduce_only: bool,
    cache: &mut StepCache,
) -> Result<AppliedEvents, String> {
    apply_observations(
        pool,
        None,
        "worker",
        id,
        snaps,
        step_clock().timestamp(),
        Some(complete_tapes),
        Some((books, ws_sources, safety, technical_reduce_only)),
        Some(cache),
    )
    .await
}

/// The wall clock of a step. Tests of the persistence path pin it, so that two runs of
/// one scenario decide at the same times and can be compared field by field.
pub(super) fn step_clock() -> chrono::DateTime<Utc> {
    #[cfg(test)]
    if let Some(pinned) = test_clock::get() {
        return pinned;
    }
    Utc::now()
}

#[cfg(test)]
pub(super) mod test_clock {
    use chrono::{DateTime, Utc};
    use std::sync::atomic::{AtomicI64, Ordering};

    static PINNED_MS: AtomicI64 = AtomicI64::new(i64::MIN);

    pub(in crate::gdsm) fn set(at: Option<DateTime<Utc>>) {
        PINNED_MS.store(
            at.map_or(i64::MIN, |at| at.timestamp_millis()),
            Ordering::SeqCst,
        );
    }

    pub(super) fn get() -> Option<DateTime<Utc>> {
        match PINNED_MS.load(Ordering::SeqCst) {
            i64::MIN => None,
            ms => DateTime::from_timestamp_millis(ms),
        }
    }
}

const NOT_RUNNING: &str = "strategy is not running";
const FOREIGN_OBSERVATIONS: &str = "gdsm market observations no longer belong to this strategy";

/// One engine step over a batch of observations, in memory.
enum StepRun {
    /// Every observation was held back for book recovery. Nothing was decided.
    HeldBack {
        deferred: BTreeSet<String>,
        book_age_ms: Vec<u64>,
        counters: BookCounters,
    },
    /// No observation belongs to the strategy any more.
    Foreign,
    Done {
        report: StepReport,
        deferred: BTreeSet<String>,
        book_age_ms: Vec<u64>,
        now: i64,
        counters: BookCounters,
    },
}

/// Book-clock diagnostics of one run. A step can run twice (in memory, then again under
/// the row lock); only the run that decides is counted.
#[derive(Default)]
struct BookCounters {
    clocks_reconciled: u32,
    stale_snapshots_rejected: u32,
}

impl BookCounters {
    fn record(&self) {
        for _ in 0..self.clocks_reconciled {
            super::event_runtime::note_book_clock_reconciled();
        }
        for _ in 0..self.stale_snapshots_rejected {
            super::event_runtime::note_stale_snapshot_rejected();
        }
    }
}

/// Idempotency keys of the prints that could fill a live order in this batch.
fn fill_key_candidates(engine: &EngineState, snaps: &[MarketSnap]) -> Vec<String> {
    let orders: BTreeMap<_, Vec<_>> = engine.orders.iter().filter(|order| order.live()).fold(
        BTreeMap::new(),
        |mut groups, order| {
            groups
                .entry(order.condition_id.as_str())
                .or_default()
                .push(order);
            groups
        },
    );
    let mut keys = Vec::new();
    for snap in snaps {
        let Some(active) = orders.get(snap.condition_id.as_str()) else {
            continue;
        };
        for print in &snap.trades {
            // A print reaches the orders of both legs (directly, or through MINT / MERGE).
            for order in active {
                if let Some((seen_as, _)) = super::engine::print_for_order(print, order) {
                    keys.extend(super::engine::print_order_keys(&seen_as, order));
                }
            }
        }
    }
    keys
}

/// Prepare the observations and run the engine on `persisted`. Pure with respect to
/// PostgreSQL: the same code decides in memory and under the row lock.
#[allow(clippy::too_many_arguments)]
fn run_step(
    persisted: &mut Persisted,
    cfg: &GdsmConfig,
    quote_mode: QuoteMode,
    sim_mode: SimMode,
    control: AccountControl,
    snaps: &[MarketSnap],
    now: i64,
    complete_tapes: Option<&BTreeMap<String, i64>>,
    live_books: Option<LiveBooks<'_>>,
    already_archived: &BTreeSet<String>,
) -> StepRun {
    if !already_archived.is_empty() {
        persisted.engine.fill_keys.clone_from(already_archived);
    }
    let orphan_obligation = complete_tapes.is_some() && has_orphan_obligation(persisted);
    let mut deferred = BTreeSet::new();
    let mut book_age_ms = Vec::new();
    let mut counters = BookCounters::default();
    let mut held_back = 0usize;
    let live_snaps;
    let (snaps, now) = if complete_tapes.is_some() {
        let obligations = obligation_ids(&persisted.engine);
        let routed: BTreeMap<_, _> = persisted
            .engine
            .obligation_routes
            .iter()
            .filter(|(id, market)| obligations.contains(id.as_str()) && market.condition_id == **id)
            .map(|(id, market)| (id.as_str(), market))
            .chain(
                persisted
                    .universe
                    .iter()
                    .map(|market| (market.condition_id.as_str(), market)),
            )
            .collect();
        persisted.engine.event_group_markets = super::engine::event_group_market_map(
            routed
                .values()
                .map(|market| (market.condition_id.clone(), market.event_group.clone())),
        );
        live_snaps = snaps
            .iter()
            .filter_map(|original| {
                let market = routed.get(original.condition_id.as_str())?;
                if market.yes_token != original.yes_token || market.no_token != original.no_token {
                    return None;
                }
                let mut snap = original.clone();
                let mut book_ms = snap.book_ts.saturating_mul(1000);
                let mut from_websocket = false;
                if let Some((books, ws_sources, _, _)) = live_books {
                    from_websocket = ws_sources.contains(&snap.condition_id);
                    if let Some((yes, no, latest_ms)) = super::event_runtime::current_ws_pair(
                        books,
                        &snap.yes_token,
                        &snap.no_token,
                    ) {
                        if latest_ms >= book_ms {
                            snap.liquidity_usd = super::event_runtime::liquidity(&yes, &no);
                            snap.yes = yes;
                            snap.no = no;
                            snap.book_ts = latest_ms / 1000;
                            snap.venue_confirmed_ts = 0;
                            snap.data_ok = true;
                            book_ms = latest_ms;
                            from_websocket = true;
                        }
                    } else if ws_sources.contains(&snap.condition_id) {
                        snap.data_ok = false;
                    }
                }
                snap.closed = market.closed;
                snap.end_ts = market.end_ts;
                snap.tags.clone_from(&market.tags);
                snap.event_group.clone_from(&market.event_group);
                snap.jump = persisted
                    .engine
                    .last_yes_mid
                    .get(&snap.condition_id)
                    .zip(snap.yes.microprice())
                    .map_or(Decimal::ZERO, |(old, mid)| (mid - *old).abs());
                snap.volatility = snap.jump;
                let decision_at = step_clock();
                let previous = persisted
                    .engine
                    .last_book_ts
                    .get(&snap.condition_id)
                    .copied()
                    .filter(|previous| snap.book_ts < *previous);
                let mut regressed = previous.is_some();
                if let Some(previous) = previous.filter(|_| live_books.is_some() && snap.data_ok) {
                    // `book_ts` is the time the book last changed, as its source reports it.
                    // The stream and REST do not share that clock, and a new stream
                    // connection starts from a snapshot stamped with the book's last change.
                    // Neither is an older book when the evidence itself is newer than the
                    // state already acted on: the stream delivers in order within a
                    // connection, and REST carries the venue's own serve time. The book is
                    // then current and unchanged since `previous`.
                    let confirmed_later = snap.venue_confirmed_ts
                        >= previous.saturating_add(REST_CONFIRMATION_MARGIN_SECS);
                    if from_websocket || confirmed_later {
                        snap.book_ts = previous;
                        regressed = false;
                        counters.clocks_reconciled += 1;
                    }
                }
                let unusable =
                    regressed || super::engine::book_unusable(&snap, cfg, decision_at.timestamp());
                let acts_on_unusable =
                    live_books.is_none_or(|(_, _, safety, _)| safety.contains(&snap.condition_id));
                if unusable && !acts_on_unusable {
                    // Not a safety observation: the book stopped being confirmed between
                    // its read and this step, or REST answered with an older book.
                    // Nothing is decided on it. The runtime keeps the market in its bounded
                    // recovery window and sends a safety observation if that runs out.
                    if regressed {
                        counters.stale_snapshots_rejected += 1;
                    }
                    deferred.insert(snap.condition_id.clone());
                    held_back += 1;
                    return None;
                }
                if unusable {
                    if !snap.trades.is_empty() {
                        deferred.insert(snap.condition_id.clone());
                    }
                } else if super::engine::book_active(&snap, cfg, decision_at.timestamp()) {
                    book_age_ms.push(
                        decision_at
                            .timestamp_millis()
                            .saturating_sub(book_ms)
                            .max(0) as u64,
                    );
                }
                Some(snap)
            })
            .collect::<Vec<_>>();
        if live_snaps.is_empty() && held_back > 0 {
            return StepRun::HeldBack {
                deferred,
                book_age_ms,
                counters,
            };
        }
        if live_snaps.is_empty() {
            return StepRun::Foreign;
        }
        (live_snaps.as_slice(), step_clock().timestamp())
    } else {
        (snaps, now)
    };
    super::runtime::note_venue_minimums(&mut persisted.engine, snaps);
    let input = StepInput {
        now,
        mode: quote_mode,
        sim: sim_mode,
        config: cfg,
        snaps,
    };
    let report = match complete_tapes {
        Some(tapes) => super::engine::step_market_events(
            &mut persisted.engine,
            input,
            control,
            tapes,
            orphan_obligation
                || live_books.is_some_and(|(_, _, _, technical_reduce_only)| technical_reduce_only),
        ),
        None => step_controlled(&mut persisted.engine, input, control),
    };
    if !already_archived.is_empty() {
        persisted
            .engine
            .fill_keys
            .retain(|key| !already_archived.contains(key));
    }
    StepRun::Done {
        report,
        deferred,
        book_age_ms,
        now,
        counters,
    }
}

fn step_journal_payload(report: &StepReport) -> Option<Value> {
    (!report.notes.is_empty() || !report.placed.is_empty() || !report.cancelled.is_empty()).then(
        || {
            json!({
                "regime": report.regime,
                "placed": report.placed,
                "cancelled": report.cancelled,
                "notes": report.notes,
            })
        },
    )
}

fn trading_decision(report: &StepReport) -> bool {
    !report.placed.is_empty()
        || !report.cancelled.is_empty()
        || !report.new_fills.is_empty()
        || !report.new_merges.is_empty()
        || !report.order_events.is_empty()
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis().min(u64::MAX as u128) as u64
}

/// What a step reads besides its own row, read without locks.
struct StepProbe {
    rev: i64,
    running: bool,
    lease_held: bool,
    account: super::control::AccountContext,
    siblings: String,
    shared_exposure: Option<super::exposure::SharedExposure>,
}

/// Read-only: the strategy's revision, its account control and the lease. No row lock,
/// no WAL. `known_siblings` saves reading the other strategies again while none changed.
async fn probe_step(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    known_siblings: Option<&str>,
) -> Result<Option<StepProbe>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let identity = crate::worker_lease::identity();
    let row: Option<(
        i64,
        String,
        bool,
        Uuid,
        Uuid,
        String,
        String,
        Option<String>,
        bool,
        String,
        bool,
    )> = sqlx::query_as(
        "SELECT g.state_rev, g.status, g.deleted_at IS NOT NULL,
                a.id, a.user_id, a.account_type, a.trading_control_state, r.reconciliation_status,
                COALESCE((SELECT (value->>'enabled')::boolean FROM system_settings
                          WHERE key = 'global_kill_switch'), false),
                COALESCE((SELECT string_agg(s.id::text || ':' || s.state_rev, ',' ORDER BY s.id)
                          FROM gdsm_strategies s
                          WHERE s.user_id = g.user_id AND s.id <> g.id
                            AND s.status = 'running' AND s.deleted_at IS NULL), ''),
                $2::text IS NULL OR EXISTS (
                    SELECT 1 FROM worker_leases
                    WHERE lease_name = $2 AND instance_id = $3
                      AND released_at IS NULL AND expires_at > clock_timestamp())
         FROM gdsm_strategies g
         JOIN trading_accounts a ON a.id = g.trading_account_id
         LEFT JOIN account_trading_runtime r ON r.trading_account_id = a.id
         WHERE g.id = $1",
    )
    .bind(id)
    .bind(identity.map(|_| crate::worker_lease::TRADING_LEASE))
    .bind(identity.map(|who| who.instance_id.clone()))
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((
        rev,
        status,
        deleted,
        account_id,
        user_id,
        account_type,
        state,
        reconciliation_status,
        global_kill,
        siblings,
        lease_held,
    )) = row
    else {
        return Ok(None);
    };
    let shared_exposure = if siblings.is_empty() {
        Some(super::exposure::SharedExposure::default())
    } else if known_siblings == Some(siblings.as_str()) {
        None
    } else {
        Some(read_shared_exposure(&mut tx, owner, id).await?)
    };
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Some(StepProbe {
        rev,
        running: status == "running" && !deleted,
        lease_held,
        account: super::control::AccountContext {
            account_id,
            user_id,
            account_type,
            state,
            global_kill,
            reconciliation_status,
        },
        siblings,
        shared_exposure,
    }))
}

enum InMemory {
    /// Nothing durable changed: no transaction. The flag tells whether a step ran (it
    /// did not when every observation was held back).
    Done(
        Box<CachedStrategy>,
        AppliedEvents,
        Option<DeferredNote>,
        bool,
    ),
    /// The step needs its transaction. The state is as it was before the step.
    Persist(Box<CachedStrategy>, &'static str),
    /// The row moved on, or the strategy stopped: read it again under the lock.
    Stale,
}

async fn step_in_memory(
    pool: &PgPool,
    id: Uuid,
    mut cached: Box<CachedStrategy>,
    snaps: &[MarketSnap],
    complete_tapes: &BTreeMap<String, i64>,
    live_books: Option<LiveBooks<'_>>,
    waiting_notes: usize,
    started: Instant,
) -> Result<InMemory, String> {
    let known = cached.siblings.as_ref().map(|(revs, _)| revs.as_str());
    let Some(probe) = probe_step(pool, id, cached.owner, known).await? else {
        return Ok(InMemory::Stale);
    };
    if probe.rev != cached.rev || !probe.running || !probe.lease_held {
        return Ok(InMemory::Stale);
    }
    if let Some(exposure) = probe.shared_exposure {
        cached.siblings = Some((probe.siblings, exposure));
    }
    let account = probe.account;
    let control = super::control::effective_control(
        &account.state,
        account.global_kill,
        account.reconciliation_failed(),
        &cached.cfg,
    );
    let now = step_clock().timestamp();
    if !super::control::pretrade_failures(&cached.persisted.engine, control, now).is_empty() {
        return Ok(InMemory::Persist(cached, "pretrade_reconciliation"));
    }
    if cached.observed.0 != account.state || cached.observed.1 != control.label() {
        return Ok(InMemory::Persist(cached, "account_control"));
    }
    if cached
        .dirty_since
        .is_some_and(|since| step_cache::waited(since) >= step_cache::flush_interval())
        || waiting_notes >= step_cache::MAX_DEFERRED_NOTES / 2
    {
        return Ok(InMemory::Persist(cached, "flush"));
    }
    if !fill_key_candidates(&cached.persisted.engine, snaps).is_empty() {
        // A print on the leg of a live order: its fill key is decided against the
        // durable history, under the lock.
        return Ok(InMemory::Persist(cached, "print_on_live_order"));
    }
    let mut next = cached.persisted.clone();
    next.engine.shared_exposure = cached
        .siblings
        .as_ref()
        .map(|(_, exposure)| exposure.clone())
        .unwrap_or_default();
    let run = run_step(
        &mut next,
        &cached.cfg,
        cached.quote_mode,
        cached.sim_mode,
        control,
        snaps,
        now,
        Some(complete_tapes),
        live_books,
        &BTreeSet::new(),
    );
    match run {
        StepRun::Foreign => Err(FOREIGN_OBSERVATIONS.into()),
        StepRun::HeldBack {
            deferred,
            book_age_ms,
            counters,
        } => {
            counters.record();
            let report = super::engine::empty_report(cached.persisted.engine.regime);
            Ok(InMemory::Done(
                cached,
                AppliedEvents {
                    report,
                    deferred,
                    book_age_ms,
                    db_work_ms: elapsed_ms(started),
                    commit_ms: 0,
                },
                None,
                false,
            ))
        }
        StepRun::Done {
            report,
            deferred,
            book_age_ms,
            now,
            counters,
        } => {
            if trading_decision(&report) {
                return Ok(InMemory::Persist(cached, "trading_decision"));
            }
            if let Some(field) = step_cache::durable_change(&cached.persisted.engine, &next.engine)
            {
                return Ok(InMemory::Persist(cached, field));
            }
            counters.record();
            let note = step_journal_payload(&report).map(|payload| DeferredNote {
                key: format!("step:{id}:{now}:{}", next.engine.seq),
                payload,
                created_at: step_clock(),
            });
            next.engine.shared_exposure = Default::default();
            cached.persisted = next;
            cached.dirty_since.get_or_insert_with(step_clock);
            Ok(InMemory::Done(
                cached,
                AppliedEvents {
                    report,
                    deferred,
                    book_age_ms,
                    db_work_ms: elapsed_ms(started),
                    commit_ms: 0,
                },
                note,
                true,
            ))
        }
    }
}

/// The hot state a later read would return, for the writer's cache. `None` when it must
/// be read from PostgreSQL instead.
fn cached_state(hot: Option<Value>) -> Option<Persisted> {
    let persisted: Persisted = serde_json::from_value(hot?).ok()?;
    // A hot read hydrates archived orders that still hold a reservation
    // (`lock_parts_for_step`). Such a ledger is read from PostgreSQL every time.
    (persisted.engine.capital.reserved <= persisted.engine.order_reserved_total())
        .then_some(persisted)
}

struct Transacted {
    outcome: AppliedEvents,
    /// The state to keep in memory after this transaction, if any.
    cached: Option<Box<CachedStrategy>>,
    /// The transaction committed (it does not when every observation was held back).
    committed: bool,
}

/// One step under the strategy's row lock, saved in one transaction. With `base`, the
/// row is not read again when its revision is still the cached one. `flush_only` saves
/// the cached state and the waiting notes without running a step.
#[allow(clippy::too_many_arguments)]
async fn step_in_transaction(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
    snaps: &[MarketSnap],
    now: i64,
    complete_tapes: Option<&BTreeMap<String, i64>>,
    live_books: Option<LiveBooks<'_>>,
    base: Option<Box<CachedStrategy>>,
    notes: &[DeferredNote],
    keep_in_memory: bool,
    flush_only: bool,
    transaction_started: Instant,
    clocks: Option<&StepCache>,
) -> Result<Transacted, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|e| e.to_string())?;
    crate::worker_lease::ensure_held(&mut tx).await?;
    // Account lock first (share), then the strategy row: the same order as every API path.
    let account = super::control::lock_account_for_strategy(&mut tx, id).await?;
    let owner = lock_owner(&mut tx, id).await?;
    if user_id.is_some_and(|u| u != owner) {
        return Err("strategy not found".into());
    }
    let hot = complete_tapes.is_some();
    let base = match base {
        Some(cached) => {
            // The row is locked (`lock_owner`): its revision cannot move any more.
            let row: Option<(i64, String, bool)> = sqlx::query_as(
                "SELECT state_rev, status, deleted_at IS NOT NULL FROM gdsm_strategies WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            match row {
                Some((rev, status, false)) if rev == cached.rev && status == "running" => {
                    Some(cached)
                }
                _ => {
                    step_cache::add(&METRICS.reloads, 1);
                    None
                }
            }
        }
        None => None,
    };
    if flush_only && base.is_none() {
        // Nothing of ours to save: the row is newer than the state in memory.
        write_deferred_notes(&mut tx, owner, id, notes).await?;
        let db_work_ms = elapsed_ms(transaction_started);
        let commit_started = Instant::now();
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(Transacted {
            outcome: AppliedEvents {
                report: super::engine::empty_report(super::engine::Regime::Quiet),
                deferred: BTreeSet::new(),
                book_age_ms: Vec::new(),
                db_work_ms,
                commit_ms: elapsed_ms(commit_started),
            },
            cached: None,
            committed: true,
        });
    }
    // Revision, unsaved-since and recorded control of the state taken from memory.
    let mut memory = None;
    let (quote_mode, sim_mode, cfg, mut persisted, stored_parts) = match base {
        Some(cached) => {
            let cached = *cached;
            memory = Some((
                cached.rev,
                cached.dirty_since,
                cached.observed,
                cached.siblings,
            ));
            (
                cached.quote_mode,
                cached.sim_mode,
                cached.cfg,
                cached.persisted,
                cached.parts,
            )
        }
        None => {
            let (status, quote_mode, sim_mode, cfg, mut persisted) =
                lock_parts_for_step(&mut tx, id, hot).await?;
            if status != "running" {
                return Err(NOT_RUNNING.into());
            }
            // The row may hold older book clocks than this writer has already seen.
            if let Some(cache) = clocks {
                cache.restore_clocks(id, &mut persisted.engine);
            }
            (quote_mode, sim_mode, cfg, persisted, None)
        }
    };
    super::replacement::log_applied_settings(id, &cfg);
    let mut control = super::control::effective_control(
        &account.state,
        account.global_kill,
        account.reconciliation_failed(),
        &cfg,
    );
    let mut outcome = AppliedEvents {
        report: super::engine::empty_report(persisted.engine.regime),
        deferred: BTreeSet::new(),
        book_age_ms: Vec::new(),
        db_work_ms: 0,
        commit_ms: 0,
    };
    let mut step_now = now;
    if !flush_only {
        let failures = super::control::pretrade_failures(&persisted.engine, control, now);
        if !failures.is_empty() {
            tracing::error!(
                strategy = %id,
                account = %account.account_id,
                failures = ?failures,
                "gdsm pre-trade reconciliation failed: new buys blocked for the account"
            );
            super::control::mark_reconciliation_failed(&mut tx, &account, id, &failures).await?;
            if control == AccountControl::Run
                || matches!(
                    control,
                    AccountControl::ReduceOnly {
                        complete_second_leg: true
                    }
                )
            {
                control = AccountControl::ReduceOnly {
                    complete_second_leg: false,
                };
            }
        }
        // Owner-wide exposure: serialise this owner's strategy steps, then read the others'
        // committed state. Never persisted; the engine compares it with its own on placement.
        persisted.engine.shared_exposure = load_shared_exposure(&mut tx, owner, id).await?;
        let mut already_archived = BTreeSet::new();
        if hot {
            let keys = fill_key_candidates(&persisted.engine, snaps);
            if !keys.is_empty() {
                already_archived = sqlx::query_scalar(
                    "SELECT key FROM gdsm_engine_history
                     WHERE strategy_id = $1 AND kind = 'fill_keys' AND key = ANY($2)",
                )
                .bind(id)
                .bind(&keys)
                .fetch_all(&mut *tx)
                .await
                .map_err(|err| err.to_string())?
                .into_iter()
                .collect();
            }
        }
        let before = memory.is_some().then(|| persisted.engine.clone());
        let run = run_step(
            &mut persisted,
            &cfg,
            quote_mode,
            sim_mode,
            control,
            snaps,
            now,
            complete_tapes,
            live_books,
            &already_archived,
        );
        let (report, deferred, book_age_ms, decided_at) = match run {
            StepRun::Foreign => return Err(FOREIGN_OBSERVATIONS.into()),
            StepRun::HeldBack {
                deferred,
                book_age_ms,
                counters,
            } => {
                // Every observation was held back for recovery. Nothing changed: the
                // transaction is dropped and the observations return to the runtime.
                counters.record();
                let report = super::engine::empty_report(persisted.engine.regime);
                // The state taken from memory is as it was: its revision was just
                // confirmed under the lock, and this transaction writes nothing.
                let cached = match (memory, before) {
                    (Some((rev, dirty_since, observed, siblings)), Some(engine))
                        if keep_in_memory =>
                    {
                        persisted.engine = engine;
                        Some(Box::new(CachedStrategy {
                            rev,
                            owner,
                            quote_mode,
                            sim_mode,
                            cfg,
                            persisted,
                            parts: stored_parts,
                            dirty_since,
                            observed,
                            siblings,
                        }))
                    }
                    _ => None,
                };
                return Ok(Transacted {
                    outcome: AppliedEvents {
                        report,
                        deferred,
                        book_age_ms,
                        db_work_ms: elapsed_ms(transaction_started),
                        commit_ms: 0,
                    },
                    cached,
                    committed: false,
                });
            }
            StepRun::Done {
                report,
                deferred,
                book_age_ms,
                now,
                counters,
            } => {
                counters.record();
                (report, deferred, book_age_ms, now)
            }
        };
        step_now = decided_at;
        step_cache::add(&METRICS.steps, 1);
        if trading_decision(&report) {
            step_cache::add(&METRICS.trading_decisions, 1);
        }
        if hot && !report.new_merges.is_empty() {
            // A persisted merge watermark normally makes replay impossible. An
            // inconsistent import must also fail closed before spending collateral.
            let merge_ids = report
                .new_merges
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>();
            let duplicate: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM gdsm_engine_history
                      WHERE strategy_id = $1 AND kind = 'merge_keys' AND key = ANY($2))",
            )
            .bind(id)
            .bind(&merge_ids)
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
            if duplicate {
                return Err("gdsm merge conflicts with durable history".into());
            }
        }
        let journal = report
            .new_fills
            .iter()
            .map(|fill| ("fill", format!("{id}:{}", fill.id), json!(fill)))
            .chain(
                report
                    .new_merges
                    .iter()
                    .map(|merge| ("merge", format!("{id}:{}", merge.id), json!(merge))),
            )
            .collect::<Vec<_>>();
        for batch in journal.chunks(500).filter(|_| !hot) {
            let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                "INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload) ",
            );
            query.push_values(batch, |mut row, (kind, key, payload)| {
                row.push_bind(owner)
                    .push_bind(id)
                    .push_bind(*kind)
                    .push_bind(key)
                    .push_bind(payload);
            });
            query.push(" ON CONFLICT (idempotency_key) DO NOTHING");
            query
                .build()
                .execute(&mut *tx)
                .await
                .map_err(|err| err.to_string())?;
        }
        // Notes of earlier steps first: the journal keeps the order the steps ran in.
        write_deferred_notes(&mut tx, owner, id, notes).await?;
        if let Some(payload) = step_journal_payload(&report) {
            let key = format!("step:{id}:{decided_at}:{}", persisted.engine.seq);
            insert_journal(&mut tx, owner, id, "step", &key, payload).await?;
        }
        outcome.report = report;
        outcome.deferred = deferred;
        outcome.book_age_ms = book_age_ms;
    } else {
        write_deferred_notes(&mut tx, owner, id, notes).await?;
    }
    let saved = save_state(
        &mut tx,
        owner,
        id,
        &persisted,
        "running",
        hot,
        stored_parts.as_ref(),
        keep_in_memory,
    )
    .await?;
    super::residuals::sync_from_engine(
        &mut tx,
        owner,
        account.account_id,
        id,
        &persisted,
        step_now,
    )
    .await?;
    super::control::record_observation(&mut tx, &account, control).await?;
    outcome.db_work_ms = elapsed_ms(transaction_started);
    let commit_started = Instant::now();
    tx.commit().await.map_err(|e| e.to_string())?;
    outcome.commit_ms = elapsed_ms(commit_started);
    // Only now is the state in memory the committed state.
    let cached = match saved {
        Some(saved) if keep_in_memory => cached_state(saved.hot).map(|persisted| {
            Box::new(CachedStrategy {
                rev: saved.rev,
                owner,
                quote_mode,
                sim_mode,
                cfg,
                persisted,
                parts: saved.parts,
                dirty_since: None,
                observed: (account.state.clone(), control.label()),
                siblings: None,
            })
        }),
        _ => None,
    };
    Ok(Transacted {
        outcome,
        cached,
        committed: true,
    })
}

/// Journal rows of steps that changed nothing durable, with the time each step ran.
async fn write_deferred_notes(
    tx: &mut crate::db::Tx<'_>,
    owner: Uuid,
    id: Uuid,
    notes: &[DeferredNote],
) -> Result<(), String> {
    if notes.is_empty() {
        return Ok(());
    }
    let rows = notes
        .iter()
        .map(
            |note| json!({"key": note.key, "payload": note.payload, "created_at": note.created_at}),
        )
        .collect::<Vec<_>>();
    sqlx::query(
        "INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload, created_at)
         SELECT $1, $2, 'step', note.key, note.payload, note.created_at
         FROM jsonb_to_recordset($3) note(key text, payload jsonb, created_at timestamptz)
         ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(owner)
    .bind(id)
    .bind(json!(rows))
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    step_cache::add(&METRICS.notes_written, notes.len());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_observations(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
    snaps: &[MarketSnap],
    now: i64,
    complete_tapes: Option<&BTreeMap<String, i64>>,
    live_books: Option<LiveBooks<'_>>,
    cache: Option<&mut StepCache>,
) -> Result<AppliedEvents, String> {
    let transaction_started = Instant::now();
    step_cache::add(&METRICS.events, snaps.len());
    let mut cache = cache.filter(|_| step_cache::cache_enabled() && complete_tapes.is_some());
    let mut base = None;
    let mut reason = "state_not_in_memory";
    if let (Some(cache), Some(tapes)) = (cache.as_deref_mut(), complete_tapes) {
        if let Some(cached) = cache.strategies.remove(&id) {
            let waiting = cache.notes.get(&id).map_or(0, Vec::len);
            // An error drops the state held in memory: the next step reads the row again.
            match step_in_memory(
                pool,
                id,
                Box::new(cached),
                snaps,
                tapes,
                live_books,
                waiting,
                transaction_started,
            )
            .await?
            {
                InMemory::Done(cached, outcome, note, stepped) => {
                    cache.note_clocks(id, &cached.persisted.engine);
                    cache.strategies.insert(id, *cached);
                    if stepped {
                        step_cache::add(&METRICS.steps, 1);
                        step_cache::add(&METRICS.noop_steps, 1);
                        step_cache::add(&METRICS.transactions_skipped, 1);
                    }
                    if let Some(note) = note {
                        step_cache::add(&METRICS.notes_deferred, 1);
                        cache.push_note(id, note);
                    }
                    return Ok(outcome);
                }
                InMemory::Persist(cached, why) => {
                    base = Some(cached);
                    reason = why;
                }
                InMemory::Stale => {
                    step_cache::add(&METRICS.reloads, 1);
                    reason = "row_changed";
                }
            }
        }
    }
    let notes = cache
        .as_deref()
        .and_then(|cache| cache.notes.get(&id).cloned())
        .unwrap_or_default();
    let result = step_in_transaction(
        pool,
        user_id,
        role,
        id,
        snaps,
        now,
        complete_tapes,
        live_books,
        base,
        &notes,
        cache.is_some(),
        false,
        transaction_started,
        cache.as_deref(),
    )
    .await;
    match result {
        Ok(done) => {
            if done.committed {
                step_cache::add(&METRICS.transactions_committed, 1);
                if reason == "flush" {
                    step_cache::add(&METRICS.flushes, 1);
                } else {
                    step_cache::add(&METRICS.durable_changes, 1);
                }
                step_cache::note_reason(reason);
            }
            if let Some(cache) = cache {
                if done.committed {
                    cache.notes.remove(&id);
                }
                if let Some(cached) = done.cached {
                    cache.note_clocks(id, &cached.persisted.engine);
                    cache.strategies.insert(id, *cached);
                }
            }
            Ok(done.outcome)
        }
        Err(error) => {
            if error != NOT_RUNNING && error != FOREIGN_OBSERVATIONS {
                step_cache::add(&METRICS.transactions_failed, 1);
            }
            Err(error)
        }
    }
}

/// Save what the event writer still holds only in memory: reconstructible state that has
/// waited [`step_cache::flush_interval`], and the step notes of strategies without it.
/// Called by the writer when no event arrives; a busy writer flushes with its next step.
///
/// `everything` (shutdown) saves all of it regardless of how long it has waited. Returns
/// false when a flush failed.
pub(super) async fn flush_step_cache(
    pool: &PgPool,
    cache: &mut StepCache,
    everything: bool,
) -> bool {
    let interval = if everything {
        std::time::Duration::ZERO
    } else {
        step_cache::flush_interval()
    };
    let mut due = cache.due(interval);
    for (id, notes) in &cache.notes {
        let waited = notes
            .first()
            .is_some_and(|note| step_cache::waited(note.created_at) >= interval);
        if waited && !due.contains(id) {
            due.push(*id);
        }
    }
    let mut ok = true;
    for id in due {
        let base = cache.strategies.remove(&id).map(Box::new);
        let notes = cache.notes.get(&id).cloned().unwrap_or_default();
        let had_state = base.is_some();
        match step_in_transaction(
            pool,
            None,
            "worker",
            id,
            &[],
            Utc::now().timestamp(),
            Some(&BTreeMap::new()),
            None,
            base,
            &notes,
            true,
            true,
            Instant::now(),
            None,
        )
        .await
        {
            Ok(done) => {
                step_cache::add(&METRICS.transactions_committed, 1);
                step_cache::add(&METRICS.flushes, 1);
                step_cache::note_reason(if had_state {
                    "idle_flush"
                } else {
                    "notes_flush"
                });
                cache.notes.remove(&id);
                if let Some(cached) = done.cached {
                    cache.strategies.insert(id, *cached);
                }
            }
            Err(error) => {
                step_cache::add(&METRICS.transactions_failed, 1);
                if error == "strategy not found" {
                    cache.notes.remove(&id);
                    cache.book_clocks.remove(&id);
                }
                ok = false;
                tracing::warn!(strategy = %id, error = %crate::security::redact(&error),
                    "gdsm state flush failed; the row is read again on the next step");
            }
        }
    }
    ok
}

/// First-leg exposure of the owner's *other* running GDSM strategies (2026-12-10).
///
/// Takes a transaction-scoped advisory lock per owner first, so two strategies of the same
/// owner never both pass the owner-wide caps on the same stale view: the second step waits
/// for the first to commit and then reads its new orders. Lock order is unchanged for every
/// existing path (lease, account, strategy row, then this advisory lock); no other path takes
/// it, and the reads below take no row locks.
///
/// Only the parts of `engine_state` the aggregate needs are extracted in SQL: inventory,
/// live orders and the universe's event groups. Each strategy's ledger is only read.
pub async fn load_shared_exposure(
    tx: &mut crate::db::Tx<'_>,
    owner: Uuid,
    id: Uuid,
) -> Result<super::exposure::SharedExposure, String> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('gdsm_shared_exposure:' || $1::text, 0))",
    )
    .bind(owner)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    read_shared_exposure(tx, owner, id).await
}

/// The read of [`load_shared_exposure`] without the owner lock: what a step that writes
/// nothing compares itself with.
async fn read_shared_exposure(
    tx: &mut crate::db::Tx<'_>,
    owner: Uuid,
    id: Uuid,
) -> Result<super::exposure::SharedExposure, String> {
    let rows: Vec<(Uuid, Value, Value, Value)> = sqlx::query_as(
        "SELECT s.id,
                COALESCE(doc.state->'engine'->'markets', '{}'::jsonb),
                COALESCE((
                    SELECT jsonb_agg(o)
                    FROM jsonb_array_elements(COALESCE(doc.state->'engine'->'orders', '[]'::jsonb)) o
                    WHERE o->>'status' IN ('pending_submission', 'open', 'partial', 'cancel_pending')
                ), '[]'::jsonb),
                COALESCE((
                    SELECT jsonb_object_agg(m->>'condition_id', m->>'event_group')
                    FROM jsonb_array_elements(COALESCE(doc.state->'universe', '[]'::jsonb)) m
                    WHERE m ? 'condition_id' AND m ? 'event_group'
                ), '{}'::jsonb)
         FROM gdsm_strategies s
         CROSS JOIN LATERAL (SELECT gdsm_state_doc(s.id, s.engine_state) AS state OFFSET 0) doc
         WHERE s.user_id = $1 AND s.id <> $2 AND s.status = 'running' AND s.deleted_at IS NULL",
    )
    .bind(owner)
    .bind(id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut total = super::exposure::SharedExposure::default();
    for (other, markets, orders, groups) in rows {
        let parsed = (|| -> Result<_, serde_json::Error> {
            let markets: BTreeMap<String, super::engine::Inventory> =
                serde_json::from_value(markets)?;
            let orders: Vec<super::engine::RestingOrder> = serde_json::from_value(orders)?;
            let groups: BTreeMap<String, String> = serde_json::from_value(groups)?;
            Ok((markets, orders, groups))
        })();
        let (markets, orders, groups) = match parsed {
            Ok(p) => p,
            Err(err) => {
                // Fail closed for new exposure only: an unreadable sibling must not look like
                // zero exposure, but fills, cancels and second legs of this strategy go on.
                tracing::error!(
                    strategy = %id,
                    sibling = %other,
                    error = %err,
                    "gdsm shared exposure: sibling engine state unreadable; new first legs blocked"
                );
                total.unreadable += 1;
                continue;
            }
        };
        let part = super::exposure::contribution(markets.values(), orders.iter(), |cid| {
            groups.get(cid).cloned()
        });
        total.merge(&part);
    }
    Ok(total)
}

/// Apply the account control to a running strategy on a tick without usable books, so a
/// SOFT CLOSE or EMERGENCY STOP still cancels resting orders while the venue is unreachable.
pub async fn enforce_control_tick(pool: &PgPool, id: Uuid, now: i64) -> Result<usize, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    crate::worker_lease::ensure_held(&mut tx).await?;
    let account = super::control::lock_account_for_strategy(&mut tx, id).await?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, cfg, mut persisted) = lock_parts(&mut tx, id).await?;
    let control = super::control::effective_control(
        &account.state,
        account.global_kill,
        account.reconciliation_failed(),
        &cfg,
    );
    if control == AccountControl::Run || status != "running" {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(0);
    }
    let report =
        super::engine::enforce_control_without_books(&mut persisted.engine, &cfg, now, control);
    let changed = report.cancelled.len() + report.order_events.len();
    if changed > 0 {
        let key = format!("control:{id}:{now}:{}", persisted.engine.seq);
        insert_journal(
            &mut tx,
            owner,
            id,
            "step",
            &key,
            json!({
                "regime": persisted.engine.regime,
                "placed": [],
                "cancelled": report.cancelled,
                "notes": [format!("account control {} enforced without market data", control.label())],
            }),
        )
        .await?;
        save_locked(&mut tx, owner, id, &persisted, &status).await?;
    }
    super::control::record_observation(&mut tx, &account, control).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(changed)
}

pub async fn compare_modes(
    cfg: &GdsmConfig,
    bankroll: Decimal,
    frames: &[Vec<MarketSnap>],
) -> Value {
    let start = frames
        .first()
        .and_then(|f| f.first())
        .map(|s| s.book_ts)
        .unwrap_or(0);
    let mut rows = vec![];
    for mode in [QuoteMode::Hybrid, QuoteMode::Hybrid, QuoteMode::Hybrid] {
        let state = replay(mode, SimMode::Conservative, cfg, bankroll, frames, start);
        rows.push(json!({
            "mode": mode_str(mode),
            "sim": "conservative",
            "realized_pnl": state.capital.realized,
            "equity": state.capital.equity(),
            "max_drawdown": state.max_drawdown,
            "merges": state.merges.len(),
            "fills": state.fills.len(),
            "orders": state.orders.len(),
            "unpaired": state.unpaired_total(),
        }));
    }
    json!({
        "fill_model": "conservative",
        "same_tape": true,
        "frames": frames.len(),
        "modes": rows,
        "note": "All three modes saw the same snapshots, bankroll, fees, and limits. Fills are estimates when a print is only at the touch; this compare uses conservative mode, which ignores those prints."
    })
}

async fn load_row(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
) -> Result<StrategyRow, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state
         FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    row.ok_or_else(|| "strategy not found".into())
}

async fn load_config(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<GdsmConfig, String> {
    let row = load_row(pool, Some(user_id), "user", id).await?;
    serde_json::from_value(row.config).map_err(|e| e.to_string())
}

pub(super) async fn lock_owner(tx: &mut crate::db::Tx<'_>, id: Uuid) -> Result<Uuid, String> {
    sqlx::query_scalar("SELECT user_id FROM gdsm_strategies WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "strategy not found".into())
}

/// Lock a strategy row before a statement reads its state. The state is put together
/// from several tables: a read that had to wait for the lock inside the reading statement
/// depends on that statement being evaluated again for the new row version. Locking
/// first makes every later statement of the transaction start from the committed state.
pub(super) async fn lock_strategy_row(
    tx: &mut crate::db::Tx<'_>,
    id: Uuid,
    user_id: Uuid,
) -> Result<(), String> {
    sqlx::query("SELECT 1 FROM gdsm_strategies WHERE id = $1 AND user_id = $2 FOR UPDATE")
        .bind(id)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// [`lock_strategy_row`] for every strategy of an account, in id order.
pub(super) async fn lock_account_strategies(
    tx: &mut crate::db::Tx<'_>,
    account_id: Uuid,
    user_id: Uuid,
) -> Result<(), String> {
    sqlx::query(
        "SELECT 1 FROM gdsm_strategies WHERE trading_account_id = $1 AND user_id = $2
         ORDER BY id FOR UPDATE",
    )
    .bind(account_id)
    .bind(user_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn lock_state(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    id: Uuid,
) -> Result<Persisted, String> {
    lock_strategy_row(tx, id, user_id).await?;
    let raw: Option<Value> = sqlx::query_scalar(
        "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(raw) = raw else {
        return Err("strategy not found".into());
    };
    persisted_from_json(raw)
}

pub(super) fn persisted_from_json(raw: Value) -> Result<Persisted, String> {
    let mut persisted: Persisted = serde_json::from_value(raw).map_err(|e| e.to_string())?;
    normalize_engine_after_load(&mut persisted.engine);
    Ok(persisted)
}

pub(super) async fn lock_parts(
    tx: &mut crate::db::Tx<'_>,
    id: Uuid,
) -> Result<(String, QuoteMode, SimMode, GdsmConfig, Persisted), String> {
    lock_parts_for_step(tx, id, false).await
}

async fn lock_parts_for_step(
    tx: &mut crate::db::Tx<'_>,
    id: Uuid,
    hot: bool,
) -> Result<(String, QuoteMode, SimMode, GdsmConfig, Persisted), String> {
    if hot {
        sqlx::query(
            "UPDATE gdsm_strategies
             SET engine_state = gdsm_archive_engine(id, user_id, engine_state, false)
             WHERE id = $1 AND status = 'running' AND deleted_at IS NULL
                 AND NOT (engine_state ? 'history_version')",
        )
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    // The row is locked before its state is read (see `lock_strategy_row`).
    sqlx::query("SELECT 1 FROM gdsm_strategies WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    let sql = if hot {
        "SELECT status, quote_mode, sim_mode, config,
             gdsm_state_doc(id, engine_state) AS engine_state, deleted_at
         FROM gdsm_strategies WHERE id = $1 FOR UPDATE"
    } else {
        "SELECT status, quote_mode, sim_mode, config,
             gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state, deleted_at
         FROM gdsm_strategies WHERE id = $1 FOR UPDATE"
    };
    let row: Option<(
        String,
        String,
        String,
        Value,
        Value,
        Option<chrono::DateTime<Utc>>,
    )> = sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    let Some((status, quote, sim, cfg, state, deleted_at)) = row else {
        return Err("strategy not found".into());
    };
    if deleted_at.is_some() {
        return Err("strategy is not running".into());
    }
    let persisted = if hot {
        let mut persisted: Persisted =
            serde_json::from_value(state).map_err(|err| err.to_string())?;
        // The archive normally holds only zero-reserve terminal orders. In a
        // mismatched ledger, retain the evidence for any anomalous reservation.
        if persisted.engine.capital.reserved > persisted.engine.order_reserved_total() {
            let orders: Vec<sqlx::types::Json<super::engine::RestingOrder>> = sqlx::query_scalar(
                "SELECT payload FROM gdsm_engine_history
                 WHERE strategy_id = $1 AND kind = 'order'
                   AND COALESCE((payload->>'reserved_usd')::numeric, 0) > 0
                   AND NOT (key = ANY($2))",
            )
            .bind(id)
            .bind(
                persisted
                    .engine
                    .orders
                    .iter()
                    .map(|order| order.id.as_str())
                    .collect::<Vec<_>>(),
            )
            .fetch_all(&mut **tx)
            .await
            .map_err(|err| err.to_string())?;
            persisted
                .engine
                .orders
                .extend(orders.into_iter().map(|order| order.0));
        }
        persisted
    } else {
        persisted_from_json(state)?
    };
    Ok((
        status,
        parse_mode(&quote)?,
        parse_sim(&sim)?,
        serde_json::from_value(cfg).map_err(|err| err.to_string())?,
        persisted,
    ))
}

pub(super) async fn current_status(tx: &mut crate::db::Tx<'_>, id: Uuid) -> Result<String, String> {
    sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn save_locked(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    id: Uuid,
    persisted: &Persisted,
    status: &str,
) -> Result<(), String> {
    save_locked_state(tx, user_id, id, persisted, status, false).await
}

async fn save_locked_state(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    id: Uuid,
    persisted: &Persisted,
    status: &str,
    hot: bool,
) -> Result<(), String> {
    save_state(tx, user_id, id, persisted, status, hot, None, false)
        .await
        .map(|_| ())
}

/// What a save stored, for a writer that keeps the state in memory.
struct SavedState {
    /// `gdsm_strategies.state_rev` after the save.
    rev: i64,
    /// The part rows now stored; `None` when the strategy is not split.
    parts: Option<BTreeMap<String, String>>,
    /// The hot document a read returns now (only when asked for).
    hot: Option<Value>,
}

/// Save `persisted` under the strategy's row lock.
///
/// A strategy with archived history (`history_version`) is stored as a core row plus one
/// row per market (`state_parts`). `stored` is what the caller knows the part rows to
/// hold at the locked revision: only rows that differ are written. Without it every row
/// is sent and PostgreSQL skips the unchanged ones. Returns `None` when the strategy row
/// is gone or archived, as the single-statement save did.
#[allow(clippy::too_many_arguments)]
async fn save_state(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    id: Uuid,
    persisted: &Persisted,
    status: &str,
    hot: bool,
    stored: Option<&BTreeMap<String, String>>,
    want_hot: bool,
) -> Result<Option<SavedState>, String> {
    let cap = &persisted.engine.capital;
    if !cap.identity_ok() {
        return Err(
            "cash identity failed: bankroll + realized must equal available + reserved + invested"
                .into(),
        );
    }
    let mut state = serde_json::to_value(persisted).map_err(|e| e.to_string())?;
    let obligations = obligation_ids(&persisted.engine);
    let routes: BTreeMap<_, _> = persisted
        .engine
        .obligation_routes
        .iter()
        .map(|(id, market)| (id.as_str(), market))
        .chain(
            persisted
                .universe
                .iter()
                .map(|market| (market.condition_id.as_str(), market)),
        )
        .filter(|(id, _)| obligations.contains(id))
        .collect();
    if routes.is_empty() {
        state["engine"]
            .as_object_mut()
            .expect("serialized EngineState")
            .remove("obligation_routes");
    } else {
        state["engine"]["obligation_routes"] =
            serde_json::to_value(routes).map_err(|e| e.to_string())?;
    }
    // The row is already locked by this transaction.
    let format: Option<(bool, bool)> = sqlx::query_as(
        "SELECT engine_state ? 'parts_version', engine_state ? 'history_version'
         FROM gdsm_strategies WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((split, archived)) = format else {
        return Ok(None);
    };
    let archive = hot || archived;
    if !(split || (archive && step_cache::parts_enabled())) {
        let sql = "UPDATE gdsm_strategies SET
                status = $3,
                available_cash_usd = $4,
                reserved_cash_usd = $5,
                invested_capital_usd = $6,
                realized_pnl_usd = $7,
                peak_equity_usd = $8,
                max_drawdown_usd = $9,
                engine_state = CASE WHEN $11 OR engine_state ? 'history_version'
                    THEN gdsm_archive_engine(id, user_id, $10, $11)
                    ELSE $10 END,
                state_rev = state_rev + 1,
                updated_at = now()
             WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL
             RETURNING state_rev, CASE WHEN $12 THEN engine_state END";
        let row: Option<(i64, Option<Value>)> = sqlx::query_as(sql)
            .bind(id)
            .bind(user_id)
            .bind(status)
            .bind(cap.available)
            .bind(cap.reserved)
            .bind(cap.invested)
            .bind(cap.realized)
            .bind(persisted.engine.peak_equity)
            .bind(persisted.engine.max_drawdown)
            .bind(state)
            .bind(hot)
            .bind(want_hot && archive)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(row.map(|(rev, hot)| SavedState {
            rev,
            parts: None,
            hot,
        }));
    }

    // Cold history first. The archive function never reads the per-market maps, so it
    // works on the document without them.
    let maps = state_parts::take_market_maps(&mut state);
    let archived: Value = sqlx::query_scalar("SELECT gdsm_archive_engine($1, $2, $3, $4)")
        .bind(id)
        .bind(user_id)
        .bind(state)
        .bind(hot)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    let hot_doc = want_hot.then(|| state_parts::with_market_maps(&archived, &maps));
    let next = state_parts::split(archived, maps)?;
    let (upserts, removed, unchanged) = match stored {
        Some(stored) => {
            let delta = state_parts::delta(stored, &next.parts);
            (delta.upserts, Some(delta.removed), delta.unchanged)
        }
        None => (next.parts.clone(), None, 0),
    };
    if !upserts.is_empty() {
        let keys: Vec<&str> = upserts.keys().map(String::as_str).collect();
        let payloads: Vec<&str> = upserts.values().map(String::as_str).collect();
        // A row whose content is already what is sent is left alone: no new row version.
        let written = sqlx::query(
            "INSERT INTO gdsm_strategy_state_parts (strategy_id, user_id, part_key, payload)
             SELECT $1, $2, part.key, part.payload::jsonb
             FROM unnest($3::text[], $4::text[]) AS part(key, payload)
             ON CONFLICT (strategy_id, part_key) DO UPDATE
                 SET payload = EXCLUDED.payload, updated_at = now()
             WHERE gdsm_strategy_state_parts.payload IS DISTINCT FROM EXCLUDED.payload",
        )
        .bind(id)
        .bind(user_id)
        .bind(&keys)
        .bind(&payloads)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
        step_cache::add(&METRICS.parts_written, written as usize);
        step_cache::add(
            &METRICS.parts_unchanged,
            unchanged + upserts.len().saturating_sub(written as usize),
        );
    } else {
        step_cache::add(&METRICS.parts_unchanged, unchanged);
    }
    let deleted = match &removed {
        Some(removed) if removed.is_empty() => 0,
        Some(removed) => sqlx::query(
            "DELETE FROM gdsm_strategy_state_parts WHERE strategy_id = $1 AND part_key = ANY($2)",
        )
        .bind(id)
        .bind(removed)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected(),
        None => sqlx::query(
            "DELETE FROM gdsm_strategy_state_parts
             WHERE strategy_id = $1 AND NOT (part_key = ANY($2))",
        )
        .bind(id)
        .bind(next.parts.keys().map(String::as_str).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected(),
    };
    step_cache::add(&METRICS.parts_removed, deleted as usize);
    let rev: Option<i64> = sqlx::query_scalar(
        "UPDATE gdsm_strategies SET
            status = $3,
            available_cash_usd = $4,
            reserved_cash_usd = $5,
            invested_capital_usd = $6,
            realized_pnl_usd = $7,
            peak_equity_usd = $8,
            max_drawdown_usd = $9,
            engine_state = $10,
            state_rev = state_rev + 1,
            updated_at = now()
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL
         RETURNING state_rev",
    )
    .bind(id)
    .bind(user_id)
    .bind(status)
    .bind(cap.available)
    .bind(cap.reserved)
    .bind(cap.invested)
    .bind(cap.realized)
    .bind(persisted.engine.peak_equity)
    .bind(persisted.engine.max_drawdown)
    .bind(&next.core)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rev.map(|rev| SavedState {
        rev,
        parts: Some(next.parts),
        hot: hot_doc,
    }))
}

pub(super) async fn insert_journal(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    strategy_id: Uuid,
    kind: &str,
    key: &str,
    payload: Value,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO gdsm_journal (user_id, strategy_id, kind, idempotency_key, payload)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(user_id)
    .bind(strategy_id)
    .bind(kind)
    .bind(key)
    .bind(payload)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn mode_str(mode: QuoteMode) -> &'static str {
    match mode {
        QuoteMode::Hybrid => "hybrid",
    }
}
fn sim_str(mode: SimMode) -> &'static str {
    match mode {
        SimMode::Conservative => "conservative",
        SimMode::Optimistic => "optimistic",
    }
}
fn parse_mode(raw: &str) -> Result<QuoteMode, String> {
    match raw {
        // Rows written before the single quoting model keep their old value.
        "hybrid" | "simultaneous" | "asymmetric" | "sequential" => Ok(QuoteMode::Hybrid),
        _ => Err("unknown quote mode".into()),
    }
}
fn parse_sim(raw: &str) -> Result<SimMode, String> {
    match raw {
        "conservative" => Ok(SimMode::Conservative),
        "optimistic" => Ok(SimMode::Optimistic),
        _ => Err("unknown simulation mode".into()),
    }
}

pub fn running_ids_sql() -> &'static str {
    "SELECT id FROM gdsm_strategies WHERE status = 'running' AND deleted_at IS NULL ORDER BY updated_at"
}

fn shutdown_paper_engine_for_delete(engine: &mut EngineState) {
    release_orders(engine);
    engine.pending_replaces.clear();
    engine.reprice_trackers.clear();
}

fn idle_selection_lifecycle(lc: &mut SelectionLifecycleState) {
    lc.scan_in_progress = false;
    lc.scan_started_at = None;
}

/// Soft-delete a GDSM paper strategy: stop worker ticks, cancel resting paper orders for this strategy only,
/// disable selection scans, and hide from active lists. Financial history and inventory are preserved.
/// Idempotent when already deleted. Journal and selection history rows are retained.
pub async fn delete_strategy(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtext('gdsm-delete:' || $1::text))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !acquired {
        return Err("strategy delete already in progress".into());
    }

    lock_strategy_row(&mut tx, id, user_id).await?;
    let row: Option<(
        Option<chrono::DateTime<chrono::Utc>>,
        Value,
        String,
        String,
        Value,
    )> = sqlx::query_as(
        "SELECT g.deleted_at, gdsm_read_engine(g.id, gdsm_state_doc(g.id, g.engine_state)) AS engine_state, a.account_type, g.status, COALESCE(g.selection_lifecycle, '{}'::jsonb)
         FROM gdsm_strategies g
         JOIN trading_accounts a ON a.id = g.trading_account_id AND a.user_id = g.user_id
         WHERE g.id = $1 AND g.user_id = $2
         FOR UPDATE OF g",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((deleted_at, state_json, account_type, _status, lifecycle_json)) = row else {
        return Err("strategy not found".into());
    };
    if deleted_at.is_some() {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    if account_type != "paper" {
        return Err("only paper GDSM strategies can be deleted".into());
    }

    let mut persisted = persisted_from_json(state_json)?;
    shutdown_paper_engine_for_delete(&mut persisted.engine);
    let mut lifecycle: SelectionLifecycleState =
        serde_json::from_value(lifecycle_json).unwrap_or_default();
    idle_selection_lifecycle(&mut lifecycle);
    let lifecycle_val = serde_json::to_value(&lifecycle).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = $3, updated_at = now() WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .bind(lifecycle_val)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    save_locked(&mut tx, user_id, id, &persisted, "stopped").await?;
    let key = format!("delete:{id}");
    insert_journal(
        &mut tx,
        user_id,
        id,
        "deleted",
        &key,
        json!({ "soft": true }),
    )
    .await?;
    sqlx::query(
        "UPDATE gdsm_strategies SET deleted_at = now(), updated_at = now() WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Restore one soft-deleted paper strategy and start it with the verified markets.
/// Capital, fills, and historical orders are not rewritten. An empty book of orders
/// and a flat inventory are required, so this cannot paper over an open position.
pub async fn launch_three_market_paper(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    markets: &[ListedMarket],
) -> Result<(), String> {
    if markets.len() != 3 {
        return Err("three distinct markets are required".into());
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_tokens = BTreeSet::new();
    for market in markets {
        if !seen_ids.insert(market.condition_id.clone()) {
            return Err("duplicate market".into());
        }
        if market.yes_token.is_empty()
            || market.no_token.is_empty()
            || market.yes_token == market.no_token
            || !seen_tokens.insert(market.yes_token.clone())
            || !seen_tokens.insert(market.no_token.clone())
        {
            return Err("yes and no token ids must be distinct".into());
        }
    }

    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    lock_strategy_row(&mut tx, id, user_id).await?;
    let row: Option<(
        String,
        Option<chrono::DateTime<Utc>>,
        Decimal,
        Decimal,
        Decimal,
        Decimal,
        Decimal,
        String,
        String,
        Value,
        Value,
    )> = sqlx::query_as(
        "SELECT g.status, g.deleted_at, g.bankroll_usd, g.available_cash_usd, g.reserved_cash_usd,
                g.invested_capital_usd, g.realized_pnl_usd, a.account_type, a.operating_mode,
                g.config, gdsm_read_engine(g.id, gdsm_state_doc(g.id, g.engine_state)) AS engine_state
         FROM gdsm_strategies g
         JOIN trading_accounts a ON a.id = g.trading_account_id AND a.user_id = g.user_id
         WHERE g.id = $1 AND g.user_id = $2
         FOR UPDATE OF g",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((
        status,
        _deleted_at,
        bankroll,
        available,
        reserved,
        invested,
        realized,
        account_type,
        operating_mode,
        cfg_json,
        state_json,
    )) = row
    else {
        return Err("strategy not found".into());
    };
    if account_type != "paper" || operating_mode != "paper_trading" {
        return Err("strategy account is not paper".into());
    }
    if status != "stopped" {
        return Err(format!("strategy status is {status}"));
    }
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    let mut persisted = persisted_from_json(state_json)?;
    let cap = &persisted.engine.capital;
    if !cap.identity_ok()
        || !same_money(cap.bankroll, bankroll)
        || !same_money(cap.available, available)
        || !same_money(cap.reserved, reserved)
        || !same_money(cap.invested, invested)
        || !same_money(cap.realized, realized)
    {
        return Err("strategy accounting does not match the stored columns".into());
    }
    if !persisted.universe.is_empty()
        || !persisted.engine.orders.is_empty()
        || !persisted.engine.fills.is_empty()
        || persisted.engine.markets.values().any(|inv| {
            inv.yes_shares.abs() > Decimal::new(1, 7) || inv.no_shares.abs() > Decimal::new(1, 7)
        })
    {
        return Err("strategy already has markets, orders, or inventory".into());
    }
    let now = Utc::now().timestamp();
    for market in markets {
        screen_meta(
            &market.condition_id,
            &market.tags,
            market.neg_risk,
            market.closed,
            false,
            true,
            market.end_ts,
            &cfg,
            now,
        )?;
        persisted.universe.push(market.clone());
    }
    sqlx::query(
        "UPDATE gdsm_strategies SET deleted_at = NULL, updated_at = now() WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    save_locked(&mut tx, user_id, id, &persisted, "running").await?;
    if cfg.selection_mode == SelectionMode::Automatic {
        let lc = serde_json::to_value(selection_lifecycle_ready_for_immediate_scan())
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE gdsm_strategies SET selection_lifecycle = $3, updated_at = now() WHERE id = $1 AND user_id = $2",
        )
        .bind(id)
        .bind(user_id)
        .bind(lc)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    let ids: Vec<&str> = markets.iter().map(|m| m.condition_id.as_str()).collect();
    insert_journal(
        &mut tx,
        user_id,
        id,
        "launched",
        &format!("launch:{id}"),
        json!({
            "paper": true,
            "markets": ids,
            "reason": "three markets qualified"
        }),
    )
    .await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

fn same_money(left: Decimal, right: Decimal) -> bool {
    (left - right).abs() <= Decimal::new(1, 7)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SelectionLifecycleState {
    #[serde(default)]
    pub scan_in_progress: bool,
    #[serde(default)]
    pub scan_started_at: Option<chrono::DateTime<Utc>>,
    #[serde(default)]
    pub last_scan_at: Option<chrono::DateTime<Utc>>,
    #[serde(default)]
    pub last_run_id: Option<Uuid>,
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Initial readiness milestone. Set once three distinct markets have been admitted.
    /// It does not stop later admissions.
    #[serde(default)]
    pub initial_three_complete: bool,
    #[serde(default)]
    pub admitted_count: u32,
    #[serde(default)]
    pub first_leg_order_count: u32,
    #[serde(default)]
    pub fill_market_count: u32,
    #[serde(default)]
    pub rejected_before_entry: u32,
    #[serde(default)]
    pub removed_from_eligibility: u32,
    /// Market rotation (F3): evaluations, drains, cooldowns and decision history.
    #[serde(default)]
    pub rotation: super::rotation::RotationState,
}

pub async fn peek_selection_interval(
    pool: &PgPool,
    strategy_id: Uuid,
) -> Result<Option<i64>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(String, Value)> =
        sqlx::query_as("SELECT status, config FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((status, cfg_json)) = row else {
        return Ok(None);
    };
    if status != "running" {
        return Ok(None);
    }
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    if cfg.selection_mode != SelectionMode::Automatic {
        return Ok(None);
    }
    Ok(Some(effective_scan_interval_secs(&cfg)))
}

/// The pause the worker actually waits between discovery passes. Create and patch reject
/// values below the floor; a row stored before that validation is clamped here, and the
/// selection status reports this value so the UI shows what the worker uses.
pub fn effective_scan_interval_secs(cfg: &GdsmConfig) -> i64 {
    cfg.selection_scan_interval_secs
        .max(super::engine::MIN_SELECTION_SCAN_INTERVAL_SECS)
}

/// Strategy context for the candidates of one selection scan, reused while the strategy row
/// is unchanged (2026-12-12).
///
/// A scan used to read and parse the whole `config` + `engine_state` (~1.5 MB of JSON) once per
/// candidate: ~1,650 times a scan. Each call now reads the row version (`xmin`) first and reuses
/// the parsed context when it is the same row version: any `UPDATE` (the paper tick saves every
/// ~10 s, an admission, a stop) writes a new version, so a reused context is exactly what a full
/// read would return at that moment. A changed version, or a strategy that stopped running,
/// reads the current strategy state. Candidate screening needs active orders,
/// inventory and Universe. Historical rotation checks use their own full read.

#[derive(Default)]
pub struct SelectionContextCache {
    entry: tokio::sync::Mutex<Option<(String, std::sync::Arc<(GdsmConfig, Persisted)>)>>,
    hits: std::sync::atomic::AtomicU64,
    loads: std::sync::atomic::AtomicU64,
}

impl SelectionContextCache {
    pub async fn load(
        &self,
        pool: &PgPool,
        strategy_id: Uuid,
    ) -> Result<std::sync::Arc<(GdsmConfig, Persisted)>, String> {
        use std::sync::atomic::Ordering;
        let mut tx = begin_as(pool, None, "worker")
            .await
            .map_err(|e| e.to_string())?;
        let version: Option<String> = sqlx::query_scalar(
            "SELECT xmin::text FROM gdsm_strategies WHERE id = $1 AND status = 'running' AND deleted_at IS NULL",
        )
        .bind(strategy_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let Some(version) = version else {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Err("strategy not running".into());
        };
        if let Some((cached, ctx)) = self.entry.lock().await.as_ref() {
            if *cached == version {
                tx.commit().await.map_err(|e| e.to_string())?;
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(ctx.clone());
            }
        }
        let row: Option<(String, Value, Value)> = sqlx::query_as(
            "SELECT xmin::text, config, gdsm_state_doc(id, engine_state) FROM gdsm_strategies WHERE id = $1 AND status = 'running' AND deleted_at IS NULL",
        )
        .bind(strategy_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        let Some((version, cfg_json, state_json)) = row else {
            return Err("strategy not running".into());
        };
        let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
        let persisted: Persisted = persisted_from_json(state_json)?;
        let ctx = std::sync::Arc::new((cfg, persisted));
        *self.entry.lock().await = Some((version, ctx.clone()));
        self.loads.fetch_add(1, Ordering::Relaxed);
        Ok(ctx)
    }

    /// `(full reads, reuses)` so far.
    pub fn counts(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.loads.load(Ordering::Relaxed),
            self.hits.load(Ordering::Relaxed),
        )
    }
}

/// Window of the skipped / total decision counts in the selection status.
pub const SELECTION_COUNTS_WINDOW_HOURS: i32 = 24;

pub async fn load_selection_context_worker(
    pool: &PgPool,
    strategy_id: Uuid,
) -> Result<(GdsmConfig, Persisted), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(Value, Value)> = sqlx::query_as(
        "SELECT config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies WHERE id = $1 AND status = 'running' AND deleted_at IS NULL",
    )
    .bind(strategy_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some((cfg_json, state_json)) = row else {
        return Err("strategy not running".into());
    };
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    let persisted: Persisted = persisted_from_json(state_json)?;
    Ok((cfg, persisted))
}

pub async fn try_begin_selection_scan(
    pool: &PgPool,
    strategy_id: Uuid,
    interval_secs: i64,
    stale_secs: i64,
) -> Result<Option<Uuid>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let row: Option<(String, Value, Value, Option<chrono::DateTime<Utc>>)> = sqlx::query_as(
        "SELECT status, config, selection_lifecycle, deleted_at FROM gdsm_strategies WHERE id = $1 FOR UPDATE",
    )
    .bind(strategy_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((status, config_json, lifecycle_json, deleted_at)) = row else {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    };
    if deleted_at.is_some() || status != "running" {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    }
    let cfg: GdsmConfig = serde_json::from_value(config_json).map_err(|e| e.to_string())?;
    if cfg.selection_mode != SelectionMode::Automatic {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    }
    let mut lifecycle: SelectionLifecycleState =
        serde_json::from_value(lifecycle_json).unwrap_or_default();
    let now = Utc::now();

    if lifecycle.scan_in_progress {
        let stale = lifecycle
            .scan_started_at
            .map(|s| now.signed_duration_since(s).num_seconds() >= stale_secs)
            .unwrap_or(true);
        if !stale {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        }
        if let Some(prev) = lifecycle.last_run_id {
            sqlx::query(
                "UPDATE gdsm_selection_runs SET status = 'failed', finished_at = GREATEST(now(), started_at), error = $2
                 WHERE id = $1 AND status = 'running'",
            )
            .bind(prev)
            .bind("stale scan lock recovered")
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
    } else if let Some(last) = lifecycle.last_scan_at {
        if now.signed_duration_since(last).num_seconds() < interval_secs {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        }
    }

    let run_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO gdsm_selection_runs (id, strategy_id, status) VALUES ($1, $2, 'running')",
    )
    .bind(run_id)
    .bind(strategy_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    lifecycle.scan_in_progress = true;
    lifecycle.scan_started_at = Some(now);
    lifecycle.last_run_id = Some(run_id);
    let lifecycle_val = serde_json::to_value(&lifecycle).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = $2, updated_at = now() WHERE id = $1",
    )
    .bind(strategy_id)
    .bind(lifecycle_val)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Some(run_id))
}

/// True when `run_id` is still the in-flight owner of `selection_lifecycle` (fencing).
pub async fn selection_run_owns_lock(
    pool: &PgPool,
    strategy_id: Uuid,
    run_id: Uuid,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<Value> =
        sqlx::query_scalar("SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let lifecycle: SelectionLifecycleState = serde_json::from_value(raw).unwrap_or_default();
    Ok(lifecycle.scan_in_progress && lifecycle.last_run_id == Some(run_id))
}

/// A scan lives only in the worker process. After a restart the database row is still
/// `running`, and the next process would otherwise wait out the stale window.
pub fn release_orphaned_scan(lifecycle: &mut SelectionLifecycleState) -> bool {
    if !lifecycle.scan_in_progress {
        return false;
    }
    lifecycle.scan_in_progress = false;
    lifecycle.scan_started_at = None;
    lifecycle.consecutive_failures = lifecycle.consecutive_failures.saturating_add(1);
    true
}

pub async fn recover_orphaned_selection_scans(pool: &PgPool) -> Result<u64, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT id, selection_lifecycle FROM gdsm_strategies
         WHERE deleted_at IS NULL
           AND COALESCE(selection_lifecycle->>'scan_in_progress', 'false') = 'true'
         FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut recovered = 0u64;
    for (id, raw) in rows {
        let mut lifecycle: SelectionLifecycleState =
            serde_json::from_value(raw).unwrap_or_default();
        let run_id = lifecycle.last_run_id;
        if !release_orphaned_scan(&mut lifecycle) {
            continue;
        }
        if let Some(run_id) = run_id {
            sqlx::query(
                "UPDATE gdsm_selection_runs
                 SET status = 'failed', finished_at = GREATEST(now(), started_at), error = $2
                 WHERE id = $1 AND status = 'running'",
            )
            .bind(run_id)
            .bind("worker restarted before the scan finished")
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        let value = serde_json::to_value(&lifecycle).map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE gdsm_strategies SET selection_lifecycle = $2, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        recovered += 1;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(recovered)
}

pub async fn finish_selection_scan(
    pool: &PgPool,
    strategy_id: Uuid,
    run_id: Uuid,
    status: &str,
    stats: Value,
    error: Option<String>,
    bump_failures: bool,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_selection_runs SET status = $2, finished_at = GREATEST(now(), started_at), stats = $3, error = $4
         WHERE id = $1 AND status = 'running'",
    )
    .bind(run_id)
    .bind(status)
    .bind(&stats)
    .bind(error.as_deref())
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let raw: Value = sqlx::query_scalar(
        "SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1 FOR UPDATE",
    )
    .bind(strategy_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut lifecycle: SelectionLifecycleState = serde_json::from_value(raw).unwrap_or_default();
    if lifecycle.last_run_id != Some(run_id) {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(());
    }
    lifecycle.scan_in_progress = false;
    lifecycle.scan_started_at = None;
    lifecycle.last_scan_at = Some(Utc::now());
    lifecycle.last_run_id = Some(run_id);
    if bump_failures {
        lifecycle.consecutive_failures = lifecycle.consecutive_failures.saturating_add(1);
    } else if status == "completed" {
        lifecycle.consecutive_failures = 0;
    }
    if let Some(milestone) = stats.get("admission_milestone") {
        if milestone
            .get("initial_three_complete")
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            lifecycle.initial_three_complete = true;
        }
        if let Some(n) = milestone.get("admitted").and_then(|v| v.as_u64()) {
            lifecycle.admitted_count = n.min(u32::MAX as u64) as u32;
        }
        if let Some(n) = milestone.get("first_leg_orders").and_then(|v| v.as_u64()) {
            lifecycle.first_leg_order_count = n.min(u32::MAX as u64) as u32;
        }
        if let Some(n) = milestone.get("fills").and_then(|v| v.as_u64()) {
            lifecycle.fill_market_count = n.min(u32::MAX as u64) as u32;
        }
        if let Some(n) = milestone
            .get("rejected_before_entry")
            .and_then(|v| v.as_u64())
        {
            lifecycle.rejected_before_entry = n.min(u32::MAX as u64) as u32;
        }
        if let Some(n) = milestone.get("removed").and_then(|v| v.as_u64()) {
            let added = n.min(u32::MAX as u64) as u32;
            lifecycle.removed_from_eligibility =
                lifecycle.removed_from_eligibility.saturating_add(added);
        }
    }
    let lifecycle_val = serde_json::to_value(&lifecycle).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = $2, updated_at = now() WHERE id = $1",
    )
    .bind(strategy_id)
    .bind(lifecycle_val)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn insert_selection_decision(
    pool: &PgPool,
    run_id: Uuid,
    strategy_id: Uuid,
    condition_id: &str,
    action: &str,
    tier: Option<&str>,
    score: Option<u32>,
    tape_quality: Option<&str>,
    reason_codes: &[String],
    detail: Value,
    idempotency_key: &str,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let codes = serde_json::to_value(reason_codes).map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO gdsm_selection_decisions (
            run_id, strategy_id, condition_id, action, tier, score, tape_quality, reason_codes, detail, idempotency_key
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
         ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(run_id)
    .bind(strategy_id)
    .bind(condition_id)
    .bind(action)
    .bind(tier)
    .bind(score.map(|s| rust_decimal::Decimal::from(s)))
    .bind(tape_quality)
    .bind(codes)
    .bind(detail)
    .bind(idempotency_key)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn refresh_universe_metadata_worker(
    pool: &PgPool,
    strategy_id: Uuid,
    run_id: Uuid,
    catalog: &[ListedMarket],
) -> Result<u32, String> {
    if !selection_run_owns_lock(pool, strategy_id, run_id).await? {
        return Ok(0);
    }
    let index: std::collections::BTreeMap<_, _> = catalog
        .iter()
        .map(|m| (m.condition_id.as_str(), m))
        .collect();
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, strategy_id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, strategy_id).await?;
    let mut updates = 0u32;
    for market in &mut persisted.universe {
        if let Some(fresh) = index.get(market.condition_id.as_str()) {
            let before = (market.end_ts, market.closed);
            super::selection::merge_listing_metadata(market, fresh);
            if (market.end_ts, market.closed) != before {
                updates += 1;
            }
        }
    }
    if updates > 0 {
        save_locked(&mut tx, owner, strategy_id, &persisted, &status).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(updates)
}

/// `seed`: the market's first trade-rate observation, made by selection from the day of
/// prints the candidate was judged on (`maker_quote::seed_market`). Kept only when the
/// engine has no observation of the market yet.
pub async fn add_market_worker(
    pool: &PgPool,
    id: Uuid,
    market: ListedMarket,
    seed: Option<super::maker_quote::MakerMarket>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    // A strategy the event path has already split is admitted on its hot row
    // alone. Hydrating and re-archiving the cold history here held the row
    // lock for a time that grew with the archive and stalled the event writer.
    let split = sqlx::query_scalar::<_, bool>(
        "SELECT engine_state ? 'history_version' FROM gdsm_strategies WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .unwrap_or(false);
    let (status, _, _, cfg, mut persisted) = lock_parts_for_step(&mut tx, id, split).await?;
    if status != "running" {
        return Err("strategy is not running".into());
    }
    if let Some(admissible) = super::event_runtime::event_admission(&market.condition_id) {
        if !admissible {
            return Err("gdsm technical admission capacity unavailable".into());
        }
        if has_orphan_obligation(&persisted) {
            return Err(
                "gdsm technical routing recovery required for outstanding obligations".into(),
            );
        }
    }
    let now = Utc::now().timestamp();
    screen_meta(
        &market.condition_id,
        &market.tags,
        market.neg_risk,
        market.closed,
        false,
        true,
        market.end_ts,
        &cfg,
        now,
    )?;
    if market.yes_token.is_empty()
        || market.no_token.is_empty()
        || market.yes_token == market.no_token
    {
        return Err("yes and no token ids are required".into());
    }
    if persisted
        .universe
        .iter()
        .any(|m| m.condition_id == market.condition_id)
    {
        return Err("market already added".into());
    }
    if persisted.universe.len() >= super::selection::technical_market_cap(&cfg) {
        return Err("technical market cap reached".into());
    }
    if let Some(seed) = seed {
        persisted
            .engine
            .maker_markets
            .entry(market.condition_id.clone())
            .or_insert(seed);
    }
    persisted.universe.push(market);
    save_locked_state(&mut tx, owner, id, &persisted, &status, split).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn remove_market_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    if !remove_market_locked(&mut persisted, condition_id)? {
        return Err("market not on this strategy".into());
    }
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Records a market the venue's metadata confirmed closed or resolved (2026-12-12): sets the
/// universe entry's `closed` flag and `engine.closed_markets`. Idempotent; never removes,
/// cancels or settles anything itself (the engine withdraws resting orders on its next step).
/// Returns true when the market was newly recorded.
pub async fn mark_market_closed_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
    now: i64,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    let Some(entry) = persisted
        .universe
        .iter_mut()
        .find(|m| m.condition_id == condition_id)
    else {
        return Err("market not on this strategy".into());
    };
    let flag_changed = !entry.closed;
    entry.closed = true;
    let newly = super::engine::mark_market_closed(&mut persisted.engine, condition_id, now);
    if !flag_changed && !newly {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(false);
    }
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(newly)
}

/// Records a venue-confirmed resolution for a market already confirmed closed (2026-12-12,
/// owner-approved valuation only). Idempotent: returns the recognition record only the first
/// time. Nothing is settled, redeemed or deleted, and the cash ledger is not touched; the next
/// engine step marks the held shares at redemption value.
pub async fn record_market_resolution_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
    winner: super::engine::Leg,
    source: &str,
    now: i64,
) -> Result<Option<super::resolution::MarketResolution>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    if !persisted.engine.closed_markets.contains_key(condition_id) {
        return Err("market is not confirmed closed".into());
    }
    if !super::resolution::record_resolution(
        &mut persisted.engine,
        condition_id,
        winner,
        source,
        now,
    ) {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(None);
    }
    let recorded = persisted.engine.resolved_markets.get(condition_id).cloned();
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(recorded)
}

/// Removes a confirmed-closed market from the universe (2026-12-12). Rechecked under the row
/// lock: the market must be flagged closed and have no position (shares, hold-first record or
/// unpaired row, dust included), no live order (a cancel in its delay or late-print grace is
/// live) and no queued replace. Inventory history, fills, merges and the journal are kept;
/// only the universe entry goes.
pub async fn remove_closed_market_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    let Some(entry) = persisted
        .universe
        .iter()
        .find(|m| m.condition_id == condition_id)
    else {
        return Err("market not on this strategy".into());
    };
    if !entry.closed || !persisted.engine.closed_markets.contains_key(condition_id) {
        return Err("market is not confirmed closed".into());
    }
    if let Some(blocker) = super::rotation::removal_blocker(&persisted.engine, condition_id) {
        return Err(format!("closed market not safe to remove: {blocker}"));
    }
    let safe = super::selection::check_universe_remove_safe(condition_id, &persisted.engine);
    if !safe.safe_to_remove {
        return Err(format!(
            "closed market not safe to remove: {}",
            safe.reason_codes.join(",")
        ));
    }
    persisted
        .universe
        .retain(|m| m.condition_id != condition_id);
    persisted.engine.rotation_draining.remove(condition_id);
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Removes an idle universe entry (2026-12-12, `gdsm::slots`). Rechecked under the row lock:
/// the strategy runs in automatic selection, the market is on it, holds nothing at all
/// (`slots::is_empty_entry`: no shares including dust, no hold-first or unpaired record, no live
/// order, no replace, not closed, not draining) and has been idle for the release grace measured
/// from `admitted_at` and its last activity. Inventory history, fills, merges and the journal
/// are kept; only the universe entry goes. A market already gone is an error and changes nothing.
pub async fn remove_idle_market_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
    admitted_at: Option<i64>,
    now: i64,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, cfg, mut persisted) = lock_parts(&mut tx, id).await?;
    if cfg.selection_mode != super::engine::SelectionMode::Automatic {
        return Err("selection mode is not automatic".into());
    }
    if !persisted
        .universe
        .iter()
        .any(|m| m.condition_id == condition_id)
    {
        return Err("market not on this strategy".into());
    }
    if !super::slots::idle_release_due(&persisted.engine, condition_id, admitted_at, now) {
        return Err("market is not an idle empty entry past its grace".into());
    }
    let safe = super::selection::check_universe_remove_safe(condition_id, &persisted.engine);
    if !safe.safe_to_remove {
        return Err(format!(
            "idle market not safe to remove: {}",
            safe.reason_codes.join(",")
        ));
    }
    persisted
        .universe
        .retain(|m| m.condition_id != condition_id);
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Market rotation state (F3) from `selection_lifecycle.rotation`.
pub async fn load_rotation_state(
    pool: &PgPool,
    strategy_id: Uuid,
) -> Result<super::rotation::RotationState, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Option<Value> =
        sqlx::query_scalar("SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1")
            .bind(strategy_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let lifecycle: SelectionLifecycleState = raw
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    Ok(lifecycle.rotation)
}

/// Writes `selection_lifecycle.rotation` only; every other lifecycle field is kept.
pub async fn save_rotation_state(
    pool: &PgPool,
    strategy_id: Uuid,
    rotation: &super::rotation::RotationState,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let raw: Value = sqlx::query_scalar(
        "SELECT selection_lifecycle FROM gdsm_strategies WHERE id = $1 FOR UPDATE",
    )
    .bind(strategy_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut lifecycle: SelectionLifecycleState = serde_json::from_value(raw).unwrap_or_default();
    lifecycle.rotation = rotation.clone();
    let value = serde_json::to_value(&lifecycle).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategies SET selection_lifecycle = $2, updated_at = now() WHERE id = $1",
    )
    .bind(strategy_id)
    .bind(value)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Starts (`Some(since)`) or stops (`None`) a rotation drain on one market of a running
/// strategy. Starting refuses a market with a position (F3 guard, rechecked under the lock).
pub async fn set_rotation_drain_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
    since: Option<i64>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    match since {
        Some(at) => {
            if status != "running" {
                return Err("strategy is not running".into());
            }
            if !persisted
                .universe
                .iter()
                .any(|m| m.condition_id == condition_id)
            {
                return Err("market not on this strategy".into());
            }
            if super::rotation::has_position(&persisted.engine, condition_id) {
                return Err("market has a position".into());
            }
            persisted
                .engine
                .rotation_draining
                .insert(condition_id.to_string(), at);
        }
        None => {
            persisted.engine.rotation_draining.remove(condition_id);
        }
    }
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Removes a drained market (F3). Under the lock: it must be draining and have no position,
/// no live order (an order in its cancel delay or late-print grace is live) and no queued
/// replace.
pub async fn remove_rotated_market_worker(
    pool: &PgPool,
    id: Uuid,
    condition_id: &str,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    let (status, _, _, _, mut persisted) = lock_parts(&mut tx, id).await?;
    if !persisted
        .engine
        .rotation_draining
        .contains_key(condition_id)
    {
        return Err("market is not draining".into());
    }
    if let Some(blocker) = super::rotation::removal_blocker(&persisted.engine, condition_id) {
        return Err(format!("market not removable: {blocker}"));
    }
    let before = persisted.universe.len();
    persisted
        .universe
        .retain(|m| m.condition_id != condition_id);
    if persisted.universe.len() == before {
        return Err("market not on this strategy".into());
    }
    persisted.engine.rotation_draining.remove(condition_id);
    save_locked(&mut tx, owner, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn get_selection_status(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<Value, String> {
    use super::selection::{
        estimate_next_scan_at, selection_surface_label, selection_surface_status,
    };

    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    // Only rotation and the selected markets are used by this polling endpoint.
    // Archived orders, fills and keys can be much larger than the response.
    let row: Option<(
        String,
        Value,
        sqlx::types::Json<Vec<ListedMarket>>,
        sqlx::types::Json<BTreeMap<String, i64>>,
        Value,
    )> = sqlx::query_as(
        "SELECT status, config, doc.state->'universe',
                COALESCE(doc.state #> '{engine,rotation_draining}', '{}'::jsonb),
                selection_lifecycle
         FROM gdsm_strategies
         CROSS JOIN LATERAL (SELECT gdsm_state_doc(id, engine_state) AS state OFFSET 0) doc
         WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((
        status,
        cfg_json,
        sqlx::types::Json(universe),
        sqlx::types::Json(draining),
        lifecycle_json,
    )) = row
    else {
        return Err("strategy not found".into());
    };
    let cfg: GdsmConfig = serde_json::from_value(cfg_json).map_err(|e| e.to_string())?;
    let lifecycle: SelectionLifecycleState =
        serde_json::from_value(lifecycle_json).unwrap_or_default();
    let surface = selection_surface_status(&status, cfg.selection_mode, universe.len(), &lifecycle);
    let next_scan = estimate_next_scan_at(
        lifecycle.last_scan_at,
        effective_scan_interval_secs(&cfg),
        lifecycle.scan_in_progress,
    );

    let last_run: Option<(
        Uuid,
        String,
        Option<chrono::DateTime<Utc>>,
        Value,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, status, finished_at, stats, error FROM gdsm_selection_runs
             WHERE strategy_id = $1 ORDER BY started_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    // `admitted` is all time: `auto_add` rows are never pruned (selection::retention) and have
    // their own partial index. Skipped / total rows are the last SELECTION_COUNTS_WINDOW_HOURS:
    // the detail is pruned after the retention window, and an all-time count was a sequential
    // scan of the whole journal on every status poll.
    let decision_counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT COUNT(*) FROM gdsm_selection_decisions
              WHERE strategy_id = $1 AND action = 'auto_add')::bigint,
            COUNT(*) FILTER (WHERE action LIKE 'auto_add%skipped%' OR action = 'auto_add_revalidate_skipped')::bigint,
            COUNT(*)::bigint
         FROM gdsm_selection_decisions
         WHERE strategy_id = $1 AND created_at >= now() - make_interval(hours => $2)",
    )
    .bind(id)
    .bind(SELECTION_COUNTS_WINDOW_HOURS)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let recent_decisions: Vec<(
        String,
        String,
        Option<String>,
        Option<Decimal>,
        Value,
        chrono::DateTime<Utc>,
    )> = sqlx::query_as(
        "SELECT condition_id, action, tier, score, detail, created_at
             FROM gdsm_selection_decisions WHERE strategy_id = $1
             ORDER BY created_at DESC LIMIT 30",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let recent_runs: Vec<(
        Uuid,
        String,
        chrono::DateTime<Utc>,
        Option<chrono::DateTime<Utc>>,
        Value,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, status, started_at, finished_at, stats, error
             FROM gdsm_selection_runs WHERE strategy_id = $1
             ORDER BY started_at DESC LIMIT 10",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    tx.commit().await.map_err(|e| e.to_string())?;

    let mode_str = match cfg.selection_mode {
        SelectionMode::Manual => "manual",
        SelectionMode::Assisted => "assisted",
        SelectionMode::Automatic => "automatic",
    };

    Ok(json!({
        "selection_mode": mode_str,
        "strategy_status": status,
        "surface_status": surface,
        "surface_label": selection_surface_label(surface),
        "active_markets": universe.len(),
        "market_rotation": {
            "enabled": cfg.market_rotation.enabled,
            "config": cfg.market_rotation,
            "universe": universe.iter().map(|m| json!({
                "condition_id": m.condition_id,
                "title": m.title,
                "draining_since": draining.get(&m.condition_id),
                "admitted_at": lifecycle.rotation.admitted_at.get(&m.condition_id),
                "evaluation": lifecycle.rotation.evaluations.get(&m.condition_id),
            })).collect::<Vec<_>>(),
            "draining": lifecycle.rotation.draining,
            "cooldown_until": lifecycle.rotation.cooldown_until,
            "history": lifecycle.rotation.history.iter().rev().take(50).collect::<Vec<_>>(),
        },
        "max_active_markets": cfg.max_concurrent_markets,
        "scan_interval_secs": effective_scan_interval_secs(&cfg),
        "configured_scan_interval_secs": cfg.selection_scan_interval_secs,
        "max_adds_per_scan": cfg.selection_auto_max_adds_per_scan,
        "minimum_auto_tier": "good",
        "auto_admission": {
            "minimum_tier": "good",
            "requires_tape_quality": "dual_confirmed",
            "requires_pair_economics": true,
            "excludes_hard_reject": true,
            "note": "Good or Excellent tier alone is not sufficient; tape must be dual_confirmed and pair economics must pass."
        },
        "lifecycle": lifecycle,
        "next_scan_at": next_scan,
        "last_scan_at": lifecycle.last_scan_at,
        "consecutive_scan_failures": lifecycle.consecutive_failures,
        "counts": {
            "admitted": decision_counts.0,
            "rejected_or_skipped": decision_counts.1,
            "decision_rows": decision_counts.2,
            "window_hours": SELECTION_COUNTS_WINDOW_HOURS,
        },
        "last_run": last_run.map(|(run_id, st, fin, stats, err)| json!({
            "id": run_id,
            "status": st,
            "finished_at": fin,
            "stats": stats,
            "error": err,
        })),
        "recent_runs": recent_runs.into_iter().map(|(run_id, st, started, fin, stats, err)| json!({
            "id": run_id,
            "status": st,
            "started_at": started,
            "finished_at": fin,
            "stats": stats,
            "error": err,
        })).collect::<Vec<_>>(),
        "recent_decisions": recent_decisions.into_iter().map(|(cid, action, tier, score, detail, at)| json!({
            "condition_id": cid,
            "action": action,
            "tier": tier,
            "score": score,
            "detail": detail,
            "at": at,
        })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod creation_defaults_tests {
    use super::{config_for, effective_scan_interval_secs};
    use crate::gdsm::engine::{paper_10k, paper_strategy_defaults, SelectionMode};
    use rust_decimal::Decimal;

    #[test]
    fn a_create_without_config_gets_the_live_paper_defaults() {
        let cfg = config_for(Decimal::from(10_000), None);
        assert_eq!(cfg, paper_strategy_defaults());
        assert_eq!(cfg.selection_mode, SelectionMode::Automatic);
        // Another bankroll gets the profile at that bankroll, not the $10,000 numbers.
        let small = config_for(Decimal::from(2_000), None);
        assert_eq!(small.max_deployed_usd, Decimal::from(1_400));
        assert_eq!(
            small,
            crate::gdsm::profiles::adaptive_maker_inventory_config(Decimal::from(2_000))
        );
        assert_eq!(small.max_clip_usd, Decimal::from(10));
        assert_eq!(small.max_unpaired_total_usd, Decimal::from(420));
    }

    #[test]
    fn a_create_with_config_is_taken_as_written() {
        let supplied = paper_10k();
        assert_eq!(
            config_for(Decimal::from(10_000), Some(supplied.clone())),
            supplied
        );
    }

    #[test]
    fn the_worker_never_scans_more_often_than_the_floor_even_for_old_rows() {
        let mut cfg = paper_strategy_defaults();
        cfg.selection_scan_interval_secs = 30;
        assert_eq!(effective_scan_interval_secs(&cfg), 60);
        cfg.selection_scan_interval_secs = 300;
        assert_eq!(effective_scan_interval_secs(&cfg), 300);
    }
}

#[cfg(test)]
mod paper_status_tests {
    use super::{
        paper_start_transition, paper_stop_transition, release_orphaned_scan,
        SelectionLifecycleState,
    };

    #[test]
    fn a_restart_releases_an_orphaned_scan_without_moving_the_scan_clock() {
        let last = chrono::Utc::now();
        let mut lifecycle = SelectionLifecycleState {
            scan_in_progress: true,
            scan_started_at: Some(last),
            last_scan_at: Some(last),
            last_run_id: None,
            consecutive_failures: 1,
            ..SelectionLifecycleState::default()
        };
        assert!(release_orphaned_scan(&mut lifecycle));
        assert!(!lifecycle.scan_in_progress);
        assert!(lifecycle.scan_started_at.is_none());
        assert_eq!(lifecycle.last_scan_at, Some(last));
        assert_eq!(lifecycle.consecutive_failures, 2);
        assert!(!release_orphaned_scan(&mut lifecycle));
    }
    use crate::gdsm::SelectionMode;

    #[test]
    fn start_is_idempotent_when_running() {
        assert_eq!(
            paper_start_transition("running", 1, SelectionMode::Manual).unwrap(),
            None
        );
    }

    #[test]
    fn start_requires_universe_in_manual_mode() {
        assert!(paper_start_transition("stopped", 0, SelectionMode::Manual).is_err());
        assert_eq!(
            paper_start_transition("stopped", 2, SelectionMode::Manual).unwrap(),
            Some("running")
        );
    }

    #[test]
    fn start_allows_empty_universe_in_automatic_mode() {
        assert_eq!(
            paper_start_transition("stopped", 0, SelectionMode::Automatic).unwrap(),
            Some("running")
        );
    }

    #[test]
    fn stop_is_idempotent_when_stopped_or_draft() {
        assert_eq!(paper_stop_transition("stopped"), None);
        assert_eq!(paper_stop_transition("draft"), None);
    }

    #[test]
    fn stop_from_running_sets_stopped() {
        assert_eq!(paper_stop_transition("running"), Some("stopped"));
        assert_eq!(paper_stop_transition("halted"), Some("stopped"));
    }
}

#[cfg(test)]
mod delete_tests {
    use rust_decimal::Decimal;

    use super::shutdown_paper_engine_for_delete;
    use crate::gdsm::engine::{EngineState, Inventory, Leg, OrderStatus, RestingOrder};

    #[test]
    fn shutdown_releases_reserved_and_cancels_live_orders() {
        let mut state = EngineState::new(Decimal::from(10_000));
        state.orders.push(RestingOrder {
            id: "o1".into(),
            condition_id: "c1".into(),
            leg: Leg::Yes,
            side: crate::gdsm::OrderSide::Buy,
            limit: Decimal::new(10, 2),
            original_shares: Decimal::ONE,
            filled_shares: Decimal::ZERO,
            reserved_usd: Decimal::ONE,
            status: OrderStatus::Open,
            placed_ts: 0,
            cancel_effective_ts: None,
            queue_ahead: None,
            queue_estimated: false,
            ..Default::default()
        });
        state.capital.reserved = Decimal::ONE;
        state.capital.available = Decimal::from(9_999);
        state
            .pending_replaces
            .push(crate::gdsm::engine::PendingReplace {
                condition_id: "c1".into(),
                leg: Leg::Yes,
                limit: Decimal::new(11, 2),
                queued_ts: 1,
                target_shares: Some(Decimal::ONE),
                replaces_order_id: Some("o1".into()),
            });
        shutdown_paper_engine_for_delete(&mut state);
        assert_eq!(state.capital.reserved, Decimal::ZERO);
        assert_eq!(state.capital.available, Decimal::from(10_000));
        assert!(state
            .orders
            .iter()
            .all(|o| o.status == OrderStatus::Cancelled));
        assert!(state.pending_replaces.is_empty());
        assert!(state.reprice_trackers.is_empty());
        assert!(state.capital.identity_ok());
    }

    #[test]
    fn shutdown_preserves_invested_and_inventory() {
        let mut state = EngineState::new(Decimal::from(10_000));
        state.capital.invested = Decimal::from(5);
        state.capital.available = Decimal::from(9_995);
        state
            .markets
            .insert("c1".into(), Inventory::new("c1", "eg", "t"));
        state.markets.get_mut("c1").unwrap().yes_shares = Decimal::from(10);
        shutdown_paper_engine_for_delete(&mut state);
        assert_eq!(state.capital.invested, Decimal::from(5));
        assert_eq!(
            state.markets.get("c1").unwrap().yes_shares,
            Decimal::from(10)
        );
    }
}

#[cfg(test)]
#[path = "state_persistence_db_tests.rs"]
mod persistence_db_tests;
