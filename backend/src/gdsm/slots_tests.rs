//! Slot occupancy scenarios (2026-12-12). Numbers in the test names refer to the twelve
//! required cases of the slot-management fix.

use std::collections::BTreeMap;
use std::str::FromStr;

use rust_decimal::Decimal;

use super::*;
use crate::gdsm::dust::leg_key;
use crate::gdsm::engine::{
    mark_market_closed, step, EngineState, Inventory, Leg, MarketSnap, OrderSide, OrderStatus,
    PendingReplace, QuoteMode, RestingOrder, SimMode, StepInput,
};
use crate::gdsm::resolution::record_resolution;
use crate::gdsm::selection::fixtures::rich_snap;
use crate::gdsm::{paper_10k, paper_strategy_defaults};

const T0: i64 = 1_800_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn held(st: &mut EngineState, cid: &str, yes: &str, no: &str) {
    let mut inv = Inventory::new(cid, &format!("g-{cid}"), "slot fixture");
    inv.yes_shares = d(yes);
    inv.yes_cost = d(yes) * d("0.10");
    inv.no_shares = d(no);
    inv.no_cost = d(no) * d("0.80");
    inv.first_fill_ts = Some(T0 - 3600);
    st.markets.insert(cid.into(), inv);
}

fn order(st: &mut EngineState, cid: &str, status: OrderStatus, placed: i64) {
    let n = st.orders.len();
    st.orders.push(RestingOrder {
        id: format!("ord-{cid}-{n}"),
        condition_id: cid.into(),
        leg: Leg::Yes,
        side: OrderSide::Buy,
        limit: d("0.10"),
        original_shares: d("100"),
        reserved_usd: d("10"),
        status,
        placed_ts: placed,
        updated_at: placed,
        ..Default::default()
    });
}

fn with_occupied(n: usize) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    for i in 0..n {
        order(&mut st, &format!("m{i:02}"), OrderStatus::Open, T0 - 60);
    }
    st
}

fn snap(now: i64, id: &str) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = id.into();
    s.yes_token = format!("{id}-yes");
    s.no_token = format!("{id}-no");
    s.book_ts = now;
    s.jump = Decimal::ZERO;
    s.volatility = d("0.01");
    s
}

fn run(st: &mut EngineState, cfg: &crate::gdsm::GdsmConfig, now: i64, snaps: &[MarketSnap]) {
    step(
        st,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: cfg,
            snaps,
        },
    );
}

fn live_buy(st: &EngineState, cid: &str) -> bool {
    st.orders
        .iter()
        .any(|o| o.condition_id == cid && o.side == OrderSide::Buy && o.live())
}

// --------------------------------------------------------------------------- admission

#[test]
fn s01_sixteen_occupied_slots_leave_room_for_a_new_market() {
    use crate::gdsm::selection::{admission_action, AdmissionAction, AdmissionState, PreEntry};
    let mut st = with_occupied(16);
    // Four universe entries that hold nothing and have been idle past the grace: no slot.
    let mut admitted = BTreeMap::new();
    let mut universe: Vec<String> = (0..16).map(|i| format!("m{i:02}")).collect();
    for i in 16..20 {
        let id = format!("idle{i}");
        admitted.insert(id.clone(), T0 - IDLE_SLOT_RELEASE_SECS - 1);
        universe.push(id);
    }
    // A resolved market and a dust residual are kept, also without a slot.
    held(&mut st, "resolved", "0", "121");
    mark_market_closed(&mut st, "resolved", T0 - 100);
    record_resolution(&mut st, "resolved", Leg::Yes, "test", T0 - 50);
    held(&mut st, "dust", "0.01", "0");
    st.markets.get_mut("dust").unwrap().merged_shares = d("100");
    universe.push("resolved".into());
    universe.push("dust".into());
    let usage = slot_usage(&st, universe.iter().map(String::as_str), &admitted, T0);
    assert_eq!(usage.occupied.len(), 16);
    assert_eq!(usage.reserved.len(), 0);
    assert_eq!(usage.idle_due.len(), 4);
    assert_eq!(
        usage.kept_without_slot,
        vec!["resolved".to_string(), "dust".to_string()]
    );
    assert_eq!(usage.used(), 16);
    assert_eq!(usage.free(20), Some(4));
    let state = AdmissionState::with_slots(universe.len(), usage.used(), 8, 20);
    assert_eq!(
        admission_action("new", PreEntry::Ready, &state),
        AdmissionAction::Enter,
        "22 universe entries, 16 real slots: a qualifying market is admitted"
    );
}

