//! Explicit replay source selection. V2 never falls through to `l2_capture`.

use std::path::Path;

use capture_v2::event::CaptureEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaySource {
    V1Only,
    V2Only,
    ExplicitRequired,
}

pub fn classify(sources: &[String]) -> Result<ReplaySource, String> {
    let v2 = sources.iter().any(|source| {
        source == "V2_ONLY"
            || source.starts_with("V2_ONLY:")
            || source.contains("capture_v2")
    });
    let v1 = sources.iter().any(|source| source.contains("l2_capture"));
    if v1 && v2 {
        return Err(
            "explicit source required: refusing to mix capture_v2 with l2_capture".into(),
        );
    }
    if v2 {
        return Ok(ReplaySource::V2Only);
    }
    if sources.is_empty() || v1 {
        return Ok(ReplaySource::V1Only);
    }
    Ok(ReplaySource::ExplicitRequired)
}

pub fn v2_root(sources: &[String]) -> Option<std::path::PathBuf> {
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

pub fn load_v2(root: &Path) -> Result<Vec<CaptureEvent>, String> {
    capture_v2::catalog::load_events(root)
}

pub fn explain(
    sources: &[String],
    markets: &[super::execute::MarketSpec],
    coverage: &super::execute::Coverage,
) -> Vec<String> {
    let Some(root) = v2_root(sources) else {
        return vec![
            "V2 replay needs a capture root written as V2_ONLY:/absolute/path".into(),
        ];
    };
    let query = capture_v2::catalog::Query {
        from_us: coverage.from_ms.map(|ms| ms.saturating_mul(1000)),
        to_us: coverage.to_ms.map(|ms| ms.saturating_mul(1000)),
        condition_id: None,
        token_id: None,
        contiguous: coverage.from_ms.is_none() && coverage.to_ms.is_none(),
    };
    let loaded = match capture_v2::catalog::read_range(&root, &query) {
        Ok(loaded) => loaded,
        Err(err) => return vec![err],
    };
    let mut reasons = Vec::new();
    if loaded.events.is_empty() {
        reasons.push(format!(
            "V2 capture {} has no events in the requested range (sealed {}..{})",
            root.display(),
            loaded.from_us.map(|v| v.to_string()).unwrap_or_else(|| "none".into()),
            loaded.to_us.map(|v| v.to_string()).unwrap_or_else(|| "none".into())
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
        let yes = loaded
            .tokens
            .iter()
            .any(|token| token == &market.yes_token);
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
}

/// Load a V2 capture and run it through `execute::run_gdsm`, which calls `gdsm::step`.
pub fn run_gdsm_v2(
    root: &Path,
    spec: &super::execute::RunSpec,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<V2Replay, String> {
    let query = capture_v2::catalog::Query {
        from_us: from_ms.map(|ms| ms.saturating_mul(1000)),
        to_us: to_ms.map(|ms| ms.saturating_mul(1000)),
        condition_id: None,
        token_id: None,
        contiguous: from_ms.is_none() && to_ms.is_none(),
    };
    let loaded = capture_v2::catalog::read_range(root, &query)?;
    let events = loaded
        .events
        .iter()
        .map(to_replay)
        .collect::<Result<Vec<_>, _>>()?;
    let output = super::execute::run_gdsm(events, spec, None)?;
    Ok(V2Replay {
        output,
        source: "capture_v2".into(),
        root: root.to_path_buf(),
        from_us: loaded.from_us,
        to_us: loaded.to_us,
        events_loaded: loaded.events.len(),
        seals_read: loaded.seals,
    })
}

pub fn to_replay(event: &CaptureEvent) -> Result<super::replay::ReplayEvent, String> {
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
        let parsed: Vec<(String, String)> = serde_json::from_str(text)
            .map_err(|_| format!("{} book levels are not pairs", event.event_id))?;
        parsed
            .into_iter()
            .map(|(px, sz)| {
                Ok((
                    Decimal::from_str(&px).map_err(|_| format!("bad price in {}", event.event_id))?,
                    Decimal::from_str(&sz).map_err(|_| format!("bad size in {}", event.event_id))?,
                ))
            })
            .collect()
    };
    let kind = match event.event_type.as_str() {
        "book" => super::replay::ReplayKind::Book {
            bids: levels(&event.bids_json)?,
            asks: levels(&event.asks_json)?,
            tick: event
                .tick_size
                .as_deref()
                .and_then(|text| Decimal::from_str(text).ok())
                .unwrap_or(Decimal::new(1, 2)),
        },
        "trade" => super::replay::ReplayKind::Trade {
            id: event
                .trade_id
                .clone()
                .unwrap_or_else(|| event.event_id.clone()),
            price: price(&event.price)?,
            size: size(&event.size)?,
            aggressor_sell: event.side.as_deref() == Some("sell"),
        },
        "price_change" => super::replay::ReplayKind::Level {
            bid: event.side.as_deref() != Some("ask"),
            price: price(&event.price)?,
            size: size(&event.size)?,
        },
        "gap" => super::replay::ReplayKind::Gap {
            reason: event.raw_payload.clone(),
        },
        other => {
            return Err(format!(
                "unsupported V2 event type for GDSM replay: {other}"
            ))
        }
    };
    Ok(super::replay::ReplayEvent {
        ts_ms,
        ordinal: event.ingest_seq,
        segment_sha: "capture_v2".into(),
        row_index: 0,
        condition_id: event.condition_id.clone().unwrap_or_default(),
        token_id: event.token_id.clone().unwrap_or_default(),
        provider: event.source.clone(),
        dataset: "capture_v2".into(),
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_does_not_fall_back_to_l2_capture() {
        assert_eq!(
            classify(&["V2_ONLY".into()]).unwrap(),
            ReplaySource::V2Only
        );
        assert!(classify(&["V2_ONLY".into(), "polymarket_clob/l2_capture".into()]).is_err());
        let err = load_v2(Path::new("/tmp/does-not-exist-capture-v2")).unwrap_err();
        assert!(err.contains("will not fall back"));
        let err = load_v2(Path::new("/tmp/v1/dataset=l2_capture")).unwrap_err();
        assert!(err.contains("refusing"));
    }

    #[test]
    fn v2_replay_reads_the_published_catalog_only() {
        let dir = std::env::temp_dir().join(format!(
            "capv2-replay-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = capture_v2::Config::new(&dir);
        config.wal_sync_every = 1;
        config.row_group_rows = 1;
        config.target_bytes = 1;
        let mut store = capture_v2::Store::open(config).unwrap();
        let mut event = CaptureEvent::skeleton("test", "gap", r#"{"id":"fixture"}"#, 1_700_000_000_000_000);
        event.event_id = "fixture".into();
        event.token_id = Some("yes".into());
        store.push(event).unwrap();
        store.shutdown().unwrap();
        let loaded = load_v2(&dir).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].event_id, "fixture");
        std::fs::write(dir.join("capture_v2").join("orphan.parquet"), b"unpublished").unwrap();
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
        assert!(!v2.ready);
        assert!(
            v2.reasons
                .iter()
                .any(|reason| reason.contains("capture root")),
            "{:?}",
            v2.reasons
        );
        let v1 = preflight(
            &Catalog::default(),
            &[],
            &["polymarket_clob/l2_capture".into()],
            &Coverage::default(),
        );
        assert!(v1
            .reasons
            .iter()
            .all(|reason| !reason.contains("capture root")));
    }

    #[test]
    fn v2_replay_matches_the_same_events_through_gdsm_step() {
        use crate::gdsm::{paper_10k, QuoteMode, SimMode};
        use crate::historical_backtest::execute::{
            preflight, Coverage, MarketSpec, RunSpec,
        };
        use crate::historical_backtest::replay_integrity::ReplayIntegrityMode;
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let dir = std::env::temp_dir().join(format!(
            "capv2-gdsm-{}",
            std::process::id()
        ));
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
        let copy = std::env::temp_dir().join(format!(
            "capv2-gdsm-compact-copy-{}",
            std::process::id()
        ));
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
            let mut event = CaptureEvent::skeleton("polymarket", "book", "{}", stamp + index * 1_000_000);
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
        assert_eq!(original.output.state.fills.len(), compacted.output.state.fills.len());
        assert_eq!(original.output.state.orders.len(), compacted.output.state.orders.len());
        assert_eq!(original.output.state.merges.len(), compacted.output.state.merges.len());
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
        assert!(same, "compacted replay diverged; see /tmp/capture-v2-gdsm-hour.txt");
        assert_eq!(left_run.output.state.fills.len(), right_run.output.state.fills.len());
        assert_eq!(left_run.output.state.orders.len(), right_run.output.state.orders.len());
        assert_eq!(left_run.output.state.merges.len(), right_run.output.state.merges.len());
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
            push(&mut store, &format!("yes-book-{suffix}"), "book", "yes", second, "", "", "", true);
            push(&mut store, &format!("no-book-{suffix}"), "book", "no", second, "", "", "", true);
        }
        push(&mut store, "yes-partial", "trade", "yes", 1, "0.39", "10", "sell", false);
        push(&mut store, "yes-rest", "trade", "yes", 2, "0.39", "1000", "sell", false);
        push(&mut store, "no-partial", "trade", "no", 3, "0.49", "8", "sell", false);
        push(&mut store, "no-rest", "trade", "no", 4, "0.49", "1000", "sell", false);
        let review = 1 + 2_592_000;
        push(&mut store, "yes-review", "book", "yes", review, "", "", "", true);
        push(&mut store, "no-review", "book", "no", review, "", "", "", true);
        push(&mut store, "yes-review-2", "book", "yes", review + 1, "", "", "", true);
        push(&mut store, "no-review-2", "book", "no", review + 1, "", "", "", true);
        push(&mut store, "yes-sell-print", "trade", "yes", review + 1, "0.44", "3", "buy", false);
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
        assert!(first.output.report.partial_fills >= 1, "{:?}", first.output.report);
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

    fn v2_events_again(dir: &std::path::Path) -> Vec<super::super::replay::ReplayEvent> {
        let loaded = capture_v2::catalog::load_events(dir).unwrap();
        loaded.iter().map(|event| to_replay(event).unwrap()).collect()
    }
}
