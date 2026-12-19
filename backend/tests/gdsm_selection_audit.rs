//! Stage 2.1 audit tests — all scenarios executed via `cargo test --test gdsm_selection_audit`.

use pommarket::gdsm::codes;
use pommarket::gdsm::fixtures::{
    invalid_book_snap, moderate_snap, pair_fail_snap, rejected_thin_snap,
    rejected_wide_spread_snap, rich_snap, rich_snap_no_tape, rich_snap_partial_tape,
    stale_book_snap,
};
use pommarket::gdsm::{
    assign_tier, cap_tier_for_tape, classify_tape, tier_from_score, Inventory, Leg, OrderStatus,
    RestingOrder, TapeQuality, Tier,
};
use pommarket::gdsm::{check_universe_add, check_universe_remove_safe};
use pommarket::gdsm::{
    evaluate_candidate, friction, pair_ok, paper_10k, resting_pair_economics, EngineState,
    EvaluateInput, ListedMarket, Regime,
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

fn eval<'a>(
    snap: &'a pommarket::gdsm::MarketSnap,
    now: i64,
    cfg: &pommarket::gdsm::GdsmConfig,
    state: &EngineState,
    universe: &'a [ListedMarket],
) -> pommarket::gdsm::CandidateEvaluation {
    evaluate_candidate(EvaluateInput {
        market: &listed(snap),
        snap: Some(snap),
        snap_miss: None,
        cfg,
        state,
        universe,
        now,
    })
}

#[test]
fn tier_boundaries_45_65_80_with_full_tape() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let cfg = paper_10k();
    assert_eq!(tier_from_score(44, &snap, &cfg), Tier::Rejected);
    assert_eq!(tier_from_score(45, &snap, &cfg), Tier::Moderate);
    assert_eq!(tier_from_score(64, &snap, &cfg), Tier::Moderate);
    assert_eq!(tier_from_score(65, &snap, &cfg), Tier::Good);
    assert_eq!(
        assign_tier(
            Some(80),
            false,
            &snap,
            &cfg,
            false,
            TapeQuality::DualConfirmed
        ),
        Tier::Excellent
    );
}

#[test]
fn hard_reject_blocks_high_score() {
    assert_eq!(
        assign_tier(
            Some(99),
            true,
            &rich_snap(1_700_000_000),
            &paper_10k(),
            false,
            TapeQuality::DualConfirmed
        ),
        Tier::Rejected
    );
}

#[test]
fn empty_tape_cannot_reach_good_or_excellent() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let snap = rich_snap_no_tape(now);
    let ev = eval(&snap, now, &cfg, &state, &[]);
    assert!(!matches!(ev.tier, Tier::Good | Tier::Excellent));
    assert!(ev
        .reason_codes
        .iter()
        .any(|c| c == codes::DATA_TAPE_MISSING));
    assert_eq!(ev.tape_quality, "absent");
    // The cap is reported when it is what held the tier down. Without prints the entry
    // engine already gives the market no opportunity points.
    let raw = tier_from_score(ev.score.unwrap_or(0), &snap, &cfg);
    if matches!(raw, Tier::Good | Tier::Excellent) {
        assert!(ev.reason_codes.iter().any(|c| c == codes::TIER_CAPPED_DATA));
        assert_eq!(
            cap_tier_for_tape(raw, TapeQuality::Absent).0,
            Tier::Moderate
        );
    }
}

#[test]
fn partial_tape_cannot_reach_good_or_excellent() {
    let now = 1_700_000_000i64;
    let ev = eval(
        &rich_snap_partial_tape(now),
        now,
        &paper_10k(),
        &EngineState::new(Decimal::from(10_000)),
        &[],
    );
    assert!(!matches!(ev.tier, Tier::Good | Tier::Excellent));
    assert_eq!(ev.tape_quality, "partial");
    assert_eq!(
        cap_tier_for_tape(Tier::Excellent, TapeQuality::Partial),
        (Tier::Moderate, Some(codes::DATA_TAPE_PARTIAL))
    );
}

#[test]
fn snap_miss_hard_rejects() {
    let now = 1_700_000_000i64;
    let market = listed(&rich_snap(now));
    let ev = evaluate_candidate(EvaluateInput {
        market: &market,
        snap: None,
        snap_miss: Some("timeout"),
        cfg: &paper_10k(),
        state: &EngineState::new(Decimal::from(10_000)),
        universe: &[],
        now,
    });
    assert!(ev.hard_reject);
    assert!(ev.mandatory_data_missing);
    assert_eq!(ev.tier, Tier::Rejected);
}

#[test]
fn stale_and_invalid_books_hard_reject() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let stale = eval(&stale_book_snap(now), now, &cfg, &state, &[]);
    assert!(stale.hard_reject);
    assert!(stale
        .rejected_checks
        .iter()
        .any(|c| c.contains("book_freshness") || c.contains("stale")));

    let invalid = eval(&invalid_book_snap(now), now, &cfg, &state, &[]);
    assert!(invalid.hard_reject);
    assert!(invalid
        .rejected_checks
        .iter()
        .any(|c| c.contains("order_book_valid") || c.contains("unusable")));
}

