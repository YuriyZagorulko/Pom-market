//! Replay integrity modes — strict vs gap-aware vs diagnostic.

use serde::{Deserialize, Serialize};

use super::replay::{ReplayEvent, ReplayKind};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayIntegrityMode {
    #[default]
    GapAware,
    Strict,
    Diagnostic,
}

impl ReplayIntegrityMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw
            .unwrap_or("gap_aware")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "strict" => Self::Strict,
            "diagnostic" => Self::Diagnostic,
            _ => Self::GapAware,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReplayIntegrityReport {
    pub gaps_seen: u64,
    pub gaps_skipped: u64,
    pub snapshots_after_gap: u64,
    pub strict_violations: u64,
    pub stopped_early: bool,
    pub notes: Vec<String>,
}

/// Pre-scan tape for gap statistics and optional strict abort before simulation.
pub fn assess_tape(
    events: &[ReplayEvent],
    mode: ReplayIntegrityMode,
) -> Result<ReplayIntegrityReport, String> {
    let mut report = ReplayIntegrityReport::default();
    for event in events {
        if !matches!(event.kind, ReplayKind::Gap { .. }) {
            continue;
        }
        report.gaps_seen += 1;
        if let ReplayKind::Gap { reason } = &event.kind {
            report
                .notes
                .push(format!("gap at {} ms: {}", event.ts_ms, reason));
        }
    }
    if mode == ReplayIntegrityMode::Strict && report.gaps_seen > 0 {
        report.strict_violations = report.gaps_seen;
        report.stopped_early = true;
        return Err(format!(
            "strict replay blocked: {} gap row(s) in selected range",
            report.gaps_seen
        ));
    }
    Ok(report)
}

/// Track per-token gap recovery (snapshot after gap clears book in replay engine).
pub fn on_gap_event(report: &mut ReplayIntegrityReport, mode: ReplayIntegrityMode) {
    report.gaps_skipped += 1;
    if mode == ReplayIntegrityMode::Diagnostic {
        report.notes.push("diagnostic: gap row recorded".into());
    }
}

pub fn on_snapshot_after_gap(report: &mut ReplayIntegrityReport) {
    report.snapshots_after_gap += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    fn gap_event(ts: i64) -> ReplayEvent {
        ReplayEvent {
            ts_ms: ts,
            ordinal: 0,
            event_id: "gap-event".into(),
            segment_sha: "abc".into(),
            row_index: 0,
            condition_id: "c".into(),
            token_id: "t".into(),
            provider: "polymarket_clob".into(),
            dataset: "l2_capture".into(),
            kind: ReplayKind::Gap {
                reason: "websocket_outage".into(),
            },
        }
    }

    #[test]
    fn strict_blocks_gaps() {
        let events = vec![gap_event(1000)];
        let err = assess_tape(&events, ReplayIntegrityMode::Strict).unwrap_err();
        assert!(err.contains("strict replay blocked"));
    }

    #[test]
    fn gap_aware_allows_gaps() {
        let events = vec![gap_event(1000)];
        let report = assess_tape(&events, ReplayIntegrityMode::GapAware).unwrap();
        assert_eq!(report.gaps_seen, 1);
    }

    #[test]
    fn parse_modes() {
        assert_eq!(
            ReplayIntegrityMode::parse(Some("strict")),
            ReplayIntegrityMode::Strict
        );
        assert_eq!(
            ReplayIntegrityMode::parse(None),
            ReplayIntegrityMode::GapAware
        );
    }
}
