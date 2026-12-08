//! Replay coverage and the strict/research gate.
//!
//! A backfilled trade tape does not become an observed order book.
//! `RECOVERED` means a later snapshot exists. It does not mean the gap
//! has been filled in.

use serde::{Deserialize, Serialize};

use crate::book::{BookRegistry, Quality};
use crate::event::CaptureEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayMode {
    Strict,
    Research,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DomainState {
    Observed,
    Backfilled,
    Reconstructed,
    Incomplete,
    GapDetected,
    WaitingForSnapshot,
    Recovered,
    Unavailable,
}

impl DomainState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "OBSERVED",
            Self::Backfilled => "BACKFILLED",
            Self::Reconstructed => "RECONSTRUCTED",
            Self::Incomplete => "INCOMPLETE",
            Self::GapDetected => "GAP_DETECTED",
            Self::WaitingForSnapshot => "WAITING_FOR_SNAPSHOT",
            Self::Recovered => "RECOVERED",
            Self::Unavailable => "UNAVAILABLE",
        }
    }

    pub fn strict_book_ok(self) -> bool {
        matches!(self, Self::Observed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntervalCoverage {
    pub from_us: i64,
    pub to_us: i64,
    pub l2: DomainState,
    pub trades: DomainState,
    pub metadata: DomainState,
    pub lifecycle: DomainState,
    pub strategy_inputs: DomainState,
    pub gap_events: u64,
    pub backfilled_trades: u64,
    pub observed_books: u64,
    pub continuity: bool,
    pub assumptions: Vec<String>,
    pub limitations: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Needs {
    BookAndTrades,
    TradesOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PriceKind {
    ObservedMarket,
    EstimatedExecutable,
    Simulated,
    ActualHistorical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillAssessment {
    pub price_kind: PriceKind,
    pub would_have_filled: Option<bool>,
    pub uncertainty: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionOutcome {
    NotEvaluated,
    Ready,
    ReadyLowerConfidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub mode: ReplayMode,
    pub config_version: String,
    pub decision_us: i64,
    pub coverage: IntervalCoverage,
    pub inventory_before: String,
    pub bankroll: String,
    pub reserved: String,
    pub observations: Vec<String>,
    pub rejection: Option<String>,
    pub outcome: DecisionOutcome,
    pub fill: FillAssessment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatasetClass {
    /// Readable by this crate's V2 layout.
    V2,
    /// A V1 tape is not a V2 tape. Keeping the files does not make them replayable here.
    V1Unavailable,
}

pub fn classify_dataset(path: &str) -> DatasetClass {
    if path.contains("capture_v2/") {
        DatasetClass::V2
    } else {
        DatasetClass::V1Unavailable
    }
}

/// A print at a price is not evidence that a resting order of ours would have filled.
pub fn hypothetical_fill() -> FillAssessment {
    FillAssessment {
        price_kind: PriceKind::ObservedMarket,
        would_have_filled: None,
        uncertainty: "public data has no per-order queue position, so a trade at this price does not establish a fill".into(),
    }
}

pub fn cover(
    events: &[CaptureEvent],
    from_us: i64,
    to_us: i64,
    trades_complete: bool,
) -> IntervalCoverage {
    let mut assumptions = vec![
        "L2 order uses timestamp_received_us. Exchange timestamps are not the order key.".into(),
        "BACKFILLED trades are placed on their exchange timestamp. That timestamp is the block time, not a local receive time.".into(),
        "Trades are not converted into order-book levels.".into(),
    ];
    let mut limitations = Vec::new();
    let mut gap_events = 0u64;
    let mut backfilled_trades = 0u64;
    let mut observed_books = 0u64;
    let mut observed_l2 = 0u64;
    let mut any_trade = false;
    let mut metadata = false;
    let mut lifecycle = false;
    let mut books = BookRegistry::default();
    let mut ordered: Vec<CaptureEvent> = events
        .iter()
        .filter(|event| in_window(event, from_us, to_us))
        .cloned()
        .collect();
    ordered.sort_by(|a, b| {
        event_time_us(a)
            .cmp(&event_time_us(b))
            .then(a.ingest_seq.cmp(&b.ingest_seq))
    });
    for event in &mut ordered {
        match event.event_type.as_str() {
            "book" | "price_change" | "best_bid_ask" | "tick_size_change" | "gap" => {
                if event.provenance == "OBSERVED" {
                    observed_l2 += 1;
                }
                if event.event_type == "book" && event.provenance == "OBSERVED" {
                    observed_books += 1;
                }
                if event.event_type == "gap" {
                    gap_events += 1;
                }
                books.observe(event);
            }
            "trade" | "last_trade_price" => {
                any_trade = true;
                if event.provenance == "BACKFILLED" {
                    backfilled_trades += 1;
                }
            }
            "market_metadata" => metadata = true,
            "new_market" | "market_resolved" => lifecycle = true,
            _ => {}
        }
    }
    let book_quality = books
        .tokens
        .values()
        .map(|book| book.quality)
        .collect::<Vec<_>>();
    let l2 = if observed_l2 == 0 {
        DomainState::Unavailable
    } else if book_quality.is_empty() {
        if gap_events > 0 {
            DomainState::GapDetected
        } else {
            DomainState::WaitingForSnapshot
        }
    } else if gap_events > 0
        && book_quality
            .iter()
            .all(|quality| matches!(quality, Quality::Recovered | Quality::LiveContiguous))
    {
        DomainState::Recovered
    } else if book_quality.iter().any(|quality| {
        matches!(
            quality,
            Quality::GapDetected | Quality::Recovering | Quality::Unavailable
        )
    }) || gap_events > 0
    {
        DomainState::GapDetected
    } else if book_quality
        .iter()
        .any(|q| *q == Quality::WaitingForSnapshot)
        && observed_books == 0
    {
        DomainState::WaitingForSnapshot
    } else if book_quality.iter().any(|q| *q == Quality::Incomplete) {
        DomainState::Incomplete
    } else if observed_books > 0 {
        DomainState::Observed
    } else {
        DomainState::WaitingForSnapshot
    };
    let continuity = l2 == DomainState::Observed && gap_events == 0;
    if l2 == DomainState::Recovered {
        limitations.push("RECOVERED means a snapshot arrived after a gap. The missing interval is not reconstructed.".into());
    }
    if l2 == DomainState::Unavailable && backfilled_trades > 0 {
        limitations.push("Trade backfill does not supply L2 coverage.".into());
    }
    let trades = if !any_trade {
        DomainState::Unavailable
    } else if backfilled_trades > 0 && !trades_complete {
        DomainState::Incomplete
    } else if backfilled_trades > 0 {
        DomainState::Backfilled
    } else {
        DomainState::Observed
    };
    if !trades_complete && backfilled_trades > 0 {
        limitations.push("Trade backfill did not finish. The trade tape is partial.".into());
    }
    if !metadata {
        assumptions.push("No market metadata document was in this interval.".into());
    }
    if !lifecycle {
        assumptions.push("No market lifecycle event was in this interval.".into());
    }
    IntervalCoverage {
        from_us,
        to_us,
        l2,
        trades,
        metadata: if metadata {
            DomainState::Observed
        } else {
            DomainState::Unavailable
        },
        lifecycle: if lifecycle {
            DomainState::Observed
        } else {
            DomainState::Unavailable
        },
        strategy_inputs: DomainState::Unavailable,
        gap_events,
        backfilled_trades,
        observed_books,
        continuity,
        assumptions,
        limitations,
    }
}

pub fn decide(
    mode: ReplayMode,
    config_version: &str,
    decision_us: i64,
    coverage: IntervalCoverage,
    needs: Needs,
    inventory_before: &str,
    bankroll: &str,
    reserved: &str,
    observations: Vec<String>,
) -> DecisionRecord {
    let mut coverage = coverage;
    coverage.strategy_inputs = if inventory_before.is_empty() && bankroll.is_empty() {
        DomainState::Unavailable
    } else {
        DomainState::Observed
    };
    let book_ok = coverage.l2.strict_book_ok() && coverage.continuity;
    let trades_ok = matches!(
        coverage.trades,
        DomainState::Observed | DomainState::Backfilled
    );
    let strategy_ok = coverage.strategy_inputs == DomainState::Observed;
    let blocked = match needs {
        Needs::BookAndTrades => !book_ok || !trades_ok || !strategy_ok,
        Needs::TradesOnly => !trades_ok || !strategy_ok,
    };
    let (outcome, rejection) = match (mode, blocked) {
        (ReplayMode::Strict, true) => (
            DecisionOutcome::NotEvaluated,
            Some(format!(
                "strict replay refused: l2={} trades={} strategy={}",
                coverage.l2.as_str(),
                coverage.trades.as_str(),
                coverage.strategy_inputs.as_str()
            )),
        ),
        (ReplayMode::Strict, false) => (DecisionOutcome::Ready, None),
        (ReplayMode::Research, true) => (
            DecisionOutcome::ReadyLowerConfidence,
            Some("research replay kept the interval and marked it lower confidence".into()),
        ),
        (ReplayMode::Research, false) => (DecisionOutcome::Ready, None),
    };
    if matches!(outcome, DecisionOutcome::ReadyLowerConfidence) {
        coverage
            .limitations
            .push("Research mode did not upgrade missing inputs to observed inputs.".into());
    }
    DecisionRecord {
        mode,
        config_version: config_version.to_string(),
        decision_us,
        coverage,
        inventory_before: inventory_before.to_string(),
        bankroll: bankroll.to_string(),
        reserved: reserved.to_string(),
        observations,
        rejection,
        outcome,
        fill: hypothetical_fill(),
    }
}

fn in_window(event: &CaptureEvent, from_us: i64, to_us: i64) -> bool {
    let ts = event_time_us(event);
    ts >= from_us && ts <= to_us
}

fn event_time_us(event: &CaptureEvent) -> i64 {
    if event.provenance == "BACKFILLED" {
        event
            .timestamp_exchange_ms
            .map(|ms| ms.saturating_mul(1000))
            .unwrap_or(event.timestamp_received_us)
    } else {
        event.timestamp_received_us
    }
}

/// What the collector could have used at `decision_us`.
/// Received time is the knowledge clock. A backfill downloaded later is not
/// visible to a decision that happened before the download, even when the
/// trade's exchange time is earlier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnowledgeClock {
    Received,
    /// Research-only. Includes backfilled rows by exchange time and must be labeled.
    ResearchExchange,
}

pub fn known_at<'a>(
    events: &'a [CaptureEvent],
    decision_us: i64,
    clock: KnowledgeClock,
) -> Vec<&'a CaptureEvent> {
    events
        .iter()
        .filter(|event| match clock {
            KnowledgeClock::Received => event.timestamp_received_us <= decision_us,
            KnowledgeClock::ResearchExchange => {
                if event.provenance == "BACKFILLED" {
                    event_time_us(event) <= decision_us
                } else {
                    event.timestamp_received_us <= decision_us
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::CaptureEvent;

    fn trade() -> CaptureEvent {
        let raw = r#"{"proxy_wallet":"0xabc","side":"BUY","price":"0.42","size":"1","token_id":"tok","condition_id":"0xcond","timestamp":100,"transaction_hash":"0x1"}"#;
        let mut event = CaptureEvent::skeleton(
            "data_api_v2_trades:taker_only=true",
            "trade",
            raw,
            9_000_000_000,
        );
        event.provenance = "BACKFILLED".into();
        event.token_id = Some("tok".into());
        event.condition_id = Some("0xcond".into());
        event.timestamp_exchange_ms = Some(100_000);
        event.price = Some("0.42".into());
        event.size = Some("1".into());
        event.wallet_role = Some("taker_by_query_mode".into());
        event
    }

    #[test]
    fn trades_alone_are_not_an_observed_book_and_strict_refuses() {
        let events = vec![trade()];
        let coverage = cover(&events, 0, 200_000_000, true);
        assert_eq!(coverage.l2, DomainState::Unavailable);
        assert_eq!(coverage.trades, DomainState::Backfilled);
        assert!(!coverage.continuity);
        let strict = decide(
            ReplayMode::Strict,
            "paper_10k",
            100_000_000,
            coverage.clone(),
            Needs::BookAndTrades,
            "yes=0,no=0",
            "10000",
            "3000",
            vec![events[0].event_id.clone()],
        );
        assert_eq!(strict.outcome, DecisionOutcome::NotEvaluated);
        assert!(strict.fill.would_have_filled.is_none());
        assert_eq!(strict.mode, ReplayMode::Strict);
        let research = decide(
            ReplayMode::Research,
            "paper_10k",
            100_000_000,
            coverage,
            Needs::BookAndTrades,
            "yes=0,no=0",
            "10000",
            "3000",
            vec![],
        );
        assert_eq!(research.outcome, DecisionOutcome::ReadyLowerConfidence);
        assert_ne!(research.mode, strict.mode);
        assert!(research
            .coverage
            .limitations
            .iter()
            .any(|line| line.contains("Research mode")));
    }

    #[test]
    fn a_gap_then_a_snapshot_is_recovered_and_still_not_strict() {
        let mut gap = CaptureEvent::skeleton("clob_ws", "gap", "gap", 1_000);
        gap.token_id = Some("tok".into());
        gap.provenance = "OBSERVED".into();
        let mut book = CaptureEvent::skeleton(
            "clob_ws",
            "book",
            r#"{"bids":[{"price":"0.4","size":"5"}],"asks":[]}"#,
            2_000,
        );
        book.token_id = Some("tok".into());
        book.provenance = "OBSERVED".into();
        book.bids_json = Some(r#"[{"price":"0.4","size":"5"}]"#.into());
        book.asks_json = Some("[]".into());
        let coverage = cover(&[gap, book], 0, 5_000, true);
        assert_eq!(coverage.l2, DomainState::Recovered);
        assert!(!coverage.continuity);
        let decision = decide(
            ReplayMode::Strict,
            "v1",
            3_000,
            coverage,
            Needs::BookAndTrades,
            "yes=0,no=0",
            "1",
            "0",
            vec![],
        );
        assert_eq!(decision.outcome, DecisionOutcome::NotEvaluated);
    }

    #[test]
    fn v1_paths_are_not_reported_as_v2_replayable() {
        assert_eq!(
            classify_dataset("v1/provider=polymarket_clob/dataset=l2_capture/part.parquet"),
            DatasetClass::V1Unavailable
        );
        assert_eq!(
            classify_dataset("capture_v2/date=2026-01-05/shard=00/part-000001.parquet"),
            DatasetClass::V2
        );
    }

    #[test]
    fn a_later_download_is_not_visible_to_an_earlier_decision() {
        let mut early = CaptureEvent::skeleton("clob_ws", "book", "b", 1_000);
        early.token_id = Some("yes".into());
        let mut downloaded_later = CaptureEvent::skeleton("data_api_v2", "trade", "t", 9_000);
        downloaded_later.provenance = "BACKFILLED".into();
        downloaded_later.timestamp_exchange_ms = Some(1);
        downloaded_later.token_id = Some("yes".into());
        let events = vec![early, downloaded_later];
        let strict = known_at(&events, 2_000, KnowledgeClock::Received);
        assert_eq!(strict.len(), 1);
        assert_eq!(strict[0].event_type, "book");
        let research = known_at(&events, 2_000, KnowledgeClock::ResearchExchange);
        assert_eq!(research.len(), 2);
        assert_ne!(KnowledgeClock::Received, KnowledgeClock::ResearchExchange);
    }
}
