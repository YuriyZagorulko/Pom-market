//! Closed / resolved market sweep, run at the start of every selection scan (2026-12-12).
//!
//! Discovery lists only open markets, so nothing else ever learns that an admitted market has
//! closed. For every universe market not yet known closed, this asks the venue's authoritative
//! CLOB metadata (`market_closure::classify_fetch`). Only a confirmed close is acted on; a 404,
//! 5xx, timeout or any other doubt leaves the market untouched and is reported in the stats.
//!
//! A confirmed close (1) flags the market (`store::mark_market_closed_worker`), after which the
//! engine withdraws its resting orders through the normal cancel delay and late-print grace and
//! places nothing new there, and (2) removes it from the universe once it holds no position,
//! no live order and no queued replace (`store::remove_closed_market_worker`, rechecked under
//! the row lock). A closed market with a position is kept and reported: settlement is not
//! automated, and nothing here sells, settles or deletes inventory. Every step is idempotent.
//!
//! Resolution valuation (owner-approved 2026-12-12). A closed market whose metadata names
//! exactly one winning token is recorded once (`store::record_market_resolution_worker`); the
//! engine then marks held shares at redemption value (1 per winning share, 0 per losing share).
//! Closed markets not yet resolved are asked again on later scans. Valuation only: no cash
//! moves, nothing is redeemed or settled, and a market with shares stays in the universe.

use std::time::Duration;

use chrono::Utc;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::polymarket::http::PublicClient;

use super::super::market_closure::{classify_fetch, MarketClosure};
use super::super::rotation::removal_blocker;
use super::super::store;
use super::lifecycle::decision_idempotency_key;

const METADATA_TIMEOUT: Duration = Duration::from_secs(15);

async fn record(
    pool: &PgPool,
    run_id: Uuid,
    strategy_id: Uuid,
    condition_id: &str,
    action: &str,
    detail: Value,
) -> Result<(), String> {
    let key = decision_idempotency_key(strategy_id, run_id, action, condition_id);
    store::insert_selection_decision(
        pool,
        run_id,
        strategy_id,
        condition_id,
        action,
        None,
        None,
        None,
        &[],
        detail,
        &key,
    )
    .await
}

/// Which universe markets to ask about: every one not yet confirmed closed, and every
/// confirmed-closed one whose resolution (winner) is not yet recorded.
pub(crate) fn markets_to_check(persisted: &store::Persisted) -> Vec<String> {
    let e = &persisted.engine;
    persisted
        .universe
        .iter()
        .filter(|m| {
            let closed = m.closed || e.closed_markets.contains_key(&m.condition_id);
            !closed || !e.resolved_markets.contains_key(&m.condition_id)
        })
        .map(|m| m.condition_id.clone())
        .collect()
}

const RESOLUTION_SOURCE: &str =
    "clob GET /markets/{condition_id}: closed=true, accepting_orders=false, single token winner=true";

/// Universe markets confirmed closed, with what still blocks removing each one.
pub(crate) fn removal_plan(persisted: &store::Persisted) -> Vec<(String, Option<&'static str>)> {
    persisted
        .universe
        .iter()
        .filter(|m| {
            m.closed
                && persisted
                    .engine
                    .closed_markets
                    .contains_key(&m.condition_id)
        })
        .map(|m| {
            (
                m.condition_id.clone(),
                removal_blocker(&persisted.engine, &m.condition_id),
            )
        })
        .collect()
}

