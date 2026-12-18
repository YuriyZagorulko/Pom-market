//! Account-level trading control for GDSM paper strategies.
//!
//! The account row (`trading_accounts.trading_control_state`) is the single source of the
//! trading mode: RUN (`normal`), SOFT CLOSE (`soft_close`), EMERGENCY STOP (`kill_switch`)
//! and HARD CLOSE (`hard_close_*`). Every GDSM step reads it in the same transaction that
//! saves the step, holding a share lock on the account row, so a mode change committed by
//! the API is applied by every later tick. A strategy-level start or restart cannot bypass
//! it, and nothing about it is stored in the engine state.

use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::begin_as;
use crate::trading_control::TradingControlState;

use super::engine::{enforce_control_without_books, AccountControl, EngineState, GdsmConfig};
use super::reconcile::{reconcile, ReconcileReport};
use super::store::{insert_journal, persisted_from_json, save_locked};

/// Account state as seen by one GDSM transaction.
#[derive(Clone, Debug, Serialize)]
pub struct AccountContext {
    pub account_id: Uuid,
    pub user_id: Uuid,
    pub account_type: String,
    pub state: String,
    pub global_kill: bool,
    pub reconciliation_status: Option<String>,
}

impl AccountContext {
    pub fn reconciliation_failed(&self) -> bool {
        self.reconciliation_status.as_deref() == Some("failed")
    }
}

/// The control a GDSM step runs under. Unknown states fail closed (EMERGENCY).
pub fn effective_control(
    state: &str,
    global_kill: bool,
    reconciliation_failed: bool,
    cfg: &GdsmConfig,
) -> AccountControl {
    if global_kill {
        return AccountControl::Emergency;
    }
    match TradingControlState::parse(state) {
        None | Some(TradingControlState::KillSwitch) => AccountControl::Emergency,
        Some(TradingControlState::HardCloseInProgress) => AccountControl::Liquidating,
        Some(TradingControlState::Normal) => {
            if reconciliation_failed {
                AccountControl::ReduceOnly {
                    complete_second_leg: false,
                }
            } else {
                AccountControl::Run
            }
        }
        Some(TradingControlState::SoftClose) => AccountControl::ReduceOnly {
            complete_second_leg: cfg.soft_close_complete_second_leg && !reconciliation_failed,
        },
        Some(TradingControlState::HardCloseCompleted | TradingControlState::HardClosePartial) => {
            AccountControl::ReduceOnly {
                complete_second_leg: false,
            }
        }
    }
}

/// Safety invariants checked before every step. The full fill-history reconciliation runs
/// at worker startup, on demand and before RUN is resumed (`reconcile_account`).
pub const PRETRADE_CHECKS: &[&str] = &[
    "cash_identity",
    "reserved_matches_orders",
    "no_negative_inventory",
    "no_duplicate_live_orders",
];

pub fn pretrade_failures(state: &EngineState, _control: AccountControl, _now: i64) -> Vec<String> {
    super::reconcile::live_checks(state)
        .into_iter()
        .filter(|c| !c.passed)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect()
}

pub(crate) async fn global_kill(tx: &mut crate::db::Tx<'_>) -> Result<bool, String> {
    sqlx::query_scalar::<_, Option<bool>>(
        "SELECT (value->>'enabled')::boolean FROM system_settings WHERE key = 'global_kill_switch'",
    )
    .fetch_optional(&mut **tx)
    .await
    .map(|v| v.flatten().unwrap_or(false))
    .map_err(|e| e.to_string())
}