#[test]
fn s02_twenty_occupied_slots_refuse_the_twenty_first() {
    use crate::gdsm::selection::{admission_action, AdmissionAction, AdmissionState, PreEntry};
    let st = with_occupied(20);
    let universe: Vec<String> = (0..20).map(|i| format!("m{i:02}")).collect();
    let usage = slot_usage(
        &st,
        universe.iter().map(String::as_str),
        &BTreeMap::new(),
        T0,
    );
    assert_eq!(usage.used(), 20);
    let state = AdmissionState::with_slots(20, usage.used(), 8, 20);
    assert_eq!(
        admission_action("m20", PreEntry::Ready, &state),
        AdmissionAction::Skip("max_concurrent_markets")
    );
}

#[test]
fn s11_admissions_within_one_scan_cannot_pass_the_cap() {
    use crate::gdsm::selection::{
        admission_action, claim_admission, AdmissionAction, AdmissionState, PreEntry,
    };
    let st = with_occupied(17);
    let ids: Vec<String> = (0..17).map(|i| format!("m{i:02}")).collect();
    let usage = slot_usage(&st, ids.iter().map(String::as_str), &BTreeMap::new(), T0);
    assert_eq!(usage.used(), 17);
    let dup = slot_usage(&st, ["idle", "idle", "idle"], &BTreeMap::new(), T0);
    assert_eq!(
        dup.reserved,
        vec!["idle".to_string()],
        "a repeated id is reserved once"
    );
    let mut state = AdmissionState::with_slots(17, usage.used(), 50, 20);
    let mut entered = 0;
    for i in 0..10 {
        let id = format!("cand{i}");
        if admission_action(&id, PreEntry::Ready, &state) == AdmissionAction::Enter {
            assert!(claim_admission(&mut state, &id));
            entered += 1;
        }
    }
    assert_eq!(entered, 3, "17 occupied + 3 reserved admissions = 20");
    assert_eq!(state.slots_used, 20);
}

#[test]
fn s11_a_just_admitted_market_is_reserved_not_free() {
    let st = with_occupied(19);
    let mut universe: Vec<&str> = Vec::new();
    let ids: Vec<String> = (0..19).map(|i| format!("m{i:02}")).collect();
    universe.extend(ids.iter().map(String::as_str));
    universe.push("fresh");
    let mut admitted = BTreeMap::new();
    admitted.insert("fresh".to_string(), T0 - 600);
    let usage = slot_usage(&st, universe.iter().copied(), &admitted, T0);
    assert_eq!(usage.reserved, vec!["fresh".to_string()]);
    assert_eq!(
        usage.used(),
        20,
        "a fresh entry keeps its slot during the grace"
    );
    // Unknown admission time and no activity: reserved, never released blind.
    let usage = slot_usage(&st, universe.iter().copied(), &BTreeMap::new(), T0);
    assert_eq!(usage.reserved, vec!["fresh".to_string()]);
    assert!(!idle_release_due(
        &st,
        "fresh",
        None,
        T0 + 10 * IDLE_SLOT_RELEASE_SECS
    ));
}

// --------------------------------------------------------------------------- resolved / dust

#[test]
fn s03_a_resolved_market_takes_no_slot_and_keeps_its_accounting() {
    let mut st = EngineState::new(d("10000"));
    held(&mut st, "c1", "0", "121");
    st.capital.invested = d("96.8");
    assert!(
        occupies_slot(&st, "c1"),
        "an open one-sided position occupies a slot"
    );
    mark_market_closed(&mut st, "c1", T0);
    assert!(!occupies_slot(&st, "c1"), "closed: nothing can be traded");
    record_resolution(&mut st, "c1", Leg::Yes, "test", T0 + 1);
    assert!(!occupies_slot(&st, "c1"));
    assert_eq!(occupied_count(&st), 0);
    let inv = &st.markets["c1"];
    assert_eq!(inv.no_shares, d("121"), "shares untouched");
    assert_eq!(st.capital.invested, d("96.8"), "capital untouched");
    assert!(
        st.resolved_markets.contains_key("c1"),
        "valuation record kept"
    );
    assert!(
        crate::gdsm::rotation::removal_blocker(&st, "c1").is_some(),
        "a market with shares is never removed: it stays for accounting"
    );
}

