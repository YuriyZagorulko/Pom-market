//! Build read-only Historical Replay analytics from authoritative replay report + audits.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::historical_backtest::HistoricalReport;

pub const ANALYTICS_VERSION: &str = "replay-analytics-1";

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

pub fn build_analytics_report(
    report: &HistoricalReport,
    progress: &Value,
    audit_summary: &Value,
    decisions: &[(String, String, i64, Value)],
) -> Value {
    let mut by_action: BTreeMap<String, u64> = BTreeMap::new();
    let mut merge_pnl = Decimal::ZERO;
    let mut fill_pnl = Decimal::ZERO;
    let mut fill_notional = Decimal::ZERO;
    let mut risk_events: Vec<Value> = Vec::new();
    let mut capital_series: Vec<Value> = Vec::new();
    let mut inventory_series: Vec<Value> = Vec::new();
    let mut execution_orders: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut max_reserved = Decimal::ZERO;

    let mut stats = json!({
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
    });

    for (decision_id, action, historical_ts, payload) in decisions {
        *by_action.entry(action.clone()).or_insert(0) += 1;
        let step_index = decision_id
            .split(':')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        if action.starts_with("PLACE_BID") {
            stats["place_bids"] = json!(stats["place_bids"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("FILL_") {
            stats["fills_ok"] = json!(stats["fills_ok"].as_u64().unwrap_or(0) + 1);
            if let Some(delta) = pnl_realized_delta(payload) {
                fill_pnl += delta;
            }
            if let (Some(sh), Some(px)) = (
                payload_str(payload, &["execution", "executed_shares"]),
                payload_str(payload, &["execution", "fill_price"]),
            ) {
                if let (Ok(a), Ok(b)) = (sh.parse::<Decimal>(), px.parse::<Decimal>()) {
                    fill_notional += a * b;
                }
            }
        } else if action.starts_with("REJECT_FILL_") {
            stats["fills_rejected"] = json!(stats["fills_rejected"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("CANCEL_") {
            stats["cancels"] = json!(stats["cancels"].as_u64().unwrap_or(0) + 1);
        } else if action == "MERGE" {
            stats["merges_ok"] = json!(stats["merges_ok"].as_u64().unwrap_or(0) + 1);
            if let Some(text) = payload_str(payload, &["execution", "merge_pnl"]) {
                if let Ok(v) = text.parse::<Decimal>() {
                    merge_pnl += v;
                }
            } else if let Some(delta) = pnl_realized_delta(payload) {
                merge_pnl += delta;
            }
        } else if action == "MERGE_REJECT" {
            stats["merges_rejected"] = json!(stats["merges_rejected"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("MERGE_SKIP") {
            stats["merges_skipped"] = json!(stats["merges_skipped"].as_u64().unwrap_or(0) + 1);
        } else if action == "HOLD" {
            stats["holds"] = json!(stats["holds"].as_u64().unwrap_or(0) + 1);
        } else if action == "REJECT" || action.starts_with("REJECT_") {
            stats["rejects"] = json!(stats["rejects"].as_u64().unwrap_or(0) + 1);
        } else if action.starts_with("REGIME_") {
            stats["regime_halts"] = json!(stats["regime_halts"].as_u64().unwrap_or(0) + 1);
        }

        if action.starts_with("REGIME_")
            || action.starts_with("REJECT_QUOTE_")
            || action.starts_with("REJECT_FILL_PAIR")
            || action == "MERGE_REJECT"
        {
            risk_events.push(json!({
                "decision_id": decision_id,
                "step_index": step_index,
                "historical_ts": historical_ts,
                "action": action,
                "reason": payload.get("decision_reason"),
            }));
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
            if reserved > max_reserved {
                max_reserved = reserved;
            }
            capital_series.push(json!({
                "step_index": step_index,
                "historical_ts": historical_ts,
                "decision_id": decision_id,
                "equity": dec_str(equity),
                "available": dec_str(available),
                "reserved": dec_str(reserved),
            }));
        }
        if let Some(inv) = payload.get("state_after").and_then(|s| s.get("inventory")) {
            inventory_series.push(json!({
                "step_index": step_index,
                "historical_ts": historical_ts,
                "yes_shares": inv.get("yes_shares"),
                "no_shares": inv.get("no_shares"),
                "paired": inv.get("paired"),
            }));
        }

        if let Some(order_id) = payload
            .get("related_order_id")
            .or_else(|| payload.get("execution").and_then(|e| e.get("order_id")))
            .and_then(|v| v.as_str())
        {
            execution_orders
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

    stats["total_decisions"] = json!(decisions.len());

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
    if fill_notional <= Decimal::ZERO {
        unavailable.push("total_volume_traded".to_string());
    }

    let journal_len = report.journal.len();
    let ts_min = report.journal.first().map(|j| j.ts);
    let ts_max = report.journal.last().map(|j| j.ts);

    let execution: Vec<Value> = execution_orders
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
            "total_volume_traded": if fill_notional > Decimal::ZERO { Some(dec_str(fill_notional)) } else { None },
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
        "by_action": by_action,
        "audit_summary": audit_summary,
        "series": {
            "equity_curve": report.equity_curve,
            "cumulative_pnl": report.cumulative_pnl,
            "drawdown_curve": report.drawdown_curve,
            "daily_pnl": report.daily_pnl,
            "capital_from_audit": capital_series,
            "inventory_from_audit": inventory_series,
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
            "merge_pnl_from_audit": dec_str(merge_pnl),
            "fill_realized_delta_from_audit": dec_str(fill_pnl),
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
            "max_reserved_capital_observed": dec_str(max_reserved),
            "capital_utilization_note": "Max reserved from audit state_after; max deployed USD from config is not replayed step-by-step.",
        },
        "risk_events": risk_events,
        "execution": { "orders": execution },
        "unavailable_metrics": unavailable,
    })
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
            segments: vec![],
            fingerprint: "fp".into(),
            assumptions: vec![],
            gaps: 0,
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
}
