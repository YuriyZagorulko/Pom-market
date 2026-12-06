//! Catalog-based replay fingerprints (no Parquet tape load).

use crate::historical_backtest::{
    idempotency_key, segment_shas_for_filter, Catalog, Contribution, EventFilter, RunSpec,
};

pub fn fingerprint_from_catalog(
    catalog: &Catalog,
    spec: &RunSpec,
    filter: &EventFilter,
) -> Result<String, String> {
    let shas = segment_shas_for_filter(catalog, filter);
    if shas.is_empty() {
        return Err("no sealed archive segments match this replay window".into());
    }
    Ok(idempotency_key(spec, &shas))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::{paper_10k, QuoteMode, SimMode};
    use crate::historical_backtest::{MarketSpec, RunSpec};
    use rust_decimal::Decimal;
    use std::collections::BTreeMap;
    use std::str::FromStr;

    #[test]
    fn fingerprint_uses_catalog_segments_not_parquet() {
        let mut catalog = Catalog::default();
        catalog.indexed = true;
        catalog.segments.insert(
            "provider=p/cond=c/dataset=l2_capture/seg.parquet".into(),
            crate::historical_backtest::SegmentEntry {
                path: "provider=p/cond=c/dataset=l2_capture/seg.parquet".into(),
                provider: "polymarket_clob".into(),
                dataset: "l2_capture".into(),
                sha256: "abc".repeat(21) + "a",
                rows: 10,
                gaps: 0,
                status: "sealed".into(),
                confirmed: true,
                manifest_ok: true,
                schema: "clob-capture-1".into(),
                bytes: 1,
                modified_ms: 0,
                data_start_ms: Some(0),
                data_end_ms: Some(10_000),
                contributions: vec![Contribution {
                    condition_id: "cond-1".into(),
                    token_id: "tok".into(),
                    events: 10,
                    books: 8,
                    trades: 2,
                    gaps: 0,
                    min_ts_ms: Some(0),
                    max_ts_ms: Some(10_000),
                }],
                content_verified: false,
                verified_at_ms: None,
            },
        );
        catalog.markets = BTreeMap::new();
        let mut filter = EventFilter::default();
        filter.conditions = vec!["cond-1".into()];
        let spec = RunSpec {
            capital: Decimal::from_str("1000").unwrap(),
            markets: vec![MarketSpec {
                condition_id: "cond-1".into(),
                yes_token: "y".into(),
                no_token: "n".into(),
                title: "t".into(),
                event_group: "cond-1".into(),
                end_ts: 9_999_999,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: paper_10k(),
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: crate::historical_backtest::ReplayIntegrityMode::GapAware,
        };
        let fp = fingerprint_from_catalog(&catalog, &spec, &filter).unwrap();
        assert_eq!(fp.len(), 64);
    }
}
