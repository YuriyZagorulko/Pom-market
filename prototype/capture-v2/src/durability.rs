use std::collections::BTreeMap;
use std::time::Instant;

use serde::{Deserialize, Serialize};

pub const DURABILITY_BUCKET_UPPER_MS: [u64; 13] = [
    1, 2, 5, 10, 20, 50, 100, 250, 500, 1_000, 2_000, 5_000, 10_000,
];

/// Cumulative bucket counts since recorder start. The final bucket is overflow.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatencyHistogram {
    pub buckets: [u64; 14],
}

impl LatencyHistogram {
    fn observe(&mut self, elapsed_us: u64) {
        let index = DURABILITY_BUCKET_UPPER_MS.partition_point(|ms| *ms * 1_000 < elapsed_us);
        self.buckets[index] += 1;
    }

    pub fn samples(&self) -> u64 {
        self.buckets.iter().sum()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DurabilityLatency {
    pub receive_to_accept: LatencyHistogram,
    pub accepted_to_durable: LatencyHistogram,
    pub receive_to_durable: LatencyHistogram,
    pub durable_to_parquet: LatencyHistogram,
    pub unmeasured_wal_samples: u64,
    pub expired_parquet_samples: u64,
}

struct PendingTiming {
    seq: i64,
    received_us: u64,
    accepted: Instant,
    parquet_ready: bool,
}

#[derive(Default)]
pub(crate) struct Meter {
    pub(crate) latency: DurabilityLatency,
    pending: Vec<PendingTiming>,
    durable_at: BTreeMap<i64, Instant>,
}

impl Meter {
    pub(crate) fn accepted(&mut self, seq: i64, receive_to_accept_us: u64, at: Instant) {
        self.latency.receive_to_accept.observe(receive_to_accept_us);
        if self.pending.len() < 8_192 {
            self.pending.push(PendingTiming {
                seq,
                received_us: receive_to_accept_us,
                accepted: at,
                parquet_ready: false,
            });
        } else {
            self.latency.unmeasured_wal_samples += 1;
        }
    }

    pub(crate) fn wal_synced(&mut self, at: Instant) {
        for timing in self.pending.drain(..) {
            let wal_us = at.saturating_duration_since(timing.accepted).as_micros() as u64;
            self.latency.accepted_to_durable.observe(wal_us);
            self.latency
                .receive_to_durable
                .observe(timing.received_us.saturating_add(wal_us));
            if timing.parquet_ready {
                self.latency.durable_to_parquet.observe(0);
            } else {
                self.durable_at.insert(timing.seq, at);
            }
        }
        while self.durable_at.len() > 32_768 {
            self.durable_at.pop_first();
            self.latency.expired_parquet_samples += 1;
        }
    }

    pub(crate) fn parquet_published(&mut self, rows: &[(String, i64)], at: Instant) {
        for (_, seq) in rows {
            if let Some(durable) = self.durable_at.remove(seq) {
                self.latency
                    .durable_to_parquet
                    .observe(at.saturating_duration_since(durable).as_micros() as u64);
            } else if let Ok(index) = self
                .pending
                .binary_search_by_key(seq, |pending| pending.seq)
            {
                // An already published row has zero wait for Parquet after WAL sync.
                self.pending[index].parquet_ready = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn durable_sample_starts_at_fsync_and_parquet_at_catalog_publish() {
        let mut meter = Meter::default();
        let now = Instant::now();
        meter.accepted(1, 900, now);
        meter.accepted(2, 20_000, now);
        assert_eq!(meter.latency.receive_to_accept.samples(), 2);
        assert_eq!(meter.latency.accepted_to_durable.samples(), 0);
        meter.parquet_published(
            &[("already-sealed".into(), 1)],
            now + Duration::from_millis(2),
        );
        meter.wal_synced(now + Duration::from_millis(125));
        assert_eq!(meter.latency.accepted_to_durable.samples(), 2);
        assert_eq!(meter.latency.receive_to_durable.buckets[7], 2);
        assert_eq!(meter.latency.durable_to_parquet.buckets[0], 1);
        meter.parquet_published(
            &[("new-parquet".into(), 2)],
            now + Duration::from_millis(300),
        );
        assert_eq!(meter.latency.durable_to_parquet.buckets[7], 1);
        assert_eq!(meter.latency.durable_to_parquet.samples(), 2);
    }
}
