//! Persistence for GDSM. The engine JSON is the accounting source of truth.
//! Capital columns are a projection of that state. Copy-strategy ledgers are not touched.

use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;

use super::engine::{
    paper_10k, release_orders, replay, screen_meta, step, EngineState, GdsmConfig, MarketSnap,
    QuoteMode, SimMode, StepInput, StepReport,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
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
pub struct Persisted {
    pub engine: EngineState,
    pub universe: Vec<ListedMarket>,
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
    let custom = override_cfg.is_some();
    let mut cfg = override_cfg.unwrap_or_else(paper_10k);
    if !custom && bankroll != dec_10000() {
        let reserve = bankroll * cfg.reserve_ratio;
        cfg.max_deployed_usd = bankroll - reserve;
    }
    cfg
}

fn dec_10000() -> Decimal {
    Decimal::from(10_000)
}

pub async fn create_strategy(pool: &PgPool, user_id: Uuid, body: CreateGdsm) -> Result<Uuid, String> {
    if body.name.trim().is_empty() {
        return Err("name is required".into());
    }
    if body.bankroll_usd <= Decimal::ZERO {
        return Err("bankroll must be positive".into());
    }
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let account: Option<(String,)> = sqlx::query_as(
        "SELECT account_type FROM trading_accounts WHERE id = $1 AND user_id = $2",
    )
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
    let cfg = config_for(body.bankroll_usd, body.config);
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
    Ok(id)
}

pub async fn list_admin(pool: &PgPool) -> Result<Vec<StrategyRow>, String> {
    let mut tx = begin_as(pool, None, "admin").await.map_err(|e| e.to_string())?;
    let rows = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, engine_state
         FROM gdsm_strategies ORDER BY created_at DESC",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

pub async fn list_strategies(pool: &PgPool, user_id: Uuid) -> Result<Vec<StrategyRow>, String> {
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let rows = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, engine_state
         FROM gdsm_strategies WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(rows)
}

pub async fn get_strategy(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let row: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, engine_state
         FROM gdsm_strategies WHERE id = $1 AND user_id = $2",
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
    Ok(json!({ "strategy": row, "journal": journal }))
}

pub async fn patch_strategy(pool: &PgPool, user_id: Uuid, id: Uuid, body: PatchGdsm) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM gdsm_strategies WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if status.is_none() {
        return Err("strategy not found".into());
    }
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
    if let Some(cfg) = body.config {
        let cfg_json = serde_json::to_value(&cfg).map_err(|e| e.to_string())?;
        sqlx::query("UPDATE gdsm_strategies SET config = $3, updated_at = now() WHERE id = $1 AND user_id = $2")
            .bind(id).bind(user_id).bind(cfg_json)
            .execute(&mut *tx).await.map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn set_status(pool: &PgPool, user_id: Uuid, id: Uuid, running: bool) -> Result<String, String> {
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let row: Option<(String, Value)> = sqlx::query_as(
        "SELECT status, engine_state FROM gdsm_strategies WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((_, state_json)) = row else {
        return Err("strategy not found".into());
    };
    let mut persisted: Persisted = serde_json::from_value(state_json).map_err(|e| e.to_string())?;
    let next = if running { "running" } else { "stopped" };
    if !running {
        release_orders(&mut persisted.engine);
    }
    save_locked(&mut tx, user_id, id, &persisted, next).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(next.into())
}

pub async fn add_market(pool: &PgPool, user_id: Uuid, id: Uuid, market: ListedMarket) -> Result<(), String> {
    let cfg = load_config(pool, user_id, id).await?;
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
    if market.yes_token.is_empty() || market.no_token.is_empty() || market.yes_token == market.no_token {
        return Err("yes and no token ids are required".into());
    }
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let mut persisted = lock_state(&mut tx, user_id, id).await?;
    if persisted.universe.iter().any(|m| m.condition_id == market.condition_id) {
        return Err("market already added".into());
    }
    persisted.universe.push(market);
    let status = current_status(&mut tx, id).await?;
    save_locked(&mut tx, user_id, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn remove_market(pool: &PgPool, user_id: Uuid, id: Uuid, condition_id: &str) -> Result<(), String> {
    let mut tx = begin_as(pool, Some(user_id), "user").await.map_err(|e| e.to_string())?;
    let mut persisted = lock_state(&mut tx, user_id, id).await?;
    let before = persisted.universe.len();
    persisted.universe.retain(|m| m.condition_id != condition_id);
    if persisted.universe.len() == before {
        return Err("market not on this strategy".into());
    }
    release_orders(&mut persisted.engine);
    let status = current_status(&mut tx, id).await?;
    save_locked(&mut tx, user_id, id, &persisted, &status).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn apply_snaps(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
    snaps: &[MarketSnap],
    now: i64,
) -> Result<StepReport, String> {
    let mut tx = begin_as(pool, user_id, role).await.map_err(|e| e.to_string())?;
    let owner = lock_owner(&mut tx, id).await?;
    if user_id.is_some_and(|u| u != owner) {
        return Err("strategy not found".into());
    }
    let (status, quote_mode, sim_mode, cfg, mut persisted) = lock_parts(&mut tx, id).await?;
    if status != "running" {
        return Err("strategy is not running".into());
    }
    let report = step(
        &mut persisted.engine,
        StepInput {
            now,
            mode: quote_mode,
            sim: sim_mode,
            config: &cfg,
            snaps,
        },
    );
    for fill in &report.new_fills {
        let key = format!("{id}:{}", fill.id);
        insert_journal(&mut tx, owner, id, "fill", &key, json!(fill)).await?;
    }
    for merge in &report.new_merges {
        let key = format!("{id}:{}", merge.id);
        insert_journal(&mut tx, owner, id, "merge", &key, json!(merge)).await?;
    }
    if !report.notes.is_empty() || !report.placed.is_empty() || !report.cancelled.is_empty() {
        let key = format!("step:{id}:{now}:{}", persisted.engine.seq);
        insert_journal(
            &mut tx,
            owner,
            id,
            "step",
            &key,
            json!({
                "regime": report.regime,
                "placed": report.placed,
                "cancelled": report.cancelled,
                "notes": report.notes,
            }),
        )
        .await?;
    }
    save_locked(&mut tx, owner, id, &persisted, "running").await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(report)
}

pub async fn compare_modes(cfg: &GdsmConfig, bankroll: Decimal, frames: &[Vec<MarketSnap>]) -> Value {
    let start = frames.first().and_then(|f| f.first()).map(|s| s.book_ts).unwrap_or(0);
    let mut rows = vec![];
    for mode in [QuoteMode::Simultaneous, QuoteMode::Sequential, QuoteMode::Hybrid] {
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

async fn load_row(pool: &PgPool, user_id: Option<Uuid>, role: &str, id: Uuid) -> Result<StrategyRow, String> {
    let mut tx = begin_as(pool, user_id, role).await.map_err(|e| e.to_string())?;
    let row: Option<StrategyRow> = sqlx::query_as(
        "SELECT id, user_id, trading_account_id, name, profile, status, quote_mode, sim_mode, config,
                bankroll_usd, available_cash_usd, reserved_cash_usd, invested_capital_usd,
                realized_pnl_usd, peak_equity_usd, max_drawdown_usd, engine_state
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

async fn lock_owner(tx: &mut crate::db::Tx<'_>, id: Uuid) -> Result<Uuid, String> {
    sqlx::query_scalar("SELECT user_id FROM gdsm_strategies WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "strategy not found".into())
}

async fn lock_state(tx: &mut crate::db::Tx<'_>, user_id: Uuid, id: Uuid) -> Result<Persisted, String> {
    let raw: Option<Value> = sqlx::query_scalar(
        "SELECT engine_state FROM gdsm_strategies WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(raw) = raw else {
        return Err("strategy not found".into());
    };
    serde_json::from_value(raw).map_err(|e| e.to_string())
}

async fn lock_parts(
    tx: &mut crate::db::Tx<'_>,
    id: Uuid,
) -> Result<(String, QuoteMode, SimMode, GdsmConfig, Persisted), String> {
    let row: Option<(String, String, String, Value, Value)> = sqlx::query_as(
        "SELECT status, quote_mode, sim_mode, config, engine_state
         FROM gdsm_strategies WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((status, quote, sim, cfg, state)) = row else {
        return Err("strategy not found".into());
    };
    Ok((
        status,
        parse_mode(&quote)?,
        parse_sim(&sim)?,
        serde_json::from_value(cfg).map_err(|e| e.to_string())?,
        serde_json::from_value(state).map_err(|e| e.to_string())?,
    ))
}

async fn current_status(tx: &mut crate::db::Tx<'_>, id: Uuid) -> Result<String, String> {
    sqlx::query_scalar("SELECT status FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| e.to_string())
}

async fn save_locked(
    tx: &mut crate::db::Tx<'_>,
    user_id: Uuid,
    id: Uuid,
    persisted: &Persisted,
    status: &str,
) -> Result<(), String> {
    let cap = &persisted.engine.capital;
    let state = serde_json::to_value(persisted).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE gdsm_strategies SET
            status = $3,
            available_cash_usd = $4,
            reserved_cash_usd = $5,
            invested_capital_usd = $6,
            realized_pnl_usd = $7,
            peak_equity_usd = $8,
            max_drawdown_usd = $9,
            engine_state = $10,
            updated_at = now()
         WHERE id = $1 AND user_id = $2",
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
    .bind(state)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn insert_journal(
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
        QuoteMode::Simultaneous => "simultaneous",
        QuoteMode::Asymmetric => "asymmetric",
        QuoteMode::Sequential => "sequential",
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
        "simultaneous" => Ok(QuoteMode::Simultaneous),
        "asymmetric" => Ok(QuoteMode::Asymmetric),
        "sequential" => Ok(QuoteMode::Sequential),
        "hybrid" => Ok(QuoteMode::Hybrid),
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
    "SELECT id FROM gdsm_strategies WHERE status = 'running' ORDER BY updated_at"
}
