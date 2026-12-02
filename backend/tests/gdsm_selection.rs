//! Integration tests for GDSM Market Selection (pure evaluation; no Gamma/CLOB network).

use pommarket::gdsm::{
    evaluate_candidate, friction, pair_ok, paper_10k, resting_pair_economics, EngineState, EvaluateInput, Regime,
    Tier,
};
use pommarket::gdsm::fixtures::{moderate_snap, rejected_thin_snap, rich_snap};
use pommarket::gdsm::ListedMarket;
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

#[test]
fn economics_parity_resting_pair() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let snap = rich_snap(now);
    let state = EngineState::new(Decimal::from(10_000));
    let econ = resting_pair_economics(&snap, &cfg, &state, Regime::Quiet);
    let yb = econ.yes_bid.unwrap();
    let nb = econ.no_bid.unwrap();
    assert_eq!(econ.friction, friction(&cfg, yb, nb));
    assert_eq!(econ.pair_ok, pair_ok(&cfg, yb, nb));
    let all_in = yb + nb + econ.friction;
    assert_eq!(econ.all_in_resting, Some(all_in));
    assert_eq!(econ.net_edge, Some(Decimal::ONE - all_in));
}

#[test]
fn tier_examples_excellent_good_rejected() {
    let now = 1_700_000_000i64;
    let cfg = paper_10k();
    let state = EngineState::new(Decimal::from(10_000));
    let universe: Vec<ListedMarket> = vec![];

    let excellent = evaluate_candidate(EvaluateInput {
        market: &listed(&rich_snap(now)),
        snap: Some(&rich_snap(now)),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe: &universe,
        now,
    });
    assert!(matches!(excellent.tier, Tier::Excellent | Tier::Good));
    assert!(excellent.pair_ok);

    let rejected = evaluate_candidate(EvaluateInput {
        market: &listed(&rejected_thin_snap(now)),
        snap: Some(&rejected_thin_snap(now)),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe: &universe,
        now,
    });
    assert_eq!(rejected.tier, Tier::Rejected);
    assert!(rejected.hard_reject);

    let moderate = evaluate_candidate(EvaluateInput {
        market: &listed(&moderate_snap(now)),
        snap: Some(&moderate_snap(now)),
        snap_miss: None,
        cfg: &cfg,
        state: &state,
        universe: &universe,
        now,
    });
    assert!(moderate.score.is_some() || moderate.hard_reject);
}
