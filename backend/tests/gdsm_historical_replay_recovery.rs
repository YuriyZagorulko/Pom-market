//! Resume fidelity: a replay interrupted at a checkpoint and resumed must produce the
//! same final report as an uninterrupted replay.
//!
//! A checkpoint is (engine snapshot + report series + tape cursor). Two defects used to
//! make a resumed run diverge, and both are covered here:
//!   * the absolute step counter restarted at `0` for a cursor-positioned stream, so the
//!     resumed run skipped real steps (and reused audit step indices);
//!   * the grouping iterator peeks one event ahead to find step boundaries, so a cursor
//!     built from the raw merge position pointed *past* an event that was never applied.

use std::path::{Path, PathBuf};

use pommarket::gdsm::{paper_10k, QuoteMode, SimMode};
use pommarket::historical_backtest::{
    list_sorted_parquet_paths_for_filter, load_events, refresh_catalog, run_gdsm,
    run_gdsm_streaming, scan_tape_metrics, tape_fingerprint, write_synthetic_v2_tape, EventFilter,
    FallibleMerge, HistoricalReport, MarketSpec, MergedReplayEvents, ReplayEvent,
    ReplayIntegrityMode, ReplayKind, Resume, RunSpec, StreamBudget, TapeCursor,
};
use pommarket::historical_replay::ReplayLimits;
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("replay-resume-{label}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn script_spec(capital: Decimal) -> RunSpec {
    let mut config = paper_10k();
    config.all_binary = true;
    config.fee_bps = 0;
    config.max_daily_loss_usd = Decimal::ZERO;
    config.min_clip_usd = dec("10");
    config.max_clip_usd = dec("40");
    RunSpec {
        capital,
        markets: vec![MarketSpec {
            condition_id: "cond-script".into(),
            yes_token: "yes-script".into(),
            no_token: "no-script".into(),
            title: "Scripted binary".into(),
            event_group: "cond-script".into(),
            end_ts: 1_700_000_000 + 30 * 86_400,
            tags: vec![],
        }],
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: SimMode::Conservative,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    }
}

fn ev(ts_ms: i64, ordinal: i64, token: &str, kind: ReplayKind) -> ReplayEvent {
    ReplayEvent {
        ts_ms,
        ordinal,
        event_id: format!("{ordinal}"),
        segment_sha: "seg-script".into(),
        row_index: ordinal as u32,
        condition_id: "cond-script".into(),
        token_id: token.into(),
        provider: "polymarket_clob".into(),
        dataset: "l2_capture".into(),
        kind,
    }
}

fn book(bid: &str, ask: &str) -> ReplayKind {
    ReplayKind::Book {
        bids: vec![(dec(bid), dec("1000"))],
        asks: vec![(dec(ask), dec("1000"))],
        tick: dec("0.01"),
    }
}

fn print(price: &str, size: &str) -> ReplayKind {
    ReplayKind::Trade {
        id: format!("print-{price}-{size}"),
        price: dec(price),
        size: dec(size),
        aggressor_sell: true,
    }
}

/// Six-second scripted tape with a small (partial) YES fill, a small NO fill, an open
/// YES/NO inventory and a merge once both legs are held.
fn scripted_events() -> Vec<ReplayEvent> {
    let base = 1_700_000_000_000i64;
    let mut events = Vec::new();
    let mut ordinal = 0i64;
    let mut push = |events: &mut Vec<ReplayEvent>, second: i64, token: &str, kind: ReplayKind| {
        events.push(ev(base + second * 1_000, ordinal, token, kind));
        ordinal += 1;
    };
    for second in 0..6 {
        push(&mut events, second, "yes-script", book("0.40", "0.42"));
        push(&mut events, second, "no-script", book("0.50", "0.52"));
    }
    // Small prints: the resting bids fill only partly (5 and 3 shares).
    push(&mut events, 2, "yes-script", print("0.39", "5"));
    push(&mut events, 2, "no-script", print("0.49", "3"));
    // A later, larger print for more activity on the YES leg.
    push(&mut events, 4, "yes-script", print("0.38", "40"));
    events.sort_by(|a, b| {
        a.ts_ms
            .cmp(&b.ts_ms)
            .then(a.ordinal.cmp(&b.ordinal))
            .then(a.segment_sha.cmp(&b.segment_sha))
    });
    events
}

