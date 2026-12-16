//! Replay source selection. Capture V2 is the only capture architecture; a V1
//! `l2_capture` tape is refused and never used as a fallback.

use std::path::Path;

use capture_v2::event::CaptureEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaySource {
    V2Only,
}

/// Message returned for any source that names the retired V1 L2 tape.
pub const V1_RETIRED: &str =
    "the V1 capture (l2_capture) is retired; GDSM replay reads Capture V2 only";

/// An empty source list means the default Capture V2 store. A V1 `l2_capture` source is
/// refused, and so is any source that is not a Capture V2 store.
pub fn classify(sources: &[String]) -> Result<ReplaySource, String> {
    if sources.iter().any(|source| source.contains("l2_capture")) {
        return Err(V1_RETIRED.into());
    }
    let unknown: Vec<&String> = sources
        .iter()
        .filter(|source| {
            !(source.as_str() == "V2_ONLY"
                || source.starts_with("V2_ONLY:")
                || source.contains("capture_v2"))
        })
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "unsupported replay source {:?}: GDSM replay reads Capture V2 only",
            unknown
        ));
    }
    Ok(ReplaySource::V2Only)
}

/// The Capture V2 store a replay reads: an explicit `V2_ONLY:/path` or `capture_v2` path,
/// otherwise the default store `<capture dir>/v2` behind the HDD mount guard.
pub fn v2_root(sources: &[String]) -> Option<std::path::PathBuf> {
    if let Some(root) = explicit_v2_root(sources) {
        return Some(root);
    }
    if sources
        .iter()
        .any(|source| source.starts_with("V2_ONLY:") || source.contains("capture_v2"))
    {
        return None;
    }
    crate::clob_capture::resolve_capture_dir(None)
        .ok()
        .map(|dir| capture_v2::service::v2_dir(&dir))
}

