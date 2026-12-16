//! Fault-tolerance regression checks (no production HDD).

use pommarket::clob_capture::{
    normalize_reason, reconcile_capture, unrecoverable_outage, NormalizedGapReason,
};
use pommarket::historical_backtest::ReplayEvent;
use pommarket::historical_backtest::{assess_tape, ReplayIntegrityMode, ReplayKind};
use rust_decimal::Decimal;

#[test]
fn recovery_journal_detects_unfinished_parquet_tmp() {
    let dir = std::env::temp_dir().join(format!("pom-fault-{}", uuid::Uuid::new_v4()));
    let token_dir = dir
        .join("v1/provider=polymarket_clob/dataset=l2_capture/condition=c/token=t/date=2025-01-01");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join("part-sess.parquet.tmp"), b"partial").unwrap();
    let report = reconcile_capture(&dir);
    assert!(report.gaps.iter().any(|g| g.reason == "unfinished_segment"));
    assert!(!report.manifest_ok);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn websocket_outage_gap_is_not_backfillable() {
    let gap = unrecoverable_outage(Some(1_000), 1_600_000);
    assert!(!gap.recoverable);
    assert_eq!(gap.backfill, "unavailable");
    assert_eq!(
        normalize_reason(&gap.reason),
        NormalizedGapReason::WebsocketDisconnected.as_str()
    );
}

#[test]
fn strict_replay_rejects_gap_tape() {
    let events = vec![ReplayEvent {
        ts_ms: 1000,
        ordinal: 0,
        event_id: "0".into(),
        segment_sha: "sha".into(),
        row_index: 0,
        condition_id: "c".into(),
        token_id: "t".into(),
        provider: "polymarket_clob".into(),
        dataset: "l2_capture".into(),
        kind: ReplayKind::Gap {
            reason: "websocket_outage".into(),
        },
    }];
    assess_tape(&events, ReplayIntegrityMode::Strict).expect_err("strict must block");
    let report = assess_tape(&events, ReplayIntegrityMode::GapAware).unwrap();
    assert_eq!(report.gaps_seen, 1);
}

#[test]
fn normalized_disk_full_reason() {
    assert_eq!(
        normalize_reason("enospc writing segment"),
        NormalizedGapReason::DiskFull.as_str()
    );
}

#[test]
fn book_reset_after_gap_uses_empty_visible_book() {
    use pommarket::historical_backtest::visible_book;
    let events = vec![
        ReplayEvent {
            ts_ms: 1,
            ordinal: 0,
            event_id: "0".into(),
            segment_sha: "a".into(),
            row_index: 0,
            condition_id: "c".into(),
            token_id: "t".into(),
            provider: "p".into(),
            dataset: "d".into(),
            kind: ReplayKind::Book {
                bids: vec![(Decimal::new(40, 2), Decimal::ONE)],
                asks: vec![(Decimal::new(60, 2), Decimal::ONE)],
                tick: Decimal::new(1, 2),
            },
        },
        ReplayEvent {
            ts_ms: 2,
            ordinal: 1,
            event_id: "1".into(),
            segment_sha: "a".into(),
            row_index: 1,
            condition_id: "c".into(),
            token_id: "t".into(),
            provider: "p".into(),
            dataset: "d".into(),
            kind: ReplayKind::Gap {
                reason: "disconnect".into(),
            },
        },
    ];
    let (bids, asks) = visible_book(&events, "t", 3);
    assert!(bids.is_empty() && asks.is_empty());
}
