//! K-way merge over batch-streaming Parquet segment readers.

use std::path::Path;

use super::catalog::list_sorted_parquet_paths_for_filter;
use super::merge_fanin::{DirectMergedReplay, FanInMergedReplay, FanInPrepListener};
use super::replay::{EventFilter, ReplayEvent, ReplayKind};
use super::segment_stream::{EventOrderKey, StreamBudget, TapeCursor};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TapeScanMetrics {
    pub events_total: u64,
    pub seconds_total: u64,
    pub chunks_total: u64,
    pub gaps_seen: u64,
}

/// Counts completed full-tape scans (diagnostics + tests that prove the default
/// catalog-first path never pre-scans the tape).
static TAPE_SCAN_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static TAPE_SCAN_EVENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn tape_scan_probe() -> (usize, u64) {
    (
        TAPE_SCAN_RUNS.load(std::sync::atomic::Ordering::Relaxed),
        TAPE_SCAN_EVENTS.load(std::sync::atomic::Ordering::Relaxed),
    )
}

pub fn reset_tape_scan_probe() {
    TAPE_SCAN_RUNS.store(0, std::sync::atomic::Ordering::Relaxed);
    TAPE_SCAN_EVENTS.store(0, std::sync::atomic::Ordering::Relaxed);
}

enum MergeBackend {
    Direct(DirectMergedReplay),
    FanIn(FanInMergedReplay),
}

pub struct MergedReplayEvents {
    backend: MergeBackend,
}

impl MergedReplayEvents {
    pub fn open(
        root: &Path,
        filter: &EventFilter,
        max_events: Option<u64>,
        budget: StreamBudget,
    ) -> Result<Self, String> {
        Self::open_with_cursor(root, filter, max_events, budget, None)
    }

    pub fn open_with_cursor(
        root: &Path,
        filter: &EventFilter,
        max_events: Option<u64>,
        budget: StreamBudget,
        cursor: Option<&TapeCursor>,
    ) -> Result<Self, String> {
        let mut prep = None;
        Self::open_with_cursor_prep(root, filter, max_events, budget, cursor, 0, &mut prep)
    }

    pub fn open_with_cursor_prep(
        root: &Path,
        filter: &EventFilter,
        max_events: Option<u64>,
        budget: StreamBudget,
        cursor: Option<&TapeCursor>,
        temp_disk_limit_bytes: u64,
        prep: &mut Option<FanInPrepListener>,
    ) -> Result<Self, String> {
        Self::open_with_cursor_prep_cancel(
            root,
            filter,
            max_events,
            budget,
            cursor,
            temp_disk_limit_bytes,
            prep,
            &|| false,
        )
    }

