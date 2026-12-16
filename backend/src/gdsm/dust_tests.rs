//! Dust thresholds and precision (2026-12-12).

use rust_decimal::Decimal;
use std::str::FromStr;

use super::*;
use crate::gdsm::engine::{EngineState, Inventory};

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn state_with(cid: &str, yes: &str, yes_cost: &str, no: &str, no_cost: &str) -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new(cid, "g1", "dust fixture");
    inv.yes_shares = d(yes);
    inv.yes_cost = d(yes_cost);
    inv.no_shares = d(no);
    inv.no_cost = d(no_cost);
    st.markets.insert(cid.into(), inv);
    st
}

#[test]
fn precision_boundaries() {
    let one = ENGINE_MIN_ORDER_SHARES;
    assert!(is_dust(d("0.01"), one));
    assert!(is_dust(d("0.99"), one));
    assert!(!is_dust(d("1"), one), "a whole share is tradable");
    assert!(
        !is_dust(d("1.000000"), one),
        "trailing zeros do not change the class"
    );
    assert!(
        !is_dust(d("0.99999995"), one),
        "within 1e-7 of the minimum counts as the minimum"
    );
    assert!(
        !is_dust(d("0.00000001"), one),
        "below 1e-7 is flat, not dust"
    );
    assert!(!is_dust(Decimal::ZERO, one));
    assert!(is_dust(d("4.99"), d("5")));
    assert!(!is_dust(d("5"), d("5")));
}

#[test]
fn the_minimum_is_the_venue_minimum_when_known_and_never_below_one_share() {
    let mut st = state_with("c1", "0.01", "0.0006", "0", "0");
    assert_eq!(min_tradable_shares(&st, "c1", Leg::No), d("1"));
    st.venue_min_order.insert(leg_key("c1", Leg::No), d("5"));
    assert_eq!(min_tradable_shares(&st, "c1", Leg::No), d("5"));
    assert_eq!(
        min_tradable_shares(&st, "c1", Leg::Yes),
        d("1"),
        "per leg: the YES minimum was not read"
    );
    st.venue_min_order.insert(leg_key("c1", Leg::Yes), d("0.1"));
    assert_eq!(
        min_tradable_shares(&st, "c1", Leg::Yes),
        d("1"),
        "the engine still orders whole shares"
    );
}

#[test]
fn a_0_01_share_yes_residual_is_dust() {
    let st = state_with("c1", "100.01", "6.0006", "100", "59.50");
    assert_eq!(
        residual_dust(&st, "c1"),
        Some((Leg::Yes, d("0.01"), d("1")))
    );
    assert!(completes_only_dust(&st, "c1", Leg::No));
    assert!(!completes_only_dust(&st, "c1", Leg::Yes));
}

#[test]
fn a_no_residual_is_dust_the_same_way() {
    let st = state_with("c1", "40", "36", "40.5", "4.05");
    assert_eq!(residual_dust(&st, "c1"), Some((Leg::No, d("0.5"), d("1"))));
}

#[test]
fn below_the_venue_minimum_is_dust_above_it_is_not() {
    let mut st = state_with("c1", "3", "0.75", "0", "0");
    assert_eq!(
        residual_dust(&st, "c1"),
        None,
        "3 whole shares with no venue minimum: tradable"
    );
    st.venue_min_order.insert(leg_key("c1", Leg::No), d("5"));
    assert_eq!(residual_dust(&st, "c1"), Some((Leg::Yes, d("3"), d("5"))));
    let mut big = state_with("c1", "12", "3", "0", "0");
    big.venue_min_order.insert(leg_key("c1", Leg::No), d("5"));
    assert_eq!(
        residual_dust(&big, "c1"),
        None,
        "12 shares is a meaningful position"
    );
}

#[test]
fn flat_balanced_and_unknown_markets_have_no_dust() {
    let flat = state_with("c1", "0", "0", "0", "0");
    assert_eq!(residual_dust(&flat, "c1"), None);
    let balanced = state_with("c1", "50", "20", "50", "28");
    assert_eq!(residual_dust(&balanced, "c1"), None);
    assert_eq!(residual_dust(&flat, "other"), None);
}
