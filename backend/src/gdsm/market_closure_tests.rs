//! Authoritative closure classification (2026-12-12). Bodies follow the CLOB
//! `GET /markets/{condition_id}` shape observed for the resolved market in the 14 h audit.

use serde_json::json;

use super::*;
use crate::gdsm::engine::Leg;

const CID: &str = "0xc0c24c633a75fbb7573935e5742d18d0c2fec025c18905878ee0f011f74b8f87";

fn body(closed: bool, accepting: bool, yes_winner: bool, no_winner: bool) -> serde_json::Value {
    json!({
        "condition_id": CID,
        "question": "Moscow air traffic suspended by December 31?",
        "closed": closed,
        "active": true,
        "accepting_orders": accepting,
        "enable_order_book": accepting,
        "tokens": [
            {"token_id": "1", "outcome": "Yes", "price": if yes_winner {1} else {0}, "winner": yes_winner},
            {"token_id": "2", "outcome": "No", "price": if no_winner {1} else {0}, "winner": no_winner},
        ],
    })
}

#[test]
fn resolved_yes_market_is_closed_with_the_yes_winner() {
    let v = classify_clob_market(CID, &body(true, false, true, false));
    assert_eq!(
        v,
        MarketClosure::Closed {
            winner: Some(Leg::Yes)
        }
    );
    assert_eq!(v.label(), "resolved");
}

#[test]
fn resolved_no_market_is_closed_with_the_no_winner() {
    let v = classify_clob_market(CID, &body(true, false, false, true));
    assert_eq!(
        v,
        MarketClosure::Closed {
            winner: Some(Leg::No)
        }
    );
}

#[test]
fn permanently_closed_market_without_a_winner_is_closed() {
    let v = classify_clob_market(CID, &body(true, false, false, false));
    assert_eq!(v, MarketClosure::Closed { winner: None });
    assert_eq!(v.label(), "closed");
}

#[test]
fn an_open_market_is_open_even_when_its_book_404s() {
    // The book endpoint answering 404 is not part of this decision at all: only metadata is.
    assert_eq!(
        classify_clob_market(CID, &body(false, true, false, false)),
        MarketClosure::Open
    );
    // An open market whose order book is paused is still not closed.
    assert_eq!(
        classify_clob_market(CID, &body(false, false, false, false)),
        MarketClosure::Open
    );
}

#[test]
fn a_metadata_404_is_unknown_never_closed() {
    let v = classify_fetch(CID, Err("market HTTP 404 Not Found".into()));
    assert!(matches!(v, MarketClosure::Unknown { .. }));
    assert!(!v.is_closed());
}

#[test]
fn a_temporary_5xx_is_unknown() {
    let v = classify_fetch(CID, Err("market HTTP 503 Service Unavailable".into()));
    assert!(matches!(v, MarketClosure::Unknown { ref reason } if reason.contains("503")));
}

#[test]
fn a_network_timeout_is_unknown() {
    let v = classify_fetch(CID, Err("timed out after 15s".into()));
    assert!(matches!(v, MarketClosure::Unknown { .. }));
}

#[test]
fn closed_while_still_accepting_orders_is_not_trusted() {
    let v = classify_clob_market(CID, &body(true, true, false, false));
    assert!(matches!(v, MarketClosure::Unknown { .. }));
}

#[test]
fn malformed_or_foreign_metadata_is_unknown() {
    assert!(matches!(
        classify_clob_market(CID, &json!([])),
        MarketClosure::Unknown { .. }
    ));
    assert!(matches!(
        classify_clob_market(CID, &json!({ "closed": true, "accepting_orders": false })),
        MarketClosure::Unknown { .. }
    ));
    let mut other = body(true, false, true, false);
    other["condition_id"] = json!("0xdeadbeef");
    assert!(matches!(
        classify_clob_market(CID, &other),
        MarketClosure::Unknown { .. }
    ));
    let mut missing = body(true, false, true, false);
    missing.as_object_mut().unwrap().remove("closed");
    assert!(matches!(
        classify_clob_market(CID, &missing),
        MarketClosure::Unknown { .. }
    ));
}

#[test]
fn two_winners_report_no_winner_but_still_closed() {
    let v = classify_clob_market(CID, &body(true, false, true, true));
    assert_eq!(v, MarketClosure::Closed { winner: None });
}

#[test]
fn classification_is_stable_across_repeated_calls() {
    let b = body(true, false, true, false);
    let first = classify_fetch(CID, Ok(b.clone()));
    for _ in 0..5 {
        assert_eq!(classify_fetch(CID, Ok(b.clone())), first);
    }
}
