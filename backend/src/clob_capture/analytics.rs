//! Bucket metrics for one token. Missing inputs stay insufficient. A gap is not a zero.
//! Trades keep their observed size when a gap is also present. Price changes and
//! volatility do not cross a gap. Realized volatility is the sample standard deviation
//! of log returns and needs three positive prices in one uninterrupted run.

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use super::logic::CapturedRow;
use super::market_data::{book_quote, realized_volatility, trade_stats, Measured};

pub const BUCKETS_MS: &[i64] = &[60_000, 300_000, 900_000, 3_600_000, 86_400_000];

#[derive(Clone, Debug)]
pub struct RollupPoint {
    pub token_id: String,
    pub bucket_ms: i64,
    pub bucket_start_ms: i64,
    pub metric: &'static str,
    pub quality: &'static str,
    pub value: Option<Decimal>,
}

pub fn rollup(rows: &[CapturedRow], checksum: &str) -> Vec<(RollupPoint, String)> {
    let mut by_token: BTreeMap<String, Vec<&CapturedRow>> = BTreeMap::new();
    for row in rows {
        let Some(token) = row.token_id.clone() else {
            continue;
        };
        by_token.entry(token).or_default().push(row);
    }
    let mut out = Vec::new();
    for (token, token_rows) in by_token {
        for window in BUCKETS_MS {
            let mut buckets: BTreeMap<i64, Vec<&CapturedRow>> = BTreeMap::new();
            for row in &token_rows {
                let Some(ts) = row.exchange_ts_ms else {
                    continue;
                };
                let start = ts - ts.rem_euclid(*window);
                buckets.entry(start).or_default().push(row);
            }
            let mut previous_vol: Option<Decimal> = None;
            for (start, bucket) in buckets {
                let gap = bucket.iter().any(|row| row.event_kind == "gap");
                for point in metrics(&token, *window, start, bucket, previous_vol) {
                    if gap || point.quality == "partial" || point.quality == "gap" {
                        if point.metric == "volatility" {
                            previous_vol = None;
                        }
                    } else if point.metric == "volatility" && point.quality == "ok" {
                        previous_vol = point.value;
                    }
                    out.push((point, checksum.to_string()));
                }
            }
        }
    }
    out
}

pub fn hash_owners(segments: &[(String, Vec<CapturedRow>)]) -> BTreeMap<String, String> {
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for (id, rows) in segments {
        for row in rows {
            let Some(hash) = row.source_hash.clone().filter(|hash| !hash.is_empty()) else {
                continue;
            };
            let replace = match owners.get(&hash) {
                Some(owner) => id.as_str() < owner.as_str(),
                None => true,
            };
            if replace {
                owners.insert(hash, id.clone());
            }
        }
    }
    owners
}

pub fn rows_owned_by<'a>(
    segment_id: &str,
    rows: &'a [CapturedRow],
    owners: &BTreeMap<String, String>,
) -> Vec<CapturedRow> {
    rows.iter()
        .filter(
            |row| match row.source_hash.as_ref().filter(|hash| !hash.is_empty()) {
                Some(hash) => owners
                    .get(hash)
                    .map(|owner| owner == segment_id)
                    .unwrap_or(true),
                None => true,
            },
        )
        .cloned()
        .collect()
}