/// Lock (share) the account that owns `strategy_id`. Call this before locking the strategy
/// row so every path takes the account lock first.
pub(crate) async fn lock_account_for_strategy(
    tx: &mut crate::db::Tx<'_>,
    strategy_id: Uuid,
) -> Result<AccountContext, String> {
    let row: Option<(Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT a.id, a.user_id, a.account_type, a.trading_control_state, r.reconciliation_status
         FROM gdsm_strategies g
         JOIN trading_accounts a ON a.id = g.trading_account_id
         LEFT JOIN account_trading_runtime r ON r.trading_account_id = a.id
         WHERE g.id = $1
         FOR SHARE OF a",
    )
    .bind(strategy_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((account_id, user_id, account_type, state, reconciliation_status)) = row else {
        return Err("strategy not found".into());
    };
    Ok(AccountContext {
        account_id,
        user_id,
        account_type,
        state,
        global_kill: global_kill(tx).await?,
        reconciliation_status,
    })
}

pub(crate) async fn lock_account(
    tx: &mut crate::db::Tx<'_>,
    account_id: Uuid,
    user_id: Option<Uuid>,
) -> Result<AccountContext, String> {
    let row: Option<(Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT a.id, a.user_id, a.account_type, a.trading_control_state, r.reconciliation_status
         FROM trading_accounts a
         LEFT JOIN account_trading_runtime r ON r.trading_account_id = a.id
         WHERE a.id = $1 AND ($2::uuid IS NULL OR a.user_id = $2)
         FOR SHARE OF a",
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((account_id, user_id, account_type, state, reconciliation_status)) = row else {
        return Err("account not found".into());
    };
    Ok(AccountContext {
        account_id,
        user_id,
        account_type,
        state,
        global_kill: global_kill(tx).await?,
        reconciliation_status,
    })
}

fn instance_label() -> (String, String) {
    match crate::worker_lease::identity() {
        Some(who) => (who.instance_id.clone(), who.version.clone()),
        None => ("api".into(), env!("CARGO_PKG_VERSION").into()),
    }
}

/// Record that this process applied `control` to the account (heartbeat for the UI and the
/// safe-deployment check "the worker no longer places orders").
pub(crate) async fn record_observation(
    tx: &mut crate::db::Tx<'_>,
    ctx: &AccountContext,
    control: AccountControl,
) -> Result<(), String> {
    let Some(who) = crate::worker_lease::identity() else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO account_trading_runtime
            (trading_account_id, user_id, observed_state, observed_control, observed_at, worker_instance, worker_version, updated_at)
         VALUES ($1, $2, $3, $4, now(), $5, $6, now())
         ON CONFLICT (trading_account_id) DO UPDATE SET
            observed_state = EXCLUDED.observed_state,
            observed_control = EXCLUDED.observed_control,
            observed_at = now(),
            worker_instance = EXCLUDED.worker_instance,
            worker_version = EXCLUDED.worker_version,
            updated_at = now()",
    )
    .bind(ctx.account_id)
    .bind(ctx.user_id)
    .bind(&ctx.state)
    .bind(control.label())
    .bind(&who.instance_id)
    .bind(&who.version)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// A pre-trade check failed: block new trading on the account until a full reconciliation
/// passes again.
pub(crate) async fn mark_reconciliation_failed(
    tx: &mut crate::db::Tx<'_>,
    ctx: &AccountContext,
    strategy_id: Uuid,
    failures: &[String],
) -> Result<(), String> {
    let (instance, _) = instance_label();
    sqlx::query(
        "INSERT INTO account_trading_runtime
            (trading_account_id, user_id, reconciliation_status, reconciled_at, reconciled_by_instance, reconciliation, updated_at)
         VALUES ($1, $2, 'failed', now(), $3, $4, now())
         ON CONFLICT (trading_account_id) DO UPDATE SET
            reconciliation_status = 'failed',
            reconciled_at = now(),
            reconciled_by_instance = EXCLUDED.reconciled_by_instance,
            reconciliation = EXCLUDED.reconciliation,
            updated_at = now()",
    )
    .bind(ctx.account_id)
    .bind(ctx.user_id)
    .bind(instance)
    .bind(json!({
        "source": "pretrade",
        "strategy_id": strategy_id,
        "failures": failures,
    }))
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyReconciliation {
    pub strategy_id: Uuid,
    pub name: String,
    pub status: String,
    pub control: String,
    pub report: ReconcileReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountReconciliation {
    pub account_id: Uuid,
    pub ok: bool,
    pub at: chrono::DateTime<Utc>,
    pub instance: String,
    pub trading_control_state: String,
    pub live_orders: usize,
    pub live_buy_orders: usize,
    pub pending_cancels: usize,
    pub forbidden_buy_orders: usize,
    pub copy_open_buy_orders: i64,
    pub copy_open_orders: i64,
    pub strategies: Vec<StrategyReconciliation>,
    pub failures: Vec<String>,
}

/// Full reconciliation of every GDSM strategy and the copy-trading orders on one account.
/// Persists the result on `account_trading_runtime`.
pub async fn reconcile_account(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    account_id: Uuid,
) -> Result<AccountReconciliation, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|e| e.to_string())?;
    let ctx = lock_account(&mut tx, account_id, user_id).await?;
    let now = Utc::now();
    // The rows are locked before their state is read: a statement that waits for a row
    // lock would compose the new row with the per-market rows of its older snapshot.
    sqlx::query(
        "SELECT 1 FROM gdsm_strategies WHERE trading_account_id = $1 AND deleted_at IS NULL
         ORDER BY id FOR SHARE",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let rows: Vec<(Uuid, String, String, Value, Value)> = sqlx::query_as(
        "SELECT id, name, status, config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies
         WHERE trading_account_id = $1 AND deleted_at IS NULL
         ORDER BY id FOR SHARE",
    )
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut strategies = Vec::new();
    let mut failures = Vec::new();
    let (mut live, mut live_buy, mut pending, mut forbidden) = (0, 0, 0, 0);
    for (id, name, status, cfg, state) in rows {
        let cfg: GdsmConfig = serde_json::from_value(cfg).map_err(|e| e.to_string())?;
        let persisted = match persisted_from_json(state) {
            Ok(p) => p,
            Err(err) => {
                failures.push(format!("{name}: engine state unreadable: {err}"));
                continue;
            }
        };
        let control = effective_control(&ctx.state, ctx.global_kill, false, &cfg);
        let report = reconcile(&persisted.engine, control, now.timestamp());
        for c in report.checks.iter().filter(|c| !c.passed) {
            failures.push(format!("{name}: {}: {}", c.name, c.detail));
        }
        live += report.live_orders;
        live_buy += report.live_buy_orders;
        pending += report.pending_cancels;
        forbidden += report.forbidden_buy_orders;
        strategies.push(StrategyReconciliation {
            strategy_id: id,
            name,
            status,
            control: control.label().into(),
            report,
        });
    }
    let copy_open: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE side = 'buy'), COUNT(*)
         FROM orders
         WHERE trading_account_id = $1
           AND status IN ('pending', 'submitting', 'submitted', 'partially_filled', 'unknown')",
    )
    .bind(account_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let blocks_buy = TradingControlState::parse(&ctx.state)
        .map(|s| s.blocks_buy())
        .unwrap_or(true)
        || ctx.global_kill;
    if blocks_buy && copy_open.0 > 0 {
        failures.push(format!(
            "copy trading: {} buy orders still open while the account blocks buys",
            copy_open.0
        ));
    }
    let ok = failures.is_empty();
    let (instance, _) = instance_label();
    let result = AccountReconciliation {
        account_id,
        ok,
        at: now,
        instance: instance.clone(),
        trading_control_state: ctx.state.clone(),
        live_orders: live,
        live_buy_orders: live_buy,
        pending_cancels: pending,
        forbidden_buy_orders: forbidden,
        copy_open_buy_orders: copy_open.0,
        copy_open_orders: copy_open.1,
        strategies,
        failures,
    };
    sqlx::query(
        "INSERT INTO account_trading_runtime
            (trading_account_id, user_id, live_orders, live_buy_orders, pending_cancels,
             reconciliation_status, reconciled_at, reconciled_by_instance, reconciliation, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, now(), $7, $8, now())
         ON CONFLICT (trading_account_id) DO UPDATE SET
            live_orders = EXCLUDED.live_orders,
            live_buy_orders = EXCLUDED.live_buy_orders,
            pending_cancels = EXCLUDED.pending_cancels,
            reconciliation_status = EXCLUDED.reconciliation_status,
            reconciled_at = now(),
            reconciled_by_instance = EXCLUDED.reconciled_by_instance,
            reconciliation = EXCLUDED.reconciliation,
            updated_at = now()",
    )
    .bind(account_id)
    .bind(ctx.user_id)
    .bind(live as i32)
    .bind(live_buy as i32)
    .bind(pending as i32)
    .bind(if ok { "ok" } else { "failed" })
    .bind(instance)
    .bind(serde_json::to_value(&result).map_err(|e| e.to_string())?)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(result)
}

/// Apply the account's current mode to every GDSM strategy right away (called by the API
/// after a mode change): the cancels the mode requires are requested now, not on the next
/// worker tick. Cancels stay pending for `cancel_delay_secs` and resting orders can still
/// fill meanwhile; the worker makes them effective.
pub async fn apply_account_control_now(
    pool: &PgPool,
    user_id: Uuid,
    account_id: Uuid,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, Some(user_id), "user")
        .await
        .map_err(|e| e.to_string())?;
    let ctx = lock_account(&mut tx, account_id, Some(user_id)).await?;
    super::store::lock_account_strategies(&mut tx, account_id, user_id).await?;
    let rows: Vec<(Uuid, String, Value, Value)> = sqlx::query_as(
        "SELECT id, status, config, gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) AS engine_state FROM gdsm_strategies
         WHERE trading_account_id = $1 AND user_id = $2 AND deleted_at IS NULL
         ORDER BY id FOR UPDATE",
    )
    .bind(account_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let now = Utc::now().timestamp();
    let mut touched = Vec::new();
    let mut cancels = 0usize;
    for (id, status, cfg, state) in rows {
        let cfg: GdsmConfig = serde_json::from_value(cfg).map_err(|e| e.to_string())?;
        let mut persisted = persisted_from_json(state)?;
        let control = effective_control(
            &ctx.state,
            ctx.global_kill,
            ctx.reconciliation_failed(),
            &cfg,
        );
        if control == AccountControl::Run {
            continue;
        }
        let report = enforce_control_without_books(&mut persisted.engine, &cfg, now, control);
        if report.cancelled.is_empty() && report.order_events.is_empty() {
            continue;
        }
        cancels += report.cancelled.len();
        let key = format!("control:{id}:{now}:{}", persisted.engine.seq);
        insert_journal(
            &mut tx,
            user_id,
            id,
            "step",
            &key,
            json!({
                "regime": persisted.engine.regime,
                "placed": [],
                "cancelled": report.cancelled,
                "notes": [format!("account control {} applied by operator", control.label())],
            }),
        )
        .await?;
        save_locked(&mut tx, user_id, id, &persisted, &status).await?;
        touched.push(id);
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(json!({
        "trading_control_state": ctx.state,
        "gdsm_strategies_updated": touched,
        "gdsm_cancels_requested": cancels,
    }))
}

/// Worker heartbeat per account: record the control this worker enforces on every account,
/// including accounts with no running GDSM strategy (`apply_snaps` records it for those
/// that have one). The safe-deployment check compares it with the persisted mode.
pub async fn observe_all_accounts(pool: &PgPool) -> Result<usize, String> {
    if crate::worker_lease::identity().is_none() || !crate::worker_lease::held() {
        return Ok(0);
    }
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let rows: Vec<(Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT a.id, a.user_id, a.account_type, a.trading_control_state, r.reconciliation_status
         FROM trading_accounts a
         LEFT JOIN account_trading_runtime r ON r.trading_account_id = a.id",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let kill = global_kill(&mut tx).await?;
    // The label only depends on the account mode here (second-leg completion is a
    // per-strategy option and does not change the label).
    let cfg = super::engine::paper_10k();
    let n = rows.len();
    for (account_id, user_id, account_type, state, reconciliation_status) in rows {
        let ctx = AccountContext {
            account_id,
            user_id,
            account_type,
            state,
            global_kill: kill,
            reconciliation_status,
        };
        let control = effective_control(&ctx.state, kill, ctx.reconciliation_failed(), &cfg);
        record_observation(&mut tx, &ctx, control).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(n)
}

/// Worker startup: reconcile every account before any trading loop runs. A failing account
/// stays blocked for buys (`reconciliation_status = failed`) until a later reconciliation
/// passes. Never sells, never changes the account's mode.
pub async fn startup_reconcile_all(pool: &PgPool) -> Result<Value, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM trading_accounts ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    startup_reconcile_accounts(pool, &ids).await
}

/// Reconcile the given accounts at worker startup. An account whose reconciliation errors
/// is marked failed; the call errors only if that cannot be recorded.
pub async fn startup_reconcile_accounts(pool: &PgPool, ids: &[Uuid]) -> Result<Value, String> {
    let mut ok = 0;
    let mut failed = Vec::new();
    for &id in ids {
        match reconcile_account(pool, None, "worker", id).await {
            Ok(r) if r.ok => ok += 1,
            Ok(r) => failed.push(json!({ "account_id": id, "failures": r.failures })),
            Err(e) => {
                // The account could not be reconciled at all. It must not keep an earlier
                // `ok`: mark it failed so buys stay blocked. If even that write fails, the
                // whole startup reconciliation fails and the worker does not trade.
                mark_unreconciled(pool, id, &e).await?;
                failed.push(json!({ "account_id": id, "error": e }));
            }
        }
    }
    Ok(json!({ "accounts_ok": ok, "accounts_failed": failed }))
}

/// Record that an account could not be reconciled (`reconciliation_status = failed`).
async fn mark_unreconciled(pool: &PgPool, account_id: Uuid, error: &str) -> Result<(), String> {
    let (instance, _) = instance_label();
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO account_trading_runtime
            (trading_account_id, user_id, reconciliation_status, reconciled_at, reconciled_by_instance, reconciliation, updated_at)
         SELECT a.id, a.user_id, 'failed', now(), $2, $3, now() FROM trading_accounts a WHERE a.id = $1
         ON CONFLICT (trading_account_id) DO UPDATE SET
            reconciliation_status = 'failed',
            reconciled_at = now(),
            reconciled_by_instance = EXCLUDED.reconciled_by_instance,
            reconciliation = EXCLUDED.reconciliation,
            updated_at = now()",
    )
    .bind(account_id)
    .bind(instance)
    .bind(json!({ "source": "startup", "error": error, "failures": [format!("reconciliation error: {error}")] }))
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::paper_10k;

    #[test]
    fn modes_map_to_engine_controls() {
        let cfg = paper_10k();
        assert_eq!(
            effective_control("normal", false, false, &cfg),
            AccountControl::Run
        );
        assert_eq!(
            effective_control("soft_close", false, false, &cfg),
            AccountControl::ReduceOnly {
                complete_second_leg: false
            }
        );
        assert_eq!(
            effective_control("kill_switch", false, false, &cfg),
            AccountControl::Emergency
        );
        assert_eq!(
            effective_control("hard_close_in_progress", false, false, &cfg),
            AccountControl::Liquidating
        );
        assert_eq!(
            effective_control("hard_close_partial", false, false, &cfg),
            AccountControl::ReduceOnly {
                complete_second_leg: false
            }
        );
    }

    #[test]
    fn global_kill_and_unknown_states_fail_closed() {
        let cfg = paper_10k();
        assert_eq!(
            effective_control("normal", true, false, &cfg),
            AccountControl::Emergency
        );
        assert_eq!(
            effective_control("bogus", false, false, &cfg),
            AccountControl::Emergency
        );
    }

    #[test]
    fn failed_reconciliation_blocks_new_entries() {
        let mut cfg = paper_10k();
        cfg.soft_close_complete_second_leg = true;
        assert_eq!(
            effective_control("normal", false, true, &cfg),
            AccountControl::ReduceOnly {
                complete_second_leg: false
            }
        );
        assert_eq!(
            effective_control("soft_close", false, true, &cfg),
            AccountControl::ReduceOnly {
                complete_second_leg: false
            }
        );
        assert_eq!(
            effective_control("soft_close", false, false, &cfg),
            AccountControl::ReduceOnly {
                complete_second_leg: true
            }
        );
    }
}