fn assert_equivalent(label: &str, continuous: &HistoricalReport, resumed: &HistoricalReport) {
    assert_eq!(
        continuous.fills, resumed.fills,
        "{label}: fills differ (continuous {} vs resumed {})",
        continuous.fills, resumed.fills
    );
    assert_eq!(continuous.merges, resumed.merges, "{label}: merges");
    assert_eq!(continuous.orders, resumed.orders, "{label}: orders");
    assert_eq!(
        continuous.partial_fills, resumed.partial_fills,
        "{label}: partial fills"
    );
    assert_eq!(continuous.rejected, resumed.rejected, "{label}: rejected");
    assert_eq!(
        continuous.paired_markets, resumed.paired_markets,
        "{label}: paired markets"
    );
    assert_eq!(continuous.fees, resumed.fees, "{label}: fees");
    assert_eq!(
        continuous.realized_pnl, resumed.realized_pnl,
        "{label}: realized pnl"
    );
    assert_eq!(
        continuous.unrealized_pnl, resumed.unrealized_pnl,
        "{label}: unrealized pnl"
    );
    assert_eq!(
        continuous.final_capital, resumed.final_capital,
        "{label}: final capital"
    );
    assert_eq!(continuous.net_pnl, resumed.net_pnl, "{label}: net pnl");
    assert_eq!(continuous.roi, resumed.roi, "{label}: roi");
    assert_eq!(
        continuous.max_drawdown, resumed.max_drawdown,
        "{label}: max drawdown"
    );
    assert_eq!(
        continuous.open_inventory, resumed.open_inventory,
        "{label}: open inventory"
    );
    assert_eq!(
        continuous.next_step, resumed.next_step,
        "{label}: next step"
    );
    assert_eq!(continuous.gaps, resumed.gaps, "{label}: gaps");
    assert_eq!(
        continuous.fingerprint, resumed.fingerprint,
        "{label}: fingerprint"
    );
    assert_eq!(continuous.journal, resumed.journal, "{label}: journal");
    assert_eq!(
        continuous.equity_curve, resumed.equity_curve,
        "{label}: equity curve"
    );
    assert_eq!(
        continuous.daily_pnl, resumed.daily_pnl,
        "{label}: daily pnl"
    );
    assert_eq!(
        continuous.integrity_gaps_seen, resumed.integrity_gaps_seen,
        "{label}: integrity gaps"
    );
    // Strongest check: the whole report, including the series and assumptions.
    assert_eq!(continuous, resumed, "{label}: full report differs");
}

/// Run the Parquet tape in batches of `batch` steps, checkpointing exactly like the
/// worker (snapshot + cursor + applied-only cursor anchor) and resuming until the tape
/// is exhausted. Returns the accumulated final report.
fn run_batched_streaming(
    dir: &Path,
    filter: &EventFilter,
    budget: &StreamBudget,
    tape_fp: &str,
    spec: &RunSpec,
    batch: usize,
) -> HistoricalReport {
    let metrics = scan_tape_metrics(dir, filter, None, budget.clone()).unwrap();
    let mut resume: Option<Resume> = None;
    for attempt in 0..64 {
        assert!(attempt < 63, "batched replay did not finish");
        let cursor = resume.as_ref().and_then(|item| item.tape_cursor.clone());
        let mut merge = MergedReplayEvents::open_with_cursor(
            dir,
            filter,
            None,
            budget.clone(),
            cursor.as_ref(),
        )
        .unwrap();
        let mut batch_spec = spec.clone();
        batch_spec.max_steps = Some(batch);
        let output = {
            let mut fallible = FallibleMerge::new(&mut merge);
            let output = run_gdsm_streaming(
                &mut fallible,
                Some(metrics.seconds_total as usize),
                &batch_spec,
                resume.clone(),
                &mut None,
                &mut None,
            )
            .unwrap();
            assert!(fallible.take_error().is_none());
            output
        };
        if !output.report.stopped {
            return output.report;
        }
        let mut next = Resume::carry(&output);
        next.tape_cursor = Some(merge.checkpoint_cursor(
            tape_fp.to_string(),
            output.processed_through.as_ref(),
            output.unprocessed_event.as_ref(),
        ));
        resume = Some(next);
    }
    unreachable!()
}