fn explicit_v2_root(sources: &[String]) -> Option<std::path::PathBuf> {
    for source in sources {
        if let Some(rest) = source.strip_prefix("V2_ONLY:") {
            if !rest.is_empty() {
                return Some(std::path::PathBuf::from(rest));
            }
        }
        if source.contains("capture_v2") {
            let path = std::path::PathBuf::from(source);
            if path.join("catalog.jsonl").is_file() {
                return Some(path);
            }
            if let Some(parent) = path.parent() {
                if parent.join("catalog.jsonl").is_file() {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    None
}

/// Writes a small Capture V2 store under `<capture_dir>/v2`: market `cond-hist` with tokens
/// `yes-tok` / `no-tok`, four book snapshots per token and one trade each. A fixture for
/// replay tests and QA; no production path calls it.
pub fn write_synthetic_v2_tape(capture_dir: &Path) -> Result<std::path::PathBuf, String> {
    let root = capture_v2::service::v2_dir(capture_dir);
    std::fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let mut config = capture_v2::Config::new(&root);
    config.wal_sync_every = 1;
    config.row_group_rows = 1;
    config.target_bytes = 1;
    let mut store = capture_v2::Store::open(config).map_err(|err| err.to_string())?;
    let base = 1_700_000_000_000i64;
    for (token, bid, ask, print) in [
        ("yes-tok", "0.40", "0.42", "0.39"),
        ("no-tok", "0.50", "0.52", "0.49"),
    ] {
        for second in 0..4i64 {
            let ts = base + second * 1000;
            let raw = format!(r#"{{"fixture":"book","token":"{token}","ts":{ts}}}"#);
            let mut event = CaptureEvent::skeleton("polymarket_clob_ws", "book", &raw, ts * 1000);
            event.condition_id = Some("cond-hist".into());
            event.token_id = Some(token.into());
            event.timestamp_exchange_ms = Some(ts);
            event.bids_json = Some(format!(r#"[["{bid}","1000"]]"#));
            event.asks_json = Some(format!(r#"[["{ask}","1000"]]"#));
            event.tick_size = Some("0.01".into());
            store.push(event).map_err(|err| err.to_string())?;
        }
        let ts = base + 2500;
        let raw = format!(r#"{{"fixture":"trade","token":"{token}"}}"#);
        let mut trade = CaptureEvent::skeleton("polymarket_clob_ws", "trade", &raw, ts * 1000);
        trade.condition_id = Some("cond-hist".into());
        trade.token_id = Some(token.into());
        trade.timestamp_exchange_ms = Some(ts);
        trade.trade_id = Some(format!("{token}-print"));
        trade.price = Some(print.into());
        trade.size = Some("100".into());
        trade.side = Some("sell".into());
        store.push(trade).map_err(|err| err.to_string())?;
    }
    store.shutdown().map_err(|err| err.to_string())?;
    Ok(root)
}

/// Writes a Capture V2 store holding `markets` binaries (`cond-00`, `cond-01`, …) with
/// `yes-XX` / `no-XX` tokens: four book snapshots and one print per token. The same shape as
/// [`write_multi_market_tape`], for the V2-only replay tests (fan-in, catalog, perf). A
/// fixture for tests and QA; no production path calls it.
pub fn write_multi_market_v2_tape(
    capture_dir: &Path,
    markets: usize,
) -> Result<Vec<super::execute::MarketSpec>, String> {
    let root = capture_v2::service::v2_dir(capture_dir);
    std::fs::create_dir_all(&root).map_err(|err| err.to_string())?;
    let mut config = capture_v2::Config::new(&root);
    config.wal_sync_every = 1;
    config.row_group_rows = 1;
    config.target_bytes = 1;
    let mut store = capture_v2::Store::open(config).map_err(|err| err.to_string())?;
    let base = 1_700_000_000_000i64;
    let mut specs = Vec::with_capacity(markets);
    for index in 0..markets {
        let condition_id = format!("cond-{index:02}");
        let yes_token = format!("yes-{index:02}");
        let no_token = format!("no-{index:02}");
        for (token, bid, ask, print) in [
            (yes_token.as_str(), "0.40", "0.42", "0.39"),
            (no_token.as_str(), "0.50", "0.52", "0.49"),
        ] {
            for second in 0..4i64 {
                let ts = base + second * 1_000;
                let raw = format!(r#"{{"fixture":"book","token":"{token}","ts":{ts}}}"#);
                let mut event =
                    CaptureEvent::skeleton("polymarket_clob_ws", "book", &raw, ts * 1000);
                event.condition_id = Some(condition_id.clone());
                event.token_id = Some(token.into());
                event.timestamp_exchange_ms = Some(ts);
                event.bids_json = Some(format!(r#"[["{bid}","1000"]]"#));
                event.asks_json = Some(format!(r#"[["{ask}","1000"]]"#));
                event.tick_size = Some("0.01".into());
                store.push(event).map_err(|err| err.to_string())?;
            }
            let print_ts = base + 2_000;
            let raw = format!(r#"{{"fixture":"print","token":"{token}","ts":{print_ts}}}"#);
            let mut trade =
                CaptureEvent::skeleton("polymarket_clob_ws", "trade", &raw, print_ts * 1000);
            trade.condition_id = Some(condition_id.clone());
            trade.token_id = Some(token.into());
            trade.timestamp_exchange_ms = Some(print_ts);
            trade.trade_id = Some(format!("print-{condition_id}-{token}-{print_ts}"));
            trade.price = Some(print.into());
            trade.size = Some("100".into());
            trade.side = Some("sell".into());
            store.push(trade).map_err(|err| err.to_string())?;
        }
        specs.push(super::execute::MarketSpec {
            condition_id,
            yes_token,
            no_token,
            title: format!("Market {index:02}"),
            event_group: format!("group-{index:02}"),
            end_ts: 1_700_000_000 + 30 * 86_400,
            tags: vec![],
        });
    }
    store.shutdown().map_err(|err| err.to_string())?;
    Ok(specs)
}

#[cfg(test)]
fn load_v2(root: &Path) -> Result<Vec<CaptureEvent>, String> {
    capture_v2::catalog::load_events(root)
}

pub fn explain(
    sources: &[String],
    markets: &[super::execute::MarketSpec],
    coverage: &super::execute::Coverage,
) -> Vec<String> {
    let Some(root) = v2_root(sources) else {
        return vec![
            "no Capture V2 store: set CLOB_CAPTURE_DATA_DIR or select V2_ONLY:/absolute/path"
                .into(),
        ];
    };
    let query = capture_v2::catalog::Query {
        from_us: coverage.from_ms.map(|ms| ms.saturating_mul(1000)),
        to_us: coverage.to_ms.map(|ms| ms.saturating_mul(1000)),
        condition_id: None,
        token_id: None,
        contiguous: coverage.from_ms.is_none() && coverage.to_ms.is_none(),
    };
    let condition_ids = markets
        .iter()
        .map(|market| market.condition_id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let token_ids = markets
        .iter()
        .flat_map(|market| [market.yes_token.clone(), market.no_token.clone()])
        .collect::<std::collections::BTreeSet<_>>();
    let loaded = match capture_v2::catalog::read_range_for_markets(
        &root,
        &query,
        Some(&condition_ids),
        Some(&token_ids),
    ) {
        Ok(loaded) => loaded,
        Err(err) => return vec![err],
    };
    let mut reasons = Vec::new();
    if loaded.events.is_empty() {
        reasons.push(format!(
            "V2 capture {} has no events in the requested range (sealed {}..{})",
            root.display(),
            loaded
                .from_us
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
            loaded
                .to_us
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into())
        ));
    }
    for market in markets {
        if !loaded
            .markets
            .iter()
            .any(|condition| condition == &market.condition_id)
        {
            reasons.push(format!(
                "{} is not in the V2 catalog at {}",
                market.condition_id,
                root.display()
            ));
            continue;
        }
        let yes = loaded.tokens.iter().any(|token| token == &market.yes_token);
        let no = loaded.tokens.iter().any(|token| token == &market.no_token);
        if !yes || !no {
            reasons.push(format!(
                "{} is missing a YES or NO token in the V2 capture {}",
                market.condition_id,
                root.display()
            ));
        }
    }
    reasons
}

pub struct V2Replay {
    pub output: super::execute::RunOutput,
    pub source: String,
    pub root: std::path::PathBuf,
    pub from_us: Option<i64>,
    pub to_us: Option<i64>,
    pub events_loaded: usize,
    pub seals_read: usize,
    pub peak_arrow_batch_bytes: usize,
    pub peak_stream_buffer_bytes: usize,
    pub peak_accounted_job_bytes: usize,
    /// Identity of the events this replay read; see [`v2_dataset_id`].
    pub dataset_id: String,
    /// One journal record per GDSM step, in step order.
    pub records: Vec<super::execute::StepRecord>,
    /// Decision audit for every step that produced one, in step order.
    pub audit: Vec<super::execute::StepAuditEnvelope>,
    /// Recorded events that carry no book state, print, tick or gap for GDSM, by type.
    pub skipped_events: std::collections::BTreeMap<String, usize>,
}

fn window_query(from_ms: Option<i64>, to_ms: Option<i64>) -> capture_v2::catalog::Query {
    capture_v2::catalog::Query {
        from_us: from_ms.map(|ms| ms.saturating_mul(1000)),
        to_us: to_ms.map(|ms| ms.saturating_mul(1000)),
        condition_id: None,
        token_id: None,
        contiguous: from_ms.is_none() && to_ms.is_none(),
    }
}

fn dataset_id_of(events: &[CaptureEvent]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for event in events {
        hash.update(event.event_id.as_bytes());
        hash.update(b"\n");
    }
    format!(
        "capture_v2:{}:{}",
        hex::encode(hash.finalize()),
        events.len()
    )
}

/// Identity of the Capture V2 data a replay over this window reads: a hash of the event
/// ids in tape order plus their count. Compaction rewrites files but keeps event ids, so the
/// identity follows the data, not the file layout. Used for idempotency keys and for the
/// Strategy Lab dataset fingerprint.
pub fn v2_dataset_id(
    root: &Path,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<String, String> {
    let loaded = capture_v2::catalog::read_range(root, &window_query(from_ms, to_ms))?;
    Ok(dataset_id_of(&loaded.events))
}

/// Load a V2 capture and run it through `execute::run_gdsm`, which calls `gdsm::step`.
pub fn run_gdsm_v2(
    root: &Path,
    spec: &super::execute::RunSpec,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<V2Replay, String> {
    use sha2::Digest;

    run_gdsm_v2_with_limits(
        root,
        spec,
        from_ms,
        to_ms,
        &crate::historical_replay::ReplayLimits::default(),
    )
}

pub fn run_gdsm_v2_with_limits(
    root: &Path,
    spec: &super::execute::RunSpec,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    limits: &crate::historical_replay::ReplayLimits,
) -> Result<V2Replay, String> {
    use sha2::Digest;

    let query = window_query(from_ms, to_ms);
    let store_root = if capture_v2::catalog::catalog_path(root).is_file() {
        root.to_path_buf()
    } else {
        root.join("v2")
    };
    let seals_read = capture_v2::catalog::verify_range(&store_root, &query)?;
    let filter = super::replay::EventFilter {
        from_ms,
        to_ms,
        conditions: spec
            .markets
            .iter()
            .map(|market| market.condition_id.clone())
            .collect(),
        providers: Vec::new(),
    };
    let replay_root = root;
    let budget = super::segment_stream::StreamBudget::from_limits(limits);
    let mut merged = super::streaming::MergedReplayEvents::open_with_cursor_prep(
        replay_root, &filter, None, budget.clone(), None, limits.max_merge_temp_disk_bytes, &mut None,
    )?;
    let mut fallible = super::streaming::FallibleMerge::new(&mut merged);
    let mut hasher = sha2::Sha256::new();
    let mut events_loaded = 0usize;
    let mut gaps_seen = 0u64;
    let mut gap_notes = Vec::new();
    let mut min_ts_ms = None::<i64>;
    let mut max_ts_ms = None::<i64>;
    let mut events = std::iter::from_fn(|| {
        let mut event = fallible.next()?;
        // Capture V2 replay fingerprints are based on event identity, not Parquet
        // compaction layout. Keep the canonical V2 source key used by the pre-streaming path.
        event.segment_sha = "capture_v2".into();
        hasher.update(event.event_id.as_bytes());
        hasher.update(b"\n");
        events_loaded = events_loaded.saturating_add(1);
        min_ts_ms = Some(min_ts_ms.map_or(event.ts_ms, |ts| ts.min(event.ts_ms)));
        max_ts_ms = Some(max_ts_ms.map_or(event.ts_ms, |ts| ts.max(event.ts_ms)));
        if let super::replay::ReplayKind::Gap { reason } = &event.kind {
            gaps_seen = gaps_seen.saturating_add(1);
            gap_notes.push(format!("gap at {} ms: {reason}", event.ts_ms));
        }
        Some(event)
    });
    let mut records = Some(Vec::new());
    let mut audit = Some(Vec::new());
    let mut output = super::execute::run_gdsm_sorted_iter(
        &mut events,
        None,
        spec,
        None,
        &mut records,
        &mut audit,
        None,
        Some(&budget),
    )?;
    drop(events);
    budget.check_process()?;
    if let Some(error) = fallible.take_error() {
        return Err(error);
    }
    if spec.integrity_mode == super::replay_integrity::ReplayIntegrityMode::Strict && gaps_seen > 0 {
        return Err(format!(
            "strict replay blocked: {gaps_seen} gap row(s) in selected range"
        ));
    }
    output.integrity.gaps_seen = gaps_seen;
    output.integrity.notes = gap_notes.clone();
    if spec.integrity_mode == super::replay_integrity::ReplayIntegrityMode::Strict {
        output.integrity.strict_violations = gaps_seen;
        output.integrity.stopped_early = gaps_seen > 0;
    }
    output.report.integrity_gaps_seen = gaps_seen;
    output.report.integrity_notes = gap_notes;
    let dataset_id = format!(
        "capture_v2:{}:{}",
        hex::encode(hasher.finalize()),
        events_loaded
    );
    let (peak_arrow_batch_bytes, peak_stream_buffer_bytes, peak_accounted_job_bytes) = budget.memory_peaks();
    Ok(V2Replay {
        output,
        source: "capture_v2".into(),
        root: root.to_path_buf(),
        from_us: min_ts_ms.map(|ts| ts.saturating_mul(1000)),
        to_us: max_ts_ms.map(|ts| ts.saturating_mul(1000)),
        events_loaded,
        seals_read,
        peak_arrow_batch_bytes,
        peak_stream_buffer_bytes,
        peak_accounted_job_bytes,
        dataset_id,
        records: records.unwrap_or_default(),
        audit: audit.unwrap_or_default(),
        skipped_events: std::collections::BTreeMap::new(),
    })
}

/// V2 event types that are recorded for the archive but are not GDSM replay input:
/// `best_bid_ask` duplicates the book the `book` + `price_change` rows already rebuild, and
/// the lifecycle rows carry no price state. They are counted, never turned into book state.
pub const V2_NON_REPLAY_TYPES: &[&str] = &["best_bid_ask", "new_market", "market_resolved"];

/// The authoritative CLOB tick of a V2 row, or zero when the row has none or it is not a
/// usable tick (see `gdsm::engine::valid_tick`). Zero is never priced on: the replay book
/// keeps it, the engine sees invalid tick metadata and does not quote that market.
pub fn v2_tick(raw: Option<&str>) -> rust_decimal::Decimal {
    use std::str::FromStr;
    raw.and_then(|text| rust_decimal::Decimal::from_str(text.trim()).ok())
        .and_then(crate::gdsm::valid_tick)
        .unwrap_or(rust_decimal::Decimal::ZERO)
}

/// `true` for a bid-side level, `false` for an ask-side one. Polymarket reports a level's
/// side as BUY (bid) or SELL (ask); anything else is refused rather than guessed.
fn level_is_bid(event: &CaptureEvent) -> Result<bool, String> {
    match event.side.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        Some(side) if side == "buy" || side == "bid" => Ok(true),
        Some(side) if side == "sell" || side == "ask" => Ok(false),
        other => Err(format!(
            "{} has an unknown level side {other:?}",
            event.event_id
        )),
    }
}

/// `true` when the taker sold into the bid. Refused rather than guessed when the side is unknown.
fn print_aggressor_sell(event: &CaptureEvent) -> Result<bool, String> {
    match event.side.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        Some(side) if side == "sell" => Ok(true),
        Some(side) if side == "buy" => Ok(false),
        other => Err(format!(
            "{} has an unknown trade side {other:?}",
            event.event_id
        )),
    }
}

/// One V2 row as replay input. `Ok(None)` for a row type in [`V2_NON_REPLAY_TYPES`]; an
/// unknown type or a malformed row is an error, never silently dropped.
pub fn to_replay(event: &CaptureEvent) -> Result<Option<super::replay::ReplayEvent>, String> {
    use rust_decimal::Decimal;
    use std::str::FromStr;
    let ts_ms = event
        .timestamp_exchange_ms
        .unwrap_or(event.timestamp_received_us / 1000);
    let price = |value: &Option<String>| -> Result<Decimal, String> {
        let text = value
            .as_deref()
            .ok_or_else(|| format!("{} has no price", event.event_id))?;
        Decimal::from_str(text).map_err(|_| format!("{} has a bad price", event.event_id))
    };
    let size = |value: &Option<String>| -> Result<Decimal, String> {
        let text = value
            .as_deref()
            .ok_or_else(|| format!("{} has no size", event.event_id))?;
        Decimal::from_str(text).map_err(|_| format!("{} has a bad size", event.event_id))
    };
    let levels = |raw: &Option<String>| -> Result<Vec<(Decimal, Decimal)>, String> {
        let text = raw
            .as_deref()
            .ok_or_else(|| format!("{} has no book levels", event.event_id))?;
        // The market socket publishes `[{"price":"0.4","size":"100"}, ...]` (what a genuine
        // V2 tape holds); `[["0.4","100"], ...]` is accepted too. Anything else is refused.
        let parsed: Vec<serde_json::Value> = serde_json::from_str(text)
            .map_err(|_| format!("{} book levels are not a list", event.event_id))?;
        let text_of = |value: Option<&serde_json::Value>| -> Option<String> {
            match value? {
                serde_json::Value::String(text) => Some(text.clone()),
                serde_json::Value::Number(number) => Some(number.to_string()),
                _ => None,
            }
        };
        parsed
            .iter()
            .map(|level| {
                let (px, sz) = match level {
                    serde_json::Value::Object(map) => {
                        (text_of(map.get("price")), text_of(map.get("size")))
                    }
                    serde_json::Value::Array(pair) if pair.len() == 2 => {
                        (text_of(pair.first()), text_of(pair.get(1)))
                    }
                    _ => (None, None),
                };
                let (Some(px), Some(sz)) = (px, sz) else {
                    return Err(format!(
                        "{} has a book level that is not price/size",
                        event.event_id
                    ));
                };
                Ok((
                    Decimal::from_str(&px)
                        .map_err(|_| format!("bad price in {}", event.event_id))?,
                    Decimal::from_str(&sz)
                        .map_err(|_| format!("bad size in {}", event.event_id))?,
                ))
            })
            .collect()
    };
    let kind = match event.event_type.as_str() {
        "book" => super::replay::ReplayKind::Book {
            bids: levels(&event.bids_json)?,
            asks: levels(&event.asks_json)?,
            tick: v2_tick(event.tick_size.as_deref()),
        },
        "tick_size_change" => super::replay::ReplayKind::TickSize {
            tick: v2_tick(event.tick_size.as_deref()),
        },
        // `trade` is a Data API (backfilled) print, `last_trade_price` the socket's own print.
        "trade" | "last_trade_price" => super::replay::ReplayKind::Trade {
            id: event
                .trade_id
                .clone()
                .or_else(|| event.transaction_hash.clone())
                .unwrap_or_else(|| event.event_id.clone()),
            price: price(&event.price)?,
            size: size(&event.size)?,
            aggressor_sell: print_aggressor_sell(event)?,
        },
        "price_change" => super::replay::ReplayKind::Level {
            bid: level_is_bid(event)?,
            price: price(&event.price)?,
            size: size(&event.size)?,
        },
        "gap" => super::replay::ReplayKind::Gap {
            reason: event.raw_payload.clone(),
        },
        skip if V2_NON_REPLAY_TYPES.contains(&skip) => return Ok(None),
        other => {
            return Err(format!(
                "unsupported V2 event type for GDSM replay: {other}"
            ))
        }
    };
    Ok(Some(super::replay::ReplayEvent {
        ts_ms,
        ordinal: event.ingest_seq,
        event_id: event.event_id.clone(),
        segment_sha: "capture_v2".into(),
        row_index: 0,
        condition_id: event.condition_id.clone().unwrap_or_default(),
        token_id: event.token_id.clone().unwrap_or_default(),
        provider: event.source.clone(),
        dataset: "capture_v2".into(),
        kind,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_does_not_fall_back_to_l2_capture() {
        assert_eq!(classify(&["V2_ONLY".into()]).unwrap(), ReplaySource::V2Only);
        assert!(classify(&["V2_ONLY".into(), "polymarket_clob/l2_capture".into()]).is_err());
        assert_eq!(classify(&[]).unwrap(), ReplaySource::V2Only);
        assert_eq!(
            classify(&["polymarket_clob/l2_capture".into()]).unwrap_err(),
            V1_RETIRED
        );
        assert!(classify(&["rtds".into()]).is_err());
        let err = load_v2(Path::new("/tmp/does-not-exist-capture-v2")).unwrap_err();
        assert!(err.contains("will not fall back"));
        let err = load_v2(Path::new("/tmp/v1/dataset=l2_capture")).unwrap_err();
        assert!(err.contains("refusing"));
    }

    #[test]
    fn synthetic_v2_replay_is_deterministic_and_records_its_decisions() {
        let dir = std::env::temp_dir().join(format!("capv2-det-{}", uuid::Uuid::new_v4()));
        let root = write_synthetic_v2_tape(&dir).unwrap();
        let spec = super::super::execute::synthetic_spec(rust_decimal::Decimal::new(10_000, 0), 0);
        let first = run_gdsm_v2(&root, &spec, None, None).unwrap();
        let second = run_gdsm_v2(&root, &spec, None, None).unwrap();
        assert_eq!(
            first.output.report.fingerprint,
            second.output.report.fingerprint
        );
        assert_eq!(first.dataset_id, second.dataset_id);
        assert_eq!(first.dataset_id, v2_dataset_id(&root, None, None).unwrap());
        assert_eq!(first.events_loaded, 10);
        assert!(
            first.output.report.merges >= 1,
            "report: {:?}",
            first.output.report.merges
        );
        assert_eq!(first.records.len(), second.records.len());
        assert!(!first.records.is_empty());
        let actions: Vec<&str> = first
            .audit
            .iter()
            .flat_map(|envelope| envelope.decisions.iter().map(|d| d.action.as_str()))
            .collect();
        assert!(actions.contains(&"MERGE"), "actions: {actions:?}");
        assert_eq!(
            actions,
            second
                .audit
                .iter()
                .flat_map(|envelope| envelope.decisions.iter().map(|d| d.action.as_str()))
                .collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn v2_replay_loads_selected_markets_and_keeps_unscoped_gaps() {
        let dir = std::env::temp_dir().join(format!("capv2-market-filter-{}", uuid::Uuid::new_v4()));
        let markets = write_multi_market_v2_tape(&dir, 2).unwrap();
        let root = capture_v2::service::v2_dir(&dir);
        let mut config = capture_v2::Config::new(&root);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        let mut store = capture_v2::Store::open(config).unwrap();
        let mut gap = CaptureEvent::skeleton(
            "polymarket_clob_ws",
            "gap",
            r#"{"reason":"feed gap"}"#,
            1_700_000_000_001_000,
        );
        gap.event_id = "unscoped-feed-gap".into();
        store.push(gap).unwrap();
        store.shutdown().unwrap();

        let condition_ids = [markets[0].condition_id.clone()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let token_ids = [markets[0].yes_token.clone(), markets[0].no_token.clone()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let loaded = capture_v2::catalog::read_range_for_markets(
            &root,
            &capture_v2::catalog::Query::full(),
            Some(&condition_ids),
            Some(&token_ids),
        )
        .unwrap();
        assert_eq!(loaded.events.len(), 11);
        assert!(loaded.events.iter().any(|event| event.event_id == "unscoped-feed-gap"));
        assert!(loaded.events.iter().all(|event| {
            event.event_id == "unscoped-feed-gap"
                || event.condition_id.as_deref() == Some(markets[0].condition_id.as_str())
        }));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn v2_replay_reads_the_published_catalog_only() {
        let dir = std::env::temp_dir().join(format!("capv2-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        let mut store = capture_v2::Store::open(config).unwrap();
        let mut event =
            CaptureEvent::skeleton("test", "gap", r#"{"id":"fixture"}"#, 1_700_000_000_000_000);
        event.event_id = "fixture".into();
        event.token_id = Some("yes".into());
        store.push(event).unwrap();
        store.shutdown().unwrap();
        let loaded = load_v2(&dir).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].event_id, "fixture");
        std::fs::write(
            dir.join("capture_v2").join("orphan.parquet"),
            b"unpublished",
        )
        .unwrap();
        let again = load_v2(&dir).unwrap();
        assert_eq!(again.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_only_preflight_refuses_instead_of_skipping_the_l2_check() {
        use crate::historical_backtest::catalog::Catalog;
        use crate::historical_backtest::execute::{preflight, Coverage};

        let v2 = preflight(
            &Catalog::default(),
            &[],
            &["V2_ONLY".into()],
            &Coverage::default(),
        );
        // No market and no readable V2 store: never ready, and never falls back to V1.
        assert!(!v2.ready);
        assert!(!v2.reasons.is_empty(), "{:?}", v2.reasons);
        assert!(v2
            .reasons
            .iter()
            .all(|reason| !reason.contains("l2_capture")));
        let v1 = preflight(
            &Catalog::default(),
            &[],
            &["polymarket_clob/l2_capture".into()],
            &Coverage::default(),
        );
        assert!(!v1.ready);
        assert!(
            v1.reasons.iter().any(|reason| reason == V1_RETIRED),
            "{:?}",
            v1.reasons
        );
    }

    #[test]
    fn v2_replay_matches_the_same_events_through_gdsm_step() {
        use crate::gdsm::{paper_10k, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{preflight, Coverage, MarketSpec, RunSpec};
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let dir = std::env::temp_dir().join(format!("capv2-gdsm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 8;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        let stamp = 1_700_000_000_000_000i64;
        store.set_now_us(stamp);
        for (id, token, bids, asks) in [
            ("by", "yes", "[[\"0.40\",\"100\"]]", "[[\"0.42\",\"100\"]]"),
            ("bn", "no", "[[\"0.58\",\"100\"]]", "[[\"0.60\",\"100\"]]"),
        ] {
            let mut event = CaptureEvent::skeleton("polymarket", "book", "{}", stamp);
            event.event_id = id.into();
            event.condition_id = Some("c1".into());
            event.token_id = Some(token.into());
            event.bids_json = Some(bids.into());
            event.asks_json = Some(asks.into());
            event.tick_size = Some("0.01".into());
            event.timestamp_exchange_ms = Some(stamp / 1000);
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
        let spec = RunSpec {
            capital: Decimal::from_str("10000").unwrap(),
            markets: vec![MarketSpec {
                condition_id: "c1".into(),
                yes_token: "yes".into(),
                no_token: "no".into(),
                title: "c1".into(),
                event_group: "c1".into(),
                end_ts: 4_000_000_000,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: paper_10k(),
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: ReplayIntegrityMode::GapAware,
        };
        let ready = preflight(
            &crate::historical_backtest::catalog::Catalog::default(),
            &spec.markets,
            &[format!("V2_ONLY:{}", dir.display())],
            &Coverage::default(),
        );
        assert!(ready.ready, "{:?}", ready.reasons);
        let v2 = run_gdsm_v2(&dir, &spec, None, None).unwrap();
        assert_eq!(v2.source, "capture_v2");
        assert_eq!(v2.events_loaded, 2);
        let direct = super::super::execute::run_gdsm(v2_events_again(&dir), &spec, None).unwrap();
        assert_eq!(direct.report.fingerprint, v2.output.report.fingerprint);
        assert_eq!(direct.state.fills.len(), v2.output.state.fills.len());
        assert_eq!(direct.state.orders.len(), v2.output.state.orders.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compacted_and_uncompacted_v2_tapes_match_through_gdsm_step() {
        use crate::gdsm::{paper_10k, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{MarketSpec, RunSpec};
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let dir = std::env::temp_dir().join(format!("capv2-gdsm-compact-{}", std::process::id()));
        let copy =
            std::env::temp_dir().join(format!("capv2-gdsm-compact-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        let stamp = 1_700_000_000_000_000i64;
        store.set_now_us(stamp);
        for (index, token, bids, asks) in [
            (0, "yes", "[[\"0.40\",\"100\"]]", "[[\"0.42\",\"80\"]]"),
            (1, "no", "[[\"0.58\",\"90\"]]", "[[\"0.60\",\"70\"]]"),
            (2, "yes", "[[\"0.41\",\"100\"]]", "[[\"0.43\",\"80\"]]"),
            (3, "no", "[[\"0.57\",\"90\"]]", "[[\"0.59\",\"70\"]]"),
        ] {
            let mut event =
                CaptureEvent::skeleton("polymarket", "book", "{}", stamp + index * 1_000_000);
            event.event_id = format!("b{index}");
            event.condition_id = Some("c1".into());
            event.token_id = Some(token.into());
            event.bids_json = Some(bids.into());
            event.asks_json = Some(asks.into());
            event.tick_size = Some("0.01".into());
            event.timestamp_exchange_ms = Some((stamp + index * 1_000_000) / 1000);
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
        let status = std::process::Command::new("cp")
            .args(["-a", &dir.to_string_lossy(), &copy.to_string_lossy()])
            .status()
            .unwrap();
        assert!(status.success());
        let report = capture_v2::compact::run_with(
            &copy,
            &capture_v2::compact::Options {
                target_bytes: u64::MAX,
                min_files: 2,
                max_files: 8,
            },
        )
        .unwrap();
        assert!(report.batches >= 1, "{report:?}");
        let spec = RunSpec {
            capital: Decimal::from_str("10000").unwrap(),
            markets: vec![MarketSpec {
                condition_id: "c1".into(),
                yes_token: "yes".into(),
                no_token: "no".into(),
                title: "c1".into(),
                event_group: "c1".into(),
                end_ts: 4_000_000_000,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: paper_10k(),
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: ReplayIntegrityMode::GapAware,
        };
        let original = run_gdsm_v2(&dir, &spec, None, None).unwrap();
        let compacted = run_gdsm_v2(&copy, &spec, None, None).unwrap();
        assert_eq!(original.events_loaded, compacted.events_loaded);
        assert_eq!(original.output.report, compacted.output.report);
        assert_eq!(
            original.output.state.fills.len(),
            compacted.output.state.fills.len()
        );
        assert_eq!(
            original.output.state.orders.len(),
            compacted.output.state.orders.len()
        );
        assert_eq!(
            original.output.state.merges.len(),
            compacted.output.state.merges.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }

    #[test]
    fn hour_tapes_gdsm_when_requested() {
        let Ok(left) = std::env::var("CAPTURE_V2_GDSM_A") else {
            return;
        };
        let Ok(right) = std::env::var("CAPTURE_V2_GDSM_B") else {
            return;
        };
        use crate::gdsm::{paper_10k, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{MarketSpec, RunSpec};
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let spec = RunSpec {
            capital: Decimal::from_str("10000").unwrap(),
            markets: vec![MarketSpec {
                condition_id: "0xcond".into(),
                yes_token: "yes".into(),
                no_token: "no".into(),
                title: "probe".into(),
                event_group: "probe".into(),
                end_ts: 4_000_000_000,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: paper_10k(),
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: ReplayIntegrityMode::GapAware,
        };
        let left_run = run_gdsm_v2(std::path::Path::new(&left), &spec, None, None).unwrap();
        let right_run = run_gdsm_v2(std::path::Path::new(&right), &spec, None, None).unwrap();
        let same = left_run.output.report == right_run.output.report;
        std::fs::write(
            "/tmp/capture-v2-gdsm-hour.txt",
            format!(
                "events {}/{} seals {}/{} fingerprint_eq {} fills {}/{} partial {}/{} orders {}/{} merges {}/{} paired {}/{} realized {}/{} unrealized {}/{} final {}/{} bankroll {}/{} same_report {same}\n",
                left_run.events_loaded,
                right_run.events_loaded,
                left_run.seals_read,
                right_run.seals_read,
                left_run.output.report.fingerprint == right_run.output.report.fingerprint,
                left_run.output.report.fills,
                right_run.output.report.fills,
                left_run.output.report.partial_fills,
                right_run.output.report.partial_fills,
                left_run.output.report.orders,
                right_run.output.report.orders,
                left_run.output.report.merges,
                right_run.output.report.merges,
                left_run.output.report.paired_markets,
                right_run.output.report.paired_markets,
                left_run.output.report.realized_pnl,
                right_run.output.report.realized_pnl,
                left_run.output.report.unrealized_pnl,
                right_run.output.report.unrealized_pnl,
                left_run.output.report.final_capital,
                right_run.output.report.final_capital,
                left_run.output.state.capital.bankroll,
                right_run.output.state.capital.bankroll,
            ),
        )
        .unwrap();
        assert!(
            same,
            "compacted replay diverged; see /tmp/capture-v2-gdsm-hour.txt"
        );
        assert_eq!(
            left_run.output.state.fills.len(),
            right_run.output.state.fills.len()
        );
        assert_eq!(
            left_run.output.state.orders.len(),
            right_run.output.state.orders.len()
        );
        assert_eq!(
            left_run.output.state.merges.len(),
            right_run.output.state.merges.len()
        );
    }

    #[test]
    fn a_book_without_levels_is_rejected_before_gdsm_step() {
        let mut event = CaptureEvent::skeleton("polymarket", "book", "{}", 1_700_000_000_000_000);
        event.event_id = "ev-0".into();
        event.condition_id = Some("0xcond".into());
        event.token_id = Some("yes".into());
        let err = to_replay(&event).unwrap_err();
        assert!(err.contains("no book levels"), "{err}");
    }

    #[test]
    fn scripted_trades_match_after_compaction() {
        use crate::gdsm::{paper_10k, Leg, OrderSide, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{MarketSpec, RunSpec};
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let dir = std::env::temp_dir().join(format!("capv2-trade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        let base_sec = 1_700_000_000i64;
        let push = |store: &mut capture_v2::Store,
                    id: &str,
                    kind: &str,
                    token: &str,
                    second: i64,
                    price: &str,
                    size: &str,
                    side: &str,
                    book: bool| {
            let ms = (base_sec + second) * 1000;
            let mut event = CaptureEvent::skeleton("clob_ws", kind, "{}", ms * 1000);
            event.event_id = id.into();
            event.condition_id = Some("cond-trade".into());
            event.token_id = Some(token.into());
            event.timestamp_exchange_ms = Some(ms);
            event.tick_size = Some("0.01".into());
            if book {
                let (bid, ask) = if token == "yes" {
                    ("0.40", "0.42")
                } else {
                    ("0.50", "0.52")
                };
                event.bids_json = Some(format!(r#"[["{bid}","1000"]]"#));
                event.asks_json = Some(format!(r#"[["{ask}","1000"]]"#));
            } else {
                event.price = Some(price.into());
                event.size = Some(size.into());
                event.side = Some(side.into());
                event.trade_id = Some(id.into());
            }
            store.set_now_us(ms * 1000);
            store.push(event).unwrap();
        };
        for (second, suffix) in [(0i64, "a"), (1, "b"), (2, "c"), (3, "d"), (4, "e")] {
            push(
                &mut store,
                &format!("yes-book-{suffix}"),
                "book",
                "yes",
                second,
                "",
                "",
                "",
                true,
            );
            push(
                &mut store,
                &format!("no-book-{suffix}"),
                "book",
                "no",
                second,
                "",
                "",
                "",
                true,
            );
        }
        push(
            &mut store,
            "yes-partial",
            "trade",
            "yes",
            1,
            "0.39",
            "10",
            "sell",
            false,
        );
        push(
            &mut store, "yes-rest", "trade", "yes", 2, "0.39", "1000", "sell", false,
        );
        push(
            &mut store,
            "no-partial",
            "trade",
            "no",
            3,
            "0.49",
            "8",
            "sell",
            false,
        );
        push(
            &mut store, "no-rest", "trade", "no", 4, "0.49", "1000", "sell", false,
        );
        let review = 1 + 2_592_000;
        push(
            &mut store,
            "yes-review",
            "book",
            "yes",
            review,
            "",
            "",
            "",
            true,
        );
        push(
            &mut store,
            "no-review",
            "book",
            "no",
            review,
            "",
            "",
            "",
            true,
        );
        push(
            &mut store,
            "yes-review-2",
            "book",
            "yes",
            review + 1,
            "",
            "",
            "",
            true,
        );
        push(
            &mut store,
            "no-review-2",
            "book",
            "no",
            review + 1,
            "",
            "",
            "",
            true,
        );
        push(
            &mut store,
            "yes-sell-print",
            "trade",
            "yes",
            review + 1,
            "0.44",
            "3",
            "buy",
            false,
        );
        store.shutdown().unwrap();

        let copy = std::env::temp_dir().join(format!("capv2-trade-c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&copy);
        assert!(std::process::Command::new("cp")
            .args(["-a", &dir.to_string_lossy(), &copy.to_string_lossy()])
            .status()
            .unwrap()
            .success());
        let compacted = capture_v2::compact::run_with(
            &copy,
            &capture_v2::compact::Options {
                target_bytes: u64::MAX,
                min_files: 2,
                max_files: 32,
            },
        )
        .unwrap();
        assert!(compacted.batches >= 1, "{compacted:?}");

        let mut gdsm = paper_10k();
        gdsm.all_binary = true;
        // This test checks that sell orders and their fills survive compaction. Hold-first
        // never places a sell, so it runs the legacy residual policy.
        gdsm.hold_first = false;
        let spec = RunSpec {
            capital: Decimal::from_str("10000").unwrap(),
            markets: vec![MarketSpec {
                condition_id: "cond-trade".into(),
                yes_token: "yes".into(),
                no_token: "no".into(),
                title: "scripted".into(),
                event_group: "scripted".into(),
                end_ts: base_sec + 80 * 86_400,
                tags: vec![],
            }],
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: gdsm,
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: ReplayIntegrityMode::GapAware,
        };
        let first = run_gdsm_v2(&dir, &spec, None, None).unwrap();
        let second = run_gdsm_v2(&dir, &spec, None, None).unwrap();
        let compacted_run = run_gdsm_v2(&copy, &spec, None, None).unwrap();
        assert_eq!(first.output.report, second.output.report);
        assert_eq!(first.output.report, compacted_run.output.report);
        assert!(first.output.state.capital.identity_ok());
        assert!(compacted_run.output.state.capital.identity_ok());
        assert_eq!(
            first.output.state.capital.bankroll,
            compacted_run.output.state.capital.bankroll
        );
        let yes_buy = first.output.state.fills.iter().any(|fill| {
            fill.leg == Leg::Yes
                && first
                    .output
                    .state
                    .orders
                    .iter()
                    .any(|order| order.id == fill.order_id && order.side == OrderSide::Buy)
        });
        let no_buy = first.output.state.fills.iter().any(|fill| {
            fill.leg == Leg::No
                && first
                    .output
                    .state
                    .orders
                    .iter()
                    .any(|order| order.id == fill.order_id && order.side == OrderSide::Buy)
        });
        assert!(yes_buy, "first leg did not fill");
        assert!(no_buy, "second leg did not fill");
        let yes_ts = first
            .output
            .state
            .fills
            .iter()
            .filter(|fill| fill.leg == Leg::Yes)
            .map(|fill| fill.ts)
            .min()
            .unwrap();
        let no_ts = first
            .output
            .state
            .fills
            .iter()
            .filter(|fill| fill.leg == Leg::No)
            .map(|fill| fill.ts)
            .min()
            .unwrap();
        assert!(yes_ts < no_ts, "yes {yes_ts} no {no_ts}");
        assert!(
            first.output.report.partial_fills >= 1,
            "{:?}",
            first.output.report
        );
        let sell_ids: Vec<_> = first
            .output
            .state
            .orders
            .iter()
            .filter(|order| order.side == OrderSide::Sell)
            .map(|order| order.id.clone())
            .collect();
        assert!(!sell_ids.is_empty(), "no sell order");
        assert!(
            first
                .output
                .state
                .fills
                .iter()
                .any(|fill| sell_ids.iter().any(|id| id == &fill.order_id)),
            "sell order was not filled"
        );
        let inventory = first
            .output
            .state
            .markets
            .get("cond-trade")
            .expect("market inventory");
        assert!(
            inventory.yes_shares != Decimal::ZERO || inventory.no_shares != Decimal::ZERO,
            "inventory did not change"
        );
        eprintln!(
            "trade_replay fills={} partial={} orders={} sell_orders={} merges={} bankroll={} realized={} yes_shares={} no_shares={} events={}/{}",
            first.output.report.fills,
            first.output.report.partial_fills,
            first.output.report.orders,
            sell_ids.len(),
            first.output.report.merges,
            first.output.state.capital.bankroll,
            first.output.report.realized_pnl,
            inventory.yes_shares,
            inventory.no_shares,
            first.events_loaded,
            compacted_run.events_loaded
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }

    // ---- Tick-size metadata (2026-12-10) -------------------------------------------------

    fn tick_event(id: &str, kind: &str, token: &str, us: i64) -> CaptureEvent {
        let mut event =
            CaptureEvent::skeleton("clob_ws", kind, &format!("{{\"id\":\"{id}\"}}"), us);
        event.event_id = id.into();
        event.condition_id = Some("c-tick".into());
        event.token_id = Some(token.into());
        event.timestamp_exchange_ms = Some(us / 1000);
        event
    }

    fn tick_book(
        id: &str,
        token: &str,
        us: i64,
        bid: &str,
        ask: &str,
        tick: Option<&str>,
    ) -> CaptureEvent {
        let mut event = tick_event(id, "book", token, us);
        event.bids_json = Some(format!(r#"[["{bid}","1000"]]"#));
        event.asks_json = Some(format!(r#"[["{ask}","1000"]]"#));
        event.tick_size = tick.map(str::to_string);
        event
    }

    fn replay_tick(event: &CaptureEvent) -> rust_decimal::Decimal {
        match to_replay(event).unwrap().unwrap().kind {
            super::super::replay::ReplayKind::Book { tick, .. } => tick,
            super::super::replay::ReplayKind::TickSize { tick } => tick,
            other => panic!("not a tick-bearing row: {other:?}"),
        }
    }

    #[test]
    fn socket_object_levels_and_fixture_pairs_both_parse_and_garbage_is_refused() {
        use super::super::replay::ReplayKind;
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let mut book = tick_book("obj", "yes", 1, "0.40", "0.42", Some("0.01"));
        book.bids_json =
            Some(r#"[{"price":"0.4","size":"120.5"},{"price":"0.39","size":"10"}]"#.into());
        book.asks_json = Some(r#"[{"price":"0.42","size":"80"}]"#.into());
        match to_replay(&book).unwrap().unwrap().kind {
            ReplayKind::Book { bids, asks, tick } => {
                assert_eq!(
                    bids,
                    vec![
                        (
                            Decimal::from_str("0.4").unwrap(),
                            Decimal::from_str("120.5").unwrap()
                        ),
                        (Decimal::from_str("0.39").unwrap(), Decimal::from(10)),
                    ]
                );
                assert_eq!(asks.len(), 1);
                assert_eq!(tick, Decimal::from_str("0.01").unwrap());
            }
            other => panic!("{other:?}"),
        }
        for bad in [
            r#"[{"price":"0.4"}]"#,
            r#"[["0.4"]]"#,
            r#"[{"price":"x","size":"1"}]"#,
            r#"{"price":"0.4"}"#,
            r#"[7]"#,
        ] {
            book.bids_json = Some(bad.into());
            assert!(to_replay(&book).is_err(), "{bad}");
        }
    }

    #[test]
    fn v2_tick_accepts_clob_ticks_and_zeroes_everything_else() {
        use rust_decimal::Decimal;
        use std::str::FromStr;
        for good in ["0.1", "0.01", "0.001", "0.0001", "0.005", " 0.01 "] {
            assert_eq!(
                v2_tick(Some(good)),
                Decimal::from_str(good.trim()).unwrap(),
                "{good}"
            );
        }
        for bad in [
            None,
            Some(""),
            Some("abc"),
            Some("0"),
            Some("-0.01"),
            Some("0.03"),
            Some("0.2"),
            Some("1"),
            Some("NaN"),
        ] {
            assert_eq!(v2_tick(bad), Decimal::ZERO, "{bad:?}");
        }
    }

    #[test]
    fn v2_rows_map_to_replay_with_their_own_tick_and_side() {
        use super::super::replay::ReplayKind;
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let d = |t: &str| Decimal::from_str(t).unwrap();
        assert_eq!(
            replay_tick(&tick_book("b1", "yes", 1, "0.401", "0.405", Some("0.001"))),
            d("0.001")
        );
        assert_eq!(
            replay_tick(&tick_book("b2", "yes", 1, "0.40", "0.42", Some("0.01"))),
            d("0.01")
        );
        assert_eq!(
            replay_tick(&tick_book("b3", "yes", 1, "0.40", "0.42", None)),
            Decimal::ZERO
        );
        assert_eq!(
            replay_tick(&tick_book("b4", "yes", 1, "0.40", "0.42", Some("bogus"))),
            Decimal::ZERO
        );
        let mut change = tick_event("t1", "tick_size_change", "yes", 1);
        change.tick_size = Some("0.001".into());
        assert_eq!(replay_tick(&change), d("0.001"));
        change.tick_size = None;
        assert_eq!(replay_tick(&change), Decimal::ZERO);

        let mut level = tick_event("l1", "price_change", "yes", 1);
        level.price = Some("0.43".into());
        level.size = Some("10".into());
        for (side, bid) in [
            ("BUY", true),
            ("buy", true),
            ("SELL", false),
            ("sell", false),
        ] {
            level.side = Some(side.into());
            match to_replay(&level).unwrap().unwrap().kind {
                ReplayKind::Level { bid: got, .. } => assert_eq!(got, bid, "{side}"),
                other => panic!("{other:?}"),
            }
        }
        level.side = Some("sideways".into());
        assert!(to_replay(&level).is_err());
        level.side = None;
        assert!(to_replay(&level).is_err());

        let mut print = tick_event("p1", "last_trade_price", "yes", 1);
        print.price = Some("0.42".into());
        print.size = Some("7".into());
        print.transaction_hash = Some("0xhash".into());
        for (side, sell) in [("SELL", true), ("BUY", false)] {
            print.side = Some(side.into());
            match to_replay(&print).unwrap().unwrap().kind {
                ReplayKind::Trade {
                    id, aggressor_sell, ..
                } => {
                    assert_eq!(aggressor_sell, sell, "{side}");
                    assert_eq!(id, "0xhash");
                }
                other => panic!("{other:?}"),
            }
        }
        for skip in V2_NON_REPLAY_TYPES {
            assert!(
                to_replay(&tick_event("s", skip, "yes", 1))
                    .unwrap()
                    .is_none(),
                "{skip}"
            );
        }
        assert!(to_replay(&tick_event("u", "mystery", "yes", 1)).is_err());
    }

    #[test]
    fn ticks_survive_seal_compaction_and_a_reopen_without_shutdown() {
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let dir = std::env::temp_dir().join(format!("capv2-tick-store-{}", std::process::id()));
        let copy =
            std::env::temp_dir().join(format!("capv2-tick-store-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
        let base = 1_700_000_000_000_000i64;
        let rows = |offset: i64| {
            let mut change = tick_event(
                &format!("t{offset}"),
                "tick_size_change",
                "c",
                base + offset + 3,
            );
            change.tick_size = Some("0.005".into());
            change.previous_size = Some("0.01".into());
            vec![
                tick_book(
                    &format!("a{offset}"),
                    "a",
                    base + offset,
                    "0.40",
                    "0.42",
                    Some("0.01"),
                ),
                tick_book(
                    &format!("b{offset}"),
                    "b",
                    base + offset + 1,
                    "0.401",
                    "0.405",
                    Some("0.001"),
                ),
                tick_book(
                    &format!("c{offset}"),
                    "c",
                    base + offset + 2,
                    "0.40",
                    "0.42",
                    Some("0.01"),
                ),
                change,
                tick_book(
                    &format!("d{offset}"),
                    "d",
                    base + offset + 4,
                    "0.40",
                    "0.42",
                    None,
                ),
            ]
        };
        // Sealed parts, one row each, then compacted in a copy.
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        for event in rows(0) {
            store.set_now_us(event.timestamp_received_us);
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
        assert!(std::process::Command::new("cp")
            .args(["-a", &dir.to_string_lossy(), &copy.to_string_lossy()])
            .status()
            .unwrap()
            .success());
        let report = capture_v2::compact::run_with(
            &copy,
            &capture_v2::compact::Options {
                target_bytes: u64::MAX,
                min_files: 2,
                max_files: 64,
            },
        )
        .unwrap();
        assert!(report.batches >= 1, "{report:?}");
        // Rows still in the WAL when the writer goes away (no shutdown), recovered on reopen.
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.target_bytes = u64::MAX;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        for event in rows(1_000_000) {
            store.set_now_us(event.timestamp_received_us);
            store.push(event).unwrap();
        }
        store.sync_durable().unwrap();
        drop(store);
        let mut config = capture_v2::Config::new(&dir);
        config.manual_clock = true;
        capture_v2::Store::open(config).unwrap().shutdown().unwrap();

        let d = |t: &str| Decimal::from_str(t).unwrap();
        let expect = |events: &[CaptureEvent], copies: usize| {
            let ticks: Vec<(String, String, Decimal)> = events
                .iter()
                .map(|e| {
                    (
                        e.event_type.clone(),
                        e.token_id.clone().unwrap(),
                        replay_tick(e),
                    )
                })
                .collect();
            for (kind, token, want) in [
                ("book", "a", d("0.01")),
                ("book", "b", d("0.001")),
                ("book", "c", d("0.01")),
                ("tick_size_change", "c", d("0.005")),
                ("book", "d", Decimal::ZERO),
            ] {
                let seen: Vec<_> = ticks
                    .iter()
                    .filter(|(k, t, _)| k == kind && t == token)
                    .collect();
                assert_eq!(seen.len(), copies, "{kind} {token}: {ticks:?}");
                assert!(
                    seen.iter().all(|(_, _, tick)| *tick == want),
                    "{kind} {token}: {seen:?}"
                );
            }
        };
        expect(&capture_v2::catalog::load_events(&copy).unwrap(), 1);
        expect(&capture_v2::catalog::load_events(&dir).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }

    fn tick_spec(markets: &[(&str, &str, &str)]) -> super::super::execute::RunSpec {
        use crate::gdsm::{paper_10k, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{MarketSpec, RunSpec};
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        RunSpec {
            capital: rust_decimal::Decimal::from(10_000),
            markets: markets
                .iter()
                .map(|(condition, yes, no)| MarketSpec {
                    condition_id: (*condition).into(),
                    yes_token: (*yes).into(),
                    no_token: (*no).into(),
                    title: (*condition).into(),
                    event_group: (*condition).into(),
                    end_ts: 1_700_000_000 + 80 * 86_400,
                    tags: vec![],
                })
                .collect(),
            quote_mode: QuoteMode::Simultaneous,
            sim_mode: SimMode::Conservative,
            config: {
                let mut config = paper_10k();
                config.all_binary = true;
                config
            },
            slippage_bps: 0,
            latency_ms: 0,
            max_steps: None,
            integrity_mode: ReplayIntegrityMode::GapAware,
        }
    }

    fn tick_tape(
        condition: &str,
        yes_tick: Option<&str>,
        no_tick: Option<&str>,
        prices: [&str; 4],
    ) -> Vec<CaptureEvent> {
        let base = 1_700_000_000_000_000i64;
        let mut events = Vec::new();
        for second in 0..6i64 {
            let us = base + second * 1_000_000;
            let mut yes = tick_book(
                &format!("{condition}-y{second}"),
                &format!("{condition}-yes"),
                us,
                prices[0],
                prices[1],
                yes_tick,
            );
            yes.condition_id = Some(condition.into());
            let mut no = tick_book(
                &format!("{condition}-n{second}"),
                &format!("{condition}-no"),
                us + 1,
                prices[2],
                prices[3],
                no_tick,
            );
            no.condition_id = Some(condition.into());
            events.push(yes);
            events.push(no);
        }
        events
    }

    fn replay_of(
        events: &[CaptureEvent],
        spec: &super::super::execute::RunSpec,
    ) -> super::super::execute::RunOutput {
        let replay: Vec<_> = events
            .iter()
            .filter_map(|e| to_replay(e).unwrap())
            .collect();
        super::super::execute::run_gdsm(replay, spec, None).unwrap()
    }

    #[test]
    fn replay_prices_each_market_on_its_recorded_tick() {
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let fine = tick_tape(
            "fine",
            Some("0.001"),
            Some("0.001"),
            ["0.401", "0.419", "0.501", "0.519"],
        );
        let coarse = tick_tape(
            "coarse",
            Some("0.01"),
            Some("0.01"),
            ["0.40", "0.42", "0.50", "0.52"],
        );
        let mut both = fine.clone();
        both.extend(coarse.clone());
        let spec = tick_spec(&[
            ("fine", "fine-yes", "fine-no"),
            ("coarse", "coarse-yes", "coarse-no"),
        ]);
        let out = replay_of(&both, &spec);
        let on_grid = |cond: &str, tick: &str| {
            let tick = Decimal::from_str(tick).unwrap();
            let orders: Vec<_> = out
                .state
                .orders
                .iter()
                .filter(|o| o.condition_id == cond)
                .collect();
            assert!(!orders.is_empty(), "{cond} placed no order");
            for order in &orders {
                assert_eq!(
                    (order.limit / tick).fract(),
                    Decimal::ZERO,
                    "{cond} {} off {tick}",
                    order.limit
                );
            }
            orders.iter().map(|o| o.limit).collect::<Vec<_>>()
        };
        let fine_limits = on_grid("fine", "0.001");
        on_grid("coarse", "0.01");
        // A 0.01 assumption could not have produced these prices.
        assert!(
            fine_limits
                .iter()
                .any(|l| (*l / Decimal::from_str("0.01").unwrap()).fract() != Decimal::ZERO),
            "{fine_limits:?}"
        );
    }

    #[test]
    fn a_market_without_tick_metadata_is_not_quoted() {
        let spec = tick_spec(&[("none", "none-yes", "none-no")]);
        for (yes, no) in [
            (None, None),
            (Some("0.01"), None),
            (Some("bogus"), Some("0.01")),
            (Some("0.03"), Some("0.03")),
        ] {
            let tape = tick_tape("none", yes, no, ["0.40", "0.42", "0.50", "0.52"]);
            let out = replay_of(&tape, &spec);
            assert!(
                out.state.orders.is_empty(),
                "{yes:?}/{no:?}: {:?}",
                out.state.orders
            );
            assert!(out.state.fills.is_empty());
        }
        let valid = tick_tape(
            "none",
            Some("0.01"),
            Some("0.01"),
            ["0.40", "0.42", "0.50", "0.52"],
        );
        assert!(
            !replay_of(&valid, &spec).state.orders.is_empty(),
            "control: a valid tick quotes"
        );
    }

    #[test]
    fn a_tick_change_regrids_and_a_gap_forgets_the_old_tick() {
        let spec = tick_spec(&[("chg", "chg-yes", "chg-no")]);
        // Books at 0.01 that omit the tick after the first one keep it.
        let mut tape = tick_tape("chg", None, None, ["0.40", "0.42", "0.50", "0.52"]);
        tape[0].tick_size = Some("0.01".into());
        tape[1].tick_size = Some("0.01".into());
        assert!(
            !replay_of(&tape, &spec).state.orders.is_empty(),
            "tick carried from the first book"
        );
        // An explicit change to an unusable tick stops quoting.
        let mut bad = tape.clone();
        for token in ["chg-yes", "chg-no"] {
            let mut change = tick_event(
                &format!("x-{token}"),
                "tick_size_change",
                token,
                1_700_000_000_000_500,
            );
            change.condition_id = Some("chg".into());
            change.tick_size = Some("0.3".into());
            bad.insert(2, change);
        }
        assert!(replay_of(&bad, &spec).state.orders.is_empty());
        // A gap clears the carried tick: tickless recovery books are not priced on the old grid.
        let mut gapped = tape.clone();
        for token in ["chg-yes", "chg-no"] {
            let mut gap = tick_event(&format!("g-{token}"), "gap", token, 1_700_000_000_000_500);
            gap.condition_id = Some("chg".into());
            gapped.insert(2, gap);
        }
        let out = replay_of(&gapped, &spec);
        assert!(
            out.state.orders.iter().all(|o| o.placed_ts < 1_700_000_001),
            "orders after the gap: {:?}",
            out.state
                .orders
                .iter()
                .map(|o| o.placed_ts)
                .collect::<Vec<_>>()
        );
    }

    fn v2_events_again(dir: &std::path::Path) -> Vec<super::super::replay::ReplayEvent> {
        let loaded = capture_v2::catalog::load_events(dir).unwrap();
        loaded
            .iter()
            .filter_map(|event| to_replay(event).unwrap())
            .collect()
    }

    #[test]
    fn every_repeated_outage_reaches_replay_as_its_own_gap_before_and_after_compaction() {
        let dir = std::env::temp_dir().join(format!("capv2-replay-outages-{}", std::process::id()));
        let copy =
            std::env::temp_dir().join(format!("capv2-replay-outages-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
        let base = 1_700_000_000_000_000i64;
        let tokens: std::collections::BTreeSet<String> =
            ["a", "b"].iter().map(|t| t.to_string()).collect();
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        config.manual_clock = true;
        let mut store = capture_v2::Store::open(config).unwrap();
        for outage in 0..3i64 {
            let at = base + outage * 10_000_000;
            for token in &tokens {
                let book = tick_book(
                    &format!("book-{outage}-{token}"),
                    token,
                    at - 1,
                    "0.40",
                    "0.42",
                    Some("0.01"),
                );
                store.set_now_us(book.timestamp_received_us);
                store.push(book).unwrap();
            }
            store.set_now_us(at);
            for marker in capture_v2::collector::outage_markers(&tokens, at, outage as u64 + 1) {
                store.push(marker).unwrap();
            }
        }
        store.shutdown().unwrap();
        assert!(std::process::Command::new("cp")
            .args(["-a", &dir.to_string_lossy(), &copy.to_string_lossy()])
            .status()
            .unwrap()
            .success());
        let report = capture_v2::compact::run_with(
            &copy,
            &capture_v2::compact::Options {
                target_bytes: u64::MAX,
                min_files: 2,
                max_files: 64,
            },
        )
        .unwrap();
        assert!(report.batches >= 1, "{report:?}");
        for root in [&dir, &copy] {
            let events = load_v2(root).unwrap();
            let replay: Vec<super::super::replay::ReplayEvent> = events
                .iter()
                .filter_map(|e| to_replay(e).unwrap())
                .collect();
            let gaps: Vec<&super::super::replay::ReplayEvent> = replay
                .iter()
                .filter(|e| matches!(e.kind, super::super::replay::ReplayKind::Gap { .. }))
                .collect();
            assert_eq!(
                gaps.len(),
                6,
                "{}: every outage of every token must replay",
                root.display()
            );
            for token in &tokens {
                assert_eq!(
                    gaps.iter().filter(|e| &e.token_id == token).count(),
                    3,
                    "{token}"
                );
                // Each outage replays at its own receive time, in order.
                let times: Vec<i64> = gaps
                    .iter()
                    .filter(|e| &e.token_id == token)
                    .map(|e| e.ts_ms)
                    .collect();
                let expected: Vec<i64> = (0..3i64)
                    .map(|outage| (base + outage * 10_000_000) / 1000)
                    .collect();
                assert_eq!(times, expected, "{token}");
            }
            // Both tokens of one outage share its time (a simultaneous outage).
            for outage in 0..3i64 {
                let at = (base + outage * 10_000_000) / 1000;
                assert_eq!(
                    gaps.iter().filter(|e| e.ts_ms == at).count(),
                    2,
                    "outage {outage}"
                );
            }
            // Book, then that outage's gap, for each token, three times.
            let kinds: Vec<(&str, bool)> = replay
                .iter()
                .map(|e| {
                    (
                        e.token_id.as_str(),
                        matches!(e.kind, super::super::replay::ReplayKind::Gap { .. }),
                    )
                })
                .collect();
            for token in ["a", "b"] {
                let seq: Vec<bool> = kinds
                    .iter()
                    .filter(|(t, _)| *t == token)
                    .map(|(_, gap)| *gap)
                    .collect();
                assert_eq!(seq, [false, true, false, true, false, true], "{token}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }
}
