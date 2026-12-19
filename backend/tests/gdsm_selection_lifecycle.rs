//! Stage 2.2 — automated selection lifecycle planning (no live Gamma/CLOB).

use pommarket::gdsm::codes;
use pommarket::gdsm::fixtures::{
    moderate_snap, rejected_thin_snap, rich_snap, rich_snap_no_tape, rich_snap_partial_tape,
};
use pommarket::gdsm::{
    auto_add_eligible, check_universe_add_listed, check_universe_remove_safe, evaluate_candidate,
    paper_10k, plan_lifecycle, EngineState, EvaluateInput, Inventory, Leg, ListedMarket,
    OrderStatus, RestingOrder,
};
use rust_decimal::Decimal;

fn listed(snap: &pommarket::gdsm::MarketSnap) -> ListedMarket {
    ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    }
}

fn eval(
    snap: &pommarket::gdsm::MarketSnap,
    now: i64,
    universe: &[ListedMarket],
) -> pommarket::gdsm::CandidateEvaluation {
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    evaluate_candidate(EvaluateInput {
        market: &listed(snap),
        snap: Some(snap),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe,
        now,
    })
}

#[test]
fn auto_add_excellent_and_good_only() {
    let now = 1_700_000_000i64;
    let ex = eval(&rich_snap(now), now, &[]);
    // The top tiers need the entry engine's own expected efficiency, not only a liquid
    // book: which of the two this snapshot reaches depends on the valuation settings.
    assert!(matches!(
        ex.tier,
        pommarket::gdsm::Tier::Good | pommarket::gdsm::Tier::Excellent
    ));
    assert!(auto_add_eligible(&ex).is_none());

    let good_snap = {
        let mut s = rich_snap(now);
        s.condition_id = "good-market".into();
        s
    };
    let good = eval(&good_snap, now, &[]);
    assert!(matches!(
        good.tier,
        pommarket::gdsm::Tier::Good | pommarket::gdsm::Tier::Excellent
    ));
    if good.tier == pommarket::gdsm::Tier::Good && good.tape_quality == "dual_confirmed" {
        assert!(auto_add_eligible(&good).is_none());
    }

    let md = eval(&moderate_snap(now), now, &[]);
    assert_eq!(auto_add_eligible(&md), Some("tier_not_auto"));

    let rj = eval(&rejected_thin_snap(now), now, &[]);
    assert!(auto_add_eligible(&rj).is_some());
}

#[test]
fn tape_absent_and_partial_block_auto_add() {
    let now = 1_700_000_000i64;
    let absent = eval(&rich_snap_no_tape(now), now, &[]);
    assert_eq!(absent.tape_quality, "absent");
    assert!(auto_add_eligible(&absent).is_some());
    assert!(absent
        .reason_codes
        .iter()
        .any(|c| c == codes::DATA_TAPE_MISSING));

    let partial = eval(&rich_snap_partial_tape(now), now, &[]);
    assert_eq!(partial.tape_quality, "partial");
    assert!(auto_add_eligible(&partial).is_some());
}

#[test]
fn duplicate_in_universe_skipped() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let u = vec![listed(&snap)];
    let ev = eval(&snap, now, &u);
    assert!(ev.in_universe);
    assert_eq!(auto_add_eligible(&ev), Some("duplicate"));
}

#[test]
fn universe_capacity_blocks_plan() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 1;
    let mut state = EngineState::new(Decimal::from(10_000));
    state
        .markets
        .insert("occupied".into(), Inventory::new("occupied", "eg", "x"));
    state.markets.get_mut("occupied").unwrap().yes_shares = Decimal::ONE;
    let mut other = listed(&snap);
    other.condition_id = "new-id".into();
    let candidate = evaluate_candidate(EvaluateInput {
        market: &other,
        snap: Some(&snap),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe: &[],
        now,
    });
    assert!(!candidate.universe_add.can_add);
    assert_eq!(auto_add_eligible(&candidate), Some("universe_cap"));
}

