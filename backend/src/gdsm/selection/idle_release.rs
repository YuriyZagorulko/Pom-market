//! Idle-slot release at the end of a selection scan (2026-12-12, `gdsm::slots`).
//!
//! A universe market that holds nothing (no shares, dust included; no hold-first or unpaired
//! record; no live order; no queued replace; not closed; not draining) and has been idle for
//! `slots::IDLE_SLOT_RELEASE_SECS` since it was admitted or last active is removed from the
//! universe, so it stops being polled and stops reserving a slot. It cannot be re-admitted for
//! `slots::IDLE_READMIT_COOLDOWN_SECS` (stored with the rotation cooldowns, which admission
//! honours). Automatic selection only: in manual and assisted mode the owner picked the markets.
//!
//! Nothing with a position is ever released, and nothing here touches inventory, orders, fills,
//! merges or the journal. The store function rechecks every condition under the strategy row
//! lock, so a release that races a new order is refused, and releasing a market twice is a
//! no-op (the second attempt finds it gone and records nothing).

use chrono::Utc;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::engine::{GdsmConfig, SelectionMode};
use super::super::rotation::RotationEvent;
use super::super::slots::{self, IDLE_READMIT_COOLDOWN_SECS, IDLE_SLOT_RELEASE_SECS};
use super::super::store;
use super::lifecycle::decision_idempotency_key;

pub(super) async fn run(
    pool: &PgPool,
    strategy_id: Uuid,
    run_id: Uuid,
    cfg: &GdsmConfig,
) -> Result<Value, String> {
    if cfg.selection_mode != SelectionMode::Automatic {
        return Ok(json!({ "enabled": false, "reason": "selection_mode is not automatic" }));
    }
    let (_, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
    let mut rotation = store::load_rotation_state(pool, strategy_id).await?;
    let now = Utc::now().timestamp();
    for market in &persisted.universe {
        rotation.note_admitted(&market.condition_id, now);
    }
    let usage = slots::slot_usage(
        &persisted.engine,
        persisted.universe.iter().map(|m| m.condition_id.as_str()),
        &rotation.admitted_at,
        now,
    );
    let mut released = Vec::new();
    let mut refused = Vec::new();
    for id in &usage.idle_due {
        let admitted_at = rotation.admitted_at.get(id).copied();
        let since = slots::idle_since(&persisted.engine, id, admitted_at);
        match store::remove_idle_market_worker(pool, strategy_id, id, admitted_at, now).await {
            Ok(()) => {
                let until = now + IDLE_READMIT_COOLDOWN_SECS;
                let entry = rotation.cooldown_until.entry(id.clone()).or_insert(until);
                *entry = (*entry).max(until);
                rotation.push_event(RotationEvent {
                    at: now,
                    condition_id: id.clone(),
                    action: "idle_released".into(),
                    reason: "no position, order or replace for the idle grace".into(),
                    old_metrics: None,
                    candidate: None,
                    candidate_metrics: None,
                });
                let detail = json!({
                    "idle_since": since,
                    "admitted_at": admitted_at,
                    "idle_secs": since.map(|s| now - s),
                    "idle_grace_secs": IDLE_SLOT_RELEASE_SECS,
                    "readmit_after": until,
                });
                let key = decision_idempotency_key(strategy_id, run_id, "idle_slot_released", id);
                if let Err(err) = store::insert_selection_decision(
                    pool,
                    run_id,
                    strategy_id,
                    id,
                    "idle_slot_released",
                    None,
                    None,
                    None,
                    &["idle_no_position_no_order".to_string()],
                    detail,
                    &key,
                )
                .await
                {
                    tracing::warn!(strategy = %strategy_id, market = %id, error = %err, "gdsm idle release decision not recorded");
                }
                tracing::info!(strategy = %strategy_id, market = %id, idle_since = ?since, "gdsm idle market released from its slot");
                released.push(id.clone());
            }
            Err(err) => {
                tracing::info!(strategy = %strategy_id, market = %id, error = %err, "gdsm idle market kept");
                refused.push(json!({ "market": id, "reason": err }));
            }
        }
    }
    let universe_after: std::collections::BTreeSet<String> = persisted
        .universe
        .iter()
        .map(|m| m.condition_id.clone())
        .filter(|id| !released.contains(id))
        .collect();
    rotation.prune(&universe_after, now);
    store::save_rotation_state(pool, strategy_id, &rotation).await?;
    let free_slots = usage.free(cfg.max_concurrent_markets);
    tracing::info!(
        strategy = %strategy_id,
        cap = cfg.max_concurrent_markets,
        occupied = usage.occupied.len(),
        reserved = usage.reserved.len(),
        free_slots = free_slots.unwrap_or(0),
        kept_without_slot = usage.kept_without_slot.len(),
        released = released.len(),
        "gdsm slot usage"
    );
    Ok(json!({
        "enabled": true,
        "idle_grace_secs": IDLE_SLOT_RELEASE_SECS,
        "readmit_cooldown_secs": IDLE_READMIT_COOLDOWN_SECS,
        "cap": cfg.max_concurrent_markets,
        "occupied": usage.occupied.len(),
        "reserved": usage.reserved.len(),
        "free_slots": free_slots,
        "kept_without_slot": usage.kept_without_slot,
        "released": released,
        "refused": refused,
    }))
}
