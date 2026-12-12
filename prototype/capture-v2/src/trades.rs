//! Trade identity across the socket and the historical API.
//!
//! Rows that share a canonical key stay as separate events. Grouping does
//! not delete either provenance.

use std::collections::BTreeMap;

use crate::event::{format_decimal, parse_decimal, CaptureEvent};

/// Present only when the row has a transaction hash plus the fields that
/// distinguish two fills inside that transaction. Price and size alone are
/// not an identity.
pub fn canonical_key(event: &CaptureEvent) -> Option<String> {
    let tx = event.transaction_hash.as_deref()?.trim();
    if tx.is_empty() {
        return None;
    }
    let token = event.token_id.as_deref().unwrap_or("");
    let wallet = event.wallet_address.as_deref().unwrap_or("");
    let side = event.side.as_deref().unwrap_or("");
    let price = event
        .price
        .as_deref()
        .and_then(parse_decimal)
        .map(format_decimal)
        .unwrap_or_default();
    let size = event
        .size
        .as_deref()
        .and_then(parse_decimal)
        .map(format_decimal)
        .unwrap_or_default();
    let when = event.timestamp_exchange_ms.unwrap_or(0);
    if token.is_empty()
        || wallet.is_empty()
        || side.is_empty()
        || price.is_empty()
        || size.is_empty()
    {
        return None;
    }
    Some(format!(
        "{tx}|{token}|{wallet}|{side}|{price}|{size}|{when}"
    ))
}

pub fn group(events: &[CaptureEvent]) -> BTreeMap<String, Vec<&CaptureEvent>> {
    let mut out = BTreeMap::new();
    for event in events {
        if let Some(key) = canonical_key(event) {
            out.entry(key).or_insert_with(Vec::new).push(event);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(source: &str, provenance: &str, tx: &str, size: &str) -> CaptureEvent {
        let mut event = CaptureEvent::skeleton(source, "trade", source, 50);
        event.provenance = provenance.into();
        event.transaction_hash = Some(tx.into());
        event.token_id = Some("tok".into());
        event.wallet_address = Some("0xabc".into());
        event.side = Some("BUY".into());
        event.price = Some("0.30".into());
        event.size = Some(size.into());
        event.timestamp_exchange_ms = Some(1_000);
        event
    }

    #[test]
    fn the_same_fill_from_two_sources_keeps_both_provenances() {
        let ws = row("clob_ws", "OBSERVED", "0xtx", "1.5");
        let api = row(
            "data_api_v2_trades:taker_only=true",
            "BACKFILLED",
            "0xtx",
            "1.50",
        );
        let events = [ws, api];
        let grouped = group(&events);
        let rows = grouped.values().next().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].provenance, "OBSERVED");
        assert_eq!(rows[1].provenance, "BACKFILLED");
    }

    #[test]
    fn a_different_size_in_the_same_transaction_is_a_different_trade() {
        let left = row("data_api_v2", "BACKFILLED", "0xtx", "1");
        let right = row("data_api_v2", "BACKFILLED", "0xtx", "2");
        assert_ne!(canonical_key(&left), canonical_key(&right));
        assert_eq!(group(&[left, right]).len(), 2);
    }

    #[test]
    fn a_print_without_a_wallet_is_not_collapsed_onto_a_wallet_row() {
        let mut print = row("clob_ws", "OBSERVED", "0xtx", "1");
        print.wallet_address = None;
        let api = row("data_api_v2", "BACKFILLED", "0xtx", "1");
        assert!(canonical_key(&print).is_none());
        assert_eq!(group(&[print, api]).len(), 1);
    }
}