    /// Same as [`Self::open_with_cursor_prep`] but polls `cancel` during the
    /// (potentially long) fan-in preparation so a stop request is honoured
    /// before engine initialization.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_cursor_prep_cancel(
        root: &Path,
        filter: &EventFilter,
        max_events: Option<u64>,
        budget: StreamBudget,
        cursor: Option<&TapeCursor>,
        temp_disk_limit_bytes: u64,
        prep: &mut Option<FanInPrepListener>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        budget.check_process()?;
        let paths = list_sorted_parquet_paths_for_filter(root, filter)?;
        let fingerprint = super::segment_stream::tape_fingerprint(&paths, filter);
        if let Some(cursor) = cursor {
            if cursor.tape_fingerprint != fingerprint {
                return Err("replay tape cursor fingerprint does not match catalog".into());
            }
            if cursor.segment_positions.len() != paths.len() {
                return Err("replay tape cursor segment count mismatch".into());
            }
        }
        if cancel() {
            return Err(super::merge_fanin::CANCELLED_MSG.into());
        }
        let fan_in = budget.max_merge_fan_in;
        let backend = if paths.len() <= fan_in {
            MergeBackend::Direct(DirectMergedReplay::open_paths(
                paths, filter, budget, max_events, cursor,
            )?)
        } else {
            MergeBackend::FanIn(FanInMergedReplay::open(
                paths,
                filter,
                budget,
                fan_in,
                max_events,
                cursor,
                temp_disk_limit_bytes,
                prep,
                cancel,
            )?)
        };
        Ok(Self { backend })
    }

    pub fn events_yielded(&self) -> u64 {
        match &self.backend {
            MergeBackend::Direct(inner) => inner.events_yielded(),
            MergeBackend::FanIn(inner) => inner.events_yielded(),
        }
    }

    pub fn chunks_total(&self) -> u64 {
        match &self.backend {
            MergeBackend::Direct(inner) => inner.chunks_total(),
            MergeBackend::FanIn(inner) => inner.chunks_total(),
        }
    }

    pub fn tape_cursor(&self, tape_fingerprint: String) -> TapeCursor {
        match &self.backend {
            MergeBackend::Direct(inner) => inner.tape_cursor(tape_fingerprint),
            MergeBackend::FanIn(inner) => inner.tape_cursor(tape_fingerprint),
        }
    }

    /// Cursor describing only the work that was **applied**.
    ///
    /// The grouping iterator peeks one event ahead to find step boundaries, so the raw
    /// cursor can point just past an event that was never processed (and `last_key` can
    /// name it). Persisting that raw cursor loses the first event of every batch
    /// boundary and makes a resumed run diverge from a continuous one. This rewinds the
    /// prefetched event's leaf and anchors `last_key` at the last applied event.
    pub fn checkpoint_cursor(
        &self,
        tape_fingerprint: String,
        processed_through: Option<&EventOrderKey>,
        unprocessed: Option<&ReplayEvent>,
    ) -> TapeCursor {
        let mut cursor = self.tape_cursor(tape_fingerprint);
        if let Some(key) = processed_through {
            cursor.last_key = key.clone();
        }
        if let Some(pending) = unprocessed {
            let rewound = cursor
                .segment_positions
                .iter_mut()
                .find(|pos| {
                    !pending.segment_sha.is_empty() && pos.segment_sha == pending.segment_sha
                })
                .map(|pos| {
                    pos.next_row_index = pending.row_index;
                    pos.exhausted = false;
                })
                .is_some();
            if rewound {
                cursor.events_consumed = cursor.events_consumed.saturating_sub(1);
            }
        }
        cursor
    }
}

impl Iterator for MergedReplayEvents {
    type Item = Result<ReplayEvent, String>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.backend {
            MergeBackend::Direct(inner) => inner.next(),
            MergeBackend::FanIn(inner) => inner.next(),
        }
    }
}

pub struct FallibleMerge<'a> {
    inner: &'a mut MergedReplayEvents,
    pub error: Option<String>,
}

impl<'a> Iterator for FallibleMerge<'a> {
    type Item = ReplayEvent;

    fn next(&mut self) -> Option<Self::Item> {
        if self.error.is_some() {
            return None;
        }
        let Some(item) = self.inner.next() else {
            return None;
        };
        match item {
            Ok(event) => Some(event),
            Err(err) => {
                self.error = Some(err);
                None
            }
        }
    }
}

impl<'a> FallibleMerge<'a> {
    pub fn new(inner: &'a mut MergedReplayEvents) -> Self {
        Self { inner, error: None }
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }
}