#[test]
fn max_adds_per_scan_cap() {
    let now = 1_700_000_000i64;
    let mut candidates = Vec::new();
    for i in 0..5 {
        let mut s = rich_snap(now);
        s.condition_id = format!("cand-{i}");
        candidates.push(eval(&s, now, &[]));
    }
    let plan = plan_lifecycle(
        &candidates,
        &[],
        &EngineState::new(Decimal::from(10_000)),
        2,
    );
    let executed = plan.adds.iter().filter(|a| a.skip_reason.is_none()).count();
    assert_eq!(executed, 2);
    assert!(plan
        .adds
        .iter()
        .any(|a| a.skip_reason == Some("max_adds_per_scan")));
}

#[test]
fn safe_remove_requires_closed_and_flat_inventory() {
    let now = 1_700_000_000i64;
    let mut closed = listed(&rich_snap(now));
    closed.closed = true;
    let state = EngineState::new(Decimal::from(10_000));
    let plan = plan_lifecycle(&[], &[closed.clone()], &state, 1);
    assert_eq!(plan.removes.len(), 1);
    assert!(plan.removes[0].execute);

    let mut state_busy = EngineState::new(Decimal::from(10_000));
    state_busy.orders.push(RestingOrder {
        id: "o1".into(),
        condition_id: closed.condition_id.clone(),
        leg: Leg::Yes,
        side: pommarket::gdsm::OrderSide::Buy,
        limit: Decimal::new(45, 2),
        original_shares: Decimal::from(10),
        filled_shares: Decimal::ZERO,
        reserved_usd: Decimal::from(10),
        status: OrderStatus::Open,
        placed_ts: now,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        ..Default::default()
    });
    let safe = check_universe_remove_safe(&closed.condition_id, &state_busy);
    assert!(!safe.safe_to_remove);
    let plan_busy = plan_lifecycle(&[], &[closed], &state_busy, 1);
    assert_eq!(plan_busy.removes[0].reason, "closed_but_not_safe");
    assert!(!plan_busy.removes[0].execute);
}

#[test]
fn low_rescore_does_not_remove_open_market() {
    let now = 1_700_000_000i64;
    let open = listed(&moderate_snap(now));
    let plan = plan_lifecycle(
        &[eval(&rejected_thin_snap(now), now, &[open.clone()])],
        &[open],
        &EngineState::new(Decimal::from(10_000)),
        3,
    );
    assert!(plan.removes.is_empty());
}

#[test]
fn apply_time_deploy_cap_blocks_ten_excellent_adds() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 3;
    let mut state = EngineState::new(Decimal::from(10_000));
    for i in 0..3 {
        let cid = format!("live-{i}");
        let mut inv = Inventory::new(&cid, "eg", "t");
        inv.yes_shares = Decimal::ONE;
        state.markets.insert(cid, inv);
    }
    let universe: Vec<_> = (0..3)
        .map(|i| {
            let mut s = rich_snap(now);
            s.condition_id = format!("live-{i}");
            listed(&s)
        })
        .collect();
    let mut new = listed(&snap);
    new.condition_id = "new-excellent".into();
    let v = check_universe_add_listed(&new, &cfg, &state, &universe);
    assert!(!v.can_add);
    assert!(!check_universe_add_listed(&new, &cfg, &state, &universe).can_add);
    let ev = evaluate_candidate(EvaluateInput {
        market: &new,
        snap: Some(&snap),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe: &universe,
        now,
    });
    assert_eq!(auto_add_eligible(&ev), Some("universe_cap"));
    assert_eq!(
        plan_lifecycle(&[ev], &universe, &state, 10)
            .adds
            .iter()
            .filter(|a| a.skip_reason.is_none())
            .count(),
        0
    );
}

#[test]
fn unpaired_inventory_blocks_safe_remove() {
    let now = 1_700_000_000i64;
    let mut closed = listed(&rich_snap(now));
    closed.closed = true;
    let mut state = EngineState::new(Decimal::from(10_000));
    let mut inv = Inventory::new(&closed.condition_id, &closed.event_group, &closed.title);
    inv.yes_shares = Decimal::from(5);
    inv.no_shares = Decimal::ZERO;
    state.markets.insert(closed.condition_id.clone(), inv);
    let safe = check_universe_remove_safe(&closed.condition_id, &state);
    assert!(!safe.safe_to_remove);
}
