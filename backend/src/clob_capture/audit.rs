//! Read-only audit of the captured Parquet archive.
//!
//! Answers, from the **stored files** rather than from source declarations: which event kinds are
//! persisted, how they are ordered, whether duplicates or gaps are present, and how far the local
//! receive timestamp drifts from the exchange timestamp. Never writes, never deletes, never opens
//! a capture socket.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::logic::fact_key;
use super::parquet::load_part;

/// Limits for one audit run (keep audits cheap on multi-million-row archives).
#[derive(Clone, Debug)]
pub struct AuditOptions {
    /// Maximum number of Parquet parts to read.
    pub max_parts: usize,
    /// Maximum rows per part (0 = all).
    pub max_rows_per_part: usize,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            max_parts: 200,
            max_rows_per_part: 0,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct KindCounts {
    pub snapshots: u64,
    pub deltas: u64,
    pub trades: u64,
    pub best_bid_ask: u64,
    pub tick_size_change: u64,
    pub gaps: u64,
    pub other: BTreeMap<String, u64>,
}

impl KindCounts {
    pub fn total(&self) -> u64 {
        self.snapshots
            + self.deltas
            + self.trades
            + self.best_bid_ask
            + self.tick_size_change
            + self.gaps
            + self.other.values().sum::<u64>()
    }