fn metrics(
    token: &str,
    window: i64,
    start: i64,
    rows: Vec<&CapturedRow>,
    previous_vol: Option<Decimal>,
) -> Vec<RollupPoint> {
    let observed: Vec<&CapturedRow> = rows
        .iter()
        .copied()
        .filter(|row| row.event_kind != "gap")
        .collect();
    let full_gap = !rows.is_empty() && observed.is_empty();
    let partial = !observed.is_empty() && observed.len() != rows.len();
    let stamp = |metric: &'static str,
                 mut quality: &'static str,
                 value: Option<Decimal>,
                 continuous: bool| {
        if full_gap {
            quality = "gap";
        } else if partial && continuous {
            quality = "partial";
        } else if partial && quality == "ok" {
            quality = "partial";
        }
        let value = if full_gap || (partial && continuous) {
            None
        } else {
            value
        };
        RollupPoint {
            token_id: token.to_string(),
            bucket_ms: window,
            bucket_start_ms: start,
            metric,
            quality,
            value,
        }
    };
    let bid = last_decimal(
        observed
            .iter()
            .rev()
            .find_map(|row| row.best_bid_raw.as_deref()),
    );
    let ask = last_decimal(
        observed
            .iter()
            .rev()
            .find_map(|row| row.best_ask_raw.as_deref()),
    );
    let (bid_depth, ask_depth) = depth(
        observed
            .iter()
            .rev()
            .find_map(|row| row.bids_json.as_deref().zip(row.asks_json.as_deref())),
    );
    let quote = book_quote(bid, ask, bid_depth, ask_depth);
    let prices: Vec<Decimal> = observed
        .iter()
        .filter_map(|row| parse_dec(row.price_raw.as_deref()))
        .collect();
    let sizes: Vec<Decimal> = observed
        .iter()
        .filter(|row| row.event_kind == "last_trade_price")
        .filter_map(|row| parse_dec(row.size_raw.as_deref()))
        .collect();
    let trades = trade_stats(&sizes);
    let price_change = match (prices.first(), prices.last()) {
        (Some(first), Some(last)) if prices.len() >= 2 => Some(*last - *first),
        _ => None,
    };
    let (vol_value, vol_quality) = volatility_across(&rows);
    let spike = match (vol_value, vol_quality, previous_vol) {
        (Some(current), "ok", Some(previous))
            if previous > Decimal::ZERO && current > previous * Decimal::from(3) =>
        {
            Some(Decimal::ONE)
        }
        (Some(_), "ok", Some(_)) => Some(Decimal::ZERO),
        _ => None,
    };
    let books: Vec<Decimal> = observed
        .iter()
        .filter(|row| row.event_kind == "book")
        .filter_map(|row| depth(row.bids_json.as_deref().zip(row.asks_json.as_deref())).0)
        .collect();
    let liquidity = match (books.first(), books.last()) {
        (Some(first), Some(last)) if books.len() >= 2 => Some(*last - *first),
        _ => None,
    };
    let total_depth = match (bid_depth, ask_depth) {
        (Some(bid), Some(ask)) => Some(bid + ask),
        _ => None,
    };
    let gap_quality = if full_gap {
        "gap"
    } else if partial {
        "partial"
    } else {
        "ok"
    };
    let gap_value = if full_gap || partial {
        None
    } else {
        Some(Decimal::ZERO)
    };
    vec![
        stamp("mid", quote.mid.quality, quote.mid.value, false),
        stamp("spread", quote.spread.quality, quote.spread.value, false),
        stamp(
            "bid_depth",
            if bid_depth.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            bid_depth,
            false,
        ),
        stamp(
            "ask_depth",
            if ask_depth.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            ask_depth,
            false,
        ),
        stamp(
            "total_depth",
            if total_depth.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            total_depth,
            false,
        ),
        stamp(
            "imbalance",
            quote.imbalance.quality,
            quote.imbalance.value,
            false,
        ),
        stamp("volume", trades.volume.quality, trades.volume.value, false),
        stamp(
            "trade_count",
            trades.count.quality,
            trades.count.value.map(Decimal::from),
            false,
        ),
        stamp(
            "price_change",
            if price_change.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            price_change,
            true,
        ),
        stamp("volatility", vol_quality, vol_value, false),
        stamp(
            "liquidity_change",
            if liquidity.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            liquidity,
            false,
        ),
        stamp(
            "volatility_spike",
            if spike.is_some() {
                "ok"
            } else {
                "insufficient"
            },
            spike,
            true,
        ),
        RollupPoint {
            token_id: token.to_string(),
            bucket_ms: window,
            bucket_start_ms: start,
            metric: "gap",
            quality: gap_quality,
            value: gap_value,
        },
    ]
}

fn volatility_across(rows: &[&CapturedRow]) -> (Option<Decimal>, &'static str) {
    let mut ordered = rows.to_vec();
    ordered.sort_by_key(|row| row.exchange_ts_ms.unwrap_or(i64::MAX));
    let mut runs: Vec<Vec<Decimal>> = vec![Vec::new()];
    let mut saw_gap = false;
    for row in ordered {
        if row.event_kind == "gap" {
            saw_gap = true;
            if !runs.last().is_some_and(|run| run.is_empty()) {
                runs.push(Vec::new());
            }
            continue;
        }
        if let Some(price) =
            parse_dec(row.price_raw.as_deref()).filter(|price| *price > Decimal::ZERO)
        {
            runs.last_mut().unwrap().push(price);
        }
    }
    let usable: Vec<Measured<Decimal>> = runs
        .iter()
        .filter(|run| run.len() >= 3)
        .map(|run| realized_volatility(run))
        .filter(|vol| vol.value.is_some())
        .collect();
    if usable.len() == 1 {
        let quality = if saw_gap { "partial" } else { "ok" };
        (usable[0].value, quality)
    } else if saw_gap {
        (None, "partial")
    } else {
        (None, "insufficient")
    }
}

