//! Build read-only Historical Replay analytics from authoritative replay report + audits.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::historical_backtest::HistoricalReport;

pub const ANALYTICS_VERSION: &str = "replay-analytics-1";

/// Most points one derived series keeps. A series records a point only when its value changes,
/// so a run reaches this cap only with tens of thousands of real changes; past it the points are
/// counted in `series_limits` and not stored. Every decision stays in `gdsm_replay_decisions`.
pub const MAX_SERIES_POINTS: usize = 20_000;
/// Most order events kept in the per-order execution section.
pub const MAX_EXECUTION_EVENTS: usize = 50_000;

fn dec_str(d: Decimal) -> String {
    d.normalize().to_string()
}

fn payload_str(payload: &Value, path: &[&str]) -> Option<String> {
    let mut cur = payload;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_str()
        .map(|s| s.to_string())
        .or_else(|| Some(cur.to_string()))
}

fn pnl_realized_delta(payload: &Value) -> Option<Decimal> {
    payload
        .get("pnl_delta")
        .and_then(|v| v.get("realized"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
}

/// Incremental analytics builder. Decisions are fed one at a time and their payloads are never
/// retained, so finalization memory is bounded by the derived series instead of by every
/// persisted decision payload (which is several GiB at 13 markets x 6 h).
///
/// The derived series are bounded too. One point per decision made a 30-market, 4-hour run
/// (372,378 decisions, no orders) build a 112 MB document and 1.5 GiB of worker memory. The
/// capital and inventory series now hold one point per change, a risk event repeated on the same
/// market is one row with a repeat count, and every series has a hard cap.
pub struct AnalyticsBuilder {
    last_capital: Option<(Decimal, Decimal, Decimal)>,
    last_inventory: BTreeMap<String, String>,
    last_risk: BTreeMap<String, (String, usize)>,
    capital_points_seen: u64,
    inventory_points_seen: u64,
    risk_events_seen: u64,
    execution_events_seen: u64,
    execution_events_kept: usize,
    by_action: BTreeMap<String, u64>,
    merge_pnl: Decimal,
    fill_pnl: Decimal,
    fill_notional: Decimal,
    risk_events: Vec<Value>,
    capital_series: Vec<Value>,
    inventory_series: Vec<Value>,
    execution_orders: BTreeMap<String, Vec<Value>>,
    max_reserved: Decimal,
    stats: Value,
    decisions: u64,
}

impl Default for AnalyticsBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AnalyticsBuilder {
    pub fn new() -> Self {
        Self {
            last_capital: None,
            last_inventory: BTreeMap::new(),
            last_risk: BTreeMap::new(),
            capital_points_seen: 0,
            inventory_points_seen: 0,
            risk_events_seen: 0,
            execution_events_seen: 0,
            execution_events_kept: 0,
            by_action: BTreeMap::new(),
            merge_pnl: Decimal::ZERO,
            fill_pnl: Decimal::ZERO,
            fill_notional: Decimal::ZERO,
            risk_events: Vec::new(),
            capital_series: Vec::new(),
            inventory_series: Vec::new(),
            execution_orders: BTreeMap::new(),
            max_reserved: Decimal::ZERO,
            stats: json!({
                "total_decisions": 0,
                "place_bids": 0,
                "fills_ok": 0,
                "fills_rejected": 0,
                "cancels": 0,
                "merges_ok": 0,
                "merges_rejected": 0,
                "merges_skipped": 0,
                "holds": 0,
                "rejects": 0,
                "regime_halts": 0,
            }),
            decisions: 0,
        }
    }

    /// Feeds one persisted decision. The payload is not retained after this call.
    pub fn push(&mut self, decision_id: &str, action: &str, historical_ts: i64, payload: &Value) {
        self.decisions += 1;

        *self.by_action.entry(action.to_string()).or_insert(0) += 1;
        let step_index = decision_id
            .split(':')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let market = payload
            .get("market")
            .and_then(|m| m.get("condition_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if action.starts_with("PLACE_BID") {
            self.stats["place_bids"] = json!(self.stats["place_bids"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("FILL_") {
            self.stats["fills_ok"] = json!(self.stats["fills_ok"].as_u64().unwrap_or(0) + 1);
            if let Some(delta) = pnl_realized_delta(payload) {
                self.fill_pnl += delta;
            }
            if let (Some(sh), Some(px)) = (
                payload_str(payload, &["execution", "executed_shares"]),
                payload_str(payload, &["execution", "fill_price"]),
            ) {
                if let (Ok(a), Ok(b)) = (sh.parse::<Decimal>(), px.parse::<Decimal>()) {
                    self.fill_notional += a * b;
                }
            }
        } else if action.starts_with("REJECT_FILL_") {
            self.stats["fills_rejected"] =
                json!(self.stats["fills_rejected"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("CANCEL_") {
            self.stats["cancels"] = json!(self.stats["cancels"].as_u64().unwrap_or(0) + 1);
        } else if action == "MERGE" {
            self.stats["merges_ok"] = json!(self.stats["merges_ok"].as_u64().unwrap_or(0) + 1);
            if let Some(text) = payload_str(payload, &["execution", "merge_pnl"]) {
                if let Ok(v) = text.parse::<Decimal>() {
                    self.merge_pnl += v;
                }
            } else if let Some(delta) = pnl_realized_delta(payload) {
                self.merge_pnl += delta;
            }
        } else if action == "MERGE_REJECT" {
            self.stats["merges_rejected"] =
                json!(self.stats["merges_rejected"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("MERGE_SKIP") {
            self.stats["merges_skipped"] =
                json!(self.stats["merges_skipped"].as_u64().unwrap_or(0) + 1);
        } else if action == "HOLD" {
            self.stats["holds"] = json!(self.stats["holds"].as_u64().unwrap_or(0) + 1);
        } else if action == "REJECT" || action.starts_with("REJECT_") {
            self.stats["rejects"] = json!(self.stats["rejects"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("REGIME_") {
            self.stats["regime_halts"] =
                json!(self.stats["regime_halts"].as_u64().unwrap_or(0) + 1);
        }

        if action.starts_with("REGIME_")
            || action.starts_with("REJECT_QUOTE_")
            || action.starts_with("REJECT_FILL_PAIR")
            || action == "MERGE_REJECT"
        {
            self.risk_events_seen += 1;
            let reason = payload.get("decision_reason");
            let signature = format!(
                "{action}|{}",
                reason.map_or(String::new(), Value::to_string)
            );
            match self.last_risk.get(market) {
                // The same event on the same market again: one row, counted.
                Some((last, index)) if *last == signature => {
                    if let Some(row) = self.risk_events.get_mut(*index) {
                        row["repeats"] = json!(row["repeats"].as_u64().unwrap_or(1) + 1);
                        row["last_historical_ts"] = json!(historical_ts);
                    }
                }
                _ if self.risk_events.len() < MAX_SERIES_POINTS => {
                    self.last_risk
                        .insert(market.to_string(), (signature, self.risk_events.len()));
                    self.risk_events.push(json!({
                        "decision_id": decision_id,
                        "step_index": step_index,
                        "historical_ts": historical_ts,
                        "last_historical_ts": historical_ts,
                        "condition_id": market,
                        "action": action,
                        "reason": reason,
                        "repeats": 1,
                    }));
                }
                _ => {}
            }
        }

        if let Some(capital) = payload.get("state_after").and_then(|s| s.get("capital")) {
            let reserved = capital
                .get("reserved")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Decimal>().ok())
                .unwrap_or(Decimal::ZERO);
            let available = capital
                .get("available")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Decimal>().ok())
                .unwrap_or(Decimal::ZERO);
            let equity = capital
                .get("equity")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Decimal>().ok())
                .unwrap_or(Decimal::ZERO);
            if reserved > self.max_reserved {
                self.max_reserved = reserved;
            }
            self.capital_points_seen += 1;
            let point = (equity, available, reserved);
            if self.last_capital != Some(point) {
                self.last_capital = Some(point);
                if self.capital_series.len() < MAX_SERIES_POINTS {
                    self.capital_series.push(json!({
                        "step_index": step_index,
                        "historical_ts": historical_ts,
                        "decision_id": decision_id,
                        "equity": dec_str(equity),
                        "available": dec_str(available),
                        "reserved": dec_str(reserved),
                    }));
                }
            }
        }
        if let Some(inv) = payload.get("state_after").and_then(|s| s.get("inventory")) {
            self.inventory_points_seen += 1;
            let (yes, no, paired) = (
                inv.get("yes_shares"),
                inv.get("no_shares"),
                inv.get("paired"),
            );
            let value = format!("{yes:?}|{no:?}|{paired:?}");
            if self.last_inventory.get(market) != Some(&value) {
                self.last_inventory.insert(market.to_string(), value);
                if self.inventory_series.len() < MAX_SERIES_POINTS {
                    self.inventory_series.push(json!({
                        "step_index": step_index,
                        "historical_ts": historical_ts,
                        "condition_id": market,
                        "yes_shares": yes,
                        "no_shares": no,
                        "paired": paired,
                    }));
                }
            }
        }

        if let Some(order_id) = payload
            .get("related_order_id")
            .or_else(|| payload.get("execution").and_then(|e| e.get("order_id")))
            .and_then(|v| v.as_str())
        {
            self.execution_events_seen += 1;
            if self.execution_events_kept < MAX_EXECUTION_EVENTS {
                self.execution_events_kept += 1;
                self.execution_orders
                    .entry(order_id.to_string())
                    .or_default()
                    .push(json!({
                        "decision_id": decision_id,
                        "step_index": step_index,
                        "historical_ts": historical_ts,
                        "action": action,
                        "reason": payload.get("decision_reason"),
                        "execution": payload.get("execution"),
                    }));
            }
        }
    }

    /// Builds the persisted analytics document from everything fed so far.
    pub fn finish(
        &self,
        report: &HistoricalReport,
        progress: &Value,
        audit_summary: &Value,
    ) -> Value {
        let mut stats = self.stats.clone();
        stats["total_decisions"] = json!(self.decisions);

        let inventory = report.open_inventory.first();
        let paired = inventory
            .map(|v| dec_str(v.paired))
            .unwrap_or_else(|| "0".into());
        let residual_yes = inventory
            .map(|v| dec_str(v.residual_yes))
            .unwrap_or_else(|| "0".into());
        let residual_no = inventory
            .map(|v| dec_str(v.residual_no))
            .unwrap_or_else(|| "0".into());

        let reconciliation_delta = report.final_capital - report.initial_capital;
        let reconciliation_ok = (reconciliation_delta - report.net_pnl).abs() <= Decimal::new(1, 2);

        let per_market_inventory: Vec<Value> = report
            .open_inventory
            .iter()
            .map(|row| {
                json!({
                    "condition_id": row.condition_id,
                    "yes_shares": dec_str(row.yes_shares),
                    "no_shares": dec_str(row.no_shares),
                    "paired": dec_str(row.paired),
                    "residual_yes": dec_str(row.residual_yes),
                    "residual_no": dec_str(row.residual_no),
                })
            })
            .collect();

        let mut unavailable = vec![
            "per_market_pnl_breakdown".to_string(),
            "measured_historical_slippage".to_string(),
            "queue_position".to_string(),
        ];
        if per_market_inventory.len() > 1 {
            unavailable.push("per_market_isolated_pnl".to_string());
        }
        if self.fill_notional <= Decimal::ZERO {
            unavailable.push("total_volume_traded".to_string());
        }

        let journal_len = report.journal.len();
        let ts_min = report.journal.first().map(|j| j.ts);
        let ts_max = report.journal.last().map(|j| j.ts);

        let execution: Vec<Value> = self
            .execution_orders
            .clone()
            .into_iter()
            .map(|(order_id, events)| json!({ "order_id": order_id, "events": events }))
            .collect();

        json!({
            "version": ANALYTICS_VERSION,
            "overview": {
                "starting_capital": dec_str(report.initial_capital),
                "ending_capital": dec_str(report.final_capital),
                "total_pnl": dec_str(report.net_pnl),
                "realized_pnl": dec_str(report.realized_pnl),
                "unrealized_pnl": dec_str(report.unrealized_pnl),
                "roi": dec_str(report.roi),
                "fees": dec_str(report.fees),
                "total_volume_traded": if self.fill_notional > Decimal::ZERO { Some(dec_str(self.fill_notional)) } else { None },
                "merge_proceeds_count": report.merges,
                "final_yes_inventory": residual_yes,
                "final_no_inventory": residual_no,
                "paired_inventory": paired,
                "orders_placed": report.orders,
                "fills": report.fills,
                "partial_fills": report.partial_fills,
                "rejected_quotes": report.rejected,
                "gaps": report.gaps,
                "max_drawdown": dec_str(report.max_drawdown),
                "fingerprint": report.fingerprint,
                "strategy_version": report.strategy_version,
                "market_count": report.open_inventory.len(),
                "per_market_inventory": per_market_inventory,
            },
            "decision_stats": stats,
            "by_action": self.by_action,
            "audit_summary": audit_summary,
            "series": {
                "equity_curve": report.equity_curve,
                "cumulative_pnl": report.cumulative_pnl,
                "drawdown_curve": report.drawdown_curve,
                "daily_pnl": report.daily_pnl,
                "capital_from_audit": self.capital_series,
                "inventory_from_audit": self.inventory_series,
            },
            "data_quality": {
                "journal_steps": journal_len,
                "historical_ts_min": ts_min,
                "historical_ts_max": ts_max,
                "gaps": report.gaps,
                "stopped_partial": report.stopped,
                "events_loaded": progress.get("events_loaded"),
                "total_steps": progress.get("total_steps"),
                "completed_steps": progress.get("completed_steps"),
                "notes": [
                    "Gap and stale detection follow GDSM replay rules; worker does not scan Parquet for duplicate row hashes.",
                    "Event-type histogram requires a dedicated Parquet pass (not run on every replay)."
                ],
                "unavailable_checks": ["duplicate_events", "unsupported_event_types", "parquet_row_histogram"],
            },
            "pnl_attribution": {
                "net_pnl": dec_str(report.net_pnl),
                "realized_pnl": dec_str(report.realized_pnl),
                "unrealized_pnl": dec_str(report.unrealized_pnl),
                "fees": dec_str(report.fees),
                "merge_pnl_from_audit": dec_str(self.merge_pnl),
                "fill_realized_delta_from_audit": dec_str(self.fill_pnl),
                "explanation": "net_pnl and realized/unrealized come from the saved HistoricalReport (authoritative). Merge and fill deltas from audit pnl_delta are supplementary attribution, not a second ledger.",
            },
            "reconciliation": {
                "starting_capital": dec_str(report.initial_capital),
                "ending_capital": dec_str(report.final_capital),
                "capital_delta": dec_str(reconciliation_delta),
                "reported_net_pnl": dec_str(report.net_pnl),
                "matches": reconciliation_ok,
                "formula": "ending_capital - starting_capital = reported_net_pnl (within $0.01)",
            },
            "efficiency": {
                "max_reserved_capital_observed": dec_str(self.max_reserved),
                "capital_utilization_note": "Max reserved from audit state_after; max deployed USD from config is not replayed step-by-step.",
            },
            "risk_events": self.risk_events,
            "series_limits": {
                "policy": "capital and inventory series hold one point per change; a risk event repeated on one market is one row with `repeats`; every decision stays in the decision audit",
                "max_series_points": MAX_SERIES_POINTS,
                "max_execution_events": MAX_EXECUTION_EVENTS,
                "capital_points_seen": self.capital_points_seen,
                "capital_points_kept": self.capital_series.len(),
                "inventory_points_seen": self.inventory_points_seen,
                "inventory_points_kept": self.inventory_series.len(),
                "risk_events_seen": self.risk_events_seen,
                "risk_event_rows_kept": self.risk_events.len(),
                "execution_events_seen": self.execution_events_seen,
                "execution_events_kept": self.execution_events_kept,
                "truncated": self.capital_series.len() >= MAX_SERIES_POINTS
                    || self.inventory_series.len() >= MAX_SERIES_POINTS
                    || self.risk_events.len() >= MAX_SERIES_POINTS
                    || self.execution_events_seen > self.execution_events_kept as u64,
            },
            "execution": { "orders": execution },
            "unavailable_metrics": unavailable,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn empty_report() -> HistoricalReport {
        HistoricalReport {
            strategy_id: "gdsm".into(),
            strategy_version: "test".into(),
            execution_model: "".into(),
            fee_model: "".into(),
            slippage_model: "".into(),
            initial_capital: dec("10000"),
            final_capital: dec("10009.6"),
            net_pnl: dec("9.6"),
            roi: dec("0.00096"),
            max_drawdown: Decimal::ZERO,
            equity_curve: vec![],
            cumulative_pnl: vec![],
            drawdown_curve: vec![],
            daily_pnl: vec![],
            orders: 2,
            fills: 2,
            partial_fills: 0,
            rejected: 0,
            paired_markets: 0,
            merges: 1,
            fees: Decimal::ZERO,
            open_inventory: vec![],
            realized_pnl: dec("9.6"),
            unrealized_pnl: Decimal::ZERO,
            journal: vec![],
            order_events: vec![],
            segments: vec![],
            fingerprint: "fp".into(),
            assumptions: vec![],
            gaps: 0,
            book_freshness: Default::default(),
            initialization: Default::default(),
            stopped: false,
            next_step: 1,
            integrity_gaps_seen: 0,
            integrity_snapshots_after_gap: 0,
            integrity_notes: vec![],
        }
    }

    #[test]
    fn reconciliation_flags_when_net_pnl_matches_capital_delta() {
        let snap = build_analytics_report(&empty_report(), &json!({}), &json!({}), &[]);
        assert_eq!(snap["reconciliation"]["matches"], true);
    }

    #[test]
    fn decision_counts_fill_and_merge_from_audit_rows() {
        let decisions = vec![
            (
                "1:1:MERGE".into(),
                "MERGE".into(),
                100,
                json!({
                    "execution": { "merge_pnl": "9.6" },
                    "pnl_delta": { "realized": "9.6" },
                }),
            ),
            (
                "2:1:FILL_YES".into(),
                "FILL_YES".into(),
                101,
                json!({
                    "execution": { "executed_shares": "100", "fill_price": "0.39" },
                    "pnl_delta": { "realized": "-0.1" },
                }),
            ),
        ];
        let snap = build_analytics_report(&empty_report(), &json!({}), &json!({}), &decisions);
        assert_eq!(snap["decision_stats"]["merges_ok"], 1);
        assert_eq!(snap["decision_stats"]["fills_ok"], 1);
        assert_eq!(snap["overview"]["total_volume_traded"], "39");
    }

    /// The production shape that reached the worker's memory limit: 372,378 decisions over 30
    /// markets with no orders, so capital and inventory never change and the same quote
    /// rejection repeats every second.
    #[test]
    fn a_run_with_no_changes_builds_a_small_document() {
        let mut builder = AnalyticsBuilder::new();
        let decisions = 372_378u64;
        for n in 0..decisions {
            let market = format!("0x{:02}", n % 30);
            let action = if (n / 30) % 3 == 0 {
                "REJECT_QUOTE_FIRST_LEG_PASSIVE_UNAVAILABLE"
            } else {
                "QUIET_BOOK_HOLD"
            };
            builder.push(
                &format!("{}:{}:{action}", n / 30, n % 30),
                action,
                1_797_422_400 + (n / 30) as i64,
                &json!({
                    "market": { "condition_id": market },
                    "decision_reason": "no passive first-leg price within the configured tick distance",
                    "state_after": {
                        "capital": { "equity": "10000", "available": "10000", "reserved": "0" },
                        "inventory": { "yes_shares": "0", "no_shares": "0", "paired": "0" },
                    },
                }),
            );
        }
        let doc = builder.finish(&empty_report(), &json!({}), &json!({}));
        assert_eq!(doc["decision_stats"]["total_decisions"], decisions);
        assert_eq!(
            doc["series"]["capital_from_audit"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            doc["series"]["inventory_from_audit"]
                .as_array()
                .unwrap()
                .len(),
            30
        );
        let risk = doc["risk_events"].as_array().unwrap();
        assert_eq!(risk.len(), 30, "one row per market, not one per decision");
        let repeats: u64 = risk
            .iter()
            .map(|row| row["repeats"].as_u64().unwrap())
            .sum();
        assert_eq!(
            repeats,
            doc["series_limits"]["risk_events_seen"].as_u64().unwrap()
        );
        assert_eq!(doc["series_limits"]["capital_points_seen"], decisions);
        assert_eq!(doc["series_limits"]["truncated"], false);
        assert!(doc.to_string().len() < 64 * 1024, "document stays small");
    }

    #[test]
    fn every_change_is_a_point_and_the_cap_is_reported() {
        let mut builder = AnalyticsBuilder::new();
        let total = MAX_SERIES_POINTS as u64 + 500;
        for n in 0..total {
            builder.push(
                &format!("{n}:1:REGIME_HALT"),
                "REGIME_HALT",
                n as i64,
                &json!({
                    "market": { "condition_id": "0xaa" },
                    "decision_reason": format!("reason {n}"),
                    "related_order_id": format!("ord-{}", n % 7),
                    "state_after": {
                        "capital": { "equity": n.to_string(), "available": "1", "reserved": "0" },
                        "inventory": { "yes_shares": n.to_string(), "no_shares": "0", "paired": "0" },
                    },
                }),
            );
        }
        let doc = builder.finish(&empty_report(), &json!({}), &json!({}));
        let limits = &doc["series_limits"];
        for (series, kept, seen) in [
            (
                &doc["series"]["capital_from_audit"],
                "capital_points_kept",
                "capital_points_seen",
            ),
            (
                &doc["series"]["inventory_from_audit"],
                "inventory_points_kept",
                "inventory_points_seen",
            ),
            (
                &doc["risk_events"],
                "risk_event_rows_kept",
                "risk_events_seen",
            ),
        ] {
            assert_eq!(series.as_array().unwrap().len(), MAX_SERIES_POINTS);
            assert_eq!(limits[kept], MAX_SERIES_POINTS);
            assert_eq!(limits[seen], total);
        }
        assert_eq!(doc["series"]["capital_from_audit"][5]["equity"], "5");
        assert_eq!(limits["execution_events_seen"], total);
        assert_eq!(limits["truncated"], true);
    }
}

/// Aggregate persisted decisions into the analytics document (in-memory convenience wrapper used
/// by tests and backfills; the worker streams pages into [`AnalyticsBuilder`] instead).
pub fn build_analytics_report(
    report: &HistoricalReport,
    progress: &Value,
    audit_summary: &Value,
    decisions: &[(String, String, i64, Value)],
) -> Value {
    let mut builder = AnalyticsBuilder::new();
    for (decision_id, action, historical_ts, payload) in decisions {
        builder.push(decision_id, action, *historical_ts, payload);
    }
    builder.finish(report, progress, audit_summary)
}
