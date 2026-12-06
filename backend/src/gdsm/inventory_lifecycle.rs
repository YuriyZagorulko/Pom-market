//! Per-market inventory phases, timeout semantics, and unwind orchestration (paper).

use rust_decimal::Decimal;

use super::engine::{
    buy_on_tick, dec, has_inventory, inventory_excess_leg, one_sided_missing_leg, sell_on_tick,
    EngineState, GdsmConfig, Inventory, InventoryPhase, Leg, MarketSnap, OrderSide, OrderStatus,
    Regime, RestingOrder, StepReport,
};

fn zero() -> Decimal {
    Decimal::ZERO
}

pub fn sync_inventory_phases(state: &mut EngineState, cfg: &GdsmConfig, now: i64) {
    let ids: Vec<String> = state.markets.keys().cloned().collect();
    for cid in ids {
        let Some(inv) = state.markets.get(&cid) else {
            continue;
        };
        let next = derive_phase(inv, cfg, now, state);
        if let Some(inv) = state.markets.get_mut(&cid) {
            inv.phase = next;
        }
    }
}

fn derive_phase(
    inv: &Inventory,
    cfg: &GdsmConfig,
    now: i64,
    state: &EngineState,
) -> InventoryPhase {
    let yes = inv.yes_shares;
    let no = inv.no_shares;
    let live_buy = state
        .orders
        .iter()
        .any(|o| o.condition_id == inv.condition_id && o.side == OrderSide::Buy && o.live());
    let selling = state
        .orders
        .iter()
        .any(|o| o.condition_id == inv.condition_id && o.side == OrderSide::Sell && o.live());
    if !has_inventory(yes) && !has_inventory(no) {
        if inv.phase == InventoryPhase::ResidualClosed {
            return InventoryPhase::ResidualClosed;
        }
        if inv.phase == InventoryPhase::Merged {
            return InventoryPhase::Merged;
        }
        if live_buy {
            return InventoryPhase::FirstLegPending;
        }
        return InventoryPhase::Flat;
    }
    let paired = inv.paired();
    let unpaired_cost = inv.unpaired_cost();
    if paired > dec("0.0000001") && unpaired_cost <= dec("0.01") {
        return InventoryPhase::PairedMergeEligible;
    }
    if unpaired_cost <= dec("0.0000001") {
        return InventoryPhase::Normal;
    }
    let timed_out = inv
        .unpaired_since
        .is_some_and(|t| now - t >= cfg.second_leg_timeout_secs);
    if inv.phase == InventoryPhase::ResidualClosed {
        return InventoryPhase::ResidualClosed;
    }
    if inv.phase == InventoryPhase::ManualResidual {
        if timed_out
            && matches!(
                super::residual::effective_policy(cfg),
                super::residual::ResidualPolicy::ControlledUnwind
            )
        {
            return InventoryPhase::UnwindRequired;
        }
        return InventoryPhase::ManualResidual;
    }
    if inv.phase == InventoryPhase::UnwindInProgress {
        if selling {
            return InventoryPhase::UnwindInProgress;
        }
        return InventoryPhase::UnwindRequired;
    }
    if inv.phase == InventoryPhase::UnwindRequired {
        return InventoryPhase::UnwindRequired;
    }
    if timed_out {
        return super::residual::phase_after_timeout(cfg, selling);
    }
    let missing = one_sided_missing_leg(inv, Leg::Yes) || one_sided_missing_leg(inv, Leg::No);
    let second_live = if let Some(heavy) = inventory_excess_leg(inv) {
        state.orders.iter().any(|o| {
            o.condition_id == inv.condition_id
                && o.leg == heavy.other()
                && o.side == OrderSide::Buy
                && o.live()
        })
    } else {
        false
    };
    if missing && second_live {
        return InventoryPhase::SecondLegPending;
    }
    InventoryPhase::SecondLegCompletion
}

pub fn market_blocks_new_first_leg(phase: InventoryPhase) -> bool {
    phase.blocks_new_first_leg()
}

