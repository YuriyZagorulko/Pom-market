//! Per-user market data preferences, shared Parquet retention, and metrics.
//! Physical files stay one copy per public market. A user preference never deletes
//! a segment that another user still needs.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde::Serialize;

pub const SUPPORTED_KINDS: &[&str] = &[
    "book",
    "price_change",
    "last_trade_price",
    "best_bid_ask",
    "tick_size_change",
    "new_market",
    "market_resolved",
];

pub const RETENTION_CHOICES: &[i32] = &[7, 30, 60, 90, 180];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentFate {
    Keep,
    Delete,
    Repack,
}

#[derive(Clone, Debug)]
pub struct SegmentSpan {
    pub id: String,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub status: String,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct RetentionPolicy {
    pub days: Option<i32>,
    pub auto_delete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Measured<T: Serialize> {
    pub value: Option<T>,
    pub quality: &'static str,
    pub source: &'static str,
    pub method: &'static str,
    pub limit: &'static str,
}

pub fn kind_catalog() -> Vec<(&'static str, &'static str)> {
    vec![
        ("book", "Order book snapshots from the public market channel"),
        ("price_change", "Level updates. This stream also carries the changed price and, when the exchange sends them, best bid and best ask"),
        ("last_trade_price", "Public trades"),
        ("best_bid_ask", "Best bid and best ask events"),
        ("tick_size_change", "Tick size metadata"),
        ("new_market", "Market metadata events"),
        ("market_resolved", "Resolution events"),
    ]
}

pub fn normalize_kinds(kinds: &[String]) -> Result<BTreeSet<String>, String> {
    if kinds.is_empty() {
        return Err("select at least one supported event".into());
    }
    let mut out = BTreeSet::new();
    for kind in kinds {
        if !SUPPORTED_KINDS.contains(&kind.as_str()) {
            return Err(format!("unsupported event {kind}"));
        }
        out.insert(kind.clone());
    }
    Ok(out)
}

pub fn normalize_retention(days: Option<i32>) -> Result<Option<i32>, String> {
    match days {
        None => Ok(None),
        Some(days) if (1..=3650).contains(&days) => Ok(Some(days)),
        Some(days) => Err(format!("retention {days} days is outside 1..=3650")),
    }
}

pub fn kind_allowed(
    filters: &BTreeMap<String, BTreeSet<String>>,
    condition: &str,
    kind: &str,
) -> bool {
    match filters.get(condition) {
        None => true,
        Some(allowed) => allowed.contains(kind),
    }
}

pub fn fate_for_policy(span: &SegmentSpan, policy: RetentionPolicy, now_ms: i64) -> SegmentFate {
    if span.status == "capturing" || !policy.auto_delete || policy.days.is_none() {
        return SegmentFate::Keep;
    }
    let Some(days) = policy.days else {
        return SegmentFate::Keep;
    };
    let Some(start) = span.start_ms else {
        return SegmentFate::Keep;
    };
    let Some(end) = span.end_ms else {
        return SegmentFate::Keep;
    };
    if end < start {
        return SegmentFate::Keep;
    }
    let cutoff = now_ms.saturating_sub(i64::from(days).saturating_mul(86_400_000));
    if end < cutoff {
        SegmentFate::Delete
    } else if start >= cutoff {
        SegmentFate::Keep
    } else {
        SegmentFate::Repack
    }
}

#[derive(Clone, Debug)]
pub struct WatchlistRetentionPolicy {
    pub retention_enabled: bool,
    pub retention_days: Option<i32>,
    pub max_storage_bytes: Option<i64>,
}

/// Oldest-first deletes for age and storage cap. Never includes `capturing` segments.
pub fn plan_watchlist_retention(
    segments: &[(uuid::Uuid, String, Option<i64>, Option<i64>, i64)],
    policy: &WatchlistRetentionPolicy,
    now_ms: i64,
) -> Vec<uuid::Uuid> {
    let mut to_delete = Vec::new();
    if !policy.retention_enabled {
        return to_delete;
    }
    let age_policy = RetentionPolicy {
        days: policy.retention_days,
        auto_delete: policy.retention_enabled,
    };
    for (id, status, start, end, bytes) in segments {
        if status == "capturing" {
            continue;
        }
        let span = SegmentSpan {
            id: id.to_string(),
            start_ms: *start,
            end_ms: *end,
            status: status.clone(),
            bytes: (*bytes).max(0) as u64,
        };
        if fate_for_policy(&span, age_policy, now_ms) == SegmentFate::Delete {
            to_delete.push(*id);
        }
    }
    let Some(cap) = policy.max_storage_bytes.filter(|c| *c > 0) else {
        return to_delete;
    };
    let mut remaining: Vec<(uuid::Uuid, i64, i64)> = segments
        .iter()
        .filter(|(id, status, _, end, bytes)| {
            status != "capturing" && !to_delete.contains(id) && *bytes > 0 && end.is_some()
        })
        .map(|(id, _, _, end, bytes)| (*id, end.unwrap_or(0), *bytes))
        .collect();
    let mut total: i64 = remaining.iter().map(|(_, _, b)| b).sum();
    if total <= cap {
        return to_delete;
    }
    remaining.sort_by_key(|(_, end, _)| *end);
    for (id, _, bytes) in remaining {
        if total <= cap {
            break;
        }
        if !to_delete.contains(&id) {
            to_delete.push(id);
            total -= bytes;
        }
    }
    to_delete
}

pub fn shared_fate(fates: &[SegmentFate]) -> SegmentFate {
    if fates.is_empty() || fates.iter().any(|fate| *fate == SegmentFate::Keep) {
        SegmentFate::Keep
    } else if fates.iter().any(|fate| *fate == SegmentFate::Repack) {
        SegmentFate::Repack
    } else {
        SegmentFate::Delete
    }
}

pub fn deletion_bytes(fate: SegmentFate, bytes: u64, already_deleted: bool) -> u64 {
    if fate == SegmentFate::Delete && !already_deleted {
        bytes
    } else {
        0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BookQuote {
    pub mid: Measured<Decimal>,
    pub spread: Measured<Decimal>,
    pub spread_ratio: Measured<Decimal>,
    pub imbalance: Measured<Decimal>,
}

fn measured<T: Serialize>(
    value: Option<T>,
    quality: &'static str,
    source: &'static str,
    method: &'static str,
    limit: &'static str,
) -> Measured<T> {
    Measured {
        value,
        quality,
        source,
        method,
        limit,
    }
}

pub fn book_quote(
    best_bid: Option<Decimal>,
    best_ask: Option<Decimal>,
    bid_depth: Option<Decimal>,
    ask_depth: Option<Decimal>,
) -> BookQuote {
    let source = "captured best bid, best ask, and displayed depth";
    let limit = "Shown only when both sides of the required pair are present. This is not a trade forecast.";
    let (spread, mid, ratio, quality) = match (best_bid, best_ask) {
        (Some(bid), Some(ask)) if ask >= bid && bid >= Decimal::ZERO => {
            let spread = ask - bid;
            let mid = (ask + bid) / Decimal::from(2);
            let ratio = if mid > Decimal::ZERO {
                Some(spread / mid)
            } else {
                None
            };
            (Some(spread), Some(mid), ratio, "ok")
        }
        _ => (None, None, None, "insufficient"),
    };
    let imbalance = match (bid_depth, ask_depth) {
        (Some(bid), Some(ask))
            if bid + ask > Decimal::ZERO && bid >= Decimal::ZERO && ask >= Decimal::ZERO =>
        {
            Some((bid - ask) / (bid + ask))
        }
        _ => None,
    };
    BookQuote {
        mid: measured(mid, quality, source, "(best ask + best bid) / 2", limit),
        spread: measured(spread, quality, source, "best ask - best bid", limit),
        spread_ratio: measured(
            ratio,
            if ratio.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            source,
            "spread / mid",
            limit,
        ),
        imbalance: measured(
            imbalance,
            if imbalance.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            source,
            "(bid depth - ask depth) / (bid depth + ask depth)",
            "Requires displayed size on both sides. Hidden size is not included.",
        ),
    }
}

#[derive(Clone, Debug)]
pub struct TradeStats {
    pub volume: Measured<Decimal>,
    pub count: Measured<u64>,
    pub average: Measured<Decimal>,
    pub median: Measured<Decimal>,
    pub largest: Measured<Decimal>,
}

pub fn trade_stats(sizes: &[Decimal]) -> TradeStats {
    let source = "last_trade_price size";
    let method = "sum, count, mean, median, and max of trade sizes";
    let limit = "Requires at least one trade with a size. This is not notional unless price is also present.";
    if sizes.is_empty() || sizes.iter().any(|size| *size < Decimal::ZERO) {
        return TradeStats {
            volume: measured(None, "insufficient", source, method, limit),
            count: measured(None, "insufficient", source, method, limit),
            average: measured(None, "insufficient", source, method, limit),
            median: measured(None, "insufficient", source, method, limit),
            largest: measured(None, "insufficient", source, method, limit),
        };
    }
    let mut ordered = sizes.to_vec();
    ordered.sort();
    let count = ordered.len() as u64;
    let volume = ordered.iter().copied().sum();
    let average = volume / Decimal::from(count);
    let mid = ordered.len() / 2;
    let median = if ordered.len() % 2 == 1 {
        ordered[mid]
    } else {
        (ordered[mid - 1] + ordered[mid]) / Decimal::from(2)
    };
    let largest = *ordered.last().unwrap_or(&Decimal::ZERO);
    TradeStats {
        volume: measured(Some(volume), "ok", source, method, limit),
        count: measured(Some(count), "ok", source, method, limit),
        average: measured(Some(average), "ok", source, method, limit),
        median: measured(Some(median), "ok", source, method, limit),
        largest: measured(Some(largest), "ok", source, method, limit),
    }
}

pub fn realized_volatility(prices: &[Decimal]) -> Measured<Decimal> {
    let source = "successive positive prices from book, price_change, or last_trade_price";
    let method = "sample standard deviation of log returns";
    let limit =
        "Requires at least three positive prices. It is not annualized and it is not a forecast.";
    if prices.len() < 3 || prices.iter().any(|price| *price <= Decimal::ZERO) {
        return measured(None, "insufficient", source, method, limit);
    }
    let returns: Vec<f64> = prices
        .windows(2)
        .filter_map(|pair| {
            let prev = pair[0].to_string().parse::<f64>().ok()?;
            let next = pair[1].to_string().parse::<f64>().ok()?;
            if prev <= 0.0 || next <= 0.0 {
                None
            } else {
                Some((next / prev).ln())
            }
        })
        .collect();
    if returns.len() < 2 {
        return measured(None, "insufficient", source, method, limit);
    }
    let mean = returns.iter().sum::<f64>() / returns.len() as f64;
    let var = returns
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / (returns.len() - 1) as f64;
    let Some(vol) = Decimal::from_f64_retain(var.sqrt()) else {
        return measured(None, "insufficient", source, method, limit);
    };
    measured(Some(vol), "ok", source, method, limit)
}

pub fn coverage(rows: u64, gap_rows: u64) -> Measured<Decimal> {
    let source = "segment manifest row_count and gap_count";
    let method = "rows / (rows + gap rows)";
    let limit = "A manifest gap count is not a reconstructed missing interval.";
    let total = rows.saturating_add(gap_rows);
    if total == 0 {
        return measured(None, "insufficient", source, method, limit);
    }
    measured(
        Some(Decimal::from(rows) / Decimal::from(total)),
        "ok",
        source,
        method,
        limit,
    )
}

pub fn daily_forecast(daily_bytes: &[u64], free_bytes: Option<u64>) -> Measured<u64> {
    let source = "closed segment byte_size grouped by capture date";
    let method = "mean daily bytes, then free space / mean";
    let limit = "Requires at least two days and a free-space reading. It is not a guarantee.";
    if daily_bytes.len() < 2 || free_bytes.is_none() {
        return measured(None, "insufficient", source, method, limit);
    }
    let mean = daily_bytes.iter().sum::<u64>() / daily_bytes.len() as u64;
    if mean == 0 {
        return measured(None, "insufficient", source, method, limit);
    }
    measured(
        free_bytes.map(|free| free / mean),
        "ok",
        source,
        method,
        limit,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: i64, end: i64) -> SegmentSpan {
        SegmentSpan {
            id: "s".into(),
            start_ms: Some(start),
            end_ms: Some(end),
            status: "complete".into(),
            bytes: 10,
        }
    }

    #[test]
    fn retention_keeps_forever_and_overlapping_segments() {
        let now = 100 * 86_400_000;
        let old = span(0, 10);
        assert_eq!(
            fate_for_policy(
                &old,
                RetentionPolicy {
                    days: None,
                    auto_delete: true
                },
                now
            ),
            SegmentFate::Keep
        );
        assert_eq!(
            fate_for_policy(
                &old,
                RetentionPolicy {
                    days: Some(7),
                    auto_delete: false
                },
                now
            ),
            SegmentFate::Keep
        );
        assert_eq!(
            fate_for_policy(
                &old,
                RetentionPolicy {
                    days: Some(7),
                    auto_delete: true
                },
                now
            ),
            SegmentFate::Delete
        );
        let overlap = span(now - 10 * 86_400_000, now - 1);
        assert_eq!(
            fate_for_policy(
                &overlap,
                RetentionPolicy {
                    days: Some(7),
                    auto_delete: true
                },
                now
            ),
            SegmentFate::Repack
        );
        let recent = span(now - 86_400_000, now);
        assert_eq!(
            fate_for_policy(
                &recent,
                RetentionPolicy {
                    days: Some(60),
                    auto_delete: true
                },
                now
            ),
            SegmentFate::Keep
        );
        let mut open = span(0, 10);
        open.status = "capturing".into();
        assert_eq!(
            fate_for_policy(
                &open,
                RetentionPolicy {
                    days: Some(7),
                    auto_delete: true
                },
                now
            ),
            SegmentFate::Keep
        );
    }

    #[test]
    fn watchlist_plan_respects_storage_cap_and_skips_capturing() {
        let now = 1_700_000_000_000_i64;
        let policy = WatchlistRetentionPolicy {
            retention_enabled: true,
            retention_days: None,
            max_storage_bytes: Some(100),
        };
        let id_old = uuid::Uuid::new_v4();
        let id_new = uuid::Uuid::new_v4();
        let id_cap = uuid::Uuid::new_v4();
        let segments = vec![
            (
                id_old,
                "complete".into(),
                Some(now - 10_000),
                Some(now - 9_000),
                80,
            ),
            (
                id_new,
                "complete".into(),
                Some(now - 1_000),
                Some(now - 500),
                80,
            ),
            (id_cap, "capturing".into(), Some(now - 1_000), None, 50),
        ];
        let plan = plan_watchlist_retention(&segments, &policy, now);
        assert_eq!(plan, vec![id_old]);
        assert!(!plan.contains(&id_cap));
        assert!(!plan.contains(&id_new));
    }

    #[test]
    fn watchlist_plan_disabled_returns_empty() {
        let now = 1_700_000_000_000_i64;
        let id = uuid::Uuid::new_v4();
        let segments = vec![(id, "complete".into(), Some(0), Some(now - 1), 1_000_000)];
        let plan = plan_watchlist_retention(
            &segments,
            &WatchlistRetentionPolicy {
                retention_enabled: false,
                retention_days: Some(1),
                max_storage_bytes: Some(1),
            },
            now,
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn watchlist_plan_age_deletes_only_segments_past_window() {
        let day = 86_400_000_i64;
        let now = 100 * day;
        let old = uuid::Uuid::new_v4();
        let recent = uuid::Uuid::new_v4();
        let segments = vec![
            (old, "complete".into(), Some(0), Some(now - 10 * day), 10),
            (
                recent,
                "complete".into(),
                Some(now - day),
                Some(now - 1),
                10,
            ),
        ];
        let plan = plan_watchlist_retention(
            &segments,
            &WatchlistRetentionPolicy {
                retention_enabled: true,
                retention_days: Some(7),
                max_storage_bytes: None,
            },
            now,
        );
        assert_eq!(plan, vec![old]);
        assert!(!plan.contains(&recent));
    }

    #[test]
    fn watchlist_plan_storage_drops_oldest_until_under_cap() {
        let now = 1_700_000_000_000_i64;
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let c = uuid::Uuid::new_v4();
        let segments = vec![
            (
                a,
                "complete".into(),
                Some(now - 3_000),
                Some(now - 2_000),
                40,
            ),
            (
                b,
                "complete".into(),
                Some(now - 2_000),
                Some(now - 1_000),
                40,
            ),
            (c, "complete".into(), Some(now - 1_000), Some(now - 500), 40),
        ];
        let plan = plan_watchlist_retention(
            &segments,
            &WatchlistRetentionPolicy {
                retention_enabled: true,
                retention_days: None,
                max_storage_bytes: Some(80),
            },
            now,
        );
        assert_eq!(plan, vec![a]);
        assert!(!plan.contains(&b));
        assert!(!plan.contains(&c));
    }

    #[test]
    fn watchlist_plan_storage_may_delete_multiple_oldest() {
        let now = 1_700_000_000_000_i64;
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let c = uuid::Uuid::new_v4();
        let segments = vec![
            (
                a,
                "complete".into(),
                Some(now - 3_000),
                Some(now - 2_000),
                40,
            ),
            (
                b,
                "complete".into(),
                Some(now - 2_000),
                Some(now - 1_000),
                40,
            ),
            (c, "complete".into(), Some(now - 1_000), Some(now - 500), 40),
        ];
        let plan = plan_watchlist_retention(
            &segments,
            &WatchlistRetentionPolicy {
                retention_enabled: true,
                retention_days: None,
                max_storage_bytes: Some(50),
            },
            now,
        );
        assert_eq!(plan, vec![a, b]);
        assert!(!plan.contains(&c));
    }

    #[test]
    fn one_user_cannot_delete_a_segment_another_user_keeps() {
        assert_eq!(
            shared_fate(&[SegmentFate::Delete, SegmentFate::Keep]),
            SegmentFate::Keep
        );
        assert_eq!(
            shared_fate(&[SegmentFate::Delete, SegmentFate::Repack]),
            SegmentFate::Repack
        );
        assert_eq!(
            shared_fate(&[SegmentFate::Delete, SegmentFate::Delete]),
            SegmentFate::Delete
        );
        assert_eq!(shared_fate(&[]), SegmentFate::Keep);
        assert_eq!(deletion_bytes(SegmentFate::Delete, 10, true), 0);
        assert_eq!(deletion_bytes(SegmentFate::Delete, 10, false), 10);
    }

    #[test]
    fn unknown_event_kinds_are_rejected_and_filters_do_not_hide_other_markets() {
        assert!(normalize_kinds(&["book".into(), "last_trade_price".into()]).is_ok());
        assert!(normalize_kinds(&["trades_archive".into()]).is_err());
        let mut filters = BTreeMap::new();
        filters.insert("0xabc".into(), BTreeSet::from(["book".into()]));
        assert!(!kind_allowed(&filters, "0xabc", "last_trade_price"));
        assert!(kind_allowed(&filters, "0xother", "last_trade_price"));
    }

    #[test]
    fn quotes_volume_and_volatility_stay_insufficient_without_enough_inputs() {
        let quote = book_quote(
            Some(Decimal::new(4, 1)),
            Some(Decimal::new(6, 1)),
            Some(Decimal::from(3)),
            Some(Decimal::from(1)),
        );
        assert_eq!(quote.mid.value, Some(Decimal::new(5, 1)));
        assert_eq!(quote.spread.value, Some(Decimal::new(2, 1)));
        assert_eq!(quote.imbalance.quality, "ok");
        assert_eq!(
            book_quote(None, Some(Decimal::ONE), None, None).mid.quality,
            "insufficient"
        );
        let trades = trade_stats(&[Decimal::from(1), Decimal::from(3)]);
        assert_eq!(trades.volume.value, Some(Decimal::from(4)));
        assert_eq!(trades.median.value, Some(Decimal::from(2)));
        assert_eq!(trade_stats(&[]).volume.quality, "insufficient");
        assert_eq!(
            realized_volatility(&[Decimal::ONE, Decimal::new(11, 1)]).quality,
            "insufficient"
        );
        assert_eq!(
            realized_volatility(&[Decimal::ONE, Decimal::new(11, 1), Decimal::new(12, 1)]).quality,
            "ok"
        );
        assert_eq!(coverage(0, 0).quality, "insufficient");
        assert_eq!(coverage(3, 1).value, Some(Decimal::new(75, 2)));
        assert_eq!(daily_forecast(&[100], Some(1000)).quality, "insufficient");
        assert_eq!(daily_forecast(&[100, 300], Some(1000)).value, Some(5));
    }
}