#[test]
fn thin_liquidity_and_wide_spread_reject() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    assert!(eval(&rejected_thin_snap(now), now, &cfg, &state, &[]).hard_reject);
    assert!(eval(&rejected_wide_spread_snap(now), now, &cfg, &state, &[]).hard_reject);
}

#[test]
fn pair_fail_is_reported_and_is_not_a_reason_by_itself() {
    let now = 1_700_000_000i64;
    let ev = eval(
        &pair_fail_snap(now),
        now,
        &paper_10k(),
        &EngineState::new(Decimal::from(10_000)),
        &[],
    );
    // A pair that cannot be merged is reported, and it is not a reason by itself: MERGE is
    // one way out of a position, not a condition of entering it.
    assert!(!ev.pair_ok);
    assert!(!ev.reason_codes.iter().any(|c| c == codes::ECON_PAIR_FAIL));
}

#[test]
fn economics_parity() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let snap = rich_snap(now);
    let state = EngineState::new(Decimal::from(10_000));
    let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
    let yb = econ.yes_bid.unwrap();
    let nb = econ.no_bid.unwrap();
    assert_eq!(econ.friction, friction(&cfg, yb, nb));
    assert_eq!(econ.pair_ok, pair_ok(&cfg, yb, nb));
}

#[test]
fn universe_duplicate_and_concurrent_cap() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let universe = vec![listed(&snap)];
    let v = check_universe_add(&listed(&snap), &snap, &cfg, &state, &universe);
    assert!(!v.can_add);
    assert!(v
        .reason_codes
        .iter()
        .any(|c| c == codes::UNIVERSE_DUPLICATE));

    let mut cfg2 = paper_10k();
    cfg2.max_concurrent_markets = 1;
    let mut state2 = EngineState::new(Decimal::from(10_000));
    state2
        .markets
        .insert("other".into(), Inventory::new("other", "eg", "x"));
    state2.markets.get_mut("other").unwrap().yes_shares = Decimal::ONE;
    let mut other = listed(&snap);
    other.condition_id = "other-id".into();
    let v2 = check_universe_add(&other, &snap, &cfg2, &state2, &[]);
    assert!(!v2.can_add);
    assert!(v2
        .reason_codes
        .iter()
        .any(|c| c == codes::UNIVERSE_MAX_CONCURRENT));
}

#[test]
fn universe_event_group_and_deploy_checks() {
    let now = 1_700_000_000i64;
    let snap = rich_snap(now);
    let mut cfg = paper_10k();
    cfg.max_event_group_unpaired_usd = Decimal::ONE;
    cfg.min_clip_usd = Decimal::from(10_000);
    cfg.max_clip_usd = Decimal::from(10_000);
    let mut state = EngineState::new(Decimal::from(100));
    state.orders.push(RestingOrder {
        id: "o1".into(),
        condition_id: "x".into(),
        leg: Leg::Yes,
        side: pommarket::gdsm::OrderSide::Buy,
        limit: Decimal::ONE,
        original_shares: Decimal::from(50),
        filled_shares: Decimal::ZERO,
        reserved_usd: Decimal::from(50),
        status: OrderStatus::Open,
        placed_ts: 0,
        cancel_effective_ts: None,
        queue_ahead: None,
        queue_estimated: false,
        ..Default::default()
    });
    let market = listed(&snap);
    let v = check_universe_add(&market, &snap, &cfg, &state, &[]);
    assert!(!v.can_add);
    assert!(v
        .reason_codes
        .iter()
        .any(|c| c == codes::UNIVERSE_EVENT_GROUP || c == codes::UNIVERSE_DEPLOY_CAPITAL));
}

#[test]
fn remove_unsafe_with_orders_or_unpaired() {
    let mut state = EngineState::new(Decimal::from(10_000));
    state.orders.push(RestingOrder {
        id: "o1".into(),
        condition_id: "c1".into(),
        leg: Leg::Yes,
        side: pommarket::gdsm::OrderSide::Buy,
        limit: Decimal::ONE,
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
    assert!(!check_universe_remove_safe("c1", &state).safe_to_remove);

    let mut state2 = EngineState::new(Decimal::from(10_000));
    let mut inv = Inventory::new("c2", "eg", "t");
    inv.yes_shares = Decimal::ONE;
    inv.no_shares = Decimal::ZERO;
    state2.markets.insert("c2".into(), inv);
    assert!(!check_universe_remove_safe("c2", &state2).safe_to_remove);
}

#[test]
fn moderate_snap_with_empty_tape_not_good() {
    let now = 1_700_000_000i64;
    let ev = eval(
        &moderate_snap(now),
        now,
        &paper_10k(),
        &EngineState::new(Decimal::from(10_000)),
        &[],
    );
    assert!(!matches!(ev.tier, Tier::Good | Tier::Excellent));
}