pub fn market_blocks_heavy_leg_buy(phase: InventoryPhase, leg: Leg, inv: &Inventory) -> bool {
    if matches!(
        phase,
        InventoryPhase::UnwindRequired
            | InventoryPhase::UnwindInProgress
            | InventoryPhase::ManualResidual
            | InventoryPhase::ResidualClosed
            | InventoryPhase::ResidualWaiting
    ) {
        if let Some(excess) = inventory_excess_leg(inv) {
            return leg == excess;
        }
        if one_sided_missing_leg(inv, leg.other()) {
            return leg == inventory_excess_leg(inv).unwrap_or(leg);
        }
    }
    false
}

/// Paper unwind: resting ask when policy enabled; otherwise cancel buys and hold residual state.
pub fn quote_unwind(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
) {
    let Some(inv) = state.markets.get(&snap.condition_id).cloned() else {
        return;
    };
    cancel_buys_for_market(state, cfg, now, snap, regime, report, &inv.condition_id);
    let eval = super::residual::evaluate(cfg, &inv, Some(snap), now);
    super::residual::record_evaluation(state, eval.clone());
    match inv.phase {
        InventoryPhase::ManualResidual | InventoryPhase::ResidualClosed => {}
        InventoryPhase::UnwindRequired | InventoryPhase::UnwindInProgress => {
            match eval.action {
                super::residual::ResidualAction::FullUnwind
                | super::residual::ResidualAction::PartialUnwind => {
                    try_place_unwind_sell(
                        state,
                        cfg,
                        now,
                        snap,
                        regime,
                        report,
                        &inv,
                        eval.unwind_shares,
                    );
                }
                super::residual::ResidualAction::QuoteSecondLeg => {
                    // Completing the pair is preferred over selling when economics recover.
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn cancel_buys_for_market(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    _snap: &MarketSnap,
    _regime: Regime,
    report: &mut StepReport,
    condition_id: &str,
) {
    for index in 0..state.orders.len() {
        let order = state.orders[index].clone();
        if order.condition_id != condition_id || order.side != OrderSide::Buy || !order.live() {
            continue;
        }
        let effective = now + cfg.cancel_delay_secs;
        state.orders[index].status = OrderStatus::CancelPending;
        state.orders[index].cancel_effective_ts = Some(effective);
        report.cancelled.push(order.id.clone());
        state
            .pending_replaces
            .retain(|p| !(p.condition_id == condition_id && p.leg == order.leg));
    }
}

fn try_place_unwind_sell(
    state: &mut EngineState,
    cfg: &GdsmConfig,
    now: i64,
    snap: &MarketSnap,
    regime: Regime,
    report: &mut StepReport,
    inv: &Inventory,
    share_cap: Decimal,
) {
    let Some(heavy) = inventory_excess_leg(inv) else {
        return;
    };
    let shares = inv.unpaired(heavy).min(share_cap);
    if shares <= zero() {
        return;
    }
    if state.orders.iter().any(|o| {
        o.condition_id == inv.condition_id
            && o.leg == heavy
            && o.side == OrderSide::Sell
            && o.live()
    }) {
        return;
    }
    let avg = inv.avg(heavy);
    let max_loss_per_share = cfg.unwind_max_loss_usd / shares.max(dec("1"));
    let floor = (avg - max_loss_per_share).max(zero());
    let book = if heavy == Leg::Yes {
        &snap.yes
    } else {
        &snap.no
    };
    let Some(bid) = book.best_bid().map(|l| l.price) else {
        if let Some(m) = state.markets.get_mut(&inv.condition_id) {
            m.phase = InventoryPhase::ManualResidual;
        }
        return;
    };
    let raw = (bid + book.tick_size).max(floor);
    let Some(limit) = sell_on_tick(book, raw) else {
        if let Some(m) = state.markets.get_mut(&inv.condition_id) {
            m.phase = InventoryPhase::ManualResidual;
        }
        return;
    };
    state.seq += 1;
    let id = format!("sell-{}", state.seq);
    state.orders.push(RestingOrder {
        id: id.clone(),
        condition_id: inv.condition_id.clone(),
        leg: heavy,
        side: OrderSide::Sell,
        limit,
        original_shares: shares,
        filled_shares: zero(),
        reserved_usd: zero(),
        status: OrderStatus::Open,
        placed_ts: now,
        cancel_effective_ts: None,
        queue_ahead: book
            .asks
            .iter()
            .filter(|l| l.price <= limit)
            .map(|l| l.size)
            .next(),
        queue_estimated: true,
        // Unwind sells always rest passively and are never time-boxed by the strategy.
        leg_role: crate::gdsm::engine::OrderLegRole::Unwind,
        updated_at: now,
        post_only: true,
        ..Default::default()
    });
    if let Some(m) = state.markets.get_mut(&inv.condition_id) {
        m.phase = InventoryPhase::UnwindInProgress;
    }
    report.placed.push(id);
    let _ = (regime, report);
}

/// Second-leg resting bid is below cap while ask is materially above cap — skip stale churn.
pub fn hold_stale_unfillable_second_leg(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    inv: &Inventory,
    leg: Leg,
    order_limit: Decimal,
) -> bool {
    if !one_sided_missing_leg(inv, leg) {
        return false;
    }
    let avg_other = inv.avg(leg.other());
    let Some(max_cap) = super::engine::max_second_leg_price(cfg, avg_other) else {
        return true;
    };
    let book = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    let Some(ask) = book.best_ask().map(|l| l.price) else {
        return false;
    };
    if ask <= max_cap {
        return false;
    }
    order_limit <= max_cap + book.tick_size
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{Book, EngineState, Inventory, Level};
    use crate::gdsm::ResidualPolicy;

    #[test]
    fn timeout_wait_policy_moves_to_residual_waiting() {
        let mut state = EngineState::new(dec("10000"));
        let mut cfg = super::super::engine::paper_10k();
        cfg.residual_policy = ResidualPolicy::WaitForSecondLeg;
        cfg.unwind_enabled = false;
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("171.83");
        inv.no_cost = dec("64.35");
        inv.unpaired_since = Some(1_000);
        inv.phase = InventoryPhase::SecondLegCompletion;
        state.markets.insert("c1".into(), inv);
        sync_inventory_phases(&mut state, &cfg, 1_000 + cfg.second_leg_timeout_secs + 1);
        assert_eq!(
            state.markets.get("c1").unwrap().phase,
            InventoryPhase::ResidualWaiting
        );
    }

    #[test]
    fn timeout_moves_to_manual_residual_when_unwind_disabled() {
        let mut state = EngineState::new(dec("10000"));
        let mut cfg = super::super::engine::paper_10k();
        cfg.unwind_enabled = false;
        cfg.residual_policy = ResidualPolicy::ManualReview;
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("37.45");
        inv.unpaired_since = Some(1_000);
        inv.phase = InventoryPhase::SecondLegCompletion;
        state.markets.insert("c1".into(), inv);
        sync_inventory_phases(&mut state, &cfg, 1_000 + cfg.second_leg_timeout_secs + 1);
        assert_eq!(
            state.markets.get("c1").unwrap().phase,
            InventoryPhase::ManualResidual
        );
    }

    #[test]
    fn manual_residual_does_not_upgrade_without_controlled_policy() {
        let mut state = EngineState::new(dec("10000"));
        let mut cfg = super::super::engine::paper_10k();
        cfg.residual_policy = ResidualPolicy::ManualReview;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("40");
        inv.unpaired_since = Some(100);
        inv.phase = InventoryPhase::ManualResidual;
        state.markets.insert("c1".into(), inv);
        sync_inventory_phases(&mut state, &cfg, 100 + cfg.second_leg_timeout_secs + 5);
        assert_eq!(
            state.markets.get("c1").unwrap().phase,
            InventoryPhase::ManualResidual
        );
    }

    #[test]
    fn timeout_to_unwind_required_when_policy_enabled() {
        let mut state = EngineState::new(dec("10000"));
        let mut cfg = super::super::engine::paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("50");
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("40");
        inv.unpaired_since = Some(100);
        state.markets.insert("c1".into(), inv);
        sync_inventory_phases(&mut state, &cfg, 100 + cfg.second_leg_timeout_secs + 5);
        assert_eq!(
            state.markets.get("c1").unwrap().phase,
            InventoryPhase::UnwindRequired
        );
    }

    #[test]
    fn hold_stale_when_ask_above_cap() {
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("100");
        inv.no_cost = dec("37.45");
        let cfg = super::super::engine::paper_10k();
        let yes = Book {
            bids: vec![Level {
                price: dec("0.58"),
                size: dec("500"),
            }],
            asks: vec![Level {
                price: dec("0.64"),
                size: dec("500"),
            }],
            tick_size: dec("0.01"),
        };
        let snap = super::super::engine::MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("1000"),
            yes,
            no: Book {
                bids: vec![],
                asks: vec![],
                tick_size: dec("0.01"),
            },
            trades: vec![],
            data_ok: true,
            book_ts: 0,
            jump: zero(),
            volatility: zero(),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: 9_999,
            tags: vec![],
            binary: true,
            signed_flow: zero(),
        };
        assert!(inventory_excess_leg(&inv) == Some(Leg::No));
        assert!(hold_stale_unfillable_second_leg(
            &snap,
            &cfg,
            &inv,
            Leg::Yes,
            dec("0.59")
        ));
    }

    #[test]
    fn manual_residual_can_advance_to_unwind_required_when_policy_turns_on() {
        let mut state = EngineState::new(dec("10000"));
        let mut cfg = super::super::engine::paper_10k();
        cfg.residual_policy = ResidualPolicy::ControlledUnwind;
        cfg.unwind_enabled = true;
        cfg.unwind_max_loss_usd = dec("25");
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("50");
        inv.no_cost = dec("20");
        inv.unpaired_since = Some(1);
        inv.phase = InventoryPhase::ManualResidual;
        state.markets.insert("c1".into(), inv);
        sync_inventory_phases(&mut state, &cfg, cfg.second_leg_timeout_secs + 10);
        assert_eq!(
            state.markets.get("c1").unwrap().phase,
            InventoryPhase::UnwindRequired
        );
    }

    #[test]
    fn manual_residual_does_not_place_sell_without_policy() {
        let mut state = EngineState::new(dec("10000"));
        let cfg = super::super::engine::paper_10k();
        let mut inv = Inventory::new("c1", "eg", "t");
        inv.no_shares = dec("40");
        inv.no_cost = dec("16");
        inv.unpaired_since = Some(1);
        inv.phase = InventoryPhase::ManualResidual;
        state.markets.insert("c1".into(), inv);
        let snap = super::super::engine::MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes: Book {
                bids: vec![Level {
                    price: dec("0.55"),
                    size: dec("100"),
                }],
                asks: vec![Level {
                    price: dec("0.58"),
                    size: dec("100"),
                }],
                tick_size: dec("0.01"),
            },
            no: Book {
                bids: vec![Level {
                    price: dec("0.40"),
                    size: dec("100"),
                }],
                asks: vec![Level {
                    price: dec("0.43"),
                    size: dec("100"),
                }],
                tick_size: dec("0.01"),
            },
            trades: vec![],
            data_ok: true,
            book_ts: 100,
            jump: zero(),
            volatility: dec("0.01"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: 9_999_999,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        };
        let mut report = super::super::engine::StepReport {
            funnel: Default::default(),
            regime: Regime::Quiet,
            new_fills: vec![],
            new_merges: vec![],
            placed: vec![],
            cancelled: vec![],
            order_events: vec![],
            notes: vec![],
            audits: vec![],
            audit_seq: 0,
        };
        quote_unwind(&mut state, &cfg, 200, &snap, Regime::Quiet, &mut report);
        assert!(state.orders.iter().all(|o| o.side != OrderSide::Sell));
    }
}