pub fn scan_tape_metrics(
    root: &Path,
    filter: &EventFilter,
    max_events: Option<u64>,
    budget: StreamBudget,
) -> Result<TapeScanMetrics, String> {
    scan_tape_metrics_with_progress(root, filter, max_events, budget, |_| {}, || false)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TapeScanProgress {
    pub events_processed: u64,
    pub chunks_processed: u64,
    pub chunks_total: u64,
}

pub fn scan_tape_metrics_with_progress<F, C>(
    root: &Path,
    filter: &EventFilter,
    max_events: Option<u64>,
    budget: StreamBudget,
    mut on_progress: F,
    mut should_cancel: C,
) -> Result<TapeScanMetrics, String>
where
    F: FnMut(TapeScanProgress),
    C: FnMut() -> bool,
{
    let stream = MergedReplayEvents::open(root, filter, max_events, budget)?;
    let chunks_total = stream.chunks_total();
    let mut metrics = TapeScanMetrics {
        chunks_total,
        ..TapeScanMetrics::default()
    };
    let mut unique_seconds = BTreeSet::new();
    let mut segments_seen = BTreeSet::new();
    let mut last_report = std::time::Instant::now();
    on_progress(TapeScanProgress {
        events_processed: 0,
        chunks_processed: 0,
        chunks_total,
    });
    for item in stream {
        if should_cancel() {
            return Err("tape metrics scan cancelled".into());
        }
        let event = item?;
        metrics.events_total += 1;
        if matches!(event.kind, ReplayKind::Gap { .. }) {
            metrics.gaps_seen += 1;
        }
        unique_seconds.insert(event.ts_ms.div_euclid(1000));
        if !event.segment_sha.is_empty() {
            segments_seen.insert(event.segment_sha.clone());
        }
        let chunks_processed = segments_seen.len() as u64;
        if last_report.elapsed() >= std::time::Duration::from_millis(750)
            || metrics.events_total % 25_000 == 0
        {
            on_progress(TapeScanProgress {
                events_processed: metrics.events_total,
                chunks_processed: chunks_processed.min(chunks_total),
                chunks_total,
            });
            last_report = std::time::Instant::now();
        }
    }
    metrics.seconds_total = unique_seconds.len() as u64;
    TAPE_SCAN_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TAPE_SCAN_EVENTS.fetch_add(metrics.events_total, std::sync::atomic::Ordering::Relaxed);
    on_progress(TapeScanProgress {
        events_processed: metrics.events_total,
        chunks_processed: chunks_total,
        chunks_total,
    });
    Ok(metrics)
}

#[cfg(test)]
mod tests {
    use super::super::merge_fanin::DirectMergedReplay;
    use super::super::replay::ReplayEvent;
    use super::*;
    use crate::historical_backtest::merge_stats::{reset_merge_stats, snapshot_merge_stats};
    use crate::historical_replay::ReplayLimits;

    #[test]
    fn capture_v2_store_streams_through_the_merge() {
        let dir = std::env::temp_dir().join(format!("replay-v2-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::historical_backtest::write_synthetic_v2_tape(&dir).unwrap();
        let catalog = super::super::catalog::load_catalog(&dir);
        assert!(catalog.indexed, "the V2 catalog must be discovered");
        assert!(!catalog.segments.is_empty(), "V2 parts must be listed");
        assert!(catalog.markets.contains_key("cond-hist"));
        let filter = EventFilter::default();
        let budget = StreamBudget::from_limits(&ReplayLimits::default());
        let merged: Vec<_> = MergedReplayEvents::open(&dir, &filter, None, budget)
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        assert_eq!(merged.len(), 10, "every V2 row must stream through");
        assert!(
            merged.iter().all(|event| event.dataset == "capture_v2"),
            "events must be attributed to Capture V2"
        );
        assert!(merged.iter().all(|event| event.condition_id == "cond-hist"));
        assert!(
            merged
                .iter()
                .any(|event| matches!(event.kind, super::super::ReplayKind::Book { .. })),
            "book state must be replayable"
        );
        assert!(
            merged
                .iter()
                .any(|event| matches!(event.kind, super::super::ReplayKind::Trade { .. })),
            "prints must be replayable"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A Capture V2 store with one sealed part per event, so a merge over it exercises
    /// many readers. Every event is a `book` for `cond-fan`, which is replay input.
    fn v2_many_parts(capture_dir: &std::path::Path, count: usize) {
        let root = capture_v2::service::v2_dir(capture_dir);
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = capture_v2::Config::new(&root);
        cfg.shards = 1;
        cfg.target_bytes = 1;
        cfg.row_group_rows = 1;
        cfg.max_age_us = 1;
        cfg.wal_sync_every = 1;
        let mut store = capture_v2::Store::open(cfg).unwrap();
        store.set_now_us(1_700_000_000_000_000);
        for index in 0..count {
            let ts = 1_700_000_000_000_000 + index as i64 * 1_000;
            let raw = format!(r#"{{"i":{index}}}"#);
            let mut event = capture_v2::event::CaptureEvent::skeleton("test", "book", &raw, ts);
            event.event_id = format!("s{index:06}");
            event.condition_id = Some("cond-fan".into());
            event.token_id = Some(format!("tok{}", index % 8));
            event.timestamp_exchange_ms = Some(ts / 1_000);
            event.bids_json = Some(r#"[{"price":"0.40","size":"1000"}]"#.into());
            event.asks_json = Some(r#"[{"price":"0.42","size":"1000"}]"#.into());
            event.tick_size = Some("0.01".into());
            store.push(event).unwrap();
        }
        store.shutdown().unwrap();
    }

    #[test]
    fn merge_order_matches_the_ingest_sequence() {
        let dir = std::env::temp_dir().join(format!("replay-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::historical_backtest::write_synthetic_v2_tape(&dir).unwrap();
        super::super::catalog::refresh_catalog(&dir).unwrap();
        let filter = EventFilter::default();
        let budget = StreamBudget::from_limits(&ReplayLimits::default());
        let merged: Vec<ReplayEvent> = MergedReplayEvents::open(&dir, &filter, None, budget)
            .unwrap()
            .collect::<Result<Vec<_>, String>>()
            .unwrap();
        assert_eq!(merged.len(), 10, "every sealed V2 row must reach the merge");
        // Deterministic order: by timestamp, then by the V2 ingest sequence.
        for pair in merged.windows(2) {
            assert!(
                (pair[0].ts_ms, pair[0].ordinal) <= (pair[1].ts_ms, pair[1].ordinal),
                "merge order broke at {} -> {}",
                pair[0].ordinal,
                pair[1].ordinal
            );
        }
        let mut ordinals: Vec<i64> = merged.iter().map(|event| event.ordinal).collect();
        ordinals.sort_unstable();
        assert_eq!(ordinals, (0..10).collect::<Vec<i64>>());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fan_in_merge_bounded_readers_and_matches_the_store() {
        reset_merge_stats();
        let dir = std::env::temp_dir().join(format!("replay-fanin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        v2_many_parts(&dir, 120);
        super::super::catalog::refresh_catalog(&dir).unwrap();
        let catalog = super::super::catalog::load_catalog(&dir);
        assert!(
            catalog.segments.len() >= 120,
            "fixture must produce many parts, got {}",
            catalog.segments.len()
        );
        let filter = EventFilter::default();
        let limits = ReplayLimits {
            max_merge_fan_in: 8,
            ..ReplayLimits::default()
        };
        let budget = StreamBudget::from_limits(&limits);
        let merged: Vec<ReplayEvent> = MergedReplayEvents::open(&dir, &filter, None, budget)
            .unwrap()
            .collect::<Result<Vec<_>, String>>()
            .unwrap();
        assert_eq!(merged.len(), 120, "no event may be lost across the fan-in");
        let mut ordinals: Vec<i64> = merged.iter().map(|event| event.ordinal).collect();
        ordinals.sort_unstable();
        assert_eq!(ordinals, (0..120).collect::<Vec<i64>>());
        let (peak_readers, _, peak_heap) = snapshot_merge_stats();
        assert!(
            peak_readers <= limits.max_merge_fan_in,
            "peak_open_readers {peak_readers} > fan_in {}",
            limits.max_merge_fan_in
        );
        assert!(peak_heap <= limits.max_merge_fan_in);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fan_in_200_segments_regression() {
        reset_merge_stats();
        let dir = std::env::temp_dir().join(format!("replay-fanin-200-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        v2_many_parts(&dir, 200);
        super::super::catalog::refresh_catalog(&dir).unwrap();
        let catalog = super::super::catalog::load_catalog(&dir);
        assert!(
            catalog.segments.len() >= 200,
            "fixture must produce 200+ parts, got {}",
            catalog.segments.len()
        );
        let filter = EventFilter::default();
        let limits = ReplayLimits {
            max_merge_fan_in: 8,
            ..ReplayLimits::default()
        };
        let budget = StreamBudget::from_limits(&limits);
        let merged: Vec<ReplayEvent> = MergedReplayEvents::open(&dir, &filter, None, budget)
            .unwrap()
            .collect::<Result<Vec<_>, String>>()
            .unwrap();
        assert_eq!(merged.len(), 200);
        let mut ordinals: Vec<i64> = merged.iter().map(|event| event.ordinal).collect();
        ordinals.sort_unstable();
        assert_eq!(ordinals, (0..200).collect::<Vec<i64>>());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn direct_merge_rejects_fan_in_overflow() {
        let limits = ReplayLimits {
            max_merge_fan_in: 4,
            ..ReplayLimits::default()
        };
        let budget = StreamBudget::from_limits(&limits);
        let paths: Vec<_> = (0..6)
            .map(|i| std::path::PathBuf::from(format!("/tmp/missing-{i}.parquet")))
            .collect();
        assert!(
            DirectMergedReplay::open_paths(paths, &EventFilter::default(), budget, None, None,)
                .is_err()
        );
    }
}