    fn push(&mut self, kind: &str) {
        match kind {
            "book" => self.snapshots += 1,
            "price_change" => self.deltas += 1,
            "last_trade_price" | "trade" => self.trades += 1,
            "best_bid_ask" => self.best_bid_ask += 1,
            "tick_size_change" => self.tick_size_change += 1,
            "gap" => self.gaps += 1,
            other => *self.other.entry(other.to_string()).or_insert(0) += 1,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PartAudit {
    pub path: PathBuf,
    pub rows: u64,
    pub kinds: KindCounts,
    pub exchange_ts_min: Option<i64>,
    pub exchange_ts_max: Option<i64>,
    /// Rows whose exchange timestamp is lower than the previous row's (ordering check).
    pub exchange_ts_regressions: u64,
    pub missing_exchange_ts: u64,
    /// `received_at_us/1000 - exchange_ts_ms` extreme for this part.
    pub skew_ms_max: Option<i64>,
    pub duplicate_keys: u64,
    /// A `book` row without parsed levels (schema violation).
    pub malformed_rows: u64,
    /// First row of the part is a `book` snapshot (standalone reconstruction anchor).
    pub starts_with_snapshot: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AuditReport {
    pub root: PathBuf,
    pub parts_scanned: u64,
    pub rows_scanned: u64,
    pub kinds: KindCounts,
    pub conditions: usize,
    pub tokens: usize,
    pub sessions: usize,
    pub exchange_ts_min: Option<i64>,
    pub exchange_ts_max: Option<i64>,
    pub exchange_ts_regressions: u64,
    pub missing_exchange_ts: u64,
    pub duplicate_keys: u64,
    pub malformed_rows: u64,
    pub skew_ms_p50: Option<i64>,
    pub skew_ms_p95: Option<i64>,
    pub skew_ms_max: Option<i64>,
    pub parts_with_snapshot: u64,
    /// Parts that neither start with a snapshot nor contain one: they cannot be applied alone.
    pub parts_without_snapshot: u64,
    pub parts: Vec<PartAudit>,
}

/// Audits every `*.parquet` part under `root` (bounded by `opts`).
pub fn audit_dir(root: &Path, opts: &AuditOptions) -> Result<AuditReport, String> {
    let mut files = Vec::new();
    collect_parts(root, &mut files)?;
    files.sort();

    let mut report = AuditReport {
        root: root.to_path_buf(),
        ..Default::default()
    };
    let mut conditions = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut skews: Vec<i64> = Vec::new();

    for path in files.iter().take(opts.max_parts.max(1)) {
        let rows = load_part(path)?;
        let mut part = PartAudit {
            path: path.clone(),
            ..Default::default()
        };
        let mut previous_ts: Option<i64> = None;
        let mut part_keys: BTreeSet<String> = BTreeSet::new();
        let limit = if opts.max_rows_per_part == 0 {
            rows.len()
        } else {
            opts.max_rows_per_part
        };
        for (index, stored) in rows.iter().take(limit).enumerate() {
            let row = &stored.row;
            part.rows += 1;
            report.rows_scanned += 1;
            report.kinds.push(&row.event_kind);
            part.kinds.push(&row.event_kind);
            if index == 0 {
                part.starts_with_snapshot = row.event_kind == "book";
            }
            if let Some(condition) = row.condition_id.as_deref().filter(|c| !c.is_empty()) {
                conditions.insert(condition.to_string());
            }
            if let Some(token) = row.token_id.as_deref().filter(|t| !t.is_empty()) {
                tokens.insert(token.to_string());
            }
            sessions.insert(stored.session_id.clone());
            match row.exchange_ts_ms {
                Some(ts) => {
                    part.exchange_ts_min = Some(part.exchange_ts_min.map_or(ts, |m| m.min(ts)));
                    part.exchange_ts_max = Some(part.exchange_ts_max.map_or(ts, |m| m.max(ts)));
                    if previous_ts.is_some_and(|prev| ts < prev) {
                        part.exchange_ts_regressions += 1;
                    }
                    previous_ts = Some(ts);
                    let skew = stored.received_at_us / 1000 - ts;
                    part.skew_ms_max = Some(part.skew_ms_max.map_or(skew, |m| m.max(skew)));
                    skews.push(skew);
                }
                None => part.missing_exchange_ts += 1,
            }
            if row.event_kind == "book" && row.bids_json.is_none() && row.asks_json.is_none() {
                part.malformed_rows += 1;
            }
            if let Some(key) = fact_key(row) {
                if !part_keys.insert(key.clone()) {
                    part.duplicate_keys += 1;
                }
                if !seen_keys.insert(key) {
                    report.duplicate_keys += 1;
                }
            }
        }
        if part.kinds.snapshots > 0 {
            report.parts_with_snapshot += 1;
        } else {
            report.parts_without_snapshot += 1;
        }
        report.exchange_ts_regressions += part.exchange_ts_regressions;
        report.missing_exchange_ts += part.missing_exchange_ts;
        report.malformed_rows += part.malformed_rows;
        report.parts_scanned += 1;
        report.parts.push(part);
    }

    report.conditions = conditions.len();
    report.tokens = tokens.len();
    report.sessions = sessions.len();
    report.exchange_ts_min = report.parts.iter().filter_map(|p| p.exchange_ts_min).min();
    report.exchange_ts_max = report.parts.iter().filter_map(|p| p.exchange_ts_max).max();
    skews.sort_unstable();
    report.skew_ms_p50 = percentile(&skews, 0.50);
    report.skew_ms_p95 = percentile(&skews, 0.95);
    report.skew_ms_max = skews.last().copied();
    Ok(report)
}

fn percentile(values: &[i64], pct: f64) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let index = (((values.len() - 1) as f64) * pct).round() as usize;
    values.get(index).copied()
}

fn collect_parts(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => return Err(format!("{}: {err}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|err| err.to_string())?;
        let path = entry.path();
        if path.is_dir() {
            collect_parts(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("parquet") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::logic::CapturedRow;
    use crate::clob_capture::parquet::PartWriter;

    fn row(kind: &str, ts: Option<i64>, price: &str, size: &str, hash: &str) -> CapturedRow {
        CapturedRow {
            event_kind: kind.into(),
            exchange_ts_ms: ts,
            condition_id: Some("c1".into()),
            token_id: Some("yes-token".into()),
            price_raw: Some(price.into()),
            size_raw: Some(size.into()),
            side: Some("BUY".into()),
            source_hash: Some(hash.into()),
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: if kind == "book" {
                Some(r#"[{"price":"0.4","size":"10"}]"#.into())
            } else {
                None
            },
            asks_json: if kind == "book" {
                Some(r#"[{"price":"0.6","size":"10"}]"#.into())
            } else {
                None
            },
            tick_size_raw: None,
            detail_raw: None,
            raw_payload: "{}".into(),
        }
    }

    fn write_part(dir: &std::path::Path, rows: &[(i64, i64, &str, i64, &str)]) {
        let mut writer = PartWriter::create(dir, "c1", "yes-token", "2026-01-01", "s1").unwrap();
        for (ordinal, received_us, kind, ts, hash) in rows {
            writer.push(
                *ordinal,
                *received_us,
                "s1",
                row(kind, Some(*ts), "0.4", "10", hash),
            );
        }
        writer.close("complete").unwrap();
    }

    #[test]
    fn audit_counts_kinds_and_detects_ordering_and_duplicates() {
        let dir = std::env::temp_dir().join(format!("capture-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_part(
            &dir,
            &[
                (1, 1_000_000, "book", 1_000, "b1"),
                (2, 1_010_000, "price_change", 1_100, "d1"),
                // Exchange timestamp goes backwards: must be counted, not hidden.
                (3, 1_020_000, "price_change", 900, "d2"),
                // Duplicate fact key (same token + hash).
                (4, 1_030_000, "price_change", 900, "d2"),
                (5, 1_040_000, "last_trade_price", 1_200, "t1"),
            ],
        );

        let report = audit_dir(
            &dir,
            &AuditOptions {
                max_parts: 10,
                max_rows_per_part: 0,
            },
        )
        .unwrap();
        assert_eq!(report.parts_scanned, 1);
        assert_eq!(report.rows_scanned, 5);
        assert_eq!(report.kinds.snapshots, 1);
        assert_eq!(report.kinds.deltas, 3);
        assert_eq!(report.kinds.trades, 1);
        assert_eq!(report.kinds.total(), 5);
        assert_eq!(report.exchange_ts_regressions, 1, "backwards ts is visible");
        assert_eq!(report.duplicate_keys, 1, "duplicate fact key is detected");
        assert_eq!(report.parts_with_snapshot, 1);
        assert_eq!(report.parts_without_snapshot, 0);
        assert!(report.parts[0].starts_with_snapshot);
        // receive (1_000 ms) vs exchange (1_000 ms) -> zero skew on the snapshot row.
        assert_eq!(report.skew_ms_p50, Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_flags_parts_that_cannot_be_applied_standalone() {
        let dir = std::env::temp_dir().join(format!("capture-audit-nosnap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_part(
            &dir,
            &[
                (10, 2_000_000, "price_change", 2_000, "d10"),
                (11, 2_010_000, "price_change", 2_001, "d11"),
            ],
        );
        let report = audit_dir(
            &dir,
            &AuditOptions {
                max_parts: 10,
                max_rows_per_part: 0,
            },
        )
        .unwrap();
        assert_eq!(report.parts_without_snapshot, 1);
        assert!(!report.parts[0].starts_with_snapshot);
        assert_eq!(report.kinds.snapshots, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
