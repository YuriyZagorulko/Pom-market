//! GDSM historical run. Decisions, fills, and merges come from `gdsm::step`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rust_decimal::prelude::MathematicalOps;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::str::FromStr;

use crate::gdsm::{
    self, step, Aggressor, DecisionAudit, EngineState, EventTrigger, FillRecord, GdsmConfig, Leg,
    MarketSnap, QuoteMode, SimMode, StepInput,
};

use super::catalog::{Catalog, MarketEntry};
use super::replay::{apply_book, sort_events, ReplayEvent, ReplayKind};
use super::segment_stream::EventOrderKey;
use super::TapeCursor;

pub const STRATEGY_VERSION: &str = "gdsm-step-1";
pub const EXECUTION_MODEL: &str = "gdsm-paper-step";

#[derive(Clone, Debug)]
pub struct MarketSpec {
    pub condition_id: String,
    pub yes_token: String,
    pub no_token: String,
    pub title: String,
    pub event_group: String,
    pub end_ts: i64,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct RunSpec {
    pub capital: Decimal,
    pub markets: Vec<MarketSpec>,
    pub quote_mode: QuoteMode,
    pub sim_mode: SimMode,
    pub config: GdsmConfig,
    pub slippage_bps: i32,
    pub latency_ms: i64,
    pub max_steps: Option<usize>,
    pub integrity_mode: super::replay_integrity::ReplayIntegrityMode,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExecutionModel {
    pub strategy_version: String,
    pub execution_model: String,
    pub fee_model: String,
    pub slippage_model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CurvePoint {
    pub ts: i64,
    pub value: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DailyPnl {
    pub day: i64,
    pub pnl: Decimal,
}

/// Bound on persisted lifecycle events per run (keeps the report size sane).
pub const MAX_ORDER_EVENTS: usize = 20_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct JournalEntry {
    pub ts: i64,
    pub notes: Vec<String>,
    pub placed: Vec<String>,
    pub fills: u64,
    pub merges: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StepAuditEnvelope {
    pub step_index: i64,
    pub historical_ts: i64,
    pub triggers: Vec<EventTrigger>,
    pub decisions: Vec<DecisionAudit>,
}

/// Per-second replay row for UI and `gdsm_replay_journal`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StepRecord {
    pub ts: i64,
    pub yes_mid: Option<Decimal>,
    pub no_mid: Option<Decimal>,
    pub notes: Vec<String>,
    pub placed: Vec<String>,
    pub fills: u64,
    pub merges: u64,
    pub balance_after: Decimal,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InventoryView {
    pub condition_id: String,
    pub yes_shares: Decimal,
    pub no_shares: Decimal,
    pub paired: Decimal,
    pub residual_yes: Decimal,
    pub residual_no: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SegmentRef {
    pub sha256: String,
    pub provider: String,
    pub dataset: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HistoricalReport {
    pub strategy_id: String,
    pub strategy_version: String,
    pub execution_model: String,
    pub fee_model: String,
    pub slippage_model: String,
    pub initial_capital: Decimal,
    pub final_capital: Decimal,
    pub net_pnl: Decimal,
    pub roi: Decimal,
    pub max_drawdown: Decimal,
    pub equity_curve: Vec<CurvePoint>,
    pub cumulative_pnl: Vec<CurvePoint>,
    pub drawdown_curve: Vec<CurvePoint>,
    pub daily_pnl: Vec<DailyPnl>,
    pub orders: u64,
    pub fills: u64,
    pub partial_fills: u64,
    pub rejected: u64,
    pub paired_markets: u64,
    pub merges: u64,
    pub fees: Decimal,
    pub open_inventory: Vec<InventoryView>,
    pub realized_pnl: Decimal,
    pub unrealized_pnl: Decimal,
    pub journal: Vec<JournalEntry>,
    /// Every order-lifecycle transition the engine emitted (submitted / partially_filled /
    /// filled / cancel_scheduled / cancelled / expired / repriced). Bounded to keep reports small.
    #[serde(default)]
    pub order_events: Vec<crate::gdsm::OrderEvent>,
    pub segments: Vec<SegmentRef>,
    pub fingerprint: String,
    pub assumptions: Vec<String>,
    pub gaps: u64,
    /// Book-freshness attribution for every market-step of this run (fresh / stale / gap /
    /// waiting for the first snapshot / expired). Additive and backward compatible.
    #[serde(default)]
    pub book_freshness: BookFreshnessCounters,
    /// How the run's books were initialised and how much of the window was simulated on
    /// usable books. Additive and backward compatible.
    #[serde(default)]
    pub initialization: ReplayInitialization,
    pub stopped: bool,
    pub next_step: usize,
    #[serde(default)]
    pub integrity_gaps_seen: u64,
    #[serde(default)]
    pub integrity_snapshots_after_gap: u64,
    #[serde(default)]
    pub integrity_notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SerializableTokenBook {
    pub bids: Vec<(String, String)>,
    pub asks: Vec<(String, String)>,
    pub tick: String,
    pub snapshot_ms: Option<i64>,
    /// Freshness of the last applied book-state event. Older checkpoints (written before this
    /// field existed) deserialize as `None` and fall back to `snapshot_ms`.
    #[serde(default)]
    pub update_ms: Option<i64>,
    pub gap: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplaySnapshot {
    pub books: BTreeMap<String, SerializableTokenBook>,
    pub history: Vec<(i64, BTreeMap<String, SerializableTokenBook>)>,
    pub last_mid: BTreeMap<String, String>,
    pub mid_window: BTreeMap<String, Vec<String>>,
    pub segment_shas: Vec<String>,
    #[serde(default)]
    pub segment_refs: Vec<SegmentRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resume {
    pub state: EngineState,
    pub next_step: usize,
    /// Report series produced by the steps before `next_step`.
    /// A process restart keeps them so the finished report matches a continuous run.
    #[serde(default)]
    pub journal: Vec<JournalEntry>,
    #[serde(default)]
    pub equity_curve: Vec<CurvePoint>,
    #[serde(default)]
    pub drawdown_curve: Vec<CurvePoint>,
    #[serde(default)]
    pub daily_pnl: Vec<DailyPnl>,
    #[serde(default)]
    pub rejected_notes: BTreeSet<String>,
    /// Order-lifecycle audit events emitted before `next_step` (capped at `MAX_ORDER_EVENTS`).
    #[serde(default)]
    pub order_events: Vec<crate::gdsm::OrderEvent>,
    /// Gap rows seen before `next_step` (report `gaps` must not reset per batch).
    #[serde(default)]
    pub gaps: u64,
    /// Book-freshness counters accumulated before `next_step`.
    #[serde(default)]
    pub book_freshness: BookFreshnessCounters,
    /// Book initialisation and coverage accumulated before `next_step`.
    #[serde(default)]
    pub initialization: ReplayInitialization,
    /// Integrity counters accumulated before `next_step`.
    #[serde(default)]
    pub integrity: super::replay_integrity::ReplayIntegrityReport,
    #[serde(default)]
    pub tape_cursor: Option<TapeCursor>,
    #[serde(default)]
    pub replay_snapshot: Option<ReplaySnapshot>,
}

impl Resume {
    pub fn carry(output: &RunOutput) -> Self {
        Self {
            state: output.state.clone(),
            next_step: output.report.next_step,
            journal: output.report.journal.clone(),
            equity_curve: output.report.equity_curve.clone(),
            drawdown_curve: output.report.drawdown_curve.clone(),
            daily_pnl: output.report.daily_pnl.clone(),
            rejected_notes: output
                .report
                .journal
                .iter()
                .flat_map(|entry| entry.notes.iter().cloned())
                .filter(|note| {
                    note.contains("insufficient")
                        || note.contains("capital limit")
                        || note.contains("rejected")
                })
                .collect(),
            order_events: output.report.order_events.clone(),
            tape_cursor: output.tape_cursor.clone(),
            replay_snapshot: output.replay_snapshot.clone(),
            gaps: output.report.gaps,
            integrity: output.integrity.clone(),
            book_freshness: output.report.book_freshness,
            initialization: output.report.initialization.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Coverage {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct RunOutput {
    pub report: HistoricalReport,
    pub state: EngineState,
    pub replay_snapshot: Option<ReplaySnapshot>,
    pub tape_cursor: Option<TapeCursor>,
    /// Order key of the last event actually applied to the engine in this batch.
    /// A caller that persists a tape cursor must anchor `last_key` here.
    pub processed_through: Option<EventOrderKey>,
    /// First event of the next step: pulled from the stream while detecting the group
    /// boundary, but never applied. A cursor checkpoint must rewind it so the resumed
    /// run replays it (otherwise the first event of every batch boundary is lost).
    pub unprocessed_event: Option<ReplayEvent>,
    /// Integrity counters for this batch (carried across resumes by `Resume`).
    pub integrity: super::replay_integrity::ReplayIntegrityReport,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Preflight {
    pub ready: bool,
    pub reasons: Vec<String>,
    pub markets: usize,
    pub assumptions: Vec<String>,
}

pub fn assumptions() -> Vec<String> {
    vec![
        "GDSM uses its paper step. A quote is not a live order and a merge is not a Polygon transaction.".into(),
        "The GDSM clock is Unix seconds. Rows inside one second apply in (timestamp, ordinal, sha, row) order before the step.".into(),
        "A new quote cannot fill on a print from the same second. The fill price is the later print, not the price seen when the quote was chosen.".into(),
        "The archive does not contain our queue position. Conservative mode ignores a print at the limit. An optimistic queue fill is an estimate.".into(),
        "Configured slippage worsens the print before the step. It is not a measured historical slippage.".into(),
        "YES/NO labels and the market end time come from the run when the parquet row does not carry them.".into(),
        "Volatility and jump use only mids already seen. A gap makes both books unusable until each token has a new snapshot.".into(),
        "Books at the start of the window are rebuilt from the recording before it: each token's last full snapshot within 24 hours and every level change after it. Nothing is stepped, quoted or filled before the window, and no event from inside the window is used early. A market without both books waits for its first snapshots inside the window and is not simulated until then.".into(),
        "A book that has not changed for longer than the freshness limit stays usable while the recording shows no gap for its tokens: the recorded stream carries every change, and a lost stream is recorded as a gap. The live strategy needs a REST confirmation for the same book.".into(),
        "Inside one second the step sees the book after every row of that second. A print can fill an older order at the print price. It cannot fill the quote placed by the same step.".into(),
        "Residual unpaired shares stay invested. They are not marked to market and are not realized profit.".into(),
        "Daily PnL uses UTC unix days (timestamp / 86400).".into(),
        "One print size is shared across resting orders. A later order cannot take shares an earlier order already took.".into(),
        "RTDS, Data API, and Polygon rows can add prints. They do not contain an L2 book, so they cannot carry a GDSM backtest alone.".into(),
        "Paper accounting, Copy Trading, and the archive checkpoints are not written.".into(),
    ]
}

pub fn preflight(
    catalog: &Catalog,
    markets: &[MarketSpec],
    sources: &[String],
    coverage: &Coverage,
) -> Preflight {
    let mut reasons = Vec::new();
    if markets.is_empty() {
        reasons.push("select at least one market".into());
    }
    if coverage
        .from_ms
        .is_some_and(|from| coverage.to_ms.is_some_and(|to| from > to))
    {
        reasons.push("the requested period ends before it starts".into());
    }
    // Capture V2 is the only replay source. `classify` refuses a V1 `l2_capture` tape;
    // the V1 segment catalog is not consulted.
    match crate::historical_backtest::v2_source::classify(sources) {
        Err(message) => reasons.push(message),
        Ok(crate::historical_backtest::v2_source::ReplaySource::V2Only) => {
            reasons.extend(crate::historical_backtest::v2_source::explain(
                Some(catalog),
                sources,
                markets,
                coverage,
            ));
        }
    }
    Preflight {
        ready: reasons.is_empty(),
        reasons,
        markets: markets.len(),
        assumptions: assumptions(),
    }
}

pub fn validate_market(market: &MarketSpec) -> Result<(), String> {
    if market.condition_id.is_empty() {
        return Err("condition id is empty".into());
    }
    if market.yes_token.is_empty() || market.no_token.is_empty() {
        return Err(format!(
            "{} needs explicit YES and NO token ids",
            market.condition_id
        ));
    }
    if market.yes_token == market.no_token {
        return Err(format!(
            "{} YES and NO token ids are the same",
            market.condition_id
        ));
    }
    if market.end_ts <= 0 {
        return Err(format!(
            "{} needs an explicit expiration timestamp",
            market.condition_id
        ));
    }
    Ok(())
}

/// True when catalogued L2 span intersects the requested window (inclusive). Empty window means no period constraint.
pub fn catalog_period_overlaps_request(
    entry: &MarketEntry,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> bool {
    let (Some(min), Some(max)) = (entry.min_ts_ms, entry.max_ts_ms) else {
        return from_ms.is_none() && to_ms.is_none();
    };
    match (from_ms, to_ms) {
        (None, None) => true,
        // Requested window starts at `from`: catalog must include that instant.
        (Some(from), None) => min <= from && max >= from,
        // Requested window ends at `to`: catalog must include that instant.
        (None, Some(to)) => min <= to && max >= to,
        (Some(from), Some(to)) if from > to => false,
        (Some(from), Some(to)) => max >= from && min <= to,
    }
}

pub fn run_gdsm(
    events: Vec<ReplayEvent>,
    spec: &RunSpec,
    resume: Option<Resume>,
) -> Result<RunOutput, String> {
    let mut none = None;
    let mut no_audit = None;
    run_gdsm_with_records(events, spec, resume, &mut none, &mut no_audit)
}

/// Run GDSM over a globally sorted event iterator (streaming merge). Caller must pass
/// `total_seconds_hint` when resuming so the saved cursor can be validated.
pub fn run_gdsm_streaming<I>(
    sorted_events: I,
    total_seconds_hint: Option<usize>,
    spec: &RunSpec,
    resume: Option<Resume>,
    step_records: &mut Option<Vec<StepRecord>>,
    audit_envelopes: &mut Option<Vec<StepAuditEnvelope>>,
) -> Result<RunOutput, String>
where
    I: Iterator<Item = ReplayEvent>,
{
    run_gdsm_sorted_iter(
        sorted_events,
        total_seconds_hint,
        spec,
        resume,
        step_records,
        audit_envelopes,
        None,
        None,
        None,
        None,
    )
}

pub struct ReplayExecutionProgress {
    pub events_processed: u64,
    pub seconds_processed: u64,
}

pub fn run_gdsm_with_records(
    events: Vec<ReplayEvent>,
    spec: &RunSpec,
    resume: Option<Resume>,
    step_records: &mut Option<Vec<StepRecord>>,
    audit_envelopes: &mut Option<Vec<StepAuditEnvelope>>,
) -> Result<RunOutput, String> {
    if spec.capital <= Decimal::ZERO {
        return Err("capital must be positive".into());
    }
    if spec.markets.is_empty() {
        return Err("select at least one market".into());
    }
    for market in &spec.markets {
        validate_market(market)?;
    }
    let mut integrity = super::replay_integrity::ReplayIntegrityReport::default();
    super::replay_integrity::assess_tape(&events, spec.integrity_mode)?;
    let mut events = events;
    sort_events(&mut events);
    let total_seconds = count_event_seconds(&events);
    run_gdsm_sorted_iter(
        events.into_iter(),
        Some(total_seconds),
        spec,
        resume,
        step_records,
        audit_envelopes,
        Some(&mut integrity),
        None,
        None,
        None,
    )
}

/// The engine config a replay steps with. A replay hands every recorded print to the step
/// whose clock has reached the print's own timestamp, so there is no feed lag to wait for:
/// the live paper late-print grace (`late_print_grace_secs`, F1 2026-12-11) is forced to 0 and
/// replay cancel timing stays exactly what it was. The stored run config is not changed.
fn replay_engine_config(config: &crate::gdsm::GdsmConfig) -> crate::gdsm::GdsmConfig {
    let mut engine = config.clone();
    engine.late_print_grace_secs = 0;
    engine
}

pub(crate) fn run_gdsm_sorted_iter<I>(
    sorted_events: I,
    total_seconds_hint: Option<usize>,
    spec: &RunSpec,
    resume: Option<Resume>,
    step_records: &mut Option<Vec<StepRecord>>,
    audit_envelopes: &mut Option<Vec<StepAuditEnvelope>>,
    integrity_seed: Option<&mut super::replay_integrity::ReplayIntegrityReport>,
    memory: Option<&super::segment_stream::StreamBudget>,
    warm: Option<WarmBooks>,
    mut audit_sink: Option<&mut dyn FnMut(StepAuditEnvelope) -> Result<(), String>>,
) -> Result<RunOutput, String>
where
    I: Iterator<Item = ReplayEvent>,
{
    if spec.capital <= Decimal::ZERO {
        return Err("capital must be positive".into());
    }
    if spec.markets.is_empty() {
        return Err("select at least one market".into());
    }
    for market in &spec.markets {
        validate_market(market)?;
    }
    let engine_config = replay_engine_config(&spec.config);
    let snapshot_mode = resume
        .as_ref()
        .and_then(|item| item.replay_snapshot.clone());
    // A resume that carries both a snapshot and a tape cursor is fed a stream that has
    // already been positioned at that cursor. Anything else (full-tape vector resume, or
    // a cursor whose fingerprint no longer matches) starts at the beginning of the tape
    // and the engine itself has to skip the already-processed steps.
    let stream_at_cursor = resume
        .as_ref()
        .is_some_and(|item| item.tape_cursor.is_some() && item.replay_snapshot.is_some());
    let carried = match resume {
        Some(item) => {
            if total_seconds_hint.is_some_and(|total| item.next_step > total) {
                return Err("resume step is past the tape".into());
            }
            if item.state.capital.bankroll != spec.capital {
                return Err("resume bankroll does not match this run".into());
            }
            if !item.state.capital.identity_ok() {
                return Err("resume capital identity is broken".into());
            }
            if item.next_step == 0
                && (!item.state.fills.is_empty()
                    || !item.state.orders.is_empty()
                    || !item.state.merges.is_empty())
            {
                return Err(
                    "resume cursor is at the start but the saved state already has activity".into(),
                );
            }
            let daily = item
                .daily_pnl
                .into_iter()
                .map(|row| (row.day, row.pnl))
                .collect::<BTreeMap<_, _>>();
            (
                item.state,
                item.next_step,
                item.journal,
                item.equity_curve,
                item.drawdown_curve,
                daily,
                item.rejected_notes,
                item.order_events,
                item.gaps,
                item.integrity,
                item.book_freshness,
                item.initialization,
            )
        }
        None => (
            EngineState::new(spec.capital),
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            BTreeSet::new(),
            Vec::new(),
            0,
            super::replay_integrity::ReplayIntegrityReport::default(),
            BookFreshnessCounters::default(),
            ReplayInitialization::default(),
        ),
    };
    let (
        mut state,
        start,
        mut journal,
        mut equity,
        mut drawdown,
        mut daily,
        mut rejected_notes,
        mut order_events,
        carried_gaps,
        carried_integrity,
        mut book_freshness,
        mut initialization,
    ) = carried;
    let mut integrity = integrity_seed
        .cloned()
        .unwrap_or_else(|| carried_integrity.clone());
    let mut books: BTreeMap<String, TokenBook> = snapshot_mode
        .as_ref()
        .map(|snap| restore_books(&snap.books))
        .unwrap_or_default();
    let mut history: VecDeque<(i64, BTreeMap<String, TokenBook>)> = snapshot_mode
        .as_ref()
        .map(|snap| restore_history(&snap.history))
        .unwrap_or_default();
    // A run only uses the tokens in its own market specification. Keep all tape
    // events and gap accounting, but do not retain unrelated markets' books in
    // every latency-history snapshot.
    let selected_tokens: BTreeSet<&str> = spec
        .markets
        .iter()
        .flat_map(|market| [market.yes_token.as_str(), market.no_token.as_str()])
        .collect();
    books.retain(|token, book| selected_tokens.contains(token.as_str()) || book.gap);
    for (_, snapshot) in &mut history {
        snapshot.retain(|token, book| selected_tokens.contains(token.as_str()) || book.gap);
    }
    let history_window_ms = book_history_window_ms(spec);
    initialization.markets_total = spec.markets.len() as u64;
    if let Some(warm) = warm.filter(|_| snapshot_mode.is_none() && start == 0) {
        // The books as they stood just before the window. They enter the history at
        // their own time, so a run with latency does not see them early.
        initialization.warmup_lookback_secs = warm.lookback_ms / 1000;
        initialization.warmup_events = warm.events_applied;
        initialization.initialized_at_start = spec
            .markets
            .iter()
            .filter(|market| {
                [&market.yes_token, &market.no_token]
                    .into_iter()
                    .all(|token| warm.books.get(token).is_some_and(TokenBook::is_valid))
            })
            .map(|market| market.condition_id.clone())
            .collect();
        books = warm.books;
        books.retain(|token, _| selected_tokens.contains(token.as_str()));
        history.push_back((warm.as_of_ms, books.clone()));
    }
    let mut last_mid: BTreeMap<String, Decimal> = snapshot_mode
        .as_ref()
        .map(|snap| restore_decimals(&snap.last_mid))
        .unwrap_or_default();
    let mut mid_window: BTreeMap<String, Vec<Decimal>> = snapshot_mode
        .as_ref()
        .map(|snap| restore_mid_window(&snap.mid_window))
        .unwrap_or_default();
    let mut gaps = carried_gaps;
    let mut stopped = false;
    let mut next_step = total_seconds_hint.unwrap_or(0);
    let mut executed = 0usize;
    let mut segment_seen: BTreeSet<String> = snapshot_mode
        .as_ref()
        .map(|snap| snap.segment_shas.iter().cloned().collect())
        .unwrap_or_default();
    let mut segment_refs_out: Vec<SegmentRef> = snapshot_mode
        .as_ref()
        .map(|snap| snap.segment_refs.clone())
        .unwrap_or_default();
    let mut grouper = SecondGrouper::new(sorted_events);
    // Absolute step index. When the caller handed us a stream already positioned at the
    // resume cursor, the first group *is* step `start`; starting the counter at zero
    // would make the engine skip that many real steps (and reuse audit step indices).
    let mut index = if stream_at_cursor { start } else { 0 };
    let mut processed_through: Option<EventOrderKey> = None;
    let mut retained_payload_bytes = 0usize;
    while let Some((second, rows)) = grouper.next_group() {
        let skip_step = index < start;
        // Carried snapshot already reflects books through `start`; do not replay those seconds.
        if snapshot_mode.is_some() && skip_step {
            index += 1;
            continue;
        }
        let mut prints: BTreeMap<String, Vec<crate::gdsm::Print>> = BTreeMap::new();
        for event in &rows {
            if !selected_tokens.contains(event.token_id.as_str()) {
                match &event.kind {
                    ReplayKind::Gap { .. } => {
                        books
                            .entry(event.token_id.clone())
                            .or_default()
                            .invalidate();
                        gaps += 1;
                        super::replay_integrity::on_gap_event(&mut integrity, spec.integrity_mode);
                    }
                    ReplayKind::Book { .. } => {
                        if books.remove(&event.token_id).is_some_and(|book| book.gap) {
                            super::replay_integrity::on_snapshot_after_gap(&mut integrity);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let book = books.entry(event.token_id.clone()).or_default();
            match &event.kind {
                ReplayKind::Gap { .. } => {
                    gaps += 1;
                    book.invalidate();
                    super::replay_integrity::on_gap_event(&mut integrity, spec.integrity_mode);
                    if spec.integrity_mode
                        == super::replay_integrity::ReplayIntegrityMode::Diagnostic
                    {
                        continue;
                    }
                }
                ReplayKind::Trade {
                    id,
                    price,
                    size,
                    aggressor_sell,
                } => {
                    // Trades never refresh book freshness: they are not book state.
                    if book.gap {
                        continue;
                    }
                    let Some(leg) = leg_of(event, spec) else {
                        continue;
                    };
                    let worsened = worsen(*price, spec.slippage_bps);
                    prints.entry(event.condition_id.clone()).or_default().push(
                        crate::gdsm::Print {
                            id: id.clone(),
                            leg,
                            price: worsened,
                            size: *size,
                            ts: second,
                            aggressor: if *aggressor_sell {
                                Aggressor::Sell
                            } else {
                                Aggressor::Buy
                            },
                        },
                    );
                }
                other => {
                    let was_gap = book.gap;
                    let snapshot = book.apply_book_event(other, event.ts_ms);
                    if snapshot && was_gap {
                        super::replay_integrity::on_snapshot_after_gap(&mut integrity);
                    }
                }
            }
        }
        history.push_back((second * 1000, books.clone()));
        trim_book_history(&mut history, second * 1000 - history_window_ms);
        let empty_books = BTreeMap::new();
        let visible = books_at(&history, second * 1000 - spec.latency_ms.max(0))
            .unwrap_or(&empty_books);
        let snaps = snaps_of(
            spec,
            second,
            &visible,
            &prints,
            &mut last_mid,
            &mut mid_window,
        );
        let (yes_mid, no_mid) = snap_mids(spec, &snaps);
        if skip_step {
            index += 1;
            continue;
        }
        // Structured book-freshness diagnostics (one increment per market-step). Mirrors the
        // engine's `detect_regime` inputs so a halted step can be attributed to a genuine
        // stale feed, a gap, or a market that has not produced its first snapshot yet.
        for market in &spec.markets {
            if second >= market.end_ts {
                book_freshness.expired += 1;
                continue;
            }
            initialization.market_steps += 1;
            let (Some(yes), Some(no)) = (
                visible.get(&market.yes_token),
                visible.get(&market.no_token),
            ) else {
                book_freshness.waiting_snapshot += 1;
                continue;
            };
            if yes.gap || no.gap {
                book_freshness.invalid_gap += 1;
                continue;
            }
            match (yes.book_ts_ms(), no.book_ts_ms()) {
                (Some(yes_ts), Some(no_ts)) => {
                    // A valid book that has not changed for longer than the freshness
                    // limit is still the venue's book: the recording was continuous (a
                    // reconnect writes a gap for every token).
                    if second - yes_ts.min(no_ts) / 1000 > spec.config.book_stale_secs {
                        book_freshness.quiet_confirmed += 1;
                    } else {
                        book_freshness.fresh += 1;
                    }
                    initialization.usable_market_steps += 1;
                    if initialization
                        .markets_with_valid_books
                        .insert(market.condition_id.clone())
                    {
                        initialization
                            .first_usable_ts
                            .get_or_insert(second);
                    }
                }
                _ => book_freshness.waiting_snapshot += 1,
            }
        }
        let before_fills = state.fills.len();
        let before_realized = state.capital.realized;
        let pre_state = state.clone();
        let report = step(
            &mut state,
            StepInput {
                now: second,
                mode: spec.quote_mode,
                sim: spec.sim_mode,
                config: &engine_config,
                snaps: &snaps,
            },
        );
        let mut decisions: Vec<DecisionAudit> = Vec::new();
        for fill in &report.new_fills {
            if report.audits.iter().any(|row| {
                row.related_fill_id.as_deref() == Some(fill.id.as_str())
                    || row.action == format!("FILL_{}", gdsm::leg_label(fill.leg))
            }) {
                continue;
            }
            decisions.push(fill_audit(
                &pre_state,
                &state,
                spec,
                fill,
                second,
                report.regime,
            ));
        }
        decisions.extend(report.audits.iter().cloned());
        if let Some(sink) = audit_sink.as_deref_mut() {
            // The caller keeps the audit outside the heap (a long replay's decisions
            // are far larger than everything else the job holds).
            sink(StepAuditEnvelope {
                step_index: index as i64,
                historical_ts: second,
                triggers: triggers_from_rows(&rows),
                decisions,
            })?;
        } else if let Some(envelopes) = audit_envelopes {
            envelopes.push(StepAuditEnvelope {
                step_index: index as i64,
                historical_ts: second,
                triggers: triggers_from_rows(&rows),
                decisions,
            });
        }
        if let Some(records) = step_records {
            let (yes_shares, no_shares) = inventory_totals(spec, &state);
            records.push(StepRecord {
                ts: second,
                yes_mid,
                no_mid,
                notes: report.notes.clone(),
                placed: report.placed.clone(),
                fills: (state.fills.len() - before_fills) as u64,
                merges: report.new_merges.len() as u64,
                balance_after: state.capital.equity(),
                yes_shares,
                no_shares,
            });
        }
        for note in &report.notes {
            if note.contains("insufficient")
                || note.contains("capital limit")
                || note.contains("rejected")
            {
                rejected_notes.insert(note.clone());
            }
        }
        if order_events.len() < MAX_ORDER_EVENTS {
            let room = MAX_ORDER_EVENTS - order_events.len();
            order_events.extend(report.order_events.iter().take(room).cloned());
        }
        if journal.last().map(|j| j.ts) != Some(second) {
            journal.push(JournalEntry {
                ts: second,
                notes: report.notes.clone(),
                placed: report.placed.clone(),
                fills: (state.fills.len() - before_fills) as u64,
                merges: report.new_merges.len() as u64,
            });
        }
        let eq = state.capital.equity();
        if equity.last().map(|p| p.ts) != Some(second) {
            equity.push(CurvePoint {
                ts: second,
                value: eq,
            });
            drawdown.push(CurvePoint {
                ts: second,
                value: state.max_drawdown,
            });
        }
        if let Some(memory) = memory {
            // Capacity of the vectors and owned strings we can measure directly.
            // The process guard covers allocator overhead, engine maps and other
            // allocations whose backing size these types do not expose.
            let mut owned = vec_storage(&journal)
                + vec_storage(&equity)
                + vec_storage(&drawdown)
                + vec_storage(&order_events);
            if let Some(records) = step_records {
                owned += vec_storage(records);
                if let Some(record) = records.last() {
                    retained_payload_bytes += string_vec_bytes(&record.notes) + string_vec_bytes(&record.placed);
                }
            }
            if let Some(envelopes) = audit_envelopes {
                owned += vec_storage(envelopes);
                if let Some(envelope) = envelopes.last() {
                    retained_payload_bytes += vec_storage(&envelope.triggers)
                        + vec_storage(&envelope.decisions)
                        + envelope.triggers.iter().map(|trigger| {
                            trigger.segment_sha.capacity() + trigger.kind.capacity() + trigger.token_id.capacity()
                        }).sum::<usize>();
                }
            }
            if let Some(entry) = journal.last() {
                retained_payload_bytes += string_vec_bytes(&entry.notes) + string_vec_bytes(&entry.placed);
            }
            let group = vec_storage(&rows)
                + rows.iter().map(super::segment_stream::event_heap_bytes).sum::<usize>();
            memory.account_executor(owned + group + retained_payload_bytes)?;
        }
        let day = second.div_euclid(86_400);
        *daily.entry(day).or_insert(Decimal::ZERO) += state.capital.realized - before_realized;
        executed += 1;
        for event in &rows {
            if event.segment_sha.is_empty() || !segment_seen.insert(event.segment_sha.clone()) {
                continue;
            }
            segment_refs_out.push(SegmentRef {
                sha256: event.segment_sha.clone(),
                provider: event.provider.clone(),
                dataset: event.dataset.clone(),
            });
        }
        index += 1;
        // Every row of this step has been applied to the engine: this is the cursor
        // anchor the caller must persist (not the look-ahead event below).
        processed_through = rows.last().map(EventOrderKey::from_event);
        if spec.max_steps.is_some_and(|limit| executed >= limit) {
            stopped = true;
            next_step = index;
            break;
        }
    }
    if !stopped {
        next_step = index;
    }
    // The grouping iterator peeks the first event of the next step to find the group
    // boundary, so that event has been pulled off the stream but never applied. It is
    // reported back so the caller can rewind the cursor and replay it on resume.
    let unprocessed_event = grouper.pending().cloned();
    let initial = spec.capital;
    let final_capital = state.capital.equity();
    let net = final_capital - initial;
    let roi = if initial > Decimal::ZERO {
        net / initial
    } else {
        Decimal::ZERO
    };
    let fees: Decimal = state.fills.iter().map(|fill| fill.fee).sum();
    let replay_snapshot = Some(snapshot_from_runtime(
        &books,
        &history,
        &last_mid,
        &mid_window,
        &segment_seen,
        &segment_refs_out,
    ));
    let segments = segment_refs_out;
    let fingerprint = idempotency_key(
        spec,
        &segments
            .iter()
            .map(|segment| segment.sha256.clone())
            .collect::<Vec<_>>(),
    );
    let report = HistoricalReport {
        strategy_id: "gdsm".into(),
        strategy_version: STRATEGY_VERSION.into(),
        execution_model: EXECUTION_MODEL.into(),
        fee_model: format!("gdsm-fee-bps:{}", spec.config.fee_bps),
        slippage_model: format!("worse-print-bps:{}", spec.slippage_bps),
        initial_capital: initial,
        final_capital,
        net_pnl: net,
        roi,
        max_drawdown: state.max_drawdown,
        cumulative_pnl: equity
            .iter()
            .map(|point| CurvePoint {
                ts: point.ts,
                value: point.value - initial,
            })
            .collect(),
        equity_curve: equity,
        drawdown_curve: drawdown,
        daily_pnl: daily
            .into_iter()
            .map(|(day, pnl)| DailyPnl { day, pnl })
            .collect(),
        orders: state.orders.len() as u64,
        fills: state.fills.len() as u64,
        partial_fills: count_partials(&state),
        rejected: rejected_notes.len() as u64,
        paired_markets: state.stats.markets_paired,
        merges: state.merges.len() as u64,
        fees,
        open_inventory: state
            .markets
            .values()
            .map(|market| InventoryView {
                condition_id: market.condition_id.clone(),
                yes_shares: market.yes_shares,
                no_shares: market.no_shares,
                paired: market.paired(),
                residual_yes: market.unpaired(Leg::Yes),
                residual_no: market.unpaired(Leg::No),
            })
            .collect(),
        realized_pnl: state.capital.realized,
        unrealized_pnl: state.unrealized_pair_pnl(&spec.config),
        order_events,
        journal,
        segments,
        fingerprint,
        assumptions: assumptions(),
        gaps,
        book_freshness,
        initialization,
        stopped,
        next_step,
        integrity_notes: integrity.notes.clone(),
        integrity_gaps_seen: integrity.gaps_seen,
        integrity_snapshots_after_gap: integrity.snapshots_after_gap,
    };
    Ok(RunOutput {
        report,
        state,
        replay_snapshot,
        tape_cursor: None,
        processed_through,
        unprocessed_event,
        integrity,
    })
}

fn snapshot_from_runtime(
    books: &BTreeMap<String, TokenBook>,
    history: &VecDeque<(i64, BTreeMap<String, TokenBook>)>,
    last_mid: &BTreeMap<String, Decimal>,
    mid_window: &BTreeMap<String, Vec<Decimal>>,
    segment_seen: &BTreeSet<String>,
    segment_refs: &[SegmentRef],
) -> ReplaySnapshot {
    ReplaySnapshot {
        books: books
            .iter()
            .map(|(k, v)| (k.clone(), serialize_book(v)))
            .collect(),
        history: history
            .iter()
            .map(|(ts, map)| {
                (
                    *ts,
                    map.iter()
                        .map(|(k, v)| (k.clone(), serialize_book(v)))
                        .collect(),
                )
            })
            .collect(),
        last_mid: last_mid
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string()))
            .collect(),
        mid_window: mid_window
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(ToString::to_string).collect()))
            .collect(),
        segment_shas: segment_seen.iter().cloned().collect(),
        segment_refs: segment_refs.to_vec(),
    }
}

fn serialize_book(book: &TokenBook) -> SerializableTokenBook {
    SerializableTokenBook {
        bids: book
            .bids
            .iter()
            .map(|(p, s)| (p.to_string(), s.to_string()))
            .collect(),
        asks: book
            .asks
            .iter()
            .map(|(p, s)| (p.to_string(), s.to_string()))
            .collect(),
        tick: book.tick.to_string(),
        snapshot_ms: book.snapshot_ms,
        update_ms: book.update_ms,
        gap: book.gap,
    }
}

fn restore_books(raw: &BTreeMap<String, SerializableTokenBook>) -> BTreeMap<String, TokenBook> {
    raw.iter()
        .map(|(k, v)| (k.clone(), deserialize_book(v)))
        .collect()
}

fn restore_history(
    raw: &[(i64, BTreeMap<String, SerializableTokenBook>)],
) -> VecDeque<(i64, BTreeMap<String, TokenBook>)> {
    raw.iter()
        .map(|(ts, map)| {
            (
                *ts,
                map.iter()
                    .map(|(k, v)| (k.clone(), deserialize_book(v)))
                    .collect(),
            )
        })
        .collect()
}

fn restore_decimals(raw: &BTreeMap<String, String>) -> BTreeMap<String, Decimal> {
    raw.iter()
        .filter_map(|(k, v)| Decimal::from_str(v).ok().map(|d| (k.clone(), d)))
        .collect()
}

fn restore_mid_window(raw: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<Decimal>> {
    raw.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.iter().filter_map(|s| Decimal::from_str(s).ok()).collect(),
            )
        })
        .collect()
}

fn deserialize_book(raw: &SerializableTokenBook) -> TokenBook {
    let mut book = TokenBook::default();
    // A checkpoint keeps the tick it was written with; anything unusable restores as zero
    // (no tick), which the engine refuses to price on. There is no 0.01 default.
    book.tick = Decimal::from_str(&raw.tick)
        .ok()
        .and_then(crate::gdsm::valid_tick)
        .unwrap_or(Decimal::ZERO);
    book.snapshot_ms = raw.snapshot_ms;
    // Backward compatible: a checkpoint written before `update_ms` existed restores the
    // snapshot timestamp, which is the conservative pre-fix value.
    book.update_ms = raw.update_ms.or(raw.snapshot_ms);
    book.gap = raw.gap;
    for (p, s) in &raw.bids {
        if let (Ok(price), Ok(size)) = (Decimal::from_str(p), Decimal::from_str(s)) {
            if size > Decimal::ZERO {
                book.bids.insert(price, size);
            }
        }
    }
    for (p, s) in &raw.asks {
        if let (Ok(price), Ok(size)) = (Decimal::from_str(p), Decimal::from_str(s)) {
            if size > Decimal::ZERO {
                book.asks.insert(price, size);
            }
        }
    }
    book
}

#[derive(Clone, Debug, Default)]
struct TokenBook {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    tick: Decimal,
    /// Timestamp of the last applied **full snapshot** (the baseline).
    snapshot_ms: Option<i64>,
    /// Timestamp of the last applied **book-state event**: the snapshot itself, or an
    /// incremental level change applied on top of a valid baseline.
    ///
    /// This is what market-level `book_ts` must use. The capture emits a full `book` row only
    /// every ~10 minutes (see the archive probe) but `price_change` rows every ~0.1 s, so
    /// snapshot-only freshness falsely marks a continuously-updated book as stale.
    update_ms: Option<i64>,
    gap: bool,
}

impl TokenBook {
    /// Apply one book-state event, maintaining validity and both freshness timestamps.
    ///
    /// Returns `true` when a full snapshot was applied (i.e. a baseline was established).
    /// Trades and gaps are handled by the caller and never refresh freshness here.
    fn apply_book_event(&mut self, kind: &ReplayKind, ts_ms: i64) -> bool {
        match kind {
            ReplayKind::Book { tick, .. } => {
                self.gap = false;
                self.snapshot_ms = Some(ts_ms);
                // Monotonic: a skewed (older) row must never move freshness backwards, and a
                // future row cannot make an earlier step look fresh.
                self.update_ms = Some(self.update_ms.map_or(ts_ms, |prior| prior.max(ts_ms)));
                apply_book(&mut self.bids, &mut self.asks, kind);
                // A snapshot that carries a usable tick is authoritative. One without it keeps
                // the tick this token already had since its last gap (from an earlier snapshot
                // or a `tick_size_change`); with none known the book stays tickless.
                if let Some(valid) = crate::gdsm::valid_tick(*tick) {
                    self.tick = valid;
                }
                true
            }
            ReplayKind::TickSize { tick } => {
                // Not book state: freshness and baseline are unchanged. An unusable new tick
                // clears the old one rather than keep pricing on a superseded grid.
                self.tick = crate::gdsm::valid_tick(*tick).unwrap_or(Decimal::ZERO);
                false
            }
            ReplayKind::Level { .. } => {
                if self.has_baseline() {
                    apply_book(&mut self.bids, &mut self.asks, kind);
                    self.update_ms = Some(self.update_ms.map_or(ts_ms, |prior| prior.max(ts_ms)));
                }
                false
            }
            _ => false,
        }
    }

    /// A baseline exists and no gap has invalidated it since.
    fn has_baseline(&self) -> bool {
        self.snapshot_ms.is_some() && !self.gap
    }

    /// The reconstructed book is complete and trustworthy.
    fn is_valid(&self) -> bool {
        self.has_baseline() && self.update_ms.is_some()
    }

    /// Freshness timestamp for this token: the last applied book-state event.
    fn book_ts_ms(&self) -> Option<i64> {
        if self.is_valid() {
            self.update_ms
        } else {
            None
        }
    }

    /// Drop the baseline: the book cannot be trusted until a recovery snapshot arrives.
    fn invalidate(&mut self) {
        self.gap = true;
        self.snapshot_ms = None;
        self.update_ms = None;
        // A tick change inside the gap would be missed: the recovery snapshot must bring it.
        self.tick = Decimal::ZERO;
        self.bids.clear();
        self.asks.clear();
    }
}

/// Per-market book-freshness diagnostics for one replay batch (`HistoricalReport::book_freshness`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BookFreshnessCounters {
    /// Market-steps whose reconstructed book was valid and inside the freshness window.
    #[serde(default)]
    pub fresh: u64,
    /// Market-steps whose book was valid but older than `book_stale_secs` and unusable.
    /// Always zero since quiet books are confirmed by the continuity of the recording
    /// (`quiet_confirmed`); kept for reports written before that.
    #[serde(default)]
    pub stale: u64,
    /// Market-steps whose book was valid, unchanged for longer than `book_stale_secs`,
    /// and usable because no gap was recorded since its last change.
    #[serde(default)]
    pub quiet_confirmed: u64,
    /// Market-steps whose book was invalidated by a gap (waiting for a recovery snapshot).
    #[serde(default)]
    pub invalid_gap: u64,
    /// Market-steps with no baseline snapshot yet (waiting for the first snapshot).
    #[serde(default)]
    pub waiting_snapshot: u64,
    /// Market-steps excluded because the market had expired.
    #[serde(default)]
    pub expired: u64,
}

/// How a replay's books were initialised and how much of the window ran on usable books
/// (`HistoricalReport::initialization`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReplayInitialization {
    #[serde(default)]
    pub markets_total: u64,
    /// Markets whose YES and NO books were both rebuilt from the recording before the
    /// window, so they were usable from its first step.
    #[serde(default)]
    pub initialized_at_start: BTreeSet<String>,
    /// Markets whose YES and NO books were both valid in at least one step.
    #[serde(default)]
    pub markets_with_valid_books: BTreeSet<String>,
    /// How far before the window the recording was read to rebuild books, seconds.
    #[serde(default)]
    pub warmup_lookback_secs: i64,
    /// Book events applied before the window. None of them is stepped or traded on.
    #[serde(default)]
    pub warmup_events: u64,
    /// Steps of markets that had not expired.
    #[serde(default)]
    pub market_steps: u64,
    /// Of those, steps taken on a valid book of both outcomes.
    #[serde(default)]
    pub usable_market_steps: u64,
    /// First step at which any market had a usable book.
    #[serde(default)]
    pub first_usable_ts: Option<i64>,
}

impl ReplayInitialization {
    pub fn markets_initialized(&self) -> u64 {
        self.initialized_at_start.len() as u64
    }

    /// Markets that entered the window without both books.
    pub fn markets_without_initial_snapshot(&self) -> u64 {
        self.markets_total
            .saturating_sub(self.initialized_at_start.len() as u64)
    }

    /// Markets that never had both books in the window: they were not simulated at all.
    pub fn markets_awaiting_snapshot(&self) -> u64 {
        self.markets_total
            .saturating_sub(self.markets_with_valid_books.len() as u64)
    }

    /// Share of market-steps simulated on usable books, 0..=1.
    pub fn effective_coverage(&self) -> Decimal {
        if self.market_steps == 0 {
            return Decimal::ZERO;
        }
        (Decimal::from(self.usable_market_steps) / Decimal::from(self.market_steps)).round_dp(4)
    }

    /// The same figures as a flat object for reports and the API.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "markets_total": self.markets_total,
            "markets_initialized": self.markets_initialized(),
            "markets_without_initial_snapshot": self.markets_without_initial_snapshot(),
            "markets_awaiting_snapshot": self.markets_awaiting_snapshot(),
            "markets_with_valid_books": self.markets_with_valid_books.len(),
            "both_outcomes_initialized": self.markets_with_valid_books.len(),
            "warmup_lookback_secs": self.warmup_lookback_secs,
            "warmup_events": self.warmup_events,
            "market_steps": self.market_steps,
            "usable_market_steps": self.usable_market_steps,
            "effective_simulation_coverage": self.effective_coverage(),
            "first_usable_ts": self.first_usable_ts,
        })
    }
}

/// Book state of a run's tokens just before its window, rebuilt from the recorded events
/// that precede it: the last full snapshot of each token and every level change after it.
/// Nothing in it comes from inside the window.
#[derive(Default)]
pub struct WarmBooks {
    books: BTreeMap<String, TokenBook>,
    /// Time the books are valid for: the last millisecond before the window.
    pub as_of_ms: i64,
    pub lookback_ms: i64,
    pub events_applied: u64,
}

/// Lookbacks tried in turn until every market has both books. A token's last full
/// snapshot is written when its stream (re)connects and when a trade changes its book, so
/// most markets are found in the first pass; the rest are searched further back.
pub const WARMUP_LOOKBACKS_MS: [i64; 3] = [3_600_000, 6 * 3_600_000, 24 * 3_600_000];

/// Rebuilds the books of `spec`'s markets as of `start_ms - 1`. `read(from_ms, to_ms,
/// conditions, sink)` must deliver the recorded events of those markets in tape order.
/// Trades are ignored: nothing is stepped, quoted or filled before the window.
pub fn warm_books<F>(spec: &RunSpec, start_ms: i64, mut read: F) -> Result<WarmBooks, String>
where
    F: FnMut(i64, i64, &[String], &mut dyn FnMut(ReplayEvent)) -> Result<(), String>,
{
    let mut warm = WarmBooks {
        as_of_ms: start_ms - 1,
        ..WarmBooks::default()
    };
    let mut missing: Vec<&MarketSpec> = spec.markets.iter().collect();
    for (stage, lookback) in WARMUP_LOOKBACKS_MS.into_iter().enumerate() {
        if missing.is_empty() {
            break;
        }
        let tokens: BTreeSet<&str> = missing
            .iter()
            .flat_map(|market| [market.yes_token.as_str(), market.no_token.as_str()])
            .collect();
        let conditions: Vec<String> = missing
            .iter()
            .map(|market| market.condition_id.clone())
            .collect();
        let mut books: BTreeMap<String, TokenBook> = BTreeMap::new();
        let mut applied = 0u64;
        read(
            start_ms.saturating_sub(lookback),
            start_ms - 1,
            &conditions,
            &mut |event: ReplayEvent| {
                if event.ts_ms >= start_ms {
                    return;
                }
                if event.token_id.is_empty() && matches!(event.kind, ReplayKind::Gap { .. }) {
                    books.values_mut().for_each(TokenBook::invalidate);
                    return;
                }
                if !tokens.contains(event.token_id.as_str()) {
                    return;
                }
                match &event.kind {
                    ReplayKind::Trade { .. } => {}
                    ReplayKind::Gap { .. } => {
                        books.entry(event.token_id).or_default().invalidate();
                    }
                    other => {
                        books
                            .entry(event.token_id.clone())
                            .or_default()
                            .apply_book_event(other, event.ts_ms);
                        applied += 1;
                    }
                }
            },
        )?;
        warm.lookback_ms = lookback;
        warm.events_applied += applied;
        let last = stage + 1 == WARMUP_LOOKBACKS_MS.len();
        missing.retain(|market| {
            let ready = [&market.yes_token, &market.no_token]
                .into_iter()
                .all(|token| books.get(token).is_some_and(TokenBook::is_valid));
            if ready || last {
                // After the deepest pass a market keeps whatever was found: one valid
                // book, or a recorded gap that still waits for its snapshot.
                for token in [&market.yes_token, &market.no_token] {
                    if let Some(book) = books.remove(token) {
                        warm.books.insert(token.clone(), book);
                    }
                }
            }
            !ready
        });
    }
    Ok(warm)
}

fn triggers_from_rows(rows: &[ReplayEvent]) -> Vec<EventTrigger> {
    rows.iter()
        .map(|event| EventTrigger {
            segment_sha: event.segment_sha.clone(),
            row_index: event.row_index,
            ordinal: event.ordinal,
            kind: match &event.kind {
                ReplayKind::Book { .. } => "Book",
                ReplayKind::Level { .. } => "Level",
                ReplayKind::Trade { .. } => "Trade",
                ReplayKind::Gap { .. } => "Gap",
                ReplayKind::TickSize { .. } => "TickSize",
            }
            .to_string(),
            token_id: event.token_id.clone(),
        })
        .collect()
}

fn fill_audit(
    pre: &EngineState,
    post: &EngineState,
    spec: &RunSpec,
    fill: &FillRecord,
    now: i64,
    regime: gdsm::Regime,
) -> DecisionAudit {
    let before = pre.state_slice(&fill.condition_id, &spec.config);
    let after = post.state_slice(&fill.condition_id, &spec.config);
    DecisionAudit {
        seq: 0,
        condition_id: fill.condition_id.clone(),
        action: format!("FILL_{}", gdsm::leg_label(fill.leg)),
        historical_ts: now,
        regime: gdsm::regime_label(regime),
        market: None,
        checks: vec![gdsm::AuditCheck {
            name: "fill_simulation".into(),
            passed: true,
            explanation: format!("print matched resting order {}", fill.order_id),
            observed: Some(gdsm::dec_str(fill.price)),
            limit: None,
        }],
        decision_reason: "print crossed resting bid".into(),
        rejected_alternatives: vec![],
        execution: Some(gdsm::fill_execution(fill)),
        state_before: before,
        state_after: after,
        pnl_delta: gdsm::PnlSlice {
            realized: gdsm::dec_str(post.capital.realized - pre.capital.realized),
            unrealized_pair: gdsm::dec_str(Decimal::ZERO),
        },
        related_fill_id: Some(fill.id.clone()),
        related_merge_id: None,
        related_order_id: Some(fill.order_id.clone()),
    }
}

fn snap_mids(spec: &RunSpec, snaps: &[MarketSnap]) -> (Option<Decimal>, Option<Decimal>) {
    let snap = snaps.iter().find(|snap| {
        spec.markets
            .iter()
            .any(|market| market.condition_id == snap.condition_id)
    });
    let Some(snap) = snap else {
        return (None, None);
    };
    (snap.yes.microprice(), snap.no.microprice())
}

fn inventory_totals(spec: &RunSpec, state: &EngineState) -> (Decimal, Decimal) {
    let mut yes = Decimal::ZERO;
    let mut no = Decimal::ZERO;
    for market in &spec.markets {
        if let Some(inv) = state.markets.get(&market.condition_id) {
            yes += inv.yes_shares;
            no += inv.no_shares;
        }
    }
    (yes, no)
}

fn book_history_window_ms(spec: &RunSpec) -> i64 {
    spec.latency_ms.max(0) + 120_000
}

fn trim_book_history(
    history: &mut VecDeque<(i64, BTreeMap<String, TokenBook>)>,
    keep_from_ms: i64,
) {
    while history.front().is_some_and(|(ts, _)| *ts < keep_from_ms) {
        history.pop_front();
    }
}

fn vec_storage<T>(items: &Vec<T>) -> usize {
    items.capacity() * std::mem::size_of::<T>()
}

fn string_vec_bytes(items: &Vec<String>) -> usize {
    vec_storage(items) + items.iter().map(String::capacity).sum::<usize>()
}

pub struct SecondGrouper<I>
where
    I: Iterator<Item = ReplayEvent>,
{
    inner: std::iter::Peekable<I>,
}

impl<I> SecondGrouper<I>
where
    I: Iterator<Item = ReplayEvent>,
{
    pub fn new(inner: I) -> Self {
        Self {
            inner: inner.peekable(),
        }
    }

    pub fn next_group(&mut self) -> Option<(i64, Vec<ReplayEvent>)> {
        let first = self.inner.next()?;
        let second = first.ts_ms.div_euclid(1000);
        let mut rows = vec![first];
        while let Some(peek) = self.inner.peek() {
            if peek.ts_ms.div_euclid(1000) != second {
                break;
            }
            rows.push(self.inner.next().expect("peeked event"));
        }
        Some((second, rows))
    }

    /// First event of the next step, if the iterator peeked one while looking for the
    /// group boundary. Such an event has been pulled from the underlying stream but has
    /// not been applied to the engine, so a cursor checkpoint must rewind it.
    pub fn pending(&mut self) -> Option<&ReplayEvent> {
        self.inner.peek()
    }
}

pub fn group_seconds(events: Vec<ReplayEvent>) -> Vec<(i64, Vec<ReplayEvent>)> {
    let mut groups: Vec<(i64, Vec<ReplayEvent>)> = Vec::new();
    for event in events {
        let second = event.ts_ms.div_euclid(1000);
        if groups.last().map(|(second_key, _)| *second_key) != Some(second) {
            groups.push((second, Vec::new()));
        }
        groups.last_mut().unwrap().1.push(event);
    }
    groups
}

fn count_event_seconds(events: &[ReplayEvent]) -> usize {
    let mut previous = None;
    let mut count = 0;
    for event in events {
        let second = event.ts_ms.div_euclid(1000);
        if previous != Some(second) {
            count += 1;
            previous = Some(second);
        }
    }
    count
}

fn books_at(
    history: &VecDeque<(i64, BTreeMap<String, TokenBook>)>,
    at_ms: i64,
) -> Option<&BTreeMap<String, TokenBook>> {
    history
        .iter()
        .rev()
        .find(|(ts, _)| *ts <= at_ms)
        .map(|(_, books)| books)
}

fn snaps_of(
    spec: &RunSpec,
    now: i64,
    books: &BTreeMap<String, TokenBook>,
    prints: &BTreeMap<String, Vec<crate::gdsm::Print>>,
    last_mid: &mut BTreeMap<String, Decimal>,
    window: &mut BTreeMap<String, Vec<Decimal>>,
) -> Vec<MarketSnap> {
    spec.markets
        .iter()
        .filter_map(|market| {
            let yes = books.get(&market.yes_token)?;
            let no = books.get(&market.no_token)?;
            let yes_book = to_book(yes);
            let no_book = to_book(no);
            let mid = yes_book.microprice();
            let jump = mid
                .and_then(|price| {
                    last_mid
                        .get(&market.condition_id)
                        .map(|prior| (price - *prior).abs())
                })
                .unwrap_or(Decimal::ZERO);
            let samples = window.entry(market.condition_id.clone()).or_default();
            let volatility = deviation(samples);
            if let Some(price) = mid {
                samples.push(price);
                if samples.len() > 8 {
                    samples.remove(0);
                }
                last_mid.insert(market.condition_id.clone(), price);
            }
            let expired = now >= market.end_ts;
            let data_ok =
                !expired && yes.is_valid() && no.is_valid() && yes_book.valid() && no_book.valid();
            // Freshness is the last *applied book-state event* (snapshot or verified
            // incremental), taking the older of the two legs. A token without a valid
            // baseline contributes nothing, so `data_ok` is false and the regime halts.
            let book_ts = match (yes.book_ts_ms(), no.book_ts_ms()) {
                (Some(yes_ts), Some(no_ts)) => yes_ts.min(no_ts) / 1000,
                _ => 0,
            };
            Some(MarketSnap {
                condition_id: market.condition_id.clone(),
                event_group: market.event_group.clone(),
                title: market.title.clone(),
                yes_token: market.yes_token.clone(),
                no_token: market.no_token.clone(),
                liquidity_usd: yes_book.bid_depth_usd() + no_book.bid_depth_usd(),
                yes: yes_book,
                no: no_book,
                trades: prints
                    .get(&market.condition_id)
                    .cloned()
                    .unwrap_or_default(),
                data_ok,
                book_ts,
                // The recording is the confirmation: every change of a subscribed book is
                // on the tape and a lost stream writes a gap for each token. A valid book
                // is therefore the venue's book at the time this step can see.
                venue_confirmed_ts: if data_ok && book_ts > 0 {
                    (now * 1000 - spec.latency_ms.max(0)).div_euclid(1000).max(book_ts)
                } else {
                    0
                },
                jump,
                volatility,
                neg_risk: false,
                closed: expired,
                resolved: false,
                end_ts: market.end_ts,
                tags: market.tags.clone(),
                binary: true,
                signed_flow: Decimal::ZERO,
                tape_since: 0,
            })
        })
        .collect()
}

fn to_book(book: &TokenBook) -> crate::gdsm::Book {
    crate::gdsm::Book {
        bids: book
            .bids
            .iter()
            .map(|(price, size)| crate::gdsm::Level {
                price: *price,
                size: *size,
            })
            .collect(),
        asks: book
            .asks
            .iter()
            .map(|(price, size)| crate::gdsm::Level {
                price: *price,
                size: *size,
            })
            .collect(),
        // Zero when the tape never gave this token a usable tick: the engine's tick check
        // (`snap_data_ok`) then refuses the market instead of assuming 0.01.
        tick_size: book.tick,
    }
}

fn leg_of(event: &ReplayEvent, spec: &RunSpec) -> Option<Leg> {
    let market = spec
        .markets
        .iter()
        .find(|market| market.condition_id == event.condition_id)?;
    if event.token_id == market.yes_token && market.yes_token != market.no_token {
        Some(Leg::Yes)
    } else if event.token_id == market.no_token {
        Some(Leg::No)
    } else {
        None
    }
}

fn count_partials(state: &EngineState) -> u64 {
    state
        .orders
        .iter()
        .filter(|order| {
            let fills = state
                .fills
                .iter()
                .filter(|fill| fill.order_id == order.id)
                .count();
            if fills == 0 {
                return false;
            }
            let completed_at_once =
                fills == 1 && order.filled_shares + Decimal::new(1, 7) >= order.original_shares;
            !completed_at_once
        })
        .count() as u64
}

fn worsen(price: Decimal, bps: i32) -> Decimal {
    if bps <= 0 {
        return price;
    }
    price + (price * Decimal::from(bps) / Decimal::from(10_000))
}

fn deviation(samples: &[Decimal]) -> Decimal {
    if samples.len() < 2 {
        return Decimal::ZERO;
    }
    let count = Decimal::from(samples.len() as u64);
    let mean = samples.iter().copied().sum::<Decimal>() / count;
    let variance = samples
        .iter()
        .map(|sample| (*sample - mean) * (*sample - mean))
        .sum::<Decimal>()
        / count;
    variance.sqrt().unwrap_or(Decimal::ZERO)
}

fn segment_refs(groups: &[(i64, Vec<ReplayEvent>)]) -> Vec<SegmentRef> {
    let mut seen = BTreeSet::new();
    let mut refs = Vec::new();
    for (_, rows) in groups {
        for event in rows {
            if event.segment_sha.is_empty() || !seen.insert(event.segment_sha.clone()) {
                continue;
            }
            refs.push(SegmentRef {
                sha256: event.segment_sha.clone(),
                provider: event.provider.clone(),
                dataset: event.dataset.clone(),
            });
        }
    }
    refs
}

fn fingerprint_inputs(spec: &RunSpec, segments: &[String]) -> serde_json::Value {
    let mut segments = segments.to_vec();
    segments.sort();
    json!({
        "strategy": STRATEGY_VERSION,
        "execution": EXECUTION_MODEL,
        "capital": spec.capital,
        "fee_bps": spec.config.fee_bps,
        "slippage_bps": spec.slippage_bps,
        "latency_ms": spec.latency_ms,
        "sim": spec.sim_mode,
        "quote": spec.quote_mode,
        "config": spec.config,
        "markets": spec.markets.iter().map(|market| json!({
            "condition_id": market.condition_id,
            "yes_token": market.yes_token,
            "no_token": market.no_token,
            "end_ts": market.end_ts,
            "title": market.title,
            "event_group": market.event_group,
            "tags": market.tags,
        })).collect::<Vec<_>>(),
        "segments": segments,
    })
}

pub fn write_synthetic_tape(dir: &std::path::Path) -> Result<(), String> {
    use crate::clob_capture::parquet::PartWriter;
    use crate::clob_capture::CapturedRow;
    let base = 1_700_000_000_000i64;
    for (token, session, bid, ask) in [
        ("yes-tok", "yes", "0.40", "0.42"),
        ("no-tok", "no", "0.50", "0.52"),
    ] {
        let mut writer = PartWriter::create(dir, "cond-hist", token, "2023-11-14", session)?;
        for second in 0..4 {
            let ts = base + second * 1000;
            writer.push(
                second,
                ts * 1000,
                session,
                CapturedRow {
                    event_kind: "book".into(),
                    exchange_ts_ms: Some(ts),
                    condition_id: Some("cond-hist".into()),
                    token_id: Some(token.into()),
                    price_raw: None,
                    size_raw: None,
                    side: None,
                    source_hash: None,
                    best_bid_raw: None,
                    best_ask_raw: None,
                    bids_json: Some(format!("[{{\"price\":\"{bid}\",\"size\":\"1000\"}}]")),
                    asks_json: Some(format!("[{{\"price\":\"{ask}\",\"size\":\"1000\"}}]")),
                    tick_size_raw: Some("0.01".into()),
                    detail_raw: None,
                    raw_payload: "{}".into(),
                },
            );
        }
        if token == "yes-tok" {
            writer.push(
                10,
                (base + 2000) * 1000,
                session,
                CapturedRow {
                    event_kind: "last_trade_price".into(),
                    exchange_ts_ms: Some(base + 2000),
                    condition_id: Some("cond-hist".into()),
                    token_id: Some(token.into()),
                    price_raw: Some("0.39".into()),
                    size_raw: Some("100".into()),
                    side: Some("SELL".into()),
                    source_hash: Some("yes-print".into()),
                    best_bid_raw: None,
                    best_ask_raw: None,
                    bids_json: None,
                    asks_json: None,
                    tick_size_raw: None,
                    detail_raw: None,
                    raw_payload: "{}".into(),
                },
            );
        } else {
            writer.push(
                10,
                (base + 2000) * 1000,
                session,
                CapturedRow {
                    event_kind: "last_trade_price".into(),
                    exchange_ts_ms: Some(base + 2000),
                    condition_id: Some("cond-hist".into()),
                    token_id: Some(token.into()),
                    price_raw: Some("0.49".into()),
                    size_raw: Some("80".into()),
                    side: Some("SELL".into()),
                    source_hash: Some("no-print".into()),
                    best_bid_raw: None,
                    best_ask_raw: None,
                    bids_json: None,
                    asks_json: None,
                    tick_size_raw: None,
                    detail_raw: None,
                    raw_payload: "{}".into(),
                },
            );
        }
        writer.close("complete")?;
    }
    Ok(())
}

/// Deterministic single-token stress fixture (`rows` book snapshots, one Parquet part).
pub fn write_stress_tape(dir: &std::path::Path, rows: usize) -> Result<(), String> {
    use crate::clob_capture::parquet::PartWriter;
    use crate::clob_capture::CapturedRow;
    std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let mut writer = PartWriter::create(dir, "cond-stress", "yes-tok", "2024-06-01", "yes")?;
    let base = 1_700_000_000_000i64;
    for i in 0..rows {
        let ts = base + i as i64 * 1000;
        writer.push(
            i as i64,
            ts * 1000,
            "yes",
            CapturedRow {
                event_kind: "book".into(),
                exchange_ts_ms: Some(ts),
                condition_id: Some("cond-stress".into()),
                token_id: Some("yes-tok".into()),
                price_raw: None,
                size_raw: None,
                side: None,
                source_hash: Some(format!("stress-{i}")),
                best_bid_raw: None,
                best_ask_raw: None,
                bids_json: Some(r#"[{"price":"0.40","size":"100"}]"#.into()),
                asks_json: Some(r#"[{"price":"0.42","size":"100"}]"#.into()),
                tick_size_raw: Some("0.01".into()),
                detail_raw: None,
                raw_payload: "{}".into(),
            },
        );
    }
    writer.close("complete")?;
    Ok(())
}
/// Deterministic multi-market fixture: `markets` binary markets sharing one clock.
///
/// Used by the shared-capital regression test (one engine, one wallet across many
/// markets). Each market writes four book seconds plus a trade print per token.
pub fn write_multi_market_tape(
    dir: &std::path::Path,
    markets: usize,
) -> Result<Vec<MarketSpec>, String> {
    use crate::clob_capture::parquet::PartWriter;
    use crate::clob_capture::CapturedRow;
    std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let base = 1_700_000_000_000i64;
    let mut specs = Vec::with_capacity(markets);
    for index in 0..markets {
        let condition_id = format!("cond-{index:02}");
        let yes_token = format!("yes-{index:02}");
        let no_token = format!("no-{index:02}");
        for (token, session, bid, ask) in [
            (yes_token.as_str(), "yes", "0.40", "0.42"),
            (no_token.as_str(), "no", "0.50", "0.52"),
        ] {
            let mut writer = PartWriter::create(dir, &condition_id, token, "2023-11-14", session)?;
            for second in 0..4 {
                let ts = base + second * 1_000;
                writer.push(
                    second,
                    ts * 1000,
                    session,
                    CapturedRow {
                        event_kind: "book".into(),
                        exchange_ts_ms: Some(ts),
                        condition_id: Some(condition_id.clone()),
                        token_id: Some(token.to_string()),
                        price_raw: None,
                        size_raw: None,
                        side: None,
                        source_hash: None,
                        best_bid_raw: None,
                        best_ask_raw: None,
                        bids_json: Some(format!("[{{\"price\":\"{bid}\",\"size\":\"1000\"}}]")),
                        asks_json: Some(format!("[{{\"price\":\"{ask}\",\"size\":\"1000\"}}]")),
                        tick_size_raw: Some("0.01".into()),
                        detail_raw: None,
                        raw_payload: "{}".into(),
                    },
                );
            }
            let print_ts = base + 2_000;
            let (price, size) = if session == "yes" {
                ("0.39", "100")
            } else {
                ("0.49", "80")
            };
            writer.push(
                10,
                print_ts * 1000,
                session,
                CapturedRow {
                    event_kind: "last_trade_price".into(),
                    exchange_ts_ms: Some(print_ts),
                    condition_id: Some(condition_id.clone()),
                    token_id: Some(token.to_string()),
                    price_raw: Some(price.into()),
                    size_raw: Some(size.into()),
                    side: Some("SELL".into()),
                    source_hash: Some(format!("print-{condition_id}-{token}-{print_ts}")),
                    best_bid_raw: None,
                    best_ask_raw: None,
                    bids_json: None,
                    asks_json: None,
                    tick_size_raw: None,
                    detail_raw: None,
                    raw_payload: "{}".into(),
                },
            );
            writer.close("complete")?;
        }
        specs.push(MarketSpec {
            condition_id,
            yes_token,
            no_token,
            title: format!("Market {index:02}"),
            event_group: format!("group-{index:02}"),
            end_ts: 1_700_000_000 + 30 * 86_400,
            tags: vec![],
        });
    }
    Ok(specs)
}

pub fn synthetic_spec(capital: Decimal, fee_bps: i32) -> RunSpec {
    let mut config = crate::gdsm::paper_10k();
    config.all_binary = true;
    config.fee_bps = fee_bps;
    config.max_daily_loss_usd = Decimal::ZERO;
    config.min_clip_usd = Decimal::new(10, 0);
    config.max_clip_usd = Decimal::new(40, 0);
    RunSpec {
        capital,
        markets: vec![MarketSpec {
            condition_id: "cond-hist".into(),
            yes_token: "yes-tok".into(),
            no_token: "no-tok".into(),
            title: "Synthetic binary".into(),
            event_group: "synthetic".into(),
            end_ts: 1_700_000_000 + 30 * 86_400,
            tags: vec![],
        }],
        quote_mode: QuoteMode::Hybrid,
        sim_mode: SimMode::Conservative,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: super::replay_integrity::ReplayIntegrityMode::GapAware,
    }
}

pub fn idempotency_key(spec: &RunSpec, segments: &[String]) -> String {
    let body = fingerprint_inputs(spec, segments);
    hex::encode(Sha256::digest(body.to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::parquet::PartWriter;
    use crate::clob_capture::CapturedRow;
    use crate::gdsm::paper_10k;
    use std::str::FromStr;

    use super::super::catalog::{refresh_catalog, Catalog, MarketEntry, TokenEntry};
    use super::super::replay::{load_events, EventFilter};

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    // ---- Book freshness (replay reconstruction) -------------------------------------------

    fn book_kind(bid: &str, ask: &str) -> ReplayKind {
        ReplayKind::Book {
            bids: vec![(dec(bid), dec("100"))],
            asks: vec![(dec(ask), dec("100"))],
            tick: dec("0.01"),
        }
    }

    fn level_kind(price: &str, size: &str) -> ReplayKind {
        ReplayKind::Level {
            bid: true,
            price: dec(price),
            size: dec(size),
        }
    }

    fn trade_kind() -> ReplayKind {
        ReplayKind::Trade {
            id: "t1".into(),
            price: dec("0.40"),
            size: dec("5"),
            aggressor_sell: true,
        }
    }

    fn gap_kind() -> ReplayKind {
        ReplayKind::Gap {
            reason: "stream_disconnect".into(),
        }
    }

    #[test]
    fn books_at_borrows_the_selected_snapshot_without_cloning_book_levels() {
        let mut history = VecDeque::new();
        history.push_back((1_000, BTreeMap::new()));
        let mut selected = BTreeMap::new();
        selected.insert("yes".to_string(), TokenBook::default());
        history.push_back((2_000, selected));
        let selected_ptr = &history.back().unwrap().1 as *const BTreeMap<String, TokenBook>;

        let visible = books_at(&history, 2_000).expect("snapshot at requested time");
        assert_eq!(visible as *const _, selected_ptr);
        assert!(books_at(&history, 999).is_none());
    }

    /// 1 + 2: a snapshot establishes a valid, fresh book and a verified incremental update
    /// refreshes freshness (this is the defect the fix addresses).
    #[test]
    fn snapshot_then_incremental_keeps_book_fresh() {
        let mut book = TokenBook::default();
        assert!(!book.is_valid());
        assert_eq!(book.book_ts_ms(), None);

        assert!(book.apply_book_event(&book_kind("0.40", "0.42"), 1_000));
        assert!(book.is_valid());
        assert_eq!(book.snapshot_ms, Some(1_000));
        assert_eq!(book.book_ts_ms(), Some(1_000));

        book.apply_book_event(&level_kind("0.41", "50"), 14_000);
        assert!(book.is_valid());
        assert_eq!(book.snapshot_ms, Some(1_000), "snapshot stays the baseline");
        assert_eq!(
            book.book_ts_ms(),
            Some(14_000),
            "incremental refreshes freshness"
        );
    }

    /// 3 + 4: trades are not book state, so they never refresh freshness. The capture schema
    /// has no heartbeat row (`clob_event` maps only book/price_change/last_trade_price/gap),
    /// so any non book-state event must leave freshness untouched — the `_ => false` arm.
    #[test]
    fn trades_and_non_book_events_do_not_refresh_freshness() {
        let mut book = TokenBook::default();
        book.apply_book_event(&book_kind("0.40", "0.42"), 1_000);
        assert!(!book.apply_book_event(&trade_kind(), 9_000));
        assert_eq!(book.book_ts_ms(), Some(1_000));
        assert!(book.is_valid());
    }

    /// 5: an incremental update without a baseline snapshot cannot make a book valid/fresh.
    #[test]
    fn incremental_without_snapshot_is_not_fresh() {
        let mut book = TokenBook::default();
        assert!(!book.apply_book_event(&level_kind("0.41", "50"), 5_000));
        assert!(!book.is_valid());
        assert_eq!(book.book_ts_ms(), None);
        assert_eq!(book.update_ms, None);
        assert!(book.bids.is_empty(), "unbaselined deltas are not applied");
    }

    /// 6 + 14: freshness is monotonic — an older (skewed) row cannot move it backwards, and a
    /// future-dated row can only advance it to its own timestamp (the stream delivers it then).
    #[test]
    fn out_of_order_and_future_rows_cannot_rewrite_freshness() {
        let mut book = TokenBook::default();
        book.apply_book_event(&book_kind("0.40", "0.42"), 10_000);
        book.apply_book_event(&level_kind("0.41", "50"), 9_000);
        assert_eq!(book.book_ts_ms(), Some(10_000));

        book.apply_book_event(&level_kind("0.415", "50"), 8_000_000);
        assert_eq!(book.book_ts_ms(), Some(8_000_000));
        assert_eq!(book.snapshot_ms, Some(10_000));
    }

    /// 7 + 8 + 9: a gap invalidates the book, later deltas cannot restore it, and only a
    /// recovery snapshot makes it valid and fresh again.
    #[test]
    fn gap_invalidates_until_a_recovery_snapshot() {
        let mut book = TokenBook::default();
        book.apply_book_event(&book_kind("0.40", "0.42"), 1_000);

        book.invalidate();
        assert!(!book.is_valid());
        assert_eq!(book.book_ts_ms(), None);
        assert!(book.bids.is_empty() && book.asks.is_empty());
        assert!(book.gap);

        book.apply_book_event(&level_kind("0.41", "50"), 2_000);
        assert!(
            !book.is_valid(),
            "delta after a gap must not restore validity"
        );
        assert_eq!(book.book_ts_ms(), None);

        assert!(book.apply_book_event(&book_kind("0.40", "0.42"), 3_000));
        assert!(book.is_valid());
        assert_eq!(book.book_ts_ms(), Some(3_000));
        assert!(!book.gap);
    }

    fn replay_event(ts_ms: i64, token: &str, kind: ReplayKind, ordinal: i64) -> ReplayEvent {
        ReplayEvent {
            ts_ms,
            ordinal,
            event_id: format!("{ordinal}"),
            segment_sha: "seg".into(),
            row_index: ordinal as u32,
            condition_id: "c1".into(),
            token_id: token.into(),
            provider: "polymarket_clob".into(),
            dataset: "l2_capture".into(),
            kind,
        }
    }

    #[test]
    fn audit_trigger_kind_uses_the_event_tag_without_formatting_book_levels() {
        let rows = vec![
            replay_event(1_000, "yes", book_kind("0.4", "0.42"), 0),
            replay_event(2_000, "yes", level_kind("0.41", "10"), 1),
            replay_event(3_000, "yes", trade_kind(), 2),
            replay_event(4_000, "yes", gap_kind(), 3),
            replay_event(
                5_000,
                "yes",
                ReplayKind::TickSize { tick: dec("0.01") },
                4,
            ),
        ];
        let kinds: Vec<_> = triggers_from_rows(&rows)
            .into_iter()
            .map(|trigger| trigger.kind)
            .collect();
        assert_eq!(kinds, ["Book", "Level", "Trade", "Gap", "TickSize"]);
    }

    #[test]
    fn count_event_seconds_matches_grouping_without_copying_the_tape() {
        let events: Vec<_> = [-1001, -1000, -1, 0, 999, 1000, 1000, 9000]
            .into_iter()
            .enumerate()
            .map(|(i, ts_ms)| ReplayEvent {
                ts_ms,
                ordinal: i as i64,
                event_id: format!("{i}"),
                segment_sha: "synthetic".into(),
                row_index: i as u32,
                condition_id: "condition".into(),
                token_id: "token".into(),
                provider: "clob_ws".into(),
                dataset: "capture_v2".into(),
                kind: ReplayKind::Gap {
                    reason: "synthetic".into(),
                },
            })
            .collect();
        assert_eq!(
            count_event_seconds(&events),
            group_seconds(events.clone()).len()
        );
        assert_eq!(count_event_seconds(&[]), 0);
    }

    fn freshness_spec(book_stale_secs: i64) -> RunSpec {
        let mut config = paper_10k();
        config.book_stale_secs = book_stale_secs;
        RunSpec {
            capital: dec("10000"),
            markets: vec![MarketSpec {
                condition_id: "c1".into(),
                yes_token: "yes".into(),
                no_token: "no".into(),
                title: "c1".into(),
                event_group: "c1".into(),
                end_ts: 4_000_000_000,
                tags: vec![],
            }],
            quote_mode: crate::gdsm::QuoteMode::Hybrid,
            sim_mode: crate::gdsm::SimMode::Conservative,
            config,
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: super::super::replay_integrity::ReplayIntegrityMode::GapAware,
        }
    }

    #[test]
    fn unrelated_books_are_not_retained_but_their_gaps_and_steps_are_counted() {
        let mut events = vec![
            replay_event(10_000, "yes", book_kind("0.40", "0.42"), 0),
            replay_event(10_000, "no", book_kind("0.50", "0.52"), 1),
            replay_event(10_000, "unrelated", book_kind("0.30", "0.32"), 2),
            replay_event(
                11_000,
                "unrelated",
                ReplayKind::Gap {
                    reason: "synthetic".into(),
                },
                3,
            ),
            replay_event(12_000, "unrelated", book_kind("0.30", "0.32"), 4),
        ];
        for event in &mut events {
            event.dataset = "capture_v2".into();
        }
        let output = run_gdsm(events.clone(), &freshness_spec(30), None).unwrap();
        let snapshot = output.replay_snapshot.unwrap();
        assert!(snapshot.books.contains_key("yes"));
        assert!(snapshot.books.contains_key("no"));
        assert!(!snapshot.books.contains_key("unrelated"));
        assert!(snapshot.history.iter().all(|(_, books)| books
            .get("unrelated")
            .is_none_or(|book| { book.gap && book.bids.is_empty() && book.asks.is_empty() })));
        assert_eq!(output.report.gaps, 1);
        assert_eq!(output.report.integrity_snapshots_after_gap, 1);
        assert_eq!(output.report.next_step, 3);
        let mut limited = freshness_spec(30);
        limited.max_steps = Some(2);
        let partial = run_gdsm(events.clone(), &limited, None).unwrap();
        assert!(partial.replay_snapshot.as_ref().unwrap().books["unrelated"].gap);
        let resumed = run_gdsm(events, &freshness_spec(30), Some(Resume::carry(&partial))).unwrap();
        assert_eq!(resumed.report.gaps, output.report.gaps);
        assert_eq!(
            resumed.report.integrity_snapshots_after_gap,
            output.report.integrity_snapshots_after_gap
        );
    }

    fn halt_count(audits: &[StepAuditEnvelope]) -> usize {
        audits
            .iter()
            .flat_map(|envelope| envelope.decisions.iter())
            .filter(|decision| {
                decision.action == "REGIME_DATA_HALT" || decision.action == "REGIME_EVENT_HALT"
            })
            .count()
    }

    /// 12: a valid incremental update inside the 15 s window prevents a false stale halt.
    #[test]
    fn incremental_updates_prevent_false_stale_halt() {
        let t0 = 1_000_000i64;
        let mut events = vec![
            replay_event(t0, "yes", book_kind("0.40", "0.42"), 0),
            replay_event(t0, "no", book_kind("0.58", "0.60"), 1),
        ];
        // A delta for both legs every 5 s: the book is continuously maintained.
        for step in 1..=2 {
            let ts = t0 + step * 5_000;
            events.push(replay_event(
                ts,
                "yes",
                level_kind("0.40", "100"),
                10 + step,
            ));
            events.push(replay_event(ts, "no", level_kind("0.58", "100"), 20 + step));
        }
        let spec = freshness_spec(15);
        let mut audits = Some(Vec::new());
        let mut records = None;
        let out = super::run_gdsm_with_records(events, &spec, None, &mut records, &mut audits)
            .expect("replay runs");
        let audits = audits.unwrap_or_default();
        assert_eq!(
            halt_count(&audits),
            0,
            "a continuously updated book must not halt"
        );
        assert!(
            out.report.book_freshness.fresh >= 3,
            "{:?}",
            out.report.book_freshness
        );
        assert_eq!(out.report.book_freshness.stale, 0);
        assert_eq!(out.report.book_freshness.invalid_gap, 0);
        assert!(out.state.capital.identity_ok());
    }

    /// 13 (+3 end-to-end): a book that did not change for a minute, with no recorded gap,
    /// is still the venue's book and stays usable. The trade in between does not count as a
    /// book update, and a recorded gap still halts the market.
    #[test]
    fn a_quiet_book_without_a_gap_stays_usable_and_a_gap_still_halts() {
        let t0 = 1_000_000i64;
        let quiet = vec![
            replay_event(t0, "yes", book_kind("0.40", "0.42"), 0),
            replay_event(t0, "no", book_kind("0.58", "0.60"), 1),
            // 60 s later only a trade arrives: the book's own time does not advance.
            replay_event(t0 + 60_000, "yes", trade_kind(), 2),
        ];
        let spec = freshness_spec(15);
        let mut audits = Some(Vec::new());
        let mut records = None;
        let out =
            super::run_gdsm_with_records(quiet.clone(), &spec, None, &mut records, &mut audits)
                .expect("replay runs");
        assert_eq!(halt_count(&audits.unwrap_or_default()), 0);
        let freshness = out.report.book_freshness;
        assert_eq!(freshness.fresh, 1, "{freshness:?}");
        assert_eq!(freshness.quiet_confirmed, 1, "{freshness:?}");
        assert_eq!(freshness.stale, 0, "{freshness:?}");
        assert_eq!(out.report.initialization.effective_coverage(), Decimal::ONE);

        // The same minute with a recorded gap: the book is unusable until a new snapshot.
        let mut broken = quiet;
        broken.insert(
            2,
            replay_event(
                t0 + 30_000,
                "yes",
                ReplayKind::Gap {
                    reason: "websocket_disconnected".into(),
                },
                9,
            ),
        );
        let mut spec = spec;
        spec.integrity_mode = super::super::replay_integrity::ReplayIntegrityMode::Diagnostic;
        let mut audits = Some(Vec::new());
        let out = super::run_gdsm_with_records(broken, &spec, None, &mut None, &mut audits)
            .expect("replay runs");
        assert!(halt_count(&audits.unwrap_or_default()) > 0);
        let freshness = out.report.book_freshness;
        assert!(freshness.invalid_gap >= 1, "{freshness:?}");
        assert_eq!(freshness.quiet_confirmed, 0, "{freshness:?}");
        assert!(out.report.initialization.effective_coverage() < Decimal::ONE);
    }

    /// 11: replay output is deterministic for equal timestamps regardless of input order.
    #[test]
    fn freshness_is_deterministic_for_equal_timestamps() {
        let t0 = 1_000_000i64;
        let base = vec![
            replay_event(t0, "yes", book_kind("0.40", "0.42"), 0),
            replay_event(t0, "no", book_kind("0.58", "0.60"), 1),
            replay_event(t0 + 5_000, "yes", level_kind("0.40", "100"), 2),
            replay_event(t0 + 5_000, "no", level_kind("0.58", "100"), 3),
        ];
        let mut shuffled = base.clone();
        shuffled.reverse();
        let spec = freshness_spec(15);

        let mut run = |events: Vec<ReplayEvent>| {
            let mut audits = Some(Vec::new());
            let mut records = None;
            let out = super::run_gdsm_with_records(events, &spec, None, &mut records, &mut audits)
                .expect("replay runs");
            (
                out.report.next_step,
                out.report.fills,
                out.report.fingerprint.clone(),
                out.report.book_freshness,
            )
        };
        assert_eq!(run(base), run(shuffled));
    }

    /// Checkpoint round-trip: freshness must survive `ReplaySnapshot` serialization, otherwise
    /// a resumed batch under-counts fresh steps (found by the worker-level parity run).
    #[test]
    fn checkpoint_round_trip_preserves_freshness() {
        let mut book = TokenBook::default();
        book.apply_book_event(&book_kind("0.40", "0.42"), 1_000);
        book.apply_book_event(&level_kind("0.41", "50"), 14_000);

        let mut books = BTreeMap::new();
        books.insert("yes".to_string(), book);
        let raw: BTreeMap<String, SerializableTokenBook> = books
            .iter()
            .map(|(k, v)| (k.clone(), serialize_book(v)))
            .collect();
        let restored = restore_books(&raw);
        let yes = restored.get("yes").expect("restored book");
        assert_eq!(yes.snapshot_ms, Some(1_000));
        assert_eq!(
            yes.update_ms,
            Some(14_000),
            "incremental freshness must survive resume"
        );
        assert_eq!(yes.book_ts_ms(), Some(14_000));
        assert!(yes.is_valid());
    }

    /// A checkpoint written before `update_ms` existed restores the conservative snapshot value.
    #[test]
    fn legacy_checkpoint_without_update_ms_falls_back_to_snapshot() {
        let raw = SerializableTokenBook {
            bids: vec![("0.40".into(), "100".into())],
            asks: vec![("0.42".into(), "100".into())],
            tick: "0.01".into(),
            snapshot_ms: Some(5_000),
            update_ms: None,
            gap: false,
        };
        let book = deserialize_book(&raw);
        assert_eq!(book.update_ms, Some(5_000));
        assert!(book.is_valid());
    }

    /// Reports written before `book_freshness` existed must still deserialize (default zeros).
    #[test]
    fn legacy_report_without_book_freshness_deserializes() {
        // Minimal historical report shape without the new field.
        let legacy = serde_json::json!({
            "strategy_id": "gdsm",
            "strategy_version": "v1",
            "execution_model": "",
            "fee_model": "",
            "slippage_model": "",
            "initial_capital": "10000",
            "final_capital": "10000",
            "net_pnl": "0",
            "roi": "0",
            "max_drawdown": "0",
            "equity_curve": [],
            "cumulative_pnl": [],
            "drawdown_curve": [],
            "daily_pnl": [],
            "orders": 0,
            "fills": 0,
            "partial_fills": 0,
            "rejected": 0,
            "paired_markets": 0,
            "merges": 0,
            "fees": "0",
            "open_inventory": [],
            "realized_pnl": "0",
            "unrealized_pnl": "0",
            "journal": [],
            "segments": [],
            "fingerprint": "fp",
            "assumptions": [],
            "gaps": 0,
            "stopped": false,
            "next_step": 0,
            "integrity_gaps_seen": 0,
            "integrity_snapshots_after_gap": 0,
            "integrity_notes": []
        });
        let report: HistoricalReport = serde_json::from_value(legacy).expect("legacy report");
        assert_eq!(report.book_freshness, BookFreshnessCounters::default());
    }

    /// 10: tokens are isolated — invalidating one must not affect another.
    #[test]
    fn stale_token_does_not_invalidate_another_token() {
        let mut yes = TokenBook::default();
        let mut no = TokenBook::default();
        yes.apply_book_event(&book_kind("0.40", "0.42"), 1_000);
        no.apply_book_event(&book_kind("0.58", "0.60"), 1_000);
        no.invalidate();
        assert!(yes.is_valid());
        assert_eq!(yes.book_ts_ms(), Some(1_000));
        assert!(!no.is_valid());
    }

    #[test]
    fn catalog_period_overlap_rejects_open_ended_before_catalog_start() {
        let entry = MarketEntry {
            condition_id: "c".into(),
            min_ts_ms: Some(1_000),
            max_ts_ms: Some(5_000),
            ..MarketEntry::default()
        };
        assert!(!catalog_period_overlaps_request(&entry, Some(500), None));
        assert!(catalog_period_overlaps_request(&entry, Some(1_000), None));
        assert!(!catalog_period_overlaps_request(&entry, None, Some(500)));
        assert!(catalog_period_overlaps_request(&entry, None, Some(4_999)));
        assert!(catalog_period_overlaps_request(&entry, None, Some(5_000)));
    }

    #[test]
    fn preflight_refuses_a_v1_catalog_even_when_it_covers_the_window() {
        let mk = |cond: &str, min: i64, max: i64| MarketEntry {
            condition_id: cond.into(),
            manifest_ok: true,
            gaps: 0,
            min_ts_ms: Some(min),
            max_ts_ms: Some(max),
            l2_ready: true,
            tokens: [
                (
                    "yes-tok".into(),
                    TokenEntry {
                        token_id: "yes-tok".into(),
                        books: 2,
                        ..TokenEntry::default()
                    },
                ),
                (
                    "no-tok".into(),
                    TokenEntry {
                        token_id: "no-tok".into(),
                        books: 2,
                        ..TokenEntry::default()
                    },
                ),
            ]
            .into(),
            ..MarketEntry::default()
        };
        let catalog = Catalog {
            indexed: true,
            markets: [
                ("a".into(), mk("a", 100, 200)),
                ("b".into(), mk("b", 500, 800)),
            ]
            .into(),
            ..Catalog::default()
        };
        let markets = vec![
            MarketSpec {
                condition_id: "a".into(),
                yes_token: "yes-tok".into(),
                no_token: "no-tok".into(),
                title: "A".into(),
                event_group: "g".into(),
                end_ts: 9_999,
                tags: vec![],
            },
            MarketSpec {
                condition_id: "b".into(),
                yes_token: "yes-tok".into(),
                no_token: "no-tok".into(),
                title: "B".into(),
                event_group: "g".into(),
                end_ts: 9_999,
                tags: vec![],
            },
        ];
        // The V1 catalog is retired: a fully covered V1 market is still refused, and the
        // reason names the retirement rather than a coverage gap.
        for window in [(Some(100), Some(800)), (Some(300), Some(400))] {
            let gate = preflight(
                &catalog,
                &markets,
                &["polymarket_clob/l2_capture".into()],
                &Coverage {
                    from_ms: window.0,
                    to_ms: window.1,
                },
            );
            assert!(!gate.ready);
            assert_eq!(
                gate.reasons,
                vec![crate::historical_backtest::V1_RETIRED.to_string()]
            );
        }
    }

    fn spec(capital: &str, fee_bps: i32) -> RunSpec {
        let mut config = paper_10k();
        config.all_binary = true;
        config.fee_bps = fee_bps;
        config.max_daily_loss_usd = Decimal::ZERO;
        config.min_clip_usd = dec("10");
        config.max_clip_usd = dec("40");
        RunSpec {
            capital: dec(capital),
            markets: vec![MarketSpec {
                condition_id: "cond-hist".into(),
                yes_token: "yes-tok".into(),
                no_token: "no-tok".into(),
                title: "Synthetic".into(),
                event_group: "synthetic".into(),
                end_ts: 1_700_000_000 + 30 * 86_400,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            config,
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: crate::historical_backtest::ReplayIntegrityMode::GapAware,
        }
    }

    fn row(
        kind: &str,
        token: &str,
        ts: i64,
        price: Option<&str>,
        size: Option<&str>,
        side: Option<&str>,
        bids: bool,
    ) -> CapturedRow {
        let (bid, ask) = if token == "yes-tok" {
            ("0.40", "0.42")
        } else {
            ("0.50", "0.52")
        };
        CapturedRow {
            event_kind: kind.into(),
            exchange_ts_ms: Some(ts),
            condition_id: Some("cond-hist".into()),
            token_id: Some(token.into()),
            price_raw: price.map(str::to_string),
            size_raw: size.map(str::to_string),
            side: side.map(str::to_string),
            source_hash: Some(format!("{kind}-{token}-{ts}")),
            best_bid_raw: None,
            best_ask_raw: None,
            bids_json: bids.then(|| format!("[{{\"price\":\"{bid}\",\"size\":\"1000\"}}]")),
            asks_json: bids.then(|| format!("[{{\"price\":\"{ask}\",\"size\":\"1000\"}}]")),
            tick_size_raw: Some("0.01".into()),
            detail_raw: None,
            raw_payload: "{}".into(),
        }
    }

    fn write_tape(dir: &std::path::Path, partial_print: bool, with_gap: bool) {
        let base = 1_700_000_000_000i64;
        for (token, session) in [("yes-tok", "yes"), ("no-tok", "no")] {
            let mut writer =
                PartWriter::create(dir, "cond-hist", token, "2023-11-14", session).unwrap();
            for second in 0..4 {
                let ts = base + second * 1000;
                writer.push(
                    second,
                    ts * 1000,
                    session,
                    row("book", token, ts, None, None, None, true),
                );
            }
            if token == "yes-tok" {
                let size = if partial_print { "10" } else { "100" };
                writer.push(
                    10,
                    (base + 2000) * 1000,
                    session,
                    row(
                        "last_trade_price",
                        token,
                        base + 2000,
                        Some("0.39"),
                        Some(size),
                        Some("SELL"),
                        false,
                    ),
                );
            } else if !partial_print {
                writer.push(
                    10,
                    (base + 2000) * 1000,
                    session,
                    row(
                        "last_trade_price",
                        token,
                        base + 2000,
                        Some("0.49"),
                        Some("80"),
                        Some("SELL"),
                        false,
                    ),
                );
            }
            if with_gap && token == "yes-tok" {
                writer.push(
                    11,
                    (base + 3000) * 1000,
                    session,
                    row("gap", token, base + 3000, None, None, None, false),
                );
            }
            writer.close("complete").unwrap();
        }
    }

    #[test]
    fn synthetic_tape_pairs_merges_and_replays_the_same_result() {
        let dir = std::env::temp_dir().join(format!("hist-run-{}", uuid::Uuid::new_v4()));
        write_tape(&dir, false, false);
        // Engine-level check on a fixture tape. Source selection (V2 only) is covered by the
        // `v2_source` tests; this tape is never offered to a replay run.
        refresh_catalog(&dir).unwrap();
        let events = load_events(&dir, &EventFilter::default()).unwrap();
        let once = run_gdsm(events.clone(), &spec("10000", 0), None).unwrap();
        let twice = run_gdsm(events, &spec("10000", 0), None).unwrap();
        assert_eq!(once.report.fingerprint, twice.report.fingerprint);
        assert!(once.report.fills >= 2, "fills {}", once.report.fills);
        assert!(once.report.merges >= 1, "merges {}", once.report.merges);
        assert!(once
            .state
            .fills
            .iter()
            .any(|fill| fill.print_price == Some(dec("0.39"))));
        let inventory = &once.report.open_inventory[0];
        assert!(inventory.residual_yes > Decimal::ZERO);
        assert_eq!(inventory.paired, Decimal::ZERO);
        assert!(once.state.capital.identity_ok());
        assert!(once
            .report
            .assumptions
            .iter()
            .any(|item| item.contains("Paper accounting")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn partial_fee_slippage_balance_gap_and_resume_match_the_full_run() {
        let dir = std::env::temp_dir().join(format!("hist-edge-{}", uuid::Uuid::new_v4()));
        write_tape(&dir, true, true);
        let events = load_events(&dir, &EventFilter::default()).unwrap();
        let mut partial_spec = spec("10000", 100);
        partial_spec.slippage_bps = 10;
        let partial = run_gdsm(events.clone(), &partial_spec, None).unwrap();
        assert!(partial.report.partial_fills >= 1);
        assert!(partial.report.fees > Decimal::ZERO);
        assert!(
            partial.report.journal.iter().any(|entry| entry
                .notes
                .iter()
                .any(|note| note.contains("gap")
                    || note.contains("stale")
                    || note.contains("unusable")))
                || partial.report.gaps > 0
        );
        let fill = partial
            .state
            .fills
            .iter()
            .find(|fill| fill.leg == Leg::Yes)
            .unwrap();
        assert!(fill.price > dec("0.39"));
        let poor = run_gdsm(events.clone(), &spec("5", 0), None).unwrap();
        assert!(
            poor.report.rejected >= 1
                || poor.report.journal.iter().any(|entry| entry
                    .notes
                    .iter()
                    .any(|note| note.contains("insufficient") || note.contains("capital")))
        );
        let clean = std::env::temp_dir().join(format!("hist-clean-{}", uuid::Uuid::new_v4()));
        write_tape(&clean, false, false);
        let clean_events = load_events(&clean, &EventFilter::default()).unwrap();
        let mut limited = spec("10000", 0);
        limited.max_steps = Some(1);
        let stopped = run_gdsm(clean_events.clone(), &limited, None).unwrap();
        assert!(stopped.report.stopped);
        let resumed = run_gdsm(
            clean_events.clone(),
            &spec("10000", 0),
            Some(Resume::carry(&stopped)),
        )
        .unwrap();
        let full = run_gdsm(clean_events, &spec("10000", 0), None).unwrap();
        assert_eq!(resumed.report.fills, full.report.fills);
        assert_eq!(resumed.report.merges, full.report.merges);
        let _ = std::fs::remove_dir_all(clean);
        let encoded = serde_json::to_string(&resumed.state).unwrap();
        let decoded: EngineState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.fills.len(), resumed.state.fills.len());
        let key_a = idempotency_key(&spec("10000", 0), &["abc".into()]);
        let key_b = idempotency_key(&spec("10000", 0), &["abc".into()]);
        assert_eq!(key_a, key_b);
        let trades_only = Catalog {
            markets: [(
                "cond-hist".into(),
                MarketEntry {
                    condition_id: "cond-hist".into(),
                    trades_present: true,
                    manifest_ok: true,
                    ..MarketEntry::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Catalog::default()
        };
        let blocked = preflight(
            &trades_only,
            &spec("10000", 0).markets,
            &["polymarket_rtds/trades".into()],
            &Coverage::default(),
        );
        // A trades-only source is not a replay source at all: only Capture V2 is.
        assert!(!blocked.ready);
        assert!(!blocked.reasons.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