#[test]
fn s04_s05_dust_takes_no_slot_and_its_history_is_kept() {
    let mut st = EngineState::new(d("10000"));
    held(&mut st, "c1", "100.01", "100");
    st.markets.get_mut("c1").unwrap().merged_shares = d("0");
    // Merge the 100 pairs the way the engine books it, leaving the 0.01 YES residual.
    {
        let inv = st.markets.get_mut("c1").unwrap();
        inv.yes_shares = d("0.01");
        inv.yes_cost = d("0.0006");
        inv.no_shares = d("0");
        inv.no_cost = d("0");
        inv.merged_shares = d("100");
    }
    st.venue_min_order.insert(leg_key("c1", Leg::No), d("5"));
    assert!(!position_needs_trading(&st, "c1"));
    assert!(!occupies_slot(&st, "c1"));
    let inv = &st.markets["c1"];
    assert_eq!(inv.yes_shares, d("0.01"), "dust shares stay booked");
    assert_eq!(inv.yes_cost, d("0.0006"), "dust cost stays booked");
    assert_eq!(inv.merged_shares, d("100"), "merge history kept");
    assert!(
        !is_empty_entry(&st, "c1"),
        "a dust market is kept, never released as an empty entry"
    );
    // The same residual above the minimum order is a real position and occupies a slot.
    st.markets.get_mut("c1").unwrap().yes_shares = d("12");
    assert!(occupies_slot(&st, "c1"));
}

#[test]
fn s04_a_dust_market_needs_a_free_slot_to_open_a_new_order() {
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 1;
    let mut st = EngineState::new(d("10000"));
    held(&mut st, "dust", "0.38", "0");
    st.venue_min_order.insert(leg_key("dust", Leg::No), d("5"));
    run(&mut st, &cfg, T0, &[snap(T0, "fresh")]);
    assert!(
        live_buy(&st, "fresh"),
        "the dust market did not hold the only slot"
    );
}

#[test]
fn s04_engine_lets_a_new_market_in_when_a_resolved_market_holds_shares() {
    let mut cfg = paper_10k();
    cfg.max_concurrent_markets = 1;
    let mut st = EngineState::new(d("10000"));
    held(&mut st, "resolved", "0", "121");
    mark_market_closed(&mut st, "resolved", T0 - 10);
    record_resolution(&mut st, "resolved", Leg::Yes, "test", T0 - 5);
    run(&mut st, &cfg, T0, &[snap(T0, "fresh")]);
    assert!(live_buy(&st, "fresh"));
}

// --------------------------------------------------------------------------- idle entries

#[test]
fn s06_an_empty_entry_is_released_only_after_the_grace() {
    let st = EngineState::new(d("10000"));
    let admitted = Some(T0);
    assert!(is_empty_entry(&st, "idle"));
    assert!(!idle_release_due(
        &st,
        "idle",
        admitted,
        T0 + IDLE_SLOT_RELEASE_SECS - 1
    ));
    assert!(idle_release_due(
        &st,
        "idle",
        admitted,
        T0 + IDLE_SLOT_RELEASE_SECS
    ));
}

#[test]
fn s06_recent_activity_restarts_the_idle_clock() {
    let mut st = EngineState::new(d("10000"));
    order(&mut st, "idle", OrderStatus::Cancelled, T0);
    st.orders[0].cancel_effective_ts = Some(T0 + 5_000);
    st.orders[0].updated_at = T0 + 5_000;
    assert_eq!(last_activity(&st, "idle"), Some(T0 + 5_000));
    assert!(!idle_release_due(
        &st,
        "idle",
        Some(T0),
        T0 + IDLE_SLOT_RELEASE_SECS + 10
    ));
    assert!(idle_release_due(
        &st,
        "idle",
        Some(T0),
        T0 + 5_000 + IDLE_SLOT_RELEASE_SECS
    ));
}

// --------------------------------------------------------------------------- still occupied

#[test]
fn s07_an_open_position_occupies_a_slot() {
    let mut st = EngineState::new(d("10000"));
    held(&mut st, "c1", "358.57", "0");
    assert!(occupies_slot(&st, "c1"));
    assert!(!is_empty_entry(&st, "c1"));
    held(&mut st, "c2", "50", "50");
    assert!(
        occupies_slot(&st, "c2"),
        "a matched pair waiting for its merge"
    );
}