/// Same batching, but through the vector path: no cursor, so the engine rebuilds books
/// from the tape and skips the already-processed steps itself.
fn run_batched_vector(events: &[ReplayEvent], spec: &RunSpec, batch: usize) -> HistoricalReport {
    let mut resume: Option<Resume> = None;
    for attempt in 0..64 {
        assert!(attempt < 63, "batched vector replay did not finish");
        let mut batch_spec = spec.clone();
        batch_spec.max_steps = Some(batch);
        let output = run_gdsm(events.to_vec(), &batch_spec, resume.clone()).unwrap();
        if !output.report.stopped {
            return output.report;
        }
        resume = Some(Resume::carry(&output));
    }
    unreachable!()
}

#[test]
fn synthetic_tape_batched_resume_matches_continuous() {
    let dir = temp_dir("stream");
    write_synthetic_v2_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let paths = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap();
    let tape_fp = tape_fingerprint(&paths, &filter);
    let spec = pommarket::historical_backtest::synthetic_spec(dec("10000"), 0);

    let continuous = run_gdsm(load_events(&dir, &filter).unwrap(), &spec, None)
        .unwrap()
        .report;
    assert!(continuous.fills >= 1, "fixture must trade: {continuous:?}");
    assert!(continuous.merges >= 1, "fixture must merge: {continuous:?}");

    for batch in [1usize, 2, 3, 120] {
        let resumed = run_batched_streaming(&dir, &filter, &budget, &tape_fp, &spec, batch);
        assert_equivalent(&format!("streaming batch={batch}"), &continuous, &resumed);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn scripted_partial_fills_inventory_and_merges_resume_matches_continuous() {
    let events = scripted_events();
    let spec = script_spec(dec("10000"));
    let continuous = run_gdsm(events.clone(), &spec, None).unwrap().report;
    assert!(continuous.fills >= 1, "script must fill: {continuous:?}");
    assert!(
        continuous.partial_fills >= 1,
        "script must produce a partial fill: {continuous:?}"
    );
    assert!(
        !continuous.open_inventory.is_empty(),
        "script must leave open inventory: {continuous:?}"
    );

    for batch in [1usize, 2, 3, 5] {
        let resumed = run_batched_vector(&events, &spec, batch);
        assert_equivalent(&format!("vector batch={batch}"), &continuous, &resumed);
    }
}

#[test]
fn checkpoint_rewinds_the_prefetched_boundary_event() {
    let dir = temp_dir("boundary");
    write_synthetic_v2_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let paths = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap();
    let tape_fp = tape_fingerprint(&paths, &filter);
    let metrics = scan_tape_metrics(&dir, &filter, None, budget.clone()).unwrap();
    let mut spec = pommarket::historical_backtest::synthetic_spec(dec("10000"), 0);
    spec.max_steps = Some(1);

    let mut merge = MergedReplayEvents::open(&dir, &filter, None, budget.clone()).unwrap();
    let output = {
        let mut fallible = FallibleMerge::new(&mut merge);
        let output = run_gdsm_streaming(
            &mut fallible,
            Some(metrics.seconds_total as usize),
            &spec,
            None,
            &mut None,
            &mut None,
        )
        .unwrap();
        assert!(fallible.take_error().is_none());
        output
    };
    assert!(output.report.stopped);
    assert_eq!(output.report.next_step, 1);
    let prefetched = output
        .unprocessed_event
        .as_ref()
        .expect("one batch of one step must leave a prefetched boundary event");
    let raw_consumed = merge.events_yielded();
    let cursor = merge.checkpoint_cursor(
        tape_fp.clone(),
        output.processed_through.as_ref(),
        output.unprocessed_event.as_ref(),
    );
    assert_eq!(
        cursor.events_consumed + 1,
        raw_consumed,
        "checkpoint must not count the unapplied look-ahead event"
    );
    assert_ne!(
        cursor.last_key.segment_sha.is_empty() && cursor.last_key.ts_ms == 0,
        true,
        "cursor must anchor on the last applied event"
    );

    // Resuming from the checkpoint must replay that event, i.e. the next batch starts at
    // the second that owned it and the tape still ends with the same step count.
    let mut resume = Resume::carry(&output);
    resume.tape_cursor = Some(cursor);
    let mut spec_rest = spec.clone();
    spec_rest.max_steps = None;
    let mut merge_next = MergedReplayEvents::open_with_cursor(
        &dir,
        &filter,
        None,
        budget.clone(),
        resume.tape_cursor.as_ref(),
    )
    .unwrap();
    let resumed = {
        let mut fallible = FallibleMerge::new(&mut merge_next);
        let output = run_gdsm_streaming(
            &mut fallible,
            Some(metrics.seconds_total as usize),
            &spec_rest,
            Some(resume),
            &mut None,
            &mut None,
        )
        .unwrap();
        assert!(fallible.take_error().is_none());
        output
    };
    assert!(!resumed.report.stopped);
    assert_eq!(
        resumed.report.next_step, metrics.seconds_total as usize,
        "all seconds must be replayed exactly once"
    );
    // The journal is carried across resumes, so the first *new* entry is the first step
    // of the resumed batch: it must be the second that owned the prefetched event.
    let carried = output.report.journal.len();
    let first_resumed_ts = resumed.report.journal.get(carried).map(|row| row.ts);
    assert_eq!(
        first_resumed_ts,
        Some(prefetched.ts_ms.div_euclid(1000)),
        "resumed batch must start at the prefetched boundary second"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rejects_mismatched_tape_fingerprint_on_cursor() {
    let dir = temp_dir("bad-cursor");
    write_synthetic_v2_tape(&dir).unwrap();
    refresh_catalog(&dir).unwrap();
    let filter = EventFilter::default();
    let budget = StreamBudget::from_limits(&ReplayLimits::default());
    let bad = TapeCursor {
        tape_fingerprint: "deadbeef".into(),
        segment_positions: vec![],
        last_key: pommarket::historical_backtest::EventOrderKey {
            ts_ms: 0,
            ordinal: 0,
            segment_sha: String::new(),
            row_index: 0,
        },
        events_consumed: 0,
    };
    match MergedReplayEvents::open_with_cursor(&dir, &filter, None, budget, Some(&bad)) {
        Err(err) => assert!(err.contains("fingerprint")),
        Ok(_) => panic!("expected fingerprint mismatch"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

fn multi_market_spec(markets: Vec<MarketSpec>, capital: Decimal) -> RunSpec {
    let mut config = paper_10k();
    config.all_binary = true;
    config.fee_bps = 0;
    config.max_daily_loss_usd = Decimal::ZERO;
    config.min_clip_usd = dec("10");
    config.max_clip_usd = dec("40");
    RunSpec {
        capital,
        markets,
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: SimMode::Conservative,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: ReplayIntegrityMode::GapAware,
    }
}

/// The production shape for a large archive: more leaves than the merge fan-in, so the
/// stream is a rewritten intermediate merge. Its cursor must still advance per batch.
#[test]
fn fan_in_batched_resume_matches_continuous() {
    let dir = temp_dir("fanin");
    let markets = pommarket::historical_backtest::write_multi_market_v2_tape(&dir, 2).unwrap();
    refresh_catalog(&dir).unwrap();
    let mut filter = EventFilter::default();
    filter.conditions = markets
        .iter()
        .map(|market| market.condition_id.clone())
        .collect();
    let limits = ReplayLimits {
        max_merge_fan_in: 2,
        ..ReplayLimits::default()
    };
    let budget = StreamBudget::from_limits(&limits);
    let paths = list_sorted_parquet_paths_for_filter(&dir, &filter).unwrap();
    assert!(
        paths.len() > limits.max_merge_fan_in,
        "fixture must exercise the fan-in path ({} leaves, fan-in {})",
        paths.len(),
        limits.max_merge_fan_in
    );
    let tape_fp = tape_fingerprint(&paths, &filter);
    let spec = multi_market_spec(markets, dec("10000"));
    let continuous = run_gdsm(load_events(&dir, &filter).unwrap(), &spec, None)
        .unwrap()
        .report;
    assert!(continuous.fills >= 1, "fixture must trade: {continuous:?}");

    for batch in [1usize, 2, 3] {
        let resumed = run_batched_streaming(&dir, &filter, &budget, &tape_fp, &spec, batch);
        assert_equivalent(&format!("fan-in batch={batch}"), &continuous, &resumed);
    }
    let _ = std::fs::remove_dir_all(dir);
}
