//! K-way merge over batch-streaming Parquet segment readers.

use std::path::Path;

use super::merge_fanin::{DirectMergedReplay, FanInPrepListener, FanInMergedReplay};
use super::replay::{EventFilter, ReplayEvent, ReplayKind};
use super::catalog::list_sorted_parquet_paths_for_filter;
use super::segment_stream::{StreamBudget, TapeCursor};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TapeScanMetrics {
    pub events_total: u64,
    pub seconds_total: u64,
    pub chunks_total: u64,
    pub gaps_seen: u64,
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
        let fan_in = budget.max_merge_fan_in;
        let backend = if paths.len() <= fan_in {
            budget.check_segment_open(paths.len())?;
            MergeBackend::Direct(DirectMergedReplay::open_paths(
                paths,
                filter,
                budget,
                max_events,
                cursor,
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
        Self {
            inner,
            error: None,
        }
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
    let stream = MergedReplayEvents::open(root, filter, max_events, budget)?;
    let chunks_total = stream.chunks_total();
    let mut metrics = TapeScanMetrics {
        chunks_total,
        ..TapeScanMetrics::default()
    };
    let mut unique_seconds = BTreeSet::new();
    for item in stream {
        let event = item?;
        metrics.events_total += 1;
        if matches!(event.kind, ReplayKind::Gap { .. }) {
            metrics.gaps_seen += 1;
        }
        unique_seconds.insert(event.ts_ms.div_euclid(1000));
    }
    metrics.seconds_total = unique_seconds.len() as u64;
    Ok(metrics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::historical_backtest::{load_events, sort_events, write_synthetic_tape};
    use super::super::merge_fanin::DirectMergedReplay;
    use crate::historical_backtest::merge_stats::{reset_merge_stats, snapshot_merge_stats};
    use crate::historical_replay::ReplayLimits;

    #[test]
    fn merge_order_matches_load_events() {
        let dir = std::env::temp_dir().join(format!("replay-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_tape(&dir).unwrap();
        super::super::catalog::refresh_catalog(&dir).unwrap();
        let filter = EventFilter::default();
        let loaded = load_events(&dir, &filter).unwrap();
        let budget = StreamBudget::from_limits(&ReplayLimits::default());
        let mut merged: Vec<_> = MergedReplayEvents::open(&dir, &filter, None, budget)
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        sort_events(&mut merged);
        assert_eq!(merged, loaded);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fan_in_merge_bounded_readers_and_matches_load_events() {
        reset_merge_stats();
        let dir = std::env::temp_dir().join(format!("replay-fanin-{}", uuid::Uuid::new_v4()));
        let segment_dir = dir.join("many");
        std::fs::create_dir_all(&segment_dir).unwrap();
        for index in 0..120 {
            let part_dir = segment_dir.join(format!("part-{index:03}"));
            std::fs::create_dir_all(&part_dir).unwrap();
            crate::historical_backtest::write_stress_tape(&part_dir, 1).unwrap();
        }
        super::super::catalog::refresh_catalog(&segment_dir).unwrap();
        let filter = EventFilter::default();
        let limits = ReplayLimits {
            max_merge_fan_in: 8,
            ..ReplayLimits::default()
        };
        let budget = StreamBudget::from_limits(&limits);
        let expect = load_events(&segment_dir, &filter).unwrap();
        let mut merged: Vec<_> = MergedReplayEvents::open(&segment_dir, &filter, None, budget)
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        sort_events(&mut merged);
        assert_eq!(merged, expect);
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
        let segment_dir = dir.join("many");
        std::fs::create_dir_all(&segment_dir).unwrap();
        for index in 0..200 {
            let part_dir = segment_dir.join(format!("part-{index:03}"));
            std::fs::create_dir_all(&part_dir).unwrap();
            crate::historical_backtest::write_stress_tape(&part_dir, 1).unwrap();
        }
        super::super::catalog::refresh_catalog(&segment_dir).unwrap();
        let filter = EventFilter::default();
        let limits = ReplayLimits {
            max_merge_fan_in: 8,
            ..ReplayLimits::default()
        };
        let budget = StreamBudget::from_limits(&limits);
        let expect = load_events(&segment_dir, &filter).unwrap();
        let mut merged: Vec<_> = MergedReplayEvents::open(&segment_dir, &filter, None, budget)
            .unwrap()
            .filter_map(|row| row.ok())
            .collect();
        sort_events(&mut merged);
        assert_eq!(merged.len(), expect.len());
        assert_eq!(merged, expect);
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
            DirectMergedReplay::open_paths(
                paths,
                &EventFilter::default(),
                budget,
                None,
                None,
            )
            .is_err()
        );
    }
}