#[test]
fn s08_live_orders_occupy_a_slot_including_cancels_in_grace() {
    for status in [
        OrderStatus::Open,
        OrderStatus::Partial,
        OrderStatus::CancelPending,
        OrderStatus::PendingSubmission,
    ] {
        let mut st = EngineState::new(d("10000"));
        order(&mut st, "c1", status, T0);
        assert!(occupies_slot(&st, "c1"), "{status:?}");
    }
    let mut st = EngineState::new(d("10000"));
    st.pending_replaces.push(PendingReplace {
        condition_id: "c1".into(),
        leg: Leg::Yes,
        limit: d("0.1"),
        queued_ts: T0,
        target_shares: None,
        replaces_order_id: None,
    });
    assert!(occupies_slot(&st, "c1"), "a queued replace keeps the slot");
}

#[test]
fn s09_cancelling_the_last_order_and_closing_the_position_free_the_slot() {
    let mut st = EngineState::new(d("10000"));
    order(&mut st, "c1", OrderStatus::Open, T0);
    assert_eq!(occupied_count(&st), 1);
    st.orders[0].status = OrderStatus::Cancelled;
    assert_eq!(occupied_count(&st), 0, "cancel effective: slot free");
    held(&mut st, "c2", "20", "0");
    assert_eq!(occupied_count(&st), 1);
    st.markets.get_mut("c2").unwrap().no_shares = d("20");
    assert_eq!(occupied_count(&st), 1, "pair before merge still occupies");
    {
        let inv = st.markets.get_mut("c2").unwrap();
        inv.yes_shares = d("0");
        inv.no_shares = d("0");
        inv.merged_shares = d("20");
    }
    assert_eq!(occupied_count(&st), 0, "merged flat: slot free");
}

#[test]
fn s10_counting_twice_is_stable_and_never_negative() {
    let mut st = with_occupied(3);
    // The same market reached through inventory, an order and a replace counts once.
    held(&mut st, "m00", "10", "0");
    st.pending_replaces.push(PendingReplace {
        condition_id: "m00".into(),
        leg: Leg::No,
        limit: d("0.8"),
        queued_ts: T0,
        target_shares: None,
        replaces_order_id: None,
    });
    assert_eq!(occupied_count(&st), 3);
    assert_eq!(
        occupied_count(&st),
        3,
        "pure: a second evaluation changes nothing"
    );
    let usage = slot_usage(&st, ["m00", "m00", "m01"], &BTreeMap::new(), T0);
    assert_eq!(
        usage.used(),
        3,
        "a repeated universe id is not counted twice"
    );
    mark_market_closed(&mut st, "m00", T0);
    assert!(
        !mark_market_closed(&mut st, "m00", T0 + 1),
        "closing twice is a no-op"
    );
    assert_eq!(occupied_count(&st), 2);
}

// --------------------------------------------------------------------------- unchanged

#[test]
fn s11_engine_cap_holds_at_twenty() {
    let cfg = paper_10k();
    assert_eq!(cfg.max_concurrent_markets, 20);
    let mut st = with_occupied(20);
    run(&mut st, &cfg, T0, &[snap(T0, "twenty-first")]);
    assert!(!live_buy(&st, "twenty-first"));
    assert_eq!(occupied_count(&st), 20);
}

#[test]
fn s12_the_profile_sizes_its_slots_from_the_limits() {
    let creation = paper_strategy_defaults();
    // Slots: what the total limit funds at one order per market.
    let order = creation.max_clip_usd;
    assert_eq!(
        Decimal::from(creation.max_concurrent_markets),
        (creation.max_unpaired_total_usd / order)
            .floor()
            .min((creation.max_deployed_usd / (order * d("2"))).floor())
    );
    assert_eq!(creation.max_concurrent_markets, 42);
    assert_eq!(creation.maker_quoting.waiting_max_markets, 21);
    assert_eq!(creation.max_open_orders, 3 * 42);
    assert_eq!(creation.technical_max_markets, Some(84));
    assert_eq!(paper_10k().max_open_orders, 40);
    for cfg in [paper_10k(), creation] {
        assert_eq!(cfg.max_pair_cost, d("0.98"));
        assert_eq!(cfg.min_net_edge, d("0.01"));
        assert_eq!(cfg.min_depth_usd, d("50"));
        assert_eq!(cfg.min_liquidity_usd, d("500"));
        assert_eq!(cfg.max_spread, d("0.06"));
        assert_eq!(cfg.max_unpaired_per_market_usd, d("500"));
        assert_eq!(cfg.max_unpaired_total_usd, d("2100"));
        assert_eq!(
            crate::gdsm::engine::max_second_leg_price(&cfg, d("0.29")),
            Some(d("0.69")),
            "second-leg target is still 0.98 - average"
        );
    }
    assert_eq!(
        paper_strategy_defaults().market_rotation.exclude_est_days,
        30
    );
}