fn last_decimal(raw: Option<&str>) -> Option<Decimal> {
    parse_dec(raw)
}

fn parse_dec(raw: Option<&str>) -> Option<Decimal> {
    Decimal::from_str_exact(raw?).ok()
}

fn depth(levels: Option<(&str, &str)>) -> (Option<Decimal>, Option<Decimal>) {
    let Some((bids, asks)) = levels else {
        return (None, None);
    };
    (sum_sizes(bids), sum_sizes(asks))
}

fn sum_sizes(text: &str) -> Option<Decimal> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let rows = value.as_array()?;
    let mut total = Decimal::ZERO;
    for row in rows {
        let raw = row.get("size")?;
        let text = match raw {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Number(number) => number.to_string(),
            _ => return None,
        };
        total += Decimal::from_str_exact(&text).ok()?;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(token: &str, ts: i64, price: &str, size: &str) -> CapturedRow {
        CapturedRow {
            event_kind: "last_trade_price".into(),
            exchange_ts_ms: Some(ts),
            condition_id: Some("0xabc".into()),
            token_id: Some(token.into()),
            price_raw: Some(price.into()),
            size_raw: Some(size.into()),
            side: Some("BUY".into()),
            source_hash: Some("h".into()),
            best_bid_raw: Some("0.40".into()),
            best_ask_raw: Some("0.42".into()),
            bids_json: Some(r#"[{"price":"0.40","size":"5"}]"#.into()),
            asks_json: Some(r#"[{"price":"0.42","size":"1"}]"#.into()),
            tick_size_raw: None,
            detail_raw: None,
            raw_payload: "{}".into(),
        }
    }

    #[test]
    fn buckets_keep_tokens_apart_and_do_not_zero_fill_gaps() {
        let mut gap = trade("yes", 1_000, "0.41", "1");
        gap.event_kind = "gap".into();
        let rows = vec![
            trade("yes", 1_000, "0.40", "2"),
            trade("yes", 2_000, "0.50", "3"),
            trade("no", 1_500, "0.60", "4"),
            gap,
        ];
        let first = rollup(&rows, "abc");
        let second = rollup(&rows, "abc");
        assert_eq!(first.len(), second.len());
        let yes_mid = first
            .iter()
            .find(|row| {
                row.0.token_id == "yes" && row.0.metric == "mid" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        let no_mid = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "mid" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(yes_mid.0.quality, "partial");
        assert_eq!(yes_mid.0.value, Some(Decimal::new(41, 2)));
        let yes_volume = first
            .iter()
            .find(|row| {
                row.0.token_id == "yes" && row.0.metric == "volume" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(yes_volume.0.quality, "partial");
        assert_eq!(yes_volume.0.value, Some(Decimal::new(5, 0)));
        let yes_change = first
            .iter()
            .find(|row| {
                row.0.token_id == "yes"
                    && row.0.metric == "price_change"
                    && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(yes_change.0.quality, "partial");
        assert!(yes_change.0.value.is_none());
        assert_eq!(no_mid.0.value, Some(Decimal::new(41, 2)));
        let no_change = first
            .iter()
            .find(|row| {
                row.0.token_id == "no"
                    && row.0.metric == "price_change"
                    && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(no_change.0.quality, "insufficient");
        let boundaries = [
            59_999_i64, 60_000, 299_999, 300_000, 899_999, 900_000, 3_599_999, 3_600_000,
            86_399_999, 86_400_000,
        ];
        let rows: Vec<_> = boundaries
            .iter()
            .map(|ts| trade("yes", *ts, "0.40", "1"))
            .collect();
        let points = rollup(&rows, "bounds");
        let start = |window: i64, ts: i64| ts - ts.rem_euclid(window);
        for (window, earlier, later) in [
            (60_000, 59_999, 60_000),
            (300_000, 299_999, 300_000),
            (900_000, 899_999, 900_000),
            (3_600_000, 3_599_999, 3_600_000),
            (86_400_000, 86_399_999, 86_400_000),
        ] {
            let buckets: Vec<_> = points
                .iter()
                .filter(|row| row.0.metric == "mid" && row.0.bucket_ms == window)
                .map(|row| row.0.bucket_start_ms)
                .collect();
            assert!(
                buckets.contains(&start(window, earlier))
                    && buckets.contains(&start(window, later)),
                "{window} {buckets:?}"
            );
            assert_ne!(start(window, earlier), start(window, later));
        }
        let spread = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "spread" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        let depth = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "bid_depth" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        let imbalance = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "imbalance" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(spread.0.value, Some(Decimal::new(2, 2)));
        assert_eq!(depth.0.value, Some(Decimal::new(5, 0)));
        assert_eq!(
            imbalance.0.value,
            Some(Decimal::new(4, 0) / Decimal::new(6, 0))
        );
        let ask = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "ask_depth" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        let total = first
            .iter()
            .find(|row| {
                row.0.token_id == "no" && row.0.metric == "total_depth" && row.0.bucket_ms == 60_000
            })
            .unwrap();
        assert_eq!(ask.0.value, Some(Decimal::ONE));
        assert_eq!(total.0.value, Some(Decimal::new(6, 0)));
    }

    fn priced(token: &str, ts: i64, price: &str) -> CapturedRow {
        let mut row = trade(token, ts, price, "1");
        row.event_kind = "price_change".into();
        row.source_hash = Some(format!("p-{ts}"));
        row
    }

    #[test]
    fn gaps_keep_known_trades_and_break_volatility() {
        let mut full = trade("yes", 1_000, "0.40", "9");
        full.event_kind = "gap".into();
        full.price_raw = None;
        full.size_raw = None;
        let full_points = rollup(&[full], "full");
        let full_volume = full_points
            .iter()
            .find(|row| row.0.metric == "volume")
            .unwrap();
        assert_eq!(full_volume.0.quality, "gap");
        assert!(full_volume.0.value.is_none());

        let mut hole = trade("yes", 1_000, "0.40", "2");
        hole.price_raw = None;
        hole.size_raw = None;
        hole.best_bid_raw = None;
        hole.best_ask_raw = None;
        hole.bids_json = None;
        hole.asks_json = None;
        let hole_points = rollup(&[hole], "hole");
        let hole_volume = hole_points
            .iter()
            .find(|row| row.0.metric == "volume")
            .unwrap();
        assert_eq!(hole_volume.0.quality, "insufficient");
        assert!(hole_volume.0.value.is_none());

        let mut gap = priced("yes", 2_000, "0.50");
        gap.event_kind = "gap".into();
        gap.price_raw = None;
        let rows = vec![
            priced("yes", 1_000, "0.40"),
            priced("yes", 1_100, "0.41"),
            priced("yes", 1_200, "0.42"),
            gap,
            priced("yes", 3_000, "0.70"),
            priced("yes", 3_100, "0.71"),
            priced("yes", 3_200, "0.72"),
        ];
        let points = rollup(&rows, "vol");
        let vol = points
            .iter()
            .find(|row| row.0.metric == "volatility" && row.0.bucket_ms == 60_000)
            .unwrap();
        assert_eq!(vol.0.quality, "partial");
        assert!(vol.0.value.is_none());
        let after = rollup(
            &[
                priced("yes", 120_000, "0.40"),
                priced("yes", 120_100, "0.41"),
                priced("yes", 120_200, "0.42"),
            ],
            "after",
        );
        let recovered = after
            .iter()
            .find(|row| row.0.metric == "volatility")
            .unwrap();
        assert_eq!(recovered.0.quality, "ok");
        assert!(recovered.0.value.is_some());

        let mut left = trade("yes", 1_000, "0.40", "2");
        left.source_hash = Some("same".into());
        let mut right = left.clone();
        right.source_hash = Some("same".into());
        let owners = hash_owners(&[
            ("b".into(), vec![right.clone()]),
            ("a".into(), vec![left.clone()]),
        ]);
        assert_eq!(owners.get("same").map(String::as_str), Some("a"));
        assert!(rows_owned_by("b", &[right], &owners).is_empty());
        assert_eq!(rows_owned_by("a", &[left.clone()], &owners).len(), 1);
        let mut unmarked = left.clone();
        unmarked.source_hash = None;
        assert_eq!(rows_owned_by("a", &[unmarked.clone()], &owners).len(), 1);
        assert_eq!(rows_owned_by("b", &[unmarked], &owners).len(), 1);
    }
}
