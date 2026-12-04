//! Universe listing metadata merge (Gamma → persisted universe).

use super::super::store::ListedMarket;

/// Updates expiration/close flags when Gamma rediscovery has newer data.
/// Never overwrites `end_ts` with zero or negative values.
pub fn merge_listing_metadata(existing: &mut ListedMarket, fresh: &ListedMarket) {
    if fresh.end_ts > 0 {
        existing.end_ts = fresh.end_ts;
    }
    if fresh.closed {
        existing.closed = true;
    }
    if !fresh.title.trim().is_empty() {
        existing.title = fresh.title.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(cid: &str, end: i64, closed: bool) -> ListedMarket {
        ListedMarket {
            condition_id: cid.into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            end_ts: end,
            tags: vec![],
            neg_risk: false,
            closed,
        }
    }

    #[test]
    fn end_ts_updates_when_gamma_changes() {
        let mut u = m("c1", 1_000, false);
        merge_listing_metadata(&mut u, &m("c1", 2_000, false));
        assert_eq!(u.end_ts, 2_000);
    }

    #[test]
    fn zero_end_ts_does_not_wipe() {
        let mut u = m("c1", 5_000, false);
        merge_listing_metadata(&mut u, &m("c1", 0, false));
        assert_eq!(u.end_ts, 5_000);
    }

    #[test]
    fn closed_flag_propagates() {
        let mut u = m("c1", 5_000, false);
        merge_listing_metadata(&mut u, &m("c1", 5_000, true));
        assert!(u.closed);
    }
}