pub(super) async fn run(
    pool: &PgPool,
    client: &PublicClient,
    strategy_id: Uuid,
    run_id: Uuid,
) -> Result<Value, String> {
    let (_, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
    let to_check = markets_to_check(&persisted);
    let mut open = 0u32;
    let mut unknown = Vec::new();
    let mut closed_new = Vec::new();
    let mut resolved_new = Vec::new();
    let mut awaiting_resolution = Vec::new();
    for cid in &to_check {
        let fetched = match tokio::time::timeout(
            METADATA_TIMEOUT,
            client.market_by_condition_id(cid),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(format!("timed out after {}s", METADATA_TIMEOUT.as_secs())),
        };
        let verdict = classify_fetch(cid, fetched);
        match &verdict {
            MarketClosure::Open => open += 1,
            MarketClosure::Unknown { reason } => {
                tracing::info!(strategy = %strategy_id, market = %cid, reason = %reason, "gdsm closure check inconclusive; market left as is");
                unknown.push(json!({ "market": cid, "reason": reason }));
            }
            MarketClosure::Closed { winner } => {
                let now = Utc::now().timestamp();
                let newly = store::mark_market_closed_worker(pool, strategy_id, cid, now).await?;
                tracing::warn!(strategy = %strategy_id, market = %cid, state = verdict.label(), "gdsm market confirmed closed by venue metadata");
                if newly {
                    record(
                        pool,
                        run_id,
                        strategy_id,
                        cid,
                        "market_closed_detected",
                        json!({
                            "state": verdict.label(),
                            "winner": winner.map(super::super::audit::leg_label),
                            "source": "clob GET /markets/{condition_id}: closed=true, accepting_orders=false",
                            "detected_at": now,
                        }),
                    )
                    .await?;
                    closed_new.push(cid.clone());
                }
                match winner {
                    Some(w) => {
                        if let Some(rec) = store::record_market_resolution_worker(
                            pool,
                            strategy_id,
                            cid,
                            *w,
                            RESOLUTION_SOURCE,
                            now,
                        )
                        .await?
                        {
                            tracing::warn!(strategy = %strategy_id, market = %cid, winner = super::super::audit::leg_label(*w), valuation_pnl = %rec.recognised.valuation_pnl, "gdsm resolved market valued at redemption (no settlement)");
                            record(
                                pool,
                                run_id,
                                strategy_id,
                                cid,
                                "market_resolution_valued",
                                json!({
                                    "winner": super::super::audit::leg_label(*w),
                                    "source": RESOLUTION_SOURCE,
                                    "recognised_at": rec.recognised_at,
                                    "valuation": rec.recognised,
                                    "note": "valuation only: held shares marked at redemption value (1 per winning share, 0 per losing share); no cash moved, nothing settled or deleted",
                                }),
                            )
                            .await?;
                            resolved_new.push(cid.clone());
                        }
                    }
                    None => awaiting_resolution.push(cid.clone()),
                }
            }
        }
    }

    // Removal: reload, because marking changed the row and the engine may have cleared orders.
    let (_, persisted) = store::load_selection_context_worker(pool, strategy_id).await?;
    let mut removed = Vec::new();
    let mut blocked = Vec::new();
    for (cid, blocker) in removal_plan(&persisted) {
        if let Some(blocker) = blocker {
            let position = blocker == "position_open";
            record(
                pool,
                run_id,
                strategy_id,
                &cid,
                "auto_remove_skipped",
                json!({
                    "reason": "closed_but_not_safe",
                    "blocker": blocker,
                    "note": if position {
                        "position held on a closed market: settlement is not automated; kept for owner review"
                    } else {
                        "resting orders are being withdrawn (cancel delay and late-print grace); removed on a later scan"
                    },
                }),
            )
            .await?;
            blocked.push(json!({ "market": cid, "blocker": blocker }));
            continue;
        }
        match store::remove_closed_market_worker(pool, strategy_id, &cid).await {
            Ok(()) => {
                record(
                    pool,
                    run_id,
                    strategy_id,
                    &cid,
                    "auto_remove",
                    json!({ "reason": "market_closed_safe", "execute": true }),
                )
                .await?;
                tracing::warn!(strategy = %strategy_id, market = %cid, "gdsm closed market removed from the universe; slot freed");
                removed.push(cid);
            }
            Err(err) => {
                tracing::info!(strategy = %strategy_id, market = %cid, error = %err, "gdsm closed-market removal refused under lock");
                blocked.push(json!({ "market": cid, "blocker": err }));
            }
        }
    }
    Ok(json!({
        "checked": to_check.len(),
        "open": open,
        "unknown": unknown,
        "closed_new": closed_new,
        "resolved_new": resolved_new,
        "closed_awaiting_resolution": awaiting_resolution,
        "removed": removed,
        "blocked": blocked,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{EngineState, Inventory};
    use crate::gdsm::selection::incremental::{
        admission_action, AdmissionAction, AdmissionState, PreEntry,
    };
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn listed(cid: &str, closed: bool) -> store::ListedMarket {
        store::ListedMarket {
            condition_id: cid.into(),
            event_group: format!("g-{cid}"),
            title: cid.into(),
            yes_token: format!("{cid}-y"),
            no_token: format!("{cid}-n"),
            end_ts: 1_900_000_000,
            tags: vec![],
            neg_risk: false,
            closed,
        }
    }

    fn universe(n: usize) -> store::Persisted {
        store::Persisted {
            engine: EngineState::new(d("10000")),
            universe: (0..n).map(|i| listed(&format!("m{i:02}"), false)).collect(),
        }
    }

    fn close(p: &mut store::Persisted, cid: &str) {
        p.universe
            .iter_mut()
            .find(|m| m.condition_id == cid)
            .unwrap()
            .closed = true;
        crate::gdsm::engine::mark_market_closed(&mut p.engine, cid, 1_800_000_000);
    }

    #[test]
    fn closed_markets_are_rechecked_only_until_their_resolution_is_recorded() {
        let mut p = universe(20);
        assert_eq!(markets_to_check(&p).len(), 20);
        close(&mut p, "m07");
        // Closed but no winner yet: asked again on the next scan.
        assert!(markets_to_check(&p).contains(&"m07".to_string()));
        assert!(crate::gdsm::resolution::record_resolution(
            &mut p.engine,
            "m07",
            crate::gdsm::engine::Leg::Yes,
            "test",
            1_800_000_000
        ));
        let to_check = markets_to_check(&p);
        assert_eq!(to_check.len(), 19);
        assert!(!to_check.contains(&"m07".to_string()));
    }

    #[test]
    fn a_flat_closed_market_is_removable_a_closed_market_with_anything_left_is_not() {
        let mut p = universe(4);
        close(&mut p, "m00"); // flat, historical fills only
        close(&mut p, "m01"); // position
        close(&mut p, "m02"); // resting order
        close(&mut p, "m03"); // dust
        let mut hist = Inventory::new("m00", "g", "t");
        hist.merged_shares = d("100");
        hist.realized = d("34.5");
        p.engine.markets.insert("m00".into(), hist);
        let mut pos = Inventory::new("m01", "g", "t");
        pos.yes_shares = d("120");
        pos.yes_cost = d("30");
        p.engine.markets.insert("m01".into(), pos);
        p.engine.orders.push(crate::gdsm::engine::RestingOrder {
            id: "o".into(),
            condition_id: "m02".into(),
            status: crate::gdsm::engine::OrderStatus::CancelPending,
            original_shares: d("10"),
            ..Default::default()
        });
        let mut dust = Inventory::new("m03", "g", "t");
        dust.yes_shares = d("0.01");
        dust.yes_cost = d("0.0006");
        p.engine.markets.insert("m03".into(), dust);
        let plan: std::collections::BTreeMap<_, _> = removal_plan(&p).into_iter().collect();
        assert_eq!(plan["m00"], None, "historical records do not block");
        assert_eq!(plan["m01"], Some("position_open"));
        assert_eq!(
            plan["m02"],
            Some("order_live"),
            "a cancel in its grace is live"
        );
        assert_eq!(
            plan["m03"],
            Some("position_open"),
            "dust is kept, conservatively"
        );
    }

    #[test]
    fn the_lifecycle_plan_agrees_with_the_sweep() {
        let mut p = universe(2);
        close(&mut p, "m00");
        close(&mut p, "m01");
        let mut dust = Inventory::new("m01", "g", "t");
        dust.no_shares = d("0.01");
        dust.no_cost = d("0.001");
        p.engine.markets.insert("m01".into(), dust);
        let plan =
            super::super::lifecycle::plan_lifecycle_with(&[], &p.universe, &p.engine, 0, true);
        let by: std::collections::BTreeMap<_, _> = plan
            .removes
            .iter()
            .map(|r| (r.condition_id.as_str(), (r.reason, r.execute)))
            .collect();
        assert_eq!(by["m00"], ("market_closed_safe", true));
        assert_eq!(by["m01"], ("closed_but_not_safe", false));
    }

    #[test]
    fn an_open_market_that_404s_is_never_planned_for_removal() {
        // Not flagged closed (metadata was Unknown or Open): not in the removal plan at all.
        let p = universe(3);
        assert!(removal_plan(&p).is_empty());
        let plan =
            super::super::lifecycle::plan_lifecycle_with(&[], &p.universe, &p.engine, 0, true);
        assert!(plan.removes.is_empty());
    }

    #[test]
    fn removing_a_closed_market_frees_a_slot_for_admission() {
        let mut p = universe(20);
        let full = AdmissionState::new(p.universe.len(), 8, 20);
        assert!(matches!(
            admission_action("new", PreEntry::Ready, &full),
            AdmissionAction::Skip("max_concurrent_markets")
        ));
        close(&mut p, "m05");
        assert_eq!(removal_plan(&p), vec![("m05".to_string(), None)]);
        p.universe.retain(|m| m.condition_id != "m05"); // what remove_closed_market_worker does
        let freed = AdmissionState::new(p.universe.len(), 8, 20);
        assert!(matches!(
            admission_action("new", PreEntry::Ready, &freed),
            AdmissionAction::Enter
        ));
        assert!(
            p.engine.closed_markets.contains_key("m05"),
            "closure record kept for audit"
        );
    }
}
